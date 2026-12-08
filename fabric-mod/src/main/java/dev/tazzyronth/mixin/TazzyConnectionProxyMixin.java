package dev.tazzyronth.mixin;

import com.llamalad7.mixinextras.injector.wrapoperation.Operation;
import com.llamalad7.mixinextras.injector.wrapoperation.WrapOperation;
import com.llamalad7.mixinextras.sugar.Local;
import dev.tazzyronth.TazzyProxyEndpoint;
import dev.tazzyronth.TazzyProxyType;
import dev.tazzyronth.accounts.ActiveAccountRouteState;
import io.netty.bootstrap.Bootstrap;
import io.netty.channel.ChannelFuture;
import io.netty.channel.ChannelPipeline;
import io.netty.channel.local.LocalChannel;
import io.netty.handler.proxy.HttpProxyHandler;
import io.netty.handler.proxy.ProxyHandler;
import io.netty.handler.proxy.Socks5ProxyHandler;
import io.netty.resolver.NoopAddressResolverGroup;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.util.ArrayList;
import net.minecraft.network.Connection;
import net.minecraft.network.protocol.PacketFlow;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.Unique;
import org.spongepowered.asm.mixin.injection.At;
import org.spongepowered.asm.mixin.injection.Inject;
import org.spongepowered.asm.mixin.injection.callback.CallbackInfo;

@Mixin(value = Connection.class, priority = 2000)
public abstract class TazzyConnectionProxyMixin {
   @WrapOperation(
      method = "connect",
      at = @At(
         value = "INVOKE",
         target = "Lio/netty/bootstrap/Bootstrap;connect(Ljava/net/InetAddress;I)Lio/netty/channel/ChannelFuture;"
      ),
      require = 1
   )
   private static ChannelFuture tazzy$connectWithRemoteDnsAndRouteGuard(
      Bootstrap bootstrap,
      InetAddress inetHost,
      int port,
      Operation<ChannelFuture> original,
      @Local(argsOnly = true) InetSocketAddress address
   ) {
      String block = ActiveAccountRouteState.getInstance().checkConnectAllowed();
      if (block != null) {
         throw new IllegalStateException(block);
      }
      if (address != null && address.isUnresolved()) {
         bootstrap.resolver(NoopAddressResolverGroup.INSTANCE);
         return bootstrap.connect(address);
      }
      return original.call(bootstrap, inetHost, port);
   }

   @Inject(method = "configurePacketHandler", at = @At("HEAD"), cancellable = true, require = 1)
   private void tazzy$applyProxy(ChannelPipeline pipeline, CallbackInfo ci) {
      Connection connection = (Connection)(Object)this;
      if (connection.getReceiving() == PacketFlow.CLIENTBOUND && !(pipeline.channel() instanceof LocalChannel)) {
         ActiveAccountRouteState routeState = ActiveAccountRouteState.getInstance();
         if (!routeState.isPinnedOrRouted()) {
            return;
         }
         String block = routeState.checkConnectAllowed();
         TazzyProxyEndpoint.ProxyEndpoint route = routeState.effectiveGatewayProxyEndpoint();
         if (block != null || route == null) {
            pipeline.channel().close();
            ci.cancel();
            return;
         }
         tazzy$removeAllProxyHandlers(pipeline);
         tazzy$installProxy(pipeline, route.type(), route.host(), route.port(), route.username(), route.password());
      }
   }

   @Unique
   private static void tazzy$installProxy(ChannelPipeline pipeline, TazzyProxyType type, String address, int port, String username, String password) {
      if (address == null || address.isBlank() || port <= 0) {
         return;
      }
      InetSocketAddress target = new InetSocketAddress(address, port);
      String user = username == null ? "" : username;
      String pass = password == null ? "" : password;
      switch (type) {
         case Socks5 -> pipeline.addFirst("tazzy_socks5_proxy", new Socks5ProxyHandler(target, user, pass));
         case Http -> {
            if (!user.isEmpty() || !pass.isEmpty()) {
               pipeline.addFirst("tazzy_http_proxy", new HttpProxyHandler(target, user, pass));
            } else {
               pipeline.addFirst("tazzy_http_proxy", new HttpProxyHandler(target));
            }
         }
         case Direct -> {}
      }
   }

   @Unique
   private static void tazzy$removeAllProxyHandlers(ChannelPipeline pipeline) {
      for (String name : new ArrayList<>(pipeline.names())) {
         if (pipeline.get(name) instanceof ProxyHandler) {
            pipeline.remove(name);
         }
      }
   }
}
