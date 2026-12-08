package dev.tazzyronth.mixin;

import dev.tazzyronth.pilot.MultiPilotController;
import dev.tazzyronth.pilot.PovCommandRouter;
import java.util.Locale;
import net.minecraft.client.Minecraft;
import net.minecraft.client.gui.screens.Screen;
import net.minecraft.client.multiplayer.ClientPacketListener;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.injection.At;
import org.spongepowered.asm.mixin.injection.Inject;
import org.spongepowered.asm.mixin.injection.callback.CallbackInfo;

/**
 * Redirects user-submitted plain chat, slash commands, and clickable chat commands to the piloted
 * bot while POV is active, while keeping `/tazzy` and `/account` local.
 */
@Mixin(value = ClientPacketListener.class, priority = 1100)
public class TazzyPilotChatMixin {
   @Inject(method = "sendChat", at = @At("HEAD"), cancellable = true)
   private void tazzy$pilotChat(String content, CallbackInfo ci) {
      if (!MultiPilotController.isActive() || !MultiPilotController.isUserChatSubmission()) {
         return;
      }
      if (content != null) {
         String trimmed = content.trim();
         String lower = trimmed.toLowerCase(Locale.ROOT);
         if (".pov".equals(lower) || lower.startsWith(".pov ")) {
            Minecraft mc = Minecraft.getInstance();
            if (mc != null && (Object)this == mc.getConnection() && PovCommandRouter.tryRoute(trimmed.substring(1))) {
               ci.cancel();
               return;
            }
         }
      }
      if (this.tazzy$reroute(content)) {
         ci.cancel();
      }
   }

   @Inject(method = "sendCommand", at = @At("HEAD"), cancellable = true)
   private void tazzy$pilotCommand(String command, CallbackInfo ci) {
      if (!MultiPilotController.isUserChatSubmission()) {
         return;
      }
      if (command != null) {
         String lower = command.trim().toLowerCase(Locale.ROOT);
         if (lower.equals("tazzy") || lower.startsWith("tazzy ") || lower.equals("account") || lower.startsWith("account ")) {
            return;
         }
      }
      if (this.tazzy$reroute("/" + command)) {
         ci.cancel();
      }
   }

   @Inject(method = "sendUnattendedCommand", at = @At("HEAD"), cancellable = true)
   private void tazzy$pilotUnattendedCommand(String command, Screen screenAfter, CallbackInfo ci) {
      if (this.tazzy$reroute("/" + command)) {
         ci.cancel();
      }
   }

   private boolean tazzy$reroute(String line) {
      if (!MultiPilotController.isActive()) {
         return false;
      }
      Minecraft mc = Minecraft.getInstance();
      if (mc == null || (Object)this != mc.getConnection()) {
         return false;
      }
      return MultiPilotController.onPilotChatOrCommand(line);
   }
}
