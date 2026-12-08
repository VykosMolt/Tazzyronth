package dev.tazzyronth.ui;

import dev.tazzyronth.ui.toolkit.compat.Compat263;
import dev.tazzyronth.ui.toolkit.core.UiRect;
import dev.tazzyronth.ui.toolkit.core.UiPrimitives;
import dev.tazzyronth.ui.toolkit.core.UiPanelRenderer;
import dev.tazzyronth.ui.toolkit.core.UiTextStyleHelper;
import dev.tazzyronth.ui.toolkit.core.UiTextStyleRole;
import dev.tazzyronth.ui.toolkit.screens.GuiColorPalette;
import dev.tazzyronth.ui.toolkit.UiClipStack;
import dev.tazzyronth.ui.toolkit.UiDensityMetrics;
import dev.tazzyronth.ui.toolkit.widgets.OverlayActionButton;
import dev.tazzyronth.ui.toolkit.widgets.ScrollOffsetController;
import dev.tazzyronth.ui.toolkit.widgets.ScrollbarMetricsHelper;
import dev.tazzyronth.ipc.MultiDaemonManager;
import dev.tazzyronth.ui.toolkit.window.ThemePaletteManager;
import dev.tazzyronth.ui.toolkit.core.UiVirtualScale;
import com.google.gson.JsonArray;
import com.google.gson.JsonElement;
import com.google.gson.JsonObject;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.CompletableFuture;
import java.util.function.Consumer;
import net.minecraft.client.gui.GuiGraphicsExtractor;
import net.minecraft.client.gui.screens.Screen;
import net.minecraft.client.input.KeyEvent;
import net.minecraft.client.input.MouseButtonEvent;
import net.minecraft.network.chat.Component;
import net.minecraft.resources.Identifier;
import net.minecraft.util.Util;

/**
 * Concurrent Route & Proxy Prober screen showing live health, latency, egress IP, and pin status
 * across all config.toml and SQLite-managed routes.
 */
public class MultiProxyPickerScreen extends MultiScaledScreen {
   private static final UiPanelRenderer THEME = new UiPanelRenderer();
   private static final int MAX_PANEL_WIDTH = 560;

   private final Screen parent;
   private final Consumer<String> onPickRoute;
   private final List<OverlayActionButton> buttons = new ArrayList<>();
   private final List<RouteRow> rows = new ArrayList<>();
   private final ScrollOffsetController scroll = new ScrollOffsetController();

   private List<ProbedRoute> routes = List.of();
   private volatile boolean closed;
   private boolean loadedOnce;
   private volatile boolean probing;
   private volatile String status = "Loading routes...";
   private volatile int statusColor = GuiColorPalette.close;
   private int scrollOffset;

   public MultiProxyPickerScreen(Screen parent, Consumer<String> onPickRoute) {
      super(Component.literal("Multi Route & Proxy Prober"));
      this.parent = parent;
      this.onPickRoute = onPickRoute;
   }

   @Override
   protected void init() {
      this.closed = false;
      this.rebuildLayout();
      if (!this.loadedOnce) {
         this.loadedOnce = true;
         this.loadRoutesAsync(false);
      }
   }

   @Override
   public void removed() {
      this.closed = true;
      super.removed();
   }

   @Override
   public void onClose() {
      this.minecraft.gui.setScreen(this.parent);
   }

   private void loadRoutesAsync(boolean probeAll) {
      this.probing = true;
      this.status = probeAll ? "Probing all routes concurrently..." : "Loading routes...";
      this.statusColor = -7429889;
      this.rebuildLayout();
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            JsonObject res = probeAll ? mgr.multiProbeRoutes() : mgr.routeList();
            List<ProbedRoute> parsed = parseRoutes(res);
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.probing = false;
                  this.routes = parsed;
                  long healthy = parsed.stream().filter(r -> r.ok).count();
                  this.status = parsed.size() + " routes (" + healthy + " healthy)";
                  this.statusColor = GuiColorPalette.open;
                  this.rebuildLayout();
               });
            }
         } catch (Throwable t) {
            String err = t.getMessage() != null ? t.getMessage() : t.toString();
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.probing = false;
                  this.status = err;
                  this.statusColor = GuiColorPalette.poll;
                  this.rebuildLayout();
               });
            }
         }
      }, Util.ioPool());
   }

   private void acceptRoute(String routeId) {
      if (this.probing) {
         return;
      }
      this.probing = true;
      this.status = "Accepting current IP for " + routeId + "...";
      this.statusColor = -7429889;
      this.rebuildLayout();
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            mgr.routeAccept(routeId);
            JsonObject res = mgr.routeList();
            List<ProbedRoute> parsed = parseRoutes(res);
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.probing = false;
                  this.routes = parsed;
                  this.status = "Pinned current egress IP for " + routeId;
                  this.statusColor = GuiColorPalette.open;
                  this.toast(this.status, GuiColorPalette.open);
                  this.rebuildLayout();
               });
            }
         } catch (Throwable t) {
            String err = t.getMessage() != null ? t.getMessage() : t.toString();
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.probing = false;
                  this.status = err;
                  this.statusColor = GuiColorPalette.poll;
                  this.toast(err, GuiColorPalette.poll);
                  this.rebuildLayout();
               });
            }
         }
      }, Util.ioPool());
   }

   private void rebuildLayout() {
      this.buttons.clear();
      this.rows.clear();
      int ctl = this.controlHeight();
      int backW = this.buttonWidth("Back");
      this.buttons.add(
         OverlayActionButton.create(this.inputX(), this.topRowY(), backW, ctl, Component.literal("Back"), b -> this.onClose())
            .setTone(OverlayActionButton.ButtonTone.SECONDARY)
      );

      int probeW = this.buttonWidth("Probe All");
      int rightEdge = this.inputX() + this.inputWidth();
      OverlayActionButton probeBtn = OverlayActionButton.create(
         rightEdge - probeW, this.topRowY(), probeW, ctl, Component.literal(this.probing ? "Probing..." : "Probe All"), b -> this.loadRoutesAsync(true)
      ).setTone(OverlayActionButton.ButtonTone.PRIMARY);
      probeBtn.active = !this.probing;
      this.buttons.add(probeBtn);

      int maxScroll = this.maxScroll(this.routes.size());
      this.scrollOffset = Math.max(0, Math.min(maxScroll, this.scrollOffset));
      this.scroll.jumpTo(this.scrollOffset, maxScroll);

      int pitch = this.rowPitch();
      int rowH = this.rowHeight();
      int top = this.listTop();
      int bottom = this.listBottom();
      int first = this.scrollOffset / pitch;
      int rowY = top - this.scrollOffset % pitch;

      for (int i = first; i < this.routes.size() && rowY + rowH <= bottom; i++) {
         ProbedRoute r = this.routes.get(i);
         if (rowY + rowH <= top) {
            rowY += pitch;
            continue;
         }
         int btnH = Math.max(14, rowH - 4);
         int btnY = rowY + (rowH - btnH) / 2;
         int curX = this.rowRight() - 2;
         OverlayActionButton pickBtn = null;
         if (this.onPickRoute != null) {
            int pw = this.buttonWidth("Pick");
            curX -= pw;
            pickBtn = OverlayActionButton.create(curX, btnY, pw, btnH, Component.literal("Pick"), b -> {
               this.onPickRoute.accept(r.id);
               this.onClose();
            }).setTone(OverlayActionButton.ButtonTone.PRIMARY);
            curX -= 3;
         }
         int accW = this.buttonWidth("Accept IP");
         curX -= accW;
         OverlayActionButton accBtn = OverlayActionButton.create(curX, btnY, accW, btnH, Component.literal("Accept IP"), b -> this.acceptRoute(r.id))
            .setTone(OverlayActionButton.ButtonTone.SUCCESS);
         accBtn.active = !this.probing;

         this.rows.add(new RouteRow(r, rowY, accBtn, pickBtn));
         rowY += pitch;
      }
   }

   @Override
   public void extractRenderState(GuiGraphicsExtractor graphics, int mouseX, int mouseY, float delta) {
      int vx = UiVirtualScale.init_I_D(mouseX);
      int vy = UiVirtualScale.init_I_D(mouseY);
      UiVirtualScale.init_V_GuiGraphicsExtract(graphics);
      try {
         UiPrimitives.init(graphics, UiRect.init(0, 0, this.virtualWidth(), this.virtualHeight()), GuiColorPalette.init);
         this.drawCard(graphics, this.panelX(), this.panelY(), this.panelWidth(), this.headerH(), GuiColorPalette.load);
         this.drawCard(graphics, this.panelX(), this.listCardY(), this.panelWidth(), this.listCardH(), GuiColorPalette.read);

         int hy = this.topRowY() + Math.max(0, (this.controlHeight() - 9) / 2);
         int titleX = this.inputX() + this.buttonWidth("Back") + 6;
         this.drawText(graphics, "Routes & Concurrent Proxy Prober", titleX, hy, GuiColorPalette.flush, 240);
         this.drawText(graphics, this.status, this.inputX(), this.listCardY() + 5, this.statusColor, this.inputWidth());

         UiClipStack.getInstance().push(graphics, UiRect.init(this.rowLeft(), this.listTop(), this.rowWidth(), this.listViewportH()));
         try {
            for (RouteRow row : this.rows) {
               ProbedRoute r = row.route;
               int fill = r.ok ? ThemePaletteManager.recolor(858052714, ThemePaletteManager.ColorRole.SUCCESS) : 403771667;
               UiPrimitives.load(graphics, UiRect.init(this.rowLeft(), row.y, this.rowWidth(), this.rowHeight()), 4, fill);
               int ty = row.y + Math.max(0, (this.rowHeight() - 9) / 2);
               String lat = r.latencyMs >= 0 ? r.latencyMs + "ms" : "";
               String eg = !r.egress.isEmpty() ? r.egress : (!r.problem.isEmpty() ? r.problem : "unchecked");
               String line = r.id + "  [" + r.via + "]  -> " + eg + (lat.isEmpty() ? "" : "  (" + lat + ")");
               int textMax = Math.max(30, row.acceptButton.getX() - 6 - (this.rowLeft() + 6));
               this.drawText(graphics, line, this.rowLeft() + 6, ty, r.ok ? GuiColorPalette.open : (r.problem.isEmpty() ? GuiColorPalette.flush : GuiColorPalette.poll), textMax);
               OverlayActionButton.render(graphics, this.font, row.acceptButton, vx, vy);
               if (row.pickButton != null) {
                  OverlayActionButton.render(graphics, this.font, row.pickButton, vx, vy);
               }
            }
         } finally {
            UiClipStack.getInstance().pop(graphics);
         }

         if (this.routes.isEmpty()) {
            this.drawText(graphics, "No routes configured yet. Add managed routes in the Accounts screen.", this.rowLeft() + 6, this.listTop() + 6, GuiColorPalette.close, this.rowWidth() - 12);
         }

         ScrollbarMetricsHelper.Metrics sb = this.scrollbarMetrics(this.routes.size());
         ScrollbarMetricsHelper.render(graphics, sb, sb.containsTrack(vx, vy), false);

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
         for (RouteRow row : this.rows) {
            if (OverlayActionButton.handleClick(row.acceptButton, ve.x(), ve.y(), 0)) {
               return true;
            }
            if (row.pickButton != null && OverlayActionButton.handleClick(row.pickButton, ve.x(), ve.y(), 0)) {
               return true;
            }
         }
      }
      return super.mouseClicked(ve, doubleClick);
   }

   @Override
   public boolean mouseScrolled(double x, double y, double sx, double sy) {
      double vx = UiVirtualScale.init_D_D(x);
      double vy = UiVirtualScale.init_D_D(y);
      if (vx >= this.panelX() && vx < this.panelX() + this.panelWidth() && vy >= this.listTop() && vy < this.listBottom()) {
         int max = this.maxScroll(this.routes.size());
         if (max > 0) {
            this.scrollOffset = Math.max(0, Math.min(max, this.scrollOffset - (int)Math.signum(sy) * this.rowPitch()));
            this.rebuildLayout();
            return true;
         }
      }
      return super.mouseScrolled(vx, vy, sx, sy);
   }

   private int panelWidth() {
      return Math.min(MAX_PANEL_WIDTH, Math.max(260, this.virtualWidth() - 16));
   }

   private int panelX() {
      return Math.max(4, (this.virtualWidth() - this.panelWidth()) / 2);
   }

   private int panelY() {
      return 8;
   }

   private int inputX() {
      return this.panelX() + 6;
   }

   private int inputWidth() {
      return this.panelWidth() - 12;
   }

   private int controlHeight() {
      return UiDensityMetrics.scaledHeight(16);
   }

   private int topRowY() {
      return this.panelY() + 5;
   }

   private int headerH() {
      return this.controlHeight() + 10;
   }

   private int listCardY() {
      return this.panelY() + this.headerH() + 5;
   }

   private int listCardH() {
      return Math.max(100, this.virtualHeight() - 8 - this.listCardY());
   }

   private int listTop() {
      return this.listCardY() + 20;
   }

   private int listBottom() {
      return this.listCardY() + this.listCardH() - 5;
   }

   private int listViewportH() {
      return Math.max(this.rowHeight(), this.listBottom() - this.listTop());
   }

   private int rowHeight() {
      return Math.max(20, this.controlHeight() + 4);
   }

   private int rowPitch() {
      return this.rowHeight() + 2;
   }

   private int rowLeft() {
      return this.panelX() + 6;
   }

   private int rowRight() {
      return this.panelX() + this.panelWidth() - 14;
   }

   private int rowWidth() {
      return Math.max(1, this.rowRight() - this.rowLeft());
   }

   private int maxScroll(int count) {
      return Math.max(0, count * this.rowPitch() - 2 - this.listViewportH());
   }

   private ScrollbarMetricsHelper.Metrics scrollbarMetrics(int count) {
      return ScrollbarMetricsHelper.compute(
         Math.max(0, count * this.rowPitch() - 2),
         this.listViewportH(),
         this.panelX() + this.panelWidth() - 10,
         this.listTop(),
         6,
         this.listViewportH(),
         this.scrollOffset
      );
   }

   private int buttonWidth(String label) {
      return UiDensityMetrics.buttonWidthForText(UiTextStyleHelper.init(this.font, label, THEME.init_Identifier_l(UiTextStyleRole.read), 0));
   }

   private void drawText(GuiGraphicsExtractor g, String text, int x, int y, int color, int maxW) {
      UiTextStyleHelper.init(g, this.font, text == null ? "" : text, THEME.init_Identifier_l(UiTextStyleRole.read), color, x, y, Math.max(1, maxW), false);
   }

   private static List<ProbedRoute> parseRoutes(JsonObject res) {
      List<ProbedRoute> out = new ArrayList<>();
      if (res == null || !res.has("routes") || !res.get("routes").isJsonArray()) {
         return out;
      }
      JsonArray arr = res.getAsJsonArray("routes");
      for (JsonElement el : arr) {
         if (!el.isJsonObject()) {
            continue;
         }
         JsonObject o = el.getAsJsonObject();
         out.add(new ProbedRoute(
            str(o, "id"),
            str(o, "via"),
            o.has("ok") && o.get("ok").isJsonPrimitive() && o.get("ok").getAsBoolean(),
            o.has("latency_ms") && o.get("latency_ms").isJsonPrimitive() ? o.get("latency_ms").getAsLong() : -1L,
            str(o, "egress"),
            str(o, "pinned"),
            str(o, "problem")
         ));
      }
      return out;
   }

   private static String str(JsonObject obj, String key) {
      if (obj == null || !obj.has(key)) {
         return "";
      }
      JsonElement el = obj.get(key);
      return el != null && el.isJsonPrimitive() ? el.getAsString() : "";
   }

   private record ProbedRoute(String id, String via, boolean ok, long latencyMs, String egress, String pinned, String problem) {
   }

   private record RouteRow(ProbedRoute route, int y, OverlayActionButton acceptButton, OverlayActionButton pickButton) {
   }
}
