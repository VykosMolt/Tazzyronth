package dev.tazzyronth.mixin;

import dev.tazzyronth.accounts.ActiveAccountRouteState;
import com.llamalad7.mixinextras.injector.ModifyExpressionValue;
import com.mojang.authlib.minecraft.client.MinecraftClient;
import java.net.Proxy;
import org.objectweb.asm.Opcodes;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.injection.At;

/**
 * Dynamically routes every authlib {@link MinecraftClient} HTTP request (including launch-time
 * discovery/keyset pollers, sessionserver joins, and profile lookups) through the active account's
 * fail-closed HTTP proxy gateway without local DNS leaks.
 */
@Mixin(value = MinecraftClient.class, remap = false)
public abstract class TazzyAuthlibProxyMixin {
   @ModifyExpressionValue(
      method = "createUrlConnection",
      at = @At(
         value = "FIELD",
         target = "Lcom/mojang/authlib/minecraft/client/MinecraftClient;proxy:Ljava/net/Proxy;",
         opcode = Opcodes.GETFIELD
      ),
      remap = false,
      require = 1
   )
   private Proxy tazzy$liveAuthlibProxy(Proxy original) {
      return ActiveAccountRouteState.getInstance().effectiveJavaNetProxy(original);
   }
}
