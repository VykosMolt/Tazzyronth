package dev.tazzyronth.mixin;

import dev.tazzyronth.pilot.MultiPilotController;
import net.minecraft.client.Camera;
import net.minecraft.world.entity.Entity;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.Shadow;
import org.spongepowered.asm.mixin.injection.At;
import org.spongepowered.asm.mixin.injection.Inject;
import org.spongepowered.asm.mixin.injection.ModifyArgs;
import org.spongepowered.asm.mixin.injection.callback.CallbackInfo;
import org.spongepowered.asm.mixin.injection.invoke.arg.Args;

@Mixin(Camera.class)
public abstract class TazzyCameraMixin {
   @Shadow
   private Entity entity;

   @Inject(method = "alignWithEntity", at = @At("HEAD"))
   private void tazzy$pilotEnforceLocalLookBeforeAlign(float partialTick, CallbackInfo ci) {
      if (MultiPilotController.hasAuthoritativeLocalLook() && MultiPilotController.isPilotedEntity(this.entity)) {
         MultiPilotController.enforceLocalLookOnBot();
      }
   }

   @ModifyArgs(method = "alignWithEntity", at = @At(value = "INVOKE", target = "Lnet/minecraft/client/Camera;setRotation(FF)V", ordinal = 0))
   private void tazzy$pilotCameraRotation(Args args, float partialTick) {
      if (MultiPilotController.hasAuthoritativeLocalLook() && MultiPilotController.isPilotedEntity(this.entity)) {
         args.set(0, MultiPilotController.pilotYaw());
         args.set(1, MultiPilotController.pilotPitch());
      }
   }
}
