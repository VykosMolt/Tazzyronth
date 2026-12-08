package dev.tazzyronth.ipc;

import com.google.gson.Gson;
import com.google.gson.GsonBuilder;
import com.google.gson.JsonArray;
import com.google.gson.JsonElement;
import com.google.gson.JsonObject;
import com.google.gson.JsonParser;
import java.io.ByteArrayOutputStream;
import java.io.Closeable;
import java.io.IOException;
import java.net.StandardProtocolFamily;
import java.net.UnixDomainSocketAddress;
import java.nio.ByteBuffer;
import java.nio.channels.SelectionKey;
import java.nio.channels.Selector;
import java.nio.channels.SocketChannel;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.time.Duration;
import java.util.List;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ConcurrentLinkedQueue;
import java.util.concurrent.CopyOnWriteArraySet;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicLong;
import java.util.function.Consumer;

/**
 * Full-duplex non-blocking NDJSON RPC & push-event client over a Unix domain socket.
 *
 * <p>Uses a single {@link Selector} event loop so reads and writes never deadlock on NIO's
 * blocking-channel lock.
 */
public final class MultiIpcClient implements Closeable {
   private static final int MAX_LINE_BYTES = 4 * 1024 * 1024;
   private static final Gson GSON = new GsonBuilder().disableHtmlEscaping().create();

   private final SocketChannel channel;
   private final Selector selector;
   private final Thread ioThread;
   private final AtomicBoolean closed = new AtomicBoolean(false);
   private final AtomicLong nextId = new AtomicLong(1L);
   private final ConcurrentLinkedQueue<ByteBuffer> writeQueue = new ConcurrentLinkedQueue<>();
   private final ConcurrentHashMap<Long, CompletableFuture<JsonObject>> pending = new ConcurrentHashMap<>();
   private final CopyOnWriteArraySet<Consumer<MultiIpcEvent>> eventListeners = new CopyOnWriteArraySet<>();
   private final CopyOnWriteArraySet<Consumer<Throwable>> disconnectListeners = new CopyOnWriteArraySet<>();

   private MultiIpcClient(SocketChannel channel, Selector selector) {
      this.channel = channel;
      this.selector = selector;
      this.ioThread = new Thread(this::runLoop, "tazzyronth-ipc");
      this.ioThread.setDaemon(true);
      this.ioThread.start();
   }

   public static MultiIpcClient connect(Path socketPath) throws IOException {
      SocketChannel ch = SocketChannel.open(StandardProtocolFamily.UNIX);
      Selector sel = null;
      try {
         ch.configureBlocking(true);
         ch.connect(UnixDomainSocketAddress.of(socketPath));
         ch.configureBlocking(false);
         sel = Selector.open();
         ch.register(sel, SelectionKey.OP_READ);
         return new MultiIpcClient(ch, sel);
      } catch (Throwable t) {
         if (sel != null) {
            try {
               sel.close();
            } catch (IOException ignored) {
            }
         }
         try {
            ch.close();
         } catch (IOException ignored) {
         }
         if (t instanceof IOException io) {
            throw io;
         }
         throw new IOException("Failed connecting to " + socketPath, t);
      }
   }

   public boolean isOpen() {
      return !this.closed.get() && this.channel.isOpen();
   }

   public void addEventListener(Consumer<MultiIpcEvent> listener) {
      if (listener != null) {
         this.eventListeners.add(listener);
      }
   }

   public void removeEventListener(Consumer<MultiIpcEvent> listener) {
      this.eventListeners.remove(listener);
   }

   public void addDisconnectListener(Consumer<Throwable> listener) {
      if (listener != null) {
         this.disconnectListeners.add(listener);
      }
   }

   public CompletableFuture<JsonObject> requestAsync(String op, JsonObject params) {
      if (this.closed.get()) {
         return CompletableFuture.failedFuture(new IOException("IPC client is closed"));
      }
      long id = this.nextId.getAndIncrement();
      JsonObject req = new JsonObject();
      req.addProperty("id", id);
      req.addProperty("op", op);
      req.add("params", params == null ? new JsonObject() : params);

      byte[] wire = (GSON.toJson(req) + "\n").getBytes(StandardCharsets.UTF_8);
      if (wire.length > MAX_LINE_BYTES) {
         return CompletableFuture.failedFuture(new IOException("IPC request exceeds " + MAX_LINE_BYTES + " bytes"));
      }

      CompletableFuture<JsonObject> future = new CompletableFuture<>();
      this.pending.put(id, future);
      this.writeQueue.add(ByteBuffer.wrap(wire));
      this.selector.wakeup();
      if (this.closed.get() && this.pending.remove(id, future)) {
         future.completeExceptionally(new IOException("IPC client closed"));
      }
      return future;
   }

   public JsonObject request(String op, JsonObject params, Duration timeout) throws IOException {
      if (this.closed.get()) {
         throw new IOException("IPC client is closed");
      }
      if (Thread.currentThread().isInterrupted()) {
         throw new IOException("Interrupted before sending IPC op " + op);
      }
      long id = this.nextId.getAndIncrement();
      JsonObject req = new JsonObject();
      req.addProperty("id", id);
      req.addProperty("op", op);
      req.add("params", params == null ? new JsonObject() : params);

      byte[] wire = (GSON.toJson(req) + "\n").getBytes(StandardCharsets.UTF_8);
      if (wire.length > MAX_LINE_BYTES) {
         throw new IOException("IPC request exceeds " + MAX_LINE_BYTES + " bytes");
      }

      CompletableFuture<JsonObject> future = new CompletableFuture<>();
      this.pending.put(id, future);
      this.writeQueue.add(ByteBuffer.wrap(wire));
      this.selector.wakeup();
      if (this.closed.get() && this.pending.remove(id, future)) {
         throw new IOException("IPC client closed");
      }
      try {
         return future.get(Math.max(100L, timeout.toMillis()), TimeUnit.MILLISECONDS);
      } catch (InterruptedException e) {
         this.pending.remove(id, future);
         Thread.currentThread().interrupt();
         throw new IOException("Interrupted waiting for IPC op " + op, e);
      } catch (TimeoutException e) {
         this.pending.remove(id, future);
         throw new IOException("IPC op " + op + " timed out after " + timeout.toMillis() + " ms", e);
      } catch (ExecutionException e) {
         Throwable cause = e.getCause();
         if (cause instanceof IOException io) {
            throw io;
         }
         throw new IOException("IPC op " + op + " failed: " + (cause == null ? e.getMessage() : cause.getMessage()), cause);
      }
   }

   public JsonObject subscribe(List<String> topics, Duration timeout) throws IOException {
      JsonObject params = new JsonObject();
      JsonArray arr = new JsonArray();
      for (String t : topics) {
         arr.add(t);
      }
      params.add("topics", arr);
      return this.request("subscribe", params, timeout);
   }

   private void runLoop() {
      ByteBuffer readBuf = ByteBuffer.allocate(16384);
      ByteArrayOutputStream lineBuf = new ByteArrayOutputStream(1024);
      Throwable failure = null;
      try {
         SelectionKey key = this.channel.keyFor(this.selector);
         while (!this.closed.get()) {
            if (key != null && key.isValid()) {
               int ops = SelectionKey.OP_READ | (this.writeQueue.isEmpty() ? 0 : SelectionKey.OP_WRITE);
               if (key.interestOps() != ops) {
                  key.interestOps(ops);
               }
            }
            this.selector.select();
            if (this.closed.get()) {
               break;
            }
            var it = this.selector.selectedKeys().iterator();
            while (it.hasNext()) {
               SelectionKey sk = it.next();
               it.remove();
               if (!sk.isValid()) {
                  continue;
               }
               if (sk.isWritable()) {
                  this.flushWrites();
               }
               if (sk.isReadable()) {
                  readBuf.clear();
                  int n = this.channel.read(readBuf);
                  if (n < 0) {
                     throw new IOException("IPC peer closed connection");
                  }
                  if (n > 0) {
                     readBuf.flip();
                     while (readBuf.hasRemaining()) {
                        byte b = readBuf.get();
                        if (b == '\n') {
                           String line = lineBuf.toString(StandardCharsets.UTF_8);
                           lineBuf.reset();
                           this.handleLine(line);
                        } else {
                           if (lineBuf.size() >= MAX_LINE_BYTES) {
                              throw new IOException("Incoming IPC frame exceeded " + MAX_LINE_BYTES + " bytes");
                           }
                           lineBuf.write(b);
                        }
                     }
                  }
               }
            }
         }
      } catch (Throwable t) {
         if (!this.closed.get()) {
            failure = t;
         }
      } finally {
         this.closeInternal(failure);
      }
   }

   private void flushWrites() throws IOException {
      while (true) {
         ByteBuffer head = this.writeQueue.peek();
         if (head == null) {
            return;
         }
         this.channel.write(head);
         if (head.hasRemaining()) {
            return;
         }
         this.writeQueue.poll();
      }
   }

   private void handleLine(String raw) {
      String trimmed = raw.trim();
      if (trimmed.isEmpty()) {
         return;
      }
      JsonObject obj;
      try {
         JsonElement parsed = JsonParser.parseString(trimmed);
         if (!parsed.isJsonObject()) {
            return;
         }
         obj = parsed.getAsJsonObject();
      } catch (RuntimeException ignored) {
         return;
      }

      if (obj.has("ok") && obj.get("ok").isJsonPrimitive()) {
         if (obj.has("id") && obj.get("id").isJsonPrimitive()) {
            long id = obj.get("id").getAsLong();
            CompletableFuture<JsonObject> fut = this.pending.remove(id);
            if (fut != null) {
               if (obj.get("ok").getAsBoolean()) {
                  JsonElement res = obj.get("result");
                  fut.complete(res != null && res.isJsonObject() ? res.getAsJsonObject() : new JsonObject());
               } else {
                  JsonObject err = obj.has("error") && obj.get("error").isJsonObject() ? obj.getAsJsonObject("error") : null;
                  String code = err != null && err.has("code") && err.get("code").isJsonPrimitive() ? err.get("code").getAsString() : "error";
                  String msg = err != null && err.has("message") && err.get("message").isJsonPrimitive() ? err.get("message").getAsString() : "IPC request failed";
                  fut.completeExceptionally(new MultiIpcException(code, msg));
               }
            }
            return;
         }
         // Protocol-level error frame with `"id": null` — fail fast any sole/oldest pending waiter.
         if (!obj.get("ok").getAsBoolean() && !this.pending.isEmpty()) {
            JsonObject err = obj.has("error") && obj.get("error").isJsonObject() ? obj.getAsJsonObject("error") : null;
            String code = err != null && err.has("code") && err.get("code").isJsonPrimitive() ? err.get("code").getAsString() : "error";
            String msg = err != null && err.has("message") && err.get("message").isJsonPrimitive() ? err.get("message").getAsString() : "IPC protocol error";
            MultiIpcException ex = new MultiIpcException(code, msg);
            Long lowestKey = null;
            for (Long k : this.pending.keySet()) {
               if (lowestKey == null || k < lowestKey) {
                  lowestKey = k;
               }
            }
            if (lowestKey != null) {
               CompletableFuture<JsonObject> fut = this.pending.remove(lowestKey);
               if (fut != null) {
                  fut.completeExceptionally(ex);
               }
            }
            return;
         }
      }

      if (obj.has("event") && obj.get("event").isJsonPrimitive()) {
         String topic = obj.get("event").getAsString();
         long seq = obj.has("seq") && obj.get("seq").isJsonPrimitive() ? obj.get("seq").getAsLong() : 0L;
         long ts = obj.has("ts_ms") && obj.get("ts_ms").isJsonPrimitive() ? obj.get("ts_ms").getAsLong() : System.currentTimeMillis();
         JsonObject data = obj.has("data") && obj.get("data").isJsonObject() ? obj.getAsJsonObject("data") : new JsonObject();
         MultiIpcEvent event = new MultiIpcEvent(topic, seq, ts, data);
         for (Consumer<MultiIpcEvent> listener : this.eventListeners) {
            try {
               listener.accept(event);
            } catch (Throwable ignored) {
            }
         }
      }
   }

   @Override
   public void close() {
      this.closeInternal(null);
   }

   private void closeInternal(Throwable cause) {
      if (!this.closed.compareAndSet(false, true)) {
         return;
      }
      this.selector.wakeup();
      try {
         this.channel.close();
      } catch (IOException ignored) {
      }
      try {
         this.selector.close();
      } catch (IOException ignored) {
      }
      IOException err = cause instanceof IOException io
         ? io
         : new IOException(cause == null ? "IPC client closed" : "IPC disconnected: " + cause.getMessage(), cause);
      for (var entry : this.pending.entrySet()) {
         if (this.pending.remove(entry.getKey(), entry.getValue())) {
            entry.getValue().completeExceptionally(err);
         }
      }
      if (cause != null) {
         for (Consumer<Throwable> listener : this.disconnectListeners) {
            try {
               listener.accept(cause);
            } catch (Throwable ignored) {
            }
         }
      }
   }

   public static final class MultiIpcException extends IOException {
      private final String code;

      public MultiIpcException(String code, String message) {
         super(code + ": " + message);
         this.code = code;
      }

      public String code() {
         return this.code;
      }
   }
}
