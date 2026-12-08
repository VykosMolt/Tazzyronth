package dev.tazzyronth;

import dev.tazzyronth.ui.toolkit.core.UiVirtualScale;
import dev.tazzyronth.ui.toolkit.window.OverlayBounds;
import dev.tazzyronth.ui.toolkit.window.TazzyOverlayWindow;
import java.util.List;
import java.util.concurrent.CopyOnWriteArrayList;
import net.minecraft.client.Minecraft;
import net.minecraft.client.gui.GuiGraphicsExtractor;

/**
 * Minimal standalone overlay host for Tazzyronth's draggable in-game HUD panel.
 */
public final class TazzyOverlayHost {
   private static final TazzyOverlayHost INSTANCE = new TazzyOverlayHost();
   private final List<TazzyOverlayWindow> overlays = new CopyOnWriteArrayList<>();
   private volatile TazzyOverlayWindow resizingOverlay;

   private TazzyOverlayHost() {
   }

   public static TazzyOverlayHost getInstance() {
      return INSTANCE;
   }

   public void register(TazzyOverlayWindow overlay) {
      if (overlay != null && !this.overlays.contains(overlay)) {
         this.overlays.add(overlay);
      }
   }

   public void bringToFront(TazzyOverlayWindow overlay) {
      if (overlay != null && this.overlays.remove(overlay)) {
         this.overlays.add(overlay);
      }
   }

   public void refreshRenderLayer(TazzyOverlayWindow overlay) {
   }

   public boolean isResizing(TazzyOverlayWindow overlay) {
      return overlay != null && overlay == this.resizingOverlay;
   }

   public boolean isClosing(TazzyOverlayWindow overlay) {
      return false;
   }

   public boolean isFocused(TazzyOverlayWindow overlay) {
      return overlay != null && !this.overlays.isEmpty() && this.overlays.getLast() == overlay;
   }

   public boolean isTopmost(TazzyOverlayWindow overlay) {
      return isFocused(overlay);
   }

   public void reclampAll() {
      int sw = Math.max(1, UiVirtualScale.init_I());
      int sh = Math.max(1, UiVirtualScale.load_I());
      for (TazzyOverlayWindow ov : this.overlays) {
         OverlayBounds b = ov.getBounds();
         if (b != null) {
            b.x = Math.max(4, Math.min(b.x, Math.max(4, sw - b.width - 4)));
            b.y = Math.max(4, Math.min(b.y, Math.max(4, sh - b.height - 4)));
         }
      }
   }

   public void closeAll() {
      for (TazzyOverlayWindow ov : this.overlays) {
         ov.setVisible(false);
      }
   }

   public void renderHud(GuiGraphicsExtractor graphics, float delta) {
      Minecraft mc = Minecraft.getInstance();
      if (mc == null || mc.gui == null || mc.gui.hud == null || mc.gui.hud.isHidden()) {
         return;
      }
      UiVirtualScale.init_V_GuiGraphicsExtract(graphics);
      try {
         for (TazzyOverlayWindow ov : this.overlays) {
            if (ov.isVisible()) {
               ov.render(graphics, -1, -1, delta);
            }
         }
      } finally {
         UiVirtualScale.load_V_GuiGraphicsExtract(graphics);
      }
   }
}
