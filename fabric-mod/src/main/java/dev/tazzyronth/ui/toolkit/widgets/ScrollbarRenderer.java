package dev.tazzyronth.ui.toolkit.widgets;

public final class ScrollbarRenderer {
   private static final int MAX_TRACK_WIDTH = 3;
   private static final int load = -6578008;
   private static final int read = -3551788;

   private ScrollbarRenderer() {
   }

   public static ScrollbarRenderer.ScrollbarBounds bounds(dev.tazzyronth.ui.toolkit.core.UiRect track, int contentHeight, int viewHeight, int scroll) {
      int max = Math.max(0, contentHeight - Math.max(0, viewHeight));
      if (max > 0 && track.sync() > 0) {
         int thumbH = Math.max(12, (int)Math.round(track.sync() * ((double)viewHeight / Math.max(viewHeight, contentHeight))));
         thumbH = Math.min(track.sync(), thumbH);
         int thumbY = track.write() + (int)Math.round((track.sync() - thumbH) * ((double)scroll / max));
         return new ScrollbarRenderer.ScrollbarBounds(track, dev.tazzyronth.ui.toolkit.core.UiRect.init(track.read(), thumbY, track.update(), thumbH), max);
      } else {
         return new ScrollbarRenderer.ScrollbarBounds(track, dev.tazzyronth.ui.toolkit.core.UiRect.init(track.read(), track.write(), track.update(), track.sync()), 0);
      }
   }

   public static void draw(dev.tazzyronth.ui.toolkit.core.UiRenderContext context, ScrollbarRenderer.ScrollbarBounds metrics, boolean dragging) {
      draw(context, metrics, false, dragging);
   }

   public static void draw(dev.tazzyronth.ui.toolkit.core.UiRenderContext context, ScrollbarRenderer.ScrollbarBounds metrics, boolean hovered, boolean dragging) {
      if (metrics != null && metrics.maxScroll() > 0) {
         dev.tazzyronth.ui.toolkit.core.UiRect track = metrics.track();
         int trackWidth = Math.min(3, track.update());
         int trackX = track.read() + (track.update() - trackWidth) / 2;
         dev.tazzyronth.ui.toolkit.core.UiPrimitives.load(
            context.init_GuiGraphicsExtract(),
            dev.tazzyronth.ui.toolkit.core.UiRect.init(trackX, track.write(), trackWidth, track.sync()),
            (trackWidth + 1) / 2,
            context.init_TableIndex().colors().divider
         );
         dev.tazzyronth.ui.toolkit.core.UiRect thumb = metrics.thumb();
         float activeT = dev.tazzyronth.ui.toolkit.HoverTransitionCache.sample(dev.tazzyronth.ui.toolkit.HoverTransitionCache.boundsKey(track), hovered || dragging);
         int restWidth = Math.max(2, thumb.update() - 2);
         int width = Math.round(restWidth + (thumb.update() - restWidth) * activeT);
         int x = thumb.read() + (thumb.update() - width) / 2;
         dev.tazzyronth.ui.toolkit.core.UiPrimitives.load(
            context.init_GuiGraphicsExtract(),
            dev.tazzyronth.ui.toolkit.core.UiRect.init(x, thumb.write(), width, thumb.sync()),
            (width + 1) / 2,
            lerpColor(-6578008, -3551788, activeT)
         );
      }
   }

   public static int scrollForDrag(ScrollbarRenderer.ScrollbarBounds metrics, int mouseY, int grabOffset) {
      if (metrics != null && metrics.maxScroll() > 0) {
         int available = Math.max(1, metrics.track().sync() - metrics.thumb().sync());
         int y = Math.max(0, Math.min(available, mouseY - grabOffset - metrics.track().write()));
         return (int)Math.round(metrics.maxScroll() * ((double)y / available));
      } else {
         return 0;
      }
   }

   private static int lerpColor(int from, int to, float t) {
      int ar = from >> 16 & 0xFF;
      int ag = from >> 8 & 0xFF;
      int ab = from & 0xFF;
      int aa = from >>> 24 & 0xFF;
      int br = to >> 16 & 0xFF;
      int bg = to >> 8 & 0xFF;
      int bb = to & 0xFF;
      int ba = to >>> 24 & 0xFF;
      int r = Math.round(ar + (br - ar) * t);
      int g = Math.round(ag + (bg - ag) * t);
      int b = Math.round(ab + (bb - ab) * t);
      int a = Math.round(aa + (ba - aa) * t);
      return a << 24 | r << 16 | g << 8 | b;
   }

   public record ScrollbarBounds(dev.tazzyronth.ui.toolkit.core.UiRect track, dev.tazzyronth.ui.toolkit.core.UiRect thumb, int maxScroll) {
      public boolean trackContains(int x, int y) {
         return this.track.init_Z(x, y);
      }

      public boolean thumbContains(int x, int y) {
         return this.thumb.init_Z(x, y);
      }
   }
}
