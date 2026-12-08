package dev.tazzyronth.pilot;

import dev.tazzyronth.ipc.MultiDaemonManager;
import dev.tazzyronth.TazzyChat;
import com.google.gson.JsonObject;
import java.util.Locale;
import java.util.Set;
import net.minecraft.util.Util;
import net.minecraft.client.Minecraft;
import net.minecraft.client.player.RemotePlayer;
import net.minecraft.core.BlockPos;
import net.minecraft.world.phys.Vec3;

/**
 * Handles {@code .pov ...} commands and routes supported client dot-commands to the currently
 * piloted bot session (clean port of legacy {@code BitSetUtil}).
 */
public final class PovCommandRouter {
   private static final Set<String> BLOCKED_IN_POV = Set.of(
      "delay", "gamemode", "server", "plugins", "matchmaking", "mm", "dismount"
   );

   private PovCommandRouter() {
   }

   /**
    * Intercepts {@code .pov ...} anytime, and routes supported dot-commands while POV is active.
    *
    * @return {@code true} if handled (do not dispatch to main player's Brigadier command tree)
    */
   public static boolean tryRoute(String rawBody) {
      if (rawBody == null) {
         return false;
      }
      String trimmed = rawBody.trim();
      if (trimmed.isEmpty()) {
         return false;
      }
      String[] parts = trimmed.split("\\s+");
      String verb = parts[0].toLowerCase(Locale.ROOT);

      if ("pov".equals(verb)) {
         handlePovCommand(parts);
         return true;
      }

      if (!MultiPilotController.isActive()) {
         return false;
      }

      String pfx = ".";
      if (BLOCKED_IN_POV.contains(verb)) {
         TazzyChat.sendPrefixed("§c" + pfx + verb + " is disabled while piloting a bot (main player untouched).");
         return true;
      }

      switch (verb) {
         case "say", "send" -> {
            String rest = trimmed.length() > verb.length() ? trimmed.substring(verb.length()).trim() : "";
            if (rest.isEmpty()) {
               TazzyChat.sendPrefixed("§cUsage: " + pfx + verb + " <message>");
            } else {
               MultiPilotController.sendPilotChat(rest);
            }
            return true;
         }
         case "change-slot" -> {
            if (parts.length < 2) {
               TazzyChat.sendPrefixed("§cUsage: " + pfx + "change-slot <1-9>");
            } else {
               try {
                  int raw = Integer.parseInt(parts[1]);
                  int slot = (raw >= 1 && raw <= 9) ? raw - 1 : raw;
                  if (slot < 0 || slot > 8) {
                     TazzyChat.sendPrefixed("§cSlot must be 1..9 (or 0..8).");
                  } else {
                     MultiPilotController.sendHotbarSlot(slot);
                  }
               } catch (NumberFormatException e) {
                  TazzyChat.sendPrefixed("§cInvalid slot: " + parts[1]);
               }
            }
            return true;
         }
         case "drop" -> {
            boolean all = parts.length >= 2 && ("all".equalsIgnoreCase(parts[1]) || "stack".equalsIgnoreCase(parts[1]) || "true".equalsIgnoreCase(parts[1]));
            MultiPilotController.sendDrop(all);
            return true;
         }
         case "hclip" -> {
            handleHClip(parts);
            return true;
         }
         case "vclip" -> {
            handleVClip(parts);
            return true;
         }
         case "tp" -> {
            handleTp(parts);
            return true;
         }
         case "damage" -> {
            double amount = 1.0;
            if (parts.length >= 2) {
               try {
                  amount = Double.parseDouble(parts[1]);
               } catch (NumberFormatException e) {
                  TazzyChat.sendPrefixed("§cInvalid damage amount: " + parts[1]);
                  return true;
               }
               if (!Double.isFinite(amount) || amount <= 0.0 || amount > 40.0) {
                  TazzyChat.sendPrefixed("§cDamage amount must be finite and between 0 and 40.");
                  return true;
               }
            }
            MultiPilotController.sendDamage(amount);
            return true;
         }
         case "click-slot" -> {
            handleClickSlot(parts);
            return true;
         }
         case "click-item" -> {
            handleClickItem(parts);
            return true;
         }
         case "disconnect" -> {
            String worker = MultiPilotController.activeWorker();
            String name = MultiPilotController.activePlayerName();
            MultiPilotController.stopPov("Disconnected piloted bot.");
            if (worker != null && !worker.isBlank()) {
               Util.ioPool().execute(() -> {
                  try {
                     MultiDaemonManager.getInstance().multiBotDisconnect(worker);
                  } catch (Throwable ignored) {
                  }
               });
            }
            TazzyChat.sendPrefixed("§eDisconnected piloted bot §f" + (name.isEmpty() ? worker : name) + "§e.");
            return true;
         }
         default -> {
            return false;
         }
      }
   }

   private static void handlePovCommand(String[] parts) {
      String pfx = ".";
      if (parts.length < 2) {
         if (MultiPilotController.isActive()) {
            TazzyChat.sendPrefixed(
               "§aPiloting §f" + MultiPilotController.activePlayerName()
                  + "§a (" + MultiPilotController.activeWorker() + "). Use §f" + pfx + "pov stop§a or §fF9§a to exit."
            );
         } else {
            TazzyChat.sendPrefixed("§7Usage: §f" + pfx + "pov <bot> §7| §f" + pfx + "pov stop §7| §f" + pfx + "pov status");
         }
         return;
      }
      String arg = parts[1].trim();
      if ("stop".equalsIgnoreCase(arg) || "exit".equalsIgnoreCase(arg) || "off".equalsIgnoreCase(arg)) {
         if (MultiPilotController.isActive()) {
            MultiPilotController.stopPov("POV ended.");
         } else {
            TazzyChat.sendPrefixed("§7Not currently in POV mode.");
         }
         return;
      }
      if ("status".equalsIgnoreCase(arg)) {
         if (MultiPilotController.isActive()) {
            TazzyChat.sendPrefixed(
               "§aPOV active on §f" + MultiPilotController.activePlayerName()
                  + (MultiPilotController.isMacroLocked() ? " §e[MACRO CONTROLLED]" : "")
            );
         } else {
            TazzyChat.sendPrefixed("§7POV inactive.");
         }
         return;
      }
      MultiPilotController.startPovAsync(arg);
   }

   private static void handleHClip(String[] parts) {
      if (parts.length < 2) {
         TazzyChat.sendPrefixed("§cUsage: .hclip <blocks|forward|back>");
         return;
      }
      RemotePlayer bot = MultiPilotController.activeRemotePlayer();
      if (bot == null) {
         return;
      }
      double dist;
      if ("forward".equalsIgnoreCase(parts[1])) {
         dist = 2.0;
      } else if ("back".equalsIgnoreCase(parts[1])) {
         dist = -2.0;
      } else {
         try {
            dist = Double.parseDouble(parts[1]);
         } catch (NumberFormatException e) {
            TazzyChat.sendPrefixed("§cInvalid hclip distance: " + parts[1]);
            return;
         }
      }
      if (!Double.isFinite(dist) || Math.abs(dist) > 32.0) {
         TazzyChat.sendPrefixed("§cHorizontal clip distance must be between -32 and 32.");
         return;
      }
      double yaw = MultiPilotController.hasAuthoritativeLocalLook() ? MultiPilotController.pilotYaw() : bot.getYRot();
      double rad = Math.toRadians(yaw);
      double dx = -Math.sin(rad) * dist;
      double dz = Math.cos(rad) * dist;
      int segs = Math.max(1, (int)Math.ceil(Math.abs(dist) / 8.0));
      MultiPilotController.sendClip(dx, 0.0, dz, segs, bot.onGround());
   }

   private static void handleVClip(String[] parts) {
      if (parts.length < 2) {
         TazzyChat.sendPrefixed("§cUsage: .vclip <blocks|top|bottom>");
         return;
      }
      RemotePlayer bot = MultiPilotController.activeRemotePlayer();
      Minecraft mc = Minecraft.getInstance();
      if (bot == null || mc == null || mc.level == null) {
         return;
      }
      double dy;
      if ("top".equalsIgnoreCase(parts[1]) || "bottom".equalsIgnoreCase(parts[1])) {
         boolean up = "top".equalsIgnoreCase(parts[1]);
         BlockPos start = bot.blockPosition();
         Integer foundY = null;
         int step = up ? 1 : -1;
         for (int offset = 2; offset <= 190; offset++) {
            BlockPos feet = start.offset(0, offset * step, 0);
            if (mc.level.isOutsideBuildHeight(feet) || mc.level.isOutsideBuildHeight(feet.above())) {
               break;
            }
            if (mc.level.getBlockState(feet).getCollisionShape(mc.level, feet).isEmpty()
               && mc.level.getBlockState(feet.above()).getCollisionShape(mc.level, feet.above()).isEmpty()
               && !mc.level.getBlockState(feet.below()).getCollisionShape(mc.level, feet.below()).isEmpty()) {
               foundY = feet.getY();
               break;
            }
         }
         if (foundY == null) {
            TazzyChat.sendPrefixed("§cNo safe " + parts[1] + " landing space found.");
            return;
         }
         dy = foundY - bot.getY();
      } else {
         try {
            dy = Double.parseDouble(parts[1]);
         } catch (NumberFormatException e) {
            TazzyChat.sendPrefixed("§cInvalid vclip distance: " + parts[1]);
            return;
         }
      }
      if (!Double.isFinite(dy) || Math.abs(dy) > 200.0) {
         TazzyChat.sendPrefixed("§cVertical clip distance must be between -200 and 200.");
         return;
      }
      int segs = Math.max(1, (int)Math.ceil(Math.abs(dy) / 10.0));
      MultiPilotController.sendClip(0.0, dy, 0.0, segs, bot.onGround());
   }

   private static void handleTp(String[] parts) {
      if (parts.length < 4) {
         TazzyChat.sendPrefixed("§cUsage: .tp <x> <y> <z>");
         return;
      }
      RemotePlayer bot = MultiPilotController.activeRemotePlayer();
      if (bot == null) {
         return;
      }
      try {
         double tx = Double.parseDouble(parts[1]);
         double ty = Double.parseDouble(parts[2]);
         double tz = Double.parseDouble(parts[3]);
         Vec3 pos = bot.position();
         double dx = tx - pos.x;
         double dy = ty - pos.y;
         double dz = tz - pos.z;
         double horiz = Math.hypot(dx, dz);
         if (horiz > 32.0 || Math.abs(dy) > 200.0) {
            TazzyChat.sendPrefixed("§cPOV .tp target is out of single-hop clip bounds (max 32 horiz / 200 vert).");
            return;
         }
         int segs = Math.max(1, (int)Math.ceil(Math.max(horiz / 8.0, Math.abs(dy) / 10.0)));
         MultiPilotController.sendClip(dx, dy, dz, segs, true);
      } catch (NumberFormatException e) {
         TazzyChat.sendPrefixed("§cInvalid coordinates for .tp");
      }
   }

   private static void handleClickSlot(String[] parts) {
      if (MultiPilotController.isMacroLocked()) {
         TazzyChat.sendPrefixed("§e[POV] Macro controls this bot (observer mode).");
         return;
      }
      if (parts.length < 2) {
         TazzyChat.sendPrefixed("§cUsage: .click-slot <slot> [left|right|shift_left|shift_right]");
         return;
      }
      String worker = MultiPilotController.activeWorker();
      if (worker == null) {
         return;
      }
      try {
         int slot = Integer.parseInt(parts[1]);
         String action = parts.length >= 3 ? parts[2].toLowerCase(Locale.ROOT) : "left";
         Util.ioPool().execute(() -> {
            try {
               MultiDaemonManager.getInstance().guiClick(java.util.List.of(worker), action, slot, null, null, null);
            } catch (Throwable ignored) {
            }
         });
      } catch (NumberFormatException e) {
         TazzyChat.sendPrefixed("§cInvalid slot: " + parts[1]);
      }
   }

   private static void handleClickItem(String[] parts) {
      if (MultiPilotController.isMacroLocked()) {
         TazzyChat.sendPrefixed("§e[POV] Macro controls this bot (observer mode).");
         return;
      }
      if (parts.length < 2) {
         TazzyChat.sendPrefixed("§cUsage: .click-item <item_id_or_name>");
         return;
      }
      String worker = MultiPilotController.activeWorker();
      if (worker == null) {
         return;
      }
      String query = parts[1];
      Util.ioPool().execute(() -> {
         try {
            MultiDaemonManager.getInstance().guiClick(java.util.List.of(worker), "left", null, null, query, query);
         } catch (Throwable ignored) {
         }
      });
   }
}
