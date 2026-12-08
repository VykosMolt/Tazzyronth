package dev.tazzyronth.mixin;

import dev.tazzyronth.accounts.ActiveAccountRouteState;
import dev.tazzyronth.ipc.LocalSocks5UdsShim;
import com.llamalad7.mixinextras.injector.ModifyExpressionValue;
import com.mojang.realmsclient.client.FileDownload;
import java.lang.ref.WeakReference;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.Unique;
import org.spongepowered.asm.mixin.injection.At;
import org.spongepowered.asm.mixin.injection.Inject;
import org.spongepowered.asm.mixin.injection.callback.CallbackInfo;
import org.spongepowered.asm.mixin.injection.callback.CallbackInfoReturnable;

/**
 * Ensures Realms world downloads configure the active account's HTTP gateway (or fail-closed proxy)
 * on their {@link HttpClient.Builder} and attach {@code Proxy-Authorization: Bearer <token>} bound
 * strictly to that exact {@link LocalSocks5UdsShim} instance (preventing token leakage to direct
 * hosts, dead fallback ports, or recycled ephemeral ports after daemon restarts).
 */
@Mixin(FileDownload.class)
public abstract class TazzyRealmsFileDownloadMixin {
   @Unique
   private static final ThreadLocal<WeakReference<LocalSocks5UdsShim>> TAZZY$BOUND_SHIM = new ThreadLocal<>();

   @ModifyExpressionValue(
      method = "createClient",
      at = @At(value = "INVOKE", target = "Ljava/net/http/HttpClient;newBuilder()Ljava/net/http/HttpClient$Builder;"),
      require = 1
   )
   private static HttpClient.Builder tazzy$proxyRealmsDownloadClient(HttpClient.Builder builder) {
      LocalSocks5UdsShim shim = ActiveAccountRouteState.getInstance().configureJavaHttpClientBuilderForShim(builder);
      if (shim != null) {
         TAZZY$BOUND_SHIM.set(new WeakReference<>(shim));
      } else {
         TAZZY$BOUND_SHIM.remove();
      }
      return builder;
   }

   @ModifyExpressionValue(
      method = "createRequest",
      at = @At(value = "INVOKE", target = "Ljava/net/http/HttpRequest;newBuilder(Ljava/net/URI;)Ljava/net/http/HttpRequest$Builder;"),
      require = 1
   )
   private static HttpRequest.Builder tazzy$authRealmsDownloadRequest(HttpRequest.Builder builder) {
      WeakReference<LocalSocks5UdsShim> ref = TAZZY$BOUND_SHIM.get();
      LocalSocks5UdsShim shim = ref != null ? ref.get() : null;
      if (shim != null) {
         return ActiveAccountRouteState.getInstance().configureJavaHttpRequestBuilder(builder, shim);
      }
      return builder;
   }

   @Inject(
      method = "contentLength",
      at = @At(value = "INVOKE", target = "Ljava/net/http/HttpClient;close()V"),
      require = 1
   )
   private static void tazzy$clearBoundShimOnContentLengthClose(CallbackInfoReturnable<?> cir) {
      TAZZY$BOUND_SHIM.remove();
   }

   @Inject(
      method = "lambda$download$0",
      at = @At(value = "INVOKE", target = "Ljava/net/http/HttpClient;close()V"),
      require = 1
   )
   private void tazzy$clearBoundShimOnDownloadClose(CallbackInfo ci) {
      TAZZY$BOUND_SHIM.remove();
   }
}
