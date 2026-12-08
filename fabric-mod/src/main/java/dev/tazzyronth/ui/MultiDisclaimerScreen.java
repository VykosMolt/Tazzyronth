package dev.tazzyronth.ui;

import dev.tazzyronth.ui.toolkit.compat.Compat263;
import dev.tazzyronth.ui.toolkit.core.UiRect;
import dev.tazzyronth.ui.toolkit.core.UiPrimitives;
import dev.tazzyronth.ui.toolkit.core.UiPanelRenderer;
import dev.tazzyronth.ui.toolkit.core.UiTextStyleHelper;
import dev.tazzyronth.ui.toolkit.core.UiTextStyleRole;
import dev.tazzyronth.ui.toolkit.screens.GuiColorPalette;
import dev.tazzyronth.ui.toolkit.screens.VirtualScaledScreen;
import dev.tazzyronth.ui.toolkit.UiDensityMetrics;
import dev.tazzyronth.ui.toolkit.widgets.OverlayActionButton;
import dev.tazzyronth.TazzyConfig;
import dev.tazzyronth.ui.toolkit.core.UiVirtualScale;
import java.util.ArrayList;
import java.util.List;
import net.minecraft.client.Minecraft;
import net.minecraft.client.gui.GuiGraphicsExtractor;
import net.minecraft.client.gui.screens.Screen;
import net.minecraft.client.input.KeyEvent;
import net.minecraft.client.input.MouseButtonEvent;
import net.minecraft.network.chat.Component;
import net.minecraft.resources.Identifier;

/**
 * One-time disclaimer gate before opening the Rust-backed Multi Fleet Console.
 */
public class MultiDisclaimerScreen extends VirtualScaledScreen {
   private static final UiPanelRenderer THEME = new UiPanelRenderer();
   private final Screen parent;
   private final Runnable onAccepted;
   private final List<OverlayActionButton> buttons = new ArrayList<>();

   public MultiDisclaimerScreen(Screen parent, Runnable onAccepted) {
      super(Component.literal("Multi Fleet Disclaimer"));
      this.parent = parent;
      this.onAccepted = onAccepted;
   }

   public static void openOrGate(Minecraft mc, Screen parent) {
      if (mc == null || mc.gui == null) {
         return;
      }
      TazzyConfig cfg = TazzyConfig.getGlobal();
      if (cfg != null && cfg.multiDisclaimerAccepted) {
         mc.gui.setScreen(new MultiConsoleScreen(parent));
      } else {
         mc.gui.setScreen(new MultiDisclaimerScreen(parent, () -> mc.gui.setScreen(new MultiConsoleScreen(parent))));
      }
   }

   @Override
   protected void init() {
      this.buttons.clear();
      int ctl = UiDensityMetrics.scaledHeight(16);
      int pw = this.panelWidth();
      int px = this.panelX();
      int py = this.panelY();
      int ph = this.panelHeight();
      int bw = Math.max(80, (pw - 24) / 2);
      int by = py + ph - ctl - 10;

      this.buttons.add(
         OverlayActionButton.create(px + 8, by, bw, ctl, Component.literal("Cancel"), b -> this.onClose())
            .setTone(OverlayActionButton.ButtonTone.SECONDARY)
      );
      this.buttons.add(
         OverlayActionButton.create(px + pw - 8 - bw, by, bw, ctl, Component.literal("I Understand — Open Multi"), b -> {
            TazzyConfig cfg = TazzyConfig.getGlobal();
            if (cfg != null) {
               cfg.multiDisclaimerAccepted = true;
               cfg.save();
            }
            if (this.onAccepted != null) {
               this.onAccepted.run();
            } else {
               this.minecraft.gui.setScreen(new MultiConsoleScreen(this.parent));
            }
         }).setTone(OverlayActionButton.ButtonTone.PRIMARY)
      );
   }

   @Override
   public void onClose() {
      this.minecraft.gui.setScreen(this.parent);
   }

   @Override
   public void extractRenderState(GuiGraphicsExtractor graphics, int mouseX, int mouseY, float delta) {
      int vx = UiVirtualScale.init_I_D(mouseX);
      int vy = UiVirtualScale.init_I_D(mouseY);
      UiVirtualScale.init_V_GuiGraphicsExtract(graphics);
      try {
         UiPrimitives.init(graphics, UiRect.init(0, 0, this.virtualWidth(), this.virtualHeight()), GuiColorPalette.init);
         int px = this.panelX();
         int py = this.panelY();
         int pw = this.panelWidth();
         int ph = this.panelHeight();
         this.drawCard(graphics, px, py, pw, ph, GuiColorPalette.load);

         int x = px + 10;
         int w = pw - 20;
         this.drawText(graphics, "Tazzyronth — Rust Fleet & Account Engine", x, py + 10, GuiColorPalette.flush, w);
         this.drawText(graphics, "• Headless bots run in the local tazzyronth Rust sidecar daemon.", x, py + 28, GuiColorPalette.close, w);
         this.drawText(graphics, "• Account credentials are encrypted locally (AES-256-GCM / systemd-creds).", x, py + 41, GuiColorPalette.close, w);
         this.drawText(graphics, "• Strict IP pins fail closed if a route or /24 prefix check fails.", x, py + 54, GuiColorPalette.close, w);
         this.drawText(graphics, "• Only connect bots to servers you have permission to operate on.", x, py + 67, GuiColorPalette.write, w);
         this.drawText(graphics, "• You can run the daemon 24/7 (Detached) or stop it on client exit.", x, py + 80, GuiColorPalette.close, w);

         for (OverlayActionButton b : this.buttons) {
            OverlayActionButton.render(graphics, this.font, b, vx, vy);
         }
         super.extractRenderState(graphics, vx, vy, delta);
      } finally {
         UiVirtualScale.load_V_GuiGraphicsExtract(graphics);
      }
   }

   @Override
   public boolean keyPressed(KeyEvent input) {
      if (Compat263.keyEventGlfwKey(input) == 256) {
         this.onClose();
         return true;
      }
      return super.keyPressed(input);
   }

   @Override
   public boolean mouseClicked(MouseButtonEvent event, boolean doubleClick) {
      MouseButtonEvent ve = toVirtual(event);
      if (Compat263.mouseEventGlfwButton(ve) == 0) {
         for (OverlayActionButton b : this.buttons) {
            if (OverlayActionButton.handleClick(b, ve.x(), ve.y(), 0)) {
               return true;
            }
         }
      }
      return super.mouseClicked(ve, doubleClick);
   }

   private int panelWidth() {
      return Math.min(390, Math.max(240, this.virtualWidth() - 24));
   }

   private int panelHeight() {
      return 132;
   }

   private int panelX() {
      return Math.max(8, (this.virtualWidth() - this.panelWidth()) / 2);
   }

   private int panelY() {
      return Math.max(8, (this.virtualHeight() - this.panelHeight()) / 2);
   }

   private void drawText(GuiGraphicsExtractor g, String text, int x, int y, int color, int maxW) {
      Identifier font = THEME.init_Identifier_l(UiTextStyleRole.read);
      UiTextStyleHelper.init(g, this.font, text == null ? "" : text, font, color, x, y, Math.max(1, maxW), false);
   }
}
