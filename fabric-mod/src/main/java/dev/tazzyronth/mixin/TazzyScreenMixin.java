package dev.tazzyronth.mixin;

import dev.tazzyronth.accounts.ActiveAccountRouteState;
import net.minecraft.client.Minecraft;
import net.minecraft.client.gui.Font;
import net.minecraft.client.gui.GuiGraphicsExtractor;
import net.minecraft.client.gui.screens.Screen;
import net.minecraft.client.gui.screens.multiplayer.JoinMultiplayerScreen;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.Shadow;
import org.spongepowered.asm.mixin.injection.At;
import org.spongepowered.asm.mixin.injection.Inject;
import org.spongepowered.asm.mixin.injection.callback.CallbackInfo;

/**
 * Renders Tazzyronth's active account & route status indicator on the Multiplayer screen.
 */
@Mixin(Screen.class)
public abstract class TazzyScreenMixin {
   @Shadow
   public int width;
   @Shadow
   protected Font font;
   @Shadow
   protected Minecraft minecraft;

   @Inject(method = "extractRenderState", at = @At("TAIL"))
   private void tazzy$renderMultiplayerRouteStatus(GuiGraphicsExtractor graphics, int mouseX, int mouseY, float delta, CallbackInfo ci) {
      if (!((Object)this instanceof JoinMultiplayerScreen) || this.font == null || graphics == null) {
         return;
      }
      ActiveAccountRouteState routeState = ActiveAccountRouteState.getInstance();
      String user = this.minecraft != null && this.minecraft.getUser() != null ? this.minecraft.getUser().getName() : "";
      String banner = routeState.statusBanner();
      String line = banner == null || banner.isBlank()
         ? (user.isEmpty() ? "" : "Account: " + user)
         : (user.isEmpty() ? banner : user + "  |  " + banner);
      if (!line.isEmpty()) {
         int textW = this.font.width(line);
         int x = Math.max(170, this.width - textW - 8);
         int color = routeState.checkConnectAllowed() != null ? 0xFFE24C6A : 0xFFE8A8CE;
         graphics.text(this.font, line, x, 12, color, true);
      }
   }
}
