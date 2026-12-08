package dev.tazzyronth.mixin;

import com.llamalad7.mixinextras.injector.wrapmethod.WrapMethod;
import com.llamalad7.mixinextras.injector.wrapoperation.Operation;
import dev.tazzyronth.accounts.ActiveAccountRouteState;
import dev.tazzyronth.ipc.MultiDaemonManager;
import dev.tazzyronth.pilot.MultiPilotController;
import java.net.Proxy;
import net.minecraft.client.Minecraft;
import net.minecraft.world.phys.HitResult;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.injection.At;
import org.spongepowered.asm.mixin.injection.Inject;
import org.spongepowered.asm.mixin.injection.callback.CallbackInfo;
import org.spongepowered.asm.mixin.injection.callback.CallbackInfoReturnable;

@Mixin(Minecraft.class)
public abstract class TazzyMinecraftClientMixin {
   @WrapMethod(method = "pick")
   private void tazzy$wrapPickForPilot(float partialTicks, Operation<Void> original) {
      Minecraft self = (Minecraft)(Object)this;
      if (MultiPilotController.isActive()) {
         HitResult pilotHit = MultiPilotController.pickForPilot(self, partialTicks);
         if (pilotHit != null) {
            self.hitResult = pilotHit;
            return;
         }
      }
      original.call(partialTicks);
   }

   @Inject(method = "startAttack", at = @At("HEAD"), cancellable = true)
   private void tazzy$pilotStartAttack(CallbackInfoReturnable<Boolean> cir) {
      if (MultiPilotController.onStartAttack((Minecraft)(Object)this)) {
         cir.setReturnValue(false);
      }
   }

   @Inject(method = "continueAttack", at = @At("HEAD"), cancellable = true)
   private void tazzy$pilotContinueAttack(boolean leftClick, CallbackInfo ci) {
      if (MultiPilotController.onContinueAttack((Minecraft)(Object)this, leftClick)) {
         ci.cancel();
      }
   }

   @Inject(method = "startUseItem", at = @At("HEAD"), cancellable = true)
   private void tazzy$pilotStartUseItem(CallbackInfo ci) {
      if (MultiPilotController.onStartUseItem((Minecraft)(Object)this)) {
         ci.cancel();
      }
   }

   @Inject(method = "handleKeybinds", at = @At("HEAD"))
   private void tazzy$pilotHandleKeybinds(CallbackInfo ci) {
      if (MultiPilotController.isActive()) {
         MultiPilotController.onHandleKeybinds((Minecraft)(Object)this);
      }
   }

   @Inject(method = "getProxy", at = @At("RETURN"), cancellable = true, require = 1)
   private void tazzy$liveAccountProxy(CallbackInfoReturnable<Proxy> cir) {
      Proxy orig = cir.getReturnValue();
      Proxy effective = ActiveAccountRouteState.getInstance().effectiveJavaNetProxy(orig);
      if (effective != orig) {
         cir.setReturnValue(effective);
      }
   }

   @Inject(method = "close", at = @At("TAIL"))
   private void tazzy$shutdownDaemonOnClose(CallbackInfo ci) {
      try {
         MultiPilotController.stopPovSyncForShutdown();
      } catch (Throwable ignored) {
      }
      try {
         MultiDaemonManager.getInstance().shutdown();
      } catch (Throwable ignored) {
      }
   }
}
