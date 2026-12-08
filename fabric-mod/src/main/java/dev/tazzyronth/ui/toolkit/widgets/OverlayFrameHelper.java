package dev.tazzyronth.ui.toolkit.widgets;

import dev.tazzyronth.ui.toolkit.core.UiVirtualScale;
import net.minecraft.client.gui.GuiGraphicsExtractor;

public final class OverlayFrameHelper {
   private static final int init = 4;

   private OverlayFrameHelper() {
   }

   public static void drawFrame(
      dev.tazzyronth.ui.toolkit.core.UiRenderContext context,
      dev.tazzyronth.ui.toolkit.core.UiRect bounds,
      int headerHeight,
      String title,
      boolean collapsed,
      boolean active,
      boolean headerHovered
   ) {
      WindowFrameRenderer.drawFrame(context, bounds, title, collapsed, true, true, headerHovered, active, 4, 4, headerHeight);
   }

   public static boolean beginClip(GuiGraphicsExtractor graphics, dev.tazzyronth.ui.toolkit.core.UiRect bounds, int headerHeight, boolean collapsed) {
      if (!collapsed && bounds.sync() > headerHeight + 1) {
         dev.tazzyronth.ui.toolkit.UiClipStack.getInstance()
            .push(
               graphics,
               dev.tazzyronth.ui.toolkit.core.UiRect.init(
                  bounds.read() + 1, bounds.write() + headerHeight, Math.max(0, bounds.update() - 2), Math.max(0, bounds.sync() - headerHeight - 1)
               )
            );
         return true;
      } else {
         return false;
      }
   }

   public static void endClip(GuiGraphicsExtractor graphics, boolean clipped) {
      if (clipped) {
         dev.tazzyronth.ui.toolkit.UiClipStack.getInstance().pop(graphics);
      }
   }
}
