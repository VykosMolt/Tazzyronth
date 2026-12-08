package dev.tazzyronth.accounts;

import dev.tazzyronth.ipc.LocalSocks5UdsShim;
import dev.tazzyronth.ipc.MultiDaemonManager;
import dev.tazzyronth.ipc.MultiIpcEvent;
import dev.tazzyronth.TazzyProxyEndpoint;
import dev.tazzyronth.TazzyProxyType;
import com.google.gson.JsonElement;
import com.google.gson.JsonObject;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.Proxy;
import java.net.ProxySelector;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.util.UUID;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicReference;
import net.minecraft.client.Minecraft;
import net.minecraft.client.User;

/**
 * Tracks the active in-game interactive account and its per-account IP-pinning route state.
 *
 * <p>When an account has {@code pin_mode} set to {@code proxy} or {@code strict_pin}, all
 * client network traffic (game connections, server status pings, Mojang auth/skins, resource
 * pack downloads, ViaFabricPlus protocol detection) is routed through the Rust daemon's
 * fail-closed local SOCKS5 gateway with remote DNS ({@code ATYP=3}). If the daemon or pinned
 * route becomes unavailable, connections fail closed rather than falling back to the host IP.
 */
public final class ActiveAccountRouteState {
   public static final String PIN_OFF = "off";
   public static final String PIN_PROXY = "proxy";
   public static final String PIN_STRICT = "strict_pin";

   // Proxy.Type.HTTP guarantees OpenJDK HttpURLConnection never invokes local DNS even when failing closed.
   private static final Proxy FAIL_CLOSED_PROXY = new Proxy(
      Proxy.Type.HTTP,
      new InetSocketAddress(InetAddress.getLoopbackAddress(), 1)
   );

   private static final Snapshot DEFAULT_SNAPSHOT = new Snapshot(
      false, "", "default", "", null, PIN_OFF, "", "", "", true, "", ""
   );

   private static final ActiveAccountRouteState INSTANCE = new ActiveAccountRouteState();

   public record Snapshot(
      boolean vaultManaged,
      String accountId,
      String kind,
      String username,
      UUID uuid,
      String pinMode,
      String routeId,
      String egress,
      String pinnedLabel,
      boolean routeOk,
      String routeProblem,
      String yieldedWorker
   ) {
      public boolean isPinnedOrRouted() {
         return this.vaultManaged && !PIN_OFF.equals(this.pinMode);
      }

      public boolean isStrictPin() {
         return this.vaultManaged && PIN_STRICT.equals(this.pinMode);
      }
   }

   private final AtomicReference<Snapshot> current = new AtomicReference<>(DEFAULT_SNAPSHOT);
   private final AtomicReference<User> launchUser = new AtomicReference<>(null);
   private final AtomicBoolean listenerRegistered = new AtomicBoolean(false);

   private ActiveAccountRouteState() {
   }

   public static ActiveAccountRouteState getInstance() {
      INSTANCE.ensureListenerRegistered();
      return INSTANCE;
   }

   private void ensureListenerRegistered() {
      if (this.listenerRegistered.compareAndSet(false, true)) {
         MultiDaemonManager.getInstance().addEventListener(this::onDaemonEvent);
      }
   }

   public void captureLaunchUser(Minecraft mc) {
      if (mc != null) {
         User user = mc.getUser();
         if (user != null) {
            this.launchUser.compareAndSet(null, user);
         }
      }
   }

   public User launchUser() {
      return this.launchUser.get();
   }

   public Snapshot snapshot() {
      return this.current.get();
   }

   public boolean isPinnedOrRouted() {
      return this.current.get().isPinnedOrRouted();
   }

   public boolean isVaultManaged() {
      return this.current.get().vaultManaged();
   }

   public void setVaultAccount(
      String accountId,
      String kind,
      String username,
      UUID uuid,
      String pinMode,
      String routeId,
      String egress,
      String pinnedLabel,
      boolean routeOk,
      String routeProblem,
      String yieldedWorker
   ) {
      String normalizedPin = normalizePinMode(pinMode);
      this.current.set(
         new Snapshot(
            true,
            nonNull(accountId),
            nonNull(kind),
            nonNull(username),
            uuid,
            normalizedPin,
            nonNull(routeId),
            nonNull(egress),
            nonNull(pinnedLabel),
            routeOk,
            nonNull(routeProblem),
            nonNull(yieldedWorker)
         )
      );
   }

   public void resetToDefault() {
      User launch = this.launchUser.get();
      if (launch != null) {
         this.current.set(
            new Snapshot(
               false,
               "",
               "default",
               nonNull(launch.getName()),
               launch.getProfileId(),
               PIN_OFF,
               "",
               "",
               "",
               true,
               "",
               ""
            )
         );
      } else {
         this.current.set(DEFAULT_SNAPSHOT);
      }
   }

   public void updateFromGatewayStatus(JsonObject gateway) {
      if (gateway == null) {
         return;
      }
      JsonObject policy = obj(gateway, "policy");
      JsonObject routeObj = obj(gateway, "route");
      String mode = policy != null ? str(policy, "mode") : str(gateway, "mode");
      String gwRoute = policy != null ? str(policy, "route_id") : str(gateway, "route_id");
      String gwAccountId = policy != null ? str(policy, "account_id") : str(gateway, "account_id");
      String gwActiveAccountId = str(gateway, "active_account_id");
      String activeAccountPinMode = str(gateway, "active_account_pin_mode");
      String activeAccountRouteId = str(gateway, "active_account_route_id");
      String effectiveGwAccountId = !gwAccountId.isEmpty() ? gwAccountId : gwActiveAccountId;
      Boolean gwStrict = policy != null ? boolOrNull(policy, "strict_pin") : boolOrNull(gateway, "strict_pin");
      String egress = routeObj != null ? str(routeObj, "egress") : str(gateway, "egress");
      String pinned = routeObj != null ? str(routeObj, "pinned") : str(gateway, "pinned");
      String problem = routeObj != null ? str(routeObj, "problem") : str(gateway, "problem");
      Boolean okVal = boolOrNull(routeObj, "ok");
      if (okVal == null) {
         okVal = boolOrNull(gateway, "ok");
      }
      final boolean routeMissing = "route".equals(mode) && routeObj == null;
      final Boolean finalOk = routeMissing ? Boolean.FALSE : okVal;
      final String finalProblem = routeMissing && problem.isEmpty() ? "route deleted or unavailable" : problem;
      final boolean[] routingChanged = new boolean[]{false};
      this.current.updateAndGet(prev -> {
         if (prev == null) {
            return DEFAULT_SNAPSHOT;
         }
         if (!prev.vaultManaged()) {
            return prev;
         }
         boolean sameAccount = !effectiveGwAccountId.isEmpty() && effectiveGwAccountId.equals(prev.accountId());
         boolean activeIdMatches = gwActiveAccountId.equals(prev.accountId());
         boolean dbPinsAccount = activeIdMatches && !activeAccountPinMode.isEmpty() && !PIN_OFF.equals(activeAccountPinMode);
         if ("route".equals(mode) && !gwRoute.isEmpty()) {
            if (sameAccount) {
               String nextPin = Boolean.TRUE.equals(gwStrict) ? PIN_STRICT : PIN_PROXY;
               boolean matchesPrev = nextPin.equals(prev.pinMode()) && gwRoute.equals(prev.routeId());
               // Only accept a pin_mode/route_id change when the DB-backed `active_account_*` fields
               // belong to THIS exact account (prevents cross-account confusion via forged `policy.account_id`).
               boolean dbHasPinTelemetry = activeIdMatches
                  && (gateway.has("active_account_pin_mode") || gateway.has("active_account_route_id"));
               boolean dbConfirmsRoute = activeIdMatches
                  && activeAccountPinMode.equals(nextPin)
                  && activeAccountRouteId.equals(gwRoute);
               boolean dbContradicts = dbHasPinTelemetry && !dbConfirmsRoute;
               if (dbContradicts || (!matchesPrev && !dbConfirmsRoute)) {
                  if (prev.isPinnedOrRouted() || dbPinsAccount) {
                     if (!prev.isPinnedOrRouted()) {
                        routingChanged[0] = true;
                     }
                     // Out-of-band gateway policy override or orphaned deleted route does not match
                     // persisted DB pin/route -> fail closed (even when upgrading from PIN_OFF, `A-R8-M3`)!
                     return new Snapshot(
                        prev.vaultManaged(),
                        prev.accountId(),
                        prev.kind(),
                        prev.username(),
                        prev.uuid(),
                        prev.isPinnedOrRouted() ? prev.pinMode() : normalizePinMode(activeAccountPinMode),
                        prev.isPinnedOrRouted() ? prev.routeId() : activeAccountRouteId,
                        "",
                        prev.pinnedLabel(),
                        false,
                        finalProblem.isEmpty() ? "gateway route policy mismatch" : finalProblem,
                        prev.yieldedWorker()
                     );
                  }
                  return prev;
               }
               if (!matchesPrev) {
                  routingChanged[0] = true;
               }
               return new Snapshot(
                  prev.vaultManaged(),
                  prev.accountId(),
                  prev.kind(),
                  prev.username(),
                  prev.uuid(),
                  nextPin,
                  gwRoute,
                  egress.isEmpty() ? (gwRoute.equals(prev.routeId()) && !routeMissing ? prev.egress() : "") : egress,
                  pinned.isEmpty() ? (gwRoute.equals(prev.routeId()) && !routeMissing ? prev.pinnedLabel() : "") : pinned,
                  finalOk != null ? finalOk : prev.routeOk(),
                  finalProblem,
                  prev.yieldedWorker()
               );
            }
            if (prev.isPinnedOrRouted() && (prev.routeId().isEmpty() || prev.routeId().equals(gwRoute))) {
               boolean strictDowngraded = prev.isStrictPin()
                  && (!Boolean.TRUE.equals(gwStrict) || (!gwAccountId.isEmpty() && !gwAccountId.equals(prev.accountId())));
               return new Snapshot(
                  prev.vaultManaged(),
                  prev.accountId(),
                  prev.kind(),
                  prev.username(),
                  prev.uuid(),
                  prev.pinMode(),
                  prev.routeId(),
                  egress.isEmpty() && !routeMissing && !strictDowngraded ? prev.egress() : (strictDowngraded ? "" : egress),
                  pinned.isEmpty() && !routeMissing ? prev.pinnedLabel() : pinned,
                  strictDowngraded ? false : (finalOk != null ? finalOk : prev.routeOk()),
                  strictDowngraded ? "gateway strict_pin policy downgraded" : finalProblem,
                  prev.yieldedWorker()
               );
            }
            if (dbPinsAccount) {
               if (!prev.isPinnedOrRouted()) {
                  routingChanged[0] = true;
               }
               return new Snapshot(
                  prev.vaultManaged(),
                  prev.accountId(),
                  prev.kind(),
                  prev.username(),
                  prev.uuid(),
                  prev.isPinnedOrRouted() ? prev.pinMode() : normalizePinMode(activeAccountPinMode),
                  prev.isPinnedOrRouted() ? prev.routeId() : activeAccountRouteId,
                  "",
                  prev.pinnedLabel(),
                  false,
                  finalProblem.isEmpty() ? "gateway policy account_id mismatch" : finalProblem,
                  prev.yieldedWorker()
               );
            }
            return prev;
         }
         if ("direct".equals(mode) && (sameAccount || dbPinsAccount || (effectiveGwAccountId.isEmpty() && prev.isPinnedOrRouted()))) {
            if (sameAccount && gwActiveAccountId.equals(prev.accountId()) && prev.isPinnedOrRouted() && PIN_OFF.equals(activeAccountPinMode)) {
               routingChanged[0] = true;
               return new Snapshot(
                  prev.vaultManaged(),
                  prev.accountId(),
                  prev.kind(),
                  prev.username(),
                  prev.uuid(),
                  PIN_OFF,
                  "",
                  "",
                  "",
                  true,
                  "",
                  prev.yieldedWorker()
               );
            }
            // Route was disarmed or deleted while this pinned account is still active -> mark unhealthy (fail closed).
            if (prev.isPinnedOrRouted() || dbPinsAccount) {
               if (!prev.isPinnedOrRouted()) {
                  routingChanged[0] = true;
               }
               return new Snapshot(
                  prev.vaultManaged(),
                  prev.accountId(),
                  prev.kind(),
                  prev.username(),
                  prev.uuid(),
                  prev.isPinnedOrRouted() ? prev.pinMode() : normalizePinMode(activeAccountPinMode),
                  prev.isPinnedOrRouted() ? prev.routeId() : activeAccountRouteId,
                  "",
                  prev.pinnedLabel(),
                  false,
                  finalProblem.isEmpty() ? "gateway route disarmed or deleted" : finalProblem,
                  prev.yieldedWorker()
               );
            }
         }
         return prev;
      });
      if (routingChanged[0]) {
         MinecraftAccountSwitcher.refreshActiveServicesOnMainThread();
      }
   }

   /**
    * Checks whether a server connection or ping is permitted under the active account's route policy.
    *
    * @return {@code null} if allowed, or a human-readable fail-closed denial message if blocked.
    */
   public String checkConnectAllowed() {
      Snapshot snap = this.current.get();
      if (!snap.isPinnedOrRouted()) {
         // Defense-in-depth (`A-R8-M3`): even if client snapshot is still PIN_OFF (e.g. missed broadcast
         // or reconnect to detached daemon), fail closed when daemon reports a non-off persisted pin.
         if (snap.vaultManaged() && !snap.accountId().isBlank()) {
            JsonObject liveGw = MultiDaemonManager.getInstance().latestGatewayStatus();
            if (liveGw != null && snap.accountId().equals(str(liveGw, "active_account_id"))) {
               String livePin = str(liveGw, "active_account_pin_mode");
               if (!livePin.isEmpty() && !PIN_OFF.equals(livePin)) {
                  return "Account route blocked: daemon reports active pin_mode '" + livePin
                     + "' for '" + snap.username() + "' while client state is unpinned (fail-closed)";
               }
            }
         }
         return null;
      }
      if (snap.routeId().isBlank()) {
         return "Account route blocked: no route assigned for pinned account '" + snap.username() + "' (fail-closed)";
      }
      MultiDaemonManager mgr = MultiDaemonManager.getInstance();
      if (!mgr.isConnected()) {
         return "Account route blocked: tazzyronth daemon disconnected for pinned route '" + snap.routeId() + "' (fail-closed)";
      }
      LocalSocks5UdsShim shim = mgr.shim();
      String token = mgr.activeGatewayToken();
      if (shim == null || !shim.isRunning() || token == null || token.isBlank()) {
         return "Account route blocked: local SOCKS5 gateway shim offline for route '" + snap.routeId() + "' (fail-closed)";
      }
      JsonObject gw = mgr.latestGatewayStatus();
      if (gw == null || gw.size() == 0) {
         return "Account route blocked: daemon gateway status not yet published for route '" + snap.routeId() + "' (fail-closed)";
      }
      JsonObject policy = obj(gw, "policy");
      JsonObject routeObj = obj(gw, "route");
      String mode = policy != null ? str(policy, "mode") : str(gw, "mode");
      String gwRoute = policy != null ? str(policy, "route_id") : str(gw, "route_id");
      String gwAccountId = policy != null ? str(policy, "account_id") : str(gw, "account_id");
      String gwActiveAccountId = str(gw, "active_account_id");
      String gwActivePinMode = str(gw, "active_account_pin_mode");
      String gwActiveRouteId = str(gw, "active_account_route_id");
      Boolean gwStrict = policy != null ? boolOrNull(policy, "strict_pin") : boolOrNull(gw, "strict_pin");
      if (snap.accountId().isBlank()) {
         return "Account route blocked: missing vault account ID for pinned route '" + snap.routeId() + "' (fail-closed)";
      }
      if (!"route".equals(mode) || !snap.routeId().equals(gwRoute)) {
         return "Account route blocked: daemon gateway is not armed for route '" + snap.routeId() + "' (fail-closed)";
      }
      if (!snap.accountId().equals(gwActiveAccountId)) {
         return "Account route blocked: daemon active account mismatch for '" + snap.username() + "' (fail-closed)";
      }
      if ((gw.has("active_account_pin_mode") && !snap.pinMode().equals(gwActivePinMode))
         || (gw.has("active_account_route_id") && !snap.routeId().equals(gwActiveRouteId))) {
         return "Account route blocked: daemon persisted pin/route no longer matches '" + snap.routeId() + "' (fail-closed)";
      }
      if (snap.isStrictPin() && !Boolean.TRUE.equals(gwStrict)) {
         return "Pinned IP route '" + snap.routeId() + "' blocked: daemon gateway is not in strict_pin mode (fail-closed)";
      }
      if (!snap.accountId().equals(gwAccountId)) {
         return "Account route '" + snap.routeId() + "' blocked: daemon gateway policy account_id mismatch (fail-closed)";
      }
      if (routeObj == null) {
         return "Account route blocked: route '" + snap.routeId() + "' was deleted or is unavailable (fail-closed)";
      }
      Boolean ok = boolOrNull(routeObj, "ok");
      if (ok == null) {
         ok = boolOrNull(gw, "ok");
      }
      if (snap.isStrictPin() && !Boolean.TRUE.equals(ok)) {
         String problem = str(routeObj, "problem");
         return "Pinned IP route '" + snap.routeId() + "' blocked" + (problem.isBlank() ? " (fail-closed)" : ": " + problem);
      }
      if (snap.isStrictPin() && !snap.routeOk()) {
         String problem = snap.routeProblem();
         return "Pinned IP route '" + snap.routeId() + "' blocked" + (problem.isBlank() ? " (fail-closed)" : ": " + problem);
      }
      return null;
   }

   /**
    * Returns the Netty / Protector {@link TazzyProxyEndpoint.ProxyEndpoint} targeting the
    * local Rust fail-closed SOCKS5 gateway when the active account is pinned/routed, or {@code null}
    * when unrouted (or blocked — callers must check {@link #checkConnectAllowed()} first).
    */
   public TazzyProxyEndpoint.ProxyEndpoint effectiveGatewayProxyEndpoint() {
      if (!this.isPinnedOrRouted()) {
         return null;
      }
      if (this.checkConnectAllowed() != null) {
         return null;
      }
      MultiDaemonManager mgr = MultiDaemonManager.getInstance();
      LocalSocks5UdsShim shim = mgr.shim();
      String token = mgr.activeGatewayToken();
      if (shim == null || !shim.isRunning() || token == null || token.isBlank()) {
         return null;
      }
      return TazzyProxyEndpoint.markRemoteDnsOnly(new TazzyProxyEndpoint.ProxyEndpoint(
         TazzyProxyType.Socks5,
         "127.0.0.1",
         shim.port(),
         "active",
         token
      ));
   }

   /**
    * Returns the {@link Proxy} for JDK {@code HttpURLConnection} / Mojang authlib / SkinTextureDownloader.
    * Uses the single authenticated loopback HTTP proxy port when routed, or a fail-closed dead proxy if the gateway died.
    */
   public Proxy effectiveJavaNetProxy(Proxy fallback) {
      if (!this.isPinnedOrRouted()) {
         return fallback != null ? fallback : Proxy.NO_PROXY;
      }
      if (this.checkConnectAllowed() != null) {
         return FAIL_CLOSED_PROXY;
      }
      LocalSocks5UdsShim shim = MultiDaemonManager.getInstance().shim();
      return shim != null && shim.isRunning() ? shim.javaNetProxy() : FAIL_CLOSED_PROXY;
   }

   /**
    * Configures a {@link java.net.http.HttpClient.Builder} (used by Realms {@code FileDownload}
    * and {@code FileUpload}) to route strictly through the HTTP gateway or fail-closed loopback
    * address when an account is pinned/routed, preventing direct host IP or local DNS leaks.
    */
   public HttpClient.Builder configureJavaHttpClientBuilder(HttpClient.Builder builder) {
      this.configureJavaHttpClientBuilderTracked(builder);
      return builder;
   }

   /**
    * Same as {@link #configureJavaHttpClientBuilder(HttpClient.Builder)}, returning {@code true}
    * if and only if {@code builder} was explicitly bound to the live local gateway shim.
    */
   public boolean configureJavaHttpClientBuilderTracked(HttpClient.Builder builder) {
      return this.configureJavaHttpClientBuilderForShim(builder) != null;
   }

   /**
    * Binds {@code builder} to the live local gateway shim (or fail-closed loopback port {@code 1})
    * when pinned/routed, returning the exact {@link LocalSocks5UdsShim} instance bound or
    * {@code null} when unpinned or fail-closed. Callers retain this reference and pass it to
    * {@link #configureJavaHttpRequestBuilder(HttpRequest.Builder, LocalSocks5UdsShim)} so a
    * restarted daemon's new {@code gateway_token} can NEVER be sent to a closed old ephemeral port.
    */
   public LocalSocks5UdsShim configureJavaHttpClientBuilderForShim(HttpClient.Builder builder) {
      if (builder == null || !this.isPinnedOrRouted()) {
         return null;
      }
      if (this.checkConnectAllowed() == null) {
         LocalSocks5UdsShim shim = MultiDaemonManager.getInstance().shim();
         if (shim != null && shim.isRunning()) {
            builder.proxy(ProxySelector.of(shim.loopbackAddress()));
            return shim;
         }
      }
      builder.proxy(ProxySelector.of(new InetSocketAddress(InetAddress.getLoopbackAddress(), 1)));
      return null;
   }

   /**
    * Attaches {@code Proxy-Authorization: Bearer <token>} using the exact {@link LocalSocks5UdsShim}
    * bound at {@link HttpClient} creation time, only while that shim instance is still running.
    */
   public HttpRequest.Builder configureJavaHttpRequestBuilder(HttpRequest.Builder builder, LocalSocks5UdsShim boundShim) {
      if (builder == null || boundShim == null || !boundShim.isRunning()) {
         return builder;
      }
      String token = boundShim.gatewayToken();
      if (token != null && !token.isBlank()) {
         builder.header("Proxy-Authorization", "Bearer " + token);
      }
      return builder;
   }

   /**
    * Attaches {@code Proxy-Authorization: Bearer <token>} for the currently active live shim.
    * Prefer {@link #configureJavaHttpRequestBuilder(HttpRequest.Builder, LocalSocks5UdsShim)} so
    * tokens remain pinned to the exact bound shim port across daemon restarts.
    */
   public HttpRequest.Builder configureJavaHttpRequestBuilder(HttpRequest.Builder builder) {
      return this.configureJavaHttpRequestBuilder(builder, MultiDaemonManager.getInstance().shim());
   }

   /**
    * Returns the {@link Proxy} for Protector's {@code ScopedHttpUrlConnection}, which verifies that
    * the proxy host/port match the frozen {@link TazzyProxyEndpoint.ProxyEndpoint} and sends
    * RFC 1929 credentials directly.
    */
   public Proxy effectiveScopedPackProxy(Proxy fallback) {
      if (!this.isPinnedOrRouted()) {
         return fallback != null ? fallback : Proxy.NO_PROXY;
      }
      if (this.checkConnectAllowed() != null) {
         return FAIL_CLOSED_PROXY;
      }
      LocalSocks5UdsShim shim = MultiDaemonManager.getInstance().shim();
      return shim != null && shim.isRunning() ? shim.transparentProxy() : FAIL_CLOSED_PROXY;
   }

   /**
    * True when {@code endpoint} refers to our active local Rust fail-closed SOCKS5 gateway shim.
    */
   public boolean isLocalGatewayEndpoint(TazzyProxyEndpoint.ProxyEndpoint endpoint) {
      if (endpoint == null || !this.isPinnedOrRouted()) {
         return false;
      }
      LocalSocks5UdsShim shim = MultiDaemonManager.getInstance().shim();
      if (shim == null || !shim.isRunning()) {
         return false;
      }
      return endpoint.type() == TazzyProxyType.Socks5
         && "127.0.0.1".equals(endpoint.host())
         && endpoint.port() == shim.port();
   }

   public String statusBanner() {
      Snapshot snap = this.current.get();
      if (!snap.isPinnedOrRouted()) {
         return "";
      }
      String block = this.checkConnectAllowed();
      if (block != null) {
         return "[PIN BLOCKED: " + snap.routeId() + "]";
      }
      String tag = snap.isStrictPin() ? "PIN" : "PROXY";
      String ip = !snap.egress().isEmpty() ? snap.egress() : (!snap.pinnedLabel().isEmpty() ? snap.pinnedLabel() : "checking");
      return "[" + tag + ": " + snap.routeId() + " / " + ip + "]";
   }

   private void onDaemonEvent(MultiIpcEvent ev) {
      if (ev == null) {
         return;
      }
      if ("gateway".equals(ev.topic()) && ev.data().has("status") && ev.data().get("status").isJsonObject()) {
         this.updateFromGatewayStatus(ev.data().getAsJsonObject("status"));
      }
   }

   public static UUID parseUuidLenient(String raw) {
      if (raw == null || raw.isBlank()) {
         return null;
      }
      String s = raw.trim();
      if (s.length() == 32 && s.indexOf('-') < 0) {
         s = s.substring(0, 8)
            + "-"
            + s.substring(8, 12)
            + "-"
            + s.substring(12, 16)
            + "-"
            + s.substring(16, 20)
            + "-"
            + s.substring(20, 32);
      }
      try {
         return UUID.fromString(s);
      } catch (IllegalArgumentException ignored) {
         return null;
      }
   }

   public static String normalizePinMode(String pinMode) {
      if (pinMode == null) {
         return PIN_OFF;
      }
      String norm = pinMode.trim().toLowerCase(java.util.Locale.ROOT);
      return switch (norm) {
         case "", PIN_OFF -> PIN_OFF;
         case PIN_PROXY -> PIN_PROXY;
         case PIN_STRICT -> PIN_STRICT;
         default -> PIN_STRICT; // Fail closed on unrecognized pin mode values.
      };
   }

   private static String nonNull(String s) {
      return s == null ? "" : s;
   }

   private static JsonObject obj(JsonObject parent, String key) {
      if (parent == null || !parent.has(key)) {
         return null;
      }
      JsonElement el = parent.get(key);
      return el != null && el.isJsonObject() ? el.getAsJsonObject() : null;
   }

   private static Boolean boolOrNull(JsonObject parent, String key) {
      if (parent == null || !parent.has(key)) {
         return null;
      }
      JsonElement el = parent.get(key);
      return el != null && el.isJsonPrimitive() ? el.getAsBoolean() : null;
   }

   private static String str(JsonObject obj, String key) {
      if (obj == null || !obj.has(key)) {
         return "";
      }
      JsonElement el = obj.get(key);
      return el != null && el.isJsonPrimitive() ? el.getAsString() : "";
   }
}
