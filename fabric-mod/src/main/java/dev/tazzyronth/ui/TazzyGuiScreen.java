package dev.tazzyronth.ui;

import dev.tazzyronth.ui.toolkit.compat.Compat263;
import dev.tazzyronth.ui.toolkit.core.UiRect;
import dev.tazzyronth.ui.toolkit.core.UiPrimitives;
import dev.tazzyronth.ui.toolkit.core.UiContextFactory;
import dev.tazzyronth.ui.toolkit.core.UiPanelRenderer;
import dev.tazzyronth.ui.toolkit.core.UiTextStyleHelper;
import dev.tazzyronth.ui.toolkit.core.UiTextStyleRole;
import dev.tazzyronth.ui.toolkit.screens.GuiColorPalette;
import dev.tazzyronth.ui.toolkit.screens.MsdfEditBox;
import dev.tazzyronth.ui.toolkit.UiDensityMetrics;
import dev.tazzyronth.ui.toolkit.widgets.OverlayActionButton;
import dev.tazzyronth.ui.toolkit.widgets.TooltipRenderer;
import dev.tazzyronth.ipc.MultiDaemonManager;
import dev.tazzyronth.ipc.MultiIpcEvent;
import dev.tazzyronth.ui.toolkit.window.ThemePaletteManager;
import dev.tazzyronth.ui.toolkit.core.UiVirtualScale;
import com.google.gson.JsonElement;
import com.google.gson.JsonObject;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.function.Consumer;
import net.minecraft.client.gui.GuiGraphicsExtractor;
import net.minecraft.client.gui.components.EditBox;
import net.minecraft.client.gui.screens.Screen;
import net.minecraft.client.input.KeyEvent;
import net.minecraft.client.input.MouseButtonEvent;
import net.minecraft.network.chat.Component;
import net.minecraft.util.Util;

/**
 * Interactive Remote Bot GUI and Synchronized {@code Shared GUI} screen.
 *
 * <p>Renders real Minecraft 26.3 {@code ItemStack}s, stack counts, tooltips, cursor items, all 18
 * vanilla container layouts, specialized widgets (Anvil rename, Enchanting table, Lectern, Loom,
 * Stonecutter, Beacon, Villager/Merchant trades, Furnace/Brewing telemetry), plus {@code Close}
 * and {@code Close W/O Pkt} synchronized across 1 or N bots.
 */
public class TazzyGuiScreen extends MultiScaledScreen {
   private static final UiPanelRenderer THEME = new UiPanelRenderer();
   private static final int MAX_PANEL_WIDTH = 520;

   private final Screen parent;
   private final List<String> targetBots;
   private final List<OverlayActionButton> buttons = new ArrayList<>();
   private final Consumer<MultiIpcEvent> eventListener = this::onDaemonEvent;

   private boolean sharedMatchByName;
   private boolean sharedCompatible = true;
   private int viewBotIdx;
   private RemoteGuiState.GuiSnapshot snapshot = RemoteGuiState.parseSnapshot(null);
   private RemoteGuiState.ComputedLayout layout = RemoteGuiState.computeLayout("player_inventory", 0, 46);
   private int hoveredSlot = -1;
   private int tradeScroll;

   private volatile String status = "Loading bot GUI...";
   private volatile int statusColor = GuiColorPalette.close;

   private EditBox anvilNameField;
   private EditBox beaconPrimaryField;
   private EditBox beaconSecondaryField;
   private EditBox buttonIdxField;
   private int tradeVisibleRows = 5;
   private volatile boolean closed;
   private final AtomicBoolean refreshInFlight = new AtomicBoolean(false);
   private final AtomicBoolean refreshPending = new AtomicBoolean(false);

   public TazzyGuiScreen(Screen parent, List<String> bots) {
      super(Component.literal(bots != null && bots.size() > 1 ? "Shared Bot GUI" : "Remote Bot GUI"));
      this.parent = parent;
      this.targetBots = bots == null ? new ArrayList<>() : new ArrayList<>(bots);
   }

   private boolean isShared() {
      return this.targetBots.size() > 1;
   }

   @Override
   protected void init() {
      this.closed = false;
      MultiDaemonManager.getInstance().addEventListener(this.eventListener);
      String prevAnvil = this.anvilNameField != null ? this.anvilNameField.getValue() : "";
      String prevPrim = this.beaconPrimaryField != null ? this.beaconPrimaryField.getValue() : "";
      String prevSec = this.beaconSecondaryField != null ? this.beaconSecondaryField.getValue() : "";
      String prevBtn = this.buttonIdxField != null ? this.buttonIdxField.getValue() : "";

      this.anvilNameField = this.createField("Anvil item name...");
      this.beaconPrimaryField = this.createField("Primary effect ID");
      this.beaconSecondaryField = this.createField("Secondary ID");
      this.buttonIdxField = this.createField("Button / Recipe index");

      this.anvilNameField.setValue(prevAnvil);
      this.beaconPrimaryField.setValue(prevPrim);
      this.beaconSecondaryField.setValue(prevSec);
      this.buttonIdxField.setValue(prevBtn);

      this.rebuildLayout();
      this.refreshStateAsync();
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

   private EditBox createField(String hint) {
      EditBox b = new MsdfEditBox(this.font, 0, 0, 80, this.controlHeight(), Component.literal(hint));
      b.setHint(Component.literal(hint));
      b.setMaxLength(128);
      b.visible = false;
      this.addRenderableWidget(b);
      return b;
   }

   private void onDaemonEvent(MultiIpcEvent ev) {
      if (ev == null || this.minecraft == null || this.closed) {
         return;
      }
      if ("gui_update".equals(ev.topic())) {
         String w = ev.data().has("worker") && ev.data().get("worker").isJsonPrimitive() ? ev.data().get("worker").getAsString() : "";
         if (w.isEmpty() || this.targetBots.contains(w)) {
            this.minecraft.execute(this::refreshStateAsync);
         }
      }
   }

   private void refreshStateAsync() {
      if (this.closed || this.targetBots.isEmpty()) {
         return;
      }
      if (!this.refreshInFlight.compareAndSet(false, true)) {
         this.refreshPending.set(true);
         return;
      }
      final String wantWorker = this.targetBots.get(Math.min(this.viewBotIdx, this.targetBots.size() - 1));
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            JsonObject res = mgr.guiState(this.targetBots);
            RemoteGuiState.GuiSnapshot parsed;
            boolean compat = true;
            if (this.isShared() && res.has("bots") && res.get("bots").isJsonArray()) {
               var arr = res.getAsJsonArray("bots");
               compat = !res.has("shared_compatible") || !res.get("shared_compatible").isJsonPrimitive() || res.get("shared_compatible").getAsBoolean();
               JsonObject matched = null;
               for (int i = 0; i < arr.size(); i++) {
                  if (arr.get(i).isJsonObject()) {
                     JsonObject o = arr.get(i).getAsJsonObject();
                     String wk = o.has("worker") && o.get("worker").isJsonPrimitive() ? o.get("worker").getAsString() : "";
                     if (wantWorker.equals(wk)) {
                        matched = o;
                        break;
                     }
                     if (matched == null) {
                        matched = o;
                     }
                  }
               }
               parsed = RemoteGuiState.parseSnapshot(matched);
            } else {
               parsed = RemoteGuiState.parseSnapshot(res);
            }
            final RemoteGuiState.GuiSnapshot finalSnap = parsed;
            final boolean finalCompat = compat;
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.snapshot = finalSnap;
                  this.sharedCompatible = finalCompat;
                  this.layout = RemoteGuiState.computeLayout(finalSnap.menuType(), finalSnap.topSlots(), finalSnap.totalSlots());
                  this.status = (this.isShared() ? "Shared (" + this.targetBots.size() + ") " : finalSnap.worker() + " ")
                     + "| " + finalSnap.menuType() + " #" + finalSnap.containerId() + " rev=" + finalSnap.stateId();
                  this.statusColor = finalCompat ? GuiColorPalette.open : GuiColorPalette.write;
                  this.rebuildLayout();
               });
            }
         } catch (Throwable t) {
            String err = errMsg(t);
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.status = err;
                  this.statusColor = GuiColorPalette.poll;
               });
            }
         } finally {
            this.refreshInFlight.set(false);
            if (this.refreshPending.compareAndSet(true, false) && !this.closed && this.minecraft != null) {
               this.minecraft.execute(this::refreshStateAsync);
            }
         }
      }, Util.ioPool());
   }

   private static String errMsg(Throwable t) {
      return t != null && t.getMessage() != null && !t.getMessage().isBlank() ? t.getMessage() : String.valueOf(t);
   }

   private void sendClick(String action, Integer slot, Integer hotbar) {
      if (this.isShared() && !this.sharedCompatible && !this.sharedMatchByName && slot != null) {
         this.toast("Shared bots have mismatched menus; enable Match by Name or align menus first", GuiColorPalette.write);
         return;
      }
      String matchItem = null;
      String matchName = null;
      if (this.isShared() && this.sharedMatchByName && slot != null) {
         RemoteGuiState.SlotItem item = this.snapshot.slots().get(slot);
         if (item != null) {
            matchItem = item.itemId();
            if (item.customName() != null && !item.customName().isBlank()) {
               matchName = item.customName();
            }
         }
      }
      final String fItem = matchItem;
      final String fName = matchName;
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            mgr.guiClick(this.targetBots, action, slot, hotbar, fItem, fName);
            Thread.sleep(60L);
            if (this.minecraft != null && !this.closed) {
               this.minecraft.execute(this::refreshStateAsync);
            }
         } catch (Throwable t) {
            this.toast(errMsg(t), GuiColorPalette.poll);
         }
      }, Util.ioPool());
   }

   private void sendClose(boolean withoutPacket) {
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            mgr.guiClose(this.targetBots, withoutPacket);
            if (this.minecraft != null && !this.closed) {
               this.minecraft.execute(() -> {
                  this.toast(withoutPacket ? "Closed GUI locally (without packet)" : "Closed remote GUI", GuiColorPalette.open);
                  this.refreshStateAsync();
               });
            }
         } catch (Throwable t) {
            this.toast(errMsg(t), GuiColorPalette.poll);
         }
      }, Util.ioPool());
   }

   private void sendButton(int buttonId) {
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            mgr.guiButton(this.targetBots, buttonId);
            Thread.sleep(60L);
            if (this.minecraft != null && !this.closed) {
               this.minecraft.execute(this::refreshStateAsync);
            }
         } catch (Throwable t) {
            this.toast(errMsg(t), GuiColorPalette.poll);
         }
      }, Util.ioPool());
   }

   private void sendRename() {
      String name = this.anvilNameField != null ? this.anvilNameField.getValue() : "";
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            mgr.guiRename(this.targetBots, name);
            Thread.sleep(60L);
            if (this.minecraft != null && !this.closed) {
               this.minecraft.execute(this::refreshStateAsync);
            }
         } catch (Throwable t) {
            this.toast(errMsg(t), GuiColorPalette.poll);
         }
      }, Util.ioPool());
   }

   private void sendBeacon() {
      Integer p = parseOptInt(this.beaconPrimaryField != null ? this.beaconPrimaryField.getValue() : "");
      Integer s = parseOptInt(this.beaconSecondaryField != null ? this.beaconSecondaryField.getValue() : "");
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            mgr.guiBeacon(this.targetBots, p, s);
            if (this.minecraft != null && !this.closed) {
               this.minecraft.execute(() -> {
                  this.toast("Sent beacon effects", GuiColorPalette.open);
                  this.refreshStateAsync();
               });
            }
         } catch (Throwable t) {
            this.toast(errMsg(t), GuiColorPalette.poll);
         }
      }, Util.ioPool());
   }

   private void sendTrade(int index) {
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            mgr.guiTrade(this.targetBots, index);
            Thread.sleep(60L);
            if (this.minecraft != null && !this.closed) {
               this.minecraft.execute(this::refreshStateAsync);
            }
         } catch (Throwable t) {
            this.toast(errMsg(t), GuiColorPalette.poll);
         }
      }, Util.ioPool());
   }

   private void sendHotbar(int slot) {
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            mgr.guiHotbar(this.targetBots, slot);
            if (this.minecraft != null && !this.closed) {
               this.minecraft.execute(this::refreshStateAsync);
            }
         } catch (Throwable t) {
            this.toast(errMsg(t), GuiColorPalette.poll);
         }
      }, Util.ioPool());
   }

   private void sendUseHeld() {
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            mgr.guiUseHeld(this.targetBots);
            Thread.sleep(150L);
            if (this.minecraft != null && !this.closed) {
               this.minecraft.execute(this::refreshStateAsync);
            }
         } catch (Throwable t) {
            this.toast(errMsg(t), GuiColorPalette.poll);
         }
      }, Util.ioPool());
   }

   private void rebuildLayout() {
      this.buttons.clear();
      this.hideFields();
      int ctl = this.controlHeight();
      int rightEdge = this.panelX() + this.panelWidth() - 6;

      // Top bar: Back | [View Bot cycle] [Match Name] | Use Held | Close | Close W/O Pkt | Refresh
      int x = this.panelX() + 6;
      int y = this.panelY() + 5;
      int backW = this.buttonWidth("Back");
      this.buttons.add(OverlayActionButton.create(x, y, backW, ctl, Component.literal("Back"), b -> this.onClose()).setTone(OverlayActionButton.ButtonTone.SECONDARY));

      int refW = this.buttonWidth("Ref");
      int noPktW = this.buttonWidth("Close W/O Pkt");
      int closeW = this.buttonWidth("Close");
      int useW = this.buttonWidth("Use Held");
      int cx = rightEdge;
      cx -= refW;
      this.buttons.add(OverlayActionButton.create(cx, y, refW, ctl, Component.literal("Ref"), b -> this.refreshStateAsync()).setTone(OverlayActionButton.ButtonTone.SECONDARY));
      cx -= 2 + noPktW;
      this.buttons.add(OverlayActionButton.create(cx, y, noPktW, ctl, Component.literal("Close W/O Pkt"), b -> this.sendClose(true)).setTone(OverlayActionButton.ButtonTone.DANGER));
      cx -= 2 + closeW;
      this.buttons.add(OverlayActionButton.create(cx, y, closeW, ctl, Component.literal("Close"), b -> this.sendClose(false)).setTone(OverlayActionButton.ButtonTone.SECONDARY));
      cx -= 2 + useW;
      this.buttons.add(OverlayActionButton.create(cx, y, useW, ctl, Component.literal("Use Held"), b -> this.sendUseHeld()).setTone(OverlayActionButton.ButtonTone.PRIMARY));

      if (this.isShared()) {
         int y2 = y + ctl + 3;
         String viewLbl = "Viewing: " + this.targetBots.get(Math.min(this.viewBotIdx, this.targetBots.size() - 1)) + " (" + this.targetBots.size() + " synced)";
         int viewW = Math.min(200, this.buttonWidth(viewLbl));
         this.buttons.add(OverlayActionButton.create(x, y2, viewW, ctl, Component.literal(viewLbl), b -> {
            this.viewBotIdx = (this.viewBotIdx + 1) % this.targetBots.size();
            this.refreshStateAsync();
         }).setTone(OverlayActionButton.ButtonTone.SECONDARY));

         String matchLbl = "Match by Name: " + (this.sharedMatchByName ? "ON" : "OFF");
         int mW = this.buttonWidth(matchLbl);
         this.buttons.add(OverlayActionButton.create(x + viewW + 3, y2, mW, ctl, Component.literal(matchLbl), b -> {
            this.sharedMatchByName = !this.sharedMatchByName;
            this.rebuildLayout();
         }).setTone(this.sharedMatchByName ? OverlayActionButton.ButtonTone.FILTER_ON : OverlayActionButton.ButtonTone.FILTER_OFF));
      }

      // Specialized side widgets (right of slot grid)
      int sx = this.sideX();
      int sw = this.sideW();
      int sy = this.gridOriginY();
      if (sw >= 90) {
         switch (this.snapshot.menuType()) {
            case "anvil" -> {
               this.placeField(this.anvilNameField, sx, sy + 12, sw);
               this.buttons.add(OverlayActionButton.create(sx, sy + 12 + ctl + 4, sw, ctl, Component.literal("Rename Item"), b -> this.sendRename()).setTone(OverlayActionButton.ButtonTone.PRIMARY));
            }
            case "enchantment" -> {
               for (int i = 0; i < 3; i++) {
                  final int btnId = i;
                  int cost = this.snapshot.prop(i, 0);
                  String lbl = "Enchant #" + (i + 1) + (cost > 0 ? " (Lv " + cost + ")" : "");
                  this.buttons.add(OverlayActionButton.create(sx, sy + 12 + i * (ctl + 3), sw, ctl, Component.literal(lbl), b -> this.sendButton(btnId)).setTone(OverlayActionButton.ButtonTone.PRIMARY));
               }
            }
            case "lectern" -> {
               this.buttons.add(OverlayActionButton.create(sx, sy + 14, sw, ctl, Component.literal("Prev Page"), b -> this.sendButton(1)).setTone(OverlayActionButton.ButtonTone.SECONDARY));
               this.buttons.add(OverlayActionButton.create(sx, sy + 14 + ctl + 3, sw, ctl, Component.literal("Next Page"), b -> this.sendButton(2)).setTone(OverlayActionButton.ButtonTone.SECONDARY));
               this.buttons.add(OverlayActionButton.create(sx, sy + 14 + (ctl + 3) * 2, sw, ctl, Component.literal("Take Book"), b -> this.sendButton(3)).setTone(OverlayActionButton.ButtonTone.PRIMARY));
            }
            case "beacon" -> {
               this.placeField(this.beaconPrimaryField, sx, sy + 12, sw);
               this.placeField(this.beaconSecondaryField, sx, sy + 12 + ctl + 4, sw);
               this.buttons.add(OverlayActionButton.create(sx, sy + 12 + (ctl + 4) * 2, sw, ctl, Component.literal("Apply Beacon"), b -> this.sendBeacon()).setTone(OverlayActionButton.ButtonTone.PRIMARY));
            }
            case "loom", "stonecutter" -> {
               this.placeField(this.buttonIdxField, sx, sy + 12, sw);
               this.buttons.add(OverlayActionButton.create(sx, sy + 12 + ctl + 4, sw, ctl, Component.literal("Select Index"), b -> {
                  Integer idx = parseOptInt(this.buttonIdxField.getValue());
                  if (idx != null && idx >= 0) {
                     this.sendButton(idx);
                  }
               }).setTone(OverlayActionButton.ButtonTone.PRIMARY));
            }
            case "merchant" -> {
               List<RemoteGuiState.MerchantOffer> offers = this.snapshot.merchantOffers();
               int yCur = sy + 14;
               int maxY = this.bodyY() + this.bodyH() - 6;
               this.tradeVisibleRows = Math.max(1, (maxY - yCur + 2) / (ctl + 2));
               this.tradeScroll = Math.max(0, Math.min(this.tradeScroll, Math.max(0, offers.size() - this.tradeVisibleRows)));
               for (int i = this.tradeScroll; i < offers.size() && yCur + ctl <= maxY; i++) {
                  RemoteGuiState.MerchantOffer offer = offers.get(i);
                  String resName = offer.result() != null ? offer.result().displayTitle() : "?";
                  String lbl = shortItem(offer.costAItem()) + "x" + offer.costACount() + " -> " + resName + (offer.outOfStock() ? " [OUT]" : "");
                  OverlayActionButton tb = OverlayActionButton.create(sx, yCur, sw, ctl, Component.literal(lbl), b -> this.sendTrade(offer.index()))
                     .setTone(offer.outOfStock() ? OverlayActionButton.ButtonTone.DANGER : OverlayActionButton.ButtonTone.SECONDARY);
                  tb.active = !offer.outOfStock();
                  this.buttons.add(tb);
                  yCur += ctl + 2;
               }
            }
            default -> {
               // Quick hotbar 1..9 selector when viewing standard container / player inventory
               int yCur = sy + 14;
               int bw = Math.max(16, (sw - 4) / 3);
               for (int h = 0; h < 9; h++) {
                  final int slot = h;
                  int col = h % 3;
                  int row = h / 3;
                  this.buttons.add(OverlayActionButton.create(sx + col * (bw + 2), yCur + row * (ctl + 2), bw, ctl, Component.literal("H" + (h + 1)), b -> this.sendHotbar(slot))
                     .setTone(this.snapshot.hotbarSlot() == h ? OverlayActionButton.ButtonTone.FILTER_ON : OverlayActionButton.ButtonTone.FILTER_OFF));
               }
            }
         }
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
         this.drawCard(graphics, this.panelX(), this.bodyY(), this.panelWidth(), this.bodyH(), GuiColorPalette.read);

         int titleX = this.panelX() + 6 + this.buttonWidth("Back") + 6;
         int hy = this.panelY() + 5 + Math.max(0, (this.controlHeight() - 9) / 2);
         String titleText = this.snapshot.title().isEmpty() ? this.snapshot.menuType() : this.snapshot.title();
         this.drawText(graphics, titleText, titleX, hy, GuiColorPalette.flush, 150);

         this.drawText(graphics, this.status, this.panelX() + 8, this.bodyY() + 5, this.statusColor, this.panelWidth() - 16);

         int ox = this.gridOriginX();
         int oy = this.gridOriginY();
         this.hoveredSlot = -1;
         RemoteGuiState.SlotItem hoveredItem = null;

         for (RemoteGuiState.SlotPos sp : this.layout.positions()) {
            int sx = ox + sp.x();
            int sy = oy + sp.y();
            boolean hover = vx >= sx && vx < sx + RemoteGuiState.SLOT_SIZE && vy >= sy && vy < sy + RemoteGuiState.SLOT_SIZE;
            if (hover) {
               this.hoveredSlot = sp.index();
            }
            int bg = hover ? ThemePaletteManager.recolor(1148348665, ThemePaletteManager.ColorRole.OUTLINE) : -14079184;
            UiPrimitives.load(graphics, UiRect.init(sx, sy, RemoteGuiState.SLOT_SIZE, RemoteGuiState.SLOT_SIZE), 2, bg);

            RemoteGuiState.SlotItem si = this.snapshot.slots().get(sp.index());
            if (si != null && si.stack() != null && !si.stack().isEmpty()) {
               graphics.item(si.stack(), sx, sy);
               if (si.count() > 1) {
                  String cnt = Integer.toString(si.count());
                  this.drawText(graphics, cnt, sx + 16 - this.textWidth(cnt), sy + 8, -1, 18);
               }
               if (hover) {
                  hoveredItem = si;
               }
            }
         }

         // Side panel header & telemetry (Furnace/Brewing/Lectern/Merchant info)
         int sx = this.sideX();
         int sw = this.sideW();
         if (sw >= 90) {
            String sideTitle = switch (this.snapshot.menuType()) {
               case "anvil" -> "Anvil Rename";
               case "enchantment" -> "Enchant Options";
               case "lectern" -> "Lectern (Page " + (this.snapshot.prop(0, 0) + 1) + ")";
               case "beacon" -> "Beacon (Lv " + this.snapshot.prop(0, 0) + ")";
               case "loom" -> "Loom Pattern";
               case "stonecutter" -> "Stonecutter Recipe";
               case "merchant" -> "Villager Trades (" + this.snapshot.merchantOffers().size() + ")";
               default -> "Hotbar & Controls";
            };
            this.drawText(graphics, sideTitle, sx, oy, -7429889, sw);
            if ("furnace".equals(this.snapshot.menuType()) || "blast_furnace".equals(this.snapshot.menuType()) || "smoker".equals(this.snapshot.menuType())) {
               int fuel = this.snapshot.prop(0, 0);
               int cook = this.snapshot.prop(2, 0);
               int cookTot = Math.max(1, this.snapshot.prop(3, 200));
               this.drawText(graphics, "Fuel: " + fuel + " | Cook: " + (cook * 100 / cookTot) + "%", sx, oy + 76, GuiColorPalette.close, sw);
            } else if ("brewing_stand".equals(this.snapshot.menuType())) {
               this.drawText(graphics, "Brew: " + this.snapshot.prop(0, 0) + " | Blaze: " + this.snapshot.prop(1, 0), sx, oy + 76, GuiColorPalette.close, sw);
            }
         }

         for (OverlayActionButton b : this.buttons) {
            OverlayActionButton.render(graphics, this.font, b, vx, vy);
         }

         super.extractRenderState(graphics, vx, vy, delta);

         // Carried cursor item under pointer
         RemoteGuiState.SlotItem carried = this.snapshot.carried();
         if (carried != null && carried.stack() != null && !carried.stack().isEmpty()) {
            graphics.nextStratum();
            graphics.item(carried.stack(), vx - 8, vy - 8);
            if (carried.count() > 1) {
               this.drawText(graphics, Integer.toString(carried.count()), vx + 1, vy, -1, 18);
            }
         }

         // Hover item tooltip
         if (hoveredItem != null) {
            StringBuilder tip = new StringBuilder();
            tip.append(hoveredItem.displayTitle()).append(" (").append(hoveredItem.itemId()).append(")");
            for (String line : hoveredItem.lore()) {
               tip.append('\n').append(line);
            }
            tip.append("\nSlot #").append(hoveredItem.slot());
            graphics.nextStratum();
            TooltipRenderer.render(UiContextFactory.init(graphics, this.font, vx, vy), tip.toString(), vx, vy, 230);
         }
      } finally {
         UiVirtualScale.load_V_GuiGraphicsExtract(graphics);
      }
   }

   @Override
   public boolean mouseClicked(MouseButtonEvent event, boolean doubleClick) {
      MouseButtonEvent ve = toVirtual(event);
      int btn = Compat263.mouseEventGlfwButton(ve);
      if (btn == 0) {
         for (OverlayActionButton b : this.buttons) {
            if (OverlayActionButton.handleClick(b, ve.x(), ve.y(), 0)) {
               return true;
            }
         }
      }
      int slot = this.slotAt(ve.x(), ve.y());
      if (slot >= 0) {
         boolean shift = hasShiftDown();
         if (btn == 0) {
            this.sendClick(shift ? "shift_left" : "left", slot, null);
            return true;
         }
         if (btn == 1) {
            this.sendClick(shift ? "shift_right" : "right", slot, null);
            return true;
         }
         if (btn == 2) {
            this.sendClick("clone", slot, null);
            return true;
         }
      }
      // Dispatch to side-panel EditBoxes BEFORE outside-grid drop so clicking inputs never drops carried items.
      if (super.mouseClicked(ve, doubleClick)) {
         return true;
      }
      if (this.snapshot.carried() != null && ve.y() > this.bodyY() + 16 && (btn == 0 || btn == 1)) {
         boolean inSidePanel = ve.x() >= this.sideX() && ve.x() <= this.sideX() + this.sideW();
         boolean outsideGrid = ve.x() < this.gridOriginX()
            || ve.x() > this.gridOriginX() + this.layout.width()
            || ve.y() > this.gridOriginY() + this.layout.height();
         if (!inSidePanel && outsideGrid) {
            this.sendClick(btn == 0 ? "left_outside" : "right_outside", null, null);
            return true;
         }
      }
      return false;
   }

   @Override
   public boolean keyPressed(KeyEvent input) {
      int key = Compat263.keyEventGlfwKey(input);
      if (key == 256) {
         this.onClose();
         return true;
      }
      boolean anyFocused = (this.anvilNameField != null && this.anvilNameField.isFocused())
         || (this.beaconPrimaryField != null && this.beaconPrimaryField.isFocused())
         || (this.beaconSecondaryField != null && this.beaconSecondaryField.isFocused())
         || (this.buttonIdxField != null && this.buttonIdxField.isFocused());
      if (!anyFocused && this.hoveredSlot >= 0) {
         if (key >= 49 && key <= 57) { // 1..9 hotbar swap
            this.sendClick("swap", this.hoveredSlot, key - 49);
            return true;
         }
         if (key == 70) { // F offhand swap
            this.sendClick("swap", this.hoveredSlot, 40);
            return true;
         }
         if (key == 81) { // Q / Ctrl+Q drop
            this.sendClick(hasControlDown() ? "drop_all" : "drop", this.hoveredSlot, null);
            return true;
         }
      }
      return super.keyPressed(input);
   }

   @Override
   public boolean mouseScrolled(double x, double y, double sx, double sy) {
      double vx = UiVirtualScale.init_D_D(x);
      double vy = UiVirtualScale.init_D_D(y);
      if ("merchant".equals(this.snapshot.menuType())
         && !this.snapshot.merchantOffers().isEmpty()
         && vx >= this.sideX()
         && vx <= this.sideX() + this.sideW()
         && vy >= this.gridOriginY()
         && vy <= this.bodyY() + this.bodyH() - 6) {
         int max = Math.max(0, this.snapshot.merchantOffers().size() - this.tradeVisibleRows);
         this.tradeScroll = Math.max(0, Math.min(max, this.tradeScroll - (int)Math.signum(sy)));
         this.rebuildLayout();
         return true;
      }
      return super.mouseScrolled(vx, vy, sx, sy);
   }

   private int slotAt(double mx, double my) {
      int ox = this.gridOriginX();
      int oy = this.gridOriginY();
      for (RemoteGuiState.SlotPos sp : this.layout.positions()) {
         int sx = ox + sp.x();
         int sy = oy + sp.y();
         if (mx >= sx && mx < sx + RemoteGuiState.SLOT_SIZE && my >= sy && my < sy + RemoteGuiState.SLOT_SIZE) {
            return sp.index();
         }
      }
      return -1;
   }

   private boolean hasShiftDown() {
      if (this.minecraft == null || this.minecraft.getWindow() == null) {
         return false;
      }
      long h = this.minecraft.getWindow().handle();
      return dev.tazzyronth.ui.toolkit.compat.CompatGLFW.glfwGetKey(h, 340) == 1 || dev.tazzyronth.ui.toolkit.compat.CompatGLFW.glfwGetKey(h, 344) == 1;
   }

   private boolean hasControlDown() {
      if (this.minecraft == null || this.minecraft.getWindow() == null) {
         return false;
      }
      long h = this.minecraft.getWindow().handle();
      return dev.tazzyronth.ui.toolkit.compat.CompatGLFW.glfwGetKey(h, 341) == 1 || dev.tazzyronth.ui.toolkit.compat.CompatGLFW.glfwGetKey(h, 345) == 1;
   }

   private void placeField(EditBox b, int x, int y, int w) {
      if (b != null) {
         b.visible = true;
         b.active = true;
         b.setX(x);
         b.setY(y);
         b.setSize(Math.max(24, w), this.controlHeight());
      }
   }

   private void hideFields() {
      String mt = this.snapshot != null ? this.snapshot.menuType() : "";
      boolean showAnvil = "anvil".equals(mt);
      boolean showBeacon = "beacon".equals(mt);
      boolean showBtn = "loom".equals(mt) || "stonecutter".equals(mt);
      setFieldHiddenIfUnused(this.anvilNameField, !showAnvil);
      setFieldHiddenIfUnused(this.beaconPrimaryField, !showBeacon);
      setFieldHiddenIfUnused(this.beaconSecondaryField, !showBeacon);
      setFieldHiddenIfUnused(this.buttonIdxField, !showBtn);
   }

   private void setFieldHiddenIfUnused(EditBox b, boolean hide) {
      if (b != null && hide) {
         b.visible = false;
         b.active = false;
         if (b.isFocused()) {
            b.setFocused(false);
            if (this.getFocused() == b) {
               this.setFocused(null);
            }
         }
      }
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

   private int controlHeight() {
      return UiDensityMetrics.scaledHeight(16);
   }

   private int headerH() {
      return this.isShared() ? this.controlHeight() * 2 + 13 : this.controlHeight() + 10;
   }

   private int bodyY() {
      return this.panelY() + this.headerH() + 5;
   }

   private int bodyH() {
      return Math.max(200, this.virtualHeight() - 8 - this.bodyY());
   }

   private int gridOriginX() {
      return this.panelX() + 12;
   }

   private int gridOriginY() {
      return this.bodyY() + 20;
   }

   private int sideX() {
      return this.gridOriginX() + this.layout.width() + 12;
   }

   private int sideW() {
      return Math.max(0, this.panelX() + this.panelWidth() - 8 - this.sideX());
   }

   private int textWidth(String text) {
      return UiTextStyleHelper.init(this.font, text == null ? "" : text, THEME.init_Identifier_l(UiTextStyleRole.read), 0);
   }

   private int buttonWidth(String label) {
      return UiDensityMetrics.buttonWidthForText(this.textWidth(label));
   }

   private void drawText(GuiGraphicsExtractor g, String text, int x, int y, int color, int maxW) {
      UiTextStyleHelper.init(g, this.font, text == null ? "" : text, THEME.init_Identifier_l(UiTextStyleRole.read), color, x, y, Math.max(1, maxW), false);
   }

   private static Integer parseOptInt(String raw) {
      if (raw == null || raw.isBlank()) {
         return null;
      }
      try {
         return Integer.parseInt(raw.trim());
      } catch (NumberFormatException e) {
         return null;
      }
   }

   private static String shortItem(String id) {
      return id == null ? "" : id.replace("minecraft:", "");
   }
}
