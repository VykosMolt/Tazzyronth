package dev.tazzyronth.ui.toolkit.core;

import dev.tazzyronth.ui.toolkit.window.ThemePaletteManager;
import dev.tazzyronth.ui.toolkit.window.ThemeTextureRecolorer;
import net.minecraft.resources.Identifier;
import dev.tazzyronth.ui.toolkit.widgets.UiLayoutMath;

public final class UiPillButtonRenderer {
   private UiPillButtonRenderer() {
   }

   public static void init(
      dev.tazzyronth.ui.toolkit.core.UiRenderContext context, dev.tazzyronth.ui.toolkit.core.UiRect bounds, String label, UiPillButtonRenderer.Inner_DataUtil tone, boolean hovered, boolean active
   ) {
      load(context, bounds, label, null, tone, hovered, active, dev.tazzyronth.ui.toolkit.ToggleTransitionCache.init(dev.tazzyronth.ui.toolkit.ToggleTransitionCache.init(bounds), active));
   }

   public static void init(
      dev.tazzyronth.ui.toolkit.core.UiRenderContext context,
      dev.tazzyronth.ui.toolkit.core.UiRect bounds,
      String label,
      Identifier icon,
      UiPillButtonRenderer.Inner_DataUtil tone,
      boolean hovered,
      boolean active,
      float activeProgress
   ) {
      load(context, bounds, label, icon, tone, hovered, active, activeProgress);
   }

   private static void load(
      dev.tazzyronth.ui.toolkit.core.UiRenderContext context,
      dev.tazzyronth.ui.toolkit.core.UiRect bounds,
      String label,
      Identifier icon,
      UiPillButtonRenderer.Inner_DataUtil tone,
      boolean hovered,
      boolean active,
      float activeProgress
   ) {
      dev.tazzyronth.ui.toolkit.UiColorScheme colors = context.init_TableIndex().colors();
      float progress = Math.min(1.0F, Math.max(0.0F, activeProgress));
      int var10000;
      switch (tone) {
         case read:
            var10000 = colors.accent;
            break;
         case write:
            var10000 = colors.success;
            break;
         case update:
            var10000 = colors.danger;
            break;
         default:
            var10000 = colors.borderControl;
      }

      int toneColor = var10000;
      boolean colored = tone == UiPillButtonRenderer.Inner_DataUtil.read || tone == UiPillButtonRenderer.Inner_DataUtil.write || tone == UiPillButtonRenderer.Inner_DataUtil.update;
      float hoverT = dev.tazzyronth.ui.toolkit.HoverTransitionCache.sample(dev.tazzyronth.ui.toolkit.HoverTransitionCache.boundsKey(bounds), hovered);
      int fill = UiLayoutMath.lerpColor(colors.buttonSurface, toneColor, colored ? 0.08F + 0.14F * progress : 0.12F * progress);
      int border = colored ? UiLayoutMath.lerpColor(fill, toneColor, 0.5F + 0.5F * progress) : colors.borderControl;
      fill = UiLayoutMath.lerpColor(fill, colors.buttonSurfaceHover, hoverT * 0.6F);
      border = UiLayoutMath.lerpColor(border, colored ? toneColor : colors.borderStrong, hoverT * 0.65F);
      dev.tazzyronth.ui.toolkit.core.UiPrimitives.load(context.init_GuiGraphicsExtract(), bounds, 3, fill, border);
      if (icon == null) {
         context.init_PoolEntry().drawCentered(context.init_GuiGraphicsExtract(), label, bounds, colors.textPrimary);
      } else {
         int iconSize = Math.min(12, Math.max(8, bounds.sync() - 5));
         int textW = context.init_PoolEntry().measureWidth(label);
         int groupW = iconSize + 4 + textW;
         int iconX = bounds.read() + Math.max(3, (bounds.update() - groupW) / 2);
         int iconY = bounds.write() + Math.max(1, (bounds.sync() - iconSize) / 2);
         if (!dev.tazzyronth.ui.toolkit.sdf.SdfIconRenderer.init(context.init_GuiGraphicsExtract(), icon, iconX, iconY, iconSize, iconSize, colors.textPrimary)) {
            context.init_GuiGraphicsExtract()
               .blit(ThemeTextureRecolorer.recolored(icon, ThemePaletteManager.ColorRole.ACCENT), iconX, iconY, iconX + iconSize, iconY + iconSize, 0.0F, 1.0F, 0.0F, 1.0F);
         }

         context.init_PoolEntry()
            .drawFitted(
               context.init_GuiGraphicsExtract(),
               label,
               iconX + iconSize + 4,
               context.init_PoolEntry().centerTextY(bounds),
               Math.max(1, bounds.init() - (iconX + iconSize + 4) - 4),
               colors.textPrimary
            );
      }
   }

   public enum Inner_DataUtil {
      init,
      load,
      read,
      write,
      update;
   }
}
