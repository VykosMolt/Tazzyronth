package dev.tazzyronth.ui.toolkit.widgets;

public final class WindowFrameRenderer {
   private WindowFrameRenderer() {
   }

   public static void init(
      dev.tazzyronth.ui.toolkit.core.UiRenderContext context, dev.tazzyronth.ui.toolkit.core.UiRect bounds, String title, boolean collapsed, boolean close, boolean headerHovered
   ) {
      init(context, bounds, title, collapsed, close, headerHovered, true);
   }

   public static void init(
      dev.tazzyronth.ui.toolkit.core.UiRenderContext context,
      dev.tazzyronth.ui.toolkit.core.UiRect bounds,
      String title,
      boolean collapsed,
      boolean close,
      boolean headerHovered,
      boolean active
   ) {
      init(context, bounds, title, collapsed, true, close, headerHovered, active);
   }

   public static void init(
      dev.tazzyronth.ui.toolkit.core.UiRenderContext context,
      dev.tazzyronth.ui.toolkit.core.UiRect bounds,
      String title,
      boolean collapsed,
      boolean collapse,
      boolean close,
      boolean headerHovered,
      boolean active
   ) {
      init(context, bounds, title, collapsed, collapse, close, headerHovered, active, 4, 4);
   }

   public static void init(
      dev.tazzyronth.ui.toolkit.core.UiRenderContext context,
      dev.tazzyronth.ui.toolkit.core.UiRect bounds,
      String title,
      boolean collapsed,
      boolean collapse,
      boolean close,
      boolean headerHovered,
      boolean active,
      int titleLeftInset,
      int titleRightInset
   ) {
      drawFrame(context, bounds, title, collapsed, collapse, close, headerHovered, active, titleLeftInset, titleRightInset, 14);
   }

   public static void drawFrame(
      dev.tazzyronth.ui.toolkit.core.UiRenderContext context,
      dev.tazzyronth.ui.toolkit.core.UiRect bounds,
      String title,
      boolean collapsed,
      boolean collapse,
      boolean close,
      boolean headerHovered,
      boolean active,
      int titleLeftInset,
      int titleRightInset,
      int headerHeight
   ) {
      dev.tazzyronth.ui.toolkit.UiColorScheme colors = context.init_TableIndex().colors();
      dev.tazzyronth.ui.toolkit.core.UiPrimitives.init_V_SyncManager(context, bounds, 8, colors.windowSurface, colors.borderSubtle);
      WindowHeaderHelper.render(context, bounds, headerHeight, title, collapsed, collapse, close, headerHovered, active, titleLeftInset, titleRightInset);
   }
}
