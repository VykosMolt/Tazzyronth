package dev.tazzyronth;

import dev.tazzyronth.ui.toolkit.screens.GuiColorPalette;
import java.util.ArrayDeque;
import java.util.Deque;
import java.util.Iterator;
import net.minecraft.client.Minecraft;
import net.minecraft.client.gui.Font;
import net.minecraft.client.gui.GuiGraphicsExtractor;

/**
 * Lightweight HUD toast banner queue for Tazzyronth status & proximity alerts.
 */
public final class TazzyToast {
   private static final long DURATION_MS = 4500L;
   private static final int MAX_TOASTS = 5;
   private static final Deque<ToastEntry> TOASTS = new ArrayDeque<>();

   private record ToastEntry(String text, int accentColor, long expiresAtMs) {}

   private TazzyToast() {
   }

   public static void init(String message) {
      push(message, GuiColorPalette.open);
   }

   public static void init(String message, int accentColor) {
      push(message, accentColor);
   }

   public static void load(String message) {
      push(message, GuiColorPalette.open);
   }

   public static void read(String message) {
      push(message, GuiColorPalette.write);
   }

   public static void write(String message) {
      push(message, GuiColorPalette.poll);
   }

   private static synchronized void push(String message, int accentColor) {
      if (message == null || message.isBlank()) {
         return;
      }
      while (TOASTS.size() >= MAX_TOASTS) {
         TOASTS.pollFirst();
      }
      TOASTS.addLast(new ToastEntry(message, accentColor, System.currentTimeMillis() + DURATION_MS));
   }

   public static synchronized void render(GuiGraphicsExtractor graphics, Font font, int screenWidth) {
      if (TOASTS.isEmpty() || graphics == null || font == null) {
         return;
      }
      long now = System.currentTimeMillis();
      Iterator<ToastEntry> it = TOASTS.iterator();
      int y = 8;
      while (it.hasNext()) {
         ToastEntry entry = it.next();
         if (entry.expiresAtMs() <= now) {
            it.remove();
            continue;
         }
         int textW = font.width(entry.text());
         int w = Math.min(screenWidth - 16, textW + 18);
         int h = 18;
         int x = Math.max(8, screenWidth - w - 8);
         graphics.fill(x, y, x + w, y + h, 0xD8141418);
         graphics.fill(x, y, x + 3, y + h, entry.accentColor() | 0xFF000000);
         graphics.text(font, entry.text(), x + 8, y + 5, 0xFFF2F2F5, false);
         y += h + 4;
      }
   }

   public static void renderHud(GuiGraphicsExtractor graphics) {
      Minecraft mc = Minecraft.getInstance();
      if (mc != null && mc.font != null && mc.getWindow() != null) {
         render(graphics, mc.font, mc.getWindow().getGuiScaledWidth());
      }
   }
}
