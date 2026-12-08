package dev.tazzyronth.mixin;

import dev.tazzyronth.ui.AccountsScreen;
import dev.tazzyronth.ui.MultiDisclaimerScreen;
import net.minecraft.client.gui.components.Button;
import net.minecraft.client.gui.screens.Screen;
import net.minecraft.client.gui.screens.multiplayer.JoinMultiplayerScreen;
import net.minecraft.network.chat.Component;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.Unique;
import org.spongepowered.asm.mixin.injection.At;
import org.spongepowered.asm.mixin.injection.Inject;
import org.spongepowered.asm.mixin.injection.callback.CallbackInfo;

/**
 * Adds Tazzyronth's "Accounts" and "Tazzyronth" console buttons to the Minecraft Multiplayer screen.
 */
@Mixin(value = JoinMultiplayerScreen.class, priority = 2000)
public abstract class TazzyMultiplayerScreenMixin extends Screen {
   @Unique
   private static final int TAZZY_BTN_H = 20;

   protected TazzyMultiplayerScreenMixin(Component title) {
      super(title);
   }

   @Inject(method = "init", at = @At("TAIL"))
   private void tazzy$addMultiplayerButtons(CallbackInfo ci) {
      int accountsW = 72;
      int swarmW = 76;
      int x = 8;
      int y = 6;
      this.addRenderableWidget(
         Button.builder(Component.literal("Accounts"), b -> {
            if (this.minecraft != null && this.minecraft.gui != null) {
               this.minecraft.gui.setScreen(new AccountsScreen(this));
            }
         }).bounds(x, y, accountsW, TAZZY_BTN_H).build()
      );
      this.addRenderableWidget(
         Button.builder(Component.literal("Tazzyronth"), b -> {
            if (this.minecraft != null) {
               MultiDisclaimerScreen.openOrGate(this.minecraft, this);
            }
         }).bounds(x + accountsW + 4, y, swarmW, TAZZY_BTN_H).build()
      );
   }
}
