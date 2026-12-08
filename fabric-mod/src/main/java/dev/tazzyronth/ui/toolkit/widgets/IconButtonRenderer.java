package dev.tazzyronth.ui.toolkit.widgets;

import dev.tazzyronth.ui.toolkit.window.ThemePaletteManager;
import dev.tazzyronth.ui.toolkit.window.GuiIconAtlas;
import net.minecraft.client.Minecraft;
import net.minecraft.client.gui.Font;
import net.minecraft.client.gui.GuiGraphicsExtractor;
import net.minecraft.resources.Identifier;

public final class IconButtonRenderer {
   public static final String init = "X";
   public static final String SYMBOL_UP = "^";
   public static final String SYMBOL_DOWN = "v";
   public static final String SYMBOL_PLUS = "+";
   public static final String SYMBOL_MINUS = "-";

   private IconButtonRenderer() {
   }

   public static void renderSymbol(
      GuiGraphicsExtractor graphics, Font font, dev.tazzyronth.ui.toolkit.core.UiRect bounds, String symbol, boolean hovered, boolean active, boolean danger
   ) {
      if (graphics != null && font != null && bounds != null && bounds.update() > 0 && bounds.sync() > 0) {
         dev.tazzyronth.ui.toolkit.core.UiRenderContext context = dev.tazzyronth.ui.toolkit.core.UiContextFactory.init(graphics, font, -10000, -10000);
         dev.tazzyronth.ui.toolkit.UiColorScheme colors = context.init_TableIndex().colors();
         int radius = strokeWidth(bounds);
         int fill = danger ? ThemePaletteManager.recolor(-868936937, ThemePaletteManager.ColorRole.DANGER) : -1156179423;
         dev.tazzyronth.ui.toolkit.core.UiPrimitives.load(graphics, bounds, radius, fill, danger ? colors.danger : colors.borderControl);
         float hoverT = dev.tazzyronth.ui.toolkit.HoverTransitionCache.sample(dev.tazzyronth.ui.toolkit.HoverTransitionCache.boundsKey(bounds), hovered && active);
         if (hoverT > 0.001F) {
            dev.tazzyronth.ui.toolkit.core.UiPrimitives.load(graphics, bounds.init(1), Math.max(1, radius - 1), (int)(32.0F * hoverT) << 24 | 16777215);
         }

         if (!active) {
            dev.tazzyronth.ui.toolkit.core.UiPrimitives.load(graphics, bounds.init(1), Math.max(1, radius - 1), 1711276032);
         }

         int color = active ? colors.textPrimary : colors.textMuted;
         if ("X".equals(symbol)) {
            dev.tazzyronth.ui.toolkit.core.UiPrimitives.read(graphics, bounds.init(3), color);
         } else if ("^".equals(symbol) || "v".equals(symbol)) {
            dev.tazzyronth.ui.toolkit.core.UiRect glyph = glyphBox(bounds, 3);
            if ("^".equals(symbol)) {
               dev.tazzyronth.ui.toolkit.core.UiPrimitives.write(graphics, glyph, color);
            } else {
               dev.tazzyronth.ui.toolkit.core.UiPrimitives.init(graphics, glyph, true, color);
            }
         } else if (!"+".equals(symbol) && !"-".equals(symbol)) {
            String glyph = symbol == null ? "" : symbol;
            context.init_PoolEntry().drawCentered(graphics, glyph, bounds, color);
         } else {
            dev.tazzyronth.ui.toolkit.core.UiRect glyph = glyphBox(bounds, 3);
            GuiIconAtlas.draw(graphics, "+".equals(symbol) ? GuiIconAtlas.PLUS : GuiIconAtlas.MINUS, glyph.read(), glyph.write(), glyph.update(), glyph.sync(), color);
         }
      }
   }

   private static dev.tazzyronth.ui.toolkit.core.UiRect glyphBox(dev.tazzyronth.ui.toolkit.core.UiRect bounds, int inset) {
      int gs = Math.max(4, Math.min(bounds.update(), bounds.sync()) - inset * 2);
      int box = Math.min(bounds.update(), bounds.sync());
      if ((box - gs & 1) != 0) {
         gs--;
      }

      return dev.tazzyronth.ui.toolkit.core.UiRect.init(
         bounds.read() + (bounds.update() - gs) / 2, bounds.write() + (bounds.sync() - gs) / 2, Math.max(1, gs), Math.max(1, gs)
      );
   }

   private static int strokeWidth(dev.tazzyronth.ui.toolkit.core.UiRect bounds) {
      return Math.min(3, Math.max(2, Math.min(bounds.update(), bounds.sync()) / 3));
   }

   public static void renderIcon(
      GuiGraphicsExtractor graphics, Font font, dev.tazzyronth.ui.toolkit.core.UiRect bounds, Identifier icon, boolean hovered, boolean active, boolean danger
   ) {
      if (graphics != null && font != null && bounds != null && bounds.update() > 0 && bounds.sync() > 0) {
         dev.tazzyronth.ui.toolkit.core.UiRenderContext context = dev.tazzyronth.ui.toolkit.core.UiContextFactory.init(graphics, font, -10000, -10000);
         dev.tazzyronth.ui.toolkit.UiColorScheme colors = context.init_TableIndex().colors();
         int radius = strokeWidth(bounds);
         int fill = danger ? -799925730 : -1156179423;
         int borderColor = danger ? -1947062 : colors.borderControl;
         dev.tazzyronth.ui.toolkit.core.UiPrimitives.load(graphics, bounds, radius, fill, borderColor);
         float hoverT = dev.tazzyronth.ui.toolkit.HoverTransitionCache.sample(dev.tazzyronth.ui.toolkit.HoverTransitionCache.boundsKey(bounds), hovered && active);
         if (hoverT > 0.001F) {
            dev.tazzyronth.ui.toolkit.core.UiPrimitives.load(graphics, bounds.init(1), Math.max(1, radius - 1), (int)(32.0F * hoverT) << 24 | 16777215);
         }

         if (!active) {
            dev.tazzyronth.ui.toolkit.core.UiPrimitives.load(graphics, bounds.init(1), Math.max(1, radius - 1), 1711276032);
         }

         int color = active ? -1 : -2130706433;
         int size = Math.max(4, Math.min(bounds.update(), bounds.sync()) - 5);
         int box = Math.min(bounds.update(), bounds.sync());
         if ((box - size & 1) != 0) {
            size--;
         }

         GuiIconAtlas.draw(graphics, icon, bounds.read() + (bounds.update() - size) / 2, bounds.write() + (bounds.sync() - size) / 2, size, color);
      }
   }

   public static Font font() {
      Minecraft minecraft = Minecraft.getInstance();
      return minecraft == null ? null : minecraft.font;
   }
}
