package dev.tazzyronth.mixin;

import dev.tazzyronth.pilot.MultiPilotController;
import net.minecraft.client.Minecraft;
import net.minecraft.world.entity.Entity;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.injection.At;
import org.spongepowered.asm.mixin.injection.Inject;
import org.spongepowered.asm.mixin.injection.callback.CallbackInfo;

@Mixin(Entity.class)
public abstract class TazzyEntityMovementMixin {
   @Inject(method = "turn", at = @At("HEAD"), cancellable = true)
   private void tazzy$pilotTurn(double deltaYaw, double deltaPitch, CallbackInfo ci) {
      Minecraft mc = Minecraft.getInstance();
      if (mc != null && (Object)this == mc.player) {
         if (MultiPilotController.onTurn((Entity)(Object)this, deltaYaw, deltaPitch)) {
            ci.cancel();
         }
      }
   }
}
