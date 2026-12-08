package dev.tazzyronth.ui;

import dev.tazzyronth.ui.toolkit.compat.Compat263;
import dev.tazzyronth.ui.toolkit.core.UiRect;
import dev.tazzyronth.ui.toolkit.core.UiPrimitives;
import dev.tazzyronth.ui.toolkit.core.UiPanelRenderer;
import dev.tazzyronth.ui.toolkit.core.UiTextStyleHelper;
import dev.tazzyronth.ui.toolkit.core.UiTextStyleRole;
import dev.tazzyronth.ui.toolkit.screens.GuiColorPalette;
import dev.tazzyronth.ui.toolkit.screens.MsdfEditBox;
import dev.tazzyronth.ui.toolkit.UiClipStack;
import dev.tazzyronth.ui.toolkit.UiDensityMetrics;
import dev.tazzyronth.ui.toolkit.widgets.OverlayActionButton;
import dev.tazzyronth.ipc.MultiDaemonManager;
import dev.tazzyronth.ui.toolkit.window.ThemePaletteManager;
import dev.tazzyronth.ui.toolkit.core.UiVirtualScale;
import com.google.gson.JsonArray;
import com.google.gson.JsonElement;
import com.google.gson.JsonObject;
import java.util.ArrayList;
import java.util.LinkedHashSet;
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
 * Multi Profile Editor: configures named fleet launch profiles (server, vault account subset,
 * proxy assignment mode, pacing preset / custom timings, auto-reconnect) stored in SQLite.
 */
public class MultiProfileSetupScreen extends MultiScaledScreen {
   private static final UiPanelRenderer THEME = new UiPanelRenderer();
   private static final int MAX_PANEL_WIDTH = 620;
   private static final String[] PROXY_MODES = {"account_pin", "manual_route", "best_proxy", "direct"};
   private static final String[] PROXY_MODE_LABELS = {"Account Pin", "Manual Route", "Best Proxy", "Direct"};
   private static final String[] PACING_PRESETS = {"gentle", "balanced", "fast", "auto", "custom"};
   private static final String[] PACING_LABELS = {"Gentle", "Balanced", "Fast", "Auto", "Custom"};

   private final Screen parent;
   private final List<OverlayActionButton> buttons = new ArrayList<>();

   private List<ProfileItem> profiles = List.of();
   private List<VaultAccountItem> accounts = List.of();
   private final Set<String> selectedAccountIds = new LinkedHashSet<>();

   private String editingProfileId = "";
   private String proxyMode = "account_pin";
   private String manualRouteId = "";
   private String pacingPreset = "balanced";
   private boolean autoReconnect = true;

   private volatile boolean closed;
   private boolean loadedOnce;
   private volatile boolean busy;
   private volatile String status = "Loading profiles...";
   private volatile int statusColor = GuiColorPalette.close;

   private int accScroll;
   private EditBox nameField;
   private EditBox serverField;
   private EditBox delayField;
   private EditBox concField;

   public MultiProfileSetupScreen(Screen parent) {
      super(Component.literal("Multi Profiles"));
      this.parent = parent;
   }

   @Override
   protected void init() {
      this.closed = false;
      String prevName = this.nameField != null ? this.nameField.getValue() : null;
      String prevServer = this.serverField != null ? this.serverField.getValue() : null;
      String prevDelay = this.delayField != null ? this.delayField.getValue() : null;
      String prevConc = this.concField != null ? this.concField.getValue() : null;

      this.nameField = this.createField("Profile Name");
      this.serverField = this.createField("Server Address (e.g. play.example.com)");
      this.delayField = this.createField("Delay ms (3000)");
      this.concField = this.createField("Max Conc (2)");
      this.nameField.setValue(prevName != null ? prevName : "");
      if (prevServer != null) {
         this.serverField.setValue(prevServer);
      } else if (this.minecraft != null && this.minecraft.getCurrentServer() != null) {
         this.serverField.setValue(this.minecraft.getCurrentServer().ip);
      }
      this.delayField.setValue(prevDelay != null ? prevDelay : "3000");
      this.concField.setValue(prevConc != null ? prevConc : "2");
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
      this.status = "Loading profiles & vault accounts...";
      this.statusColor = -7429889;
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            List<ProfileItem> pList = parseProfiles(mgr.profileList());
            List<VaultAccountItem> aList = parseAccounts(mgr.accountList());
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.busy = false;
                  this.profiles = pList;
                  this.accounts = aList;
                  if (this.editingProfileId.isEmpty() && !pList.isEmpty()) {
                     this.loadIntoForm(pList.getFirst());
                  }
                  this.status = pList.size() + " profiles, " + aList.size() + " accounts";
                  this.statusColor = GuiColorPalette.close;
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

   private void loadIntoForm(ProfileItem p) {
      this.editingProfileId = p.id;
      this.nameField.setValue(p.name);
      this.serverField.setValue(p.server);
      this.proxyMode = p.proxyMode;
      this.manualRouteId = p.manualRouteId;
      this.pacingPreset = p.pacingPreset;
      this.delayField.setValue(Long.toString(p.connectDelayMs));
      this.concField.setValue(Long.toString(p.maxConcurrent));
      this.autoReconnect = p.autoReconnect;
      this.selectedAccountIds.clear();
      this.selectedAccountIds.addAll(p.accountIds);
   }

   private void startNewProfile() {
      this.editingProfileId = "";
      this.nameField.setValue("");
      if (this.minecraft != null && this.minecraft.getCurrentServer() != null) {
         this.serverField.setValue(this.minecraft.getCurrentServer().ip);
      } else {
         this.serverField.setValue("");
      }
      this.proxyMode = "account_pin";
      this.manualRouteId = "";
      this.pacingPreset = "balanced";
      this.delayField.setValue("3000");
      this.concField.setValue("2");
      this.autoReconnect = true;
      this.selectedAccountIds.clear();
      this.rebuildLayout();
   }

   private void saveProfile(boolean andLaunch) {
      String name = trim(this.nameField.getValue());
      if (name.isEmpty()) {
         this.toast("Enter a profile name first", GuiColorPalette.write);
         return;
      }
      JsonObject params = new JsonObject();
      if (!this.editingProfileId.isEmpty()) {
         params.addProperty("id", this.editingProfileId);
      }
      params.addProperty("name", name);
      params.addProperty("server", trim(this.serverField.getValue()));
      params.addProperty("proxy_mode", this.proxyMode);
      if (!this.manualRouteId.isEmpty()) {
         params.addProperty("manual_route_id", this.manualRouteId);
      }
      params.addProperty("pacing_preset", this.pacingPreset);
      params.addProperty("connect_delay_ms", parseLong(this.delayField.getValue(), 3000L));
      params.addProperty("max_concurrent", parseLong(this.concField.getValue(), 2L));
      params.addProperty("auto_reconnect", this.autoReconnect);
      JsonArray ids = new JsonArray();
      for (String id : this.selectedAccountIds) {
         ids.add(id);
      }
      params.add("account_ids", ids);

      this.busy = true;
      this.status = andLaunch ? "Saving & launching profile..." : "Saving profile...";
      this.statusColor = -7429889;
      this.rebuildLayout();
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            JsonObject saved = mgr.profileUpsert(params);
            JsonObject savedProf = saved != null && saved.has("profile") && saved.get("profile").isJsonObject()
               ? saved.getAsJsonObject("profile")
               : null;
            String savedId = str(savedProf, "id");
            String msg = "Saved profile '" + name + "'";
            if (andLaunch) {
               JsonObject launch = new JsonObject();
               launch.addProperty("profile_id", savedId);
               JsonObject res = mgr.multiStart(launch);
               int q = res != null && res.has("queued") && res.get("queued").isJsonArray() ? res.getAsJsonArray("queued").size() : 0;
               msg = "Launched '" + name + "' (" + q + " bots queued)";
            }
            List<ProfileItem> pList = parseProfiles(mgr.profileList());
            final String finalMsg = msg;
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.busy = false;
                  this.editingProfileId = savedId;
                  this.profiles = pList;
                  this.status = finalMsg;
                  this.statusColor = GuiColorPalette.open;
                  this.toast(finalMsg, GuiColorPalette.open);
                  if (andLaunch) {
                     this.onClose();
                  } else {
                     this.rebuildLayout();
                  }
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
                  this.toast(err, GuiColorPalette.poll);
                  this.rebuildLayout();
               });
            }
         }
      }, Util.ioPool());
   }

   private void deleteCurrentProfile() {
      if (this.editingProfileId.isEmpty() || this.busy) {
         return;
      }
      String id = this.editingProfileId;
      this.busy = true;
      this.rebuildLayout();
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            mgr.profileDelete(id);
            List<ProfileItem> pList = parseProfiles(mgr.profileList());
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.busy = false;
                  this.profiles = pList;
                  this.startNewProfile();
                  this.status = "Deleted profile";
                  this.statusColor = GuiColorPalette.open;
                  this.toast("Deleted profile", GuiColorPalette.open);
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
      int ctl = this.controlHeight();
      int gap = 3;
      int rightEdge = this.inputX() + this.inputWidth();

      // Header bar: Back, Saved profile cycler, + New, Delete
      int x = this.inputX();
      int backW = this.buttonWidth("Back");
      this.buttons.add(OverlayActionButton.create(x, this.topRowY(), backW, ctl, Component.literal("Back"), b -> this.onClose()).setTone(OverlayActionButton.ButtonTone.SECONDARY));

      int delW = this.buttonWidth("Delete");
      int newW = this.buttonWidth("+ New");
      OverlayActionButton delBtn = OverlayActionButton.create(rightEdge - delW, this.topRowY(), delW, ctl, Component.literal("Delete"), b -> this.deleteCurrentProfile()).setTone(OverlayActionButton.ButtonTone.DANGER);
      delBtn.active = !this.busy && !this.editingProfileId.isEmpty();
      this.buttons.add(delBtn);
      this.buttons.add(OverlayActionButton.create(rightEdge - delW - gap - newW, this.topRowY(), newW, ctl, Component.literal("+ New"), b -> this.startNewProfile()).setTone(OverlayActionButton.ButtonTone.SECONDARY));

      // Profile selector row
      int py = this.topRowY() + ctl + 4;
      int px = this.inputX();
      int maxX = rightEdge;
      for (ProfileItem p : this.profiles) {
         int pw = Math.min(110, this.buttonWidth(p.name));
         if (px + pw > maxX) {
            break;
         }
         boolean sel = p.id.equals(this.editingProfileId);
         this.buttons.add(OverlayActionButton.create(px, py, pw, ctl, Component.literal(p.name), b -> {
            this.loadIntoForm(p);
            this.rebuildLayout();
         }).setTone(sel ? OverlayActionButton.ButtonTone.FILTER_ON : OverlayActionButton.ButtonTone.FILTER_OFF));
         px += pw + 2;
      }

      // Left column: Profile fields + Proxy Mode + Pacing + Save/Launch
      int lx = this.leftInnerX();
      int lw = this.leftInnerW();
      int y = this.bodyTop() + 16;

      this.placeField(this.nameField, lx, y, lw);
      y += ctl + 4;
      this.placeField(this.serverField, lx, y, lw);
      y += ctl + 16; // Proxy Mode label

      int[] pmW = this.fitLabelWidths(lw, 2, PROXY_MODE_LABELS);
      int pmx = lx;
      for (int i = 0; i < PROXY_MODES.length; i++) {
         String mode = PROXY_MODES[i];
         this.buttons.add(OverlayActionButton.create(pmx, y, pmW[i], ctl, Component.literal(PROXY_MODE_LABELS[i]), b -> {
            this.proxyMode = mode;
            this.rebuildLayout();
         }).setTone(mode.equals(this.proxyMode) ? OverlayActionButton.ButtonTone.FILTER_ON : OverlayActionButton.ButtonTone.FILTER_OFF));
         pmx += pmW[i] + 2;
      }
      y += ctl + 4;

      if ("manual_route".equals(this.proxyMode)) {
         String routeLbl = this.manualRouteId.isEmpty() ? "Pick Manual Route..." : "Manual Route: " + this.manualRouteId;
         this.buttons.add(OverlayActionButton.create(lx, y, lw, ctl, Component.literal(routeLbl), b ->
            this.minecraft.gui.setScreen(new MultiProxyPickerScreen(this, picked -> {
               this.manualRouteId = picked;
               this.rebuildLayout();
            }))
         ).setTone(OverlayActionButton.ButtonTone.SECONDARY));
         y += ctl + 4;
      }

      y += 12; // Pacing label
      int[] pcW = this.fitLabelWidths(lw, 2, PACING_LABELS);
      int pcx = lx;
      for (int i = 0; i < PACING_PRESETS.length; i++) {
         String preset = PACING_PRESETS[i];
         this.buttons.add(OverlayActionButton.create(pcx, y, pcW[i], ctl, Component.literal(PACING_LABELS[i]), b -> {
            this.pacingPreset = preset;
            this.rebuildLayout();
         }).setTone(preset.equals(this.pacingPreset) ? OverlayActionButton.ButtonTone.FILTER_ON : OverlayActionButton.ButtonTone.FILTER_OFF));
         pcx += pcW[i] + 2;
      }
      y += ctl + 4;

      boolean isCustom = "custom".equals(this.pacingPreset);
      this.delayField.visible = isCustom;
      this.delayField.active = isCustom;
      this.concField.visible = isCustom;
      this.concField.active = isCustom;
      if (!isCustom) {
         this.delayField.setFocused(false);
         this.concField.setFocused(false);
      }
      if (isCustom) {
         int half = (lw - gap) / 2;
         this.placeField(this.delayField, lx, y, half);
         this.placeField(this.concField, lx + half + gap, y, lw - half - gap);
         y += ctl + 4;
      }

      this.buttons.add(OverlayActionButton.create(lx, y, lw, ctl, Component.literal("Auto-Reconnect: " + (this.autoReconnect ? "ON" : "OFF")), b -> {
         this.autoReconnect = !this.autoReconnect;
         this.rebuildLayout();
      }).setTone(this.autoReconnect ? OverlayActionButton.ButtonTone.SUCCESS : OverlayActionButton.ButtonTone.SECONDARY));
      y += ctl + 6;

      int[] saveW = this.fitLabelWidths(lw, gap, "Save Profile", "Save & Launch");
      OverlayActionButton saveBtn = OverlayActionButton.create(lx, y, saveW[0], ctl, Component.literal("Save Profile"), b -> this.saveProfile(false)).setTone(OverlayActionButton.ButtonTone.SECONDARY);
      saveBtn.active = !this.busy;
      this.buttons.add(saveBtn);
      OverlayActionButton launchBtn = OverlayActionButton.create(lx + saveW[0] + gap, y, saveW[1], ctl, Component.literal("Save & Launch"), b -> this.saveProfile(true)).setTone(OverlayActionButton.ButtonTone.PRIMARY);
      launchBtn.active = !this.busy && !this.selectedAccountIds.isEmpty();
      this.buttons.add(launchBtn);
      y += ctl + 4;

      boolean hasSavedProfile = !this.editingProfileId.isEmpty();
      String profName = this.nameField != null && !this.nameField.getValue().trim().isEmpty() ? this.nameField.getValue().trim() : "Profile";
      int[] polW = this.fitLabelWidths(lw, 2, "Auto-Login/TPA", "Packet Policy", "Quick Actions");
      OverlayActionButton aaBtn = OverlayActionButton.create(lx, y, polW[0], ctl, Component.literal("Auto-Login/TPA"), b ->
         this.minecraft.gui.setScreen(new MultiAutoAcceptScreen(this, this.editingProfileId, profName))
      ).setTone(OverlayActionButton.ButtonTone.SECONDARY);
      aaBtn.active = hasSavedProfile;
      this.buttons.add(aaBtn);
      OverlayActionButton ppBtn = OverlayActionButton.create(lx + polW[0] + 2, y, polW[1], ctl, Component.literal("Packet Policy"), b ->
         this.minecraft.gui.setScreen(new MultiPacketPolicyScreen(this, this.editingProfileId, profName))
      ).setTone(OverlayActionButton.ButtonTone.SECONDARY);
      ppBtn.active = hasSavedProfile;
      this.buttons.add(ppBtn);
      OverlayActionButton qaBtn = OverlayActionButton.create(lx + polW[0] + 2 + polW[1] + 2, y, polW[2], ctl, Component.literal("Quick Actions"), b ->
         this.minecraft.gui.setScreen(new MultiQuickActionScreen(this, this.editingProfileId, profName, List.of()))
      ).setTone(OverlayActionButton.ButtonTone.SECONDARY);
      qaBtn.active = hasSavedProfile;
      this.buttons.add(qaBtn);

      // Right column: All / None buttons for account checklist
      int rx = this.rightInnerX();
      int rw = this.rightInnerW();
      int[] selW = this.fitLabelWidths(rw, 2, "Select All", "Select None");
      this.buttons.add(OverlayActionButton.create(rx, this.bodyTop() + 16, selW[0], ctl, Component.literal("Select All"), b -> {
         for (VaultAccountItem a : this.accounts) {
            this.selectedAccountIds.add(a.id);
         }
         this.rebuildLayout();
      }).setTone(OverlayActionButton.ButtonTone.SECONDARY));
      this.buttons.add(OverlayActionButton.create(rx + selW[0] + 2, this.bodyTop() + 16, selW[1], ctl, Component.literal("Select None"), b -> {
         this.selectedAccountIds.clear();
         this.rebuildLayout();
      }).setTone(OverlayActionButton.ButtonTone.SECONDARY));
   }

   @Override
   public void extractRenderState(GuiGraphicsExtractor graphics, int mouseX, int mouseY, float delta) {
      int vx = UiVirtualScale.init_I_D(mouseX);
      int vy = UiVirtualScale.init_I_D(mouseY);
      UiVirtualScale.init_V_GuiGraphicsExtract(graphics);
      try {
         UiPrimitives.init(graphics, UiRect.init(0, 0, this.virtualWidth(), this.virtualHeight()), GuiColorPalette.init);
         this.drawCard(graphics, this.panelX(), this.panelY(), this.panelWidth(), this.headerH(), GuiColorPalette.load);
         this.drawCard(graphics, this.leftCardX(), this.bodyTop(), this.leftCardW(), this.bodyH(), GuiColorPalette.read);
         this.drawCard(graphics, this.rightCardX(), this.bodyTop(), this.rightCardW(), this.bodyH(), GuiColorPalette.read);

         int hy = this.topRowY() + Math.max(0, (this.controlHeight() - 9) / 2);
         this.drawText(graphics, "Multi Profiles", this.inputX() + this.buttonWidth("Back") + 6, hy, GuiColorPalette.flush, 140);
         this.drawText(graphics, this.status, this.inputX() + this.buttonWidth("Back") + 100, hy, this.statusColor, 260);

         int ctl = this.controlHeight();
         this.drawText(graphics, "Profile Configuration", this.leftInnerX(), this.bodyTop() + 4, GuiColorPalette.flush, this.leftInnerW());
         this.drawText(graphics, "Proxy Assignment Mode", this.leftInnerX(), this.bodyTop() + 16 + (ctl + 4) * 2 + 3, -7429889, this.leftInnerW());
         int pacingLabelY = this.bodyTop() + 16 + (ctl + 4) * 3 + ("manual_route".equals(this.proxyMode) ? ctl + 4 : 0) + 15;
         this.drawText(graphics, "Join Pacing", this.leftInnerX(), pacingLabelY, -7429889, this.leftInnerW());

         // Right column account checklist
         this.drawText(graphics, "Profile Accounts (" + this.selectedAccountIds.size() + " selected)", this.rightInnerX(), this.bodyTop() + 4, GuiColorPalette.flush, this.rightInnerW());
         int listTop = this.accListTop();
         int listH = this.accListH();
         int rowH = 18;
         UiClipStack.getInstance().push(graphics, UiRect.init(this.rightInnerX(), listTop, this.rightInnerW(), listH));
         try {
            int y = listTop - this.accScroll;
            for (VaultAccountItem a : this.accounts) {
               if (y + rowH > listTop && y < listTop + listH) {
                  boolean checked = this.selectedAccountIds.contains(a.id);
                  int fill = checked ? ThemePaletteManager.recolor(858052714, ThemePaletteManager.ColorRole.SUCCESS) : 403771667;
                  UiPrimitives.load(graphics, UiRect.init(this.rightInnerX(), y, this.rightInnerW(), rowH - 2), 3, fill);
                  String badge = checked ? "[x] " : "[ ] ";
                  String pin = !"off".equals(a.pinMode) && !a.routeId.isEmpty() ? "  (" + a.routeId + ")" : "";
                  this.drawText(graphics, badge + a.username + " [" + a.kind + "]" + pin, this.rightInnerX() + 5, y + 4, checked ? GuiColorPalette.open : GuiColorPalette.flush, this.rightInnerW() - 10);
               }
               y += rowH;
            }
         } finally {
            UiClipStack.getInstance().pop(graphics);
         }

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
         int listTop = this.accListTop();
         int listH = this.accListH();
         if (ve.x() >= this.rightInnerX() && ve.x() < this.rightInnerX() + this.rightInnerW() && ve.y() >= listTop && ve.y() < listTop + listH) {
            int idx = ((int)ve.y() - listTop + this.accScroll) / 18;
            if (idx >= 0 && idx < this.accounts.size()) {
               String id = this.accounts.get(idx).id;
               if (!this.selectedAccountIds.remove(id)) {
                  this.selectedAccountIds.add(id);
               }
               this.rebuildLayout();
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
      int listTop = this.accListTop();
      int listH = this.accListH();
      if (vx >= this.rightInnerX() && vx < this.rightInnerX() + this.rightInnerW() && vy >= listTop && vy < listTop + listH) {
         int max = Math.max(0, this.accounts.size() * 18 - listH);
         if (max > 0) {
            this.accScroll = Math.max(0, Math.min(max, this.accScroll - (int)Math.signum(sy) * 18));
            return true;
         }
      }
      return super.mouseScrolled(vx, vy, sx, sy);
   }

   private void placeField(EditBox b, int x, int y, int w) {
      b.visible = true;
      b.setX(x);
      b.setY(y);
      b.setSize(Math.max(24, w), this.controlHeight());
   }

   private int panelWidth() {
      return Math.min(MAX_PANEL_WIDTH, Math.max(300, this.virtualWidth() - 16));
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
      return this.controlHeight() * 2 + 14;
   }

   private int bodyTop() {
      return this.panelY() + this.headerH() + 5;
   }

   private int bodyH() {
      return Math.max(140, this.virtualHeight() - 8 - this.bodyTop());
   }

   private int leftCardX() {
      return this.panelX();
   }

   private int leftCardW() {
      return (this.panelWidth() - 5) * 55 / 100;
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

   private int accListTop() {
      return this.bodyTop() + 20 + this.controlHeight();
   }

   private int accListH() {
      return Math.max(40, this.bodyTop() + this.bodyH() - 5 - this.accListTop());
   }

   private int buttonWidth(String label) {
      return UiDensityMetrics.buttonWidthForText(UiTextStyleHelper.init(this.font, label, THEME.init_Identifier_l(UiTextStyleRole.read), 0));
   }

   private int[] fitLabelWidths(int avail, int gap, String... labels) {
      int[] w = new int[labels.length];
      int total = Math.max(0, labels.length - 1) * gap;
      for (int i = 0; i < labels.length; i++) {
         w[i] = this.buttonWidth(labels[i]);
         total += w[i];
      }
      if (total <= avail) {
         return w;
      }
      int usable = Math.max(labels.length, avail - Math.max(0, labels.length - 1) * gap);
      int pref = 0;
      for (int x : w) {
         pref += Math.max(1, x);
      }
      int used = 0;
      int[] out = new int[labels.length];
      for (int i = 0; i < labels.length; i++) {
         out[i] = i == labels.length - 1 ? Math.max(1, usable - used) : Math.max(1, Math.round((float)(Math.max(1, w[i]) * usable) / pref));
         used += out[i];
      }
      return out;
   }

   private void drawText(GuiGraphicsExtractor g, String text, int x, int y, int color, int maxW) {
      UiTextStyleHelper.init(g, this.font, text == null ? "" : text, THEME.init_Identifier_l(UiTextStyleRole.read), color, x, y, Math.max(1, maxW), false);
   }

   private static long parseLong(String s, long fallback) {
      try {
         return Long.parseLong(trim(s));
      } catch (NumberFormatException e) {
         return fallback;
      }
   }

   private static String str(JsonObject o, String key) {
      if (o == null || !o.has(key)) {
         return "";
      }
      JsonElement el = o.get(key);
      return el != null && el.isJsonPrimitive() ? el.getAsString() : "";
   }

   private static long lon(JsonObject o, String key, long def) {
      if (o == null || !o.has(key)) {
         return def;
      }
      JsonElement el = o.get(key);
      return el != null && el.isJsonPrimitive() ? el.getAsLong() : def;
   }

   private static boolean bool(JsonObject o, String key, boolean def) {
      if (o == null || !o.has(key)) {
         return def;
      }
      JsonElement el = o.get(key);
      return el != null && el.isJsonPrimitive() ? el.getAsBoolean() : def;
   }

   private static List<ProfileItem> parseProfiles(JsonObject res) {
      List<ProfileItem> out = new ArrayList<>();
      if (res == null || !res.has("profiles") || !res.get("profiles").isJsonArray()) {
         return out;
      }
      for (JsonElement el : res.getAsJsonArray("profiles")) {
         if (!el.isJsonObject()) {
            continue;
         }
         JsonObject o = el.getAsJsonObject();
         List<String> accs = new ArrayList<>();
         if (o.has("account_ids") && o.get("account_ids").isJsonArray()) {
            for (JsonElement a : o.getAsJsonArray("account_ids")) {
               if (a != null && a.isJsonPrimitive()) {
                  accs.add(a.getAsString());
               }
            }
         }
         out.add(new ProfileItem(
            str(o, "id"),
            str(o, "name"),
            str(o, "server"),
            accs,
            str(o, "proxy_mode"),
            str(o, "manual_route_id"),
            str(o, "pacing_preset"),
            lon(o, "connect_delay_ms", 3000L),
            lon(o, "max_concurrent", 2L),
            bool(o, "auto_reconnect", true)
         ));
      }
      return out;
   }

   private static List<VaultAccountItem> parseAccounts(JsonObject res) {
      List<VaultAccountItem> out = new ArrayList<>();
      if (res == null || !res.has("accounts") || !res.get("accounts").isJsonArray()) {
         return out;
      }
      for (JsonElement el : res.getAsJsonArray("accounts")) {
         if (!el.isJsonObject()) {
            continue;
         }
         JsonObject o = el.getAsJsonObject();
         out.add(new VaultAccountItem(str(o, "id"), str(o, "username"), str(o, "kind"), str(o, "pin_mode"), str(o, "route_id")));
      }
      return out;
   }

   private record ProfileItem(
      String id,
      String name,
      String server,
      List<String> accountIds,
      String proxyMode,
      String manualRouteId,
      String pacingPreset,
      long connectDelayMs,
      long maxConcurrent,
      boolean autoReconnect
   ) {
   }

   private record VaultAccountItem(String id, String username, String kind, String pinMode, String routeId) {
   }
}
