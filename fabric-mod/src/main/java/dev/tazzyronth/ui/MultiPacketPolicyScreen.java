package dev.tazzyronth.ui;

import dev.tazzyronth.ui.toolkit.compat.Compat263;
import dev.tazzyronth.ui.toolkit.core.UiRect;
import dev.tazzyronth.ui.toolkit.core.UiPrimitives;
import dev.tazzyronth.ui.toolkit.core.UiPanelRenderer;
import dev.tazzyronth.ui.toolkit.core.UiTextStyleHelper;
import dev.tazzyronth.ui.toolkit.core.UiTextStyleRole;
import dev.tazzyronth.ui.toolkit.screens.GuiColorPalette;
import dev.tazzyronth.ui.toolkit.screens.MsdfEditBox;
import dev.tazzyronth.ui.toolkit.UiDensityMetrics;
import dev.tazzyronth.ui.toolkit.widgets.OverlayActionButton;
import dev.tazzyronth.ipc.MultiDaemonManager;
import dev.tazzyronth.ui.toolkit.window.ThemePaletteManager;
import dev.tazzyronth.ui.toolkit.core.UiVirtualScale;
import com.google.gson.JsonArray;
import com.google.gson.JsonElement;
import com.google.gson.JsonObject;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import net.minecraft.client.gui.GuiGraphicsExtractor;
import net.minecraft.client.gui.components.EditBox;
import net.minecraft.client.gui.screens.Screen;
import net.minecraft.client.input.KeyEvent;
import net.minecraft.client.input.MouseButtonEvent;
import net.minecraft.network.chat.Component;
import net.minecraft.util.Util;

/**
 * Per-profile Packet Policy editor (gravity, auto-position, auto-look, auto-swing,
 * C2S blocked list with protocol-critical guard, S2C telemetry ignore list) + live packet stats.
 */
public class MultiPacketPolicyScreen extends MultiScaledScreen {
   private static final UiPanelRenderer THEME = new UiPanelRenderer();
   private static final int MAX_PANEL_WIDTH = 560;

   private final Screen parent;
   private final String profileId;
   private final String profileName;
   private final List<OverlayActionButton> buttons = new ArrayList<>();

   private boolean gravity = true;
   private boolean autoPosition = true;
   private boolean autoLook = true;
   private boolean autoSwing;
   private boolean mapCaptureEnabled = true;

   private EditBox swingTicksField;
   private EditBox c2sBlockedField;
   private EditBox s2cIgnoredField;

   private final List<String> liveStatLines = new ArrayList<>();
   private volatile boolean closed;
   private boolean loadedOnce;
   private volatile boolean busy;
   private volatile String status = "Loading packet policy...";
   private volatile int statusColor = GuiColorPalette.close;

   public MultiPacketPolicyScreen(Screen parent, String profileId, String profileName) {
      super(Component.literal("Packet Policy"));
      this.parent = parent;
      this.profileId = profileId == null ? "" : profileId;
      this.profileName = profileName == null || profileName.isBlank() ? "Profile" : profileName;
   }

   @Override
   protected void init() {
      this.closed = false;
      String prevSwing = this.swingTicksField != null ? this.swingTicksField.getValue() : null;
      String prevC2s = this.c2sBlockedField != null ? this.c2sBlockedField.getValue() : null;
      String prevS2c = this.s2cIgnoredField != null ? this.s2cIgnoredField.getValue() : null;

      this.swingTicksField = this.createField("Auto-swing interval ticks (20)");
      this.c2sBlockedField = this.createField("C2S blocked (comma sep, e.g. swing, move_player_rot)");
      this.s2cIgnoredField = this.createField("S2C telemetry ignore (e.g. particles, sound)");
      this.swingTicksField.setValue(prevSwing != null ? prevSwing : "20");
      this.c2sBlockedField.setValue(prevC2s != null ? prevC2s : "");
      this.s2cIgnoredField.setValue(prevS2c != null ? prevS2c : "");
      this.rebuildLayout();
      if (!this.loadedOnce) {
         this.loadedOnce = true;
         this.loadAsync();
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

   private EditBox createField(String hint) {
      EditBox b = new MsdfEditBox(this.font, 0, 0, 80, this.controlHeight(), Component.literal(hint));
      b.setHint(Component.literal(hint));
      b.setMaxLength(512);
      this.addRenderableWidget(b);
      return b;
   }

   private void loadAsync() {
      this.busy = true;
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            JsonObject list = mgr.profileList();
            JsonObject st = mgr.multiPolicyStatus();
            JsonObject found = null;
            if (list.has("profiles") && list.get("profiles").isJsonArray()) {
               for (JsonElement el : list.getAsJsonArray("profiles")) {
                  if (el.isJsonObject() && this.profileId.equals(str(el.getAsJsonObject(), "id"))) {
                     found = el.getAsJsonObject();
                     break;
                  }
               }
            }
            final JsonObject prof = found;
            List<String> stats = new ArrayList<>();
            if (st != null && st.has("packet_stats") && st.get("packet_stats").isJsonObject()) {
               for (Map.Entry<String, JsonElement> e : st.getAsJsonObject("packet_stats").entrySet()) {
                  if (e.getValue().isJsonObject()) {
                     JsonObject o = e.getValue().getAsJsonObject();
                     stats.add(e.getKey() + ": C2S=" + lon(o, "c2s_sent", 0)
                        + " (pol=" + lon(o, "c2s_policy_blocked", 0) + ") | S2C=" + lon(o, "s2c_received", 0)
                        + " (ign=" + lon(o, "s2c_ignored", 0) + ")");
                  }
               }
            }
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.busy = false;
                  this.liveStatLines.clear();
                  this.liveStatLines.addAll(stats);
                  if (prof != null) {
                     this.mapCaptureEnabled = bool(prof, "captcha_enabled", true);
                     JsonObject pp = prof.has("packet_policy") && prof.get("packet_policy").isJsonObject()
                        ? prof.getAsJsonObject("packet_policy") : new JsonObject();
                     this.gravity = bool(pp, "gravity", true);
                     this.autoPosition = bool(pp, "auto_position", true);
                     this.autoLook = bool(pp, "auto_look", true);
                     this.autoSwing = bool(pp, "auto_swing", false);
                     this.swingTicksField.setValue(Long.toString(lon(pp, "auto_swing_interval_ticks", 20L)));
                     this.c2sBlockedField.setValue(joinArray(pp, "c2s_blocked"));
                     this.s2cIgnoredField.setValue(joinArray(pp, "s2c_ignored"));
                     this.status = "Loaded packet policy for " + this.profileName;
                     this.statusColor = GuiColorPalette.close;
                  } else {
                     this.status = "Profile not found";
                     this.statusColor = GuiColorPalette.poll;
                  }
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
                  this.busy = false;
                  this.status = err;
                  this.statusColor = GuiColorPalette.poll;
                  this.rebuildLayout();
               });
            }
         }
      }, Util.ioPool());
   }

   private void saveAsync() {
      JsonObject pp = new JsonObject();
      pp.addProperty("gravity", this.gravity);
      pp.addProperty("auto_position", this.autoPosition);
      pp.addProperty("auto_look", this.autoLook);
      pp.addProperty("auto_swing", this.autoSwing);
      pp.addProperty("auto_swing_interval_ticks", Math.max(5L, Math.min(1200L, parseLong(this.swingTicksField.getValue(), 20L))));
      pp.add("c2s_blocked", splitCsv(this.c2sBlockedField.getValue()));
      pp.add("s2c_ignored", splitCsv(this.s2cIgnoredField.getValue()));

      this.busy = true;
      this.status = "Saving packet policy...";
      this.statusColor = -7429889;
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            JsonObject res = mgr.profileUpdatePolicy(this.profileId, null, null, null, pp, null, this.mapCaptureEnabled);
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.busy = false;
                  if (res != null && res.has("packet_policy") && res.get("packet_policy").isJsonObject()) {
                     this.c2sBlockedField.setValue(joinArray(res.getAsJsonObject("packet_policy"), "c2s_blocked"));
                  }
                  this.status = "Saved packet policy (protocol-critical packets always allowed)";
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
                  this.busy = false;
                  this.status = err;
                  this.statusColor = GuiColorPalette.poll;
                  this.rebuildLayout();
               });
            }
         }
      }, Util.ioPool());
   }

   private void rebuildLayout() {
      this.buttons.clear();
      if (this.swingTicksField == null) {
         return;
      }
      int ctl = this.controlHeight();
      int gap = 4;
      int px = this.panelX();
      int py = this.panelY();
      int pw = this.panelWidth();
      int ix = px + 8;
      int iw = pw - 16;

      this.buttons.add(OverlayActionButton.create(ix, py + 6, this.buttonWidth("Back"), ctl, Component.literal("Back"), b -> this.onClose()).setTone(OverlayActionButton.ButtonTone.SECONDARY));
      int saveW = this.buttonWidth("Save Policy");
      int refW = this.buttonWidth("Refresh");
      OverlayActionButton saveBtn = OverlayActionButton.create(ix + iw - saveW, py + 6, saveW, ctl, Component.literal("Save Policy"), b -> this.saveAsync()).setTone(OverlayActionButton.ButtonTone.PRIMARY);
      saveBtn.active = !this.busy;
      this.buttons.add(saveBtn);
      this.buttons.add(OverlayActionButton.create(ix + iw - saveW - gap - refW, py + 6, refW, ctl, Component.literal("Refresh"), b -> this.loadAsync()).setTone(OverlayActionButton.ButtonTone.SECONDARY));

      int y = py + ctl + 28;
      int half = (iw - gap) / 2;
      this.buttons.add(OverlayActionButton.create(ix, y, half, ctl, Component.literal("Gravity: " + (this.gravity ? "ON" : "OFF")), b -> {
         this.gravity = !this.gravity;
         this.rebuildLayout();
      }).setTone(this.gravity ? OverlayActionButton.ButtonTone.SUCCESS : OverlayActionButton.ButtonTone.SECONDARY));
      this.buttons.add(OverlayActionButton.create(ix + half + gap, y, iw - half - gap, ctl, Component.literal("Auto-Position: " + (this.autoPosition ? "ON" : "OFF")), b -> {
         this.autoPosition = !this.autoPosition;
         this.rebuildLayout();
      }).setTone(this.autoPosition ? OverlayActionButton.ButtonTone.SUCCESS : OverlayActionButton.ButtonTone.SECONDARY));
      y += ctl + gap;

      this.buttons.add(OverlayActionButton.create(ix, y, half, ctl, Component.literal("Auto-Look: " + (this.autoLook ? "ON" : "OFF")), b -> {
         this.autoLook = !this.autoLook;
         this.rebuildLayout();
      }).setTone(this.autoLook ? OverlayActionButton.ButtonTone.SUCCESS : OverlayActionButton.ButtonTone.SECONDARY));
      this.buttons.add(OverlayActionButton.create(ix + half + gap, y, iw - half - gap, ctl, Component.literal("Auto-Swing: " + (this.autoSwing ? "ON" : "OFF")), b -> {
         this.autoSwing = !this.autoSwing;
         this.rebuildLayout();
      }).setTone(this.autoSwing ? OverlayActionButton.ButtonTone.SUCCESS : OverlayActionButton.ButtonTone.SECONDARY));
      y += ctl + gap;

      int tickW = 140;
      this.swingTicksField.setX(ix);
      this.swingTicksField.setY(y);
      this.swingTicksField.setSize(tickW, ctl);
      this.buttons.add(OverlayActionButton.create(ix + tickW + gap, y, iw - tickW - gap, ctl, Component.literal("Live Map Capture: " + (this.mapCaptureEnabled ? "ON" : "OFF")), b -> {
         this.mapCaptureEnabled = !this.mapCaptureEnabled;
         this.rebuildLayout();
      }).setTone(this.mapCaptureEnabled ? OverlayActionButton.ButtonTone.SUCCESS : OverlayActionButton.ButtonTone.SECONDARY));
      y += ctl + gap + 12;

      this.c2sBlockedField.setX(ix);
      this.c2sBlockedField.setY(y);
      this.c2sBlockedField.setSize(iw, ctl);
      y += ctl + gap + 12;

      this.s2cIgnoredField.setX(ix);
      this.s2cIgnoredField.setY(y);
      this.s2cIgnoredField.setSize(iw, ctl);
   }

   @Override
   public void extractRenderState(GuiGraphicsExtractor g, int mouseX, int mouseY, float delta) {
      int vx = UiVirtualScale.init_I_D(mouseX);
      int vy = UiVirtualScale.init_I_D(mouseY);
      UiVirtualScale.init_V_GuiGraphicsExtract(g);
      try {
         int px = this.panelX();
         int py = this.panelY();
         int pw = this.panelWidth();
         int ph = Math.max(220, this.virtualHeight() - 16);
         int ctl = this.controlHeight();

         UiPrimitives.init(g, UiRect.init(0, 0, this.virtualWidth(), this.virtualHeight()), GuiColorPalette.init);
         this.drawCard(g, px, py, pw, ph, GuiColorPalette.read);

         this.drawText(g, "Packet Policy — " + this.profileName, px + 60, py + 10, GuiColorPalette.flush, pw - 220);
         this.drawText(g, this.status, px + 8, py + ctl + 12, this.statusColor, pw - 16);

         int c2sLabelY = this.c2sBlockedField != null ? this.c2sBlockedField.getY() - 10 : py + 100;
         int s2cLabelY = this.s2cIgnoredField != null ? this.s2cIgnoredField.getY() - 10 : py + 130;
         this.drawText(g, "C2S Policy Blocklist (protocol-critical keep_alive/teleport/pong always allowed):", px + 8, c2sLabelY, -7429889, pw - 16);
         this.drawText(g, "S2C Telemetry Ignore List:", px + 8, s2cLabelY, -7429889, pw - 16);

         int sy = (this.s2cIgnoredField != null ? this.s2cIgnoredField.getY() + ctl + 10 : py + 165);
         this.drawText(g, "Live Bot Packet Counters:", px + 8, sy, -7429889, pw - 16);
         sy += 12;
         if (this.liveStatLines.isEmpty()) {
            this.drawText(g, "No active bot telemetry yet.", px + 8, sy, -9208941, pw - 16);
         } else {
            for (int i = 0; i < this.liveStatLines.size() && sy + 11 < py + ph - 6; i++) {
               this.drawText(g, this.liveStatLines.get(i), px + 8, sy, GuiColorPalette.flush, pw - 16);
               sy += 11;
            }
         }

         for (OverlayActionButton b : this.buttons) {
            OverlayActionButton.render(g, this.font, b, vx, vy);
         }
         super.extractRenderState(g, vx, vy, delta);
      } finally {
         UiVirtualScale.load_V_GuiGraphicsExtract(g);
      }
   }

   @Override
   public boolean mouseClicked(MouseButtonEvent event, boolean doubled) {
      MouseButtonEvent ve = toVirtual(event);
      if (Compat263.mouseEventGlfwButton(ve) == 0) {
         for (OverlayActionButton b : this.buttons) {
            if (OverlayActionButton.handleClick(b, ve.x(), ve.y(), 0)) {
               return true;
            }
         }
      }
      return super.mouseClicked(ve, doubled);
   }

   @Override
   public boolean keyPressed(KeyEvent event) {
      if (Compat263.keyEventGlfwKey(event) == 256) {
         this.onClose();
         return true;
      }
      return super.keyPressed(event);
   }

   private int controlHeight() {
      return UiDensityMetrics.scaledHeight(16);
   }

   private int panelWidth() {
      return Math.min(MAX_PANEL_WIDTH, Math.max(320, this.virtualWidth() - 16));
   }

   private int panelX() {
      return (this.virtualWidth() - this.panelWidth()) / 2;
   }

   private int panelY() {
      return 8;
   }

   private int buttonWidth(String label) {
      return UiDensityMetrics.buttonWidthForText(UiTextStyleHelper.init(this.font, label, THEME.init_Identifier_l(UiTextStyleRole.read), 0));
   }

   private void drawText(GuiGraphicsExtractor g, String text, int x, int y, int color, int maxW) {
      UiTextStyleHelper.init(g, this.font, text == null ? "" : text, THEME.init_Identifier_l(UiTextStyleRole.read), color, x, y, Math.max(1, maxW), false);
   }

   private static String joinArray(JsonObject o, String key) {
      if (o == null || !o.has(key) || !o.get(key).isJsonArray()) {
         return "";
      }
      StringBuilder sb = new StringBuilder();
      for (JsonElement el : o.getAsJsonArray(key)) {
         if (el == null || !el.isJsonPrimitive()) {
            continue;
         }
         if (!sb.isEmpty()) {
            sb.append(", ");
         }
         sb.append(el.getAsString());
      }
      return sb.toString();
   }

   private static JsonArray splitCsv(String raw) {
      JsonArray arr = new JsonArray();
      if (raw == null) {
         return arr;
      }
      for (String tok : raw.split("[,\\s]+")) {
         String t = tok.trim();
         if (!t.isEmpty()) {
            arr.add(t);
         }
      }
      return arr;
   }

   private static String str(JsonObject o, String key) {
      return o != null && o.has(key) && o.get(key).isJsonPrimitive() ? o.get(key).getAsString() : "";
   }

   private static boolean bool(JsonObject o, String key, boolean def) {
      return o != null && o.has(key) && o.get(key).isJsonPrimitive() ? o.get(key).getAsBoolean() : def;
   }

   private static long lon(JsonObject o, String key, long def) {
      return o != null && o.has(key) && o.get(key).isJsonPrimitive() ? o.get(key).getAsLong() : def;
   }

   private static long parseLong(String s, long def) {
      try {
         return Long.parseLong(s == null ? "" : s.trim());
      } catch (NumberFormatException e) {
         return def;
      }
   }
}
