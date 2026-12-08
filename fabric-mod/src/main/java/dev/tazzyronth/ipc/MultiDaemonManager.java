package dev.tazzyronth.ipc;

import com.google.gson.JsonArray;
import com.google.gson.JsonObject;
import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardOpenOption;
import java.nio.file.attribute.PosixFilePermission;
import java.time.Duration;
import java.util.Collection;
import java.util.EnumSet;
import java.util.List;
import java.util.Set;
import java.util.concurrent.CopyOnWriteArraySet;
import java.util.concurrent.Executor;
import java.util.concurrent.LinkedBlockingQueue;
import java.util.concurrent.RejectedExecutionException;
import java.util.concurrent.ThreadPoolExecutor;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;
import java.util.function.Consumer;

/**
 * Dual-mode lifecycle manager for the {@code tazzyronth} Rust sidecar daemon.
 *
 * <p>Attaches cleanly to an already-running persistent daemon (standalone 24/7 mode) or extracts
 * and spawns the bundled sidecar in client-managed mode with automatic fail-closed SOCKS5 shim
 * startup and live NDJSON event streaming.
 */
public final class MultiDaemonManager {
   public static final String SOCKET_PROPERTY = "tazzyronth.socket";
   public static final String DATA_DIR_PROPERTY = "tazzyronth.dir";
   private static final Duration DEFAULT_TIMEOUT = Duration.ofSeconds(10);
   private static final Duration SPAWN_WAIT = Duration.ofSeconds(12);

   private static final MultiDaemonManager INSTANCE = new MultiDaemonManager();
   private static final AtomicInteger BG_THREAD_SEQ = new AtomicInteger(1);
   private static final Executor BG_EXECUTOR = createBackgroundExecutor();

   private static Executor createBackgroundExecutor() {
      ThreadPoolExecutor pool = new ThreadPoolExecutor(
         4,
         8,
         30L,
         TimeUnit.SECONDS,
         new LinkedBlockingQueue<>(64),
         r -> {
            Thread t = new Thread(r, "tazzyronth-bg-" + BG_THREAD_SEQ.getAndIncrement());
            t.setDaemon(true);
            return t;
         },
         new ThreadPoolExecutor.AbortPolicy()
      );
      pool.allowCoreThreadTimeOut(true);
      return pool;
   }

   /** Daemon background executor for non-blocking Multi IPC refreshes and command dispatch. */
   public static Executor backgroundExecutor() {
      return BG_EXECUTOR;
   }

   /**
    * Submits a background task without throwing {@link RejectedExecutionException} when the pool
    * queue is saturated.
    *
    * @return {@code true} if accepted, {@code false} if rejected (caller should report busy state)
    */
   public static boolean tryExecuteBackground(Runnable task) {
      if (task == null) {
         return false;
      }
      try {
         BG_EXECUTOR.execute(task);
         return true;
      } catch (RejectedExecutionException ignored) {
         return false;
      }
   }

   private static final long MAX_LOG_FILE_BYTES = 10L * 1024L * 1024L;
   private static final Set<PosixFilePermission> DIR_0700 = EnumSet.of(
      PosixFilePermission.OWNER_READ, PosixFilePermission.OWNER_WRITE, PosixFilePermission.OWNER_EXECUTE
   );
   private static final Set<PosixFilePermission> FILE_0600 = EnumSet.of(
      PosixFilePermission.OWNER_READ, PosixFilePermission.OWNER_WRITE
   );

   private final Object lifecycleLock = new Object();
   private final AtomicReference<JsonObject> latestState = new AtomicReference<>(new JsonObject());
   private final AtomicReference<JsonObject> latestGateway = new AtomicReference<>(new JsonObject());
   private final AtomicReference<JsonObject> latestRoster = new AtomicReference<>(new JsonObject());
   private final AtomicReference<JsonObject> latestProfiles = new AtomicReference<>(new JsonObject());
   private final AtomicReference<JsonObject> latestAccounts = new AtomicReference<>(new JsonObject());
   private final AtomicInteger onlineBotCount = new AtomicInteger(0);
   private final AtomicBoolean detached = new AtomicBoolean(false);
   private static final long ROSTER_REFRESH_COOLDOWN_NANOS = TimeUnit.MILLISECONDS.toNanos(2500L);
   private static final long TAB_CACHE_REFRESH_COOLDOWN_NANOS = TimeUnit.MILLISECONDS.toNanos(3000L);

   private final AtomicBoolean tabCacheRefreshInFlight = new AtomicBoolean(false);
   private volatile long lastTabCacheRefreshNanos;
   private final AtomicBoolean rosterRefreshInFlight = new AtomicBoolean(false);
   private final AtomicBoolean rosterRefreshPending = new AtomicBoolean(false);
   private volatile long lastRosterRefreshNanos;
   private final AtomicBoolean panicStopInFlight = new AtomicBoolean(false);
   private final AtomicBoolean panicStopPending = new AtomicBoolean(false);
   private final CopyOnWriteArraySet<Consumer<MultiIpcEvent>> listeners = new CopyOnWriteArraySet<>();

   private volatile MultiIpcClient client;
   private volatile LocalSocks5UdsShim shim;
   private volatile Process spawnedProcess;
   private volatile boolean spawnedByUs;
   private volatile Path activeDataDir;
   private volatile Path activeSocketPath;
   private volatile Path activeGatewaySocketPath;
   private volatile String activeGatewayToken;

   private MultiDaemonManager() {
   }

   public static MultiDaemonManager getInstance() {
      return INSTANCE;
   }

   public static Path defaultDataDir() {
      String prop = System.getProperty(DATA_DIR_PROPERTY);
      if (prop != null && !prop.isBlank()) {
         return Path.of(prop).toAbsolutePath().normalize();
      }
      String os = System.getProperty("os.name", "").toLowerCase(java.util.Locale.ROOT);
      String home = System.getProperty("user.home", ".");
      if (os.contains("win")) {
         String appData = System.getenv("APPDATA");
         if (appData != null && !appData.isBlank()) {
            return Path.of(appData, "Tazzyronth").toAbsolutePath().normalize();
         }
         return Path.of(home, "AppData", "Roaming", "Tazzyronth").toAbsolutePath().normalize();
      }
      if (os.contains("mac")) {
         return Path.of(home, "Library", "Application Support", "Tazzyronth").toAbsolutePath().normalize();
      }
      String xdg = System.getenv("XDG_DATA_HOME");
      if (xdg != null && !xdg.isBlank()) {
         return Path.of(xdg, "tazzyronth").toAbsolutePath().normalize();
      }
      return Path.of(home, ".local", "share", "tazzyronth").toAbsolutePath().normalize();
   }

   public void addEventListener(Consumer<MultiIpcEvent> listener) {
      if (listener != null) {
         this.listeners.add(listener);
      }
   }

   public void removeEventListener(Consumer<MultiIpcEvent> listener) {
      this.listeners.remove(listener);
   }

   public boolean isConnected() {
      MultiIpcClient c = this.client;
      return c != null && c.isOpen();
   }

   public boolean isDetached() {
      return this.detached.get();
   }

   public LocalSocks5UdsShim shim() {
      return this.shim;
   }

   public JsonObject latestState() {
      return this.latestState.get();
   }

   public JsonObject latestGatewayStatus() {
      return this.latestGateway.get();
   }

   public JsonObject latestRoster() {
      return this.latestRoster.get();
   }

   public JsonObject latestProfiles() {
      return this.latestProfiles.get();
   }

   public JsonObject latestAccounts() {
      return this.latestAccounts.get();
   }

   /** Non-blocking background roster refresh (throttled to 2.5s) keeping Teams/HUD caches fresh. */
   public void refreshRosterAsync() {
      this.scheduleRosterRefresh(false);
   }

   private void scheduleRosterRefresh(boolean force) {
      boolean effectiveForce = force;
      while (true) {
         if (!this.isConnected()) {
            return;
         }
         long now = System.nanoTime();
         long prev = this.lastRosterRefreshNanos;
         if (!effectiveForce && prev != 0L && now - prev < ROSTER_REFRESH_COOLDOWN_NANOS) {
            return;
         }
         if (!this.rosterRefreshInFlight.compareAndSet(false, true)) {
            if (effectiveForce) {
               this.rosterRefreshPending.set(true);
               // Iterative re-check avoids lost wakeup with O(1) stack depth if worker just cleared in-flight.
               if (!this.rosterRefreshInFlight.get() && this.rosterRefreshPending.getAndSet(false)) {
                  continue;
               }
            }
            return;
         }
         this.rosterRefreshPending.set(false);
         Runnable task = () -> {
            try {
               if (this.isConnected()) {
                  this.multiRoster();
               }
            } catch (Throwable ignored) {
            } finally {
               this.rosterRefreshInFlight.set(false);
               if (this.rosterRefreshPending.getAndSet(false) && this.isConnected()) {
                  this.scheduleRosterRefresh(true);
               }
            }
         };
         if (tryExecuteBackground(task)) {
            this.lastRosterRefreshNanos = now;
         } else {
            this.rosterRefreshInFlight.set(false);
            if (effectiveForce) {
               this.rosterRefreshPending.set(false);
            }
         }
         return;
      }
   }

   /** Non-blocking background refresh for Brigadier tab-completion caches (throttled to 3s). */
   public void refreshTabCachesAsync() {
      if (!this.isConnected()) {
         return;
      }
      long now = System.nanoTime();
      long prev = this.lastTabCacheRefreshNanos;
      if (prev != 0L && now - prev < TAB_CACHE_REFRESH_COOLDOWN_NANOS) {
         return;
      }
      if (!this.tabCacheRefreshInFlight.compareAndSet(false, true)) {
         return;
      }
      Runnable task = () -> {
         try {
            if (this.isConnected()) {
               try {
                  this.multiRoster();
               } catch (Throwable ignored) {
               }
               try {
                  this.profileList();
               } catch (Throwable ignored) {
               }
               try {
                  this.accountList();
               } catch (Throwable ignored) {
               }
            }
         } finally {
            this.tabCacheRefreshInFlight.set(false);
         }
      };
      if (tryExecuteBackground(task)) {
         this.lastTabCacheRefreshNanos = now;
      } else {
         this.tabCacheRefreshInFlight.set(false);
      }
   }

   /**
    * PanicMode helper: cancels all active headless Rust macro runs (both POV and non-POV) and
    * stops all running dynamic headless bots on a dedicated daemon thread (never queued behind
    * slow RPCs on {@link #backgroundExecutor()}), without spawning an inactive daemon or tearing
    * down the active-account gateway (so a pinned main-account connection stays intact). Static
    * {@code config.toml} Tazzyronth workers remain governed by the persistent daemon configuration.
    */
   public void panicStopBotsAsync() {
      if (!this.isConnected()) {
         return;
      }
      if (!this.panicStopInFlight.compareAndSet(false, true)) {
         this.panicStopPending.set(true);
         if (!this.panicStopInFlight.get() && this.panicStopPending.getAndSet(false)) {
            this.startPanicStopThreadIfAvailable();
         }
         return;
      }
      this.startPanicStopThread();
   }

   private void startPanicStopThreadIfAvailable() {
      if (this.isConnected() && this.panicStopInFlight.compareAndSet(false, true)) {
         this.startPanicStopThread();
      }
   }

   private void startPanicStopThread() {
      this.panicStopPending.set(false);
      Thread panicThread = new Thread(() -> {
         try {
            do {
               this.panicStopPending.set(false);
               if (!this.isConnected()) {
                  return;
               }
               try {
                  this.macroCancel(null);
               } catch (Throwable ignored) {
               }
               try {
                  if (this.isConnected()) {
                     this.multiStop(null);
                  }
               } catch (Throwable ignored) {
               }
               try {
                  if (this.isConnected()) {
                     this.multiRoster();
                  }
               } catch (Throwable ignored) {
               }
            } while (this.panicStopPending.getAndSet(false) && this.isConnected());
         } finally {
            this.panicStopInFlight.set(false);
            if (this.panicStopPending.getAndSet(false) && this.isConnected()) {
               this.startPanicStopThreadIfAvailable();
            }
         }
      }, "tazzyronth-stop-" + BG_THREAD_SEQ.getAndIncrement());
      panicThread.setDaemon(true);
      panicThread.start();
   }

   public int onlineBotCount() {
      return this.onlineBotCount.get();
   }

   public Path activeSocketPath() {
      return this.activeSocketPath;
   }

   public Path activeGatewaySocketPath() {
      return this.activeGatewaySocketPath;
   }

   public String activeGatewayToken() {
      return this.activeGatewayToken;
   }

   public JsonObject ensureConnected() throws IOException {
      return this.connectOrStart(defaultDataDir(), null);
   }

   public JsonObject connectOrStart(Path dataDir, Path explicitSocket) throws IOException {
      synchronized (this.lifecycleLock) {
         if (this.isConnected()) {
            return this.latestState.get();
         }
         this.cleanupDisconnectedLocked();

         Path normalizedDir = dataDir.toAbsolutePath().normalize();
         Path sockPath = explicitSocket;
         if (sockPath == null) {
            String propSock = System.getProperty(SOCKET_PROPERTY);
            if (propSock != null && !propSock.isBlank()) {
               sockPath = Path.of(propSock).toAbsolutePath().normalize();
            } else {
               sockPath = normalizedDir.resolve("tazzyronth.sock");
            }
         }

         MultiIpcClient conn = tryConnect(sockPath);
         boolean launched = false;
         Process proc = null;
         if (conn == null) {
            if (explicitSocket != null) {
               throw new IOException("No tazzyronth daemon listening on explicit socket " + explicitSocket);
            }
            Path bin = MultiDaemonBinary.resolveOrExtract(normalizedDir);
            Files.createDirectories(normalizedDir);
            setPosixPermissionsQuietly(normalizedDir, DIR_0700);
            Path logFile = normalizedDir.resolve("daemon.log");
            preparePrivateLogFile(logFile);
            long myPid = ProcessHandle.current().pid();
            ProcessBuilder pb = new ProcessBuilder(
               bin.toString(),
               "serve",
               "--data-dir",
               normalizedDir.toString(),
               "--client-pid",
               Long.toString(myPid)
            );
            pb.directory(normalizedDir.toFile());
            pb.redirectOutput(ProcessBuilder.Redirect.appendTo(logFile.toFile()));
            pb.redirectError(ProcessBuilder.Redirect.appendTo(logFile.toFile()));
            proc = pb.start();
            launched = true;

            long deadline = System.nanoTime() + SPAWN_WAIT.toNanos();
            while (System.nanoTime() < deadline) {
               if (!proc.isAlive()) {
                  throw new IOException("tazzyronth sidecar exited early (code " + proc.exitValue() + "); check " + logFile);
               }
               conn = tryConnect(sockPath);
               if (conn != null) {
                  break;
               }
               try {
                  Thread.sleep(50L);
               } catch (InterruptedException e) {
                  Thread.currentThread().interrupt();
                  proc.destroyForcibly();
                  throw new IOException("Interrupted waiting for tazzyronth sidecar", e);
               }
            }
            if (conn == null) {
               proc.destroyForcibly();
               throw new IOException("Timed out waiting for tazzyronth socket at " + sockPath);
            }
         }

         LocalSocks5UdsShim newShim = null;
         try {
            JsonObject helloParams = new JsonObject();
            helloParams.addProperty("protocol", 1);
            helloParams.addProperty("client", "tazzyronth-fabric");
            helloParams.addProperty("pid", ProcessHandle.current().pid());
            helloParams.addProperty("mc", "26.3");
            JsonObject hello = conn.request("hello", helloParams, DEFAULT_TIMEOUT);

            String gwSockStr = hello.get("gateway_socket").getAsString();
            String gwToken = hello.get("gateway_token").getAsString();
            Path gwPath = Path.of(gwSockStr);
            if (!gwPath.isAbsolute()) {
               gwPath = normalizedDir.resolve(gwPath).normalize();
            }
            newShim = new LocalSocks5UdsShim(gwPath, gwToken);

            // Populate hello snapshot telemetry BEFORE subscribing so a live event arriving during
            // `subscribe` is never overwritten by the older `hello` snapshot, and BEFORE publishing
            // volatile `this.client` so concurrent `isConnected()` / `checkConnectAllowed()` readers
            // never see an uninitialized gateway.
            this.detached.set(hello.has("detached") && hello.get("detached").isJsonPrimitive() && hello.get("detached").getAsBoolean());
            if (hello.has("state") && hello.get("state").isJsonObject()) {
               this.latestState.set(hello.getAsJsonObject("state"));
            }
            if (hello.has("gateway") && hello.get("gateway").isJsonObject()) {
               JsonObject helloGw = hello.getAsJsonObject("gateway");
               this.latestGateway.set(helloGw);
               dev.tazzyronth.accounts.ActiveAccountRouteState.getInstance().updateFromGatewayStatus(helloGw);
            }

            final MultiIpcClient connectedClient = conn;
            conn.addEventListener(this::onEvent);
            conn.addDisconnectListener(cause -> this.onClientDisconnected(connectedClient, cause));
            conn.subscribe(List.of("*"), DEFAULT_TIMEOUT);

            this.spawnedProcess = proc;
            this.spawnedByUs = launched;
            this.activeDataDir = normalizedDir;
            this.activeSocketPath = sockPath;
            this.activeGatewaySocketPath = gwPath;
            this.activeGatewayToken = gwToken;
            this.shim = newShim;
            this.client = conn;
            return hello;
         } catch (Throwable t) {
            if (newShim != null) {
               newShim.close();
            }
            conn.close();
            if (proc != null) {
               proc.destroyForcibly();
            }
            if (t instanceof IOException io) {
               throw io;
            }
            throw new IOException("Failed initializing tazzyronth IPC session", t);
         }
      }
   }

   public JsonObject ping() throws IOException {
      return this.requireClient().request("ping", null, DEFAULT_TIMEOUT);
   }

   public JsonObject refreshState() throws IOException {
      JsonObject state = this.requireClient().request("state", null, DEFAULT_TIMEOUT);
      this.latestState.set(state);
      if (state.has("gateway") && state.get("gateway").isJsonObject()) {
         this.latestGateway.set(state.getAsJsonObject("gateway"));
      }
      return state;
   }

   public JsonObject activity(String category, String worker, Long before, String query) throws IOException {
      JsonObject p = new JsonObject();
      if (category != null) {
         p.addProperty("category", category);
      }
      if (worker != null) {
         p.addProperty("worker", worker);
      }
      if (before != null) {
         p.addProperty("before", before);
      }
      if (query != null) {
         p.addProperty("q", query);
      }
      return this.requireClient().request("activity", p, DEFAULT_TIMEOUT);
   }

   public JsonObject locate(String worker) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("worker", worker);
      return this.requireClient().request("locate", p, DEFAULT_TIMEOUT);
   }

   public String command(String line) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("line", line);
      JsonObject res = this.requireClient().request("command", p, Duration.ofSeconds(30));
      return res.has("output") ? res.get("output").getAsString() : "";
   }

   public JsonObject exec(String worker, String command) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("worker", worker);
      p.addProperty("command", command);
      return this.requireClient().request("exec", p, Duration.ofSeconds(35));
   }

   public JsonObject complete(String worker, String text) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("worker", worker);
      p.addProperty("text", text);
      return this.requireClient().request("complete", p, Duration.ofSeconds(6));
   }

   public JsonObject gatewayStatus() throws IOException {
      JsonObject st = this.requireClient().request("gateway_status", null, DEFAULT_TIMEOUT);
      this.latestGateway.set(st);
      return st;
   }

   public JsonObject setGatewayDirect() throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("mode", "direct");
      JsonObject st = this.requireClient().request("gateway_set_active", p, Duration.ofSeconds(25));
      this.latestGateway.set(st);
      return st;
   }

   public JsonObject setGatewayRoute(String routeId, boolean strictPin, String accountId) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("mode", "route");
      p.addProperty("route_id", routeId);
      p.addProperty("strict_pin", strictPin);
      if (accountId != null && !accountId.isBlank()) {
         p.addProperty("account_id", accountId);
      }
      JsonObject st = this.requireClient().request("gateway_set_active", p, Duration.ofSeconds(25));
      this.latestGateway.set(st);
      return st;
   }

   public void setDetached(boolean value) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("detached", value);
      this.requireClient().request("set_detached", p, DEFAULT_TIMEOUT);
      this.detached.set(value);
   }

   // ---- Phase 2: Dynamic Routes, Egress Pinning & Unified Account Vault RPCs ----

   public JsonObject routeList() throws IOException {
      return this.requireClient().request("route_list", null, DEFAULT_TIMEOUT);
   }

   public JsonObject routeUpsert(
      String id,
      String label,
      String proxyUrl,
      boolean autoCheck,
      String expect,
      String expectFallback,
      boolean allowAnyClientIp,
      boolean probeNow
   ) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("id", id);
      if (label != null) {
         p.addProperty("label", label);
      }
      if (proxyUrl != null && !proxyUrl.isBlank()) {
         p.addProperty("proxy", proxyUrl);
      }
      p.addProperty("auto_check", autoCheck);
      if (expect != null && !expect.isBlank()) {
         p.addProperty("expect", expect);
      }
      if (expectFallback != null && !expectFallback.isBlank()) {
         p.addProperty("expect_fallback", expectFallback);
      }
      p.addProperty("allow_any_client_ip", allowAnyClientIp);
      p.addProperty("probe", probeNow);
      return this.requireClient().request("route_upsert", p, Duration.ofSeconds(30));
   }

   public JsonObject routeDelete(String id) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("id", id);
      return this.requireClient().request("route_delete", p, DEFAULT_TIMEOUT);
   }

   public JsonObject routeProbe(String id) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("id", id);
      return this.requireClient().request("route_probe", p, Duration.ofSeconds(30));
   }

   public JsonObject routeAccept(String id) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("id", id);
      return this.requireClient().request("route_accept", p, Duration.ofSeconds(30));
   }

   public JsonObject egressHistory() throws IOException {
      return this.requireClient().request("egress_history", null, DEFAULT_TIMEOUT);
   }

   public JsonObject egressForget(String address) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("address", address);
      return this.requireClient().request("egress_forget", p, DEFAULT_TIMEOUT);
   }

   public JsonObject accountList() throws IOException {
      MultiIpcClient c = this.requireClient();
      JsonObject res = c.request("account_list", null, DEFAULT_TIMEOUT);
      if (res != null) {
         synchronized (this.lifecycleLock) {
            if (this.client == c) {
               this.latestAccounts.set(res);
            }
         }
      }
      return res;
   }

   public JsonObject accountAddCracked(String username, String label) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("username", username);
      if (label != null && !label.isBlank()) {
         p.addProperty("label", label);
      }
      return this.requireClient().request("account_add_cracked", p, DEFAULT_TIMEOUT);
   }

   public JsonObject accountGenerateCracked(int count, String passwordMode, String sharedPassword) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("count", count);
      if (passwordMode != null && !passwordMode.isBlank()) {
         p.addProperty("password_mode", passwordMode);
      }
      if (sharedPassword != null && !sharedPassword.isBlank()) {
         p.addProperty("shared_password", sharedPassword);
      }
      return this.requireClient().request("account_generate_cracked", p, Duration.ofSeconds(15));
   }

   public JsonObject accountImportLines(String lines) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("lines", lines);
      return this.requireClient().request("account_import_lines", p, Duration.ofSeconds(15));
   }

   public JsonObject accountAddSession(String token, String label) throws IOException {
      return this.accountAddSession(token, label, null);
   }

   public JsonObject accountAddSession(String token, String label, String routeId) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("token", token);
      if (label != null && !label.isBlank()) {
         p.addProperty("label", label);
      }
      if (routeId != null && !routeId.isBlank()) {
         p.addProperty("route_id", routeId);
      }
      return this.requireClient().request("account_add_session", p, Duration.ofSeconds(25));
   }

   public JsonObject accountAddAltening(String token, String label) throws IOException {
      return this.accountAddAltening(token, label, null);
   }

   public JsonObject accountAddAltening(String token, String label, String routeId) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("token", token);
      if (label != null && !label.isBlank()) {
         p.addProperty("label", label);
      }
      if (routeId != null && !routeId.isBlank()) {
         p.addProperty("route_id", routeId);
      }
      return this.requireClient().request("account_add_altening", p, Duration.ofSeconds(25));
   }

   public JsonObject accountOAuthStart() throws IOException {
      return this.accountOAuthStart(null);
   }

   public JsonObject accountOAuthStart(String routeId) throws IOException {
      JsonObject p = new JsonObject();
      if (routeId != null && !routeId.isBlank()) {
         p.addProperty("route_id", routeId);
      }
      return this.requireClient().request("account_oauth_start", p, Duration.ofSeconds(15));
   }

   public JsonObject accountOAuthCancel(String sessionId) throws IOException {
      JsonObject p = new JsonObject();
      if (sessionId != null && !sessionId.isBlank()) {
         p.addProperty("session_id", sessionId);
      }
      return this.requireClient().request("account_oauth_cancel", p, DEFAULT_TIMEOUT);
   }

   public JsonObject accountPrismDiscover() throws IOException {
      return this.requireClient().request("account_prism_discover", null, DEFAULT_TIMEOUT);
   }

   public JsonObject accountPrismImport(String profileId) throws IOException {
      JsonObject p = new JsonObject();
      if (profileId != null && !profileId.isBlank()) {
         com.google.gson.JsonArray ids = new com.google.gson.JsonArray();
         ids.add(profileId);
         p.add("ids", ids);
      }
      return this.requireClient().request("account_prism_import", p, Duration.ofSeconds(15));
   }

   public JsonObject accountModrinthDiscover() throws IOException {
      return this.requireClient().request("account_modrinth_discover", null, DEFAULT_TIMEOUT);
   }

   public JsonObject accountModrinthImport(String profileId) throws IOException {
      JsonObject p = new JsonObject();
      if (profileId != null && !profileId.isBlank()) {
         com.google.gson.JsonArray ids = new com.google.gson.JsonArray();
         ids.add(profileId);
         p.add("ids", ids);
      }
      return this.requireClient().request("account_modrinth_import", p, Duration.ofSeconds(15));
   }

   public JsonObject accountRemove(String id) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("id", id);
      return this.requireClient().request("account_remove", p, DEFAULT_TIMEOUT);
   }

   public JsonObject accountRename(String id, String username, String label) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("id", id);
      if (username != null && !username.isBlank()) {
         p.addProperty("username", username);
      }
      if (label != null) {
         p.addProperty("label", label);
      }
      return this.requireClient().request("account_rename", p, DEFAULT_TIMEOUT);
   }

   public JsonObject accountCheck(String id) throws IOException {
      JsonObject p = new JsonObject();
      if (id != null && !id.isBlank()) {
         p.addProperty("id", id);
      }
      return this.requireClient().request("account_check", p, Duration.ofSeconds(45));
   }

   public JsonObject accountClearExpired() throws IOException {
      return this.requireClient().request("account_clear_expired", null, DEFAULT_TIMEOUT);
   }

   public JsonObject accountSetPin(String id, String pinMode, String routeId) throws IOException {
      return this.accountSetPin(id, pinMode, routeId, true);
   }

   public JsonObject accountSetPin(String id, String pinMode, String routeId, boolean verify) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("id", id);
      p.addProperty("pin_mode", pinMode);
      p.addProperty("verify", verify);
      if (routeId != null && !routeId.isBlank()) {
         p.addProperty("route_id", routeId);
      }
      JsonObject res = this.requireClient().request("account_set_pin", p, DEFAULT_TIMEOUT);
      if (res.has("gateway") && res.get("gateway").isJsonObject()) {
         this.latestGateway.set(res.getAsJsonObject("gateway"));
      }
      return res;
   }

   public JsonObject accountClaimManual(String id) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("id", id);
      JsonObject res = this.requireClient().request("account_claim_manual", p, Duration.ofSeconds(40));
      if (res.has("gateway") && res.get("gateway").isJsonObject()) {
         this.latestGateway.set(res.getAsJsonObject("gateway"));
      }
      return res;
   }

   public JsonObject accountReleaseManual() throws IOException {
      return this.accountReleaseManual(true);
   }

   public JsonObject accountReleaseManual(boolean releaseWorker) throws IOException {
      return this.accountReleaseManual(null, releaseWorker);
   }

   public JsonObject accountReleaseManual(String accountId, boolean releaseWorker) throws IOException {
      JsonObject p = new JsonObject();
      if (accountId != null && !accountId.isBlank()) {
         p.addProperty("id", accountId);
      }
      p.addProperty("release_worker", releaseWorker);
      JsonObject res = this.requireClient().request("account_release_manual", p, Duration.ofSeconds(15));
      if (res.has("gateway") && res.get("gateway").isJsonObject()) {
         this.latestGateway.set(res.getAsJsonObject("gateway"));
      }
      return res;
   }

   public JsonObject accountExportToken(String id) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("id", id);
      return this.requireClient().request("account_export_token", p, DEFAULT_TIMEOUT);
   }

   // ---- Phase 3: Multi Profiles, Dynamic Fleet Console, Chat & Diagnostics ----

   public JsonObject profileList() throws IOException {
      MultiIpcClient c = this.requireClient();
      JsonObject res = c.request("profile_list", null, DEFAULT_TIMEOUT);
      if (res != null) {
         synchronized (this.lifecycleLock) {
            if (this.client == c) {
               this.latestProfiles.set(res);
            }
         }
      }
      return res;
   }

   public JsonObject profileUpsert(JsonObject profileParams) throws IOException {
      return this.requireClient().request("profile_upsert", profileParams, DEFAULT_TIMEOUT);
   }

   public JsonObject profileDelete(String id) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("id", id);
      return this.requireClient().request("profile_delete", p, DEFAULT_TIMEOUT);
   }

   public JsonObject multiRoster() throws IOException {
      MultiIpcClient c = this.requireClient();
      JsonObject res = c.request("multi_roster", null, DEFAULT_TIMEOUT);
      if (res != null) {
         synchronized (this.lifecycleLock) {
            if (this.client == c) {
               this.latestRoster.set(res);
               if (res.has("online") && !res.get("online").isJsonNull()) {
                  this.onlineBotCount.set(res.get("online").getAsInt());
               }
            }
         }
      }
      return res;
   }

   public JsonObject multiStart(JsonObject startParams) throws IOException {
      return this.requireClient().request("multi_start", startParams, Duration.ofSeconds(30));
   }

   public JsonObject multiStop(Collection<String> botIds) throws IOException {
      JsonObject p = new JsonObject();
      if (botIds != null && !botIds.isEmpty()) {
         JsonArray arr = new JsonArray();
         for (String id : botIds) {
            arr.add(id);
         }
         p.add("bot_ids", arr);
      }
      return this.requireClient().request("multi_stop", p, DEFAULT_TIMEOUT);
   }

   public JsonObject multiBotDisconnect(String botId) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("bot", botId);
      return this.requireClient().request("multi_bot_disconnect", p, DEFAULT_TIMEOUT);
   }

   public JsonObject multiBotReconnect(String botId) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("bot", botId);
      return this.requireClient().request("multi_bot_reconnect", p, Duration.ofSeconds(30));
   }

   public JsonObject multiBroadcast(String text, Collection<String> botIds, int staggerMs) throws IOException {
      return this.multiBroadcast(text, botIds, staggerMs, botIds == null || botIds.isEmpty());
   }

   public JsonObject multiBroadcast(String text, Collection<String> botIds, int staggerMs, boolean broadcastAll) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("text", text);
      p.addProperty("stagger_ms", staggerMs);
      p.addProperty("all", broadcastAll);
      JsonArray arr = new JsonArray();
      if (botIds != null) {
         for (String id : botIds) {
            if (id != null && !id.isBlank()) {
               arr.add(id);
            }
         }
      }
      if (!broadcastAll || !arr.isEmpty()) {
         p.add("bots", arr);
      }
      return this.requireClient().request("multi_broadcast", p, Duration.ofSeconds(30));
   }

   public JsonObject multiChatHistory(int limit, String botFilter, String query) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("limit", limit);
      if (botFilter != null && !botFilter.isBlank()) {
         p.addProperty("bot", botFilter);
      }
      if (query != null && !query.isBlank()) {
         p.addProperty("q", query);
      }
      return this.requireClient().request("multi_chat_history", p, DEFAULT_TIMEOUT);
   }

   public JsonObject multiProbeRoutes() throws IOException {
      return this.requireClient().request("multi_probe_routes", null, Duration.ofSeconds(35));
   }

   public JsonObject multiDiagnostics() throws IOException {
      return this.requireClient().request("multi_diagnostics", null, DEFAULT_TIMEOUT);
   }

   // ---- Phase 4: Remote Bot GUI & Synchronized Shared GUI ----

   public JsonObject guiState(List<String> bots) throws IOException {
      JsonObject p = new JsonObject();
      if (bots != null && bots.size() == 1) {
         p.addProperty("bot", bots.getFirst());
      } else if (bots != null && !bots.isEmpty()) {
         JsonArray arr = new JsonArray();
         for (String b : bots) {
            arr.add(b);
         }
         p.add("bots", arr);
      }
      return this.requireClient().request("gui_state", p, DEFAULT_TIMEOUT);
   }

   public JsonObject guiClick(List<String> bots, String action, Integer slot, Integer hotbar, String matchItem, String matchName) throws IOException {
      JsonObject p = buildGuiTargets(bots);
      p.addProperty("action", action);
      if (slot != null) {
         p.addProperty("slot", slot);
      }
      if (hotbar != null) {
         p.addProperty("hotbar", hotbar);
      }
      if (matchItem != null && !matchItem.isBlank()) {
         p.addProperty("match_item", matchItem);
      }
      if (matchName != null && !matchName.isBlank()) {
         p.addProperty("match_name", matchName);
      }
      return this.requireClient().request("gui_click", p, DEFAULT_TIMEOUT);
   }

   public JsonObject guiButton(List<String> bots, int buttonId) throws IOException {
      JsonObject p = buildGuiTargets(bots);
      p.addProperty("button_id", buttonId);
      return this.requireClient().request("gui_button", p, DEFAULT_TIMEOUT);
   }

   public JsonObject guiRename(List<String> bots, String name) throws IOException {
      JsonObject p = buildGuiTargets(bots);
      p.addProperty("name", name == null ? "" : name);
      return this.requireClient().request("gui_rename", p, DEFAULT_TIMEOUT);
   }

   public JsonObject guiBeacon(List<String> bots, Integer primary, Integer secondary) throws IOException {
      JsonObject p = buildGuiTargets(bots);
      if (primary != null) {
         p.addProperty("primary", primary);
      }
      if (secondary != null) {
         p.addProperty("secondary", secondary);
      }
      return this.requireClient().request("gui_beacon", p, DEFAULT_TIMEOUT);
   }

   public JsonObject guiTrade(List<String> bots, int index) throws IOException {
      JsonObject p = buildGuiTargets(bots);
      p.addProperty("index", index);
      return this.requireClient().request("gui_trade", p, DEFAULT_TIMEOUT);
   }

   public JsonObject guiClose(List<String> bots, boolean withoutPacket) throws IOException {
      JsonObject p = buildGuiTargets(bots);
      p.addProperty("without_packet", withoutPacket);
      return this.requireClient().request("gui_close", p, DEFAULT_TIMEOUT);
   }

   public JsonObject guiHotbar(List<String> bots, int slot) throws IOException {
      JsonObject p = buildGuiTargets(bots);
      p.addProperty("slot", slot);
      return this.requireClient().request("gui_hotbar", p, DEFAULT_TIMEOUT);
   }

   public JsonObject guiUseHeld(List<String> bots) throws IOException {
      JsonObject p = buildGuiTargets(bots);
      return this.requireClient().request("gui_use_held", p, DEFAULT_TIMEOUT);
   }

   // ---- Phase 5: Auto-Login, Auto-Accept/Responders, Packet Policy, Quick Actions & Map Viewer ----

   public JsonObject profileUpdatePolicy(
      String profileId,
      Boolean autoLoginEnabled,
      String autoLoginPassword,
      JsonObject autoAccept,
      JsonObject packetPolicy,
      JsonArray quickActions,
      Boolean captchaEnabled
   ) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("id", profileId);
      if (autoLoginEnabled != null) {
         p.addProperty("auto_login_enabled", autoLoginEnabled);
      }
      if (autoLoginPassword != null && !autoLoginPassword.isBlank()) {
         p.addProperty("auto_login_password", autoLoginPassword);
      }
      if (autoAccept != null) {
         p.add("auto_accept", autoAccept);
      }
      if (packetPolicy != null) {
         p.add("packet_policy", packetPolicy);
      }
      if (quickActions != null) {
         p.add("quick_actions", quickActions);
      }
      if (captchaEnabled != null) {
         p.addProperty("captcha_enabled", captchaEnabled);
      }
      return this.requireClient().request("profile_update_policy", p, DEFAULT_TIMEOUT);
   }

   public JsonObject multiArmAutoAccept(String scope, boolean armed, long durationSecs) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("scope", scope == null || scope.isBlank() ? "all" : scope);
      p.addProperty("armed", armed);
      p.addProperty("duration_secs", durationSecs);
      return this.requireClient().request("multi_arm_auto_accept", p, DEFAULT_TIMEOUT);
   }

   public JsonObject multiPolicyStatus() throws IOException {
      return this.requireClient().request("multi_policy_status", null, DEFAULT_TIMEOUT);
   }

   public JsonObject multiLoginPrompts() throws IOException {
      return this.requireClient().request("multi_login_prompts", null, DEFAULT_TIMEOUT);
   }

   public JsonObject multiSubmitLoginPassword(
      String worker,
      String password,
      String mode,
      boolean saveToAccount,
      boolean saveToProfile
   ) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("worker", worker);
      p.addProperty("password", password);
      p.addProperty("mode", mode == null || mode.isBlank() ? "login" : mode);
      p.addProperty("save_to_account", saveToAccount);
      p.addProperty("save_to_profile", saveToProfile);
      return this.requireClient().request("multi_submit_login_password", p, DEFAULT_TIMEOUT);
   }

   public JsonObject multiQuickAction(String profileId, Integer slotIndex, JsonArray steps, List<String> workers) throws IOException {
      return this.multiQuickAction(profileId, slotIndex, steps, workers, workers == null || workers.isEmpty());
   }

   public JsonObject multiQuickAction(String profileId, Integer slotIndex, JsonArray steps, List<String> workers, boolean runAll) throws IOException {
      JsonObject p = new JsonObject();
      if (profileId != null && !profileId.isBlank()) {
         p.addProperty("profile_id", profileId);
      }
      if (slotIndex != null) {
         p.addProperty("slot_index", slotIndex);
      }
      if (steps != null) {
         p.add("steps", steps);
      }
      p.addProperty("all", runAll);
      JsonArray arr = new JsonArray();
      if (workers != null) {
         for (String w : workers) {
            if (w != null && !w.isBlank()) {
               arr.add(w);
            }
         }
      }
      if (!runAll || !arr.isEmpty()) {
         p.add("workers", arr);
      }
      return this.requireClient().request("multi_quick_action", p, Duration.ofSeconds(30));
   }

   public JsonObject multiMapList() throws IOException {
      return this.requireClient().request("multi_map_list", null, DEFAULT_TIMEOUT);
   }

   public JsonObject multiMapGet(String worker, Integer mapId) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("worker", worker);
      if (mapId != null) {
         p.addProperty("map_id", mapId);
      }
      return this.requireClient().request("multi_map_get", p, DEFAULT_TIMEOUT);
   }

   public JsonObject multiMapClear(String worker) throws IOException {
      JsonObject p = new JsonObject();
      if (worker != null && !worker.isBlank()) {
         p.addProperty("worker", worker);
      }
      return this.requireClient().request("multi_map_clear", p, DEFAULT_TIMEOUT);
   }

   // ---- Phase 6: Tazzyronth Automation Suite (Spawners, Tasks, Proximity, Economy) ----

   public JsonObject taskList() throws IOException {
      return this.requireClient().request("task_list", null, DEFAULT_TIMEOUT);
   }

   public JsonObject taskUpsert(JsonObject spec) throws IOException {
      return this.requireClient().request("task_upsert", spec, DEFAULT_TIMEOUT);
   }

   public JsonObject taskDelete(String id) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("id", id);
      return this.requireClient().request("task_delete", p, DEFAULT_TIMEOUT);
   }

   public JsonObject taskStart(String worker, String taskId) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("worker", worker);
      p.addProperty("task_id", taskId);
      return this.requireClient().request("task_start", p, DEFAULT_TIMEOUT);
   }

   public JsonObject taskStop(String worker) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("worker", worker);
      return this.requireClient().request("task_stop", p, DEFAULT_TIMEOUT);
   }

   public JsonObject farmList() throws IOException {
      return this.requireClient().request("farm_list", null, DEFAULT_TIMEOUT);
   }

   public JsonObject farmAction(String farm, String action, String delay) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("farm", farm);
      p.addProperty("action", action);
      if (delay != null && !delay.isBlank()) {
         p.addProperty("delay", delay);
      }
      return this.requireClient().request("farm_action", p, Duration.ofSeconds(45));
   }

   public JsonObject farmFixture(String farm) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("farm", farm);
      return this.requireClient().request("farm_fixture", p, DEFAULT_TIMEOUT);
   }

   public JsonObject proximitySnapshot() throws IOException {
      return this.requireClient().request("proximity_snapshot", null, DEFAULT_TIMEOUT);
   }

   public JsonObject economySummary() throws IOException {
      return this.requireClient().request("economy_summary", null, DEFAULT_TIMEOUT);
   }

   public JsonObject alertTest(String message) throws IOException {
      JsonObject p = new JsonObject();
      if (message != null && !message.isBlank()) {
         p.addProperty("message", message);
      }
      return this.requireClient().request("alert_test", p, DEFAULT_TIMEOUT);
   }

   // ---- Phase 7: Rust Headless Macro Engine ----

   public JsonObject macroRun(
      List<String> workers,
      JsonArray steps,
      boolean connectIfDown,
      boolean disconnectAfter,
      String server,
      long staggerMs,
      String waitMode,
      long waitMs
   ) throws IOException {
      JsonObject p = new JsonObject();
      if (workers != null && !workers.isEmpty()) {
         JsonArray arr = new JsonArray();
         for (String w : workers) {
            arr.add(w);
         }
         p.add("workers", arr);
      }
      p.add("steps", steps == null ? new JsonArray() : steps);
      p.addProperty("connect_if_down", connectIfDown);
      p.addProperty("disconnect_after", disconnectAfter);
      if (server != null && !server.isBlank()) {
         p.addProperty("server", server);
      }
      p.addProperty("stagger_ms", Math.max(0L, staggerMs));
      p.addProperty("wait_mode", waitMode == null || waitMode.isBlank() ? "until_ready" : waitMode);
      p.addProperty("wait_ms", Math.max(0L, waitMs));
      Duration timeout = "until_ready".equals(waitMode)
         ? Duration.ofMillis(Math.max(65_000L, waitMs + 15_000L))
         : Duration.ofMillis(Math.max(15_000L, waitMs + 5_000L));
      return this.requireClient().request("macro_run", p, timeout);
   }

   public JsonObject macroCancel(String runId) throws IOException {
      JsonObject p = new JsonObject();
      if (runId != null && !runId.isBlank()) {
         p.addProperty("run_id", runId);
      }
      return this.requireClient().request("macro_cancel", p, DEFAULT_TIMEOUT);
   }

   public JsonObject macroStatus(String runId) throws IOException {
      JsonObject p = new JsonObject();
      if (runId != null && !runId.isBlank()) {
         p.addProperty("run_id", runId);
      }
      return this.requireClient().request("macro_status", p, DEFAULT_TIMEOUT);
   }

   // ---- Phase 8: In-World POV / Pilot Mode ----

   public JsonObject pilotStart(String bot) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("bot", bot);
      return this.requireClient().request("pilot_start", p, DEFAULT_TIMEOUT);
   }

   public JsonObject pilotStop(String bot) throws IOException {
      return this.pilotStop(bot, null, DEFAULT_TIMEOUT);
   }

   public JsonObject pilotStop(String bot, Long sessionId) throws IOException {
      return this.pilotStop(bot, sessionId, DEFAULT_TIMEOUT);
   }

   public JsonObject pilotStop(String bot, Long sessionId, Duration timeout) throws IOException {
      JsonObject p = new JsonObject();
      if (bot != null && !bot.isBlank()) {
         p.addProperty("bot", bot);
      }
      if (sessionId != null && sessionId > 0L) {
         p.addProperty("session_id", sessionId);
      }
      return this.requireClient().request("pilot_stop", p, timeout != null ? timeout : DEFAULT_TIMEOUT);
   }

   public JsonObject pilotInput(JsonObject payload) throws IOException {
      return this.requireClient().request("pilot_input", payload == null ? new JsonObject() : payload, Duration.ofSeconds(3));
   }

   public JsonObject pilotAction(JsonObject payload) throws IOException {
      return this.requireClient().request("pilot_action", payload == null ? new JsonObject() : payload, DEFAULT_TIMEOUT);
   }

   public JsonObject pilotEntities(String bot, double radius) throws IOException {
      JsonObject p = new JsonObject();
      p.addProperty("bot", bot);
      p.addProperty("radius", radius);
      return this.requireClient().request("pilot_entities", p, DEFAULT_TIMEOUT);
   }

   public JsonObject pilotStatus() throws IOException {
      return this.requireClient().request("pilot_status", new JsonObject(), DEFAULT_TIMEOUT);
   }

   private static JsonObject buildGuiTargets(List<String> bots) {
      JsonObject p = new JsonObject();
      if (bots != null && !bots.isEmpty()) {
         JsonArray arr = new JsonArray();
         for (String b : bots) {
            arr.add(b);
         }
         p.add("bots", arr);
      }
      return p;
   }

   /**
    * Closes the local IPC connection and loopback shim. Stops the daemon only if spawned by this
    * client and not detached into persistent 24/7 mode.
    */
   public void shutdown() {
      synchronized (this.lifecycleLock) {
         boolean shouldStopDaemon = this.spawnedByUs && !this.detached.get();
         MultiIpcClient c = this.client;
         if (shouldStopDaemon && c != null && c.isOpen()) {
            try {
               JsonObject p = new JsonObject();
               p.addProperty("line", "shutdown");
               c.request("command", p, Duration.ofSeconds(3));
            } catch (IOException ignored) {
            }
         }
         this.cleanupDisconnectedLocked();
         if (shouldStopDaemon && this.spawnedProcess != null) {
            try {
               if (!this.spawnedProcess.waitFor(2, java.util.concurrent.TimeUnit.SECONDS)) {
                  this.spawnedProcess.destroyForcibly();
               }
            } catch (InterruptedException e) {
               Thread.currentThread().interrupt();
               this.spawnedProcess.destroyForcibly();
            }
         }
         this.spawnedProcess = null;
         this.spawnedByUs = false;
         this.latestRoster.set(new JsonObject());
         this.latestProfiles.set(new JsonObject());
         this.latestAccounts.set(new JsonObject());
         this.rosterRefreshPending.set(false);
         this.lastRosterRefreshNanos = 0L;
         this.lastTabCacheRefreshNanos = 0L;
         this.onlineBotCount.set(0);
      }
   }

   private void onClientDisconnected(MultiIpcClient disconnected, Throwable cause) {
      boolean cleared = false;
      synchronized (this.lifecycleLock) {
         if (this.client == disconnected) {
            this.cleanupDisconnectedLocked();
            this.latestGateway.set(new JsonObject());
            this.latestRoster.set(new JsonObject());
            this.latestProfiles.set(new JsonObject());
            this.latestAccounts.set(new JsonObject());
            this.rosterRefreshPending.set(false);
            this.lastRosterRefreshNanos = 0L;
            this.lastTabCacheRefreshNanos = 0L;
            this.activeGatewayToken = null;
            this.onlineBotCount.set(0);
            cleared = true;
         }
      }
      if (cleared) {
         JsonObject data = new JsonObject();
         data.addProperty("reason", cause != null && cause.getMessage() != null ? cause.getMessage() : "daemon disconnected");
         this.onEvent(new MultiIpcEvent("daemon_disconnected", 0L, System.currentTimeMillis(), data));
      }
   }

   private static void setPosixPermissionsQuietly(Path path, Set<PosixFilePermission> perms) {
      try {
         Files.setPosixFilePermissions(path, perms);
      } catch (Throwable ignored) {
      }
   }

   private static void preparePrivateLogFile(Path logFile) {
      try {
         if (Files.exists(logFile) && Files.size(logFile) > MAX_LOG_FILE_BYTES) {
            Path rotated = logFile.resolveSibling("daemon.log.old");
            Files.move(logFile, rotated, java.nio.file.StandardCopyOption.REPLACE_EXISTING);
            setPosixPermissionsQuietly(rotated, FILE_0600);
         }
         if (!Files.exists(logFile)) {
            try {
               Files.createFile(logFile, java.nio.file.attribute.PosixFilePermissions.asFileAttribute(FILE_0600));
            } catch (UnsupportedOperationException e) {
               Files.write(logFile, new byte[0], StandardOpenOption.CREATE_NEW, StandardOpenOption.WRITE);
            }
         }
         setPosixPermissionsQuietly(logFile, FILE_0600);
      } catch (Throwable ignored) {
      }
   }

   private void cleanupDisconnectedLocked() {
      LocalSocks5UdsShim s = this.shim;
      this.shim = null;
      if (s != null) {
         s.close();
      }
      MultiIpcClient c = this.client;
      this.client = null;
      if (c != null) {
         c.close();
      }
   }

   private MultiIpcClient requireClient() throws IOException {
      MultiIpcClient c = this.client;
      if (c == null || !c.isOpen()) {
         throw new IOException("Not connected to tazzyronth daemon");
      }
      return c;
   }

   private void onEvent(MultiIpcEvent ev) {
      if ("gateway".equals(ev.topic()) && ev.data().has("status") && ev.data().get("status").isJsonObject()) {
         this.latestGateway.set(ev.data().getAsJsonObject("status"));
      } else if ("state_changed".equals(ev.topic())
         || "multi_batch".equals(ev.topic())
         || "resync_required".equals(ev.topic())) {
         this.scheduleRosterRefresh(true);
      }
      for (Consumer<MultiIpcEvent> l : this.listeners) {
         try {
            l.accept(ev);
         } catch (Throwable ignored) {
         }
      }
   }

   private static MultiIpcClient tryConnect(Path sockPath) {
      if (sockPath == null || !Files.exists(sockPath)) {
         return null;
      }
      try {
         return MultiIpcClient.connect(sockPath);
      } catch (IOException ignored) {
         return null;
      }
   }
}
