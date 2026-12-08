package dev.tazzyronth.mixin;

import dev.tazzyronth.pilot.MultiPilotController;
import net.minecraft.client.Minecraft;
import net.minecraft.client.multiplayer.ClientPacketListener;
import net.minecraft.network.protocol.game.ClientboundEntityPositionSyncPacket;
import net.minecraft.network.protocol.game.ClientboundMoveEntityPacket;
import net.minecraft.network.protocol.game.ClientboundRotateHeadPacket;
import net.minecraft.network.protocol.game.ClientboundSetEquipmentPacket;
import net.minecraft.network.protocol.game.ClientboundTeleportEntityPacket;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.injection.At;
import org.spongepowered.asm.mixin.injection.Inject;
import org.spongepowered.asm.mixin.injection.callback.CallbackInfo;

@Mixin(ClientPacketListener.class)
public class TazzyBotEquipmentMixin {
   @Inject(method = "handleSetEquipment", at = @At("HEAD"), cancellable = true)
   private void tazzy$suppressPilotedEquipmentEcho(ClientboundSetEquipmentPacket packet, CallbackInfo ci) {
      if (packet != null && MultiPilotController.isPilotedEntityId(packet.getEntity())) {
         ci.cancel();
      }
   }

   @Inject(method = "handleMoveEntity", at = @At("TAIL"))
   private void tazzy$preserveLocalLookAfterMove(ClientboundMoveEntityPacket packet, CallbackInfo ci) {
      if (packet != null && MultiPilotController.hasAuthoritativeLocalLook()) {
         Minecraft mc = Minecraft.getInstance();
         if (mc != null && mc.level != null && MultiPilotController.isPilotedEntity(packet.getEntity(mc.level))) {
            MultiPilotController.enforceLocalLookOnBot();
         }
      }
   }

   @Inject(method = "handleRotateMob", at = @At("TAIL"))
   private void tazzy$preserveLocalLookAfterRotate(ClientboundRotateHeadPacket packet, CallbackInfo ci) {
      if (packet != null && MultiPilotController.hasAuthoritativeLocalLook()) {
         Minecraft mc = Minecraft.getInstance();
         if (mc != null && mc.level != null && MultiPilotController.isPilotedEntity(packet.getEntity(mc.level))) {
            MultiPilotController.enforceLocalLookOnBot();
         }
      }
   }

   @Inject(method = "handleEntityPositionSync", at = @At("TAIL"))
   private void tazzy$preserveLocalLookAfterPosSync(ClientboundEntityPositionSyncPacket packet, CallbackInfo ci) {
      if (packet != null && MultiPilotController.hasAuthoritativeLocalLook() && MultiPilotController.isPilotedEntityId(packet.id())) {
         MultiPilotController.enforceLocalLookOnBot();
      }
   }

   @Inject(method = "handleTeleportEntity", at = @At("TAIL"))
   private void tazzy$preserveLocalLookAfterTeleport(ClientboundTeleportEntityPacket packet, CallbackInfo ci) {
      if (packet != null && MultiPilotController.hasAuthoritativeLocalLook() && MultiPilotController.isPilotedEntityId(packet.id())) {
         MultiPilotController.enforceLocalLookOnBot();
      }
   }
}
