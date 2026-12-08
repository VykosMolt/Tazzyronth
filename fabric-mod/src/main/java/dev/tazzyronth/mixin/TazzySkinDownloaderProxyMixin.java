package dev.tazzyronth.mixin;

import dev.tazzyronth.accounts.ActiveAccountRouteState;
import com.llamalad7.mixinextras.injector.ModifyExpressionValue;
import java.net.Proxy;
import net.minecraft.client.renderer.texture.SkinTextureDownloader;
import org.objectweb.asm.Opcodes;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.injection.At;

/**
 * Dynamically routes every {@link SkinTextureDownloader} request (including cached launch-time
 * {@code PlayerSkinRenderCache} renderers for player heads, skulls, and mannequins) through the
 * active account's fail-closed HTTP proxy gateway.
 */
@Mixin(SkinTextureDownloader.class)
public abstract class TazzySkinDownloaderProxyMixin {
   @ModifyExpressionValue(
      method = "downloadSkin",
      at = @At(
         value = "FIELD",
         target = "Lnet/minecraft/client/renderer/texture/SkinTextureDownloader;proxy:Ljava/net/Proxy;",
         opcode = Opcodes.GETFIELD
      ),
      require = 1
   )
   private Proxy tazzy$liveSkinProxy(Proxy original) {
      return ActiveAccountRouteState.getInstance().effectiveJavaNetProxy(original);
   }
}
