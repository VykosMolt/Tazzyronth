package dev.tazzyronth.mixin;

import dev.tazzyronth.pilot.MultiPilotController;
import net.minecraft.client.MouseHandler;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.injection.At;
import org.spongepowered.asm.mixin.injection.Inject;
import org.spongepowered.asm.mixin.injection.callback.CallbackInfo;

@Mixin(MouseHandler.class)
public abstract class TazzyMouseHandlerMixin {
   @Inject(method = "onScroll", at = @At("HEAD"), cancellable = true)
   private void tazzy$pilotScroll(long window, double xOffset, double yOffset, CallbackInfo ci) {
      if (MultiPilotController.onScroll(yOffset)) {
         ci.cancel();
      }
   }
}
