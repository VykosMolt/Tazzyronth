package dev.tazzyronth.ui.toolkit.core;

import dev.tazzyronth.ui.toolkit.screens.GuiColorPalette;
import dev.tazzyronth.ui.toolkit.core.UiVirtualScale;
import java.util.IdentityHashMap;
import java.util.Map;
import net.minecraft.client.gui.Font;
import net.minecraft.client.gui.GuiGraphicsExtractor;
import dev.tazzyronth.ui.toolkit.UiTextRenderer;
import dev.tazzyronth.ui.toolkit.UiTheme;

public final class UiContextFactory {
   private static final UiTheme init_TableIndex = new UiTheme();
   private static final Map<Font, UiTextRenderer> init_Map = new IdentityHashMap<>();
   private static volatile UiContextFactory.Inner_DataUtil init_UiHelper_DataUtil;

   private UiContextFactory() {
   }

   public static UiRenderContext init(GuiGraphicsExtractor graphics, Font font, int mouseX, int mouseY) {
      return new UiRenderContext(graphics, init_TableIndex, init(font), Math.max(1, UiVirtualScale.init_I()), Math.max(1, UiVirtualScale.load_I()), mouseX, mouseY, 0.0F);
   }

   public static void init() {
      init_TableIndex.refresh();
      GuiColorPalette.init();
   }

   public static UiTextRenderer init(Font font) {
      UiContextFactory.Inner_DataUtil last = init_UiHelper_DataUtil;
      if (last != null && last.init_Font() == font) {
         return last.init_PoolEntry();
      }

      UiTextRenderer renderer;
      synchronized (init_Map) {
         renderer = init_Map.computeIfAbsent(font, UiTextRenderer::new);
      }

      init_UiHelper_DataUtil = new UiContextFactory.Inner_DataUtil(font, renderer);
      return renderer;
   }

   private record Inner_DataUtil(Font init_Font, UiTextRenderer init_PoolEntry) {
   }
}
