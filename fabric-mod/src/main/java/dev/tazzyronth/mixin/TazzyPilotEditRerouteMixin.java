package dev.tazzyronth.mixin;

import dev.tazzyronth.pilot.MultiPilotController;
import net.minecraft.client.Minecraft;
import net.minecraft.client.multiplayer.ClientCommonPacketListenerImpl;
import net.minecraft.network.protocol.Packet;
import net.minecraft.network.protocol.game.ServerboundEditBookPacket;
import net.minecraft.network.protocol.game.ServerboundSignUpdatePacket;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.injection.At;
import org.spongepowered.asm.mixin.injection.Inject;
import org.spongepowered.asm.mixin.injection.callback.CallbackInfo;

@Mixin(ClientCommonPacketListenerImpl.class)
public class TazzyPilotEditRerouteMixin {
   @Inject(method = "send(Lnet/minecraft/network/protocol/Packet;)V", at = @At("HEAD"), cancellable = true)
   private void tazzy$rerouteEditsToBot(Packet<?> packet, CallbackInfo ci) {
      if (packet instanceof ServerboundSignUpdatePacket || packet instanceof ServerboundEditBookPacket) {
         Minecraft mc = Minecraft.getInstance();
         if (mc != null && mc.getConnection() == (Object)this) {
            if (MultiPilotController.shouldSuppressEditPacketsDuringTeardown()) {
               ci.cancel();
               return;
            }
            if (MultiPilotController.isActive() && MultiPilotController.onEditPacket(packet)) {
               ci.cancel();
            }
         }
      }
   }
}
