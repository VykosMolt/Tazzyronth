package dev.tazzyronth.mixin;

import com.llamalad7.mixinextras.injector.wrapmethod.WrapMethod;
import com.llamalad7.mixinextras.injector.wrapoperation.Operation;
import com.llamalad7.mixinextras.injector.wrapoperation.WrapOperation;
import dev.tazzyronth.accounts.ActiveAccountRouteState;
import java.net.InetSocketAddress;
import java.util.Optional;
import net.minecraft.client.multiplayer.ServerData;
import net.minecraft.client.multiplayer.ServerStatusPinger;
import net.minecraft.client.multiplayer.resolver.ResolvedServerAddress;
import net.minecraft.client.multiplayer.resolver.ServerAddress;
import net.minecraft.client.multiplayer.resolver.ServerNameResolver;
import net.minecraft.network.chat.CommonComponents;
import net.minecraft.network.chat.Component;
import net.minecraft.server.network.EventLoopGroupHolder;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.injection.At;
import org.spongepowered.asm.mixin.injection.Inject;
import org.spongepowered.asm.mixin.injection.callback.CallbackInfo;

/**
 * Prevents multiplayer server-list status pings from leaking local DNS or falling back to an
 * unproxied direct legacy Netty {@code Bootstrap} when an account route is active.
 */
@Mixin(ServerStatusPinger.class)
public abstract class TazzyServerStatusPingerMixin {
   @WrapMethod(method = "pingServer", require = 1)
   private void tazzy$guardPingServer(
      ServerData serverData,
      Runnable onUpdate,
      Runnable onComplete,
      EventLoopGroupHolder eventLoopGroupHolder,
      Operation<Void> original
   ) throws java.net.UnknownHostException {
      String blockReason = ActiveAccountRouteState.getInstance().checkConnectAllowed();
      if (blockReason != null) {
         if (serverData != null) {
            serverData.motd = Component.literal(blockReason).withColor(-65536);
            serverData.status = CommonComponents.EMPTY;
         }
         return;
      }
      try {
         original.call(serverData, onUpdate, onComplete, eventLoopGroupHolder);
      } catch (IllegalStateException blocked) {
         if (serverData != null) {
            String msg = blocked.getMessage() != null ? blocked.getMessage() : "Account route blocked";
            serverData.motd = Component.literal(msg).withColor(-65536);
            serverData.status = CommonComponents.EMPTY;
         }
      }
   }

   @WrapOperation(
      method = "pingServer",
      at = @At(
         value = "INVOKE",
         target = "Lnet/minecraft/client/multiplayer/resolver/ServerNameResolver;resolveAddress(Lnet/minecraft/client/multiplayer/resolver/ServerAddress;)Ljava/util/Optional;"
      ),
      require = 1
   )
   private Optional<ResolvedServerAddress> tazzy$deferStatusPingDns(
      ServerNameResolver resolver, ServerAddress address, Operation<Optional<ResolvedServerAddress>> original
   ) {
      if (ActiveAccountRouteState.getInstance().isPinnedOrRouted() && address != null) {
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

   @Inject(method = "pingLegacyServer", at = @At("HEAD"), cancellable = true, require = 1)
   private void tazzy$blockDirectLegacyPingFallback(
      InetSocketAddress resolved, ServerAddress address, ServerData serverData, EventLoopGroupHolder eventLoopGroupHolder, CallbackInfo ci
   ) {
      if (ActiveAccountRouteState.getInstance().isPinnedOrRouted()) {
         ci.cancel();
      }
   }
}
