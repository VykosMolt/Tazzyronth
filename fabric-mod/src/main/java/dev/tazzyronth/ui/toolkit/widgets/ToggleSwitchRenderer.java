package dev.tazzyronth.ui.toolkit.widgets;

import java.util.HashMap;
import java.util.Iterator;
import java.util.Map;
import net.minecraft.client.gui.GuiGraphicsExtractor;

public final class ToggleSwitchRenderer {
   private static final long init_J = 150000000L;
   private static final long load_J = 30000000000L;
   private static final int init_I = -12961216;
   private static final int load_I = -1447444;
   private static final Map<String, ToggleSwitchRenderer.SwitchAnimation> STATES = new HashMap<>();
   private static long lastPrune;

   private ToggleSwitchRenderer() {
   }

   public static void draw(dev.tazzyronth.ui.toolkit.core.UiRenderContext context, dev.tazzyronth.ui.toolkit.core.UiRect bounds, boolean enabled, boolean hovered, String animationKey) {
      drawAt(context, bounds, easedProgress(animationKey, enabled), hovered);
   }

   public static void drawAt(dev.tazzyronth.ui.toolkit.core.UiRenderContext context, dev.tazzyronth.ui.toolkit.core.UiRect bounds, float progress, boolean hovered) {
      float eased = progress * progress * (3.0F - 2.0F * progress);
      GuiGraphicsExtractor graphics = context.init_GuiGraphicsExtract();
      int track = lerpColor(-12961216, context.init_TableIndex().colors().accent, eased);
      if (hovered) {
         track = lighten(track, 0.12F);
      }

      dev.tazzyronth.ui.toolkit.core.UiPrimitives.load(graphics, bounds, bounds.sync() / 2, track);
      float r = Math.max(1.5F, bounds.sync() / 2.0F - 1.0F);
      float cxLeft = bounds.read() + 1.0F + r;
      float cxRight = bounds.init() - 1.0F - r;
      float cx = cxLeft + (cxRight - cxLeft) * eased;
      dev.tazzyronth.ui.toolkit.core.UiPrimitives.init_V_GuiGraphicsExtract(graphics, cx, bounds.write() + bounds.sync() / 2.0F, r, -1447444);
   }

   public static void drawToggle(
      dev.tazzyronth.ui.toolkit.core.UiRenderContext context, dev.tazzyronth.ui.toolkit.core.UiRect bounds, String label, boolean enabled, boolean hovered, String animationKey
   ) {
      dev.tazzyronth.ui.toolkit.UiColorScheme colors = context.init_TableIndex().colors();
      int pillW = Math.min(26, Math.max(20, bounds.sync() * 2 - 4));
      int pillH = Math.min(12, Math.max(9, bounds.sync() - 6));
      dev.tazzyronth.ui.toolkit.core.UiRect pill = dev.tazzyronth.ui.toolkit.core.UiRect.init(
         bounds.init() - pillW - 2, bounds.write() + Math.max(0, (bounds.sync() - pillH) / 2), pillW, pillH
      );
      context.init_PoolEntry()
         .drawFitted(
            context.init_GuiGraphicsExtract(),
            label == null ? "" : label,
            bounds.read() + 5,
            context.init_PoolEntry().centerTextY(bounds),
            Math.max(1, pill.read() - bounds.read() - 9),
            enabled ? colors.textPrimary : colors.textSecondary
         );
      draw(context, pill, enabled, hovered, animationKey);
   }

   private static float easedProgress(String key, boolean target) {
      float t = rawProgress(key, target);
      return t * t * (3.0F - 2.0F * t);
   }

   private static float rawProgress(String key, boolean target) {
      long now = System.nanoTime();
      ToggleSwitchRenderer.SwitchAnimation state = STATES.get(key);
      if (state == null) {
         state = new ToggleSwitchRenderer.SwitchAnimation(target ? 1.0F : 0.0F, target, now);
         STATES.put(key, state);
         return state.progress(now);
      }

      if (state.target != target) {
         state.startValue = state.progress(now);
         state.target = target;
         state.startedAt = now;
      }

      state.lastUsed = now;
      if (now - lastPrune > 30000000000L) {
         lastPrune = now;
         Iterator<ToggleSwitchRenderer.SwitchAnimation> it = STATES.values().iterator();

         while (it.hasNext()) {
            if (now - it.next().lastUsed > 30000000000L) {
               it.remove();
            }
         }
      }

      return state.progress(now);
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

   private static int lighten(int color, float amount) {
      int r = color >> 16 & 0xFF;
      int g = color >> 8 & 0xFF;
      int b = color & 0xFF;
      r += Math.round((255 - r) * amount);
      g += Math.round((255 - g) * amount);
      b += Math.round((255 - b) * amount);
      return color & 0xFF000000 | r << 16 | g << 8 | b;
   }

   private static final class SwitchAnimation {
      float startValue;
      boolean target;
      long startedAt;
      long lastUsed;

      SwitchAnimation(float start, boolean target, long now) {
         this.startValue = start;
         this.target = target;
         this.startedAt = now;
         this.lastUsed = now;
      }

      float progress(long now) {
         float elapsed = Math.min(1.0F, (float)(now - this.startedAt) / 1.5E8F);
         float eased = elapsed * elapsed * (3.0F - 2.0F * elapsed);
         return this.startValue + ((this.target ? 1.0F : 0.0F) - this.startValue) * eased;
      }
   }
}
