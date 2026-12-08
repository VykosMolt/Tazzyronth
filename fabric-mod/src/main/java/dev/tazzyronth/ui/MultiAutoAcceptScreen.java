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
import java.util.concurrent.CompletableFuture;
import net.minecraft.client.gui.GuiGraphicsExtractor;
import net.minecraft.client.gui.components.EditBox;
import net.minecraft.client.gui.screens.Screen;
import net.minecraft.client.input.KeyEvent;
import net.minecraft.client.input.MouseButtonEvent;
import net.minecraft.network.chat.Component;
import net.minecraft.util.Util;

/**
 * Per-profile Auto-Login / Auto-Register, Auto-Accept (TPA & Trade), and 6 Custom Chat Responders editor.
 */
public class MultiAutoAcceptScreen extends MultiScaledScreen {
   private static final UiPanelRenderer THEME = new UiPanelRenderer();
   private static final int MAX_PANEL_WIDTH = 640;
   private static final int MAX_RESPONDERS = 6;

   private final Screen parent;
   private final String profileId;
   private final String profileName;
   private final List<OverlayActionButton> buttons = new ArrayList<>();

   private boolean autoLoginEnabled;
   private boolean autoRegister;
   private boolean hasStoredPassword;
   private boolean tpaEnabled;
   private boolean tpaArmedOnly = true;
   private boolean tradeEnabled;
   private boolean tradeArmedOnly = true;
   private boolean allowFleetOnly = true;

   private boolean tpaArmedNow;
   private long tpaRemSecs;
   private boolean tradeArmedNow;
   private long tradeRemSecs;

   private int selectedResponderIdx;
   private final List<ResponderRow> responders = new ArrayList<>();

   private volatile boolean closed;
   private boolean loadedOnce;
   private volatile boolean busy;
   private volatile String status = "Loading automation policy...";
   private volatile int statusColor = GuiColorPalette.close;

   private JsonObject rawAutoAccept = new JsonObject();
   private JsonObject rawAutoLogin = new JsonObject();
   private String loadedArmSecs = "60";

   private MsdfEditBox loginPwField;
   private EditBox loginCmdField;
   private EditBox registerCmdField;
   private EditBox postLoginCmdField;
   private EditBox tpaReplyField;
   private EditBox tradeReplyField;
   private EditBox whitelistField;
   private EditBox armSecsField;

   private EditBox respNameField;
   private EditBox respPatternField;
   private EditBox respReplyField;
   private EditBox respDelayField;
   private EditBox respCooldownField;

   public MultiAutoAcceptScreen(Screen parent, String profileId, String profileName) {
      super(Component.literal("Auto-Login & Responders"));
      this.parent = parent;
      this.profileId = profileId == null ? "" : profileId;
      this.profileName = profileName == null || profileName.isBlank() ? "Profile" : profileName;
      for (int i = 0; i < MAX_RESPONDERS; i++) {
         this.responders.add(new ResponderRow("Responder " + (i + 1)));
      }
   }

   @Override
   protected void init() {
      this.closed = false;
      String prevPw = this.loginPwField != null ? this.loginPwField.getValue() : null;
      String prevLoginCmd = this.loginCmdField != null ? this.loginCmdField.getValue() : null;
      String prevRegCmd = this.registerCmdField != null ? this.registerCmdField.getValue() : null;
      String prevPostCmd = this.postLoginCmdField != null ? this.postLoginCmdField.getValue() : null;
      String prevTpaReply = this.tpaReplyField != null ? this.tpaReplyField.getValue() : null;
      String prevTradeReply = this.tradeReplyField != null ? this.tradeReplyField.getValue() : null;
      String prevWhitelist = this.whitelistField != null ? this.whitelistField.getValue() : null;
      String prevArmSecs = this.armSecsField != null ? this.armSecsField.getValue() : null;
      String prevRespName = this.respNameField != null ? this.respNameField.getValue() : null;
      String prevRespPat = this.respPatternField != null ? this.respPatternField.getValue() : null;
      String prevRespRep = this.respReplyField != null ? this.respReplyField.getValue() : null;
      String prevRespDel = this.respDelayField != null ? this.respDelayField.getValue() : null;
      String prevRespCd = this.respCooldownField != null ? this.respCooldownField.getValue() : null;

      this.loginPwField = this.createField("Profile password (masked; blank keeps saved)");
      this.loginPwField.setMasked(true);
      this.loginCmdField = this.createField("/login {password}");
      this.registerCmdField = this.createField("/register {password} {password}");
      this.postLoginCmdField = this.createField("Post-login command (optional)");
      this.tpaReplyField = this.createField("/tpaccept {name}");
      this.tradeReplyField = this.createField("/trade accept {name}");
      this.whitelistField = this.createField("Whitelist names (comma separated)");
      this.armSecsField = this.createField("Arm secs (60)");

      this.respNameField = this.createField("Responder label");
      this.respPatternField = this.createField("Match pattern (text or regex)");
      this.respReplyField = this.createField("Reply ({bot}, {name}, {line})");
      this.respDelayField = this.createField("Delay ms (500)");
      this.respCooldownField = this.createField("Cooldown ms (5000)");

      this.loginPwField.setValue(prevPw != null ? prevPw : "");
      this.loginCmdField.setValue(prevLoginCmd != null ? prevLoginCmd : "/login {password}");
      this.registerCmdField.setValue(prevRegCmd != null ? prevRegCmd : "/register {password} {password}");
      this.postLoginCmdField.setValue(prevPostCmd != null ? prevPostCmd : "");
      this.tpaReplyField.setValue(prevTpaReply != null ? prevTpaReply : "/tpaccept {name}");
      this.tradeReplyField.setValue(prevTradeReply != null ? prevTradeReply : "/trade accept {name}");
      this.whitelistField.setValue(prevWhitelist != null ? prevWhitelist : "");
      this.armSecsField.setValue(prevArmSecs != null ? prevArmSecs : "60");
      if (prevRespName != null) {
         this.respNameField.setValue(prevRespName);
         this.respPatternField.setValue(prevRespPat != null ? prevRespPat : "");
         this.respReplyField.setValue(prevRespRep != null ? prevRespRep : "");
         this.respDelayField.setValue(prevRespDel != null ? prevRespDel : "500");
         this.respCooldownField.setValue(prevRespCd != null ? prevRespCd : "5000");
      } else {
         this.loadResponderIntoFields();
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

   private MsdfEditBox createField(String hint) {
      MsdfEditBox b = new MsdfEditBox(this.font, 0, 0, 80, this.controlHeight(), Component.literal(hint));
      b.setHint(Component.literal(hint));
      b.setMaxLength(256);
      this.addRenderableWidget(b);
      return b;
   }

   private void loadAsync() {
      this.busy = true;
      this.status = "Loading profile policy...";
      this.statusColor = -7429889;
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            JsonObject list = mgr.profileList();
            JsonObject pStatus = mgr.multiPolicyStatus();
            JsonObject found = null;
            if (list.has("profiles") && list.get("profiles").isJsonArray()) {
               for (JsonElement el : list.getAsJsonArray("profiles")) {
                  if (el.isJsonObject()) {
                     JsonObject o = el.getAsJsonObject();
                     if (this.profileId.equals(str(o, "id"))) {
                        found = o;
                        break;
                     }
                  }
               }
            }
            final JsonObject profile = found;
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.busy = false;
                  this.applyPolicyStatus(pStatus);
                  if (profile != null) {
                     this.applyProfile(profile);
                     this.status = "Loaded policy for " + this.profileName;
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

   private void applyPolicyStatus(JsonObject st) {
      if (st == null) {
         return;
      }
      this.tpaArmedNow = bool(st, "tpa_armed", false);
      this.tpaRemSecs = lon(st, "tpa_remaining_secs", 0L);
      this.tradeArmedNow = bool(st, "trade_armed", false);
      this.tradeRemSecs = lon(st, "trade_remaining_secs", 0L);
   }

   private void applyProfile(JsonObject p) {
      this.autoLoginEnabled = bool(p, "auto_login_enabled", false);
      this.hasStoredPassword = bool(p, "has_auto_login_password", false);
      JsonObject aa = p.has("auto_accept") && p.get("auto_accept").isJsonObject() ? p.getAsJsonObject("auto_accept") : new JsonObject();
      this.rawAutoAccept = aa.deepCopy();
      this.tpaEnabled = bool(aa, "tpa_enabled", false);
      this.tpaArmedOnly = bool(aa, "tpa_armed_only", true);
      this.tradeEnabled = bool(aa, "trade_enabled", false);
      this.tradeArmedOnly = bool(aa, "trade_armed_only", true);
      this.allowFleetOnly = bool(aa, "allow_fleet_only", true);
      this.tpaReplyField.setValue(strDef(aa, "tpa_reply", "/tpaccept {name}"));
      this.tradeReplyField.setValue(strDef(aa, "trade_reply", "/trade accept {name}"));
      this.loadedArmSecs = Long.toString(lon(aa, "tpa_arm_secs", 60L));
      this.armSecsField.setValue(this.loadedArmSecs);

      StringBuilder wl = new StringBuilder();
      if (aa.has("whitelist") && aa.get("whitelist").isJsonArray()) {
         for (JsonElement el : aa.getAsJsonArray("whitelist")) {
            if (el == null || !el.isJsonPrimitive()) {
               continue;
            }
            if (!wl.isEmpty()) {
               wl.append(", ");
            }
            wl.append(el.getAsString());
         }
      }
      this.whitelistField.setValue(wl.toString());

      JsonObject al = aa.has("auto_login") && aa.get("auto_login").isJsonObject() ? aa.getAsJsonObject("auto_login") : new JsonObject();
      this.rawAutoLogin = al.deepCopy();
      if (bool(al, "enabled", false)) {
         this.autoLoginEnabled = true;
      }
      this.autoRegister = bool(al, "auto_register", false);
      this.loginCmdField.setValue(strDef(al, "login_command", "/login {password}"));
      this.registerCmdField.setValue(strDef(al, "register_command", "/register {password} {password}"));
      this.postLoginCmdField.setValue(strDef(al, "post_login_command", ""));

      this.responders.clear();
      if (aa.has("responders") && aa.get("responders").isJsonArray()) {
         for (JsonElement el : aa.getAsJsonArray("responders")) {
            if (el.isJsonObject() && this.responders.size() < MAX_RESPONDERS) {
               JsonObject o = el.getAsJsonObject();
               ResponderRow r = new ResponderRow(strDef(o, "name", "Responder " + (this.responders.size() + 1)));
               r.enabled = bool(o, "enabled", false);
               r.pattern = str(o, "pattern");
               r.regex = bool(o, "regex", false);
               r.ignoreCase = bool(o, "ignore_case", true);
               r.armedOnly = bool(o, "armed_only", false);
               r.reply = str(o, "reply");
               r.delayMs = lon(o, "delay_ms", 500L);
               r.cooldownMs = lon(o, "cooldown_ms", 5000L);
               this.responders.add(r);
            }
         }
      }
      while (this.responders.size() < MAX_RESPONDERS) {
         this.responders.add(new ResponderRow("Responder " + (this.responders.size() + 1)));
      }
      this.selectedResponderIdx = Math.max(0, Math.min(MAX_RESPONDERS - 1, this.selectedResponderIdx));
      this.loadResponderIntoFields();
   }

   private void flushResponderFields() {
      if (this.respNameField == null || this.selectedResponderIdx < 0 || this.selectedResponderIdx >= this.responders.size()) {
         return;
      }
      ResponderRow r = this.responders.get(this.selectedResponderIdx);
      r.name = this.respNameField.getValue().trim();
      r.pattern = this.respPatternField.getValue().trim();
      r.reply = this.respReplyField.getValue().trim();
      r.delayMs = parseLong(this.respDelayField.getValue(), 500L);
      r.cooldownMs = parseLong(this.respCooldownField.getValue(), 5000L);
   }

   private void loadResponderIntoFields() {
      if (this.respNameField == null || this.selectedResponderIdx < 0 || this.selectedResponderIdx >= this.responders.size()) {
         return;
      }
      ResponderRow r = this.responders.get(this.selectedResponderIdx);
      this.respNameField.setValue(r.name);
      this.respPatternField.setValue(r.pattern);
      this.respReplyField.setValue(r.reply);
      this.respDelayField.setValue(Long.toString(r.delayMs));
      this.respCooldownField.setValue(Long.toString(r.cooldownMs));
   }

   private void saveAsync() {
      this.flushResponderFields();
      String armRaw = this.armSecsField.getValue().trim();
      long armSecs = Math.max(5L, Math.min(3600L, parseLong(armRaw, 60L)));
      JsonObject aa = this.rawAutoAccept != null ? this.rawAutoAccept.deepCopy() : new JsonObject();
      aa.addProperty("tpa_enabled", this.tpaEnabled);
      aa.addProperty("tpa_armed_only", this.tpaArmedOnly);
      aa.addProperty("tpa_arm_secs", armSecs);
      aa.addProperty("tpa_reply", this.tpaReplyField.getValue().trim());
      aa.addProperty("trade_enabled", this.tradeEnabled);
      aa.addProperty("trade_armed_only", this.tradeArmedOnly);
      if (!aa.has("trade_arm_secs") || !armRaw.equals(this.loadedArmSecs)) {
         aa.addProperty("trade_arm_secs", armSecs);
      }
      aa.addProperty("trade_reply", this.tradeReplyField.getValue().trim());
      aa.addProperty("allow_fleet_only", this.allowFleetOnly);

      JsonArray wl = new JsonArray();
      for (String tok : this.whitelistField.getValue().split("[,\\s]+")) {
         String t = tok.trim();
         if (!t.isEmpty()) {
            wl.add(t);
         }
      }
      aa.add("whitelist", wl);

      JsonObject al = this.rawAutoLogin != null ? this.rawAutoLogin.deepCopy() : new JsonObject();
      al.addProperty("enabled", this.autoLoginEnabled);
      al.addProperty("auto_register", this.autoRegister);
      al.addProperty("login_command", this.loginCmdField.getValue().trim());
      al.addProperty("register_command", this.registerCmdField.getValue().trim());
      al.addProperty("post_login_command", this.postLoginCmdField.getValue().trim());
      aa.add("auto_login", al);

      JsonArray respArr = new JsonArray();
      for (ResponderRow r : this.responders) {
         JsonObject o = new JsonObject();
         o.addProperty("name", r.name);
         o.addProperty("enabled", r.enabled);
         o.addProperty("pattern", r.pattern);
         o.addProperty("regex", r.regex);
         o.addProperty("ignore_case", r.ignoreCase);
         o.addProperty("armed_only", r.armedOnly);
         o.addProperty("reply", r.reply);
         o.addProperty("delay_ms", r.delayMs);
         o.addProperty("cooldown_ms", r.cooldownMs);
         respArr.add(o);
      }
      aa.add("responders", respArr);
      this.rawAutoAccept = aa.deepCopy();
      this.rawAutoLogin = al.deepCopy();
      this.loadedArmSecs = Long.toString(armSecs);

      String newPw = this.loginPwField.getValue().trim();
      this.busy = true;
      this.status = "Saving policy...";
      this.statusColor = -7429889;
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            mgr.profileUpdatePolicy(this.profileId, this.autoLoginEnabled, newPw.isEmpty() ? null : newPw, aa, null, null, null);
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.busy = false;
                  if (!newPw.isEmpty()) {
                     this.hasStoredPassword = true;
                     this.loginPwField.setValue("");
                  }
                  this.status = "Saved Auto-Login & Responders for " + this.profileName;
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

   private void toggleArm(String scope, boolean arm) {
      long secs = Math.max(5L, Math.min(3600L, parseLong(this.armSecsField.getValue(), 60L)));
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            JsonObject st = mgr.multiArmAutoAccept(scope, arm, secs);
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.applyPolicyStatus(st);
                  this.status = (arm ? "Armed " : "Disarmed ") + scope + (arm ? " for " + secs + "s" : "");
                  this.statusColor = arm ? GuiColorPalette.open : GuiColorPalette.close;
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
                  this.status = err;
                  this.statusColor = GuiColorPalette.poll;
               });
            }
         }
      }, Util.ioPool());
   }

   private void rebuildLayout() {
      this.buttons.clear();
      if (this.loginPwField == null) {
         return;
      }
      int ctl = this.controlHeight();
      int gap = 3;
      int rightEdge = this.panelX() + this.panelWidth() - 6;

      int backW = this.buttonWidth("Back");
      this.buttons.add(OverlayActionButton.create(this.panelX() + 6, this.panelY() + 6, backW, ctl, Component.literal("Back"), b -> this.onClose()).setTone(OverlayActionButton.ButtonTone.SECONDARY));

      boolean anyArmed = this.tpaArmedNow || this.tradeArmedNow;
      String armLbl = anyArmed ? "Disarm All" : "Arm All";
      int saveW = this.buttonWidth("Save Policy");
      int armW = this.buttonWidth(armLbl);
      int rx = rightEdge - saveW;
      OverlayActionButton saveBtn = OverlayActionButton.create(rx, this.panelY() + 6, saveW, ctl, Component.literal("Save Policy"), b -> this.saveAsync()).setTone(OverlayActionButton.ButtonTone.PRIMARY);
      saveBtn.active = !this.busy;
      this.buttons.add(saveBtn);
      rx -= gap + armW;
      this.buttons.add(OverlayActionButton.create(rx, this.panelY() + 6, armW, ctl, Component.literal(armLbl), b -> this.toggleArm("all", !anyArmed))
         .setTone(anyArmed ? OverlayActionButton.ButtonTone.SUCCESS : OverlayActionButton.ButtonTone.SECONDARY));

      // Left column: Auto-Login + Auto-Accept TPA/Trade
      int lx = this.leftInnerX();
      int lw = this.leftInnerW();
      int ly = this.bodyTop() + 18;
      int halfW = (lw - gap) / 2;

      this.buttons.add(OverlayActionButton.create(lx, ly, halfW, ctl, Component.literal("Auto-Login: " + (this.autoLoginEnabled ? "ON" : "OFF")), b -> {
         this.autoLoginEnabled = !this.autoLoginEnabled;
         this.rebuildLayout();
      }).setTone(this.autoLoginEnabled ? OverlayActionButton.ButtonTone.SUCCESS : OverlayActionButton.ButtonTone.SECONDARY));
      this.buttons.add(OverlayActionButton.create(lx + halfW + gap, ly, lw - halfW - gap, ctl, Component.literal("Auto-Reg: " + (this.autoRegister ? "ON" : "OFF")), b -> {
         this.autoRegister = !this.autoRegister;
         this.rebuildLayout();
      }).setTone(this.autoRegister ? OverlayActionButton.ButtonTone.SUCCESS : OverlayActionButton.ButtonTone.SECONDARY));
      ly += ctl + gap;

      this.loginPwField.setX(lx);
      this.loginPwField.setY(ly);
      this.loginPwField.setSize(lw, ctl);
      ly += ctl + gap;

      this.loginCmdField.setX(lx);
      this.loginCmdField.setY(ly);
      this.loginCmdField.setSize(halfW, ctl);
      this.registerCmdField.setX(lx + halfW + gap);
      this.registerCmdField.setY(ly);
      this.registerCmdField.setSize(lw - halfW - gap, ctl);
      ly += ctl + gap;

      this.postLoginCmdField.setX(lx);
      this.postLoginCmdField.setY(ly);
      this.postLoginCmdField.setSize(lw, ctl);
      ly += ctl + gap + 12;

      // TPA & Trade toggles
      this.buttons.add(OverlayActionButton.create(lx, ly, halfW, ctl, Component.literal("TPA: " + (this.tpaEnabled ? "ON" : "OFF")), b -> {
         this.tpaEnabled = !this.tpaEnabled;
         this.rebuildLayout();
      }).setTone(this.tpaEnabled ? OverlayActionButton.ButtonTone.SUCCESS : OverlayActionButton.ButtonTone.SECONDARY));
      this.buttons.add(OverlayActionButton.create(lx + halfW + gap, ly, lw - halfW - gap, ctl, Component.literal("TPA ArmedOnly: " + (this.tpaArmedOnly ? "YES" : "NO")), b -> {
         this.tpaArmedOnly = !this.tpaArmedOnly;
         this.rebuildLayout();
      }).setTone(OverlayActionButton.ButtonTone.SECONDARY));
      ly += ctl + gap;

      this.tpaReplyField.setX(lx);
      this.tpaReplyField.setY(ly);
      this.tpaReplyField.setSize(lw, ctl);
      ly += ctl + gap;

      this.buttons.add(OverlayActionButton.create(lx, ly, halfW, ctl, Component.literal("Trade: " + (this.tradeEnabled ? "ON" : "OFF")), b -> {
         this.tradeEnabled = !this.tradeEnabled;
         this.rebuildLayout();
      }).setTone(this.tradeEnabled ? OverlayActionButton.ButtonTone.SUCCESS : OverlayActionButton.ButtonTone.SECONDARY));
      this.buttons.add(OverlayActionButton.create(lx + halfW + gap, ly, lw - halfW - gap, ctl, Component.literal("Trade ArmedOnly: " + (this.tradeArmedOnly ? "YES" : "NO")), b -> {
         this.tradeArmedOnly = !this.tradeArmedOnly;
         this.rebuildLayout();
      }).setTone(OverlayActionButton.ButtonTone.SECONDARY));
      ly += ctl + gap;

      this.tradeReplyField.setX(lx);
      this.tradeReplyField.setY(ly);
      this.tradeReplyField.setSize(lw, ctl);
      ly += ctl + gap;

      int armFieldW = 64;
      this.buttons.add(OverlayActionButton.create(lx, ly, lw - armFieldW - gap, ctl, Component.literal("Fleet Only: " + (this.allowFleetOnly ? "YES" : "NO")), b -> {
         this.allowFleetOnly = !this.allowFleetOnly;
         this.rebuildLayout();
      }).setTone(this.allowFleetOnly ? OverlayActionButton.ButtonTone.SUCCESS : OverlayActionButton.ButtonTone.SECONDARY));
      this.armSecsField.setX(lx + lw - armFieldW);
      this.armSecsField.setY(ly);
      this.armSecsField.setSize(armFieldW, ctl);
      ly += ctl + gap;

      this.whitelistField.setX(lx);
      this.whitelistField.setY(ly);
      this.whitelistField.setSize(lw, ctl);

      // Right column: 6 Custom Chat Responders
      int rx0 = this.rightInnerX();
      int rw = this.rightInnerW();
      int ry = this.bodyTop() + 18;
      int slotW = Math.max(20, (rw - gap * (MAX_RESPONDERS - 1)) / MAX_RESPONDERS);
      for (int i = 0; i < MAX_RESPONDERS; i++) {
         final int idx = i;
         ResponderRow r = this.responders.get(i);
         String lbl = (i + 1) + (r.enabled ? "*" : "");
         int sx = rx0 + i * (slotW + gap);
         int sw = i == MAX_RESPONDERS - 1 ? rx0 + rw - sx : slotW;
         this.buttons.add(OverlayActionButton.create(sx, ry, sw, ctl, Component.literal(lbl), b -> {
            this.flushResponderFields();
            this.selectedResponderIdx = idx;
            this.loadResponderIntoFields();
            this.rebuildLayout();
         }).setTone(i == this.selectedResponderIdx ? OverlayActionButton.ButtonTone.PRIMARY : (r.enabled ? OverlayActionButton.ButtonTone.SUCCESS : OverlayActionButton.ButtonTone.SECONDARY)));
      }
      ry += ctl + gap + 2;

      ResponderRow cur = this.responders.get(this.selectedResponderIdx);
      int rHalf = (rw - gap) / 2;
      this.buttons.add(OverlayActionButton.create(rx0, ry, rHalf, ctl, Component.literal("Enabled: " + (cur.enabled ? "ON" : "OFF")), b -> {
         cur.enabled = !cur.enabled;
         this.rebuildLayout();
      }).setTone(cur.enabled ? OverlayActionButton.ButtonTone.SUCCESS : OverlayActionButton.ButtonTone.SECONDARY));
      this.buttons.add(OverlayActionButton.create(rx0 + rHalf + gap, ry, rw - rHalf - gap, ctl, Component.literal("Mode: " + (cur.regex ? "Regex" : "Text")), b -> {
         cur.regex = !cur.regex;
         this.rebuildLayout();
      }).setTone(OverlayActionButton.ButtonTone.SECONDARY));
      ry += ctl + gap;

      this.buttons.add(OverlayActionButton.create(rx0, ry, rHalf, ctl, Component.literal("Ignore Case: " + (cur.ignoreCase ? "YES" : "NO")), b -> {
         cur.ignoreCase = !cur.ignoreCase;
         this.rebuildLayout();
      }).setTone(OverlayActionButton.ButtonTone.SECONDARY));
      this.buttons.add(OverlayActionButton.create(rx0 + rHalf + gap, ry, rw - rHalf - gap, ctl, Component.literal("Armed Only: " + (cur.armedOnly ? "YES" : "NO")), b -> {
         cur.armedOnly = !cur.armedOnly;
         this.rebuildLayout();
      }).setTone(OverlayActionButton.ButtonTone.SECONDARY));
      ry += ctl + gap;

      this.respNameField.setX(rx0);
      this.respNameField.setY(ry);
      this.respNameField.setSize(rw, ctl);
      ry += ctl + gap;

      this.respPatternField.setX(rx0);
      this.respPatternField.setY(ry);
      this.respPatternField.setSize(rw, ctl);
      ry += ctl + gap;

      this.respReplyField.setX(rx0);
      this.respReplyField.setY(ry);
      this.respReplyField.setSize(rw, ctl);
      ry += ctl + gap;

      this.respDelayField.setX(rx0);
      this.respDelayField.setY(ry);
      this.respDelayField.setSize(rHalf, ctl);
      this.respCooldownField.setX(rx0 + rHalf + gap);
      this.respCooldownField.setY(ry);
      this.respCooldownField.setSize(rw - rHalf - gap, ctl);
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
         int hh = this.headerH();
         int bt = this.bodyTop();
         int bh = this.bodyH();

         UiPrimitives.init(g, UiRect.init(0, 0, this.virtualWidth(), this.virtualHeight()), GuiColorPalette.init);
         this.drawCard(g, px, py, pw, hh, GuiColorPalette.load);
         this.drawCard(g, this.leftCardX(), bt, this.leftCardW(), bh, GuiColorPalette.read);
         this.drawCard(g, this.rightCardX(), bt, this.rightCardW(), bh, GuiColorPalette.read);

         this.drawText(g, "Auto-Login & Responders — " + this.profileName, px + 60, py + 10, GuiColorPalette.flush, pw - 220);
         String armInfo = "TPA " + (this.tpaArmedNow ? "ARMED (" + this.tpaRemSecs + "s)" : "idle")
            + " | Trade " + (this.tradeArmedNow ? "ARMED (" + this.tradeRemSecs + "s)" : "idle")
            + (this.hasStoredPassword ? " | PW Sealed" : "");
         this.drawText(g, this.status + "  •  " + armInfo, px + 8, py + this.controlHeight() + 10, this.statusColor, pw - 16);

         this.drawText(g, "Auto-Login & Auto-Accept (TPA / Trade)", this.leftInnerX(), bt + 5, -7429889, this.leftInnerW());
         this.drawText(g, "Custom Chat Responders (Slot " + (this.selectedResponderIdx + 1) + "/6)", this.rightInnerX(), bt + 5, -7429889, this.rightInnerW());
         this.drawText(g, "Placeholders: {bot}, {name}, {line}", this.rightInnerX(), bt + bh - 14, -9208941, this.rightInnerW());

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
      return Math.min(MAX_PANEL_WIDTH, Math.max(360, this.virtualWidth() - 16));
   }

   private int panelX() {
      return (this.virtualWidth() - this.panelWidth()) / 2;
   }

   private int panelY() {
      return 8;
   }

   private int headerH() {
      return this.controlHeight() + 24;
   }

   private int bodyTop() {
      return this.panelY() + this.headerH() + 5;
   }

   private int bodyH() {
      return Math.max(180, this.virtualHeight() - 8 - this.bodyTop());
   }

   private int leftCardX() {
      return this.panelX();
   }

   private int leftCardW() {
      return (this.panelWidth() - 5) * 52 / 100;
   }

   private int leftInnerX() {
      return this.leftCardX() + 6;
   }

   private int leftInnerW() {
      return this.leftCardW() - 12;
   }

   private int rightCardX() {
      return this.leftCardX() + this.leftCardW() + 5;
   }

   private int rightCardW() {
      return this.panelX() + this.panelWidth() - this.rightCardX();
   }

   private int rightInnerX() {
      return this.rightCardX() + 6;
   }

   private int rightInnerW() {
      return this.rightCardW() - 12;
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

   private static final class ResponderRow {
      String name;
      boolean enabled;
      String pattern = "";
      boolean regex;
      boolean ignoreCase = true;
      boolean armedOnly;
      String reply = "";
      long delayMs = 500L;
      long cooldownMs = 5000L;

      ResponderRow(String name) {
         this.name = name;
      }
   }
}
