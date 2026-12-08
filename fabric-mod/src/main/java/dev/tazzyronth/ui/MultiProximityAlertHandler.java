package dev.tazzyronth.ui;

import dev.tazzyronth.ipc.MultiDaemonManager;
import dev.tazzyronth.ipc.MultiIpcEvent;
import dev.tazzyronth.TazzyChat;
import dev.tazzyronth.TazzyToast;
import com.google.gson.JsonObject;
import java.util.concurrent.atomic.AtomicBoolean;
import net.minecraft.client.Minecraft;
import net.minecraft.client.resources.sounds.SimpleSoundInstance;
import net.minecraft.sounds.SoundEvents;

/**
 * Live in-game HUD toast, chat, and vanilla audio alert handler for Tazzyronth push events
 * ({@code proximity}, {@code task}, {@code login_prompt}, {@code verification_prompt}).
 */
public final class MultiProximityAlertHandler {
   private static final AtomicBoolean INSTALLED = new AtomicBoolean(false);
   private static volatile boolean soundEnabled = true;
   private static volatile boolean chatAlertsEnabled = true;

   private MultiProximityAlertHandler() {
   }

   public static void install() {
      if (INSTALLED.compareAndSet(false, true)) {
         MultiDaemonManager.getInstance().addEventListener(MultiProximityAlertHandler::onEvent);
      }
   }

   public static boolean isSoundEnabled() {
      return soundEnabled;
   }

   public static void setSoundEnabled(boolean enabled) {
      soundEnabled = enabled;
   }

   public static boolean isChatAlertsEnabled() {
      return chatAlertsEnabled;
   }

   public static void setChatAlertsEnabled(boolean enabled) {
      chatAlertsEnabled = enabled;
   }

   private static void onEvent(MultiIpcEvent ev) {
      if (ev == null || ev.data() == null) {
         return;
      }
      Minecraft mc = Minecraft.getInstance();
      if (mc == null) {
         return;
      }
      String topic = ev.topic();
      JsonObject data = ev.data();
      switch (topic) {
         case "proximity" -> {
            String level = str(data, "level");
            String title = stripFormatting(str(data, "title"));
            if (title.isEmpty()) {
               return;
            }
            mc.execute(() -> {
               if ("CRITICAL".equalsIgnoreCase(level)) {
                  TazzyToast.write("[Multi CRITICAL] " + title);
                  if (chatAlertsEnabled) {
                     TazzyChat.sendPrefixed("§c[Multi CRITICAL] §f" + title);
                  }
                  playUiSound(mc, true);
               } else if ("WARNING".equalsIgnoreCase(level)) {
                  TazzyToast.read("[Multi WARN] " + title);
                  if (chatAlertsEnabled) {
                     TazzyChat.sendPrefixed("§e[Multi WARN] §f" + title);
                  }
                  playUiSound(mc, false);
               } else if ("RECOVERED".equalsIgnoreCase(level)) {
                  TazzyToast.load("[Multi] " + title);
               }
            });
         }
         case "task" -> {
            String level = str(data, "level");
            String title = stripFormatting(str(data, "title"));
            if (title.isEmpty()) {
               return;
            }
            mc.execute(() -> {
               if ("FOUND".equalsIgnoreCase(level)) {
                  TazzyToast.load("[Multi FOUND] " + title);
                  if (chatAlertsEnabled) {
                     TazzyChat.sendPrefixed("§a[Multi FOUND] §f" + title);
                  }
                  playUiSound(mc, false);
               } else if ("DONE".equalsIgnoreCase(level)) {
                  TazzyToast.load("[Multi Task] " + title);
               }
            });
         }
         case "login_prompt" -> {
            String worker = str(data, "worker");
            String kind = str(data, "kind");
            mc.execute(() -> {
               TazzyToast.read("[Tazzy] Bot " + worker + " needs " + kind + " password");
            });
         }
         case "verification_prompt" -> {
            String worker = str(data, "worker");
            mc.execute(() -> {
               TazzyToast.read("[Tazzy] Manual prompt captured on " + worker + " (open Map Viewer)");
            });
         }
         default -> {
         }
      }
   }

   private static void playUiSound(Minecraft mc, boolean critical) {
      if (!soundEnabled || mc.getSoundManager() == null) {
         return;
      }
      try {
         if (critical) {
            mc.getSoundManager().play(SimpleSoundInstance.forUI(SoundEvents.NOTE_BLOCK_BELL.value(), 1.2F, 0.9F));
         } else {
            mc.getSoundManager().play(SimpleSoundInstance.forUI(SoundEvents.NOTE_BLOCK_PLING.value(), 1.0F, 0.7F));
         }
      } catch (Throwable ignored) {
      }
   }

   private static String stripFormatting(String raw) {
      if (raw == null || raw.indexOf('§') < 0) {
         return raw == null ? "" : raw;
      }
      StringBuilder sb = new StringBuilder(raw.length());
      for (int i = 0; i < raw.length(); i++) {
         if (raw.charAt(i) == '§') {
            i++;
            continue;
         }
         sb.append(raw.charAt(i));
      }
      return sb.toString();
   }

   private static String str(JsonObject o, String key) {
      return o != null && o.has(key) && o.get(key).isJsonPrimitive() ? o.get(key).getAsString() : "";
   }
}
