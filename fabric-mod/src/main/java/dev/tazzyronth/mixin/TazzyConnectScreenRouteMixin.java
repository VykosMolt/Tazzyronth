package dev.tazzyronth.mixin;

import com.llamalad7.mixinextras.injector.wrapoperation.Operation;
import com.llamalad7.mixinextras.injector.wrapoperation.WrapOperation;
import dev.tazzyronth.accounts.ActiveAccountRouteState;
import java.net.InetSocketAddress;
import java.util.Optional;
import net.minecraft.client.multiplayer.resolver.ResolvedServerAddress;
import net.minecraft.client.multiplayer.resolver.ServerAddress;
import net.minecraft.client.multiplayer.resolver.ServerNameResolver;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.injection.At;

/**
 * Enforces fail-closed route checking and remote DNS resolution (no local A/AAAA/SRV queries)
 * during {@code ConnectScreen$1.run()} whenever the active account has a pinned/routed gateway.
 */
@Mixin(targets = "net.minecraft.client.gui.screens.ConnectScreen$1")
public abstract class TazzyConnectScreenRouteMixin {
   @WrapOperation(
      method = "run",
      at = @At(
         value = "INVOKE",
         target = "Lnet/minecraft/client/multiplayer/resolver/ServerNameResolver;resolveAddress(Lnet/minecraft/client/multiplayer/resolver/ServerAddress;)Ljava/util/Optional;"
      ),
      require = 1
   )
   private Optional<ResolvedServerAddress> tazzy$guardAndDeferDns(
      ServerNameResolver resolver, ServerAddress address, Operation<Optional<ResolvedServerAddress>> original
   ) {
      ActiveAccountRouteState routeState = ActiveAccountRouteState.getInstance();
      String blockReason = routeState.checkConnectAllowed();
      if (blockReason != null) {
         throw new IllegalStateException(blockReason);
      }
      if (routeState.isPinnedOrRouted() && address != null) {
         String host = address.getHost();
         int port = address.getPort();
         InetSocketAddress unresolved = InetSocketAddress.createUnresolved(host, port);
         return Optional.of(new ResolvedServerAddress() {
            @Override
            public String getHostName() {
               return host;
            }

            @Override
            public String getHostIp() {
               return host;
            }

            @Override
            public int getPort() {
               return port;
            }

            @Override
            public InetSocketAddress asInetSocketAddress() {
               return unresolved;
            }
         });
      }
      return original.call(resolver, address);
   }
}
