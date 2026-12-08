package dev.tazzyronth.mixin;

import com.llamalad7.mixinextras.injector.wrapmethod.WrapMethod;
import com.llamalad7.mixinextras.injector.wrapoperation.Operation;
import dev.tazzyronth.pilot.MultiPilotController;
import net.minecraft.client.gui.screens.ChatScreen;
import org.spongepowered.asm.mixin.Mixin;

@Mixin(ChatScreen.class)
public abstract class TazzyChatScreenMixin {
   @WrapMethod(method = "handleChatInput")
   private void tazzy$markUserChatSubmission(String message, boolean addToHistory, Operation<Void> original) {
      MultiPilotController.beginUserChatSubmission();
      try {
         original.call(message, addToHistory);
      } finally {
         MultiPilotController.endUserChatSubmission();
      }
   }
}
