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
import dev.tazzyronth.ipc.MultiIpcEvent;
import dev.tazzyronth.ui.toolkit.core.UiVirtualScale;
import com.google.gson.JsonElement;
import com.google.gson.JsonObject;
import java.time.Instant;
import java.time.ZoneId;
import java.time.format.DateTimeFormatter;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicLong;
import java.util.function.Consumer;
import net.minecraft.client.gui.GuiGraphicsExtractor;
import net.minecraft.client.gui.components.EditBox;
import net.minecraft.client.gui.screens.Screen;
import net.minecraft.client.input.KeyEvent;
import net.minecraft.client.input.MouseButtonEvent;
import net.minecraft.network.chat.Component;
import net.minecraft.util.Util;

/**
 * Unified 3-tab Tazzyronth Automation Suite inside Tazzyronth:
 * <ol>
 *   <li>Spawners / Farms: status, Collect Now / +5m, Inspect, Redacted Fixture viewer, Approve / Reset</li>
 *   <li>Proximity Radar: live per-bot sightings, threat levels, open incidents, HUD/Sound toggles &amp; Test Alert</li>
 *   <li>Economy &amp; Activity: fleet balances + searchable, categorized, paginated activity log</li>
 * </ol>
 */
public class MultiAutomationScreen extends MultiScaledScreen {
   private static final UiPanelRenderer THEME = new UiPanelRenderer();
   private static final int MAX_PANEL_WIDTH = 660;
   private static final String[] TABS = {"Farms", "Proximity", "Economy"};
   private static final String[] ACT_CATS = {"all", "money", "spawners", "payments", "commands"};
   private static final DateTimeFormatter CLOCK_FMT = DateTimeFormatter.ofPattern("HH:mm:ss").withZone(ZoneId.systemDefault());

   private final Screen parent;
   private final List<OverlayActionButton> buttons = new ArrayList<>();
   private final Consumer<MultiIpcEvent> eventListener = this::onEvent;

   private int activeTab;
   private int listScroll;
   private volatile boolean busy;
   private volatile String status = "Loading Tazzyronth automation state...";
   private volatile int statusColor = GuiColorPalette.close;

   // Tab 0: Farms
   private List<JsonObject> farms = List.of();
   private String fixtureTitle = "";
   private List<String> fixtureLines = List.of();

   // Tab 1: Proximity
   private List<JsonObject> proxBots = List.of();
   private List<JsonObject> incidents = List.of();
   private String proxThresholds = "";

   // Tab 2: Economy & Activity
   private String totalBalanceText = "-";
   private List<JsonObject> accountBalances = List.of();
   private String actCategory = "all";
   private List<JsonObject> activityRows = new ArrayList<>();
   private Long actNextBefore;
   private EditBox actSearchField;
   private int busyOps;
   private boolean fieldsInitialized;
   private volatile boolean closed;
   private final AtomicLong refreshGen = new AtomicLong(0L);
   private final AtomicBoolean silentInFlight = new AtomicBoolean(false);
   private final AtomicBoolean silentPending = new AtomicBoolean(false);
   private int lastMaxScroll;

   public MultiAutomationScreen(Screen parent) {
      super(Component.literal("Tazzyronth Automation Suite"));
      this.parent = parent;
   }

   @Override
   protected void init() {
      this.closed = false;
      this.busyOps = 0;
      this.busy = false;
      MultiProximityAlertHandler.install();
      MultiDaemonManager.getInstance().addEventListener(this.eventListener);
      String prevSearch = this.actSearchField != null ? this.actSearchField.getValue() : "";

      this.actSearchField = this.createField("Search activity log...");
      this.actSearchField.setValue(prevSearch);

      this.rebuildLayout();
      if (!this.fieldsInitialized) {
         this.fieldsInitialized = true;
         this.refreshTabAsync(false);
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

   private EditBox createField(String hint) {
      EditBox b = new MsdfEditBox(this.font, 0, 0, 80, this.controlHeight(), Component.literal(hint));
      b.setHint(Component.literal(hint));
      b.setMaxLength(512);
      this.addRenderableWidget(b);
      return b;
   }

   private void onEvent(MultiIpcEvent ev) {
      if (ev == null || this.minecraft == null || this.closed) {
         return;
      }
      String topic = ev.topic();
      if ("proximity".equals(topic) || "money".equals(topic) || "state_changed".equals(topic)) {
         this.minecraft.execute(() -> {
            if (!this.closed && !this.busy) {
               this.refreshTabAsync(true);
            }
         });
      }
   }

   private void beginBusy() {
      this.busyOps++;
      this.busy = true;
   }

   private void endBusy() {
      if (this.busyOps > 0) {
         this.busyOps--;
      }
      this.busy = this.busyOps > 0;
   }

   private void refreshTabAsync(boolean silent) {
      if (this.closed) {
         return;
      }
      if (silent) {
         if (!this.silentInFlight.compareAndSet(false, true)) {
            this.silentPending.set(true);
            return;
         }
      } else {
         this.beginBusy();
         this.status = "Refreshing " + TABS[this.activeTab] + "...";
         this.statusColor = -7429889;
      }
      final int tab = this.activeTab;
      final long gen = this.refreshGen.incrementAndGet();
      // Snapshot UI fields on the client thread before hopping to Util.ioPool().
      final String searchQuery = this.actSearchField != null ? this.actSearchField.getValue().trim() : "";
      final String category = this.actCategory;
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            if (tab == 0) {
               JsonObject fl = mgr.farmList();
               List<JsonObject> parsed = parseObjects(fl, "farms");
               this.runOnClient(() -> {
                  if (this.closed || this.refreshGen.get() != gen) {
                     return;
                  }
                  this.farms = parsed;
                  if (!silent) {
                     this.status = parsed.size() + " farm(s) configured";
                     this.statusColor = GuiColorPalette.close;
                  }
                  this.rebuildLayout();
               });
            } else if (tab == 1) {
               JsonObject snap = mgr.proximitySnapshot();
               List<JsonObject> pb = parseObjects(snap, "bots");
               List<JsonObject> inc = parseObjects(snap, "incidents");
               JsonObject th = snap.has("thresholds") && snap.get("thresholds").isJsonObject() ? snap.getAsJsonObject("thresholds") : new JsonObject();
               String thTxt = "Warn <= " + numStr(th, "warning_blocks") + "m | Crit <= " + numStr(th, "critical_blocks") + "m | Stale > " + numStr(th, "stale_secs") + "s";
               this.runOnClient(() -> {
                  if (this.closed || this.refreshGen.get() != gen) {
                     return;
                  }
                  this.proxBots = pb;
                  this.incidents = inc;
                  this.proxThresholds = thTxt;
                  if (!silent) {
                     this.status = pb.size() + " bot(s) monitored, " + inc.size() + " open incident(s)";
                     this.statusColor = inc.isEmpty() ? GuiColorPalette.open : GuiColorPalette.poll;
                  }
                  this.rebuildLayout();
               });
            } else {
               JsonObject econ = mgr.economySummary();
               JsonObject act = mgr.activity(category, null, null, searchQuery.isEmpty() ? null : searchQuery);
               String totalTxt = strDef(econ, "total_balance_text", "-");
               List<JsonObject> accs = parseObjects(econ, "accounts");
               List<JsonObject> rows = parseObjects(act, "events");
               Long nextBefore = act.has("next_before") && act.get("next_before").isJsonPrimitive() ? act.get("next_before").getAsLong() : null;
               this.runOnClient(() -> {
                  if (this.closed || this.refreshGen.get() != gen) {
                     return;
                  }
                  this.totalBalanceText = totalTxt;
                  this.accountBalances = accs;
                  this.activityRows = new ArrayList<>(rows);
                  this.actNextBefore = nextBefore;
                  if (!silent) {
                     this.status = "Fleet balance: " + totalTxt + " (" + rows.size() + " activity rows)";
                     this.statusColor = GuiColorPalette.open;
                  }
                  this.rebuildLayout();
               });
            }
         } catch (Throwable t) {
            String err = t.getMessage() != null ? t.getMessage() : t.toString();
            this.runOnClient(() -> {
               if (this.closed || this.refreshGen.get() != gen) {
                  return;
               }
               this.status = err;
               this.statusColor = GuiColorPalette.poll;
               this.rebuildLayout();
            });
         } finally {
            if (silent) {
               this.silentInFlight.set(false);
               if (this.silentPending.compareAndSet(true, false) && !this.closed) {
                  this.runOnClient(() -> {
                     if (!this.closed && !this.busy) {
                        this.refreshTabAsync(true);
                     }
                  });
               }
            } else {
               // Always release busy slot even when superseded by a newer refreshGen (`B-R9-L4`).
               this.runOnClient(this::endBusy);
            }
         }
      }, Util.ioPool());
   }

   private void loadOlderActivity() {
      if (this.actNextBefore == null || this.busy || this.closed) {
         return;
      }
      final long before = this.actNextBefore;
      final String q = this.actSearchField != null ? this.actSearchField.getValue().trim() : "";
      final String cat = this.actCategory;
      final long gen = this.refreshGen.get();
      this.beginBusy();
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            JsonObject act = mgr.activity(cat, null, before, q.isEmpty() ? null : q);
            List<JsonObject> rows = parseObjects(act, "events");
            Long nextBefore = act.has("next_before") && act.get("next_before").isJsonPrimitive() ? act.get("next_before").getAsLong() : null;
            this.runOnClient(() -> {
               if (this.closed || this.refreshGen.get() != gen) {
                  return;
               }
               this.activityRows.addAll(rows);
               this.actNextBefore = nextBefore;
               this.status = "Loaded " + this.activityRows.size() + " activity rows";
               this.rebuildLayout();
            });
         } catch (Throwable t) {
            String err = t.getMessage() != null ? t.getMessage() : t.toString();
            this.runOnClient(() -> {
               if (this.closed || this.refreshGen.get() != gen) {
                  return;
               }
               this.status = err;
               this.statusColor = GuiColorPalette.poll;
            });
         } finally {
            this.runOnClient(this::endBusy);
         }
      }, Util.ioPool());
   }

   private void runFarmAction(String farmId, String action, String delay) {
      this.beginBusy();
      this.status = "Running " + action + " on " + farmId + "...";
      this.statusColor = -7429889;
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            if ("fixture".equals(action)) {
               JsonObject fx = mgr.farmFixture(farmId);
               String name = strDef(fx, "latest_name", farmId + " (no fixture yet)");
               String raw = str(fx, "latest");
               List<String> lines = raw.isEmpty() ? List.of("No redacted fixture recorded yet. Run Inspect first.") : List.of(raw.split("\\R"));
               this.runOnClient(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.fixtureTitle = "Fixture: " + name;
                  this.fixtureLines = lines;
                  this.status = "Loaded fixture preview for " + farmId;
                  this.statusColor = GuiColorPalette.open;
                  this.rebuildLayout();
               });
            } else {
               JsonObject res = mgr.farmAction(farmId, action, delay);
               String out = str(res, "output").replace('\n', ' ').trim();
               this.runOnClient(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.status = out.isEmpty() ? ("Farm " + farmId + ": " + action + " OK") : out;
                  this.statusColor = GuiColorPalette.open;
                  this.refreshTabAsync(true);
               });
            }
         } catch (Throwable t) {
            String err = t.getMessage() != null ? t.getMessage() : t.toString();
            this.runOnClient(() -> {
               if (this.closed) {
                  return;
               }
               this.status = err;
               this.statusColor = GuiColorPalette.poll;
            });
         } finally {
            this.runOnClient(this::endBusy);
         }
      }, Util.ioPool());
   }

   private void sendTestAlert() {
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            mgr.alertTest("Test proximity alert from Tazzyronth Automation");
            this.runOnClient(() -> {
               this.status = "Sent test HUD + sound alert";
               this.statusColor = GuiColorPalette.open;
            });
         } catch (Throwable t) {
            String err = t.getMessage() != null ? t.getMessage() : t.toString();
            this.runOnClient(() -> {
               this.status = err;
               this.statusColor = GuiColorPalette.poll;
            });
         }
      }, Util.ioPool());
   }

   private void rebuildLayout() {
      this.buttons.clear();
      if (this.actSearchField == null) {
         return;
      }
      boolean isEcon = this.activeTab == 2;
      this.actSearchField.visible = isEcon;
      this.actSearchField.active = isEcon;
      if (!isEcon && this.actSearchField.isFocused()) {
         this.actSearchField.setFocused(false);
         if (this.getFocused() == this.actSearchField) {
            this.setFocused(null);
         }
      }

      int ctl = this.controlHeight();
      int gap = 3;
      int px = this.panelX();
      int py = this.panelY();
      int pw = this.panelWidth();
      int ix = px + 6;
      int iw = pw - 12;

      // Top header: Back, 3 Tab buttons, Refresh
      int backW = this.buttonWidth("Back");
      int refW = this.buttonWidth("Refresh");
      this.buttons.add(OverlayActionButton.create(ix, py + 6, backW, ctl, Component.literal("Back"), b -> this.onClose()).setTone(OverlayActionButton.ButtonTone.SECONDARY));
      this.buttons.add(OverlayActionButton.create(ix + iw - refW, py + 6, refW, ctl, Component.literal("Refresh"), b -> this.refreshTabAsync(false)).setTone(OverlayActionButton.ButtonTone.SECONDARY));

      int tabX = ix + backW + 8;
      for (int i = 0; i < TABS.length; i++) {
         final int idx = i;
         int tw = this.buttonWidth(TABS[i]);
         this.buttons.add(OverlayActionButton.create(tabX, py + 6, tw, ctl, Component.literal(TABS[i]), b -> {
            this.activeTab = idx;
            this.listScroll = 0;
            this.rebuildLayout();
            this.refreshTabAsync(false);
         }).setTone(i == this.activeTab ? OverlayActionButton.ButtonTone.PRIMARY : OverlayActionButton.ButtonTone.SECONDARY));
         tabX += tw + gap;
      }

      int bt = this.bodyTop();
      int bh = this.bodyH();

      if (this.activeTab == 0) {
         // Scrollable farms action buttons (visible rows in viewport)
         int rowStep = ctl + 4;
         int startRow = Math.min(Math.max(0, this.listScroll / Math.max(1, rowStep)), Math.max(0, this.farms.size() - 1));
         int maxRows = Math.max(1, (this.fixtureTitle.isEmpty() ? bh - 24 : Math.max(60, bh / 2 - 20)) / rowStep);
         int y = bt + 18;
         for (int i = startRow; i < Math.min(this.farms.size(), startRow + maxRows); i++) {
            JsonObject f = this.farms.get(i);
            String fid = str(f, "id");
            int curX = ix + iw;
            String[] acts = {"Reset", "Approve", "Fixture", "Inspect", "+5m", "Collect"};
            for (String a : acts) {
               int bw = this.buttonWidth(a);
               curX -= bw + 2;
               String apiAct = switch (a) {
                  case "Collect", "+5m" -> "collect";
                  case "Inspect" -> "inspect";
                  case "Fixture" -> "fixture";
                  case "Approve" -> "approve";
                  default -> "reset";
               };
               String delay = "+5m".equals(a) ? "5m" : null;
               OverlayActionButton.ButtonTone tone = "Collect".equals(a) ? OverlayActionButton.ButtonTone.PRIMARY
                  : ("Approve".equals(a) ? OverlayActionButton.ButtonTone.SUCCESS : OverlayActionButton.ButtonTone.SECONDARY);
               this.buttons.add(OverlayActionButton.create(curX, y, bw, ctl, Component.literal(a), b -> this.runFarmAction(fid, apiAct, delay)).setTone(tone));
            }
            y += rowStep;
         }
      } else if (this.activeTab == 1) {
         // Proximity controls bar
         int y = bt + 6;
         boolean snd = MultiProximityAlertHandler.isSoundEnabled();
         boolean cht = MultiProximityAlertHandler.isChatAlertsEnabled();
         String sLbl = "Sound Alerts: " + (snd ? "ON" : "OFF");
         String cLbl = "Chat Alerts: " + (cht ? "ON" : "OFF");
         int sw = this.buttonWidth(sLbl);
         int cw = this.buttonWidth(cLbl);
         int tw = this.buttonWidth("Test Alert");
         this.buttons.add(OverlayActionButton.create(ix, y, sw, ctl, Component.literal(sLbl), b -> {
            MultiProximityAlertHandler.setSoundEnabled(!snd);
            this.rebuildLayout();
         }).setTone(snd ? OverlayActionButton.ButtonTone.SUCCESS : OverlayActionButton.ButtonTone.SECONDARY));
         this.buttons.add(OverlayActionButton.create(ix + sw + gap, y, cw, ctl, Component.literal(cLbl), b -> {
            MultiProximityAlertHandler.setChatAlertsEnabled(!cht);
            this.rebuildLayout();
         }).setTone(cht ? OverlayActionButton.ButtonTone.SUCCESS : OverlayActionButton.ButtonTone.SECONDARY));
         this.buttons.add(OverlayActionButton.create(ix + iw - tw, y, tw, ctl, Component.literal("Test Alert"), b -> this.sendTestAlert()).setTone(OverlayActionButton.ButtonTone.PRIMARY));
      } else {
         // Economy & Activity category filters + search + Load Older
         int y = bt + 6;
         int cx = ix;
         for (String cat : ACT_CATS) {
            int cw = this.buttonWidth(cat);
            this.buttons.add(OverlayActionButton.create(cx, y, cw, ctl, Component.literal(cat), b -> {
               this.actCategory = cat;
               this.listScroll = 0;
               this.refreshTabAsync(false);
            }).setTone(cat.equals(this.actCategory) ? OverlayActionButton.ButtonTone.FILTER_ON : OverlayActionButton.ButtonTone.FILTER_OFF));
            cx += cw + 2;
         }
         int goW = this.buttonWidth("Search");
         int sw = Math.max(70, ix + iw - cx - goW - 4);
         this.actSearchField.setX(cx + 2);
         this.actSearchField.setY(y);
         this.actSearchField.setSize(sw, ctl);
         this.buttons.add(OverlayActionButton.create(ix + iw - goW, y, goW, ctl, Component.literal("Search"), b -> this.refreshTabAsync(false)).setTone(OverlayActionButton.ButtonTone.PRIMARY));

         if (this.actNextBefore != null) {
            int oldW = this.buttonWidth("Load Older");
            this.buttons.add(OverlayActionButton.create(ix + iw - oldW, bt + bh - ctl - 4, oldW, ctl, Component.literal("Load Older"), b -> this.loadOlderActivity()).setTone(OverlayActionButton.ButtonTone.SECONDARY));
         }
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
         int hh = this.headerH();
         int bt = this.bodyTop();
         int bh = this.bodyH();
         int ix = px + 6;
         int iw = pw - 12;
         int ctl = this.controlHeight();

         UiPrimitives.init(g, UiRect.init(0, 0, this.virtualWidth(), this.virtualHeight()), GuiColorPalette.init);
         this.drawCard(g, px, py, pw, hh, GuiColorPalette.load);
         this.drawCard(g, px, bt, pw, bh, GuiColorPalette.read);
         this.drawText(g, this.status, ix, py + ctl + 10, this.statusColor, iw);

         if (this.activeTab == 0) {
            this.drawText(g, "Configured Smart-Spawner Farms (" + this.farms.size() + ")", ix, bt + 5, GuiColorPalette.flush, iw);
            int rowStep = ctl + 4;
            int maxRows = Math.max(1, (this.fixtureTitle.isEmpty() ? bh - 24 : Math.max(60, bh / 2 - 20)) / rowStep);
            int startRow = Math.min(Math.max(0, this.listScroll / Math.max(1, rowStep)), Math.max(0, this.farms.size() - 1));
            this.lastMaxScroll = Math.max(0, (this.farms.size() - maxRows) * rowStep);
            int actionsW = 0;
            for (String a : new String[]{"Reset", "Approve", "Fixture", "Inspect", "+5m", "Collect"}) {
               actionsW += this.buttonWidth(a) + 2;
            }
            int labelMaxW = Math.max(60, iw - actionsW - 6);
            int y = bt + 18;
            if (this.farms.isEmpty()) {
               this.drawText(g, "No [[farm]] entries in daemon config.toml. Add a [[farm]] to use Smart-Spawner scheduling.", ix, y + 4, -9208941, iw);
            } else {
               for (int i = startRow; i < Math.min(this.farms.size(), startRow + maxRows); i++) {
                  JsonObject f = this.farms.get(i);
                  String id = str(f, "id");
                  String wk = str(f, "worker");
                  String st = str(f, "state");
                  boolean app = bool(f, "approved", false);
                  String line = id + " [" + wk + "] " + st + (app ? " (approved)" : " (UNAPPROVED)");
                  this.drawText(g, line, ix, y + 3, app ? GuiColorPalette.open : -16711, labelMaxW);
                  y += rowStep;
               }
            }
            if (!this.fixtureTitle.isEmpty()) {
               int fy = Math.max(y + 8, bt + 100);
               this.drawText(g, this.fixtureTitle, ix, fy, -7429889, iw);
               fy += 12;
               int fixH = Math.max(20, bt + bh - fy - 4);
               UiClipStack.getInstance().push(g, UiRect.init(ix, fy, iw, fixH));
               try {
                  int lineY = fy;
                  for (int i = 0; i < this.fixtureLines.size() && lineY + 10 < fy + fixH; i++) {
                     this.drawText(g, this.fixtureLines.get(i), ix, lineY, GuiColorPalette.close, iw);
                     lineY += 10;
                  }
               } finally {
                  UiClipStack.getInstance().pop(g);
               }
            }
         } else if (this.activeTab == 1) {
            int y = bt + ctl + 12;
            this.drawText(g, this.proxThresholds, ix, y, -7429889, iw);
            y += 12;
            int listH = Math.max(40, bt + bh - y - 6);
            UiClipStack.getInstance().push(g, UiRect.init(ix, y, iw, listH));
            try {
               int dy = y - this.listScroll;
               for (JsonObject b : this.proxBots) {
                  String sight = str(b, "sight");
                  int col = "watching".equals(sight) ? GuiColorPalette.open : ("stale".equals(sight) ? -16711 : -9208941);
                  this.drawText(g, str(b, "id") + " (" + str(b, "player") + ") — sight: " + sight, ix, dy, col, iw);
                  dy += 11;
                  if (b.has("players") && b.get("players").isJsonArray()) {
                     for (JsonElement pel : b.getAsJsonArray("players")) {
                        if (pel.isJsonObject()) {
                           JsonObject p = pel.getAsJsonObject();
                           String lvl = str(p, "level");
                           int pCol = "critical".equalsIgnoreCase(lvl) ? GuiColorPalette.poll : ("warning".equalsIgnoreCase(lvl) ? -16711 : GuiColorPalette.flush);
                           this.drawText(g, "   -> " + str(p, "name") + " " + numStr(p, "distance") + "m [" + lvl.toUpperCase() + "]", ix, dy, pCol, iw);
                           dy += 11;
                        }
                     }
                  }
               }
               if (!this.incidents.isEmpty()) {
                  dy += 4;
                  this.drawText(g, "Open Incidents (" + this.incidents.size() + "):", ix, dy, GuiColorPalette.poll, iw);
                  dy += 11;
                  for (JsonObject inc : this.incidents) {
                     this.drawText(g, "  [" + str(inc, "level") + "] " + str(inc, "detail"), ix, dy, GuiColorPalette.flush, iw);
                     dy += 11;
                  }
               }
               int contentH = (dy + this.listScroll) - y;
               this.lastMaxScroll = Math.max(0, contentH - listH);
               this.listScroll = Math.min(this.listScroll, this.lastMaxScroll);
            } finally {
               UiClipStack.getInstance().pop(g);
            }
         } else {
            int y = bt + ctl + 12;
            this.drawText(g, "Fleet Total Balance: " + this.totalBalanceText + " (" + this.accountBalances.size() + " bots)", ix, y, GuiColorPalette.open, iw);
            y += 12;
            StringBuilder balSummary = new StringBuilder();
            for (JsonObject a : this.accountBalances) {
               if (!balSummary.isEmpty()) {
                  balSummary.append("  |  ");
               }
               balSummary.append(str(a, "worker")).append(": ").append(strDef(a, "balance_text", "-"));
            }
            if (!balSummary.isEmpty()) {
               this.drawText(g, balSummary.toString(), ix, y, -7429889, iw);
               y += 12;
            }
            int listH = Math.max(40, bt + bh - y - ctl - 8);
            this.lastMaxScroll = Math.max(0, this.activityRows.size() * 11 - listH);
            this.listScroll = Math.min(this.listScroll, this.lastMaxScroll);
            UiClipStack.getInstance().push(g, UiRect.init(ix, y, iw, listH));
            try {
               int dy = y - this.listScroll;
               if (this.activityRows.isEmpty()) {
                  this.drawText(g, "No activity rows match current filter.", ix, dy, -9208941, iw);
               } else {
                  for (JsonObject r : this.activityRows) {
                     if (dy + 11 > y && dy < y + listH) {
                        long at = r.has("at_ms") && !r.get("at_ms").isJsonNull() ? r.get("at_ms").getAsLong() : 0L;
                        String tStr = CLOCK_FMT.format(Instant.ofEpochMilli(Math.max(0L, at)));
                        String wk = str(r, "worker");
                        String txt = str(r, "text");
                        String line = "[" + tStr + "] " + (wk.isEmpty() ? "" : wk + ": ") + txt;
                        this.drawText(g, line, ix, dy, GuiColorPalette.flush, iw);
                     }
                     dy += 11;
                  }
               }
            } finally {
               UiClipStack.getInstance().pop(g);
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
   public boolean mouseScrolled(double x, double y, double sx, double sy) {
      int next = Math.max(0, Math.min(this.lastMaxScroll, this.listScroll - (int)Math.signum(sy) * 22));
      if (next != this.listScroll) {
         this.listScroll = next;
         if (this.activeTab == 0) {
            this.rebuildLayout();
         }
      }
      return true;
   }

   @Override
   public boolean keyPressed(KeyEvent event) {
      int key = Compat263.keyEventGlfwKey(event);
      if (key == 256) {
         this.onClose();
         return true;
      }
      if ((key == 257 || key == 335) && this.activeTab == 2 && this.actSearchField != null && this.actSearchField.isFocused()) {
         this.refreshTabAsync(false);
         return true;
      }
      return super.keyPressed(event);
   }

   private void runOnClient(Runnable r) {
      if (this.minecraft != null) {
         this.minecraft.execute(r);
      }
   }

   private int controlHeight() {
      return UiDensityMetrics.scaledHeight(16);
   }

   private int panelWidth() {
      return Math.min(MAX_PANEL_WIDTH, Math.max(360, this.virtualWidth() - 16));
   }

   private int panelX() {
      return Math.max(4, (this.virtualWidth() - this.panelWidth()) / 2);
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
      return Math.max(150, this.virtualHeight() - 8 - this.bodyTop());
   }

   private int buttonWidth(String label) {
      return UiDensityMetrics.buttonWidthForText(UiTextStyleHelper.init(this.font, label, THEME.init_Identifier_l(UiTextStyleRole.read), 0));
   }

   private void drawText(GuiGraphicsExtractor g, String text, int x, int y, int color, int maxW) {
      UiTextStyleHelper.init(g, this.font, text == null ? "" : text, THEME.init_Identifier_l(UiTextStyleRole.read), color, x, y, Math.max(1, maxW), false);
   }

   private static List<JsonObject> parseObjects(JsonObject parent, String key) {
      List<JsonObject> out = new ArrayList<>();
      if (parent != null && parent.has(key) && parent.get(key).isJsonArray()) {
         for (JsonElement el : parent.getAsJsonArray(key)) {
            if (el.isJsonObject()) {
               out.add(el.getAsJsonObject());
            }
         }
      }
      return out;
   }

   private static String str(JsonObject o, String key) {
      return o != null && o.has(key) && !o.get(key).isJsonNull() ? o.get(key).getAsString() : "";
   }

   private static String strDef(JsonObject o, String key, String def) {
      String s = str(o, key);
      return s.isEmpty() ? def : s;
   }

   private static String numStr(JsonObject o, String key) {
      return o != null && o.has(key) && !o.get(key).isJsonNull() ? o.get(key).getAsString() : "0";
   }

   private static boolean bool(JsonObject o, String key, boolean def) {
      return o != null && o.has(key) && !o.get(key).isJsonNull() ? o.get(key).getAsBoolean() : def;
   }
}
