package dev.tazzyronth.mixin.accessor;

import com.mojang.authlib.minecraft.UserApiService;
import com.mojang.authlib.services.ProfileResult;
import java.net.Proxy;
import java.util.concurrent.CompletableFuture;
import net.minecraft.client.Minecraft;
import net.minecraft.client.User;
import net.minecraft.client.gui.screens.social.PlayerSocialManager;
import net.minecraft.client.gui.screens.social.RemoteFriendListUpdateHandler;
import net.minecraft.client.multiplayer.ProfileKeyPairManager;
import net.minecraft.client.multiplayer.chat.report.ReportingContext;
import net.minecraft.client.renderer.PlayerSkinRenderCache;
import net.minecraft.client.resources.SkinManager;
import net.minecraft.client.telemetry.ClientTelemetryManager;
import net.minecraft.server.Services;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.Mutable;
import org.spongepowered.asm.mixin.gen.Accessor;
import org.spongepowered.asm.mixin.gen.Invoker;

@Mixin(Minecraft.class)
public interface TazzyMinecraftAccessor {
   @Accessor("proxy")
   Proxy tazzy$getProxy();

   @Accessor("telemetryManager")
   ClientTelemetryManager tazzy$getTelemetryManager();

   @Mutable
   @Accessor("telemetryManager")
   void tazzy$setTelemetryManager(ClientTelemetryManager var1);

   @Accessor("playerSkinRenderCache")
   PlayerSkinRenderCache tazzy$getPlayerSkinRenderCache();

   @Mutable
   @Accessor("playerSkinRenderCache")
   void tazzy$setPlayerSkinRenderCache(PlayerSkinRenderCache var1);

   @Mutable
   @Accessor("user")
   void tazzy$setUser(User var1);

   @Mutable
   @Accessor("profileKeyPairManager")
   void tazzy$setProfileKeyPairManager(ProfileKeyPairManager var1);

   @Mutable
   @Accessor("userApiService")
   void tazzy$setUserApiService(UserApiService var1);

   @Mutable
   @Accessor("userPropertiesFuture")
   void tazzy$setUserPropertiesFuture(CompletableFuture<UserApiService.UserProperties> var1);

   @Mutable
   @Accessor("skinManager")
   void tazzy$setSkinManager(SkinManager var1);

   @Mutable
   @Accessor("playerSocialManager")
   void tazzy$setPlayerSocialManager(PlayerSocialManager var1);

   @Accessor("remoteFriendListUpdateHandler")
   RemoteFriendListUpdateHandler tazzy$getRemoteFriendListUpdateHandler();

   @Mutable
   @Accessor("remoteFriendListUpdateHandler")
   void tazzy$setRemoteFriendListUpdateHandler(RemoteFriendListUpdateHandler var1);

   @Mutable
   @Accessor("reportingContext")
   void tazzy$setReportingContext(ReportingContext var1);

   @Mutable
   @Accessor("profileFuture")
   void tazzy$setProfileFuture(CompletableFuture<ProfileResult> var1);

   @Mutable
   @Accessor("services")
   void tazzy$setServices(Services var1);

   @Accessor("rightClickDelay")
   int tazzy$getRightClickDelay();

   @Accessor("rightClickDelay")
   void tazzy$setRightClickDelay(int var1);

   @Accessor("missTime")
   int tazzy$getMissTime();

   @Invoker("startAttack")
   boolean tazzy$startAttack();
}
