package dev.tazzyronth.mixin;

import com.llamalad7.mixinextras.injector.ModifyExpressionValue;
import dev.tazzyronth.accounts.ActiveAccountRouteState;
import java.net.Proxy;
import net.minecraft.client.Minecraft;
import net.minecraft.client.User;
import org.objectweb.asm.Opcodes;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.injection.At;

/**
 * Prevents {@code DownloadedPackSource$4} from leaking the original launch-time {@link User}
 * ({@code X-Minecraft-Username} / {@code X-Minecraft-UUID}) or launch-time {@link Proxy} after
 * an in-game account switch or IP pin activation.
 */
@Mixin(targets = "net.minecraft.client.resources.server.DownloadedPackSource$4")
public abstract class TazzyDownloadedPackSourceIdentityMixin {
   @ModifyExpressionValue(
      method = "createDownloadHeaders",
      at = @At(
         value = "FIELD",
         target = "Lnet/minecraft/client/resources/server/DownloadedPackSource$4;val$user:Lnet/minecraft/client/User;",
         opcode = Opcodes.GETFIELD
      ),
      require = 2
   )
   private User tazzy$liveUserForPackHeaders(User original) {
      Minecraft mc = Minecraft.getInstance();
      if (mc != null && mc.getUser() != null) {
         return mc.getUser();
      }
      return original;
   }

   @ModifyExpressionValue(
      method = "download",
      at = @At(
         value = "FIELD",
         target = "Lnet/minecraft/client/resources/server/DownloadedPackSource$4;val$proxy:Ljava/net/Proxy;",
         opcode = Opcodes.GETFIELD
      ),
      require = 1
   )
   private Proxy tazzy$liveProxyForPackDownload(Proxy original) {
      ActiveAccountRouteState routeState = ActiveAccountRouteState.getInstance();
      if (!routeState.isPinnedOrRouted()) {
         return original;
      }
      return routeState.effectiveJavaNetProxy(original);
   }
}
