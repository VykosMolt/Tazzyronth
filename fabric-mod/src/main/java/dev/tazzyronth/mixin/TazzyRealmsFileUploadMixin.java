package dev.tazzyronth.mixin;

import dev.tazzyronth.accounts.ActiveAccountRouteState;
import dev.tazzyronth.ipc.LocalSocks5UdsShim;
import com.llamalad7.mixinextras.injector.ModifyExpressionValue;
import com.mojang.realmsclient.client.FileUpload;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.Unique;
import org.spongepowered.asm.mixin.injection.At;

/**
 * Ensures Realms world uploads configure the active account's HTTP gateway (or fail-closed proxy)
 * on their {@link HttpClient.Builder} and attach {@code Proxy-Authorization: Bearer <token>} bound
 * strictly to the exact {@link LocalSocks5UdsShim} instance created in {@code <init>}.
 */
@Mixin(FileUpload.class)
public abstract class TazzyRealmsFileUploadMixin {
   @Unique
   private volatile LocalSocks5UdsShim tazzy$boundShim;

   @ModifyExpressionValue(
      method = "<init>",
      at = @At(value = "INVOKE", target = "Ljava/net/http/HttpClient;newBuilder()Ljava/net/http/HttpClient$Builder;"),
      require = 1
   )
   private HttpClient.Builder tazzy$proxyRealmsUploadClient(HttpClient.Builder builder) {
      this.tazzy$boundShim = ActiveAccountRouteState.getInstance().configureJavaHttpClientBuilderForShim(builder);
      return builder;
   }

   @ModifyExpressionValue(
      method = "requestUpload",
      at = @At(value = "INVOKE", target = "Ljava/net/http/HttpRequest;newBuilder(Ljava/net/URI;)Ljava/net/http/HttpRequest$Builder;"),
      require = 1
   )
   private HttpRequest.Builder tazzy$authRealmsUploadRequest(HttpRequest.Builder builder) {
      LocalSocks5UdsShim shim = this.tazzy$boundShim;
      if (shim != null) {
         return ActiveAccountRouteState.getInstance().configureJavaHttpRequestBuilder(builder, shim);
      }
      return builder;
   }
}
