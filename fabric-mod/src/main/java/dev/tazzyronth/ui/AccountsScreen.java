package dev.tazzyronth.ui;

import dev.tazzyronth.ui.toolkit.compat.Compat263;
import dev.tazzyronth.ui.toolkit.core.UiRect;
import dev.tazzyronth.ui.toolkit.core.UiPrimitives;
import dev.tazzyronth.ui.toolkit.core.UiPanelRenderer;
import dev.tazzyronth.ui.toolkit.core.UiTextStyleHelper;
import dev.tazzyronth.ui.toolkit.core.UiTextStyleRole;
import dev.tazzyronth.ui.toolkit.screens.GuiColorPalette;
import dev.tazzyronth.ui.toolkit.screens.MsdfEditBox;
import dev.tazzyronth.ui.toolkit.screens.VirtualScaledScreen;
import dev.tazzyronth.ui.toolkit.UiClipStack;
import dev.tazzyronth.ui.toolkit.UiDensityMetrics;
import dev.tazzyronth.ui.toolkit.widgets.OverlayActionButton;
import dev.tazzyronth.ui.toolkit.widgets.ScrollOffsetController;
import dev.tazzyronth.ui.toolkit.widgets.ScrollbarMetricsHelper;
import dev.tazzyronth.TazzyConfig;
import dev.tazzyronth.TazzyToast;
import dev.tazzyronth.accounts.ActiveAccountRouteState;
import dev.tazzyronth.accounts.MinecraftAccountSwitcher;
import dev.tazzyronth.ipc.MultiDaemonManager;
import dev.tazzyronth.ipc.MultiIpcEvent;
import dev.tazzyronth.ui.toolkit.window.GuiIconAtlas;
import dev.tazzyronth.ui.toolkit.window.ThemePaletteManager;
import dev.tazzyronth.ui.toolkit.core.UiVirtualScale;
import com.google.gson.JsonArray;
import com.google.gson.JsonElement;
import com.google.gson.JsonObject;
import java.io.IOException;
import java.util.ArrayList;
import java.util.List;
import java.util.Locale;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.function.Consumer;
import net.minecraft.client.gui.Font;
import net.minecraft.client.gui.GuiGraphicsExtractor;
import net.minecraft.client.gui.components.EditBox;
import net.minecraft.client.gui.screens.Screen;
import net.minecraft.client.input.KeyEvent;
import net.minecraft.client.input.MouseButtonEvent;
import net.minecraft.network.chat.Component;
import net.minecraft.resources.Identifier;
import net.minecraft.util.Util;

/**
 * In-game and Multiplayer Accounts & Per-Account IP Pinning screen backed by the Rust
 * {@code tazzyronth} daemon's encrypted vault and route/egress engine.
 */
public class AccountsScreen extends VirtualScaledScreen {
   private static final UiPanelRenderer THEME = new UiPanelRenderer();
   private static final int MAX_PANEL_WIDTH = 640;
   private static final int ACCENT_BLUE = -7429889;

   private final Screen parent;
   private final List<OverlayActionButton> buttons = new ArrayList<>();
   private final List<AccountRow> rows = new ArrayList<>();
   private final ScrollOffsetController scroll = new ScrollOffsetController();
   private final Consumer<MultiIpcEvent> eventListener = this::onDaemonEvent;
   private final AtomicBoolean refreshInFlight = new AtomicBoolean();
   private final AtomicBoolean refreshPending = new AtomicBoolean();

   private List<AccountItem> accounts = List.of();
   private List<RouteItem> routes = List.of();

   private ProviderFilter filter = ProviderFilter.ALL;
   private RightMode rightMode = RightMode.INSPECT;
   private AddTab addTab = AddTab.CRACKED;

   private String searchQuery = "";
   private String selectedAccountId = "";
   private String draftPinMode = ActiveAccountRouteState.PIN_OFF;
   private String draftRouteId = "";
   private boolean draftDirty;
   private String addRouteId = "";
   private boolean routeAutoCheck = true;
   private boolean revealSecretInput;
   private String pendingShareTokenAccountId = "";
   private long pendingShareTokenUntilMs;

   private volatile boolean closed;
   private boolean loadedOnce;
   private volatile boolean busy;
   private volatile boolean oauthPending;
   private volatile String oauthSessionId = "";
   private volatile String statusBanner = "Connecting to tazzyronth daemon...";
   private volatile int statusColor = GuiColorPalette.close;

   private int scrollOffset;
   private boolean scrollbarDragging;
   private int thumbGrabOffset;

   private MsdfEditBox searchField;
   private MsdfEditBox field1;
   private MsdfEditBox field2;
   private MsdfEditBox field3;
   private MsdfEditBox field4;

   public AccountsScreen(Screen parent) {
      super(Component.literal("Accounts"));
      this.parent = parent;
   }

   @Override
   protected void init() {
      this.closed = false;
      String prevF1 = this.field1 != null ? this.field1.getValue() : null;
      String prevF2 = this.field2 != null ? this.field2.getValue() : null;
      String prevF3 = this.field3 != null ? this.field3.getValue() : null;
      String prevF4 = this.field4 != null ? this.field4.getValue() : null;

      ActiveAccountRouteState.getInstance().captureLaunchUser(this.minecraft);
      MultiDaemonManager.getInstance().addEventListener(this.eventListener);

      this.searchField = this.createField(this.searchX(), this.searchY(), this.searchWidth(), "Search accounts...", 256);
      this.searchField.setValue(this.searchQuery);
      this.searchField.setResponder(val -> {
         this.searchQuery = trim(val);
         this.scrollOffset = 0;
         this.scroll.jumpTo(0, 0);
         this.rebuildLayout();
      });

      int rx = this.rightInnerX();
      int rw = this.rightInnerW();
      int ctl = this.controlHeight();
      this.field1 = this.createField(rx, this.rightContentTop(), rw, "", 8192);
      this.field2 = this.createField(rx, this.rightContentTop() + ctl + 4, rw, "", 8192);
      this.field3 = this.createField(rx, this.rightContentTop() + (ctl + 4) * 2, rw, "", 8192);
      this.field4 = this.createField(rx, this.rightContentTop() + (ctl + 4) * 3, rw, "", 8192);
      if (prevF1 != null) {
         this.field1.setValue(prevF1);
      }
      if (prevF2 != null) {
         this.field2.setValue(prevF2);
      }
      if (prevF3 != null) {
         this.field3.setValue(prevF3);
      }
      if (prevF4 != null) {
         this.field4.setValue(prevF4);
      }

      this.rebuildLayout();
      if (!this.loadedOnce) {
         this.loadedOnce = true;
         this.loadAllAsync(false);
      } else {
         this.loadAllAsync(true);
      }
   }

   @Override
   public void removed() {
      this.closed = true;
      MultiDaemonManager.getInstance().removeEventListener(this.eventListener);
      super.removed();
   }

   @Override
   public void onClose() {
      this.minecraft.gui.setScreen(this.parent);
   }

   private MsdfEditBox createField(int x, int y, int w, String hint, int maxLen) {
      MsdfEditBox box = new MsdfEditBox(this.font, x, y, Math.max(20, w), this.controlHeight(), Component.literal(hint));
      box.setHint(Component.literal(hint));
      box.setMaxLength(maxLen);
      this.addRenderableWidget(box);
      return box;
   }

   private void onDaemonEvent(MultiIpcEvent ev) {
      if (this.closed || ev == null || this.minecraft == null) {
         return;
      }
      String topic = ev.topic();
      if ("account_oauth_done".equals(topic)) {
         boolean ok = bool(ev.data(), "ok", false);
         String err = str(ev.data(), "error");
         String user = ev.data() != null && ev.data().has("account") && ev.data().get("account").isJsonObject()
            ? str(ev.data().getAsJsonObject("account"), "username")
            : "";
         this.minecraft.execute(() -> {
            if (this.closed) {
               return;
            }
            this.oauthPending = false;
            if (ok) {
               this.setStatus("Signed in Microsoft account " + user, GuiColorPalette.open);
               this.toast("Microsoft sign-in complete: " + user, GuiColorPalette.open);
               this.loadAllAsync(true);
            } else {
               String msg = err.isEmpty() ? "Microsoft sign-in failed" : err;
               this.setStatus(msg, GuiColorPalette.poll);
               this.toast(msg, GuiColorPalette.poll);
               this.rebuildLayout();
            }
         });
      } else if ("state_changed".equals(topic) || "gateway".equals(topic)) {
         this.minecraft.execute(() -> {
            if (!this.closed && !this.busy) {
               this.loadAllAsync(true);
            }
         });
      }
   }

   private void loadAllAsync(boolean silent) {
      if (this.closed) {
         return;
      }
      if (!this.refreshInFlight.compareAndSet(false, true)) {
         this.refreshPending.set(true);
         return;
      }
      if (!silent) {
         this.setStatus("Loading accounts & routes...", GuiColorPalette.close);
      }
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            JsonObject accRes = mgr.accountList();
            JsonObject routeRes = mgr.routeList();
            List<AccountItem> parsedAccs = parseAccounts(accRes);
            List<RouteItem> parsedRoutes = parseRoutes(routeRes);
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.accounts = parsedAccs;
                  this.routes = parsedRoutes;
                  this.reconcileSelection(silent);
                  if (!silent) {
                     this.setStatus(parsedAccs.size() + " accounts, " + parsedRoutes.size() + " routes", GuiColorPalette.close);
                  }
                  this.rebuildLayout();
               });
            }
         } catch (Throwable t) {
            String msg = "Daemon error: " + rootMessage(t);
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.setStatus(msg, GuiColorPalette.poll);
                  this.rebuildLayout();
               });
            }
         } finally {
            this.refreshInFlight.set(false);
            if (!this.closed && this.refreshPending.getAndSet(false) && this.minecraft != null) {
               this.minecraft.execute(() -> this.loadAllAsync(true));
            }
         }
      }, Util.ioPool());
   }

   private void reconcileSelection(boolean silent) {
      AccountItem current = this.selectedAccount();
      if (current == null && !this.accounts.isEmpty()) {
         String activeId = ActiveAccountRouteState.getInstance().snapshot().accountId();
         AccountItem matched = null;
         for (AccountItem item : this.accounts) {
            if (!activeId.isEmpty() && activeId.equals(item.id)) {
               matched = item;
               break;
            }
         }
         this.selectAccount(matched != null ? matched : this.accounts.getFirst(), false);
      } else if (current != null && (!silent || !this.draftDirty)) {
         this.draftPinMode = current.pinMode;
         if (!current.routeId.isEmpty()) {
            this.draftRouteId = current.routeId;
         } else if (this.draftRouteId.isEmpty() && !this.routes.isEmpty()) {
            this.draftRouteId = this.routes.getFirst().id;
         }
      }
   }

   private void selectAccount(AccountItem item, boolean rebuild) {
      this.draftDirty = false;
      if (item == null) {
         this.selectedAccountId = "";
         this.draftPinMode = ActiveAccountRouteState.PIN_OFF;
         this.draftRouteId = this.routes.isEmpty() ? "" : this.routes.getFirst().id;
      } else {
         this.selectedAccountId = item.id;
         this.draftPinMode = item.pinMode;
         this.draftRouteId = !item.routeId.isEmpty()
            ? item.routeId
            : (this.routes.isEmpty() ? "" : this.routes.getFirst().id);
         if (this.rightMode == RightMode.INSPECT && this.field1 != null && this.field2 != null) {
            this.field1.setValue(item.username);
            this.field2.setValue(item.label);
         }
      }
      if (rebuild) {
         this.rebuildLayout();
      }
   }

   private AccountItem selectedAccount() {
      if (this.selectedAccountId.isEmpty()) {
         return null;
      }
      for (AccountItem item : this.accounts) {
         if (item.id.equals(this.selectedAccountId)) {
            return item;
         }
      }
      return null;
   }

   private RouteItem selectedRoute() {
      if (this.draftRouteId.isEmpty()) {
         return this.routes.isEmpty() ? null : this.routes.getFirst();
      }
      for (RouteItem r : this.routes) {
         if (r.id.equals(this.draftRouteId)) {
            return r;
         }
      }
      return this.routes.isEmpty() ? null : this.routes.getFirst();
   }

   private List<AccountItem> filteredAccounts() {
      String q = this.searchQuery.toLowerCase(Locale.ROOT);
      List<AccountItem> out = new ArrayList<>();
      for (AccountItem a : this.accounts) {
         if (this.filter != ProviderFilter.ALL && !this.filter.matches(a.kind)) {
            continue;
         }
         if (!q.isEmpty()) {
            boolean hit = a.username.toLowerCase(Locale.ROOT).contains(q)
               || a.label.toLowerCase(Locale.ROOT).contains(q)
               || a.routeId.toLowerCase(Locale.ROOT).contains(q)
               || a.kind.toLowerCase(Locale.ROOT).contains(q);
            if (!hit) {
               continue;
            }
         }
         out.add(a);
      }
      return out;
   }

   private void rebuildLayout() {
      this.buttons.clear();
      this.rows.clear();
      if (this.searchField == null) {
         return;
      }
      boolean compact = this.isCompact();
      int ctl = this.controlHeight();
      int gap = 3;

      // Top bar: Back, Default Minecraft, Refresh
      int backW = this.buttonWidth("Back");
      this.buttons.add(
         OverlayActionButton.create(this.inputX(), this.topRowY(), backW, ctl, Component.literal("Back"), b -> this.onClose())
            .setTone(OverlayActionButton.ButtonTone.SECONDARY)
      );

      int refreshW = this.buttonWidth("Refresh");
      int defaultW = this.buttonWidth("Default MC");
      String themeLbl = TazzyConfig.getGlobal().activeAccentHex();
      int themeW = this.buttonWidth(themeLbl);
      int rightEdge = this.inputX() + this.inputWidth();
      int refreshX = rightEdge - refreshW;
      int defaultX = refreshX - gap - defaultW;
      int themeX = defaultX - gap - themeW;
      this.buttons.add(
         OverlayActionButton.create(themeX, this.topRowY(), themeW, ctl, Component.literal(themeLbl), b -> {
            String next = TazzyConfig.getGlobal().cycleAccentHex();
            TazzyToast.load("Accent: " + next);
            this.rebuildLayout();
         }).setTone(OverlayActionButton.ButtonTone.SECONDARY)
      );
      OverlayActionButton defaultBtn = OverlayActionButton.create(
         defaultX, this.topRowY(), defaultW, ctl, Component.literal("Default MC"), b -> this.restoreDefault()
      ).setTone(OverlayActionButton.ButtonTone.SECONDARY);
      defaultBtn.active = !this.busy && ActiveAccountRouteState.getInstance().isVaultManaged();
      this.buttons.add(defaultBtn);
      OverlayActionButton refreshBtn = OverlayActionButton.create(
         refreshX, this.topRowY(), refreshW, ctl, Component.literal("Refresh"), b -> this.loadAllAsync(false)
      ).setTone(OverlayActionButton.ButtonTone.SECONDARY);
      refreshBtn.active = !this.busy;
      this.buttons.add(refreshBtn);

      if (compact) {
         this.hideAllRightFields();
         this.searchField.visible = false;
         return;
      }

      // Row 2: Action buttons (+ Microsoft, Import Prism, Import Modrinth, + Add/Import, + Route, Check All, Clear Exp)
      String msLabel = this.oauthPending ? "Cancel OAuth" : "+ Microsoft";
      String addLabel = this.rightMode == RightMode.ADD ? "Close Add" : "+ Add / Import";
      String routeLabel = this.rightMode == RightMode.NEW_ROUTE ? "Close Route" : "+ New Route";
      int[] actW = this.fitLabelWidths(this.inputWidth(), gap, msLabel, "Import Prism", "Import Modrinth", addLabel, routeLabel, "Check All", "Clear Exp");
      int ax = this.inputX();
      int ay = this.actionRowY();
      OverlayActionButton msBtn = OverlayActionButton.create(ax, ay, actW[0], ctl, Component.literal(msLabel), b -> this.toggleMicrosoftOAuth())
         .setTone(this.oauthPending ? OverlayActionButton.ButtonTone.DANGER : OverlayActionButton.ButtonTone.PRIMARY);
      this.buttons.add(msBtn);
      ax += actW[0] + gap;

      OverlayActionButton prismBtn = OverlayActionButton.create(ax, ay, actW[1], ctl, Component.literal("Import Prism"), b -> this.importPrism())
         .setTone(OverlayActionButton.ButtonTone.SECONDARY);
      prismBtn.active = !this.busy;
      this.buttons.add(prismBtn);
      ax += actW[1] + gap;

      OverlayActionButton modrinthBtn = OverlayActionButton.create(ax, ay, actW[2], ctl, Component.literal("Import Modrinth"), b -> this.importModrinth())
         .setTone(OverlayActionButton.ButtonTone.SECONDARY);
      modrinthBtn.active = !this.busy;
      this.buttons.add(modrinthBtn);
      ax += actW[2] + gap;

      this.buttons.add(
         OverlayActionButton.create(ax, ay, actW[3], ctl, Component.literal(addLabel), b -> this.toggleAddPanel())
            .setTone(this.rightMode == RightMode.ADD ? OverlayActionButton.ButtonTone.FILTER_ON : OverlayActionButton.ButtonTone.SECONDARY)
      );
      ax += actW[3] + gap;

      this.buttons.add(
         OverlayActionButton.create(ax, ay, actW[4], ctl, Component.literal(routeLabel), b -> this.toggleNewRoutePanel())
            .setTone(this.rightMode == RightMode.NEW_ROUTE ? OverlayActionButton.ButtonTone.FILTER_ON : OverlayActionButton.ButtonTone.SECONDARY)
      );
      ax += actW[4] + gap;

      OverlayActionButton checkAllBtn = OverlayActionButton.create(ax, ay, actW[5], ctl, Component.literal("Check All"), b -> this.checkAccount(null))
         .setTone(OverlayActionButton.ButtonTone.SECONDARY);
      checkAllBtn.active = !this.busy && !this.accounts.isEmpty();
      this.buttons.add(checkAllBtn);
      ax += actW[5] + gap;

      OverlayActionButton clearExpBtn = OverlayActionButton.create(ax, ay, actW[6], ctl, Component.literal("Clear Exp"), b -> this.clearExpired())
         .setTone(OverlayActionButton.ButtonTone.DANGER);
      clearExpBtn.active = !this.busy && !this.accounts.isEmpty();
      this.buttons.add(clearExpBtn);

      // Row 3: Provider filters + Search field
      int fy = this.filterRowY();
      int filterAreaW = Math.max(180, this.inputWidth() * 64 / 100);
      ProviderFilter[] filters = ProviderFilter.values();
      String[] fLabels = new String[filters.length];
      for (int i = 0; i < filters.length; i++) {
         fLabels[i] = filters[i].label;
      }
      int[] fw = this.fitLabelWidths(filterAreaW, 2, fLabels);
      int fx = this.inputX();
      for (int i = 0; i < filters.length; i++) {
         ProviderFilter pf = filters[i];
         OverlayActionButton fb = OverlayActionButton.create(fx, fy, fw[i], ctl, Component.literal(pf.label), b -> {
            this.filter = pf;
            this.scrollOffset = 0;
            this.scroll.jumpTo(0, 0);
            this.rebuildLayout();
         }).setTone(this.filter == pf ? OverlayActionButton.ButtonTone.FILTER_ON : OverlayActionButton.ButtonTone.FILTER_OFF);
         this.buttons.add(fb);
         fx += fw[i] + 2;
      }

      int sx = fx + 2;
      int sw = Math.max(50, rightEdge - sx);
      this.searchField.visible = true;
      this.searchField.setX(sx);
      this.searchField.setY(fy);
      this.searchField.setSize(sw, ctl);

      // Left column account rows
      List<AccountItem> filtered = this.filteredAccounts();
      int maxScroll = this.maxScroll(filtered.size());
      this.scrollOffset = clampScroll(this.scrollOffset, maxScroll);
      this.scroll.jumpTo(this.scrollOffset, maxScroll);
      int pitch = this.rowPitch();
      int rowH = this.rowHeight();
      int top = this.listTop();
      int bottom = this.listBottom();
      int firstVisible = this.scrollOffset / pitch;
      int rowY = top - this.scrollOffset % pitch;

      String activeId = ActiveAccountRouteState.getInstance().snapshot().accountId();
      String activeName = this.minecraft != null && this.minecraft.getUser() != null ? this.minecraft.getUser().getName() : "";

      for (int i = firstVisible; i < filtered.size() && rowY + rowH <= bottom; i++) {
         AccountItem acc = filtered.get(i);
         if (rowY + rowH <= top) {
            rowY += pitch;
            continue;
         }
         boolean isActive = !activeId.isEmpty() ? activeId.equals(acc.id) : acc.username.equalsIgnoreCase(activeName);
         int btnH = this.rowButtonHeight();
         int btnY = rowY + (rowH - btnH) / 2;
         int delX = this.rowRight() - 1 - btnH;
         int useW = Math.max(this.buttonWidth("Use"), this.buttonWidth("Active"));
         int useX = delX - 2 - useW;

         OverlayActionButton useBtn = OverlayActionButton.create(
            useX, btnY, useW, btnH, Component.literal(isActive ? "Active" : "Use"), b -> this.switchToAccount(acc)
         ).setTone(isActive ? OverlayActionButton.ButtonTone.SUCCESS : OverlayActionButton.ButtonTone.PRIMARY);
         useBtn.active = !this.busy;

         OverlayActionButton delBtn = OverlayActionButton.create(
            delX, btnY, btnH, btnH, Component.empty(), b -> this.removeAccount(acc)
         ).setTone(OverlayActionButton.ButtonTone.DANGER).setIcon(GuiIconAtlas.DELETE);
         delBtn.active = !this.busy;

         this.rows.add(new AccountRow(acc, rowY, isActive, useBtn, delBtn));
         rowY += pitch;
      }

      // Right column panel (Inspector / Add Account / New Route)
      this.rebuildRightPanel();
   }

   private void rebuildRightPanel() {
      this.hideAllRightFields();
      int rx = this.rightInnerX();
      int rw = this.rightInnerW();
      int ctl = this.controlHeight();
      int gap = 3;
      int y = this.rightContentTop();

      if (this.rightMode == RightMode.ADD) {
         AddTab[] tabs = AddTab.values();
         String[] labels = new String[tabs.length];
         for (int i = 0; i < tabs.length; i++) {
            labels[i] = tabs[i].label;
         }
         int[] tw = this.fitLabelWidths(rw, 2, labels);
         int tx = rx;
         for (int i = 0; i < tabs.length; i++) {
            AddTab tab = tabs[i];
            this.buttons.add(
               OverlayActionButton.create(tx, y, tw[i], ctl, Component.literal(tab.label), b -> {
                  this.addTab = tab;
                  this.clearRightFields();
                  this.rebuildLayout();
               }).setTone(this.addTab == tab ? OverlayActionButton.ButtonTone.FILTER_ON : OverlayActionButton.ButtonTone.FILTER_OFF)
            );
            tx += tw[i] + 2;
         }
         y += ctl + 6;

         switch (this.addTab) {
            case CRACKED -> {
               this.placeField(this.field1, rx, y, rw, "Username (3-16 chars)");
               y += ctl + 4;
               this.placeField(this.field2, rx, y, rw, "Label (optional)");
               y += ctl + 6;
               OverlayActionButton addBtn = OverlayActionButton.create(rx, y, rw, ctl, Component.literal("Add Cracked Account"), b -> this.submitAddCracked())
                  .setTone(OverlayActionButton.ButtonTone.PRIMARY);
               addBtn.active = !this.busy;
               this.buttons.add(addBtn);
            }
            case GENERATE -> {
               this.placeField(this.field1, rx, y, rw, "Count (1-50, default 5)");
               y += ctl + 4;
               this.placeField(this.field2, rx, y, rw, "Password mode: none | random | shared");
               y += ctl + 4;
               int toggleW = 48;
               this.placeField(this.field3, rx, y, Math.max(60, rw - toggleW - 4), "Shared AuthMe password (optional)");
               this.field3.setMasked(!this.revealSecretInput);
               this.buttons.add(
                  OverlayActionButton.create(rx + rw - toggleW, y, toggleW, ctl, Component.literal(this.revealSecretInput ? "Hide" : "Show"), b -> {
                     this.revealSecretInput = !this.revealSecretInput;
                     this.rebuildLayout();
                  }).setTone(OverlayActionButton.ButtonTone.SECONDARY)
               );
               y += ctl + 6;
               OverlayActionButton genBtn = OverlayActionButton.create(rx, y, rw, ctl, Component.literal("Generate Accounts"), b -> this.submitGenerate())
                  .setTone(OverlayActionButton.ButtonTone.PRIMARY);
               genBtn.active = !this.busy;
               this.buttons.add(genBtn);
            }
            case IMPORT -> {
               this.placeField(this.field1, rx, y, rw, "user or user:pass (use Clipboard for multi-line)");
               y += ctl + 6;
               int[] bw = this.fitLabelWidths(rw, gap, "Import Text", "From Clipboard");
               OverlayActionButton impBtn = OverlayActionButton.create(rx, y, bw[0], ctl, Component.literal("Import Text"), b -> this.submitImportText(this.field1.getValue()))
                  .setTone(OverlayActionButton.ButtonTone.PRIMARY);
               impBtn.active = !this.busy;
               this.buttons.add(impBtn);
               OverlayActionButton clipBtn = OverlayActionButton.create(rx + bw[0] + gap, y, bw[1], ctl, Component.literal("From Clipboard"), b -> this.submitImportClipboard())
                  .setTone(OverlayActionButton.ButtonTone.SECONDARY);
               clipBtn.active = !this.busy;
               this.buttons.add(clipBtn);
            }
            case SESSION -> {
               this.placeField(this.field1, rx, y, rw, "Minecraft Access Token (masked)");
               this.field1.setMasked(!this.revealSecretInput);
               y += ctl + 4;
               this.placeField(this.field2, rx, y, rw, "Label (optional)");
               y += ctl + 4;
               y = this.addAuthRouteControls(rx, y, rw, ctl, gap);
               OverlayActionButton sessBtn = OverlayActionButton.create(rx, y, rw, ctl, Component.literal("Verify & Add Session"), b -> this.submitAddSession())
                  .setTone(OverlayActionButton.ButtonTone.PRIMARY);
               sessBtn.active = !this.busy;
               this.buttons.add(sessBtn);
            }
            case ALTENING -> {
               this.placeField(this.field1, rx, y, rw, "TheAltening Token (masked)");
               this.field1.setMasked(!this.revealSecretInput);
               y += ctl + 4;
               this.placeField(this.field2, rx, y, rw, "Label (optional)");
               y += ctl + 4;
               y = this.addAuthRouteControls(rx, y, rw, ctl, gap);
               OverlayActionButton altBtn = OverlayActionButton.create(rx, y, rw, ctl, Component.literal("Authenticate & Add"), b -> this.submitAddAltening())
                  .setTone(OverlayActionButton.ButtonTone.PRIMARY);
               altBtn.active = !this.busy;
               this.buttons.add(altBtn);
            }
            case MICROSOFT -> {
               y = this.addAuthRouteControls(rx, y, rw, ctl, gap);
               String msAct = this.oauthPending ? "Cancel Microsoft OAuth" : "Sign in with Microsoft";
               OverlayActionButton msAuthBtn = OverlayActionButton.create(rx, y, rw, ctl, Component.literal(msAct), b -> this.toggleMicrosoftOAuth())
                  .setTone(this.oauthPending ? OverlayActionButton.ButtonTone.DANGER : OverlayActionButton.ButtonTone.PRIMARY);
               this.buttons.add(msAuthBtn);
            }
         }
         return;
      }

      if (this.rightMode == RightMode.NEW_ROUTE) {
         this.placeField(this.field1, rx, y, rw, "Route ID (e.g. de-1, nl-home)");
         y += ctl + 4;
         this.placeField(this.field2, rx, y, rw, "Proxy URL (socks5://u:p@h:p or blank=host)");
         this.field2.setMasked(!this.revealSecretInput);
         y += ctl + 4;
         this.placeField(this.field3, rx, y, rw, "Expected Egress IP (optional pin)");
         y += ctl + 4;
         this.placeField(this.field4, rx, y, rw, "Fallback Egress IP (optional)");
         y += ctl + 5;

         String autoLabel = "Auto-check: " + (this.routeAutoCheck ? "ON" : "OFF");
         String revLabel = this.revealSecretInput ? "Hide URL" : "Show URL";
         int[] optW = this.fitLabelWidths(rw, gap, autoLabel, revLabel);
         this.buttons.add(
            OverlayActionButton.create(rx, y, optW[0], ctl, Component.literal(autoLabel), b -> {
               this.routeAutoCheck = !this.routeAutoCheck;
               this.rebuildLayout();
            }).setTone(this.routeAutoCheck ? OverlayActionButton.ButtonTone.SUCCESS : OverlayActionButton.ButtonTone.SECONDARY)
         );
         this.buttons.add(
            OverlayActionButton.create(rx + optW[0] + gap, y, optW[1], ctl, Component.literal(revLabel), b -> {
               this.revealSecretInput = !this.revealSecretInput;
               this.rebuildLayout();
            }).setTone(OverlayActionButton.ButtonTone.SECONDARY)
         );
         y += ctl + 4;

         int[] bw = this.fitLabelWidths(rw, gap, "Save & Probe", "Cancel");
         OverlayActionButton saveBtn = OverlayActionButton.create(rx, y, bw[0], ctl, Component.literal("Save & Probe"), b -> this.submitSaveRoute())
            .setTone(OverlayActionButton.ButtonTone.PRIMARY);
         saveBtn.active = !this.busy;
         this.buttons.add(saveBtn);
         this.buttons.add(
            OverlayActionButton.create(rx + bw[0] + gap, y, bw[1], ctl, Component.literal("Cancel"), b -> {
               this.rightMode = RightMode.INSPECT;
               this.rebuildLayout();
            }).setTone(OverlayActionButton.ButtonTone.SECONDARY)
         );
         return;
      }

      // Default Mode: INSPECT selected account + Per-Account IP Pinning
      AccountItem acc = this.selectedAccount();
      if (acc == null) {
         return;
      }
      // Reserve 34px at top of right card for account summary text
      y += 34;

      boolean shareArmed = acc.id.equals(this.pendingShareTokenAccountId) && System.currentTimeMillis() < this.pendingShareTokenUntilMs;
      String shareLbl = shareArmed ? "Confirm Copy" : "Share Token";
      int[] row1 = this.fitLabelWidths(rw, gap, "Switch In-Game", "Check", shareLbl);
      OverlayActionButton swBtn = OverlayActionButton.create(rx, y, row1[0], ctl, Component.literal("Switch In-Game"), b -> this.switchToAccount(acc))
         .setTone(OverlayActionButton.ButtonTone.PRIMARY);
      swBtn.active = !this.busy;
      this.buttons.add(swBtn);
      OverlayActionButton chkBtn = OverlayActionButton.create(rx + row1[0] + gap, y, row1[1], ctl, Component.literal("Check"), b -> this.checkAccount(acc.id))
         .setTone(OverlayActionButton.ButtonTone.SECONDARY);
      chkBtn.active = !this.busy;
      this.buttons.add(chkBtn);
      OverlayActionButton tokBtn = OverlayActionButton.create(rx + row1[0] + gap + row1[1] + gap, y, row1[2], ctl, Component.literal(shareLbl), b -> this.shareToken(acc))
         .setTone(shareArmed ? OverlayActionButton.ButtonTone.DANGER : OverlayActionButton.ButtonTone.SECONDARY);
      tokBtn.active = !this.busy;
      this.buttons.add(tokBtn);
      y += ctl + 5;

      // Rename fields (username editable for cracked/generated, label editable for all)
      boolean canRenameUser = "cracked".equals(acc.kind) || "generated".equals(acc.kind);
      int halfW = Math.max(30, (rw - gap - this.buttonWidth("Save")) / 2);
      int saveW = Math.max(34, rw - gap * 2 - halfW * 2);
      if (canRenameUser) {
         this.placeField(this.field1, rx, y, halfW, "Username");
         this.placeField(this.field2, rx + halfW + gap, y, halfW, "Label");
         OverlayActionButton renBtn = OverlayActionButton.create(rx + (halfW + gap) * 2, y, saveW, ctl, Component.literal("Save"), b -> this.submitRename(acc, true))
            .setTone(OverlayActionButton.ButtonTone.SECONDARY);
         renBtn.active = !this.busy;
         this.buttons.add(renBtn);
      } else {
         int lblW = Math.max(40, rw - gap - saveW);
         this.placeField(this.field2, rx, y, lblW, "Label");
         OverlayActionButton renBtn = OverlayActionButton.create(rx + lblW + gap, y, saveW, ctl, Component.literal("Save"), b -> this.submitRename(acc, false))
            .setTone(OverlayActionButton.ButtonTone.SECONDARY);
         renBtn.active = !this.busy;
         this.buttons.add(renBtn);
      }
      y += ctl + 16; // Space for "IP Pinning & Route" subheader

      // Pin mode buttons: Off | Proxy | Strict IP Pin
      int[] pinW = this.fitLabelWidths(rw, 2, "Off", "Proxy", "Strict IP Pin");
      int px = rx;
      this.buttons.add(
         OverlayActionButton.create(px, y, pinW[0], ctl, Component.literal("Off"), b -> {
            this.draftPinMode = ActiveAccountRouteState.PIN_OFF;
            this.draftDirty = true;
            this.rebuildLayout();
         }).setTone(ActiveAccountRouteState.PIN_OFF.equals(this.draftPinMode) ? OverlayActionButton.ButtonTone.FILTER_ON : OverlayActionButton.ButtonTone.FILTER_OFF)
      );
      px += pinW[0] + 2;
      this.buttons.add(
         OverlayActionButton.create(px, y, pinW[1], ctl, Component.literal("Proxy"), b -> {
            this.draftPinMode = ActiveAccountRouteState.PIN_PROXY;
            this.draftDirty = true;
            this.rebuildLayout();
         }).setTone(ActiveAccountRouteState.PIN_PROXY.equals(this.draftPinMode) ? OverlayActionButton.ButtonTone.FILTER_ON : OverlayActionButton.ButtonTone.FILTER_OFF)
      );
      px += pinW[1] + 2;
      this.buttons.add(
         OverlayActionButton.create(px, y, pinW[2], ctl, Component.literal("Strict IP Pin"), b -> {
            this.draftPinMode = ActiveAccountRouteState.PIN_STRICT;
            this.draftDirty = true;
            this.rebuildLayout();
         }).setTone(ActiveAccountRouteState.PIN_STRICT.equals(this.draftPinMode) ? OverlayActionButton.ButtonTone.FILTER_ON : OverlayActionButton.ButtonTone.FILTER_OFF)
      );
      y += ctl + 4;

      // Route cycle row: [<] Route: <id> [>]
      int arrowW = Math.max(18, ctl);
      int routeDisplayW = Math.max(40, rw - arrowW * 2 - 4);
      RouteItem route = this.selectedRoute();
      String routeBtnText = route == null ? "No routes (click + New Route)" : "Route: " + route.id;
      OverlayActionButton prevRoute = OverlayActionButton.create(rx, y, arrowW, ctl, Component.literal("<"), b -> this.cycleRoute(-1))
         .setTone(OverlayActionButton.ButtonTone.SECONDARY);
      prevRoute.active = this.routes.size() > 1;
      this.buttons.add(prevRoute);
      OverlayActionButton curRoute = OverlayActionButton.create(rx + arrowW + 2, y, routeDisplayW, ctl, Component.literal(routeBtnText), b -> this.cycleRoute(1))
         .setTone(OverlayActionButton.ButtonTone.SECONDARY);
      curRoute.active = !this.routes.isEmpty();
      this.buttons.add(curRoute);
      OverlayActionButton nextRoute = OverlayActionButton.create(rx + arrowW + 2 + routeDisplayW + 2, y, arrowW, ctl, Component.literal(">"), b -> this.cycleRoute(1))
         .setTone(OverlayActionButton.ButtonTone.SECONDARY);
      nextRoute.active = this.routes.size() > 1;
      this.buttons.add(nextRoute);
      y += ctl + 4;

      // Apply Pin + Route management row: Apply Pin | Probe | Accept IP
      int[] rActW = this.fitLabelWidths(rw, 2, "Apply Pin", "Probe", "Accept IP");
      int rax = rx;
      OverlayActionButton applyPinBtn = OverlayActionButton.create(rax, y, rActW[0], ctl, Component.literal("Apply Pin"), b -> this.submitApplyPin(acc))
         .setTone(OverlayActionButton.ButtonTone.PRIMARY);
      applyPinBtn.active = !this.busy && (ActiveAccountRouteState.PIN_OFF.equals(this.draftPinMode) || route != null);
      this.buttons.add(applyPinBtn);
      rax += rActW[0] + 2;

      OverlayActionButton probeBtn = OverlayActionButton.create(rax, y, rActW[1], ctl, Component.literal("Probe"), b -> {
         if (route != null) {
            this.probeRoute(route.id);
         }
      }).setTone(OverlayActionButton.ButtonTone.SECONDARY);
      probeBtn.active = !this.busy && route != null;
      this.buttons.add(probeBtn);
      rax += rActW[1] + 2;

      OverlayActionButton acceptBtn = OverlayActionButton.create(rax, y, rActW[2], ctl, Component.literal("Accept IP"), b -> {
         if (route != null) {
            this.acceptRoute(route.id);
         }
      }).setTone(OverlayActionButton.ButtonTone.SUCCESS);
      acceptBtn.active = !this.busy && route != null;
      this.buttons.add(acceptBtn);
      y += ctl + 4;

      // Forget Egress + Delete Managed Route
      int[] rAct2W = this.fitLabelWidths(rw, 2, "Forget Egress", "Delete Route");
      OverlayActionButton forgetBtn = OverlayActionButton.create(rx, y, rAct2W[0], ctl, Component.literal("Forget Egress"), b -> {
         if (route != null && !route.egress.isEmpty()) {
            this.forgetEgress(route.egress);
         }
      }).setTone(OverlayActionButton.ButtonTone.SECONDARY);
      forgetBtn.active = !this.busy && route != null && !route.egress.isEmpty();
      this.buttons.add(forgetBtn);

      OverlayActionButton delRouteBtn = OverlayActionButton.create(rx + rAct2W[0] + 2, y, rAct2W[1], ctl, Component.literal("Delete Route"), b -> {
         if (route != null && route.managed) {
            this.deleteRoute(route.id);
         }
      }).setTone(OverlayActionButton.ButtonTone.DANGER);
      delRouteBtn.active = !this.busy && route != null && route.managed;
      this.buttons.add(delRouteBtn);
   }

   private int addAuthRouteControls(int rx, int y, int rw, int ctl, int gap) {
      String routeLbl = "Auth Route: " + (this.addRouteId.isEmpty() ? "Direct" : this.addRouteId);
      String maskLbl = this.revealSecretInput ? "Hide" : "Show";
      if (this.addTab == AddTab.MICROSOFT) {
         OverlayActionButton routeBtn = OverlayActionButton.create(rx, y, rw, ctl, Component.literal(routeLbl), b -> this.cycleAddRoute())
            .setTone(this.addRouteId.isEmpty() ? OverlayActionButton.ButtonTone.SECONDARY : OverlayActionButton.ButtonTone.SUCCESS);
         this.buttons.add(routeBtn);
      } else {
         int[] w = this.fitLabelWidths(rw, gap, routeLbl, maskLbl);
         OverlayActionButton routeBtn = OverlayActionButton.create(rx, y, w[0], ctl, Component.literal(routeLbl), b -> this.cycleAddRoute())
            .setTone(this.addRouteId.isEmpty() ? OverlayActionButton.ButtonTone.SECONDARY : OverlayActionButton.ButtonTone.SUCCESS);
         this.buttons.add(routeBtn);
         this.buttons.add(OverlayActionButton.create(rx + w[0] + gap, y, w[1], ctl, Component.literal(maskLbl), b -> {
            this.revealSecretInput = !this.revealSecretInput;
            this.rebuildLayout();
         }).setTone(OverlayActionButton.ButtonTone.SECONDARY));
      }
      return y + ctl + 6;
   }

   private void cycleAddRoute() {
      if (this.routes.isEmpty()) {
         this.addRouteId = "";
         this.toast("No routes configured — click '+ New Route' first", GuiColorPalette.write);
         return;
      }
      if (this.addRouteId.isEmpty()) {
         this.addRouteId = this.routes.getFirst().id;
      } else {
         int idx = -1;
         for (int i = 0; i < this.routes.size(); i++) {
            if (this.routes.get(i).id.equals(this.addRouteId)) {
               idx = i;
               break;
            }
         }
         if (idx < 0 || idx + 1 >= this.routes.size()) {
            this.addRouteId = "";
         } else {
            this.addRouteId = this.routes.get(idx + 1).id;
         }
      }
      this.rebuildLayout();
   }

   private void cycleRoute(int delta) {
      if (this.routes.isEmpty()) {
         return;
      }
      int idx = 0;
      for (int i = 0; i < this.routes.size(); i++) {
         if (this.routes.get(i).id.equals(this.draftRouteId)) {
            idx = i;
            break;
         }
      }
      int next = (idx + delta + this.routes.size()) % this.routes.size();
      this.draftRouteId = this.routes.get(next).id;
      this.draftDirty = true;
      this.rebuildLayout();
   }

   private void toggleAddPanel() {
      this.rightMode = this.rightMode == RightMode.ADD ? RightMode.INSPECT : RightMode.ADD;
      this.clearRightFields();
      if (this.rightMode == RightMode.INSPECT) {
         AccountItem sel = this.selectedAccount();
         if (sel != null) {
            this.field1.setValue(sel.username);
            this.field2.setValue(sel.label);
         }
      }
      this.rebuildLayout();
   }

   private void toggleNewRoutePanel() {
      this.rightMode = this.rightMode == RightMode.NEW_ROUTE ? RightMode.INSPECT : RightMode.NEW_ROUTE;
      this.clearRightFields();
      if (this.rightMode == RightMode.NEW_ROUTE) {
         this.routeAutoCheck = true;
      } else {
         AccountItem sel = this.selectedAccount();
         if (sel != null) {
            this.field1.setValue(sel.username);
            this.field2.setValue(sel.label);
         }
      }
      this.rebuildLayout();
   }

   // ---- Daemon Actions ----

   private void runBusyAction(String pendingMsg, DaemonTask task) {
      this.runBusyAction(pendingMsg, task, null);
   }

   private void runBusyAction(String pendingMsg, DaemonTask task, Runnable onSuccessUi) {
      if (this.busy) {
         return;
      }
      this.busy = true;
      this.setStatus(pendingMsg, ACCENT_BLUE);
      this.rebuildLayout();
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            String doneMsg = task.run(mgr);
            JsonObject accRes = mgr.accountList();
            JsonObject routeRes = mgr.routeList();
            List<AccountItem> parsedAccs = parseAccounts(accRes);
            List<RouteItem> parsedRoutes = parseRoutes(routeRes);
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.busy = false;
                  if (onSuccessUi != null) {
                     onSuccessUi.run();
                  }
                  this.accounts = parsedAccs;
                  this.routes = parsedRoutes;
                  this.reconcileSelection(false);
                  this.setStatus(doneMsg, GuiColorPalette.open);
                  this.toast(doneMsg, GuiColorPalette.open);
                  this.rebuildLayout();
               });
            }
         } catch (Throwable t) {
            String err = rootMessage(t);
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.busy = false;
                  this.setStatus(err, GuiColorPalette.poll);
                  this.toast(err, GuiColorPalette.poll);
                  this.rebuildLayout();
               });
            }
         }
      }, Util.ioPool());
   }

   private void toggleMicrosoftOAuth() {
      if (this.oauthPending) {
         String sid = this.oauthSessionId;
         CompletableFuture.runAsync(() -> {
            try {
               MultiDaemonManager.getInstance().accountOAuthCancel(sid);
            } catch (Throwable ignored) {
            }
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.oauthPending = false;
                  this.oauthSessionId = "";
                  this.setStatus("Microsoft OAuth cancelled", GuiColorPalette.close);
                  this.rebuildLayout();
               });
            }
         }, Util.ioPool());
         return;
      }
      String routeId = this.addRouteId.isEmpty() ? null : this.addRouteId;
      this.oauthPending = true;
      this.setStatus(routeId == null ? "Starting Microsoft OAuth sign-in..." : "Starting Microsoft OAuth via route " + routeId + "...", ACCENT_BLUE);
      this.rebuildLayout();
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            JsonObject res = mgr.accountOAuthStart(routeId);
            String url = str(res, "authorize_url");
            String sid = str(res, "session_id");
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.oauthSessionId = sid;
                  if (!url.isEmpty()) {
                     this.minecraft.keyboardHandler.setClipboard(url);
                     Compat263.openUri(Util.getPlatform(), url);
                     this.setStatus("Browser opened (URL copied). Complete sign-in...", ACCENT_BLUE);
                     this.toast("Opened Microsoft login in browser (URL copied)", ACCENT_BLUE);
                  }
                  this.rebuildLayout();
               });
            }
         } catch (Throwable t) {
            String err = rootMessage(t);
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.oauthPending = false;
                  this.oauthSessionId = "";
                  this.setStatus(err, GuiColorPalette.poll);
                  this.toast(err, GuiColorPalette.poll);
                  this.rebuildLayout();
               });
            }
         }
      }, Util.ioPool());
   }

   private void importPrism() {
      this.runBusyAction("Importing Prism Launcher accounts...", mgr -> {
         JsonObject disc = mgr.accountPrismDiscover();
         int found = disc != null && disc.has("accounts") && disc.get("accounts").isJsonArray()
            ? disc.getAsJsonArray("accounts").size()
            : 0;
         if (found == 0) {
            throw new IOException("No Prism Launcher accounts found on this system");
         }
         JsonObject imp = mgr.accountPrismImport(null);
         int imported = numInt(imp, "count", 0);
         return "Imported " + imported + " Prism account(s)";
      });
   }

   private void importModrinth() {
      this.runBusyAction("Importing Modrinth App accounts...", mgr -> {
         JsonObject disc = mgr.accountModrinthDiscover();
         int found = disc != null && disc.has("accounts") && disc.get("accounts").isJsonArray()
            ? disc.getAsJsonArray("accounts").size()
            : 0;
         if (found == 0) {
            String err = str(disc, "error");
            String path = str(disc, "path");
            if (!err.isEmpty()) {
               throw new IOException("Modrinth App discovery failed: " + err);
            }
            throw new IOException("No Modrinth App accounts found" + (path.isEmpty() ? "" : " (" + path + ")"));
         }
         JsonObject imp = mgr.accountModrinthImport(null);
         int imported = numInt(imp, "count", 0);
         return "Imported " + imported + " Modrinth account(s)";
      });
   }

   private void switchToAccount(AccountItem acc) {
      if (acc == null || this.busy) {
         return;
      }
      this.busy = true;
      this.setStatus("Switching to " + acc.username + "...", ACCENT_BLUE);
      this.rebuildLayout();
      MinecraftAccountSwitcher.switchToAccountAsync(acc.id).thenAccept(res -> {
         if (this.minecraft != null) {
            this.minecraft.execute(() -> {
               if (this.closed) {
                  return;
               }
               this.busy = false;
               if (res.ok()) {
                  this.setStatus(res.message(), GuiColorPalette.open);
                  this.toast(res.message(), GuiColorPalette.open);
               } else {
                  this.setStatus(res.message(), GuiColorPalette.poll);
                  this.toast(res.message(), GuiColorPalette.poll);
               }
               this.loadAllAsync(true);
            });
         }
      });
   }

   private void restoreDefault() {
      if (this.busy) {
         return;
      }
      this.busy = true;
      this.setStatus("Restoring default Minecraft account...", ACCENT_BLUE);
      this.rebuildLayout();
      MinecraftAccountSwitcher.restoreDefaultAccountAsync().thenAccept(res -> {
         if (this.minecraft != null) {
            this.minecraft.execute(() -> {
               if (this.closed) {
                  return;
               }
               this.busy = false;
               this.setStatus(res.message(), res.ok() ? GuiColorPalette.open : GuiColorPalette.poll);
               this.toast(res.message(), res.ok() ? GuiColorPalette.open : GuiColorPalette.poll);
               this.loadAllAsync(true);
            });
         }
      });
   }

   private void removeAccount(AccountItem acc) {
      if (acc == null) {
         return;
      }
      this.runBusyAction("Removing " + acc.username + "...", mgr -> {
         mgr.accountRemove(acc.id);
         return "Removed account " + acc.username;
      }, () -> {
         if (acc.id.equals(this.selectedAccountId)) {
            this.selectedAccountId = "";
         }
      });
   }

   private void checkAccount(String id) {
      this.runBusyAction(id == null ? "Checking all accounts..." : "Checking account...", mgr -> {
         JsonObject res = mgr.accountCheck(id);
         int n = res != null && res.has("results") && res.get("results").isJsonArray() ? res.getAsJsonArray("results").size() : 0;
         return "Checked " + n + " account(s)";
      });
   }

   private void clearExpired() {
      this.runBusyAction("Clearing expired accounts...", mgr -> {
         JsonObject res = mgr.accountClearExpired();
         int removed = numInt(res, "removed", 0);
         return "Removed " + removed + " expired account(s)";
      });
   }

   private void shareToken(AccountItem acc) {
      if (acc == null) {
         return;
      }
      long now = System.currentTimeMillis();
      if (!acc.id.equals(this.pendingShareTokenAccountId) || now >= this.pendingShareTokenUntilMs) {
         this.pendingShareTokenAccountId = acc.id;
         this.pendingShareTokenUntilMs = now + 5000L;
         this.setStatus("Click 'Confirm Copy' within 5s to copy raw Bearer token to clipboard", GuiColorPalette.write);
         this.toast("Warning: copies sensitive Bearer token! Click Confirm Copy to proceed.", GuiColorPalette.write);
         this.rebuildLayout();
         return;
      }
      this.pendingShareTokenAccountId = "";
      this.pendingShareTokenUntilMs = 0L;
      this.runBusyAction("Exporting session token...", mgr -> {
         JsonObject res = mgr.accountExportToken(acc.id);
         String tok = str(res, "access_token");
         if (tok.isEmpty()) {
            throw new IOException("No exportable session token");
         }
         if (this.minecraft != null) {
            this.minecraft.execute(() -> {
               if (!this.closed) {
                  this.minecraft.keyboardHandler.setClipboard(tok);
               }
            });
         }
         return "Copied session token for " + acc.username + " to clipboard";
      });
   }

   private void submitRename(AccountItem acc, boolean includeUsername) {
      String newUser = includeUsername ? trim(this.field1.getValue()) : null;
      String newLabel = trim(this.field2.getValue());
      this.runBusyAction("Updating account...", mgr -> {
         mgr.accountRename(acc.id, newUser, newLabel);
         return "Saved account details";
      });
   }

   private void submitApplyPin(AccountItem acc) {
      String mode = this.draftPinMode;
      String routeId = ActiveAccountRouteState.PIN_OFF.equals(mode) ? null : this.draftRouteId;
      this.draftDirty = false;
      this.runBusyAction("Saving IP pin policy...", mgr -> {
         JsonObject res = mgr.accountSetPin(acc.id, mode, routeId);
         if (res != null && res.has("gateway") && res.get("gateway").isJsonObject()) {
            ActiveAccountRouteState.getInstance().updateFromGatewayStatus(res.getAsJsonObject("gateway"));
         }
         if (ActiveAccountRouteState.PIN_OFF.equals(mode)) {
            return "Disabled IP pinning for " + acc.username;
         }
         return "Pinned " + acc.username + " -> " + routeId + " (" + mode + ")";
      });
   }

   private void probeRoute(String routeId) {
      this.runBusyAction("Probing route " + routeId + "...", mgr -> {
         JsonObject res = mgr.routeProbe(routeId);
         boolean ok = bool(res, "ok", false);
         String egress = str(res, "egress");
         String prob = str(res, "problem");
         if (!ok) {
            throw new IOException("Route " + routeId + " failed: " + (prob.isEmpty() ? "unreachable" : prob));
         }
         return "Route " + routeId + " OK -> " + (egress.isEmpty() ? "checked" : egress);
      });
   }

   private void acceptRoute(String routeId) {
      this.runBusyAction("Accepting current egress IP for " + routeId + "...", mgr -> {
         JsonObject res = mgr.routeAccept(routeId);
         String pinned = str(res, "pinned");
         return "Pinned " + routeId + " to " + (pinned.isEmpty() ? "current egress" : pinned);
      });
   }

   private void forgetEgress(String ip) {
      this.runBusyAction("Forgetting egress history for " + ip + "...", mgr -> {
         mgr.egressForget(ip);
         return "Forgot egress history for " + ip;
      });
   }

   private void deleteRoute(String routeId) {
      this.runBusyAction("Deleting route " + routeId + "...", mgr -> {
         mgr.routeDelete(routeId);
         return "Deleted route " + routeId;
      }, () -> {
         if (routeId.equals(this.draftRouteId)) {
            this.draftRouteId = "";
         }
         if (routeId.equals(this.addRouteId)) {
            this.addRouteId = "";
         }
      });
   }

   private void submitAddCracked() {
      String user = trim(this.field1.getValue());
      String label = trim(this.field2.getValue());
      if (user.isEmpty()) {
         this.toast("Enter a username first", GuiColorPalette.write);
         return;
      }
      this.runBusyAction("Adding cracked account...", mgr -> {
         mgr.accountAddCracked(user, label);
         return "Added cracked account " + user;
      }, () -> this.rightMode = RightMode.INSPECT);
   }

   private void submitGenerate() {
      String countRaw = trim(this.field1.getValue());
      int count = 5;
      if (!countRaw.isEmpty()) {
         try {
            count = Integer.parseInt(countRaw);
         } catch (NumberFormatException e) {
            this.toast("Count must be a number (1-50)", GuiColorPalette.write);
            return;
         }
      }
      final int finalCount = Math.clamp(count, 1, 50);
      String pwMode = trim(this.field2.getValue());
      String sharedPw = trim(this.field3.getValue());
      this.runBusyAction("Generating " + finalCount + " accounts...", mgr -> {
         JsonObject res = mgr.accountGenerateCracked(finalCount, pwMode.isEmpty() ? "none" : pwMode, sharedPw);
         int added = numInt(res, "count", 0);
         return "Generated " + added + " account(s)";
      }, () -> this.rightMode = RightMode.INSPECT);
   }

   private void submitImportClipboard() {
      String clip = this.minecraft != null ? this.minecraft.keyboardHandler.getClipboard() : "";
      if (clip == null || clip.isBlank()) {
         this.toast("Clipboard is empty", GuiColorPalette.write);
         return;
      }
      this.submitImportText(clip);
   }

   private void submitImportText(String raw) {
      if (raw == null || raw.isBlank()) {
         this.toast("Enter account lines first", GuiColorPalette.write);
         return;
      }
      this.runBusyAction("Importing account list...", mgr -> {
         JsonObject res = mgr.accountImportLines(raw);
         int added = numInt(res, "count", 0);
         return "Imported " + added + " account(s)";
      }, () -> this.rightMode = RightMode.INSPECT);
   }

   private void submitAddSession() {
      String token = trim(this.field1.getValue());
      String label = trim(this.field2.getValue());
      String routeId = this.addRouteId.isEmpty() ? null : this.addRouteId;
      if (token.isEmpty()) {
         this.toast("Enter a session access token", GuiColorPalette.write);
         return;
      }
      this.runBusyAction("Validating Minecraft session token...", mgr -> {
         JsonObject res = mgr.accountAddSession(token, label, routeId);
         String user = res != null && res.has("account") && res.get("account").isJsonObject()
            ? str(res.getAsJsonObject("account"), "username")
            : "session";
         return "Added session account " + user;
      }, () -> this.rightMode = RightMode.INSPECT);
   }

   private void submitAddAltening() {
      String token = trim(this.field1.getValue());
      String label = trim(this.field2.getValue());
      String routeId = this.addRouteId.isEmpty() ? null : this.addRouteId;
      if (token.isEmpty()) {
         this.toast("Enter a TheAltening token", GuiColorPalette.write);
         return;
      }
      this.runBusyAction("Authenticating TheAltening token...", mgr -> {
         JsonObject res = mgr.accountAddAltening(token, label, routeId);
         String user = res != null && res.has("account") && res.get("account").isJsonObject()
            ? str(res.getAsJsonObject("account"), "username")
            : "altening";
         return "Added TheAltening account " + user;
      }, () -> this.rightMode = RightMode.INSPECT);
   }

   private void submitSaveRoute() {
      String id = trim(this.field1.getValue());
      String proxy = trim(this.field2.getValue());
      String expect = trim(this.field3.getValue());
      String fallback = trim(this.field4.getValue());
      if (id.isEmpty()) {
         this.toast("Enter a route ID (e.g. de-1)", GuiColorPalette.write);
         return;
      }
      boolean autoCheck = this.routeAutoCheck;
      this.runBusyAction("Saving & probing route " + id + "...", mgr -> {
         JsonObject res = mgr.routeUpsert(id, "", proxy, autoCheck, expect, fallback, false, true);
         boolean ok = bool(res, "ok", false);
         String egress = str(res, "egress");
         String prob = str(res, "problem");
         if (ok) {
            return "Saved route " + id + (egress.isEmpty() ? "" : " -> " + egress);
         }
         return "Saved route " + id + " (probe: " + (prob.isEmpty() ? "pending" : prob) + ")";
      }, () -> {
         this.draftRouteId = id;
         this.rightMode = RightMode.INSPECT;
      });
   }

   // ---- Rendering & Input ----

   @Override
   public void extractRenderState(GuiGraphicsExtractor graphics, int mouseX, int mouseY, float delta) {
      int vx = UiVirtualScale.init_I_D(mouseX);
      int vy = UiVirtualScale.init_I_D(mouseY);
      UiVirtualScale.init_V_GuiGraphicsExtract(graphics);

      try {
         UiPrimitives.init(graphics, UiRect.init(0, 0, this.virtualWidth(), this.virtualHeight()), GuiColorPalette.init);
         this.drawCard(graphics, this.panelX(), this.panelY(), this.panelWidth(), this.headerCardHeight(), GuiColorPalette.load);

         int headerY = this.centeredTextY(this.topRowY(), this.controlHeight());
         this.drawText(graphics, "Accounts", this.titleX(), headerY, GuiColorPalette.flush, false);

         ActiveAccountRouteState routeState = ActiveAccountRouteState.getInstance();
         String activeUser = this.minecraft != null && this.minecraft.getUser() != null ? this.minecraft.getUser().getName() : "";
         String pinBanner = routeState.statusBanner();
         String activeInfo = "Active: " + activeUser + (pinBanner.isEmpty() ? "" : "  " + pinBanner);
         int infoX = this.titleX() + this.textWidth("Accounts") + 10;
         int infoMaxW = Math.max(40, this.inputX() + this.inputWidth() - this.buttonWidth("Refresh") - this.buttonWidth("Default MC") - 16 - infoX);
         int infoColor = routeState.checkConnectAllowed() != null ? GuiColorPalette.poll : (pinBanner.isEmpty() ? GuiColorPalette.close : GuiColorPalette.open);
         this.drawText(graphics, activeInfo, infoX, headerY, infoColor, false, infoMaxW);

         if (this.isCompact()) {
            this.drawText(graphics, "Window too small.", this.inputX(), this.actionRowY(), GuiColorPalette.close, false);
         } else {
            // Left list card + Right inspector card
            this.drawCard(graphics, this.leftCardX(), this.bodyY(), this.leftCardW(), this.bodyH(), GuiColorPalette.read);
            this.drawCard(graphics, this.rightCardX(), this.bodyY(), this.rightCardW(), this.bodyH(), GuiColorPalette.read);

            // Left card header
            List<AccountItem> filtered = this.filteredAccounts();
            String listTitle = filtered.size() == this.accounts.size()
               ? this.accounts.size() + " accounts"
               : filtered.size() + " / " + this.accounts.size() + " accounts";
            int lhY = this.centeredTextY(this.bodyY() + 4, 12);
            this.drawText(graphics, listTitle, this.leftCardX() + 6, lhY, GuiColorPalette.flush, false, this.leftCardW() / 2);
            this.drawText(
               graphics,
               this.statusBanner,
               this.leftCardX() + this.leftCardW() / 2,
               lhY,
               this.statusColor,
               false,
               Math.max(20, this.leftCardW() / 2 - 6)
            );

            UiClipStack.getInstance().push(
               graphics,
               UiRect.init(this.rowLeft(), this.listTop(), Math.max(0, this.rowRight() - this.rowLeft()), Math.max(0, this.listBottom() - this.listTop()))
            );
            try {
               for (AccountRow row : this.rows) {
                  this.renderAccountRow(graphics, row, vx, vy);
               }
            } finally {
               UiClipStack.getInstance().pop(graphics);
            }

            if (filtered.isEmpty()) {
               String emptyMsg = this.accounts.isEmpty()
                  ? "No accounts yet. Click + Microsoft, Import Prism, Import Modrinth, or + Add / Import."
                  : "No accounts match the current filter.";
               this.drawText(graphics, emptyMsg, this.rowLeft() + 4, this.listTop() + 6, GuiColorPalette.close, false, this.rowWidth() - 8);
            }

            ScrollbarMetricsHelper.Metrics sb = this.scrollbarMetrics(filtered.size());
            ScrollbarMetricsHelper.render(graphics, sb, sb.containsTrack(vx, vy), this.scrollbarDragging);

            this.renderRightPanelText(graphics);
         }

         for (OverlayActionButton button : this.buttons) {
            OverlayActionButton.render(graphics, this.font, button, vx, vy);
         }

         super.extractRenderState(graphics, vx, vy, delta);
      } finally {
         UiVirtualScale.load_V_GuiGraphicsExtract(graphics);
      }
   }

   private void renderAccountRow(GuiGraphicsExtractor graphics, AccountRow row, int mouseX, int mouseY) {
      AccountItem acc = row.account;
      boolean selected = acc.id.equals(this.selectedAccountId);
      int x = this.rowLeft();
      int y = row.y;
      int w = this.rowWidth();
      int h = this.rowHeight();

      int fill = row.active ? successColor(858052714) : (selected ? outlineColor(606804509) : 403771667);
      UiPrimitives.load(graphics, UiRect.init(x, y, w, h), 4, fill);
      if (row.active) {
         UiPrimitives.load(graphics, UiRect.init(x, y + 2, 2, h - 4), 1, successColor(GuiColorPalette.sync));
      } else if (selected) {
         UiPrimitives.load(graphics, UiRect.init(x, y + 2, 2, h - 4), 1, outlineColor(-10866632));
      }

      int ty = this.centeredTextY(y, h);
      String tag = providerTag(acc.kind);
      int tagColor = providerColor(acc.kind);
      int tagW = this.textWidth(tag) + 6;
      this.drawText(graphics, tag, x + 6, ty, tagColor, false, tagW);

      int nameX = x + 6 + tagW + 2;
      int rightLimit = row.useButton.getX() - 4;
      String pinBadge = pinBadge(acc);
      int pinW = pinBadge.isEmpty() ? 0 : Math.min(92, this.textWidth(pinBadge) + 4);
      int pinX = rightLimit - pinW;
      int nameMaxW = Math.max(24, pinX - 4 - nameX);

      String title = acc.label.isEmpty() ? acc.username : acc.username + " (" + acc.label + ")";
      int nameColor = row.active ? GuiColorPalette.open : statusTextColor(acc.lastStatus);
      this.drawText(graphics, title, nameX, ty, nameColor, false, nameMaxW);

      if (!pinBadge.isEmpty() && pinW > 8) {
         int pinColor = ActiveAccountRouteState.PIN_STRICT.equals(acc.pinMode) ? ACCENT_BLUE : GuiColorPalette.close;
         this.drawText(graphics, pinBadge, pinX, ty, pinColor, false, pinW);
      }

      OverlayActionButton.render(graphics, this.font, row.useButton, mouseX, mouseY);
      OverlayActionButton.render(graphics, this.font, row.deleteButton, mouseX, mouseY);
   }

   private void renderRightPanelText(GuiGraphicsExtractor graphics) {
      int rx = this.rightInnerX();
      int rw = this.rightInnerW();
      int headerY = this.centeredTextY(this.bodyY() + 4, 12);

      if (this.rightMode == RightMode.ADD) {
         this.drawText(graphics, "Add Account", rx, headerY, GuiColorPalette.flush, false, rw);
         return;
      }
      if (this.rightMode == RightMode.NEW_ROUTE) {
         this.drawText(graphics, "New / Edit Managed Route", rx, headerY, GuiColorPalette.flush, false, rw);
         int noteY = this.rightContentTop() + (this.controlHeight() + 4) * 6 + 6;
         if (noteY + 12 < this.bodyY() + this.bodyH() - 4) {
            this.drawText(graphics, "Supports socks5://, socks4://, http://, or blank for host.", rx, noteY, GuiColorPalette.close, false, rw);
         }
         return;
      }

      this.drawText(graphics, "Account & IP Pinning", rx, headerY, GuiColorPalette.flush, false, rw);
      AccountItem acc = this.selectedAccount();
      if (acc == null) {
         this.drawText(graphics, "Select an account on the left to manage switching and IP pinning.", rx, this.rightContentTop() + 4, GuiColorPalette.close, false, rw);
         return;
      }

      int y = this.rightContentTop();
      this.drawText(graphics, acc.username + "  [" + providerTag(acc.kind) + "]", rx, y, GuiColorPalette.flush, false, rw);
      this.drawText(graphics, "UUID: " + acc.playerUuid, rx, y + 11, GuiColorPalette.close, false, rw);
      this.drawText(graphics, "Status: " + acc.lastStatus, rx, y + 22, statusTextColor(acc.lastStatus), false, rw);

      int ctl = this.controlHeight();
      int pinHeaderY = y + 34 + (ctl + 5) + (ctl + 4);
      this.drawText(graphics, "Per-Account IP Pinning (Tazzyronth Gateway)", rx, pinHeaderY, ACCENT_BLUE, false, rw);

      // Route telemetry below route action buttons
      int infoY = pinHeaderY + 12 + (ctl + 4) * 4 + 4;
      RouteItem r = this.selectedRoute();
      if (r != null && infoY + 34 < this.bodyY() + this.bodyH()) {
         this.drawText(graphics, "Via: " + r.via, rx, infoY, GuiColorPalette.close, false, rw);
         String egLine = "Egress: " + (r.egress.isEmpty() ? "(not probed)" : r.egress) + (r.pinned.isEmpty() ? "" : "  Pin: " + r.pinned);
         this.drawText(graphics, egLine, rx, infoY + 11, r.ok ? GuiColorPalette.open : GuiColorPalette.close, false, rw);
         String stLine = !r.problem.isEmpty() ? "Problem: " + r.problem : (r.checked ? (r.ok ? "Route healthy (fail-closed armed)" : "Route unhealthy") : "Unchecked (click Probe)");
         this.drawText(graphics, stLine, rx, infoY + 22, !r.problem.isEmpty() ? GuiColorPalette.poll : GuiColorPalette.close, false, rw);
      } else if (r == null && infoY + 12 < this.bodyY() + this.bodyH()) {
         this.drawText(graphics, "No routes yet — click '+ New Route' to pin a proxy or IP.", rx, infoY, GuiColorPalette.close, false, rw);
      }
   }

   @Override
   public boolean keyPressed(KeyEvent input) {
      if (Compat263.keyEventGlfwKey(input) == 256) {
         if (this.rightMode != RightMode.INSPECT) {
            this.rightMode = RightMode.INSPECT;
            this.rebuildLayout();
            return true;
         }
         this.onClose();
         return true;
      }
      return super.keyPressed(input);
   }

   @Override
   public boolean mouseClicked(MouseButtonEvent event, boolean doubleClick) {
      MouseButtonEvent ve = toVirtual(event);
      if (Compat263.mouseEventGlfwButton(ve) != 0) {
         return super.mouseClicked(ve, doubleClick);
      }
      if (!this.isCompact()) {
         ScrollbarMetricsHelper.Metrics sb = this.scrollbarMetrics(this.filteredAccounts().size());
         if (sb.isScrollable() && sb.containsTrack(ve.x(), ve.y())) {
            this.scrollbarDragging = true;
            this.thumbGrabOffset = sb.containsThumb(ve.x(), ve.y())
               ? Math.max(0, (int)Math.round(ve.y()) - sb.thumbY())
               : sb.thumbHeight() / 2;
            this.scrollOffset = clampScroll(ScrollbarMetricsHelper.scrollOffsetForMouseY(sb, ve.y(), this.thumbGrabOffset), sb.maxScroll());
            this.scroll.jumpTo(this.scrollOffset, sb.maxScroll());
            this.rebuildLayout();
            this.unfocusFields();
            return true;
         }
      }

      for (OverlayActionButton button : this.buttons) {
         if (OverlayActionButton.handleClick(button, ve.x(), ve.y(), 0)) {
            return true;
         }
      }

      for (AccountRow row : this.rows) {
         if (isOver(row.useButton, ve.x(), ve.y())) {
            OverlayActionButton.handleClick(row.useButton, ve.x(), ve.y(), 0);
            return true;
         }
         if (isOver(row.deleteButton, ve.x(), ve.y())) {
            OverlayActionButton.handleClick(row.deleteButton, ve.x(), ve.y(), 0);
            return true;
         }
         if (ve.x() >= this.rowLeft() && ve.x() < this.rowRight() && ve.y() >= row.y && ve.y() < row.y + this.rowHeight()) {
            this.rightMode = RightMode.INSPECT;
            this.selectAccount(row.account, true);
            return true;
         }
      }

      this.unfocusFields();
      return super.mouseClicked(ve, doubleClick);
   }

   @Override
   public boolean mouseReleased(MouseButtonEvent event) {
      if (this.scrollbarDragging) {
         this.scrollbarDragging = false;
         return true;
      }
      return super.mouseReleased(toVirtual(event));
   }

   @Override
   public boolean mouseDragged(MouseButtonEvent event, double dx, double dy) {
      MouseButtonEvent ve = toVirtual(event);
      if (this.scrollbarDragging) {
         ScrollbarMetricsHelper.Metrics sb = this.scrollbarMetrics(this.filteredAccounts().size());
         this.scrollOffset = clampScroll(ScrollbarMetricsHelper.scrollOffsetForMouseY(sb, ve.y(), this.thumbGrabOffset), sb.maxScroll());
         this.scroll.jumpTo(this.scrollOffset, sb.maxScroll());
         this.rebuildLayout();
         return true;
      }
      return super.mouseDragged(ve, UiVirtualScale.init_D_D(dx), UiVirtualScale.init_D_D(dy));
   }

   @Override
   public boolean mouseScrolled(double x, double y, double scrollX, double scrollY) {
      double vx = UiVirtualScale.init_D_D(x);
      double vy = UiVirtualScale.init_D_D(y);
      if (!this.isCompact()
         && vx >= this.leftCardX()
         && vx < this.leftCardX() + this.leftCardW()
         && vy >= this.bodyY()
         && vy < this.bodyY() + this.bodyH()) {
         int maxScroll = this.maxScroll(this.filteredAccounts().size());
         if (maxScroll > 0) {
            this.scrollOffset = clampScroll(this.scrollOffset - (int)Math.signum(scrollY) * this.rowPitch(), maxScroll);
            this.scroll.setOffset(this.scrollOffset, maxScroll);
            this.rebuildLayout();
         }
         return true;
      }
      return super.mouseScrolled(vx, vy, scrollX, scrollY);
   }

   // ---- Layout Geometry ----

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
      return Math.max(100, this.panelWidth() - 12);
   }

   private int controlHeight() {
      return UiDensityMetrics.scaledHeight(16);
   }

   private int topRowY() {
      return this.panelY() + 5;
   }

   private int actionRowY() {
      return this.topRowY() + this.controlHeight() + 4;
   }

   private int filterRowY() {
      return this.actionRowY() + this.controlHeight() + 4;
   }

   private int headerCardHeight() {
      return this.filterRowY() + this.controlHeight() + 5 - this.panelY();
   }

   private int titleX() {
      return this.inputX() + this.buttonWidth("Back") + 6;
   }

   private int searchX() {
      return this.inputX() + this.inputWidth() * 65 / 100;
   }

   private int searchY() {
      return this.filterRowY();
   }

   private int searchWidth() {
      return Math.max(60, this.inputX() + this.inputWidth() - this.searchX());
   }

   private int bodyY() {
      return this.panelY() + this.headerCardHeight() + 5;
   }

   private int bodyH() {
      return Math.max(120, this.virtualHeight() - 8 - this.bodyY());
   }

   private int leftCardX() {
      return this.panelX();
   }

   private int leftCardW() {
      return Math.max(180, (this.panelWidth() - 5) * 56 / 100);
   }

   private int rightCardX() {
      return this.leftCardX() + this.leftCardW() + 5;
   }

   private int rightCardW() {
      return Math.max(140, this.panelX() + this.panelWidth() - this.rightCardX());
   }

   private int rightInnerX() {
      return this.rightCardX() + 6;
   }

   private int rightInnerW() {
      return Math.max(80, this.rightCardW() - 12);
   }

   private int rightContentTop() {
      return this.bodyY() + 20;
   }

   private int listTop() {
      return this.bodyY() + 20;
   }

   private int listBottom() {
      return this.bodyY() + this.bodyH() - 5;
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

   private int rowButtonHeight() {
      return Math.max(14, this.rowHeight() - 4);
   }

   private int scrollbarX() {
      return this.leftCardX() + this.leftCardW() - 4 - 6;
   }

   private int rowLeft() {
      return this.leftCardX() + 5;
   }

   private int rowRight() {
      return this.scrollbarX() - 2;
   }

   private int rowWidth() {
      return Math.max(1, this.rowRight() - this.rowLeft());
   }

   private int maxScroll(int count) {
      return Math.max(0, count * this.rowPitch() - 2 - this.listViewportH());
   }

   private ScrollbarMetricsHelper.Metrics scrollbarMetrics(int count) {
      int contentPx = Math.max(0, count * this.rowPitch() - 2);
      int max = this.maxScroll(count);
      this.scrollOffset = clampScroll(this.scrollOffset, max);
      this.scroll.jumpTo(this.scrollOffset, max);
      return ScrollbarMetricsHelper.compute(contentPx, this.listViewportH(), this.scrollbarX(), this.listTop(), 6, this.listViewportH(), this.scrollOffset);
   }

   private boolean isCompact() {
      return this.panelWidth() < 360 || this.virtualHeight() < this.bodyY() + 90;
   }

   private void placeField(MsdfEditBox box, int x, int y, int w, String hint) {
      box.visible = true;
      box.active = true;
      box.setMasked(false);
      box.setX(x);
      box.setY(y);
      box.setSize(Math.max(20, w), this.controlHeight());
      box.setHint(Component.literal(hint));
   }

   private void hideAllRightFields() {
      for (MsdfEditBox b : new MsdfEditBox[]{this.field1, this.field2, this.field3, this.field4}) {
         if (b != null) {
            b.visible = false;
            b.active = false;
            b.setMasked(false);
            b.setFocused(false);
         }
      }
   }

   private void clearRightFields() {
      for (EditBox b : new EditBox[]{this.field1, this.field2, this.field3, this.field4}) {
         if (b != null) {
            b.setValue("");
         }
      }
   }

   private void unfocusFields() {
      for (EditBox b : new EditBox[]{this.searchField, this.field1, this.field2, this.field3, this.field4}) {
         if (b != null) {
            b.setFocused(false);
         }
      }
      this.setFocused(null);
   }

   private void setStatus(String message, int color) {
      this.statusBanner = message == null ? "" : message;
      this.statusColor = color;
   }

   private int[] fitLabelWidths(int availableWidth, int gap, String... labels) {
      int[] widths = new int[labels.length];
      int total = Math.max(0, labels.length - 1) * gap;
      for (int i = 0; i < labels.length; i++) {
         widths[i] = this.buttonWidth(labels[i]);
         total += widths[i];
      }
      if (total <= availableWidth) {
         return widths;
      }
      int gaps = Math.max(0, labels.length - 1) * Math.max(0, gap);
      int usable = Math.max(labels.length, availableWidth - gaps);
      int prefTotal = 0;
      for (int w : widths) {
         prefTotal += Math.max(1, w);
      }
      int assigned = 0;
      int[] scaled = new int[labels.length];
      for (int i = 0; i < labels.length; i++) {
         scaled[i] = i == labels.length - 1
            ? Math.max(1, usable - assigned)
            : Math.max(1, Math.round((float)(Math.max(1, widths[i]) * usable) / prefTotal));
         assigned += scaled[i];
      }
      return scaled;
   }

   private int centeredTextY(int y, int height) {
      return y + Math.max(0, (height - 9) / 2);
   }

   private int textWidth(String text) {
      return UiTextStyleHelper.init(this.font, text == null ? "" : text, THEME.init_Identifier_l(UiTextStyleRole.read), 0);
   }

   private int buttonWidth(String label) {
      return UiDensityMetrics.buttonWidthForText(this.textWidth(label));
   }

   private void drawText(GuiGraphicsExtractor graphics, String text, int x, int y, int color, boolean center) {
      this.drawText(graphics, text, x, y, color, center, Integer.MAX_VALUE);
   }

   private void drawText(GuiGraphicsExtractor graphics, String text, int x, int y, int color, boolean center, int maxWidth) {
      Font renderer = this.font;
      Identifier font = THEME.init_Identifier_l(UiTextStyleRole.read);
      String value = text == null ? "" : text;
      if (maxWidth != Integer.MAX_VALUE && !center) {
         UiTextStyleHelper.init(graphics, renderer, value, font, color, x, y, Math.max(1, maxWidth), false);
      } else {
         if (maxWidth != Integer.MAX_VALUE) {
            value = UiTextStyleHelper.init(renderer, value, maxWidth, font, color);
         }
         int w = UiTextStyleHelper.init(renderer, value, font, color);
         int drawX = center ? x - w / 2 : x;
         UiTextStyleHelper.init(graphics, renderer, value, font, color, drawX, y, false);
      }
   }

   private static boolean isOver(OverlayActionButton btn, double mx, double my) {
      return btn != null && btn.visible && mx >= btn.getX() && mx < btn.getX() + btn.getWidth() && my >= btn.getY() && my < btn.getY() + btn.getHeight();
   }

   private static int clampScroll(int value, int maxScroll) {
      return Math.max(0, Math.min(maxScroll, value));
   }

   private static int outlineColor(int argb) {
      return ThemePaletteManager.recolor(argb, ThemePaletteManager.ColorRole.OUTLINE);
   }

   private static int successColor(int argb) {
      return ThemePaletteManager.recolor(argb, ThemePaletteManager.ColorRole.SUCCESS);
   }

   private static String providerTag(String kind) {
      return switch (kind) {
         case "microsoft" -> "MS";
         case "prism" -> "PRISM";
         case "modrinth" -> "MODRINTH";
         case "session" -> "SESS";
         case "cracked" -> "CRACK";
         case "generated" -> "GEN";
         case "altening" -> "ALT";
         default -> kind.toUpperCase(Locale.ROOT);
      };
   }

   private static int providerColor(String kind) {
      return switch (kind) {
         case "microsoft", "prism", "modrinth" -> GuiColorPalette.open;
         case "session" -> ACCENT_BLUE;
         case "altening" -> GuiColorPalette.write;
         default -> GuiColorPalette.close;
      };
   }

   private static int statusTextColor(String status) {
      if (status == null) {
         return GuiColorPalette.flush;
      }
      String s = status.toLowerCase(Locale.ROOT);
      if (s.contains("expired") || s.contains("invalid") || s.contains("fail")) {
         return GuiColorPalette.poll;
      }
      if ("ok".equals(s) || s.contains("valid")) {
         return GuiColorPalette.flush;
      }
      return GuiColorPalette.flush;
   }

   private static String pinBadge(AccountItem acc) {
      if (ActiveAccountRouteState.PIN_OFF.equals(acc.pinMode) || acc.routeId.isEmpty()) {
         return "";
      }
      String pfx = ActiveAccountRouteState.PIN_STRICT.equals(acc.pinMode) ? "PIN:" : "PRX:";
      return pfx + acc.routeId;
   }

   private static List<AccountItem> parseAccounts(JsonObject res) {
      List<AccountItem> out = new ArrayList<>();
      if (res == null || !res.has("accounts") || !res.get("accounts").isJsonArray()) {
         return out;
      }
      JsonArray arr = res.getAsJsonArray("accounts");
      for (JsonElement el : arr) {
         if (!el.isJsonObject()) {
            continue;
         }
         JsonObject o = el.getAsJsonObject();
         String uuid = str(o, "player_uuid");
         if (uuid.isEmpty()) {
            uuid = str(o, "uuid");
         }
         out.add(new AccountItem(
            str(o, "id"),
            str(o, "kind"),
            str(o, "username"),
            uuid,
            str(o, "label"),
            ActiveAccountRouteState.normalizePinMode(str(o, "pin_mode")),
            str(o, "route_id"),
            str(o, "pinned_egress"),
            str(o, "last_status")
         ));
      }
      return out;
   }

   private static List<RouteItem> parseRoutes(JsonObject res) {
      List<RouteItem> out = new ArrayList<>();
      if (res == null || !res.has("routes") || !res.get("routes").isJsonArray()) {
         return out;
      }
      JsonArray arr = res.getAsJsonArray("routes");
      for (JsonElement el : arr) {
         if (!el.isJsonObject()) {
            continue;
         }
         JsonObject o = el.getAsJsonObject();
         out.add(new RouteItem(
            str(o, "id"),
            str(o, "label"),
            bool(o, "managed", false),
            str(o, "via"),
            bool(o, "checked", false),
            bool(o, "ok", false),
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

   private static boolean bool(JsonObject obj, String key, boolean def) {
      if (obj == null || !obj.has(key)) {
         return def;
      }
      JsonElement el = obj.get(key);
      return el != null && el.isJsonPrimitive() ? el.getAsBoolean() : def;
   }

   private static int numInt(JsonObject obj, String key, int def) {
      if (obj == null || !obj.has(key)) {
         return def;
      }
      JsonElement el = obj.get(key);
      return el != null && el.isJsonPrimitive() ? el.getAsInt() : def;
   }

   private static String rootMessage(Throwable t) {
      Throwable cur = t;
      while (cur.getCause() != null && (cur instanceof java.util.concurrent.CompletionException || cur instanceof RuntimeException)) {
         if (cur.getMessage() != null && !cur.getMessage().isBlank() && !(cur instanceof java.util.concurrent.CompletionException)) {
            break;
         }
         cur = cur.getCause();
      }
      return cur.getMessage() != null && !cur.getMessage().isBlank() ? cur.getMessage() : cur.getClass().getSimpleName();
   }

   @FunctionalInterface
   private interface DaemonTask {
      String run(MultiDaemonManager mgr) throws Exception;
   }

   private enum ProviderFilter {
      ALL("All", null),
      MICROSOFT("Microsoft", "microsoft"),
      PRISM("Prism", "prism"),
      MODRINTH("Modrinth", "modrinth"),
      SESSION("Session", "session"),
      CRACKED("Cracked", "cracked"),
      GENERATED("Generated", "generated"),
      ALTENING("Altening", "altening");

      final String label;
      final String kind;

      ProviderFilter(String label, String kind) {
         this.label = label;
         this.kind = kind;
      }

      boolean matches(String k) {
         return this.kind == null || this.kind.equalsIgnoreCase(k);
      }
   }

   private enum RightMode {
      INSPECT,
      ADD,
      NEW_ROUTE
   }

   private enum AddTab {
      CRACKED("Cracked"),
      GENERATE("Bulk Gen"),
      IMPORT("Import"),
      SESSION("Session"),
      ALTENING("Altening"),
      MICROSOFT("Microsoft");

      final String label;

      AddTab(String label) {
         this.label = label;
      }
   }

   private record AccountItem(
      String id,
      String kind,
      String username,
      String playerUuid,
      String label,
      String pinMode,
      String routeId,
      String pinnedEgress,
      String lastStatus
   ) {
   }

   private record RouteItem(
      String id,
      String label,
      boolean managed,
      String via,
      boolean checked,
      boolean ok,
      String egress,
      String pinned,
      String problem
   ) {
   }

   private record AccountRow(
      AccountItem account,
      int y,
      boolean active,
      OverlayActionButton useButton,
      OverlayActionButton deleteButton
   ) {
   }
}
