package dev.tazzyronth.mixin;

import dev.tazzyronth.accounts.ActiveAccountRouteState;
import com.mojang.realmsclient.client.RealmsClientConfig;
import java.net.Proxy;
import net.minecraft.client.Minecraft;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.injection.At;
import org.spongepowered.asm.mixin.injection.Inject;
import org.spongepowered.asm.mixin.injection.callback.CallbackInfoReturnable;

/**
 * Overrides {@link RealmsClientConfig#getProxy()} dynamically so Realms HTTP requests always obey
 * the live {@link ActiveAccountRouteState} HTTP gateway (or fail-closed proxy), bypassing the
 * write-once {@code RealmsClientConfig.setProxy} latch frozen at title-screen startup, and restore
 * the client's original proxy once unpinned.
 */
@Mixin(RealmsClientConfig.class)
public abstract class TazzyRealmsClientConfigMixin {
   @Inject(method = "getProxy", at = @At("RETURN"), cancellable = true, require = 1)
   private static void tazzy$liveRealmsProxy(CallbackInfoReturnable<Proxy> cir) {
      ActiveAccountRouteState state = ActiveAccountRouteState.getInstance();
      if (state.isPinnedOrRouted()) {
         cir.setReturnValue(state.effectiveJavaNetProxy(cir.getReturnValue()));
      } else {
         Minecraft mc = Minecraft.getInstance();
         if (mc != null) {
            cir.setReturnValue(mc.getProxy());
         }
      }
   }
}
