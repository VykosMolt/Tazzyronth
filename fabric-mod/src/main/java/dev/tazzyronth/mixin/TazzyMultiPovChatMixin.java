package dev.tazzyronth.mixin;

import dev.tazzyronth.pilot.PovChatSwapper;
import com.llamalad7.mixinextras.injector.wrapmethod.WrapMethod;
import com.llamalad7.mixinextras.injector.wrapoperation.Operation;
import net.minecraft.client.gui.components.ChatComponent;
import net.minecraft.client.multiplayer.chat.GuiMessageSource;
import net.minecraft.client.multiplayer.chat.GuiMessageTag;
import net.minecraft.network.chat.Component;
import net.minecraft.network.chat.MessageSignature;
import org.spongepowered.asm.mixin.Mixin;

@Mixin(ChatComponent.class)
public class TazzyMultiPovChatMixin {
   @WrapMethod(method = "addMessage")
   private void tazzy$wrapMainChatAdd(
      Component content,
      MessageSignature signature,
      GuiMessageSource source,
      GuiMessageTag tag,
      Operation<Void> original
   ) {
      if (source == GuiMessageSource.SYSTEM_CLIENT) {
         original.call(content, signature, source, tag);
         return;
      }
      ChatComponent self = (ChatComponent)(Object)this;
      ChatComponent.State botState = PovChatSwapper.beginMainChatRedirect(self);
      try {
         original.call(content, signature, source, tag);
      } finally {
         PovChatSwapper.endMainChatRedirect(self, botState);
      }
   }

   @WrapMethod(method = "deleteMessage")
   private void tazzy$wrapMainChatDelete(MessageSignature signature, Operation<Void> original) {
      ChatComponent self = (ChatComponent)(Object)this;
      ChatComponent.State botState = PovChatSwapper.beginMainChatRedirect(self);
      try {
         original.call(signature);
      } finally {
         PovChatSwapper.endMainChatRedirect(self, botState);
      }
   }

   @WrapMethod(method = "clearMessages")
   private void tazzy$wrapMainChatClear(boolean clearHistory, Operation<Void> original) {
      ChatComponent self = (ChatComponent)(Object)this;
      ChatComponent.State botState = PovChatSwapper.beginMainChatRedirect(self);
      try {
         original.call(clearHistory);
      } finally {
         PovChatSwapper.endMainChatRedirect(self, botState);
      }
   }
}
