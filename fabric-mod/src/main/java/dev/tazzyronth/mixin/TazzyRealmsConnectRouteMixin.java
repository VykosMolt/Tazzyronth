package dev.tazzyronth.mixin;

import com.llamalad7.mixinextras.injector.wrapoperation.Operation;
import com.llamalad7.mixinextras.injector.wrapoperation.WrapOperation;
import dev.tazzyronth.accounts.ActiveAccountRouteState;
import java.net.InetSocketAddress;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.injection.At;

/**
 * Enforces fail-closed route checking and defers DNS resolution during Realms connections
 * ({@code RealmsConnect$1.run()}) when an account route is active.
 */
@Mixin(targets = "net.minecraft.realms.RealmsConnect$1")
public abstract class TazzyRealmsConnectRouteMixin {
   @WrapOperation(
      method = "run",
      at = @At(value = "NEW", target = "(Ljava/lang/String;I)Ljava/net/InetSocketAddress;"),
      require = 1
   )
   private InetSocketAddress tazzy$guardAndDeferRealmsDns(String host, int port, Operation<InetSocketAddress> original) {
      ActiveAccountRouteState routeState = ActiveAccountRouteState.getInstance();
      String block = routeState.checkConnectAllowed();
      if (block != null) {
         throw new IllegalStateException(block);
      }
      if (routeState.isPinnedOrRouted()) {
         return InetSocketAddress.createUnresolved(host, port);
      }
      return original.call(host, port);
   }
}
