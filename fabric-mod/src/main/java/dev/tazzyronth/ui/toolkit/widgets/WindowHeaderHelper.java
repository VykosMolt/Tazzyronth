package dev.tazzyronth.ui.toolkit.widgets;

public final class WindowHeaderHelper {
   private WindowHeaderHelper() {
   }

   public static dev.tazzyronth.ui.toolkit.core.UiRect headerBounds(dev.tazzyronth.ui.toolkit.core.UiRect windowBounds, int headerHeight) {
      int height = Math.max(1, Math.min(Math.max(1, headerHeight) - 2, Math.max(1, windowBounds.sync() - 2)));
      return dev.tazzyronth.ui.toolkit.core.UiRect.init(windowBounds.read() + 1, windowBounds.write() + 1, Math.max(0, windowBounds.update() - 2), height);
   }

   public static dev.tazzyronth.ui.toolkit.core.UiRect closeButton(dev.tazzyronth.ui.toolkit.core.UiRect windowBounds, int headerHeight) {
      return TitleBarRenderer.closeButton(headerBounds(windowBounds, headerHeight));
   }

   public static dev.tazzyronth.ui.toolkit.core.UiRect collapseButton(dev.tazzyronth.ui.toolkit.core.UiRect windowBounds, int headerHeight) {
      return TitleBarRenderer.collapseButton(headerBounds(windowBounds, headerHeight));
   }

   public static boolean overClose(dev.tazzyronth.ui.toolkit.core.UiRect windowBounds, int headerHeight, double mouseX, double mouseY) {
      return closeButton(windowBounds, headerHeight).init_Z((int)mouseX, (int)mouseY);
   }

   public static boolean isOverHeader(dev.tazzyronth.ui.toolkit.core.UiRect windowBounds, int headerHeight, double mouseX, double mouseY) {
      return collapseButton(windowBounds, headerHeight).init_Z((int)mouseX, (int)mouseY);
   }

   public static boolean read(dev.tazzyronth.ui.toolkit.core.UiRect windowBounds, int headerHeight, double mouseX, double mouseY) {
      dev.tazzyronth.ui.toolkit.core.UiRect header = dev.tazzyronth.ui.toolkit.core.UiRect.init(
         windowBounds.read(), windowBounds.write(), windowBounds.update(), Math.max(1, headerHeight)
      );
      return header.init_Z((int)mouseX, (int)mouseY);
   }

   public static boolean init(dev.tazzyronth.ui.toolkit.core.UiRect windowBounds, int headerHeight, boolean hasCollapse, boolean hasClose, double mouseX, double mouseY) {
      if (!read(windowBounds, headerHeight, mouseX, mouseY)) {
         return false;
      } else {
         return hasClose && overClose(windowBounds, headerHeight, mouseX, mouseY) ? false : !hasCollapse || !isOverHeader(windowBounds, headerHeight, mouseX, mouseY);
      }
   }

   public static void render(
      dev.tazzyronth.ui.toolkit.core.UiRenderContext context,
      dev.tazzyronth.ui.toolkit.core.UiRect windowBounds,
      int headerHeight,
      String title,
      boolean collapsed,
      boolean hasCollapse,
      boolean hasClose,
      boolean headerHovered,
      boolean active,
      int titleLeftInset,
      int titleRightInset
   ) {
      dev.tazzyronth.ui.toolkit.core.UiRect bar = headerBounds(windowBounds, headerHeight);
      boolean shapeCollapsed = windowBounds.sync() <= headerHeight + 1;
      TitleBarRenderer.render(context, bar, title, collapsed, shapeCollapsed, hasCollapse, hasClose, active && headerHovered, titleLeftInset, titleRightInset);
   }
}
