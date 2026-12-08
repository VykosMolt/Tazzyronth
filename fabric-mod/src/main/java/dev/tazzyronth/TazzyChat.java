package dev.tazzyronth;

import net.minecraft.client.Minecraft;
import net.minecraft.network.chat.Component;

/**
 * Local client chat helper for Tazzyronth messages.
 */
public final class TazzyChat {
   private static final String PREFIX = "§d[Tazzyronth] §r";

   private TazzyChat() {
   }

   public static void sendPrefixed(String message) {
      if (message == null) {
         return;
      }
      Minecraft mc = Minecraft.getInstance();
      if (mc == null) {
         return;
      }
      Runnable post = () -> {
         if (mc.gui != null && mc.gui.hud != null && mc.gui.hud.getChat() != null) {
            mc.gui.hud.getChat().addClientSystemMessage(Component.literal(PREFIX + message));
         }
      };
      if (mc.isSameThread()) {
         post.run();
      } else {
         mc.execute(post);
      }
   }
}
