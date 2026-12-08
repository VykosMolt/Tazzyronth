package dev.tazzyronth.mixin;

import dev.tazzyronth.TazzyOverlayHost;
import dev.tazzyronth.TazzyToast;
import dev.tazzyronth.pilot.MultiPilotController;
import net.minecraft.client.DeltaTracker;
import net.minecraft.client.Minecraft;
import net.minecraft.client.gui.GuiGraphicsExtractor;
import net.minecraft.client.gui.Hud;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.injection.At;
import org.spongepowered.asm.mixin.injection.Inject;
import org.spongepowered.asm.mixin.injection.callback.CallbackInfo;

/**
 * Renders Tazzyronth's HUD overlay, toast notifications, and active POV banner.
 */
@Mixin(Hud.class)
public abstract class TazzyInGameHudMixin {
   @Inject(method = "extractRenderState", at = @At("TAIL"))
   private void tazzy$renderHud(GuiGraphicsExtractor graphics, DeltaTracker deltaTracker, CallbackInfo ci) {
      Minecraft mc = Minecraft.getInstance();
      if (mc == null || mc.gui == null || mc.gui.hud == null || mc.gui.hud.isHidden()) {
         return;
      }
      if (MultiPilotController.isActive()) {
         MultiPilotController.renderHudBanner(graphics, mc);
      }
      TazzyOverlayHost.getInstance().renderHud(graphics, deltaTracker != null ? deltaTracker.getGameTimeDeltaPartialTick(true) : 0.0F);
      TazzyToast.renderHud(graphics);
   }
}
