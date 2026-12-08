package dev.tazzyronth.accounts;

import dev.tazzyronth.TazzyronthMod;
import dev.tazzyronth.mixin.accessor.TazzyMinecraftAccessor;
import dev.tazzyronth.ipc.MultiDaemonManager;
import com.google.gson.JsonElement;
import com.google.gson.JsonObject;
import com.mojang.authlib.minecraft.UserApiService;
import com.mojang.authlib.services.FriendsService;
import com.mojang.authlib.services.MinecraftServicesDiscoveryService;
import com.mojang.authlib.services.ProfileResult;
import com.mojang.realmsclient.client.RealmsClient;
import java.io.IOException;
import java.lang.reflect.Field;
import java.net.Proxy;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.util.Optional;
import java.util.UUID;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.atomic.AtomicLong;
import java.util.function.Supplier;
import net.minecraft.client.Minecraft;
import net.minecraft.client.User;
import net.minecraft.client.gui.screens.social.PlayerSocialManager;
import net.minecraft.client.gui.screens.social.RemoteFriendListUpdateHandler;
import net.minecraft.client.multiplayer.ProfileKeyPairManager;
import net.minecraft.client.multiplayer.chat.report.ReportEnvironment;
import net.minecraft.client.multiplayer.chat.report.ReportingContext;
import net.minecraft.client.renderer.PlayerSkinRenderCache;
import net.minecraft.client.renderer.texture.SkinTextureDownloader;
import net.minecraft.client.resources.SkinManager;
import net.minecraft.client.telemetry.ClientTelemetryManager;
import net.minecraft.server.Services;
import net.minecraft.util.Util;

/**
 * In-game account switcher for Minecraft 26.3 ({@code authlib:10.0.77}).
 *
 * <p>Serializes all switch/restore operations with a single-flight queue and monotonic epoch so
 * concurrent requests can never cause Rust-gateway / Java-client split-brain. Reuses a single
 * online {@link MinecraftServicesDiscoveryService} (whose HTTP requests dynamically resolve the
 * active account's gateway proxy via {@code TazzyAuthlibProxyMixin}) so repeated switches never
 * leak repeating {@code RetryableFetch} tasks.
 */
public final class MinecraftAccountSwitcher {
   public record SwitchResult(
      boolean ok,
      String username,
      String message,
      String yieldedWorker,
      String routeBanner
   ) {
   }

   private static final Object SWITCH_QUEUE_LOCK = new Object();
   private static CompletableFuture<?> switchChain = CompletableFuture.completedFuture(null);
   private static final AtomicLong SWITCH_EPOCH = new AtomicLong(0L);
   private static volatile MinecraftServicesDiscoveryService sharedOnlineDiscovery;
   private static volatile Services sharedOnlineServices;
   private static volatile java.io.File sharedOnlineGameDir;

   private MinecraftAccountSwitcher() {
   }

   private static <T> CompletableFuture<T> enqueueSerialized(Supplier<CompletableFuture<T>> action) {
      synchronized (SWITCH_QUEUE_LOCK) {
         CompletableFuture<T> next = switchChain.handle((v, e) -> null).thenCompose(ignored -> action.get());
         switchChain = next.handle((v, e) -> null);
         return next;
      }
   }

   /**
    * Claims the vault account in the Rust daemon (off-thread) and applies the switched identity +
    * authlib services onto the live {@link Minecraft} instance on the render thread.
    */
   public static CompletableFuture<SwitchResult> switchToAccountAsync(String accountId) {
      Minecraft mc = Minecraft.getInstance();
      if (mc != null) {
         ActiveAccountRouteState.getInstance().captureLaunchUser(mc);
      }
      if (dev.tazzyronth.pilot.MultiPilotController.isActive()) {
         dev.tazzyronth.pilot.MultiPilotController.stopPov("POV ended for account switch.");
      }
      final long myEpoch = SWITCH_EPOCH.incrementAndGet();

      return enqueueSerialized(() -> {
         if (SWITCH_EPOCH.get() != myEpoch) {
            return CompletableFuture.completedFuture(new SwitchResult(false, "", "Superseded by a newer account switch", "", ""));
         }
         return CompletableFuture.supplyAsync(() -> {
            try {
               MultiDaemonManager mgr = MultiDaemonManager.getInstance();
               mgr.ensureConnected();
               return mgr.accountClaimManual(accountId);
            } catch (IOException e) {
               throw new RuntimeException(e.getMessage() != null ? e.getMessage() : e.toString(), e);
            }
         }, Util.ioPool()).thenCompose(claimed -> {
            CompletableFuture<SwitchResult> applied = new CompletableFuture<>();
            Runnable applyTask = () -> {
               try {
                  // Always reconcile Java with the Rust mutation that actually ran; pre-RPC epoch
                  // gating prevents stale RPCs from running, while post-RPC always applies so a
                  // failing superseding switch never leaves Rust and Java split-brained.
                  SwitchResult res = applyClaimedOnMainThread(Minecraft.getInstance(), claimed);
                  applied.complete(res);
               } catch (Throwable t) {
                  TazzyronthMod.LOG.error("Accounts: failed applying switched account", t);
                  applied.complete(new SwitchResult(false, "", rootMessage(t), "", ""));
               }
            };
            Minecraft live = Minecraft.getInstance();
            if (live != null) {
               live.execute(applyTask);
            } else {
               applied.complete(new SwitchResult(false, "", "Minecraft client instance unavailable", "", ""));
            }
            return applied;
         }).exceptionally(ex -> new SwitchResult(false, "", rootMessage(ex), "", ""));
      });
   }

   /**
    * Releases the active manual claim in the Rust daemon (disarming pinned gateway policy and
    * returning any yielded worker) and restores the original launch {@link User}.
    */
   public static CompletableFuture<SwitchResult> restoreDefaultAccountAsync() {
      Minecraft mc = Minecraft.getInstance();
      if (mc != null) {
         ActiveAccountRouteState.getInstance().captureLaunchUser(mc);
      }
      if (dev.tazzyronth.pilot.MultiPilotController.isActive()) {
         dev.tazzyronth.pilot.MultiPilotController.stopPov("POV ended for account switch.");
      }
      final long myEpoch = SWITCH_EPOCH.incrementAndGet();

      return enqueueSerialized(() -> {
         if (SWITCH_EPOCH.get() != myEpoch) {
            return CompletableFuture.completedFuture(new SwitchResult(false, "", "Superseded by a newer account switch", "", ""));
         }
         return CompletableFuture.supplyAsync(() -> {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            if (mgr.isConnected()) {
               try {
                  mgr.accountReleaseManual();
               } catch (IOException e) {
                  TazzyronthMod.LOG.warn("Accounts: release manual RPC failed: {}", e.getMessage());
               }
            }
            return Boolean.TRUE;
         }, Util.ioPool()).thenCompose(ignored -> {
            CompletableFuture<SwitchResult> applied = new CompletableFuture<>();
            Minecraft live = Minecraft.getInstance();
            if (live == null) {
               applied.complete(new SwitchResult(false, "", "Minecraft client instance unavailable", "", ""));
               return applied;
            }
            live.execute(() -> {
               try {
                  ActiveAccountRouteState state = ActiveAccountRouteState.getInstance();
                  User launch = state.launchUser();
                  if (launch == null) {
                     launch = live.getUser();
                  }
                  state.resetToDefault();
                  boolean online = isLikelyOnlineToken(launch.getAccessToken());
                  applyUserAndServices(live, launch, online);
                  applied.complete(new SwitchResult(true, launch.getName(), "Restored default Minecraft account " + launch.getName(), "", ""));
               } catch (Throwable t) {
                  TazzyronthMod.LOG.error("Accounts: failed restoring default account", t);
                  applied.complete(new SwitchResult(false, "", rootMessage(t), "", ""));
               }
            });
            return applied;
         }).exceptionally(ex -> new SwitchResult(false, "", rootMessage(ex), "", ""));
      });
   }

   /**
    * Rebuilds active Minecraft authlib/skin/telemetry services on the render thread when the active
    * account's route or IP-pinning policy changes live via {@code account_set_pin}.
    */
   public static void refreshActiveServicesOnMainThread() {
      Minecraft live = Minecraft.getInstance();
      if (live == null) {
         return;
      }
      live.execute(() -> {
         try {
            User cur = live.getUser();
            if (cur == null) {
               return;
            }
            ActiveAccountRouteState.Snapshot snap = ActiveAccountRouteState.getInstance().snapshot();
            boolean online = isLikelyOnlineToken(cur.getAccessToken()) && !"altening".equalsIgnoreCase(snap.kind());
            applyUserAndServices(live, cur, online);
         } catch (Throwable t) {
            TazzyronthMod.LOG.warn("Accounts: failed refreshing services after route update: {}", t.getMessage());
         }
      });
   }

   private static SwitchResult applyClaimedOnMainThread(Minecraft mc, JsonObject claimed) {
      if (mc == null) {
         return new SwitchResult(false, "", "Minecraft client instance unavailable", "", "");
      }
      ActiveAccountRouteState state = ActiveAccountRouteState.getInstance();
      state.captureLaunchUser(mc);

      JsonObject account = claimed.has("account") && claimed.get("account").isJsonObject()
         ? claimed.getAsJsonObject("account")
         : new JsonObject();
      JsonObject gateway = claimed.has("gateway") && claimed.get("gateway").isJsonObject()
         ? claimed.getAsJsonObject("gateway")
         : new JsonObject();

      String accountId = str(account, "id");
      String kind = str(claimed, "kind");
      if (kind.isEmpty()) {
         kind = str(account, "kind");
      }
      String username = str(claimed, "username");
      if (username.isEmpty()) {
         username = str(account, "username");
      }
      String uuidStr = str(claimed, "player_uuid");
      if (uuidStr.isEmpty()) {
         uuidStr = str(account, "player_uuid");
      }
      if (uuidStr.isEmpty()) {
         uuidStr = str(account, "uuid");
      }
      UUID uuid = ActiveAccountRouteState.parseUuidLenient(uuidStr);
      if (uuid == null) {
         uuid = UUID.nameUUIDFromBytes(("OfflinePlayer:" + username).getBytes(StandardCharsets.UTF_8));
      }

      String accessToken = str(claimed, "access_token");
      boolean online = claimed.has("online") && claimed.get("online").isJsonPrimitive() && claimed.get("online").getAsBoolean();
      String yieldedWorker = str(claimed, "yielded_worker");

      String pinMode = str(account, "pin_mode");
      String routeId = str(account, "route_id");
      JsonObject routeObj = gateway.has("route") && gateway.get("route").isJsonObject()
         ? gateway.getAsJsonObject("route")
         : gateway;
      String egress = str(routeObj, "egress");
      if (egress.isEmpty()) {
         egress = str(account, "pinned_egress");
      }
      String pinnedLabel = str(routeObj, "pinned");
      boolean routeOk = !routeObj.has("ok") || !routeObj.get("ok").isJsonPrimitive() || routeObj.get("ok").getAsBoolean();
      String routeProblem = str(routeObj, "problem");

      // Update ActiveAccountRouteState BEFORE constructing authlib services so every Mojang / skin
      // request immediately traverses the armed HTTP/SOCKS5 gateway.
      state.setVaultAccount(
         accountId,
         kind,
         username,
         uuid,
         pinMode,
         routeId,
         egress,
         pinnedLabel,
         routeOk,
         routeProblem,
         yieldedWorker
      );
      state.updateFromGatewayStatus(gateway);

      // TheAltening uses legacy Yggdrasil tokens that do not speak MC 26.3's Mojang /discovery endpoint.
      boolean useOnlineMojangDiscovery = online && !"altening".equalsIgnoreCase(kind) && !accessToken.isBlank();
      String effectiveToken = accessToken.isBlank() ? "0" : accessToken;
      User nextUser = new User(username, uuid, effectiveToken, Optional.empty(), Optional.empty());

      applyUserAndServices(mc, nextUser, useOnlineMojangDiscovery);

      String banner = state.statusBanner();
      StringBuilder msg = new StringBuilder("Switched to ").append(username);
      if (!banner.isEmpty()) {
         msg.append(' ').append(banner);
      }
      if (!yieldedWorker.isEmpty()) {
         msg.append(" (yielded bot ").append(yieldedWorker).append(')');
      }
      return new SwitchResult(true, username, msg.toString(), yieldedWorker, banner);
   }

   private static synchronized MinecraftServicesDiscoveryService getOrCreateOnlineDiscovery(Proxy effectiveProxy) {
      if (sharedOnlineDiscovery == null) {
         // TazzyAuthlibProxyMixin dynamically swaps the proxy per request, so a single shared
         // discovery instance avoids leaking repeating RetryableFetch tasks on repeated switches.
         sharedOnlineDiscovery = MinecraftServicesDiscoveryService.create(effectiveProxy, true);
      }
      return sharedOnlineDiscovery;
   }

   private static synchronized Services getOrCreateOnlineServices(MinecraftServicesDiscoveryService discovery, java.io.File gameDir) {
      // Services holds no per-account token; caching it prevents Services.create() from calling
      // discovery.getServicesKeySet() (which spawns 2 permanent RetryableFetch polling loops) on
      // every online account switch or live pin update.
      if (sharedOnlineServices == null || !java.util.Objects.equals(sharedOnlineGameDir, gameDir)) {
         sharedOnlineServices = Services.create(discovery, gameDir);
         sharedOnlineGameDir = gameDir;
      }
      return sharedOnlineServices;
   }

   private static void applyUserAndServices(Minecraft mc, User user, boolean online) {
      TazzyMinecraftAccessor acc = (TazzyMinecraftAccessor)mc;
      Proxy launchProxy = acc.tazzy$getProxy();
      Proxy effectiveProxy = ActiveAccountRouteState.getInstance().effectiveJavaNetProxy(launchProxy);

      MinecraftServicesDiscoveryService discovery = online
         ? getOrCreateOnlineDiscovery(effectiveProxy)
         : MinecraftServicesDiscoveryService.createOffline(effectiveProxy);

      Services services = online
         ? getOrCreateOnlineServices(discovery, mc.gameDirectory)
         : Services.create(discovery, mc.gameDirectory);

      UserApiService userApiService;
      if (online && user.getAccessToken() != null && !user.getAccessToken().isBlank() && !"0".equals(user.getAccessToken())) {
         try {
            userApiService = discovery.createUserApiService(user.getAccessToken());
         } catch (Throwable t) {
            TazzyronthMod.LOG.warn("Accounts: failed creating online UserApiService, using OFFLINE: {}", t.getMessage());
            userApiService = UserApiService.OFFLINE;
         }
      } else {
         userApiService = UserApiService.OFFLINE;
      }

      CompletableFuture<ProfileResult> profileFuture = online
         ? CompletableFuture.supplyAsync(() -> {
            try {
               return services.sessionService().fetchProfile(user.getProfileId(), true);
            } catch (Throwable t) {
               return null;
            }
         }, Util.nonCriticalIoPool())
         : CompletableFuture.completedFuture(null);

      UserApiService finalApi = userApiService;
      CompletableFuture<UserApiService.UserProperties> userPropertiesFuture = online && finalApi != UserApiService.OFFLINE
         ? CompletableFuture.supplyAsync(() -> {
            try {
               return finalApi.fetchProperties();
            } catch (Throwable t) {
               return UserApiService.OFFLINE_PROPERTIES;
            }
         }, Util.nonCriticalIoPool())
         : CompletableFuture.completedFuture(UserApiService.OFFLINE_PROPERTIES);

      FriendsService friendsService = discovery.createFriendsService(online ? user.getAccessToken() : "");
      RemoteFriendListUpdateHandler friendHandler = new RemoteFriendListUpdateHandler(friendsService, mc);
      try {
         // Install user & userPropertiesFuture BEFORE constructing PlayerSocialManager so
         // mc.friendsEnabled() / mc.allowFriendRequests() read the new account's properties.
         acc.tazzy$setUser(user);
         acc.tazzy$setUserPropertiesFuture(userPropertiesFuture);

         PlayerSocialManager socialManager = new PlayerSocialManager(mc, userApiService, friendsService, friendHandler);
         SkinTextureDownloader skinDownloader = new SkinTextureDownloader(effectiveProxy, mc.getTextureManager(), mc);
         Path skinsDir = mc.gameDirectory.toPath().resolve("assets").resolve("skins");
         SkinManager skinManager = new SkinManager(skinsDir, services, skinDownloader, mc);
         PlayerSkinRenderCache nextSkinCache = new PlayerSkinRenderCache(mc.getTextureManager(), skinManager, services.profileResolver());

         ProfileKeyPairManager keyPairManager = (online && userApiService != UserApiService.OFFLINE)
            ? ProfileKeyPairManager.create(userApiService, user, mc.gameDirectory.toPath())
            : ProfileKeyPairManager.EMPTY_KEY_MANAGER;

         ReportingContext reportingContext = ReportingContext.create(ReportEnvironment.local(), userApiService);
         ClientTelemetryManager nextTelemetry = new ClientTelemetryManager(mc, userApiService, user);

         // Close previous friend handler and telemetry manager only after all new services succeed.
         RemoteFriendListUpdateHandler oldFriendHandler = acc.tazzy$getRemoteFriendListUpdateHandler();
         ClientTelemetryManager oldTelemetry = acc.tazzy$getTelemetryManager();

         acc.tazzy$setServices(services);
         acc.tazzy$setUserApiService(userApiService);
         acc.tazzy$setSkinManager(skinManager);
         acc.tazzy$setPlayerSkinRenderCache(nextSkinCache);
         acc.tazzy$setRemoteFriendListUpdateHandler(friendHandler);
         acc.tazzy$setPlayerSocialManager(socialManager);
         acc.tazzy$setProfileKeyPairManager(keyPairManager);
         acc.tazzy$setReportingContext(reportingContext);
         acc.tazzy$setTelemetryManager(nextTelemetry);
         acc.tazzy$setProfileFuture(profileFuture);

         clearRealmsClientSingleton();

         if (oldFriendHandler != null) {
            try {
               oldFriendHandler.close();
            } catch (Throwable ignored) {
            }
         }
         if (oldTelemetry != null) {
            try {
               oldTelemetry.close();
            } catch (Throwable ignored) {
            }
         }

         if (online && socialManager.isFriendListEnabled()) {
            try {
               friendHandler.start();
            } catch (Throwable ignored) {
            }
         }
         TazzyronthMod.LOG.info("Accounts: switched active Minecraft user to {} (online={})", user.getName(), online);
      } catch (Throwable t) {
         try {
            friendHandler.close();
         } catch (Throwable ignored) {
         }
         throw t;
      }
   }

   private static void clearRealmsClientSingleton() {
      try {
         Field f = RealmsClient.class.getDeclaredField("realmsClientInstance");
         f.setAccessible(true);
         f.set(null, null);
      } catch (Throwable ignored) {
      }
   }

   private static boolean isLikelyOnlineToken(String token) {
      if (token == null || token.isBlank()) {
         return false;
      }
      String t = token.trim();
      return t.length() > 16 && !"0".equals(t) && !"null".equalsIgnoreCase(t) && !"offline".equalsIgnoreCase(t);
   }

   private static String str(JsonObject obj, String key) {
      if (obj == null || !obj.has(key)) {
         return "";
      }
      JsonElement el = obj.get(key);
      return el != null && el.isJsonPrimitive() ? el.getAsString() : "";
   }

   private static String rootMessage(Throwable t) {
      Throwable cur = t;
      while (cur.getCause() != null && (cur instanceof java.util.concurrent.CompletionException || cur instanceof RuntimeException)) {
         if (cur.getMessage() != null && !cur.getMessage().isBlank() && !(cur instanceof java.util.concurrent.CompletionException)) {
            break;
         }
         cur = cur.getCause();
      }
      return cur.getMessage() != null && !cur.getMessage().isBlank() ? cur.getMessage() : cur.getClass().getSimpleName();
   }
}
