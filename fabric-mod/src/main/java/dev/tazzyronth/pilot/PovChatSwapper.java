package dev.tazzyronth.pilot;

import java.util.ArrayList;
import java.util.List;
import net.minecraft.client.Minecraft;
import net.minecraft.client.gui.components.ChatComponent;
import net.minecraft.client.multiplayer.chat.GuiMessage;
import net.minecraft.client.multiplayer.chat.GuiMessageSource;
import net.minecraft.client.multiplayer.chat.GuiMessageTag;
import net.minecraft.network.chat.Component;

/**
 * Swaps Minecraft's live {@link ChatComponent} state between the main player's chat history and the
 * currently piloted bot's chat history (capped at 100 lines, newest at index 0), while allowing
 * main-account messages to keep accumulating off-screen via {@code TazzyMultiPovChatMixin}.
 */
public final class PovChatSwapper {
   public static final int MAX_HISTORY = 100;

   public record ChatEntry(long timestampMs, Component message) {
   }

   private static volatile String activeWorker;
   private static volatile long epoch;
   private static ChatComponent hookedChat;
   private static ChatComponent.State savedMainState;

   private static final ThreadLocal<Boolean> INJECTING_BOT_LINE = ThreadLocal.withInitial(() -> Boolean.FALSE);
   private static final ThreadLocal<Boolean> SWAPPING_MAIN = ThreadLocal.withInitial(() -> Boolean.FALSE);

   private PovChatSwapper() {
   }

   public static boolean isSwapped() {
      return activeWorker != null && hookedChat != null && savedMainState != null;
   }

   public static String activeWorker() {
      return activeWorker;
   }

   public static void enter(String worker, List<ChatEntry> history) {
      Minecraft mc = Minecraft.getInstance();
      if (mc == null || mc.gui == null || mc.gui.hud == null || worker == null || worker.isBlank()) {
         return;
      }
      ChatComponent chat = mc.gui.hud.getChat();
      if (chat == null) {
         return;
      }
      exit();
      hookedChat = chat;
      savedMainState = chat.storeState();
      activeWorker = worker;
      epoch++;
      ChatComponent.State botState = buildState(mc.gui.hud.getGuiTicks(), System.currentTimeMillis(), history);
      chat.restoreState(botState);
      chat.resetChatScroll();
   }

   public static void exit() {
      ChatComponent chat = hookedChat;
      ChatComponent.State restore = savedMainState;
      activeWorker = null;
      epoch++;
      hookedChat = null;
      savedMainState = null;
      if (chat != null && restore != null) {
         chat.restoreState(restore);
         chat.resetChatScroll();
      }
   }

   public static void onBotChat(String worker, Component message) {
      if (worker == null || message == null || !worker.equals(activeWorker)) {
         return;
      }
      long expectedEpoch = epoch;
      Minecraft mc = Minecraft.getInstance();
      if (mc == null) {
         return;
      }
      mc.execute(() -> {
         if (expectedEpoch != epoch || !worker.equals(activeWorker)) {
            return;
         }
         if (mc.gui == null || mc.gui.hud == null) {
            return;
         }
         ChatComponent chat = mc.gui.hud.getChat();
         if (chat == null || chat != hookedChat) {
            return;
         }
         INJECTING_BOT_LINE.set(Boolean.TRUE);
         try {
            chat.addServerSystemMessage(message);
         } finally {
            INJECTING_BOT_LINE.remove();
         }
      });
   }

   public static ChatComponent.State beginMainChatRedirect(ChatComponent chat) {
      if (chat == null || chat != hookedChat || activeWorker == null) {
         return null;
      }
      Minecraft mc = Minecraft.getInstance();
      if (mc != null && !mc.isSameThread()) {
         return null;
      }
      if (Boolean.TRUE.equals(INJECTING_BOT_LINE.get()) || Boolean.TRUE.equals(SWAPPING_MAIN.get())) {
         return null;
      }
      ChatComponent.State mainState = savedMainState;
      if (mainState == null) {
         return null;
      }
      ChatComponent.State botState = chat.storeState();
      SWAPPING_MAIN.set(Boolean.TRUE);
      try {
         chat.restoreState(mainState);
         return botState;
      } catch (Throwable t) {
         SWAPPING_MAIN.remove();
         throw t;
      }
   }

   public static void endMainChatRedirect(ChatComponent chat, ChatComponent.State botState) {
      if (chat == null || botState == null) {
         return;
      }
      try {
         savedMainState = chat.storeState();
         chat.restoreState(botState);
      } finally {
         SWAPPING_MAIN.remove();
      }
   }

   /** Pure helper constructing a bounded newest-first {@link ChatComponent.State} for MC 26.3. */
   public static ChatComponent.State buildState(int currentTick, long nowMs, List<ChatEntry> history) {
      List<GuiMessage> messages = new ArrayList<>();
      if (history != null && !history.isEmpty()) {
         int start = Math.max(0, history.size() - MAX_HISTORY);
         for (int i = start; i < history.size(); i++) {
            ChatEntry entry = history.get(i);
            if (entry == null || entry.message() == null) {
               continue;
            }
            long ageTicks = Math.max(0L, (nowMs - entry.timestampMs()) / 50L);
            int addedTick = (int)Math.max(0L, currentTick - Math.min((long)Integer.MAX_VALUE, ageTicks));
            GuiMessage msg = new GuiMessage(
               addedTick,
               entry.message(),
               null,
               GuiMessageSource.SYSTEM_SERVER,
               GuiMessageTag.systemSinglePlayer()
            );
            messages.add(0, msg);
         }
      }
      return new ChatComponent.State(messages, List.of(), List.of());
   }
}
