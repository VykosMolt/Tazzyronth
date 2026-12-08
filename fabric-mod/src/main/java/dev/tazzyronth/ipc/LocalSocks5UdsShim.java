package dev.tazzyronth.ipc;

import java.io.Closeable;
import java.io.IOException;
import java.net.Authenticator;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.PasswordAuthentication;
import java.net.Proxy;
import java.net.StandardProtocolFamily;
import java.net.StandardSocketOptions;
import java.net.UnixDomainSocketAddress;
import java.nio.ByteBuffer;
import java.nio.channels.SelectionKey;
import java.nio.channels.Selector;
import java.nio.channels.ServerSocketChannel;
import java.nio.channels.SocketChannel;
import java.nio.file.Path;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.atomic.AtomicBoolean;

/**
 * In-JVM raw loopback TCP-to-Unix-Domain-Socket bridge forwarding local traffic into the
 * Rust daemon's fail-closed {@code tazzyronth-gateway.sock} (mode 0600, {@code SO_PEERCRED}).
 *
 * <p>Exposes a SINGLE transparent byte-for-byte loopback listener ({@link #port()}). No credentials
 * are ever injected on behalf of unauthenticated TCP peers — every peer must prove knowledge of the
 * per-launch {@code gateway_token} directly to the Rust gateway:
 * <ul>
 *   <li>Netty {@code Socks5ProxyHandler}, {@code ScopedHttpUrlConnection}, and {@code ViaFabricPlusBridge}
 *       speak SOCKS5 (RFC 1928/1929) with {@code ("active"|"pack", gatewayToken)}.</li>
 *   <li>OpenJDK {@link java.net.HttpURLConnection} / Mojang authlib / {@code SkinTextureDownloader} use
 *       {@link #javaNetProxy()} ({@link Proxy.Type#HTTP}) which NEVER leaks local DNS and authenticates
 *       to the Rust gateway via RFC 7616 HTTP Digest SHA-256 using a strictly scoped delegating
 *       {@link Authenticator} bound exclusively to {@code 127.0.0.1:<port>} (while
 *       {@link java.net.http.HttpClient} authenticates with {@code Proxy-Authorization: Bearer}).</li>
 * </ul>
 */
public final class LocalSocks5UdsShim implements Closeable {
   private static final ConcurrentHashMap<Integer, LocalSocks5UdsShim> ACTIVE_BY_PORT = new ConcurrentHashMap<>();
   private static final AtomicBoolean AUTHENTICATOR_INSTALLED = new AtomicBoolean(false);

   private final Path gatewaySocket;
   private final String gatewayToken;
   private final ServerSocketChannel serverChannel;
   private final int port;
   private final AtomicBoolean running = new AtomicBoolean(true);
   private final ExecutorService relayPool;
   private final Thread acceptThread;

   public LocalSocks5UdsShim(Path gatewaySocket, String gatewayToken) throws IOException {
      this.gatewaySocket = gatewaySocket;
      this.gatewayToken = gatewayToken;
      this.serverChannel = ServerSocketChannel.open();
      this.serverChannel.bind(new InetSocketAddress(InetAddress.getLoopbackAddress(), 0), 64);
      this.port = ((InetSocketAddress)this.serverChannel.getLocalAddress()).getPort();
      ACTIVE_BY_PORT.put(this.port, this);
      ensureScopedAuthenticatorInstalled();
      this.relayPool = Executors.newThreadPerTaskExecutor(Thread.ofVirtual().name("tazzyronth-shim-", 0).factory());
      this.acceptThread = new Thread(this::acceptLoop, "tazzyronth-shim-accept");
      this.acceptThread.setDaemon(true);
      this.acceptThread.start();
   }

   private static void ensureScopedAuthenticatorInstalled() {
      if (!AUTHENTICATOR_INSTALLED.compareAndSet(false, true)) {
         return;
      }
      Authenticator previous = Authenticator.getDefault();
      Authenticator.setDefault(new ScopedGatewayAuthenticator(previous));
   }

   public int port() {
      return this.port;
   }

   public Path gatewaySocket() {
      return this.gatewaySocket;
   }

   public String gatewayToken() {
      return this.gatewayToken;
   }

   public InetSocketAddress loopbackAddress() {
      return new InetSocketAddress(InetAddress.getLoopbackAddress(), this.port);
   }

   /** Transparent SOCKS5 proxy for clients that supply RFC 1929 auth directly (e.g. ScopedHttpUrlConnection). */
   public Proxy transparentProxy() {
      return new Proxy(Proxy.Type.SOCKS, this.loopbackAddress());
   }

   /**
    * Authenticated HTTP CONNECT / HTTP proxy for OpenJDK {@code HttpURLConnection} / Mojang authlib /
    * {@code SkinTextureDownloader}. Uses {@link Proxy.Type#HTTP} so OpenJDK NEVER performs local DNS
    * resolution, and authenticates via RFC 7616 Digest SHA-256 (or {@code Bearer} for
    * {@code java.net.http.HttpClient}) over the single loopback relay port.
    */
   public Proxy javaNetProxy() {
      return new Proxy(Proxy.Type.HTTP, this.loopbackAddress());
   }

   public boolean isRunning() {
      return this.running.get() && this.serverChannel.isOpen();
   }

   private void acceptLoop() {
      while (this.running.get()) {
         try {
            SocketChannel tcp = this.serverChannel.accept();
            if (tcp == null) {
               continue;
            }
            if (!(tcp.getRemoteAddress() instanceof InetSocketAddress remote) || !remote.getAddress().isLoopbackAddress()) {
               tcp.close();
               continue;
            }
            try {
               tcp.setOption(StandardSocketOptions.TCP_NODELAY, Boolean.TRUE);
            } catch (IOException ignored) {
            }
            this.relayPool.submit(() -> this.relayConnection(tcp));
         } catch (IOException e) {
            if (!this.running.get()) {
               break;
            }
            try {
               Thread.sleep(50L);
            } catch (InterruptedException ie) {
               Thread.currentThread().interrupt();
               break;
            }
         }
      }
   }

   private void relayConnection(SocketChannel tcp) {
      SocketChannel uds = null;
      Selector selector = null;
      try {
         uds = SocketChannel.open(StandardProtocolFamily.UNIX);
         uds.configureBlocking(true);
         uds.connect(UnixDomainSocketAddress.of(this.gatewaySocket));
         tcp.configureBlocking(false);
         uds.configureBlocking(false);
         selector = Selector.open();
         this.runRelayLoop(tcp, uds, selector);
      } catch (IOException ignored) {
      } finally {
         closeQuietly(selector, uds, tcp);
      }
   }

   private void runRelayLoop(SocketChannel tcp, SocketChannel uds, Selector selector) throws IOException {
      SelectionKey tcpKey = tcp.register(selector, SelectionKey.OP_READ);
      SelectionKey udsKey = uds.register(selector, SelectionKey.OP_READ);

      ByteBuffer tcpToUds = ByteBuffer.allocate(16384);
      ByteBuffer udsToTcp = ByteBuffer.allocate(16384);
      boolean tcpEof = false;
      boolean udsEof = false;
      boolean udsShutdownOut = false;
      boolean tcpShutdownOut = false;

      while (this.running.get() && !(tcpEof && udsEof && tcpToUds.position() == 0 && udsToTcp.position() == 0)) {
         int tcpOps = (!tcpEof && tcpToUds.hasRemaining() ? SelectionKey.OP_READ : 0)
            | (udsToTcp.position() > 0 ? SelectionKey.OP_WRITE : 0);
         int udsOps = (!udsEof && udsToTcp.hasRemaining() ? SelectionKey.OP_READ : 0)
            | (tcpToUds.position() > 0 ? SelectionKey.OP_WRITE : 0);

         if (tcpOps == 0 && udsOps == 0) {
            break;
         }
         tcpKey.interestOps(tcpOps);
         udsKey.interestOps(udsOps);

         selector.select(1000L);
         var it = selector.selectedKeys().iterator();
         while (it.hasNext()) {
            SelectionKey sk = it.next();
            it.remove();
            if (!sk.isValid()) {
               continue;
            }
            if (sk == tcpKey) {
               if (sk.isReadable() && tcpToUds.hasRemaining()) {
                  int n = tcp.read(tcpToUds);
                  if (n < 0) {
                     tcpEof = true;
                  }
               }
               if (sk.isWritable() && udsToTcp.position() > 0) {
                  udsToTcp.flip();
                  tcp.write(udsToTcp);
                  udsToTcp.compact();
               }
            } else if (sk == udsKey) {
               if (sk.isReadable() && udsToTcp.hasRemaining()) {
                  int n = uds.read(udsToTcp);
                  if (n < 0) {
                     udsEof = true;
                  }
               }
               if (sk.isWritable() && tcpToUds.position() > 0) {
                  tcpToUds.flip();
                  uds.write(tcpToUds);
                  tcpToUds.compact();
               }
            }
         }

         if (tcpEof && tcpToUds.position() == 0 && !udsShutdownOut) {
            udsShutdownOut = true;
            try {
               uds.shutdownOutput();
            } catch (IOException ignored) {
            }
         }
         if (udsEof && udsToTcp.position() == 0 && !tcpShutdownOut) {
            tcpShutdownOut = true;
            try {
               tcp.shutdownOutput();
            } catch (IOException ignored) {
            }
         }
      }
   }

   private static void closeQuietly(Selector selector, SocketChannel uds, SocketChannel tcp) {
      if (selector != null) {
         try {
            selector.close();
         } catch (IOException ignored) {
         }
      }
      if (uds != null) {
         try {
            uds.close();
         } catch (IOException ignored) {
         }
      }
      try {
         tcp.close();
      } catch (IOException ignored) {
      }
   }

   @Override
   public void close() {
      if (!this.running.compareAndSet(true, false)) {
         return;
      }
      ACTIVE_BY_PORT.remove(this.port, this);
      try {
         this.serverChannel.close();
      } catch (IOException ignored) {
      }
      this.relayPool.shutdownNow();
   }

   private static final class ScopedGatewayAuthenticator extends Authenticator {
      private final Authenticator delegate;

      private ScopedGatewayAuthenticator(Authenticator delegate) {
         this.delegate = delegate;
      }

      @Override
      protected PasswordAuthentication getPasswordAuthentication() {
         if (this.getRequestorType() == RequestorType.PROXY) {
            LocalSocks5UdsShim shim = ACTIVE_BY_PORT.get(this.getRequestingPort());
            if (shim != null && shim.isRunning()) {
               InetAddress boundAddr = shim.loopbackAddress().getAddress();
               String host = this.getRequestingHost();
               InetAddress site = this.getRequestingSite();
               boolean exactLoopback = site != null
                  ? boundAddr.equals(site)
                  : (boundAddr.getHostAddress().equals(host)
                     || ("127.0.0.1".equals(boundAddr.getHostAddress()) && "localhost".equalsIgnoreCase(host)));
               if (exactLoopback) {
                  String token = shim.gatewayToken();
                  if (token != null && !token.isEmpty()) {
                     // Rust gateway unconditionally enforces public-unicast SSRF filtering for all
                     // HTTP proxy requests on HostRoute/Direct regardless of JVM AuthCache reuse.
                     return new PasswordAuthentication("http", token.toCharArray());
                  }
               }
            }
         }
         if (this.delegate != null) {
            return Authenticator.requestPasswordAuthentication(
               this.delegate,
               this.getRequestingHost(),
               this.getRequestingSite(),
               this.getRequestingPort(),
               this.getRequestingProtocol(),
               this.getRequestingPrompt(),
               this.getRequestingScheme(),
               this.getRequestingURL(),
               this.getRequestorType()
            );
         }
         return null;
      }
   }
}
