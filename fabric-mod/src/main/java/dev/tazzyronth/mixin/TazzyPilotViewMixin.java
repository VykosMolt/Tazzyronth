package dev.tazzyronth.mixin;

import com.mojang.blaze3d.vertex.PoseStack;
import com.mojang.renderpearl.api.textures.GpuTextureView;
import dev.tazzyronth.pilot.MultiPilotController;
import net.minecraft.client.renderer.GameRenderer;
import net.minecraft.client.renderer.state.level.CameraRenderState;
import net.minecraft.client.renderer.state.level.PlayerRenderState;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.injection.At;
import org.spongepowered.asm.mixin.injection.Inject;
import org.spongepowered.asm.mixin.injection.ModifyArg;
import org.spongepowered.asm.mixin.injection.callback.CallbackInfo;

@Mixin(GameRenderer.class)
public abstract class TazzyPilotViewMixin {
   @Inject(method = "bobView", at = @At("HEAD"), cancellable = true, require = 0)
   private void tazzy$pilotNoBob(CameraRenderState cameraState, PoseStack poseStack, CallbackInfo ci) {
      if (MultiPilotController.isActive()) {
         ci.cancel();
      }
   }

   @Inject(method = "bobHurt", at = @At("HEAD"), cancellable = true, require = 0)
   private void tazzy$pilotNoHurtTilt(CameraRenderState cameraState, PoseStack poseStack, CallbackInfo ci) {
      if (MultiPilotController.isActive()) {
         ci.cancel();
      }
   }

   @Inject(method = "renderItemInHand", at = @At("HEAD"), cancellable = true, require = 0)
   private void tazzy$pilotNoHand(CameraRenderState cameraState, PlayerRenderState playerRenderState, GpuTextureView lightmap, CallbackInfo ci) {
      if (MultiPilotController.isActive()) {
         ci.cancel();
      }
   }

   @ModifyArg(
      method = {"render3dHud", "renderLevel"},
      at = @At(
         value = "INVOKE",
         target = "Lnet/minecraft/client/renderer/ScreenEffectRenderer;submit(FLnet/minecraft/client/renderer/SubmitNodeCollector;Lnet/minecraft/client/renderer/state/level/PlayerRenderState;Lnet/minecraft/client/renderer/state/level/CameraRenderState;Z)V"
      ),
      index = 4,
      require = 0
   )
   private boolean tazzy$pilotNoBodyOverlays(boolean isHudHidden) {
      return isHudHidden || MultiPilotController.isActive();
   }
}
