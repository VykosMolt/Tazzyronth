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
import java.util.Set;
import java.util.concurrent.CompletableFuture;
import net.minecraft.client.gui.GuiGraphicsExtractor;
import net.minecraft.client.gui.components.EditBox;
import net.minecraft.client.gui.screens.Screen;
import net.minecraft.client.input.KeyEvent;
import net.minecraft.client.input.MouseButtonEvent;
import net.minecraft.network.chat.Component;
import net.minecraft.util.Util;

/**
 * Per-profile 6 Quick Action Burst editor & instant executor.
 * Steps use semicolon-separated mini syntax (e.g. {@code hotbar 0; use_held; wait 250; swing; command /spawn}).
 */
public class MultiQuickActionScreen extends MultiScaledScreen {
   private static final UiPanelRenderer THEME = new UiPanelRenderer();
   private static final int MAX_PANEL_WIDTH = 580;
   private static final int MAX_SLOTS = 6;
   private static final String[] TARGETS = {"selected", "all", "focused"};
   private static final Set<String> VALID_STEP_KINDS = Set.of(
      "wait", "chat", "command", "hotbar", "swing", "use_held",
      "drop_one", "drop_stack", "swap_offhand", "sneak", "jump",
      "look", "close_gui", "close_gui_silent"
   );

   private final Screen parent;
   private final String profileId;
   private final String profileName;
   private final List<String> selectedBots;
   private final String focusedBotId;
   private final List<OverlayActionButton> buttons = new ArrayList<>();
   private final List<QuickSlot> slots = new ArrayList<>();

   private int selectedIdx;
   private EditBox labelField;
   private EditBox stepsField;

   private volatile boolean closed;
   private boolean loadedOnce;
   private volatile boolean busy;
   private volatile String status = "Loading quick actions...";
   private volatile int statusColor = GuiColorPalette.close;

   public MultiQuickActionScreen(Screen parent, String profileId, String profileName, List<String> selectedBots) {
      this(parent, profileId, profileName, selectedBots, "");
   }

   public MultiQuickActionScreen(Screen parent, String profileId, String profileName, List<String> selectedBots, String focusedBotId) {
      super(Component.literal("Quick Actions"));
      this.parent = parent;
      this.profileId = profileId == null ? "" : profileId;
      this.profileName = profileName == null || profileName.isBlank() ? "Profile" : profileName;
      this.selectedBots = selectedBots == null ? List.of() : List.copyOf(selectedBots);
      this.focusedBotId = focusedBotId == null ? "" : focusedBotId.trim();
      for (int i = 0; i < MAX_SLOTS; i++) {
         this.slots.add(new QuickSlot(i, "Quick " + (i + 1), "selected", ""));
      }
   }

   @Override
   protected void init() {
      this.closed = false;
      String prevLabel = this.labelField != null ? this.labelField.getValue() : null;
      String prevSteps = this.stepsField != null ? this.stepsField.getValue() : null;
      this.labelField = this.createField("Button Label (e.g. Spawn Burst)");
      this.stepsField = this.createField("Steps (; separated, escape \\;; e.g. hotbar 0; use_held; wait 200; command /spawn)");
      this.stepsField.setMaxLength(1024);
      if (prevLabel != null && prevSteps != null) {
         this.labelField.setValue(prevLabel);
         this.stepsField.setValue(prevSteps);
      } else {
         this.loadSlotIntoFields();
      }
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
      b.setMaxLength(256);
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
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.busy = false;
                  if (prof != null && prof.has("quick_actions") && prof.get("quick_actions").isJsonArray()) {
                     JsonArray arr = prof.getAsJsonArray("quick_actions");
                     for (int i = 0; i < Math.min(MAX_SLOTS, arr.size()); i++) {
                        if (arr.get(i).isJsonObject()) {
                           JsonObject o = arr.get(i).getAsJsonObject();
                           QuickSlot qs = this.slots.get(i);
                           qs.label = strDef(o, "label", "Quick " + (i + 1));
                           qs.target = strDef(o, "target", "selected");
                           qs.stepsExpr = formatStepsExpr(o.has("steps") && o.get("steps").isJsonArray() ? o.getAsJsonArray("steps") : new JsonArray());
                        }
                     }
                     this.loadSlotIntoFields();
                     this.status = "Loaded 6 quick action slots";
                     this.statusColor = GuiColorPalette.close;
                  } else {
                     this.status = "Ready (default slots)";
                     this.statusColor = GuiColorPalette.close;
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

   private void flushSlotFields() {
      if (this.labelField == null) {
         return;
      }
      QuickSlot s = this.slots.get(this.selectedIdx);
      s.label = this.labelField.getValue().trim();
      s.stepsExpr = this.stepsField.getValue().trim();
   }

   private void loadSlotIntoFields() {
      if (this.labelField == null) {
         return;
      }
      QuickSlot s = this.slots.get(this.selectedIdx);
      this.labelField.setValue(s.label);
      this.stepsField.setValue(s.stepsExpr);
   }

   private void saveAsync() {
      this.flushSlotFields();
      JsonArray arr = new JsonArray();
      try {
         for (int i = 0; i < MAX_SLOTS; i++) {
            QuickSlot s = this.slots.get(i);
            JsonObject o = new JsonObject();
            o.addProperty("id", i);
            o.addProperty("label", s.label.isEmpty() ? "Quick " + (i + 1) : s.label);
            o.addProperty("target", s.target);
            o.add("steps", parseStepsExpr(s.stepsExpr));
            arr.add(o);
         }
      } catch (IllegalArgumentException e) {
         this.status = e.getMessage();
         this.statusColor = GuiColorPalette.poll;
         this.toast(this.status, GuiColorPalette.poll);
         return;
      }
      this.busy = true;
      this.status = "Saving quick actions...";
      this.statusColor = -7429889;
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            mgr.profileUpdatePolicy(this.profileId, null, null, null, null, arr, null);
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.busy = false;
                  this.status = "Saved quick actions for " + this.profileName;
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

   private void runCurrentSlot() {
      this.flushSlotFields();
      QuickSlot s = this.slots.get(this.selectedIdx);
      JsonArray steps;
      try {
         steps = parseStepsExpr(s.stepsExpr);
      } catch (IllegalArgumentException e) {
         this.status = e.getMessage();
         this.statusColor = GuiColorPalette.poll;
         this.toast(this.status, GuiColorPalette.poll);
         return;
      }
      if (steps.isEmpty()) {
         this.status = "Current slot has no steps";
         this.statusColor = GuiColorPalette.poll;
         return;
      }
      boolean runAll = "all".equals(s.target);
      List<String> targets;
      if (runAll) {
         targets = List.of();
      } else if ("focused".equals(s.target)) {
         if (this.focusedBotId.isEmpty()) {
            this.status = "No focused bot — open Quick Actions from Console or set Target: all";
            this.statusColor = GuiColorPalette.poll;
            this.toast(this.status, GuiColorPalette.poll);
            return;
         }
         targets = List.of(this.focusedBotId);
      } else {
         if (this.selectedBots.isEmpty()) {
            this.status = "No bots selected — select bots in Console or set Target: all";
            this.statusColor = GuiColorPalette.poll;
            this.toast(this.status, GuiColorPalette.poll);
            return;
         }
         targets = this.selectedBots;
      }
      this.busy = true;
      this.status = "Running " + s.label + "...";
      this.statusColor = -7429889;
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            JsonObject res = mgr.multiQuickAction(null, null, steps, targets, runAll);
            int ok = 0;
            int total = 0;
            if (res != null && res.has("results") && res.get("results").isJsonArray()) {
               for (JsonElement el : res.getAsJsonArray("results")) {
                  total++;
                  if (el.isJsonObject()) {
                     JsonObject ro = el.getAsJsonObject();
                     if (ro.has("ok") && ro.get("ok").isJsonPrimitive() && ro.get("ok").getAsBoolean()) {
                        ok++;
                     }
                  }
               }
            }
            final int fOk = ok;
            final int fTot = total;
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.busy = false;
                  this.status = "Quick action ran: " + fOk + "/" + fTot + " bots succeeded";
                  this.statusColor = fOk == fTot ? GuiColorPalette.open : GuiColorPalette.poll;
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

   public static JsonArray parseStepsExpr(String expr) {
      JsonArray arr = new JsonArray();
      if (expr == null || expr.isBlank()) {
         return arr;
      }
      for (String raw : splitUnescapedSemicolons(expr)) {
         String line = raw.trim();
         if (line.isEmpty()) {
            continue;
         }
         int sp = line.indexOf(' ');
         String kind = (sp < 0 ? line : line.substring(0, sp)).trim().toLowerCase();
         if (!VALID_STEP_KINDS.contains(kind)) {
            throw new IllegalArgumentException("Unknown quick action step kind: '" + kind + "'");
         }
         String rest = sp < 0 ? "" : line.substring(sp + 1).trim();
         JsonObject step = new JsonObject();
         step.addProperty("kind", kind);
         if ("hotbar".equals(kind) || "wait".equals(kind)) {
            step.addProperty("arg", "");
            long val;
            try {
               val = Long.parseLong(rest);
            } catch (NumberFormatException e) {
               throw new IllegalArgumentException("Step '" + kind + "' requires an integer value, got '" + rest + "'");
            }
            step.addProperty("value", val);
         } else {
            step.addProperty("arg", rest);
            step.addProperty("value", 0);
         }
         arr.add(step);
      }
      return arr;
   }

   private static List<String> splitUnescapedSemicolons(String expr) {
      List<String> parts = new ArrayList<>();
      StringBuilder cur = new StringBuilder();
      boolean escaped = false;
      for (int i = 0; i < expr.length(); i++) {
         char ch = expr.charAt(i);
         if (escaped) {
            if (ch == ';' || ch == '\\') {
               cur.append(ch);
            } else {
               cur.append('\\').append(ch);
            }
            escaped = false;
         } else if (ch == '\\') {
            escaped = true;
         } else if (ch == ';') {
            parts.add(cur.toString());
            cur.setLength(0);
         } else {
            cur.append(ch);
         }
      }
      if (escaped) {
         cur.append('\\');
      }
      parts.add(cur.toString());
      return parts;
   }

   public static String formatStepsExpr(JsonArray steps) {
      if (steps == null || steps.isEmpty()) {
         return "";
      }
      StringBuilder sb = new StringBuilder();
      for (JsonElement el : steps) {
         if (!el.isJsonObject()) {
            continue;
         }
         JsonObject o = el.getAsJsonObject();
         String kind = str(o, "kind");
         String arg = str(o, "arg");
         long val = o.has("value") && o.get("value").isJsonPrimitive() ? o.get("value").getAsLong() : 0L;
         if (!sb.isEmpty()) {
            sb.append("; ");
         }
         sb.append(kind);
         if ("hotbar".equals(kind) || "wait".equals(kind)) {
            sb.append(' ').append(val);
         } else if (!arg.isEmpty()) {
            sb.append(' ').append(arg.replace("\\", "\\\\").replace(";", "\\;"));
         }
      }
      return sb.toString();
   }

   private void rebuildLayout() {
      this.buttons.clear();
      if (this.labelField == null) {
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
      int saveW = this.buttonWidth("Save All");
      int runW = this.buttonWidth("Run Slot");
      OverlayActionButton saveBtn = OverlayActionButton.create(ix + iw - saveW, py + 6, saveW, ctl, Component.literal("Save All"), b -> this.saveAsync()).setTone(OverlayActionButton.ButtonTone.PRIMARY);
      saveBtn.active = !this.busy;
      this.buttons.add(saveBtn);
      OverlayActionButton runBtn = OverlayActionButton.create(ix + iw - saveW - gap - runW, py + 6, runW, ctl, Component.literal("Run Slot"), b -> this.runCurrentSlot()).setTone(OverlayActionButton.ButtonTone.SUCCESS);
      runBtn.active = !this.busy;
      this.buttons.add(runBtn);

      int y = py + ctl + 28;
      int slotW = (iw - gap * (MAX_SLOTS - 1)) / MAX_SLOTS;
      for (int i = 0; i < MAX_SLOTS; i++) {
         final int idx = i;
         QuickSlot s = this.slots.get(i);
         int sx = ix + i * (slotW + gap);
         int sw = i == MAX_SLOTS - 1 ? ix + iw - sx : slotW;
         String lbl = (i + 1) + ": " + (s.label.isEmpty() ? "Slot" : s.label);
         this.buttons.add(OverlayActionButton.create(sx, y, sw, ctl, Component.literal(lbl), b -> {
            this.flushSlotFields();
            this.selectedIdx = idx;
            this.loadSlotIntoFields();
            this.rebuildLayout();
         }).setTone(i == this.selectedIdx ? OverlayActionButton.ButtonTone.PRIMARY : OverlayActionButton.ButtonTone.SECONDARY));
      }
      y += ctl + gap + 6;

      QuickSlot cur = this.slots.get(this.selectedIdx);
      int tgtW = 120;
      this.labelField.setX(ix);
      this.labelField.setY(y);
      this.labelField.setSize(iw - tgtW - gap, ctl);
      this.buttons.add(OverlayActionButton.create(ix + iw - tgtW, y, tgtW, ctl, Component.literal("Target: " + cur.target), b -> {
         int next = 0;
         for (int i = 0; i < TARGETS.length; i++) {
            if (TARGETS[i].equals(cur.target)) {
               next = (i + 1) % TARGETS.length;
               break;
            }
         }
         cur.target = TARGETS[next];
         this.rebuildLayout();
      }).setTone(OverlayActionButton.ButtonTone.SECONDARY));
      y += ctl + gap + 12;

      this.stepsField.setX(ix);
      this.stepsField.setY(y);
      this.stepsField.setSize(iw, ctl);
      y += ctl + gap + 8;

      // Preset helper buttons
      String[] presets = {"+ command /spawn", "+ hotbar 0", "+ use_held", "+ swing", "+ drop_stack", "+ sneak on", "+ wait 250", "+ close_gui_silent"};
      int curX = ix;
      for (String p : presets) {
         String stepTok = p.substring(2);
         int bw = this.buttonWidth(p);
         if (curX + bw > ix + iw) {
            curX = ix;
            y += ctl + 3;
         }
         this.buttons.add(OverlayActionButton.create(curX, y, bw, ctl, Component.literal(p), b -> {
            String curText = this.stepsField.getValue().trim();
            this.stepsField.setValue(curText.isEmpty() ? stepTok : curText + "; " + stepTok);
         }).setTone(OverlayActionButton.ButtonTone.SECONDARY));
         curX += bw + 3;
      }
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
         int ph = Math.max(210, this.virtualHeight() - 16);
         int ctl = this.controlHeight();

         UiPrimitives.init(g, UiRect.init(0, 0, this.virtualWidth(), this.virtualHeight()), GuiColorPalette.init);
         this.drawCard(g, px, py, pw, ph, GuiColorPalette.read);

         this.drawText(g, "Quick Action Bursts — " + this.profileName, px + 60, py + 10, GuiColorPalette.flush, pw - 220);
         this.drawText(g, this.status, px + 8, py + ctl + 12, this.statusColor, pw - 16);
         if (this.stepsField != null) {
            this.drawText(g, "Steps (; sep: chat, command, hotbar 0..8, swing, use_held, drop_one, drop_stack, swap_offhand, sneak on|off, jump, look y,p, close_gui, close_gui_silent, wait ms):", px + 8, this.stepsField.getY() - 10, -7429889, pw - 16);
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
      return Math.min(MAX_PANEL_WIDTH, Math.max(340, this.virtualWidth() - 16));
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

   private static String str(JsonObject o, String key) {
      return o != null && o.has(key) && o.get(key).isJsonPrimitive() ? o.get(key).getAsString() : "";
   }

   private static String strDef(JsonObject o, String key, String def) {
      String s = str(o, key);
      return s.isEmpty() ? def : s;
   }

   private static final class QuickSlot {
      final int id;
      String label;
      String target;
      String stepsExpr;

      QuickSlot(int id, String label, String target, String stepsExpr) {
         this.id = id;
         this.label = label;
         this.target = target;
         this.stepsExpr = stepsExpr;
      }
   }
}
