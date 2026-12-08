package dev.tazzyronth.ui.toolkit.widgets;

import net.minecraft.client.gui.GuiGraphicsExtractor;
import dev.tazzyronth.ui.toolkit.core.UiPanelRenderer;

public final class PanelSurfaceHelper {
   private static final UiPanelRenderer THEME = new UiPanelRenderer();

   private PanelSurfaceHelper() {
   }

   public static void drawCardRow(GuiGraphicsExtractor graphics, int x, int y, int width, int height, boolean hovered, boolean selected) {
      int fill = selected ? THEME.prev() : (hovered ? THEME.next() : THEME.stop());
      fillRect(graphics, x, y, width, height, fill);
   }

   public static void fillRect(GuiGraphicsExtractor graphics, int x, int y, int width, int height, int fill) {
      dev.tazzyronth.ui.toolkit.core.UiPrimitives.init(graphics, dev.tazzyronth.ui.toolkit.core.UiRect.init(x, y, width, height), fill);
   }

   public static void drawDivider(GuiGraphicsExtractor graphics, int x, int y, int width) {
      drawDividerColored(graphics, x, y, width, THEME.set());
   }

   public static void drawDividerColored(GuiGraphicsExtractor graphics, int x, int y, int width, int color) {
      dev.tazzyronth.ui.toolkit.core.UiPrimitives.init_V_GuiGraphicsExtract_2(graphics, x, y, width, color);
   }

   public static void drawSectionHeader(GuiGraphicsExtractor graphics, int x, int y, int width, int height) {
      dev.tazzyronth.ui.toolkit.core.UiPrimitives.init(graphics, dev.tazzyronth.ui.toolkit.core.UiRect.init(x, y, width, height), THEME.tick());
   }

   public static void drawElevatedPanel(GuiGraphicsExtractor graphics, int x, int y, int width, int height, int accent) {
      dev.tazzyronth.ui.toolkit.core.UiRect bounds = dev.tazzyronth.ui.toolkit.core.UiRect.init(x, y, width, height);
      dev.tazzyronth.ui.toolkit.core.UiPrimitives.read(graphics, bounds, 5, THEME.push(), accent != 0 ? accent : THEME.set());
   }

   public static void drawInputPill(GuiGraphicsExtractor graphics, int x, int y, int width, int height) {
      dev.tazzyronth.ui.toolkit.core.UiPrimitives.load(graphics, dev.tazzyronth.ui.toolkit.core.UiRect.init(x, y, width, height), 3, THEME.reset(), THEME.set());
   }

   public static void drawAccentBar(GuiGraphicsExtractor graphics, int x, int y, int width, int height, int color) {
      dev.tazzyronth.ui.toolkit.core.UiPrimitives.init(graphics, dev.tazzyronth.ui.toolkit.core.UiRect.init(x, y, width, height), color);
   }
}
