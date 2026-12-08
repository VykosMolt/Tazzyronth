package dev.tazzyronth.mixin;

import dev.tazzyronth.accounts.ActiveAccountRouteState;
import com.mojang.realmsclient.client.Ping;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.injection.At;
import org.spongepowered.asm.mixin.injection.Inject;
import org.spongepowered.asm.mixin.injection.callback.CallbackInfoReturnable;

/**
 * Prevents Realms region pings from opening raw direct TCP sockets and performing local DNS
 * lookups on the player's host while an IP-pinned or routed account is active.
 */
@Mixin(Ping.class)
public abstract class TazzyRealmsPingMixin {
   @Inject(method = "ping(Ljava/lang/String;)I", at = @At("HEAD"), cancellable = true, require = 1)
   private static void tazzy$blockRawRealmsPingWhenRouted(String host, CallbackInfoReturnable<Integer> cir) {
      if (ActiveAccountRouteState.getInstance().isPinnedOrRouted()) {
         cir.setReturnValue(700);
      }
   }
}
