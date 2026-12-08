package dev.tazzyronth.pilot;

import dev.tazzyronth.TazzyChat;
import dev.tazzyronth.TazzyToast;
import dev.tazzyronth.ui.toolkit.compat.Compat263;
import dev.tazzyronth.ipc.MultiDaemonManager;
import dev.tazzyronth.ipc.MultiIpcEvent;
import dev.tazzyronth.ui.TazzyGuiScreen;
import dev.tazzyronth.ui.RemoteGuiState;
import dev.tazzyronth.TazzyChat;
import dev.tazzyronth.pilot.BlockBreakSpeedHelper;
import dev.tazzyronth.pilot.KeyMappingControl;
import dev.tazzyronth.TazzyToast;
import com.google.gson.JsonArray;
import com.google.gson.JsonElement;
import com.google.gson.JsonObject;
import com.mojang.authlib.GameProfile;
import com.mojang.blaze3d.platform.InputConstants;
import java.time.Duration;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Optional;
import java.util.Random;
import java.util.UUID;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicReference;
import java.util.function.Consumer;
import net.minecraft.util.Util;
import net.minecraft.client.CameraType;
import net.minecraft.client.KeyMapping;
import net.minecraft.client.Minecraft;
import net.minecraft.client.gui.GuiGraphicsExtractor;
import net.minecraft.client.gui.screens.Screen;
import net.minecraft.client.gui.screens.inventory.AbstractSignEditScreen;
import net.minecraft.client.gui.screens.inventory.BookEditScreen;
import net.minecraft.client.gui.screens.inventory.BookSignScreen;
import net.minecraft.client.gui.screens.inventory.BookViewScreen;
import net.minecraft.client.gui.screens.inventory.CreativeModeInventoryScreen;
import net.minecraft.client.gui.screens.inventory.InventoryScreen;
import net.minecraft.client.multiplayer.ClientPacketListener;
import net.minecraft.client.player.LocalPlayer;
import net.minecraft.client.player.RemotePlayer;
import net.minecraft.core.BlockPos;
import net.minecraft.core.Direction;
import net.minecraft.core.Holder;
import net.minecraft.core.Registry;
import net.minecraft.core.component.DataComponents;
import net.minecraft.core.registries.Registries;
import net.minecraft.network.chat.Component;
import net.minecraft.network.protocol.Packet;
import net.minecraft.network.protocol.game.ServerboundEditBookPacket;
import net.minecraft.network.protocol.game.ServerboundPlayerAbilitiesPacket;
import net.minecraft.network.protocol.game.ServerboundPlayerCommandPacket;
import net.minecraft.network.protocol.game.ServerboundPlayerInputPacket;
import net.minecraft.network.protocol.game.ServerboundSignUpdatePacket;
import net.minecraft.resources.Identifier;
import net.minecraft.resources.ResourceKey;
import net.minecraft.server.network.Filterable;
import net.minecraft.tags.ItemTags;
import net.minecraft.util.Mth;
import net.minecraft.world.InteractionHand;
import net.minecraft.world.entity.Entity;
import net.minecraft.world.entity.EquipmentSlot;
import net.minecraft.world.entity.player.Input;
import net.minecraft.world.entity.player.Inventory;
import net.minecraft.world.entity.player.Player;
import net.minecraft.world.entity.projectile.ProjectileUtil;
import net.minecraft.world.item.BlockItem;
import net.minecraft.world.item.ItemStack;
import net.minecraft.world.item.ItemUseAnimation;
import net.minecraft.world.item.Items;
import net.minecraft.world.item.component.AttackRange;
import net.minecraft.world.item.component.WritableBookContent;
import net.minecraft.world.item.component.WrittenBookContent;
import net.minecraft.world.item.enchantment.Enchantment;
import net.minecraft.world.item.enchantment.EnchantmentHelper;
import net.minecraft.world.item.enchantment.Enchantments;
import net.minecraft.world.item.enchantment.ItemEnchantments;
import net.minecraft.world.level.ClipContext;
import net.minecraft.world.level.block.entity.BlockEntity;
import net.minecraft.world.level.block.entity.HangingSignBlockEntity;
import net.minecraft.world.level.block.entity.SignBlockEntity;
import net.minecraft.world.level.block.entity.SignTextSlot;
import net.minecraft.world.level.block.state.BlockState;
import net.minecraft.world.phys.AABB;
import net.minecraft.world.phys.BlockHitResult;
import net.minecraft.world.phys.EntityHitResult;
import net.minecraft.world.phys.HitResult;
import net.minecraft.world.phys.Vec3;
import org.lwjgl.glfw.GLFW;

/**
 * Phase 8 In-World POV / Pilot Mode ("Become Bot") coordinator.
 *
 * <p>Attaches the camera to a same-server live {@link RemotePlayer}, keeps local mouse look
 * zero-latency, coalesces movement/module inputs over UDS to the Rust Azalea daemon
 * ({@code pilot_input}), and executes discrete interactions, mining ({@code AutoTool},
 * {@code FastBreak}, {@code InstantRebreak}, {@code NoInteract}), {@code AirPlace}, chat swap,
 * and sign/book rerouting through {@code pilot_action}.
 */
public final class MultiPilotController {
   private static final long INPUT_HEARTBEAT_MS = 400L;
   private static final long MACRO_TOAST_COOLDOWN_MS = 2000L;
   private static final long AVAILABILITY_CACHE_MS = 400L;
   private static final long ROSTER_PROFILE_CACHE_MS = 2000L;
   private static final int EXIT_HOTKEY_GLFW = GLFW.GLFW_KEY_F9;

   private static final AtomicBoolean INSTALLED = new AtomicBoolean(false);
   private static final AtomicBoolean START_IN_FLIGHT = new AtomicBoolean(false);

   // Strict FIFO single-thread executor for discrete pilot_action & teardown RPCs
   private static final ExecutorService ACTION_EXECUTOR = Executors.newSingleThreadExecutor(r -> {
      Thread t = new Thread(r, "tazzy-pilot-actions");
      t.setDaemon(true);
      return t;
   });

   // Active POV session state (mutated on Minecraft client thread; volatile for cross-thread readers)
   private static volatile boolean active;
   private static volatile long activeSessionId;
   private static volatile String activeWorker = "";
   private static volatile String activePlayerName = "";
   private static volatile UUID activeBotUuid;
   private static volatile RemotePlayer activeRemotePlayer;
   private static volatile int activeRemoteEntityId = -1;
   private static volatile boolean macroLocked;
   private static volatile float syncedHealth = 20.0F;
   private static volatile int syncedFood = 20;
   private static volatile int syncedSelectedSlot;
   private static volatile boolean syncedFlying;
   private static volatile long lastInvRev = -1L;

   // Authoritative local mouse look (survives server move/rotate packets & SteppedInterpolationHandler)
   private static volatile float pilotYaw;
   private static volatile float pilotPitch;
   private static volatile boolean hasPilotLook;

   // Teardown edit-packet suppression & user chat submission scope
   private static volatile boolean suppressEditPacketsDuringTeardown;
   private static final ThreadLocal<Integer> USER_CHAT_SUBMISSION_DEPTH = ThreadLocal.withInitial(() -> 0);

   // Saved main-player flight abilities for preserving legitimate server /fly
   private static boolean savedMainAbilitiesValid;
   private static boolean savedMainMayFly;
   private static float savedMainFlyingSpeed = 0.05F;

   private static CameraType savedCameraType;
   private static boolean openedGuiDuringPov;
   private static boolean exitKeyWasDown;
   private static boolean useKeyWasDown;
   private static boolean usingItemActive;
   private static int useCooldownTicks;
   private static int attackCooldownTicks;
   private static long lastMacroToastMs;

   // Coalesced single-slot latest-wins pilot_input sender
   private static final AtomicBoolean INPUT_IN_FLIGHT = new AtomicBoolean(false);
   private static final AtomicReference<JsonObject> PENDING_INPUT = new AtomicReference<>();
   private static String lastSentInputJson = "";
   private static long lastInputSendMs;

   // Authoritative block mining + FastBreak + InstantRebreak state
   private static BlockPos miningPos;
   private static Direction miningDir;
   private static float miningProgress;
   private static int miningDelayTicks;
   private static BlockPos fastBreakPacketRolledPos;
   private static boolean fastBreakPacketActive;
   private static BlockPos lastBrokenPos;
   private static Direction lastBrokenDir;
   private static int instantRebreakTicks;
   private static final Random RNG = new Random();

   // AutoTool state
   private static BlockPos autoToolTargetPos;
   private static int autoToolOriginalSlot = -1;
   private static int autoToolSwappedInvSlot = -1;
   private static int autoToolSwappedHotbarSlot = -1;
   private static int autoToolPendingHotbar = -1;
   private static int autoToolPendingInv = -1;
   private static long autoToolSwitchAtMs;
   private static long autoToolSwitchBackAtMs;

   // Cached availability & roster profile lookups for UI & TazzyBotPlayerInfoMixin
   private static final Map<String, CachedAvailability> AVAIL_CACHE = new HashMap<>();
   private static volatile Map<UUID, GameProfile> cachedRosterProfiles = Map.of();
   private static volatile long rosterProfileCacheAtMs;

   private record CachedAvailability(boolean available, long expiresAtMs) {
   }

   private MultiPilotController() {
   }

   public static void install() {
      if (INSTALLED.compareAndSet(false, true)) {
         Consumer<MultiIpcEvent> listener = MultiPilotController::onDaemonEvent;
         MultiDaemonManager.getInstance().addEventListener(listener);
      }
   }

   // ---- Status Accessors ----

   public static boolean isActive() {
      return active;
   }

   public static long activeSessionId() {
      return active ? activeSessionId : 0L;
   }

   public static boolean hasAuthoritativeLocalLook() {
      return active && hasPilotLook && !macroLocked;
   }

   public static float pilotYaw() {
      return pilotYaw;
   }

   public static float pilotPitch() {
      return pilotPitch;
   }

   public static void enforceLocalLookOnBot() {
      if (!active || !hasPilotLook || macroLocked) {
         return;
      }
      RemotePlayer bot = activeRemotePlayer;
      if (bot == null) {
         return;
      }
      float y = pilotYaw;
      float p = pilotPitch;
      bot.setYRot(y);
      bot.setXRot(p);
      bot.setYHeadRot(y);
      bot.yRotO = y;
      bot.xRotO = p;
      bot.yHeadRotO = y;
   }

   public static boolean shouldSuppressEditPacketsDuringTeardown() {
      return suppressEditPacketsDuringTeardown;
   }

   public static void beginUserChatSubmission() {
      USER_CHAT_SUBMISSION_DEPTH.set(USER_CHAT_SUBMISSION_DEPTH.get() + 1);
   }

   public static void endUserChatSubmission() {
      int next = USER_CHAT_SUBMISSION_DEPTH.get() - 1;
      if (next <= 0) {
         USER_CHAT_SUBMISSION_DEPTH.remove();
      } else {
         USER_CHAT_SUBMISSION_DEPTH.set(next);
      }
   }

   public static boolean isUserChatSubmission() {
      return USER_CHAT_SUBMISSION_DEPTH.get() > 0;
   }

   public static String activeWorker() {
      return active ? activeWorker : null;
   }

   public static String activePlayerName() {
      return active ? activePlayerName : "";
   }

   public static RemotePlayer activeRemotePlayer() {
      return active ? activeRemotePlayer : null;
   }

   public static boolean isMacroLocked() {
      return active && macroLocked;
   }

   public static boolean isPilotedEntity(Entity entity) {
      return active && entity != null && entity == activeRemotePlayer;
   }

   public static boolean isPilotedEntityId(int entityId) {
      return active && entityId >= 0 && entityId == activeRemoteEntityId;
   }

   public static float syncedHealth() {
      return syncedHealth;
   }

   public static int syncedFood() {
      return syncedFood;
   }

   /** Returns a synthetic {@link GameProfile} for any connected Multi bot so hidden-tab bots spawn as {@link RemotePlayer}. */
   public static GameProfile botProfileForUuid(UUID uuid) {
      if (uuid == null) {
         return null;
      }
      if (active && uuid.equals(activeBotUuid) && !activePlayerName.isEmpty()) {
         return new GameProfile(uuid, activePlayerName);
      }
      long now = System.currentTimeMillis();
      if (now - rosterProfileCacheAtMs > ROSTER_PROFILE_CACHE_MS) {
         rosterProfileCacheAtMs = now;
         refreshRosterProfileCache();
      }
      return cachedRosterProfiles.get(uuid);
   }

   private static void refreshRosterProfileCache() {
      JsonObject roster = MultiDaemonManager.getInstance().latestRoster();
      if (roster == null || !roster.has("bots") || !roster.get("bots").isJsonArray()) {
         cachedRosterProfiles = Map.of();
         return;
      }
      Map<UUID, GameProfile> map = new HashMap<>();
      for (JsonElement el : roster.getAsJsonArray("bots")) {
         if (!el.isJsonObject()) {
            continue;
         }
         JsonObject b = el.getAsJsonObject();
         if (!b.has("connected") || !b.get("connected").getAsBoolean()) {
            continue;
         }
         String uuidStr = str(b, "uuid");
         String username = str(b, "username");
         if (username.isEmpty()) {
            username = str(b, "player");
         }
         if (!uuidStr.isEmpty() && !username.isEmpty()) {
            try {
               UUID id = parseUuidFlexible(uuidStr);
               if (id != null) {
                  map.put(id, new GameProfile(id, username));
               }
            } catch (Throwable ignored) {
            }
         }
      }
      cachedRosterProfiles = map;
   }

   /** Cached UI helper: true when the given bot is loaded as a live {@link RemotePlayer} in {@code mc.level}. */
   public static boolean canStartPov(String workerId, String uuidStr, String username) {
      Minecraft mc = Minecraft.getInstance();
      if (mc == null || mc.level == null || mc.player == null || mc.getConnection() == null) {
         return false;
      }
      String key = (workerId == null ? "" : workerId) + "|" + (uuidStr == null ? "" : uuidStr) + "|" + (username == null ? "" : username);
      long now = System.currentTimeMillis();
      CachedAvailability cached = AVAIL_CACHE.get(key);
      if (cached != null && now < cached.expiresAtMs) {
         return cached.available;
      }
      if (AVAIL_CACHE.size() > 512) {
         AVAIL_CACHE.clear();
      }
      RemotePlayer rp = findRemotePlayer(mc, parseUuidFlexible(uuidStr), username);
      boolean ok = rp != null && !rp.isRemoved() && !rp.isPassenger();
      AVAIL_CACHE.put(key, new CachedAvailability(ok, now + AVAILABILITY_CACHE_MS));
      return ok;
   }

   // ---- Entry / Exit Lifecycle ----

   public static void startPovAsync(String botIdentifier) {
      if (botIdentifier == null || botIdentifier.isBlank()) {
         return;
      }
      install();
      Minecraft mc = Minecraft.getInstance();
      if (mc == null || mc.level == null || mc.player == null || mc.getConnection() == null) {
         TazzyChat.sendPrefixed("§cCannot enter POV outside a world.");
         return;
      }
      if (!START_IN_FLIGHT.compareAndSet(false, true)) {
         return;
      }
      String target = botIdentifier.trim();
      Util.ioPool().execute(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            JsonObject snap = mgr.pilotStart(target);
            mc.execute(() -> {
               START_IN_FLIGHT.set(false);
               completeStartOnClientThread(mc, snap);
            });
         } catch (Throwable t) {
            mc.execute(() -> {
               START_IN_FLIGHT.set(false);
               String msg = t.getMessage() != null ? t.getMessage() : "POV start failed";
               TazzyToast.write("POV failed: " + msg);
               TazzyChat.sendPrefixed("§cPOV failed: §f" + msg);
            });
         }
      });
   }

   private static void completeStartOnClientThread(Minecraft mc, JsonObject snap) {
      String worker = str(snap, "worker");
      long newSessionId = snap.has("session_id") && snap.get("session_id").isJsonPrimitive()
         ? snap.get("session_id").getAsLong()
         : 0L;
      Long sidObj = newSessionId > 0L ? newSessionId : null;
      if (mc.level == null || mc.player == null || mc.getConnection() == null) {
         stopRustPilotAsync(worker, sidObj);
         return;
      }
      String player = str(snap, "player");
      UUID uuid = parseUuidFlexible(str(snap, "uuid"));
      float hp = snap.has("health") ? snap.get("health").getAsFloat() : 20.0F;
      if (hp <= 0.0F) {
         stopRustPilotAsync(worker, sidObj);
         TazzyChat.sendPrefixed("§cCannot enter POV: bot is dead.");
         return;
      }

      RemotePlayer rp = findRemotePlayer(mc, uuid, player);
      if (rp == null || rp.isRemoved() || rp.isPassenger()) {
         stopRustPilotAsync(worker, sidObj);
         TazzyToast.read("Bot is not loaded nearby (must be in same world & tracking range).");
         TazzyChat.sendPrefixed("§cCannot enter POV: §f" + (player.isEmpty() ? worker : player) + "§c is not in tracking range or is riding.");
         return;
      }

      if (active) {
         // Rust pilot_start already replaced the prior session; tear down local state only so we
         // never issue a racing pilot_stop that could kill the newly started session.
         stopPovInternal(mc, null, false, false);
      }

      try {
         freezeLocalPlayer(mc);
         clearLocalFlightAbilities(mc);

         savedCameraType = mc.options != null ? mc.options.getCameraType() : CameraType.FIRST_PERSON;
         if (mc.options != null && savedCameraType != CameraType.FIRST_PERSON) {
            mc.options.setCameraType(CameraType.FIRST_PERSON);
         }

         activeSessionId = newSessionId;
         activeWorker = worker;
         activePlayerName = player.isEmpty() ? rp.getName().getString() : player;
         activeBotUuid = uuid != null ? uuid : rp.getUUID();
         activeRemotePlayer = rp;
         activeRemoteEntityId = rp.getId();
         macroLocked = snap.has("macro_locked") && snap.get("macro_locked").getAsBoolean();
         syncedHealth = hp;
         syncedFood = snap.has("food") ? snap.get("food").getAsInt() : 20;
         syncedSelectedSlot = snap.has("selected_slot") ? Mth.clamp(snap.get("selected_slot").getAsInt(), 0, 8) : 0;
         syncedFlying = snap.has("flying") && snap.get("flying").getAsBoolean();
         lastInvRev = snap.has("inv_rev") ? snap.get("inv_rev").getAsLong() : -1L;
         openedGuiDuringPov = false;
         useCooldownTicks = 0;
         attackCooldownTicks = 0;
         useKeyWasDown = false;
         usingItemActive = false;
         lastSentInputJson = "";
         lastInputSendMs = 0L;
         resetMiningState(mc, false);
         resetAutoToolState();
         lastBrokenPos = null;
         lastBrokenDir = null;

         if (syncedHealth > 0.0F) {
            rp.setHealth(Mth.clamp(syncedHealth, 0.01F, Math.max(1.0F, rp.getMaxHealth())));
         }
         rp.getFoodData().setFoodLevel(Mth.clamp(syncedFood, 0, 20));
         applySnapshotInventory(mc, rp, snap);
         applySnapshotPose(rp, snap, true);
         Compat263.interpSetLength(rp.getInterpolation(), 1);

         List<PovChatSwapper.ChatEntry> history = new ArrayList<>();
         if (snap.has("chat") && snap.get("chat").isJsonArray()) {
            for (JsonElement el : snap.getAsJsonArray("chat")) {
               if (!el.isJsonObject()) {
                  continue;
               }
               JsonObject c = el.getAsJsonObject();
               long ts = c.has("ts_ms") ? c.get("ts_ms").getAsLong() : System.currentTimeMillis();
               String line = str(c, "line");
               history.add(new PovChatSwapper.ChatEntry(ts, Component.literal(line)));
            }
         }
         PovChatSwapper.enter(worker, history);

         mc.setCameraEntity(rp);
         active = true;
         enforceLocalLookOnBot();

         if (mc.gui != null && mc.gui.screen() != null) {
            mc.gui.setScreen(null);
         }
         TazzyToast.init("POV active: " + activePlayerName + " (F9 or /tazzy pov stop to exit)");
      } catch (Throwable t) {
         stopPov("POV initialization failed: " + t.getMessage());
      }
   }

   public static void stopPov(String reason) {
      Minecraft mc = Minecraft.getInstance();
      if (mc != null && !mc.isSameThread()) {
         mc.execute(() -> stopPovInternal(mc, reason, true, false));
         return;
      }
      stopPovInternal(mc, reason, true, false);
   }

   private static void stopPovForSession(long expectedSessionId, String expectedWorker, String reason) {
      Minecraft mc = Minecraft.getInstance();
      Runnable task = () -> {
         if (!active) {
            return;
         }
         if (expectedSessionId > 0L && activeSessionId > 0L && expectedSessionId != activeSessionId) {
            return;
         }
         if (expectedWorker != null && !expectedWorker.isEmpty() && !expectedWorker.equals(activeWorker)) {
            return;
         }
         // Rust already emitted pilot_stopped for this session, so only run local teardown.
         stopPovInternal(mc, reason, false, false);
      };
      if (mc != null && !mc.isSameThread()) {
         mc.execute(task);
      } else {
         task.run();
      }
   }

   /** Synchronous short-timeout teardown used during Minecraft client shutdown before daemon stop. */
   public static void stopPovSyncForShutdown() {
      stopPovInternal(Minecraft.getInstance(), null, true, true);
   }

   private static void stopPovInternal(Minecraft mc, String reason, boolean sendRustStop, boolean sync) {
      boolean wasActive = active;
      String prevWorker = activeWorker;
      long prevSessionId = activeSessionId;
      RemotePlayer prevBot = activeRemotePlayer;
      boolean prevMacroLocked = macroLocked;
      boolean prevUsingItem = usingItemActive;

      // 1. Collect Rust teardown actions & clear mining progress while active/entityId are still valid.
      List<JsonObject> cleanupActions = new ArrayList<>();
      if (wasActive && prevWorker != null && !prevWorker.isEmpty()) {
         BlockPos abortPos = miningPos;
         Direction abortDir = miningDir;
         if (abortPos != null) {
            if (!prevMacroLocked && sendRustStop) {
               JsonObject abort = new JsonObject();
               abort.addProperty("bot", prevWorker);
               abort.addProperty("kind", "mine_abort");
               abort.addProperty("x", abortPos.getX());
               abort.addProperty("y", abortPos.getY());
               abort.addProperty("z", abortPos.getZ());
               abort.addProperty("dir", (abortDir != null ? abortDir : Direction.UP).getName());
               abort.addProperty("swing", false);
               cleanupActions.add(abort);
            }
            if (mc != null && mc.level != null && activeRemoteEntityId >= 0) {
               mc.level.destroyBlockProgress(activeRemoteEntityId, abortPos, -1);
            }
         }
         miningPos = null;
         miningDir = null;
         miningProgress = 0.0F;

         if (sendRustStop) {
            collectRestoreAutoToolActions(prevWorker, cleanupActions);
         }
         resetAutoToolState();

         if (prevUsingItem && !prevMacroLocked && sendRustStop) {
            JsonObject rel = new JsonObject();
            rel.addProperty("bot", prevWorker);
            rel.addProperty("kind", "release_use_item");
            cleanupActions.add(rel);
         }
      } else {
         resetMiningState(mc, false);
         resetAutoToolState();
      }

      // 2. Close sign/book/auto-GUI screens BEFORE clearing active, suppressing sign/book packets
      //    so AbstractSignEditScreen.removed() neither forwards nor leaks onto the main account.
      if (mc != null && mc.gui != null) {
         suppressEditPacketsDuringTeardown = true;
         try {
            Screen cur = mc.gui.screen();
            if (cur instanceof AbstractSignEditScreen
               || cur instanceof BookEditScreen
               || cur instanceof BookSignScreen
               || cur instanceof BookViewScreen
               || (openedGuiDuringPov && cur instanceof TazzyGuiScreen)) {
               mc.gui.setScreen(null);
            }
         } finally {
            suppressEditPacketsDuringTeardown = false;
         }
      }

      // 3. Clear active POV state.
      active = false;
      activeSessionId = 0L;
      activeWorker = "";
      activePlayerName = "";
      activeBotUuid = null;
      activeRemotePlayer = null;
      activeRemoteEntityId = -1;
      macroLocked = false;
      syncedFlying = false;
      hasPilotLook = false;
      usingItemActive = false;
      PENDING_INPUT.set(null);

      // 4. Restore chat, interpolation, main-player abilities, and camera.
      PovChatSwapper.exit();
      if (mc != null) {
         if (prevBot != null) {
            Compat263.interpSetLength(prevBot.getInterpolation(), 3);
         }
         restoreLocalFlightAbilities(mc);
         if (mc.player != null) {
            mc.setCameraEntity(mc.player);
         }
         if (mc.options != null && savedCameraType != null) {
            mc.options.setCameraType(savedCameraType);
         }
      }
      savedCameraType = null;
      openedGuiDuringPov = false;

      // 5. Execute cleanup actions followed by pilot_stop sequentially so restore never races stop.
      if (prevWorker != null && !prevWorker.isEmpty() && (sendRustStop || !cleanupActions.isEmpty())) {
         Long sidObj = prevSessionId > 0L ? prevSessionId : null;
         Runnable rustTeardown = () -> {
            try {
               MultiDaemonManager mgr = MultiDaemonManager.getInstance();
               if (!mgr.isConnected()) {
                  return;
               }
               for (JsonObject act : cleanupActions) {
                  try {
                     mgr.pilotAction(act);
                  } catch (Throwable ignored) {
                  }
               }
               if (sendRustStop) {
                  mgr.pilotStop(prevWorker, sidObj, sync ? Duration.ofMillis(1500) : null);
               }
            } catch (Throwable ignored) {
            }
         };
         if (sync) {
            rustTeardown.run();
         } else {
            ACTION_EXECUTOR.execute(rustTeardown);
         }
      }
      if (wasActive && reason != null && !reason.isBlank()) {
         TazzyToast.init(reason);
         TazzyChat.sendPrefixed("§e[POV] §f" + reason);
      }
   }

   private static void stopRustPilotAsync(String worker, Long sessionId) {
      if (worker == null || worker.isBlank()) {
         return;
      }
      ACTION_EXECUTOR.execute(() -> {
         try {
            if (MultiDaemonManager.getInstance().isConnected()) {
               MultiDaemonManager.getInstance().pilotStop(worker, sessionId);
            }
         } catch (Throwable ignored) {
         }
      });
   }

   // ---- Per-Tick Watchdog, Input Coalescer & Modules ----

   public static void tick(Minecraft mc) {
      if (!active || mc == null) {
         exitKeyWasDown = false;
         return;
      }
      if (mc.level == null || mc.player == null || mc.getConnection() == null) {
         stopPov("World closed - POV ended.");
         return;
      }
      if (!MultiDaemonManager.getInstance().isConnected()) {
         stopPov("Tazzyronth daemon disconnected - POV ended.");
         return;
      }

      // Dedicated exit hotkey (F9) when no text screen is open
      boolean f9Down = mc.gui != null && mc.gui.screen() == null && InputConstants.isKeyDown(EXIT_HOTKEY_GLFW);
      if (f9Down && !exitKeyWasDown) {
         exitKeyWasDown = true;
         stopPov("POV ended (F9).");
         return;
      }
      exitKeyWasDown = f9Down;

      RemotePlayer bot = activeRemotePlayer;
      if (bot == null || bot.isRemoved() || bot.level() != mc.level) {
         stopPov("Bot left tracking range - POV ended.");
         return;
      }
      if (bot.isPassenger()) {
         stopPov("Bot entered a vehicle - POV ended.");
         return;
      }
      if (syncedHealth <= 0.0F) {
         stopPov("Bot died - POV ended.");
         return;
      }
      if (mc.getCameraEntity() != bot) {
         stopPov("Camera changed - POV ended.");
         return;
      }
      enforceLocalLookOnBot();

      // Redirect vanilla inventory screen to Remote GUI for the piloted bot
      if (mc.gui != null) {
         Screen cur = mc.gui.screen();
         if (cur instanceof InventoryScreen || cur instanceof CreativeModeInventoryScreen) {
            openedGuiDuringPov = true;
            mc.gui.setScreen(new TazzyGuiScreen(null, List.of(activeWorker)));
         }
      }

      if (useCooldownTicks > 0) {
         useCooldownTicks--;
      }
      if (attackCooldownTicks > 0) {
         attackCooldownTicks--;
      }
      if (miningDelayTicks > 0) {
         miningDelayTicks--;
      }

      // Detect use-key release for bow/consumables/shield only when an item use actually started
      boolean useDown = isPilotControlAllowed(mc) && isKeyActuallyDown(mc.options.keyUse);
      if (useKeyWasDown && !useDown && !macroLocked && usingItemActive) {
         usingItemActive = false;
         sendSimpleAction("release_use_item");
      }
      useKeyWasDown = useDown;

      tickAutoTool(mc);
      tickInstantRebreak(mc, bot);
      sampleAndQueueInput(mc, bot);
   }

   private static void sampleAndQueueInput(Minecraft mc, RemotePlayer bot) {
      boolean allowControls = isPilotControlAllowed(mc) && !macroLocked;
      boolean fwd = allowControls && isKeyActuallyDown(mc.options.keyUp);
      boolean back = allowControls && isKeyActuallyDown(mc.options.keyDown);
      boolean left = allowControls && isKeyActuallyDown(mc.options.keyLeft);
      boolean right = allowControls && isKeyActuallyDown(mc.options.keyRight);
      boolean jump = allowControls && isKeyActuallyDown(mc.options.keyJump);
      boolean sneak = allowControls && isKeyActuallyDown(mc.options.keyShift);
      boolean sprint = allowControls && isKeyActuallyDown(mc.options.keySprint);

      float yaw = hasPilotLook ? pilotYaw : bot.getYRot();
      float pitch = Mth.clamp(hasPilotLook ? pilotPitch : bot.getXRot(), -90.0F, 90.0F);
      JsonObject payload = new JsonObject();
      payload.addProperty("bot", activeWorker);
      payload.addProperty("forward", fwd);
      payload.addProperty("backward", back);
      payload.addProperty("left", left);
      payload.addProperty("right", right);
      payload.addProperty("jump", jump);
      payload.addProperty("sneak", sneak);
      payload.addProperty("sprint", sprint);
      payload.addProperty("yaw", yaw);
      payload.addProperty("pitch", pitch);
      payload.addProperty("has_look", true);
      payload.add("mods", MultiPilotModuleSampler.sampleRustMovementMods());

      String serialized = payload.toString();
      long now = System.currentTimeMillis();
      if (!serialized.equals(lastSentInputJson) || now - lastInputSendMs >= INPUT_HEARTBEAT_MS) {
         lastSentInputJson = serialized;
         lastInputSendMs = now;
         enqueueLatestInput(payload);
      }
   }

   private static void enqueueLatestInput(JsonObject payload) {
      PENDING_INPUT.set(payload);
      if (INPUT_IN_FLIGHT.compareAndSet(false, true)) {
         Util.ioPool().execute(MultiPilotController::drainInputQueue);
      }
   }

   private static void drainInputQueue() {
      try {
         while (active) {
            JsonObject next = PENDING_INPUT.getAndSet(null);
            if (next == null) {
               break;
            }
            try {
               JsonObject res = MultiDaemonManager.getInstance().pilotInput(next);
               if (res != null && res.has("macro_locked")) {
                  macroLocked = res.get("macro_locked").getAsBoolean();
               }
            } catch (Throwable ignored) {
               break;
            }
         }
      } finally {
         INPUT_IN_FLIGHT.set(false);
         if (active && PENDING_INPUT.get() != null && INPUT_IN_FLIGHT.compareAndSet(false, true)) {
            Util.ioPool().execute(MultiPilotController::drainInputQueue);
         }
      }
   }

   // ---- Zero-Latency Mouse Look, Scroll, Pick, Attack, Mining, Use, Keybinds ----

   public static boolean onTurn(Entity entity, double deltaYaw, double deltaPitch) {
      if (!active) {
         return false;
      }
      Minecraft mc = Minecraft.getInstance();
      if (mc == null || mc.player == null || entity != mc.player) {
         return false;
      }
      RemotePlayer bot = activeRemotePlayer;
      if (bot == null) {
         return true;
      }
      if (!macroLocked) {
         float baseYaw = hasPilotLook ? pilotYaw : bot.getYRot();
         float basePitch = hasPilotLook ? pilotPitch : bot.getXRot();
         pilotYaw = baseYaw + (float)(deltaYaw * 0.15);
         pilotPitch = Mth.clamp(basePitch + (float)(deltaPitch * 0.15), -90.0F, 90.0F);
         hasPilotLook = true;
         enforceLocalLookOnBot();
      }
      return true;
   }

   public static boolean onScroll(double vertical) {
      if (!active || vertical == 0.0) {
         return false;
      }
      Minecraft mc = Minecraft.getInstance();
      if (mc == null || (mc.gui != null && mc.gui.screen() != null)) {
         return false;
      }
      if (guardMacroLock()) {
         return true;
      }
      int step = vertical > 0.0 ? -1 : 1;
      int next = (syncedSelectedSlot + step + 9) % 9;
      sendHotbarSlot(next);
      return true;
   }

   /** Authoritative raycast pick from the piloted bot's eyes using bot reach & ATTACK_RANGE. */
   public static HitResult pickForPilot(Minecraft mc, float partialTick) {
      RemotePlayer bot = activeRemotePlayer;
      if (!active || mc == null || mc.level == null || bot == null) {
         return null;
      }
      enforceLocalLookOnBot();
      Vec3 eye = bot.getEyePosition(partialTick);
      Vec3 view = bot.getViewVector(partialTick);
      double blockReach = 4.5;
      double entityReach = 3.0;
      ItemStack main = bot.getMainHandItem();
      AttackRange ar = main.get(DataComponents.ATTACK_RANGE);
      if (ar != null) {
         entityReach = Math.max(entityReach, ar.maxReach());
      }
      double maxReach = Math.max(blockReach, entityReach);
      Vec3 end = eye.add(view.scale(maxReach));

      HitResult blockHit = mc.level.clip(new ClipContext(eye, end, ClipContext.Block.OUTLINE, ClipContext.Fluid.NONE, bot));
      double entityMaxDistSq = entityReach * entityReach;
      if (blockHit.getType() != HitResult.Type.MISS) {
         entityMaxDistSq = Math.min(entityMaxDistSq, blockHit.getLocation().distanceToSqr(eye));
      }

      AABB searchBox = bot.getBoundingBox().expandTowards(view.scale(entityReach)).inflate(1.0);
      EntityHitResult entityHit = ProjectileUtil.getEntityHitResult(
         bot,
         eye,
         eye.add(view.scale(entityReach)),
         searchBox,
         e -> e != bot && e != mc.player && !e.isSpectator() && e.isPickable(),
         entityMaxDistSq
      );
      if (entityHit != null) {
         mc.crosshairPickEntity = entityHit.getEntity();
         return entityHit;
      }
      mc.crosshairPickEntity = null;
      if (blockHit.getType() == HitResult.Type.BLOCK && blockHit.getLocation().distanceToSqr(eye) > blockReach * blockReach) {
         return BlockHitResult.miss(blockHit.getLocation(), Direction.getApproximateNearest(view.x, view.y, view.z), BlockPos.containing(blockHit.getLocation()));
      }
      return blockHit;
   }

   public static boolean onStartAttack(Minecraft mc) {
      if (!active) {
         return false;
      }
      if (guardMacroLock()) {
         return true;
      }
      RemotePlayer bot = activeRemotePlayer;
      if (mc == null || mc.level == null || bot == null || mc.hitResult == null) {
         return true;
      }
      if (attackCooldownTicks > 0) {
         return true;
      }
      HitResult hit = mc.hitResult;
      if (hit instanceof EntityHitResult entityHit) {
         if (MultiPilotModuleSampler.isNoInteractAttackBlocked(entityHit)) {
            return true;
         }
         Entity target = entityHit.getEntity();
         JsonObject p = new JsonObject();
         p.addProperty("bot", activeWorker);
         p.addProperty("kind", "attack");
         p.addProperty("entity_uuid", target.getUUID().toString());
         p.addProperty("entity_id", target.getId());
         sendActionAsync(p);
         Compat263.swing(bot, InteractionHand.MAIN_HAND);
         attackCooldownTicks = 2;
         return true;
      }
      if (hit instanceof BlockHitResult blockHit && blockHit.getType() == HitResult.Type.BLOCK) {
         BlockPos pos = blockHit.getBlockPos();
         Direction dir = blockHit.getDirection();
         BlockState state = mc.level.getBlockState(pos);
         if (!state.isAir() && !MultiPilotModuleSampler.isNoInteractBlockMineBlocked(pos, dir)) {
            startMiningBlock(mc, bot, pos, dir, state);
         }
         return true;
      }
      sendSimpleAction("swing");
      Compat263.swing(bot, InteractionHand.MAIN_HAND);
      return true;
   }

   public static boolean onContinueAttack(Minecraft mc, boolean leftClick) {
      if (!active) {
         return false;
      }
      if (macroLocked) {
         resetMiningState(mc, false);
         return true;
      }
      RemotePlayer bot = activeRemotePlayer;
      if (mc == null || mc.level == null || bot == null) {
         return true;
      }
      if (!leftClick || !isPilotControlAllowed(mc)) {
         resetMiningState(mc, true);
         scheduleAutoToolSwitchBack();
         return true;
      }
      if (!(mc.hitResult instanceof BlockHitResult blockHit) || blockHit.getType() != HitResult.Type.BLOCK) {
         resetMiningState(mc, true);
         scheduleAutoToolSwitchBack();
         return true;
      }
      BlockPos pos = blockHit.getBlockPos();
      Direction dir = blockHit.getDirection();
      BlockState state = mc.level.getBlockState(pos);
      if (state.isAir() || MultiPilotModuleSampler.isNoInteractBlockMineBlocked(pos, dir)) {
         resetMiningState(mc, true);
         scheduleAutoToolSwitchBack();
         return true;
      }
      if (!pos.equals(miningPos)) {
         if (miningDelayTicks > 0) {
            return true;
         }
         startMiningBlock(mc, bot, pos, dir, state);
         return true;
      }
      continueMiningBlock(mc, bot, pos, dir, state);
      return true;
   }

   private static void startMiningBlock(Minecraft mc, RemotePlayer bot, BlockPos pos, Direction dir, BlockState state) {
      if (miningPos != null && !miningPos.equals(pos)) {
         resetMiningState(mc, true);
      }
      maybeScheduleAutoTool(mc, bot, pos, state);
      miningPos = pos.immutable();
      miningDir = dir;
      miningProgress = 0.0F;
      lastBrokenPos = pos.immutable();
      lastBrokenDir = dir;

      boolean fastBreak = MultiPilotModuleSampler.isFastBreakEnabled() && MultiPilotModuleSampler.fastBreakMatchesBlock(state);
      String fbMode = fastBreak ? MultiPilotModuleSampler.fastBreakMode() : "";
      if (fastBreak && "Packet".equalsIgnoreCase(fbMode)) {
         if (!pos.equals(fastBreakPacketRolledPos)) {
            fastBreakPacketRolledPos = pos.immutable();
            fastBreakPacketActive = RNG.nextInt(100) < MultiPilotModuleSampler.fastBreakActivationChance();
         }
      } else {
         fastBreakPacketActive = false;
      }

      float baseDelta = computeDestroyDelta(mc, bot, pos, state);
      sendMineAction("mine_start", pos, dir, true);
      Compat263.swing(bot, InteractionHand.MAIN_HAND);

      boolean instant = baseDelta >= 1.0F
         || (fastBreak && "Damage".equalsIgnoreCase(fbMode) && MultiPilotModuleSampler.fastBreakInstamine() && baseDelta > 0.5F);
      if (instant) {
         finishMiningBlock(mc, pos, dir, fastBreak && "Damage".equalsIgnoreCase(fbMode) && MultiPilotModuleSampler.fastBreakGrimBypass());
      }
   }

   private static void continueMiningBlock(Minecraft mc, RemotePlayer bot, BlockPos pos, Direction dir, BlockState state) {
      float delta = computeDestroyDelta(mc, bot, pos, state);
      boolean fastBreak = MultiPilotModuleSampler.isFastBreakEnabled() && MultiPilotModuleSampler.fastBreakMatchesBlock(state);
      String fbMode = fastBreak ? MultiPilotModuleSampler.fastBreakMode() : "";

      if (fastBreak) {
         if ("Normal".equalsIgnoreCase(fbMode)) {
            delta *= (float)MultiPilotModuleSampler.fastBreakModifier();
         } else if ("Haste".equalsIgnoreCase(fbMode)) {
            delta *= 1.0F + MultiPilotModuleSampler.fastBreakHasteAmplifier() * 0.2F;
         } else if ("Damage".equalsIgnoreCase(fbMode) && miningProgress > 0.0F && miningProgress + delta >= 0.7F) {
            miningProgress = 1.0F;
         } else if ("Packet".equalsIgnoreCase(fbMode) && fastBreakPacketActive) {
            sendMineAction("mine_stop", pos, dir, false);
         }
      }

      miningProgress += Math.max(0.0F, delta);
      int stage = Mth.clamp((int)(miningProgress * 10.0F) - 1, 0, 9);
      mc.level.destroyBlockProgress(bot.getId(), pos, stage);
      Compat263.swing(bot, InteractionHand.MAIN_HAND);

      if (miningProgress >= 1.0F) {
         finishMiningBlock(mc, pos, dir, fastBreak && "Damage".equalsIgnoreCase(fbMode) && MultiPilotModuleSampler.fastBreakGrimBypass());
      }
   }

   private static void finishMiningBlock(Minecraft mc, BlockPos pos, Direction dir, boolean grimBypass) {
      sendMineAction("mine_stop", pos, dir, true);
      if (grimBypass) {
         sendMineAction("mine_abort", pos.above(), dir, false);
      }
      if (mc.level != null && activeRemotePlayer != null) {
         mc.level.destroyBlockProgress(activeRemotePlayer.getId(), pos, -1);
      }
      lastBrokenPos = pos.immutable();
      lastBrokenDir = dir;
      miningPos = null;
      miningDir = null;
      miningProgress = 0.0F;
      miningDelayTicks = 5;
   }

   private static float computeDestroyDelta(Minecraft mc, RemotePlayer bot, BlockPos pos, BlockState state) {
      float hardness = state.getDestroySpeed(mc.level, pos);
      if (hardness < 0.0F) {
         return 0.0F;
      }
      if (hardness == 0.0F) {
         return 1.0F;
      }
      ItemStack held = bot.getMainHandItem();
      float speed = held.isEmpty() ? 1.0F : Math.max(1.0F, BlockBreakSpeedHelper.breakSpeed(mc, held, state));
      if (!bot.onGround()) {
         speed /= 5.0F;
      }
      int divisor = (!state.requiresCorrectToolForDrops() || held.isCorrectToolForDrops(state)) ? 30 : 100;
      return speed / hardness / divisor;
   }

   private static void resetMiningState(Minecraft mc, boolean sendAbort) {
      BlockPos pos = miningPos;
      Direction dir = miningDir;
      miningPos = null;
      miningDir = null;
      miningProgress = 0.0F;
      if (pos != null) {
         if (sendAbort && active && !macroLocked) {
            sendMineAction("mine_abort", pos, dir != null ? dir : Direction.UP, false);
         }
         if (mc != null && mc.level != null && activeRemoteEntityId >= 0) {
            mc.level.destroyBlockProgress(activeRemoteEntityId, pos, -1);
         }
      }
   }

   public static boolean onStartUseItem(Minecraft mc) {
      if (!active) {
         return false;
      }
      if (guardMacroLock()) {
         return true;
      }
      RemotePlayer bot = activeRemotePlayer;
      if (mc == null || mc.level == null || bot == null) {
         return true;
      }
      if (useCooldownTicks > 0) {
         return true;
      }
      useCooldownTicks = 4;

      HitResult hit = mc.hitResult;

      // Entity interact
      if (hit instanceof EntityHitResult entityHit) {
         for (InteractionHand hand : InteractionHand.values()) {
            if (MultiPilotModuleSampler.isNoInteractUseBlocked(entityHit, hand)) {
               continue;
            }
            Entity target = entityHit.getEntity();
            Vec3 rel = entityHit.getLocation().subtract(target.position());
            JsonObject p = new JsonObject();
            p.addProperty("bot", activeWorker);
            p.addProperty("kind", "interact_entity");
            p.addProperty("entity_uuid", target.getUUID().toString());
            p.addProperty("entity_id", target.getId());
            p.addProperty("hand", hand == InteractionHand.OFF_HAND ? "off" : "main");
            p.addProperty("x", rel.x);
            p.addProperty("y", rel.y);
            p.addProperty("z", rel.z);
            p.addProperty("sneak", isKeyActuallyDown(mc.options.keyShift));
            p.addProperty("swing", true);
            sendActionAsync(p);
            Compat263.swing(bot, hand);
            return true;
         }
         return true;
      }

      // 3. Block interact (prefer OFF_HAND for block placement/use when main hand has no block action)
      if (hit instanceof BlockHitResult blockHit && blockHit.getType() == HitResult.Type.BLOCK) {
         ItemStack main = bot.getMainHandItem();
         ItemStack off = bot.getOffhandItem();
         boolean mainBlocked = MultiPilotModuleSampler.isNoInteractUseBlocked(blockHit, InteractionHand.MAIN_HAND);
         boolean offBlocked = MultiPilotModuleSampler.isNoInteractUseBlocked(blockHit, InteractionHand.OFF_HAND);
         boolean sneaking = isKeyActuallyDown(mc.options.keyShift);
         boolean blockInteractive = !sneaking && isLikelyInteractiveBlock(mc, blockHit.getBlockPos());
         InteractionHand chosen = null;
         if (!mainBlocked) {
            boolean preferOffhand = !offBlocked
               && !off.isEmpty()
               && !blockInteractive
               && (main.isEmpty() || (!(main.getItem() instanceof BlockItem) && off.getItem() instanceof BlockItem));
            chosen = preferOffhand ? InteractionHand.OFF_HAND : InteractionHand.MAIN_HAND;
         } else if (!offBlocked) {
            chosen = InteractionHand.OFF_HAND;
         }
         if (chosen != null) {
            sendUseItemOn(blockHit, chosen);
            Compat263.swing(bot, chosen);
         }
         return true;
      }

      // 4. Air use (open local BookEditScreen for writable book; fall back to offhand for shield/food/book/throwables)
      ItemStack main = bot.getMainHandItem();
      ItemStack off = bot.getOffhandItem();
      if (main.is(Items.WRITABLE_BOOK) && mc.gui != null) {
         WritableBookContent content = main.getOrDefault(DataComponents.WRITABLE_BOOK_CONTENT, WritableBookContent.EMPTY);
         mc.gui.setScreen(new BookEditScreen(bot, main, InteractionHand.MAIN_HAND, content));
         return true;
      }
      InteractionHand airHand = null;
      ItemStack airStack = ItemStack.EMPTY;
      boolean mainContinuous = isContinuousUseItem(bot, main);
      boolean offContinuous = isContinuousUseItem(bot, off);
      if (!main.isEmpty() && (mainContinuous || !offContinuous || isInstantAirUseItem(main))) {
         airHand = InteractionHand.MAIN_HAND;
         airStack = main;
      } else if (off.is(Items.WRITABLE_BOOK) && mc.gui != null) {
         WritableBookContent content = off.getOrDefault(DataComponents.WRITABLE_BOOK_CONTENT, WritableBookContent.EMPTY);
         mc.gui.setScreen(new BookEditScreen(bot, off, InteractionHand.OFF_HAND, content));
         return true;
      } else if (!off.isEmpty()) {
         airHand = InteractionHand.OFF_HAND;
         airStack = off;
      }
      if (airHand != null) {
         usingItemActive = isContinuousUseItem(bot, airStack);
         float yaw = hasPilotLook ? pilotYaw : bot.getYRot();
         float pitch = Mth.clamp(hasPilotLook ? pilotPitch : bot.getXRot(), -90.0F, 90.0F);
         JsonObject p = new JsonObject();
         p.addProperty("bot", activeWorker);
         p.addProperty("kind", "use_item");
         p.addProperty("hand", airHand == InteractionHand.OFF_HAND ? "off" : "main");
         p.addProperty("yaw", yaw);
         p.addProperty("pitch", pitch);
         sendActionAsync(p);
      }
      return true;
   }

   private static boolean isContinuousUseItem(RemotePlayer bot, ItemStack stack) {
      return stack != null && !stack.isEmpty()
         && stack.getUseAnimation() != ItemUseAnimation.NONE
         && stack.getUseDuration(bot) > 0;
   }

   private static boolean isInstantAirUseItem(ItemStack stack) {
      if (stack == null || stack.isEmpty()) {
         return false;
      }
      return stack.is(Items.ENDER_PEARL)
         || stack.is(Items.SNOWBALL)
         || stack.is(Items.EGG)
         || stack.is(Items.WIND_CHARGE)
         || stack.is(Items.FIREWORK_ROCKET)
         || stack.is(Items.SPLASH_POTION)
         || stack.is(Items.LINGERING_POTION)
         || stack.is(Items.EXPERIENCE_BOTTLE)
         || stack.is(Items.FISHING_ROD)
         || stack.is(Items.WRITTEN_BOOK)
         || stack.is(Items.MAP)
         || stack.is(Items.ENDER_EYE);
   }

   private static boolean isLikelyInteractiveBlock(Minecraft mc, BlockPos pos) {
      if (mc == null || mc.level == null || pos == null) {
         return false;
      }
      BlockState state = mc.level.getBlockState(pos);
      if (state.getMenuProvider(mc.level, pos) != null) {
         return true;
      }
      if (mc.level.getBlockEntity(pos) != null) {
         return true;
      }
      String path = net.minecraft.core.registries.BuiltInRegistries.BLOCK.getKey(state.getBlock()).getPath();
      return path.contains("door")
         || path.contains("gate")
         || path.contains("button")
         || path.contains("lever")
         || path.contains("bed")
         || path.contains("crafting_table")
         || path.contains("anvil")
         || path.contains("bell")
         || path.contains("note_block")
         || path.contains("repeater")
         || path.contains("comparator")
         || path.contains("daylight_detector")
         || path.contains("jukebox")
         || path.contains("cauldron")
         || path.contains("composter")
         || path.contains("respawn_anchor")
         || path.contains("lodestone");
   }

   public static boolean onHandleKeybinds(Minecraft mc) {
      if (!active || mc == null || mc.options == null) {
         return false;
      }
      // Hotbar keys 1..9
      for (int i = 0; i < 9 && i < mc.options.keyHotbarSlots.length; i++) {
         while (mc.options.keyHotbarSlots[i].consumeClick()) {
            if (!guardMacroLock()) {
               sendHotbarSlot(i);
            }
         }
      }
      // Drop (Ctrl = drop full stack)
      while (mc.options.keyDrop.consumeClick()) {
         if (!guardMacroLock()) {
            boolean ctrl = InputConstants.isKeyDown(GLFW.GLFW_KEY_LEFT_CONTROL) || InputConstants.isKeyDown(GLFW.GLFW_KEY_RIGHT_CONTROL);
            sendDrop(ctrl);
         }
      }
      // Swap offhand
      while (mc.options.keySwapOffhand.consumeClick()) {
         if (!guardMacroLock()) {
            sendSimpleAction("swap_offhand");
         }
      }
      // Inventory -> open Remote GUI for piloted bot
      while (mc.options.keyInventory.consumeClick()) {
         if (mc.gui != null) {
            openedGuiDuringPov = true;
            mc.gui.setScreen(new TazzyGuiScreen(null, List.of(activeWorker)));
         }
      }
      // Swallow pick-item & advancements & social interactions
      while (mc.options.keyPickItem.consumeClick()) {
      }
      return true;
   }

   public static boolean onPilotChatOrCommand(String line) {
      if (!active || line == null) {
         return false;
      }
      sendPilotChat(line);
      return true;
   }

   public static boolean onEditPacket(Packet<?> packet) {
      if (!active || packet == null) {
         return false;
      }
      if (packet instanceof ServerboundSignUpdatePacket sign) {
         JsonObject p = new JsonObject();
         p.addProperty("bot", activeWorker);
         p.addProperty("kind", "sign_update");
         p.addProperty("x", sign.pos().getX());
         p.addProperty("y", sign.pos().getY());
         p.addProperty("z", sign.pos().getZ());
         p.addProperty("front", sign.slot() == SignTextSlot.FRONT);
         JsonArray arr = new JsonArray();
         List<String> lines = sign.lines();
         for (int i = 0; i < 4; i++) {
            arr.add(i < lines.size() && lines.get(i) != null ? lines.get(i) : "");
         }
         p.add("lines", arr);
         sendActionAsync(p);
         return true;
      }
      if (packet instanceof ServerboundEditBookPacket book) {
         JsonObject p = new JsonObject();
         p.addProperty("bot", activeWorker);
         p.addProperty("kind", "edit_book");
         p.addProperty("slot", book.slot() <= 8 ? syncedSelectedSlot : book.slot());
         JsonArray arr = new JsonArray();
         for (String page : book.pages()) {
            arr.add(page != null ? page : "");
         }
         p.add("pages", arr);
         Optional<String> title = book.title();
         if (title.isPresent()) {
            p.addProperty("title", title.get());
         }
         sendActionAsync(p);
         return true;
      }
      return false;
   }

   // ---- AutoTool & InstantRebreak ----

   private static void maybeScheduleAutoTool(Minecraft mc, RemotePlayer bot, BlockPos pos, BlockState state) {
      if (!MultiPilotModuleSampler.isAutoToolEnabled()) {
         return;
      }
      if (MultiPilotModuleSampler.autoToolRequireSneaking() && !isKeyActuallyDown(mc.options.keyShift)) {
         return;
      }
      autoToolSwitchBackAtMs = 0L;
      if (pos.equals(autoToolTargetPos)) {
         return;
      }
      autoToolTargetPos = pos.immutable();
      Inventory inv = bot.getInventory();
      int selected = syncedSelectedSlot;
      boolean ignoreDur = MultiPilotModuleSampler.autoToolIgnoreDurability();
      boolean preferSilk = MultiPilotModuleSampler.autoToolPreferSilkTouch();
      int maxSlot = MultiPilotModuleSampler.autoToolConsiderInventory() ? 35 : 8;

      int bestSlot = findBestToolSlot(mc, inv, state, selected, maxSlot, ignoreDur, preferSilk);
      if (bestSlot < 0 && preferSilk) {
         bestSlot = findBestToolSlot(mc, inv, state, selected, maxSlot, ignoreDur, false);
      }
      if (bestSlot < 0 || bestSlot == selected) {
         return;
      }
      if (autoToolOriginalSlot < 0) {
         autoToolOriginalSlot = selected;
      }
      if (bestSlot < 9) {
         autoToolPendingHotbar = bestSlot;
         autoToolPendingInv = -1;
      } else {
         autoToolPendingInv = bestSlot;
         autoToolPendingHotbar = selected;
      }
      int delay = jitterDelayMs(MultiPilotModuleSampler.autoToolSwitchDelayMs());
      autoToolSwitchAtMs = System.currentTimeMillis() + delay;
   }

   private static int findBestToolSlot(Minecraft mc, Inventory inv, BlockState state, int selected, int maxSlot, boolean ignoreDur, boolean requireSilk) {
      ItemStack held = inv.getItem(selected);
      float heldSpeed = isToolCandidateUsable(held, ignoreDur, requireSilk) ? BlockBreakSpeedHelper.breakSpeed(mc, held, state) : 0.0F;
      int bestSlot = -1;
      float bestSpeed = Math.max(1.0F, heldSpeed);
      int bestTie = Integer.MAX_VALUE;

      for (int slot = 0; slot <= maxSlot; slot++) {
         ItemStack stack = inv.getItem(slot);
         if (!isToolCandidateUsable(stack, ignoreDur, requireSilk)) {
            continue;
         }
         float speed = BlockBreakSpeedHelper.breakSpeed(mc, stack, state);
         if (speed <= 1.0F) {
            continue;
         }
         int tie = slot < 9 ? Math.abs(slot - selected) : 100 + slot;
         if (speed > bestSpeed + 1e-4F || (Math.abs(speed - bestSpeed) <= 1e-4F && bestSlot >= 0 && tie < bestTie)) {
            bestSpeed = speed;
            bestSlot = slot;
            bestTie = tie;
         }
      }
      return bestSlot;
   }

   private static boolean isToolCandidateUsable(ItemStack stack, boolean ignoreDurability, boolean requireSilk) {
      if (stack == null || stack.isEmpty()) {
         return false;
      }
      if (!ignoreDurability && stack.isDamageableItem()) {
         int remaining = stack.getMaxDamage() - stack.getDamageValue();
         if (remaining <= 2) {
            return false;
         }
      }
      if (requireSilk) {
         var enchants = EnchantmentHelper.getEnchantmentsForCrafting(stack);
         boolean hasSilk = false;
         for (var entry : enchants.entrySet()) {
            if (entry.getKey().is(Enchantments.SILK_TOUCH) && entry.getIntValue() > 0) {
               hasSilk = true;
               break;
            }
         }
         return hasSilk;
      }
      return true;
   }

   private static void scheduleAutoToolSwitchBack() {
      autoToolTargetPos = null;
      autoToolPendingHotbar = -1;
      autoToolPendingInv = -1;
      autoToolSwitchAtMs = 0L;
      if (MultiPilotModuleSampler.isAutoToolEnabled()
         && MultiPilotModuleSampler.autoToolSwitchBack()
         && (autoToolOriginalSlot >= 0 || autoToolSwappedInvSlot >= 0)
         && autoToolSwitchBackAtMs == 0L) {
         autoToolSwitchBackAtMs = System.currentTimeMillis() + jitterDelayMs(MultiPilotModuleSampler.autoToolSwitchBackDelayMs());
      }
   }

   private static void tickAutoTool(Minecraft mc) {
      long now = System.currentTimeMillis();
      if (autoToolSwitchAtMs > 0L && now >= autoToolSwitchAtMs) {
         autoToolSwitchAtMs = 0L;
         if (autoToolPendingInv >= 9 && autoToolPendingHotbar >= 0) {
            int invSlot = autoToolPendingInv;
            int hb = autoToolPendingHotbar;
            autoToolPendingInv = -1;
            autoToolPendingHotbar = -1;
            // Undo any prior inventory swap first so multi-block mining across different tools stays consistent.
            if (autoToolSwappedInvSlot >= 9 && autoToolSwappedHotbarSlot >= 0) {
               if (autoToolSwappedInvSlot == invSlot && autoToolSwappedHotbarSlot == hb) {
                  return;
               }
               int prevInv = autoToolSwappedInvSlot;
               int prevHb = autoToolSwappedHotbarSlot;
               autoToolSwappedInvSlot = -1;
               autoToolSwappedHotbarSlot = -1;
               sendSwapInvSlot(prevInv, prevHb);
            }
            autoToolSwappedInvSlot = invSlot;
            autoToolSwappedHotbarSlot = hb;
            sendSwapInvSlot(invSlot, hb);
         } else if (autoToolPendingHotbar >= 0) {
            int hb = autoToolPendingHotbar;
            autoToolPendingHotbar = -1;
            sendHotbarSlot(hb);
         }
      }
      if (autoToolSwitchBackAtMs > 0L && now >= autoToolSwitchBackAtMs) {
         autoToolSwitchBackAtMs = 0L;
         List<JsonObject> actions = new ArrayList<>();
         collectRestoreAutoToolActions(activeWorker, actions);
         resetAutoToolState();
         if (!actions.isEmpty()) {
            ACTION_EXECUTOR.execute(() -> {
               MultiDaemonManager mgr = MultiDaemonManager.getInstance();
               for (JsonObject act : actions) {
                  try {
                     mgr.pilotAction(act);
                  } catch (Throwable ignored) {
                  }
               }
            });
         }
      }
   }

   private static void collectRestoreAutoToolActions(String worker, List<JsonObject> out) {
      if (worker == null || worker.isBlank() || out == null) {
         return;
      }
      int invSlot = autoToolSwappedInvSlot;
      int swappedHb = autoToolSwappedHotbarSlot;
      int origSlot = autoToolOriginalSlot;
      autoToolSwappedInvSlot = -1;
      autoToolSwappedHotbarSlot = -1;
      autoToolOriginalSlot = -1;
      if (invSlot >= 9 && swappedHb >= 0 && swappedHb < 9) {
         swapLocalInventoryMirror(invSlot, swappedHb);
         JsonObject p = new JsonObject();
         p.addProperty("bot", worker);
         p.addProperty("kind", "swap_inv_slot");
         p.addProperty("inv_slot", invSlot);
         p.addProperty("hotbar_slot", swappedHb);
         out.add(p);
      }
      if (origSlot >= 0 && origSlot < 9 && origSlot != syncedSelectedSlot) {
         syncedSelectedSlot = origSlot;
         if (activeRemotePlayer != null) {
            activeRemotePlayer.getInventory().setSelectedSlot(origSlot);
         }
         JsonObject p = new JsonObject();
         p.addProperty("bot", worker);
         p.addProperty("kind", "hotbar");
         p.addProperty("slot", origSlot);
         out.add(p);
      }
   }

   private static void resetAutoToolState() {
      autoToolTargetPos = null;
      autoToolOriginalSlot = -1;
      autoToolSwappedInvSlot = -1;
      autoToolSwappedHotbarSlot = -1;
      autoToolPendingHotbar = -1;
      autoToolPendingInv = -1;
      autoToolSwitchAtMs = 0L;
      autoToolSwitchBackAtMs = 0L;
   }

   private static int jitterDelayMs(int baseMs) {
      if (baseMs <= 0) {
         return 0;
      }
      int spread = Mth.clamp((int)Math.round(baseMs * 0.55), 15, 180);
      return baseMs + RNG.nextInt(spread + 1);
   }

   private static void tickInstantRebreak(Minecraft mc, RemotePlayer bot) {
      if (macroLocked || !MultiPilotModuleSampler.isInstantRebreakEnabled() || lastBrokenPos == null || lastBrokenDir == null) {
         return;
      }
      if (mc.level.isOutsideBuildHeight(lastBrokenPos)) {
         return;
      }
      BlockState state = mc.level.getBlockState(lastBrokenPos);
      if (state.isAir() || MultiPilotModuleSampler.isNoInteractBlockMineBlocked(lastBrokenPos, lastBrokenDir)) {
         return;
      }
      if (MultiPilotModuleSampler.instantRebreakOnlyPick() && !bot.getMainHandItem().is(ItemTags.PICKAXES)) {
         return;
      }
      if (instantRebreakTicks > 0) {
         instantRebreakTicks--;
         return;
      }
      instantRebreakTicks = MultiPilotModuleSampler.instantRebreakDelay();
      if (MultiPilotModuleSampler.instantRebreakRotate()) {
         Vec3 eye = bot.getEyePosition();
         Vec3 center = Vec3.atCenterOf(lastBrokenPos);
         double dx = center.x - eye.x;
         double dy = center.y - eye.y;
         double dz = center.z - eye.z;
         double horiz = Math.max(1e-6, Math.hypot(dx, dz));
         float yaw = (float)Math.toDegrees(Math.atan2(-dx, dz));
         float pitch = (float)Mth.clamp(Math.toDegrees(Math.atan2(-dy, horiz)), -90.0, 90.0);
         pilotYaw = yaw;
         pilotPitch = pitch;
         hasPilotLook = true;
         enforceLocalLookOnBot();
      }
      sendMineAction("mine_stop", lastBrokenPos, lastBrokenDir, true);
      Compat263.swing(bot, InteractionHand.MAIN_HAND);
   }

   // ---- Daemon Event Handling (pilot_sync, pilot_prompt, pilot_stopped, chat, daemon_disconnected) ----

   private static void onDaemonEvent(MultiIpcEvent ev) {
      if (ev == null || ev.data() == null) {
         return;
      }
      String topic = ev.topic();
      JsonObject data = ev.data();
      if ("daemon_disconnected".equals(topic)) {
         if (active) {
            stopPov("Multi daemon disconnected - POV ended.");
         }
         return;
      }
      if (!active) {
         return;
      }
      String w = str(data, "worker");
      long evSid = data.has("session_id") && data.get("session_id").isJsonPrimitive()
         ? data.get("session_id").getAsLong()
         : 0L;
      if ("chat".equals(topic)) {
         if (w.equals(activeWorker)) {
            String line = str(data, "line");
            if (!line.isEmpty()) {
               PovChatSwapper.onBotChat(w, Component.literal(line));
            }
         }
         return;
      }
      if (evSid > 0L && activeSessionId > 0L && evSid != activeSessionId) {
         return;
      }
      if ("pilot_stopped".equals(topic)) {
         if (w.isEmpty() || w.equals(activeWorker)) {
            String reason = str(data, "reason");
            stopPovForSession(evSid, w, reason.isEmpty() ? "POV ended." : reason);
         }
         return;
      }
      if ("pilot_prompt".equals(topic) && w.equals(activeWorker)) {
         Minecraft mc = Minecraft.getInstance();
         if (mc != null) {
            mc.execute(() -> handlePilotPromptOnClientThread(mc, data, evSid));
         }
         return;
      }
      if ("pilot_sync".equals(topic) && w.equals(activeWorker)) {
         Minecraft mc = Minecraft.getInstance();
         if (mc != null) {
            mc.execute(() -> applyPilotSyncOnClientThread(mc, data, evSid));
         }
      }
   }

   private static void applyPilotSyncOnClientThread(Minecraft mc, JsonObject data, long evSid) {
      if (!active || !str(data, "worker").equals(activeWorker)) {
         return;
      }
      if (evSid > 0L && activeSessionId > 0L && evSid != activeSessionId) {
         return;
      }
      RemotePlayer bot = activeRemotePlayer;
      if (bot == null || bot.isRemoved()) {
         return;
      }
      macroLocked = data.has("macro_locked") && data.get("macro_locked").getAsBoolean();
      if (data.has("health")) {
         syncedHealth = data.get("health").getAsFloat();
         if (syncedHealth > 0.0F) {
            bot.setHealth(Mth.clamp(syncedHealth, 0.01F, Math.max(1.0F, bot.getMaxHealth())));
         }
      }
      if (data.has("food")) {
         syncedFood = data.get("food").getAsInt();
         bot.getFoodData().setFoodLevel(Mth.clamp(syncedFood, 0, 20));
      }
      if (data.has("selected_slot")) {
         syncedSelectedSlot = Mth.clamp(data.get("selected_slot").getAsInt(), 0, 8);
         bot.getInventory().setSelectedSlot(syncedSelectedSlot);
      }
      if (data.has("flying")) {
         syncedFlying = data.get("flying").getAsBoolean();
      }
      if (data.has("inv_rev")) {
         long rev = data.get("inv_rev").getAsLong();
         if (rev != lastInvRev && data.has("inventory")) {
            lastInvRev = rev;
            applySnapshotInventory(mc, bot, data);
         }
      }
      applySnapshotPose(bot, data, false);
   }

   private static void applySnapshotPose(RemotePlayer bot, JsonObject data, boolean snapRotation) {
      boolean adoptServerRot = snapRotation || macroLocked || !hasPilotLook;
      if (adoptServerRot) {
         float yaw = data.has("yaw") ? data.get("yaw").getAsFloat() : bot.getYRot();
         float pitch = data.has("pitch") ? Mth.clamp(data.get("pitch").getAsFloat(), -90.0F, 90.0F) : bot.getXRot();
         if (Float.isFinite(yaw) && Float.isFinite(pitch)) {
            pilotYaw = yaw;
            pilotPitch = pitch;
            hasPilotLook = true;
            bot.setYRot(yaw);
            bot.setXRot(pitch);
            bot.setYHeadRot(yaw);
            bot.yRotO = yaw;
            bot.xRotO = pitch;
            bot.yHeadRotO = yaw;
         }
      }
      if (!data.has("pos") || !data.get("pos").isJsonArray()) {
         return;
      }
      JsonArray arr = data.getAsJsonArray("pos");
      if (arr.size() < 3) {
         return;
      }
      double x = arr.get(0).getAsDouble();
      double y = arr.get(1).getAsDouble();
      double z = arr.get(2).getAsDouble();
      if (!Double.isFinite(x) || !Double.isFinite(y) || !Double.isFinite(z)) {
         return;
      }
      Vec3 target = new Vec3(x, y, z);
      double distSq = bot.position().distanceToSqr(target);
      float interpYaw = hasPilotLook ? pilotYaw : bot.getYRot();
      float interpPitch = hasPilotLook ? pilotPitch : bot.getXRot();
      if (distSq > 0.0004 && distSq < 256.0) {
         Compat263.interpTo(bot.getInterpolation(), target, interpYaw, interpPitch);
      }
      if (!adoptServerRot) {
         enforceLocalLookOnBot();
      }
   }

   private static void applySnapshotInventory(Minecraft mc, RemotePlayer bot, JsonObject data) {
      if (data.has("selected_slot")) {
         syncedSelectedSlot = Mth.clamp(data.get("selected_slot").getAsInt(), 0, 8);
         bot.getInventory().setSelectedSlot(syncedSelectedSlot);
      }
      if (data.has("food")) {
         bot.getFoodData().setFoodLevel(Mth.clamp(data.get("food").getAsInt(), 0, 20));
      }
      if (!data.has("inventory") || !data.get("inventory").isJsonArray()) {
         return;
      }
      JsonArray slots = data.getAsJsonArray("inventory");
      Inventory inv = bot.getInventory();
      int count = Math.min(slots.size(), 41);
      for (int i = 0; i < count; i++) {
         JsonElement el = slots.get(i);
         RemoteGuiState.SlotItem parsed = el != null && el.isJsonObject()
            ? RemoteGuiState.parseSlotItem(el.getAsJsonObject())
            : null;
         ItemStack stack = parsed != null ? parsed.stack() : ItemStack.EMPTY;
         if (!stack.isEmpty() && el != null && el.isJsonObject()) {
            applyPilotItemComponents(mc, stack, el.getAsJsonObject());
         }
         if (i < 36) {
            inv.setItem(i, stack);
         } else if (i == 36) {
            bot.setItemSlot(EquipmentSlot.FEET, stack);
         } else if (i == 37) {
            bot.setItemSlot(EquipmentSlot.LEGS, stack);
         } else if (i == 38) {
            bot.setItemSlot(EquipmentSlot.CHEST, stack);
         } else if (i == 39) {
            bot.setItemSlot(EquipmentSlot.HEAD, stack);
         } else if (i == 40) {
            bot.setItemSlot(EquipmentSlot.OFFHAND, stack);
         }
      }
   }

   private static void applyPilotItemComponents(Minecraft mc, ItemStack stack, JsonObject obj) {
      // Reconstruct DataComponents.ENCHANTMENTS so Efficiency & Silk Touch work in mining/AutoTool.
      if (obj.has("enchantments") && obj.get("enchantments").isJsonObject() && mc != null && mc.level != null) {
         try {
            Optional<Registry<Enchantment>> optReg = mc.level.registryAccess().lookup(Registries.ENCHANTMENT);
            if (optReg.isPresent()) {
               Registry<Enchantment> reg = optReg.get();
               ItemEnchantments.Mutable mut = new ItemEnchantments.Mutable(ItemEnchantments.EMPTY);
               boolean any = false;
               for (Map.Entry<String, JsonElement> entry : obj.getAsJsonObject("enchantments").entrySet()) {
                  if (entry.getValue() == null || !entry.getValue().isJsonPrimitive()) {
                     continue;
                  }
                  int lvl = entry.getValue().getAsInt();
                  if (lvl <= 0) {
                     continue;
                  }
                  Identifier id = Identifier.tryParse(entry.getKey());
                  if (id == null) {
                     continue;
                  }
                  Optional<Holder.Reference<Enchantment>> holder = reg.get(ResourceKey.create(Registries.ENCHANTMENT, id));
                  if (holder.isPresent()) {
                     mut.set(holder.get(), lvl);
                     any = true;
                  }
               }
               if (any) {
                  stack.set(DataComponents.ENCHANTMENTS, mut.toImmutable());
               }
            }
         } catch (Throwable ignored) {
         }
      }
      // Reconstruct book pages/title/author so BookEditScreen and BookViewScreen work seamlessly.
      if (obj.has("book_pages") && obj.get("book_pages").isJsonArray()) {
         try {
            JsonArray arr = obj.getAsJsonArray("book_pages");
            boolean written = obj.has("book_written") && obj.get("book_written").isJsonPrimitive() && obj.get("book_written").getAsBoolean();
            if (written) {
               List<Filterable<Component>> pages = new ArrayList<>(arr.size());
               for (JsonElement pe : arr) {
                  String txt = pe != null && pe.isJsonPrimitive() ? pe.getAsString() : "";
                  pages.add(Filterable.passThrough(Component.literal(txt)));
               }
               String title = str(obj, "book_title");
               String author = str(obj, "book_author");
               int gen = obj.has("book_generation") && obj.get("book_generation").isJsonPrimitive()
                  ? Mth.clamp(obj.get("book_generation").getAsInt(), 0, 3)
                  : 0;
               stack.set(DataComponents.WRITTEN_BOOK_CONTENT, new WrittenBookContent(Filterable.passThrough(title), author, gen, pages, true));
            } else {
               List<Filterable<String>> pages = new ArrayList<>(arr.size());
               for (JsonElement pe : arr) {
                  String txt = pe != null && pe.isJsonPrimitive() ? pe.getAsString() : "";
                  pages.add(Filterable.passThrough(txt));
               }
               stack.set(DataComponents.WRITABLE_BOOK_CONTENT, new WritableBookContent(pages));
            }
         } catch (Throwable ignored) {
         }
      }
   }

   private static void handlePilotPromptOnClientThread(Minecraft mc, JsonObject data, long evSid) {
      if (!active || mc.level == null || mc.gui == null) {
         return;
      }
      if (evSid > 0L && activeSessionId > 0L && evSid != activeSessionId) {
         return;
      }
      String kind = str(data, "kind");
      if ("open_sign".equals(kind)) {
         BlockPos pos = new BlockPos(
            data.has("x") ? data.get("x").getAsInt() : 0,
            data.has("y") ? data.get("y").getAsInt() : 0,
            data.has("z") ? data.get("z").getAsInt() : 0
         );
         boolean front = !data.has("front") || data.get("front").getAsBoolean();
         BlockEntity be = mc.level.getBlockEntity(pos);
         if (be instanceof HangingSignBlockEntity hanging) {
            mc.gui.setScreen(Compat263.newHangingSignEditScreen(hanging, front, mc.isTextFilteringEnabled()));
         } else if (be instanceof SignBlockEntity sign) {
            mc.gui.setScreen(Compat263.newSignEditScreen(sign, front, mc.isTextFilteringEnabled()));
         }
      } else if ("open_book".equals(kind)) {
         RemotePlayer bot = activeRemotePlayer;
         if (bot == null) {
            return;
         }
         InteractionHand hand = "off".equalsIgnoreCase(str(data, "hand")) ? InteractionHand.OFF_HAND : InteractionHand.MAIN_HAND;
         ItemStack stack = bot.getItemInHand(hand);
         BookViewScreen.BookAccess access = BookViewScreen.BookAccess.fromItem(stack);
         if (access != null) {
            mc.gui.setScreen(new BookViewScreen(access));
         }
      }
   }

   // ---- HUD Status Banner ----

   public static void renderHudBanner(GuiGraphicsExtractor graphics, Minecraft mc) {
      if (!active || graphics == null || mc == null || mc.font == null) {
         return;
      }
      StringBuilder sb = new StringBuilder();
      sb.append("POV: ").append(activePlayerName);
      sb.append("  |  HP ").append(String.format(Locale.ROOT, "%.1f", syncedHealth));
      sb.append("  |  Food ").append(syncedFood);
      if (syncedFlying) {
         sb.append("  |  FLY");
      }
      if (macroLocked) {
         sb.append("  |  MACRO CONTROLLED");
      }
      sb.append("  |  F9 or /tazzy pov stop");
      String text = sb.toString();
      int textW = mc.font.width(text);
      int padX = 8;
      int boxW = textW + padX * 2;
      int boxH = 16;
      int screenW = mc.getWindow() != null ? mc.getWindow().getGuiScaledWidth() : 480;
      int x = Math.max(4, (screenW - boxW) / 2);
      int y = 6;
      int bg = macroLocked ? 0xCC4A2A08 : 0xCC111927;
      int border = macroLocked ? 0xFFFFAA33 : 0xFF38BDF8;
      graphics.fill(x, y, x + boxW, y + boxH, bg);
      graphics.fill(x, y, x + boxW, y + 1, border);
      graphics.fill(x, y + boxH - 1, x + boxW, y + boxH, border);
      graphics.fill(x, y, x + 1, y + boxH, border);
      graphics.fill(x + boxW - 1, y, x + boxW, y + boxH, border);
      graphics.text(mc.font, text, x + padX, y + 4, 0xFFF8FAFC, true);
   }

   // ---- Public Action Dispatch Helpers (also used by PovCommandRouter) ----

   public static void sendPilotChat(String text) {
      if (!active || text == null || text.isEmpty()) {
         return;
      }
      JsonObject p = new JsonObject();
      p.addProperty("bot", activeWorker);
      p.addProperty("kind", "chat");
      p.addProperty("text", text);
      sendActionAsync(p);
   }

   public static void sendHotbarSlot(int slot) {
      if (!active || slot < 0 || slot > 8) {
         return;
      }
      usingItemActive = false;
      syncedSelectedSlot = slot;
      if (activeRemotePlayer != null) {
         activeRemotePlayer.getInventory().setSelectedSlot(slot);
      }
      JsonObject p = new JsonObject();
      p.addProperty("bot", activeWorker);
      p.addProperty("kind", "hotbar");
      p.addProperty("slot", slot);
      sendActionAsync(p);
   }

   private static void sendSwapInvSlot(int invSlot, int hotbarSlot) {
      if (!active || invSlot < 9 || invSlot > 35 || hotbarSlot < 0 || hotbarSlot > 8) {
         return;
      }
      swapLocalInventoryMirror(invSlot, hotbarSlot);
      JsonObject p = new JsonObject();
      p.addProperty("bot", activeWorker);
      p.addProperty("kind", "swap_inv_slot");
      p.addProperty("inv_slot", invSlot);
      p.addProperty("hotbar_slot", hotbarSlot);
      sendActionAsync(p);
   }

   private static void swapLocalInventoryMirror(int invSlot, int hotbarSlot) {
      RemotePlayer bot = activeRemotePlayer;
      if (bot == null || invSlot < 9 || invSlot > 35 || hotbarSlot < 0 || hotbarSlot > 8) {
         return;
      }
      Inventory inv = bot.getInventory();
      ItemStack fromInv = inv.getItem(invSlot).copy();
      ItemStack fromHb = inv.getItem(hotbarSlot).copy();
      inv.setItem(hotbarSlot, fromInv);
      inv.setItem(invSlot, fromHb);
   }

   public static void sendDrop(boolean all) {
      if (!active) {
         return;
      }
      JsonObject p = new JsonObject();
      p.addProperty("bot", activeWorker);
      p.addProperty("kind", "drop");
      p.addProperty("all", all);
      sendActionAsync(p);
   }

   public static void sendClip(double dx, double dy, double dz, int segments, boolean onGround) {
      if (!active) {
         return;
      }
      JsonObject p = new JsonObject();
      p.addProperty("bot", activeWorker);
      p.addProperty("kind", "clip");
      p.addProperty("dx", dx);
      p.addProperty("dy", dy);
      p.addProperty("dz", dz);
      p.addProperty("segments", Math.max(1, Math.min(20, segments)));
      p.addProperty("on_ground", onGround);
      sendActionAsync(p);
   }

   public static void sendDamage(double amount) {
      if (!active) {
         return;
      }
      JsonObject p = new JsonObject();
      p.addProperty("bot", activeWorker);
      p.addProperty("kind", "damage");
      p.addProperty("amount", amount);
      sendActionAsync(p);
   }

   private static void sendSimpleAction(String kind) {
      if (!active) {
         return;
      }
      JsonObject p = new JsonObject();
      p.addProperty("bot", activeWorker);
      p.addProperty("kind", kind);
      sendActionAsync(p);
   }

   private static void sendMineAction(String kind, BlockPos pos, Direction dir, boolean swing) {
      if (!active || pos == null) {
         return;
      }
      JsonObject p = new JsonObject();
      p.addProperty("bot", activeWorker);
      p.addProperty("kind", kind);
      p.addProperty("x", pos.getX());
      p.addProperty("y", pos.getY());
      p.addProperty("z", pos.getZ());
      p.addProperty("dir", (dir != null ? dir : Direction.UP).getName());
      p.addProperty("swing", swing);
      sendActionAsync(p);
   }

   private static void sendUseItemOn(BlockHitResult hit, InteractionHand hand) {
      if (!active || hit == null) {
         return;
      }
      BlockPos pos = hit.getBlockPos();
      Vec3 loc = hit.getLocation();
      JsonObject p = new JsonObject();
      p.addProperty("bot", activeWorker);
      p.addProperty("kind", "use_item_on");
      p.addProperty("x", pos.getX());
      p.addProperty("y", pos.getY());
      p.addProperty("z", pos.getZ());
      p.addProperty("dir", hit.getDirection().getName());
      p.addProperty("hit_x", loc.x);
      p.addProperty("hit_y", loc.y);
      p.addProperty("hit_z", loc.z);
      p.addProperty("inside", hit.isInside());
      p.addProperty("hand", hand == InteractionHand.OFF_HAND ? "off" : "main");
      p.addProperty("swing", true);
      sendActionAsync(p);
   }

   private static void sendActionAsync(JsonObject payload) {
      ACTION_EXECUTOR.execute(() -> {
         try {
            JsonObject res = MultiDaemonManager.getInstance().pilotAction(payload);
            if (res != null && res.has("macro_locked") && res.get("macro_locked").getAsBoolean()) {
               macroLocked = true;
               maybeToastMacroLocked();
            }
         } catch (Throwable ignored) {
         }
      });
   }

   // ---- Helpers ----

   private static boolean guardMacroLock() {
      if (!macroLocked) {
         return false;
      }
      maybeToastMacroLocked();
      return true;
   }

   private static void maybeToastMacroLocked() {
      long now = System.currentTimeMillis();
      if (now - lastMacroToastMs >= MACRO_TOAST_COOLDOWN_MS) {
         lastMacroToastMs = now;
         Minecraft mc = Minecraft.getInstance();
         if (mc != null) {
            mc.execute(() -> TazzyToast.read("Macro controls this bot (observer mode)."));
         }
      }
   }

   private static void freezeLocalPlayer(Minecraft mc) {
      LocalPlayer self = mc.player;
      if (self == null) {
         return;
      }
      self.xxa = 0.0F;
      self.zza = 0.0F;
      self.setJumping(false);
      self.setShiftKeyDown(false);
      self.setSprinting(false);
      Vec3 vel = self.getDeltaMovement();
      self.setDeltaMovement(0.0, vel.y, 0.0);
      ClientPacketListener conn = mc.getConnection();
      if (conn != null) {
         conn.send(new ServerboundPlayerInputPacket(Input.EMPTY));
         conn.send(new ServerboundPlayerCommandPacket(self, ServerboundPlayerCommandPacket.Action.STOP_SPRINTING));
      }
   }

   private static void clearLocalFlightAbilities(Minecraft mc) {
      LocalPlayer self = mc.player;
      if (self == null) {
         savedMainAbilitiesValid = false;
         return;
      }
      if (!self.getAbilities().instabuild) {
         boolean flightModOn = MultiPilotModuleSampler.isFlightEnabled();
         savedMainAbilitiesValid = true;
         savedMainMayFly = !flightModOn && self.getAbilities().mayfly;
         savedMainFlyingSpeed = self.getAbilities().getFlyingSpeed();
         boolean wasFlying = self.getAbilities().flying;
         self.getAbilities().flying = false;
         self.getAbilities().mayfly = false;
         self.getAbilities().setFlyingSpeed(0.05F);
         if (wasFlying && mc.getConnection() != null) {
            mc.getConnection().send(new ServerboundPlayerAbilitiesPacket(self.getAbilities()));
         }
      } else {
         savedMainAbilitiesValid = false;
      }
   }

   private static void restoreLocalFlightAbilities(Minecraft mc) {
      if (!savedMainAbilitiesValid) {
         return;
      }
      savedMainAbilitiesValid = false;
      LocalPlayer self = mc != null ? mc.player : null;
      if (self != null && !self.getAbilities().instabuild) {
         if (savedMainMayFly) {
            self.getAbilities().mayfly = true;
            self.getAbilities().setFlyingSpeed(savedMainFlyingSpeed);
         }
      }
   }

   private static boolean isPilotControlAllowed(Minecraft mc) {
      return mc != null && (mc.gui == null || mc.gui.screen() == null);
   }

   private static boolean isKeyActuallyDown(KeyMapping key) {
      return key != null && KeyMappingControl.of(key).tazzy$isActuallyDown();
   }

   private static RemotePlayer findRemotePlayer(Minecraft mc, UUID uuid, String username) {
      if (mc == null || mc.level == null) {
         return null;
      }
      if (uuid != null) {
         Player byUuid = mc.level.getPlayerByUUID(uuid);
         if (byUuid instanceof RemotePlayer rp && byUuid != mc.player) {
            return rp;
         }
      }
      if (username != null && !username.isBlank()) {
         for (Player p : mc.level.players()) {
            if (p != mc.player && p instanceof RemotePlayer rp && p.getName().getString().equalsIgnoreCase(username)) {
               return rp;
            }
         }
      }
      return null;
   }

   private static UUID parseUuidFlexible(String raw) {
      if (raw == null || raw.isBlank()) {
         return null;
      }
      String clean = raw.trim();
      try {
         if (clean.length() == 32 && !clean.contains("-")) {
            clean = clean.substring(0, 8) + "-" + clean.substring(8, 12) + "-" + clean.substring(12, 16) + "-"
               + clean.substring(16, 20) + "-" + clean.substring(20);
         }
         return UUID.fromString(clean);
      } catch (IllegalArgumentException ignored) {
         return null;
      }
   }

   private static String str(JsonObject o, String key) {
      if (o == null || !o.has(key) || o.get(key).isJsonNull()) {
         return "";
      }
      try {
         return o.get(key).getAsString();
      } catch (Throwable ignored) {
         return "";
      }
   }
}
