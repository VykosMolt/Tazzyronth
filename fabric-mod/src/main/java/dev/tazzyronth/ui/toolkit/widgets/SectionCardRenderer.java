package dev.tazzyronth.ui.toolkit.widgets;

public final class SectionCardRenderer {
   private SectionCardRenderer() {
   }

   public static void draw(dev.tazzyronth.ui.toolkit.core.UiRenderContext context, dev.tazzyronth.ui.toolkit.core.UiRect bounds, String title) {
      dev.tazzyronth.ui.toolkit.UiColorScheme colors = context.init_TableIndex().colors();
      int headerHeight = Math.min(14, Math.max(1, bounds.sync() - 2));
      drawPlain(context, bounds, colors.cardSurface);
      dev.tazzyronth.ui.toolkit.core.UiRect header = dev.tazzyronth.ui.toolkit.core.UiRect.init(
         bounds.read() + 1, bounds.write() + 1, Math.max(0, bounds.update() - 2), Math.max(0, headerHeight - 1)
      );
      dev.tazzyronth.ui.toolkit.core.UiPrimitives.read(context.init_GuiGraphicsExtract(), header, 4, colors.headerSurface);
      dev.tazzyronth.ui.toolkit.core.UiPrimitives.init_V_GuiGraphicsExtract_2(
         context.init_GuiGraphicsExtract(), bounds.read() + 1, bounds.write() + headerHeight, Math.max(0, bounds.update() - 2), colors.divider
      );
      context.init_PoolEntry()
         .drawFitted(
            context.init_GuiGraphicsExtract(),
            title == null ? "" : title,
            bounds.read() + 6,
            context.init_PoolEntry().centerTextY(header),
            Math.max(1, bounds.update() - 12),
            colors.textPrimary
         );
   }

   public static void drawPlain(dev.tazzyronth.ui.toolkit.core.UiRenderContext context, dev.tazzyronth.ui.toolkit.core.UiRect bounds, int fill) {
      dev.tazzyronth.ui.toolkit.core.UiPrimitives.read(context.init_GuiGraphicsExtract(), bounds, 5, fill, context.init_TableIndex().colors().borderSubtle);
   }
}
