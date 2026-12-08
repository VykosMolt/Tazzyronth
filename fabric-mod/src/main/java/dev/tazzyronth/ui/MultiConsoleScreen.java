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
import dev.tazzyronth.TazzyConfig;
import dev.tazzyronth.TazzyToast;
import dev.tazzyronth.accounts.ActiveAccountRouteState;
import dev.tazzyronth.accounts.MinecraftAccountSwitcher;
import dev.tazzyronth.ipc.MultiDaemonManager;
import dev.tazzyronth.ipc.MultiIpcEvent;
import dev.tazzyronth.ui.toolkit.window.ThemePaletteManager;
import dev.tazzyronth.ui.toolkit.core.UiVirtualScale;
import com.google.gson.JsonArray;
import com.google.gson.JsonElement;
import com.google.gson.JsonObject;
import java.time.Instant;
import java.time.ZoneId;
import java.time.format.DateTimeFormatter;
import java.util.ArrayList;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Set;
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
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

/**
 * Unified Rust-backed Multi & Tazzyronth Fleet Console.
 *
 * <p>Provides profile launching, unified roster (static Tazzyronth workers + dynamic Multi bots),
 * one-click Switch/Takeover & Release, live deduplicated multi-bot chat, Tab command completion
 * via Rust {@code complete}, broadcast commands, 24/7 Detached mode toggle, and Diagnostics export.
 */
public class MultiConsoleScreen extends MultiScaledScreen {
   private static final Logger LOGGER = LoggerFactory.getLogger("MultiConsoleScreen");
   private static final UiPanelRenderer THEME = new UiPanelRenderer();
   private static final int MAX_PANEL_WIDTH = 660;
   private static final DateTimeFormatter CLOCK_FMT = DateTimeFormatter.ofPattern("HH:mm:ss").withZone(ZoneId.systemDefault());

   private final Screen parent;
   private final List<OverlayActionButton> buttons = new ArrayList<>();
   private final List<BotRow> botRows = new ArrayList<>();
   private final Set<String> selectedBots = new LinkedHashSet<>();
   private final Consumer<MultiIpcEvent> eventListener = this::onDaemonEvent;
   private final AtomicBoolean refreshInFlight = new AtomicBoolean();
   private final AtomicBoolean refreshPending = new AtomicBoolean();
   private final AtomicBoolean policyInFlight = new AtomicBoolean();
   private final AtomicBoolean policyPending = new AtomicBoolean();

   private List<BotEntry> bots = List.of();
   private List<ProfileRef> profiles = List.of();
   private List<ChatLine> chatLines = new ArrayList<>();

   private int selectedProfileIdx;
   private boolean filterChatToSelected;
   private String focusedBotId = "";
   private List<String> tabSuggestions = List.of();

   private int rosterScroll;
   private int chatScroll;
   private boolean autoAcceptArmed;
   private int pendingLoginCount;
   private int pendingMapCount;
   private volatile boolean closed;
   private boolean initializedOnce;
   private volatile boolean busy;
   private volatile String status = "Connecting to tazzyronth daemon...";
   private volatile int statusColor = GuiColorPalette.close;

   private EditBox serverField;
   private EditBox commandField;

   public MultiConsoleScreen(Screen parent) {
      super(Component.literal("Tazzyronth Console"));
      this.parent = parent;
   }

   @Override
   protected void init() {
      this.closed = false;
      String prevServer = this.serverField != null ? this.serverField.getValue() : null;
      String prevCmd = this.commandField != null ? this.commandField.getValue() : null;

      MultiProximityAlertHandler.install();
      MultiDaemonManager.getInstance().addEventListener(this.eventListener);
      this.serverField = this.createField("Server address (auto-filled when in-game)");
      if (prevServer != null) {
         this.serverField.setValue(prevServer);
      } else if (this.minecraft != null && this.minecraft.getCurrentServer() != null) {
         this.serverField.setValue(this.minecraft.getCurrentServer().ip);
      }
      this.commandField = this.createField("Chat or /command (Tab completes on selected bot)");
      if (prevCmd != null) {
         this.commandField.setValue(prevCmd);
      }
      this.rebuildLayout();
      if (!this.initializedOnce) {
         this.initializedOnce = true;
         this.refreshAllAsync(false);
      } else {
         this.refreshAllAsync(true);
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

   private void onDaemonEvent(MultiIpcEvent ev) {
      if (this.closed || ev == null || this.minecraft == null) {
         return;
      }
      String topic = ev.topic();
      if ("multi_chat".equals(topic)) {
         ChatLine line = parseChatLine(ev.data());
         this.minecraft.execute(() -> {
            if (this.closed) {
               return;
            }
            mergeChatLine(this.chatLines, line);
            while (this.chatLines.size() > 300) {
               this.chatLines.removeFirst();
            }
         });
      } else if ("login_prompt".equals(topic) || "map_frame".equals(topic) || "verification_prompt".equals(topic) || "policy_status".equals(topic)) {
         this.minecraft.execute(() -> {
            if (!this.closed && !this.busy) {
               this.refreshPolicyStatusAsync();
            }
         });
      } else if ("state_changed".equals(topic) || "multi_batch".equals(topic) || "gateway".equals(topic)) {
         this.minecraft.execute(() -> {
            if (!this.closed && !this.busy) {
               this.refreshAllAsync(true);
            }
         });
      }
   }

   private void refreshAllAsync(boolean silent) {
      if (this.closed) {
         return;
      }
      if (!this.refreshInFlight.compareAndSet(false, true)) {
         this.refreshPending.set(true);
         return;
      }
      if (!silent) {
         this.status = "Refreshing fleet roster...";
         this.statusColor = -7429889;
      }
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            JsonObject roster = mgr.multiRoster();
            JsonObject profs = mgr.profileList();
            JsonObject chat = mgr.multiChatHistory(150, null, null);
            JsonObject polSt = mgr.multiPolicyStatus();
            List<BotEntry> parsedBots = parseBots(roster);
            List<ProfileRef> parsedProfs = parseProfiles(profs);
            List<ChatLine> parsedChat = parseChatList(chat);
            int online = numInt(roster, "online", 0);
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.bots = parsedBots;
                  this.profiles = parsedProfs;
                  this.chatLines = new ArrayList<>(parsedChat);
                  this.applyPolicyStatus(polSt);
                  if (this.selectedProfileIdx >= this.profiles.size()) {
                     this.selectedProfileIdx = 0;
                  }
                  if (this.focusedBotId.isEmpty() && !this.bots.isEmpty()) {
                     this.focusedBotId = this.bots.getFirst().id;
                  }
                  if (!silent) {
                     this.status = online + " online / " + parsedBots.size() + " bots";
                     this.statusColor = online > 0 ? GuiColorPalette.open : GuiColorPalette.close;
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
                  this.status = "Daemon error: " + err;
                  this.statusColor = GuiColorPalette.poll;
                  this.rebuildLayout();
               });
            }
         } finally {
            this.refreshInFlight.set(false);
            if (!this.closed && this.refreshPending.getAndSet(false) && this.minecraft != null) {
               this.minecraft.execute(() -> this.refreshAllAsync(true));
            }
         }
      }, Util.ioPool());
   }

   private void rebuildLayout() {
      this.buttons.clear();
      this.botRows.clear();
      if (this.serverField == null) {
         return;
      }
      int ctl = this.controlHeight();
      int gap = 3;
      int rightEdge = this.inputX() + this.inputWidth();

      // Row 1: Back, [24/7 Detached], [Profiles], [Routes], [Accounts], [Diag], [Refresh]
      int backW = this.buttonWidth("Back");
      this.buttons.add(OverlayActionButton.create(this.inputX(), this.topRowY(), backW, ctl, Component.literal("Back"), b -> this.onClose()).setTone(OverlayActionButton.ButtonTone.SECONDARY));

      boolean detached = MultiDaemonManager.getInstance().isDetached();
      String detLbl = detached ? "24/7: ON" : "24/7: OFF";
      String themeLbl = TazzyConfig.getGlobal().activeAccentHex();
      String[] topRightLabels = {themeLbl, detLbl, "Automation", "Shared GUI", "Profiles", "Routes", "Accounts", "Diag", "Refresh"};
      int availRight = Math.max(180, this.inputWidth() - backW - 90);
      int[] trW = this.fitLabelWidths(availRight, 2, topRightLabels);
      int totalTr = 0;
      for (int w : trW) {
         totalTr += w;
      }
      totalTr += (trW.length - 1) * 2;
      int rx = rightEdge - totalTr;
      this.buttons.add(OverlayActionButton.create(rx, this.topRowY(), trW[0], ctl, Component.literal(themeLbl), b -> {
         String next = TazzyConfig.getGlobal().cycleAccentHex();
         TazzyToast.load("Accent: " + next);
         this.rebuildLayout();
      }).setTone(OverlayActionButton.ButtonTone.SECONDARY));
      rx += trW[0] + 2;
      this.buttons.add(OverlayActionButton.create(rx, this.topRowY(), trW[1], ctl, Component.literal(detLbl), b -> this.toggleDetached()).setTone(detached ? OverlayActionButton.ButtonTone.SUCCESS : OverlayActionButton.ButtonTone.SECONDARY));
      rx += trW[1] + 2;
      this.buttons.add(OverlayActionButton.create(rx, this.topRowY(), trW[2], ctl, Component.literal("Automation"), b -> this.minecraft.gui.setScreen(new MultiAutomationScreen(this))).setTone(OverlayActionButton.ButtonTone.SECONDARY));
      rx += trW[2] + 2;
      OverlayActionButton sharedGuiBtn = OverlayActionButton.create(rx, this.topRowY(), trW[3], ctl, Component.literal("Shared GUI"), b -> this.openSharedGui()).setTone(OverlayActionButton.ButtonTone.PRIMARY);
      sharedGuiBtn.active = this.bots.stream().anyMatch(b -> b.connected);
      this.buttons.add(sharedGuiBtn);
      rx += trW[3] + 2;
      this.buttons.add(OverlayActionButton.create(rx, this.topRowY(), trW[4], ctl, Component.literal("Profiles"), b -> this.minecraft.gui.setScreen(new MultiProfileSetupScreen(this))).setTone(OverlayActionButton.ButtonTone.SECONDARY));
      rx += trW[4] + 2;
      this.buttons.add(OverlayActionButton.create(rx, this.topRowY(), trW[5], ctl, Component.literal("Routes"), b -> this.minecraft.gui.setScreen(new MultiProxyPickerScreen(this, null))).setTone(OverlayActionButton.ButtonTone.SECONDARY));
      rx += trW[5] + 2;
      this.buttons.add(OverlayActionButton.create(rx, this.topRowY(), trW[6], ctl, Component.literal("Accounts"), b -> this.minecraft.gui.setScreen(new AccountsScreen(this))).setTone(OverlayActionButton.ButtonTone.SECONDARY));
      rx += trW[6] + 2;
      this.buttons.add(OverlayActionButton.create(rx, this.topRowY(), trW[7], ctl, Component.literal("Diag"), b -> this.copyDiagnostics()).setTone(OverlayActionButton.ButtonTone.SECONDARY));
      rx += trW[7] + 2;
      this.buttons.add(OverlayActionButton.create(rx, this.topRowY(), trW[8], ctl, Component.literal("Refresh"), b -> this.refreshAllAsync(false)).setTone(OverlayActionButton.ButtonTone.SECONDARY));

      // Row 2: Launch bar (Server field + Profile cycler + Start Profile + Stop All)
      int ly = this.launchRowY();
      int stopW = this.buttonWidth("Stop All");
      int startW = this.buttonWidth("Start");
      int profW = Math.min(130, Math.max(70, this.inputWidth() / 4));
      int serverW = Math.max(80, this.inputWidth() - stopW - startW - profW - gap * 3);

      this.serverField.setX(this.inputX());
      this.serverField.setY(ly);
      this.serverField.setSize(serverW, ctl);

      int px = this.inputX() + serverW + gap;
      String profLbl = this.profiles.isEmpty() ? "No Profiles" : "Profile: " + this.profiles.get(this.selectedProfileIdx).name;
      OverlayActionButton profBtn = OverlayActionButton.create(px, ly, profW, ctl, Component.literal(profLbl), b -> {
         if (!this.profiles.isEmpty()) {
            this.selectedProfileIdx = (this.selectedProfileIdx + 1) % this.profiles.size();
            String ps = this.profiles.get(this.selectedProfileIdx).server;
            if (!ps.isEmpty()) {
               this.serverField.setValue(ps);
            }
            this.rebuildLayout();
         } else {
            this.minecraft.gui.setScreen(new MultiProfileSetupScreen(this));
         }
      }).setTone(OverlayActionButton.ButtonTone.SECONDARY);
      this.buttons.add(profBtn);

      int sx = px + profW + gap;
      OverlayActionButton startBtn = OverlayActionButton.create(sx, ly, startW, ctl, Component.literal("Start"), b -> this.launchSelectedProfile()).setTone(OverlayActionButton.ButtonTone.PRIMARY);
      startBtn.active = !this.busy && !this.profiles.isEmpty();
      this.buttons.add(startBtn);

      OverlayActionButton stopBtn = OverlayActionButton.create(sx + startW + gap, ly, stopW, ctl, Component.literal("Stop All"), b -> this.stopAllBots()).setTone(OverlayActionButton.ButtonTone.DANGER);
      stopBtn.active = !this.busy;
      this.buttons.add(stopBtn);

      // Left pane roster rows
      int rowH = Math.max(20, ctl + 4);
      int pitch = rowH + 2;
      int top = this.rosterTop();
      int bottom = this.rosterBottom();
      int maxScroll = Math.max(0, this.bots.size() * pitch - (bottom - top));
      this.rosterScroll = Math.max(0, Math.min(maxScroll, this.rosterScroll));
      int first = this.rosterScroll / pitch;
      int rowY = top - this.rosterScroll % pitch;
      for (int i = first; i < this.bots.size() && rowY + rowH <= bottom; i++) {
         BotEntry bot = this.bots.get(i);
         if (rowY + rowH <= top) {
            rowY += pitch;
            continue;
         }
         int btnH = Math.max(14, rowH - 4);
         int btnY = rowY + (rowH - btnH) / 2;
         int curX = this.leftInnerX() + this.leftInnerW() - 2;
         String connLbl = bot.connected || bot.joining ? "Disc" : "Join";
         int connW = Math.max(this.buttonWidth("Disc"), this.buttonWidth("Join"));
         curX -= connW;
         OverlayActionButton connBtn = OverlayActionButton.create(curX, btnY, connW, btnH, Component.literal(connLbl), b -> this.toggleBotConnection(bot))
            .setTone(bot.connected || bot.joining ? OverlayActionButton.ButtonTone.DANGER : OverlayActionButton.ButtonTone.SUCCESS);
         connBtn.active = !this.busy;

         OverlayActionButton guiBtn = null;
         OverlayActionButton povBtn = null;
         if (bot.connected) {
            int gw = this.buttonWidth("GUI");
            curX -= 2 + gw;
            guiBtn = OverlayActionButton.create(curX, btnY, gw, btnH, Component.literal("GUI"), b ->
               this.minecraft.gui.setScreen(new TazzyGuiScreen(this, List.of(bot.id)))
            ).setTone(OverlayActionButton.ButtonTone.SECONDARY);

            boolean isPovThis = bot.id.equals(dev.tazzyronth.pilot.MultiPilotController.activeWorker());
            String povLbl = isPovThis ? "Exit" : "POV";
            int pw = Math.max(this.buttonWidth("POV"), this.buttonWidth("Exit"));
            curX -= 2 + pw;
            povBtn = OverlayActionButton.create(curX, btnY, pw, btnH, Component.literal(povLbl), b -> {
               if (bot.id.equals(dev.tazzyronth.pilot.MultiPilotController.activeWorker())) {
                  dev.tazzyronth.pilot.MultiPilotController.stopPov("POV ended.");
                  this.rebuildLayout();
               } else {
                  dev.tazzyronth.pilot.MultiPilotController.startPovAsync(bot.id);
               }
            }).setTone(isPovThis ? OverlayActionButton.ButtonTone.SUCCESS : OverlayActionButton.ButtonTone.SECONDARY);
            povBtn.active = !this.busy && (isPovThis || dev.tazzyronth.pilot.MultiPilotController.canStartPov(bot.id, bot.uuid, bot.username));
         }

         OverlayActionButton swBtn = null;
         if ("multi".equals(bot.source) && !bot.accountId.isEmpty()) {
            int swW = this.buttonWidth("Switch");
            curX -= 2 + swW;
            swBtn = OverlayActionButton.create(curX, btnY, swW, btnH, Component.literal("Switch"), b -> this.takeoverBot(bot))
               .setTone(OverlayActionButton.ButtonTone.PRIMARY);
            swBtn.active = !this.busy;
         }
         this.botRows.add(new BotRow(bot, rowY, swBtn, povBtn, guiBtn, connBtn));
         rowY += pitch;
      }

      // Right pane: Chat controls & command input bar
      int cx = this.rightInnerX();
      int cw = this.rightInnerW();
      int barY = this.bodyTop() + 4;
      String filtLbl = this.filterChatToSelected ? "Chat: Selected" : "Chat: All";
      int filtW = this.buttonWidth(filtLbl);
      int clearW = this.buttonWidth("Clear");
      int relW = this.buttonWidth("Release");
      int bCur = cx + cw;
      if (ActiveAccountRouteState.getInstance().isVaultManaged()) {
         bCur -= relW;
         this.buttons.add(OverlayActionButton.create(bCur, barY, relW, ctl, Component.literal("Release"), b -> this.releaseHumanClaim()).setTone(OverlayActionButton.ButtonTone.SECONDARY));
         bCur -= 2;
      }
      bCur -= clearW;
      this.buttons.add(OverlayActionButton.create(bCur, barY, clearW, ctl, Component.literal("Clear"), b -> {
         this.chatLines.clear();
         this.tabSuggestions = List.of();
      }).setTone(OverlayActionButton.ButtonTone.SECONDARY));
      bCur -= 2 + filtW;
      this.buttons.add(OverlayActionButton.create(bCur, barY, filtW, ctl, Component.literal(filtLbl), b -> {
         this.filterChatToSelected = !this.filterChatToSelected;
         this.rebuildLayout();
      }).setTone(this.filterChatToSelected ? OverlayActionButton.ButtonTone.FILTER_ON : OverlayActionButton.ButtonTone.FILTER_OFF));

      // Phase 5 live toolbar row directly beneath chat header
      int p5Y = barY + ctl + 3;
      String armLbl = this.autoAcceptArmed ? "Armed: ON" : "Arm TPA";
      String loginLbl = this.pendingLoginCount > 0 ? "Login(" + this.pendingLoginCount + ")" : "Login";
      String mapsLbl = this.pendingMapCount > 0 ? "Maps(" + this.pendingMapCount + ")" : "Maps";
      String[] p5Labels = {armLbl, loginLbl, mapsLbl, "Quick", "Auto", "Policy"};
      int[] p5W = this.fitLabelWidths(cw, 2, p5Labels);
      int p5x = cx;
      this.buttons.add(OverlayActionButton.create(p5x, p5Y, p5W[0], ctl, Component.literal(armLbl), b -> this.toggleArmAutoAccept())
         .setTone(this.autoAcceptArmed ? OverlayActionButton.ButtonTone.SUCCESS : OverlayActionButton.ButtonTone.SECONDARY));
      p5x += p5W[0] + 2;
      this.buttons.add(OverlayActionButton.create(p5x, p5Y, p5W[1], ctl, Component.literal(loginLbl), b ->
         this.minecraft.gui.setScreen(new MultiLoginPromptScreen(this, this.focusedBotId))
      ).setTone(this.pendingLoginCount > 0 ? OverlayActionButton.ButtonTone.DANGER : OverlayActionButton.ButtonTone.SECONDARY));
      p5x += p5W[1] + 2;
      this.buttons.add(OverlayActionButton.create(p5x, p5Y, p5W[2], ctl, Component.literal(mapsLbl), b ->
         this.minecraft.gui.setScreen(new MultiMapViewerScreen(this, this.focusedBotId))
      ).setTone(this.pendingMapCount > 0 ? OverlayActionButton.ButtonTone.PRIMARY : OverlayActionButton.ButtonTone.SECONDARY));
      p5x += p5W[2] + 2;
      boolean hasProf = !this.profiles.isEmpty();
      OverlayActionButton quickBtn = OverlayActionButton.create(p5x, p5Y, p5W[3], ctl, Component.literal("Quick"), b -> {
         if (!this.profiles.isEmpty()) {
            ProfileRef pr = this.profiles.get(this.selectedProfileIdx);
            this.minecraft.gui.setScreen(new MultiQuickActionScreen(this, pr.id, pr.name, new ArrayList<>(this.selectedBots), this.focusedBotId));
         }
      }).setTone(OverlayActionButton.ButtonTone.SECONDARY);
      quickBtn.active = hasProf;
      this.buttons.add(quickBtn);
      p5x += p5W[3] + 2;
      OverlayActionButton autoBtn = OverlayActionButton.create(p5x, p5Y, p5W[4], ctl, Component.literal("Auto"), b -> {
         if (!this.profiles.isEmpty()) {
            ProfileRef pr = this.profiles.get(this.selectedProfileIdx);
            this.minecraft.gui.setScreen(new MultiAutoAcceptScreen(this, pr.id, pr.name));
         }
      }).setTone(OverlayActionButton.ButtonTone.SECONDARY);
      autoBtn.active = hasProf;
      this.buttons.add(autoBtn);
      p5x += p5W[4] + 2;
      OverlayActionButton polBtn = OverlayActionButton.create(p5x, p5Y, p5W[5], ctl, Component.literal("Policy"), b -> {
         if (!this.profiles.isEmpty()) {
            ProfileRef pr = this.profiles.get(this.selectedProfileIdx);
            this.minecraft.gui.setScreen(new MultiPacketPolicyScreen(this, pr.id, pr.name));
         }
      }).setTone(OverlayActionButton.ButtonTone.SECONDARY);
      polBtn.active = hasProf;
      this.buttons.add(polBtn);

      // Bottom command bar
      int cmdY = this.bodyTop() + this.bodyH() - ctl - 4;
      int allW = this.buttonWidth("All");
      int sendW = this.buttonWidth("Send");
      int cmdW = Math.max(60, cw - sendW - allW - 4);
      this.commandField.setX(cx);
      this.commandField.setY(cmdY);
      this.commandField.setSize(cmdW, ctl);
      this.buttons.add(OverlayActionButton.create(cx + cmdW + 2, cmdY, sendW, ctl, Component.literal("Send"), b -> this.sendCommand(false)).setTone(OverlayActionButton.ButtonTone.PRIMARY));
      this.buttons.add(OverlayActionButton.create(cx + cmdW + 2 + sendW + 2, cmdY, allW, ctl, Component.literal("All"), b -> this.sendCommand(true)).setTone(OverlayActionButton.ButtonTone.SECONDARY));
   }

   // ---- Actions ----

   private void applyPolicyStatus(JsonObject st) {
      if (st == null) {
         return;
      }
      boolean tpa = bool(st, "tpa_armed", false);
      boolean trade = bool(st, "trade_armed", false);
      this.autoAcceptArmed = tpa || trade;
      this.pendingLoginCount = st.has("pending_login_prompts") && st.get("pending_login_prompts").isJsonArray()
         ? st.getAsJsonArray("pending_login_prompts").size() : 0;
      int maps = numInt(st, "map_count", 0);
      int vps = numInt(st, "verification_prompt_count", 0);
      this.pendingMapCount = Math.max(maps, vps);
   }

   private void refreshPolicyStatusAsync() {
      if (this.closed) {
         return;
      }
      if (!this.policyInFlight.compareAndSet(false, true)) {
         this.policyPending.set(true);
         return;
      }
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            JsonObject st = mgr.multiPolicyStatus();
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.applyPolicyStatus(st);
                  this.rebuildLayout();
               });
            }
         } catch (Throwable t) {
            LOGGER.debug("Multi policy status refresh failed: {}", rootMessage(t));
         } finally {
            this.policyInFlight.set(false);
            if (!this.closed && this.policyPending.getAndSet(false) && this.minecraft != null) {
               this.minecraft.execute(this::refreshPolicyStatusAsync);
            }
         }
      }, Util.ioPool());
   }

   private void toggleArmAutoAccept() {
      boolean next = !this.autoAcceptArmed;
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            JsonObject st = mgr.multiArmAutoAccept("all", next, 60);
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.applyPolicyStatus(st);
                  this.toast(next ? "Armed Auto-Accept (60s)" : "Disarmed Auto-Accept", next ? GuiColorPalette.open : GuiColorPalette.close);
                  this.rebuildLayout();
               });
            }
         } catch (Throwable t) {
            String err = rootMessage(t);
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (!this.closed) {
                     this.toast(err, GuiColorPalette.poll);
                  }
               });
            }
         }
      }, Util.ioPool());
   }

   private void openSharedGui() {
      List<String> targets = new ArrayList<>();
      for (BotEntry b : this.bots) {
         if (b.connected && (this.selectedBots.isEmpty() || this.selectedBots.contains(b.id))) {
            targets.add(b.id);
         }
      }
      if (targets.isEmpty()) {
         this.toast("No online bots available for Shared GUI", GuiColorPalette.write);
         return;
      }
      this.minecraft.gui.setScreen(new TazzyGuiScreen(this, targets));
   }

   private void toggleDetached() {
      boolean next = !MultiDaemonManager.getInstance().isDetached();
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            mgr.setDetached(next);
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  String msg = next ? "24/7 Detached mode ON (daemon stays running after exit)" : "Client-managed mode ON (daemon stops on exit)";
                  this.status = msg;
                  this.statusColor = GuiColorPalette.open;
                  this.toast(msg, GuiColorPalette.open);
                  this.rebuildLayout();
               });
            }
         } catch (Throwable t) {
            String err = rootMessage(t);
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (!this.closed) {
                     this.toast(err, GuiColorPalette.poll);
                  }
               });
            }
         }
      }, Util.ioPool());
   }

   private void launchSelectedProfile() {
      if (this.profiles.isEmpty() || this.busy) {
         return;
      }
      ProfileRef p = this.profiles.get(this.selectedProfileIdx);
      String srv = trim(this.serverField.getValue());
      JsonObject req = new JsonObject();
      req.addProperty("profile_id", p.id);
      if (!srv.isEmpty()) {
         req.addProperty("server", srv);
      }
      this.busy = true;
      this.status = "Launching profile " + p.name + "...";
      this.statusColor = -7429889;
      this.rebuildLayout();
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            JsonObject res = mgr.multiStart(req);
            int q = res.has("queued") && res.get("queued").isJsonArray() ? res.getAsJsonArray("queued").size() : 0;
            String msg = "Queued " + q + " bot(s) for " + p.name;
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.busy = false;
                  this.status = msg;
                  this.statusColor = GuiColorPalette.open;
                  this.toast(msg, GuiColorPalette.open);
                  this.refreshAllAsync(true);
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
                  this.status = err;
                  this.statusColor = GuiColorPalette.poll;
                  this.toast(err, GuiColorPalette.poll);
                  this.rebuildLayout();
               });
            }
         }
      }, Util.ioPool());
   }

   private void stopAllBots() {
      this.busy = true;
      this.rebuildLayout();
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            JsonObject res = mgr.multiStop(null);
            int n = res.has("stopped") && res.get("stopped").isJsonArray() ? res.getAsJsonArray("stopped").size() : 0;
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.busy = false;
                  this.status = "Stopped " + n + " Multi bot(s)";
                  this.statusColor = GuiColorPalette.open;
                  this.toast(this.status, GuiColorPalette.open);
                  this.refreshAllAsync(true);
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
                  this.toast(err, GuiColorPalette.poll);
                  this.rebuildLayout();
               });
            }
         }
      }, Util.ioPool());
   }

   private void toggleBotConnection(BotEntry bot) {
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            if (bot.connected || bot.joining) {
               mgr.multiBotDisconnect(bot.id);
            } else {
               mgr.multiBotReconnect(bot.id);
            }
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (!this.closed) {
                     this.refreshAllAsync(true);
                  }
               });
            }
         } catch (Throwable t) {
            String err = rootMessage(t);
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (!this.closed) {
                     this.toast(err, GuiColorPalette.poll);
                  }
               });
            }
         }
      }, Util.ioPool());
   }

   private void takeoverBot(BotEntry bot) {
      if (bot == null || bot.accountId.isEmpty() || this.busy) {
         return;
      }
      this.busy = true;
      this.status = "Yielding " + bot.username + " & switching in-game...";
      this.statusColor = -7429889;
      this.rebuildLayout();
      MinecraftAccountSwitcher.switchToAccountAsync(bot.accountId).thenAccept(res -> {
         if (this.minecraft != null) {
            this.minecraft.execute(() -> {
               if (this.closed) {
                  return;
               }
               this.busy = false;
               this.status = res.message();
               this.statusColor = res.ok() ? GuiColorPalette.open : GuiColorPalette.poll;
               this.toast(res.message(), this.statusColor);
               this.refreshAllAsync(true);
            });
         }
      });
   }

   private void releaseHumanClaim() {
      MinecraftAccountSwitcher.restoreDefaultAccountAsync().thenAccept(res -> {
         if (this.minecraft != null) {
            this.minecraft.execute(() -> {
               if (this.closed) {
                  return;
               }
               this.status = res.message();
               this.statusColor = res.ok() ? GuiColorPalette.open : GuiColorPalette.poll;
               this.toast(res.message(), this.statusColor);
               this.refreshAllAsync(true);
            });
         }
      });
   }

   private void sendCommand(boolean broadcastAll) {
      String text = trim(this.commandField.getValue());
      if (text.isEmpty()) {
         return;
      }
      List<String> targets = new ArrayList<>();
      if (!broadcastAll) {
         if (!this.selectedBots.isEmpty()) {
            targets.addAll(this.selectedBots);
         } else if (!this.focusedBotId.isEmpty()) {
            targets.add(this.focusedBotId);
         } else {
            this.status = "Select or focus a bot first, or click All to broadcast";
            this.statusColor = GuiColorPalette.write;
            this.toast(this.status, GuiColorPalette.write);
            return;
         }
      }
      this.commandField.setValue("");
      this.tabSuggestions = List.of();
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            JsonObject res = mgr.multiBroadcast(text, broadcastAll ? null : targets, 120, broadcastAll);
            int n = numInt(res, "count", 0);
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.status = "Sent to " + n + " bot(s)";
                  this.statusColor = GuiColorPalette.open;
               });
            }
         } catch (Throwable t) {
            String err = rootMessage(t);
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (!this.closed) {
                     this.status = err;
                     this.statusColor = GuiColorPalette.poll;
                     this.toast(err, GuiColorPalette.poll);
                  }
               });
            }
         }
      }, Util.ioPool());
   }

   private void triggerTabComplete() {
      String raw = this.commandField.getValue();
      if (raw == null || raw.isBlank()) {
         return;
      }
      String target = !this.focusedBotId.isEmpty()
         ? this.focusedBotId
         : this.bots.stream().filter(b -> b.connected).map(b -> b.id).findFirst().orElse("");
      if (target.isEmpty()) {
         return;
      }
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            JsonObject res = mgr.complete(target, raw);
            List<String> list = new ArrayList<>();
            if (res != null && res.has("suggestions") && res.get("suggestions").isJsonArray()) {
               for (JsonElement el : res.getAsJsonArray("suggestions")) {
                  if (el != null && el.isJsonPrimitive()) {
                     list.add(el.getAsString());
                  }
               }
            }
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.tabSuggestions = list;
                  if (list.size() == 1) {
                     String cur = this.commandField.getValue();
                     int sp = cur.lastIndexOf(' ');
                     String next = sp >= 0 ? cur.substring(0, sp + 1) + list.getFirst() : "/" + list.getFirst().replaceFirst("^/", "");
                     this.commandField.setValue(next);
                  }
               });
            }
         } catch (Throwable t) {
            LOGGER.debug("Multi tab completion failed for {}: {}", target, rootMessage(t));
         }
      }, Util.ioPool());
   }

   private void copyDiagnostics() {
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            JsonObject res = mgr.multiDiagnostics();
            String text = str(res, "text");
            if (this.minecraft != null && !text.isEmpty()) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.minecraft.keyboardHandler.setClipboard(text);
                  this.toast("Copied redacted Multi diagnostics to clipboard", GuiColorPalette.open);
               });
            }
         } catch (Throwable t) {
            String err = rootMessage(t);
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (!this.closed) {
                     this.toast(err, GuiColorPalette.poll);
                  }
               });
            }
         }
      }, Util.ioPool());
   }

   // ---- Rendering & Input ----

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
         this.drawText(graphics, "Multi Console", this.inputX() + this.buttonWidth("Back") + 6, hy, GuiColorPalette.flush, 100);

         // Left roster header
         this.drawText(graphics, "Fleet Roster (" + this.bots.size() + ")", this.leftInnerX(), this.bodyTop() + 5, GuiColorPalette.flush, this.leftInnerW() / 2);
         this.drawText(graphics, this.status, this.leftInnerX() + this.leftInnerW() / 2, this.bodyTop() + 5, this.statusColor, this.leftInnerW() / 2);

         // Render roster rows
         int rowH = Math.max(20, this.controlHeight() + 4);
         UiClipStack.getInstance().push(graphics, UiRect.init(this.leftInnerX(), this.rosterTop(), this.leftInnerW(), this.rosterBottom() - this.rosterTop()));
         try {
            for (BotRow row : this.botRows) {
               BotEntry bot = row.bot;
               boolean sel = this.selectedBots.contains(bot.id);
               boolean focused = bot.id.equals(this.focusedBotId);
               int fill = bot.connected
                  ? ThemePaletteManager.recolor(858052714, ThemePaletteManager.ColorRole.SUCCESS)
                  : (focused ? ThemePaletteManager.recolor(606804509, ThemePaletteManager.ColorRole.OUTLINE) : 403771667);
               UiPrimitives.load(graphics, UiRect.init(this.leftInnerX(), row.y, this.leftInnerW(), rowH), 4, fill);
               int dotColor = switch (bot.status) {
                  case "online" -> GuiColorPalette.open;
                  case "joining" -> -7429889;
                  case "manual" -> GuiColorPalette.write;
                  case "error", "crashloop" -> GuiColorPalette.poll;
                  default -> GuiColorPalette.close;
               };
               UiPrimitives.load(graphics, UiRect.init(this.leftInnerX(), row.y + 2, 2, rowH - 4), 1, dotColor);

               int ty = row.y + Math.max(0, (rowH - 9) / 2);
               String mark = sel ? "[*] " : "";
               String info = bot.egress.isEmpty() ? bot.status : bot.egress;
               String line = mark + bot.username + "  (" + info + ")";
               int rightStop = (row.switchButton != null
                  ? row.switchButton.getX()
                  : (row.povButton != null
                     ? row.povButton.getX()
                     : (row.guiButton != null ? row.guiButton.getX() : row.connButton.getX()))) - 4;
               this.drawText(graphics, line, this.leftInnerX() + 6, ty, dotColor, Math.max(24, rightStop - (this.leftInnerX() + 6)));

               if (row.switchButton != null) {
                  OverlayActionButton.render(graphics, this.font, row.switchButton, vx, vy);
               }
               if (row.povButton != null) {
                  OverlayActionButton.render(graphics, this.font, row.povButton, vx, vy);
               }
               if (row.guiButton != null) {
                  OverlayActionButton.render(graphics, this.font, row.guiButton, vx, vy);
               }
               OverlayActionButton.render(graphics, this.font, row.connButton, vx, vy);
            }
         } finally {
            UiClipStack.getInstance().pop(graphics);
         }

         if (this.bots.isEmpty()) {
            this.drawText(graphics, "No active bots. Open Profiles to create and launch a Multi profile.", this.leftInnerX() + 4, this.rosterTop() + 6, GuiColorPalette.close, this.leftInnerW() - 8);
         }

         // Right pane chat header & log
         this.drawText(graphics, "Live Deduplicated Chat", this.rightInnerX(), this.bodyTop() + 6, GuiColorPalette.flush, 150);
         List<ChatLine> visibleChat = this.visibleChatLines();
         int chatTop = this.chatTop();
         int chatBottom = this.chatBottom();
         int lineH = 11;
         UiClipStack.getInstance().push(graphics, UiRect.init(this.rightInnerX(), chatTop, this.rightInnerW(), Math.max(10, chatBottom - chatTop)));
         try {
            int maxLines = Math.max(1, (chatBottom - chatTop) / lineH);
            int end = Math.max(0, visibleChat.size() - this.chatScroll);
            int start = Math.max(0, end - maxLines);
            int y = chatTop + 2;
            for (int i = start; i < end; i++) {
               ChatLine cl = visibleChat.get(i);
               String time = CLOCK_FMT.format(Instant.ofEpochMilli(Math.max(0L, cl.tsMs)));
               String src = cl.count > 1 ? "[x" + cl.count + "]" : "[" + (cl.bots.isEmpty() ? "?" : cl.bots.getFirst()) + "]";
               String txt = time + " " + src + " " + cl.line;
               this.drawText(graphics, txt, this.rightInnerX() + 2, y, cl.system ? GuiColorPalette.close : GuiColorPalette.flush, this.rightInnerW() - 4);
               y += lineH;
            }
         } finally {
            UiClipStack.getInstance().pop(graphics);
         }

         if (!this.tabSuggestions.isEmpty()) {
            String sug = "Tab: " + String.join(", ", this.tabSuggestions.subList(0, Math.min(6, this.tabSuggestions.size())));
            this.drawText(graphics, sug, this.rightInnerX() + 2, chatBottom - 11, -7429889, this.rightInnerW() - 4);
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
      int key = Compat263.keyEventGlfwKey(input);
      if (key == 256) {
         this.onClose();
         return true;
      }
      if (this.commandField != null && this.commandField.isFocused()) {
         if (key == 257 || key == 335) { // Enter
            this.sendCommand(false);
            return true;
         }
         if (key == 258) { // Tab
            this.triggerTabComplete();
            return true;
         }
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
         int rowH = Math.max(20, this.controlHeight() + 4);
         for (BotRow row : this.botRows) {
            if (row.switchButton != null && OverlayActionButton.handleClick(row.switchButton, ve.x(), ve.y(), 0)) {
               return true;
            }
            if (row.povButton != null && OverlayActionButton.handleClick(row.povButton, ve.x(), ve.y(), 0)) {
               return true;
            }
            if (row.guiButton != null && OverlayActionButton.handleClick(row.guiButton, ve.x(), ve.y(), 0)) {
               return true;
            }
            if (OverlayActionButton.handleClick(row.connButton, ve.x(), ve.y(), 0)) {
               return true;
            }
            if (ve.x() >= this.leftInnerX() && ve.x() < this.leftInnerX() + this.leftInnerW() && ve.y() >= row.y && ve.y() < row.y + rowH) {
               this.focusedBotId = row.bot.id;
               if (!this.selectedBots.remove(row.bot.id)) {
                  this.selectedBots.add(row.bot.id);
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
      if (vy >= this.bodyTop() && vy < this.bodyTop() + this.bodyH() && vx >= this.panelX() && vx < this.panelX() + this.panelWidth()) {
         if (vx < this.rightCardX()) {
            int pitch = Math.max(20, this.controlHeight() + 4) + 2;
            int max = Math.max(0, this.bots.size() * pitch - (this.rosterBottom() - this.rosterTop()));
            this.rosterScroll = Math.max(0, Math.min(max, this.rosterScroll - (int)Math.signum(sy) * pitch));
            this.rebuildLayout();
            return true;
         }
         int maxChat = Math.max(0, this.visibleChatLines().size() - 5);
         this.chatScroll = Math.max(0, Math.min(maxChat, this.chatScroll + (int)Math.signum(sy) * 3));
         return true;
      }
      return super.mouseScrolled(vx, vy, sx, sy);
   }

   private List<ChatLine> visibleChatLines() {
      if (!this.filterChatToSelected || (this.selectedBots.isEmpty() && this.focusedBotId.isEmpty())) {
         return this.chatLines;
      }
      List<ChatLine> out = new ArrayList<>();
      for (ChatLine cl : this.chatLines) {
         boolean match = false;
         for (String b : cl.bots) {
            if (this.selectedBots.contains(b) || b.equals(this.focusedBotId)) {
               match = true;
               break;
            }
         }
         if (match) {
            out.add(cl);
         }
      }
      return out;
   }

   // ---- Geometry ----

   private int panelWidth() {
      return Math.min(MAX_PANEL_WIDTH, Math.max(320, this.virtualWidth() - 16));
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

   private int launchRowY() {
      return this.topRowY() + this.controlHeight() + 4;
   }

   private int headerH() {
      return this.controlHeight() * 2 + 14;
   }

   private int bodyTop() {
      return this.panelY() + this.headerH() + 5;
   }

   private int bodyH() {
      return Math.max(130, this.virtualHeight() - 8 - this.bodyTop());
   }

   private int leftCardX() {
      return this.panelX();
   }

   private int leftCardW() {
      return (this.panelWidth() - 5) * 45 / 100;
   }

   private int leftInnerX() {
      return this.leftCardX() + 5;
   }

   private int leftInnerW() {
      return this.leftCardW() - 10;
   }

   private int rosterTop() {
      return this.bodyTop() + 18;
   }

   private int rosterBottom() {
      return this.bodyTop() + this.bodyH() - 5;
   }

   private int rightCardX() {
      return this.leftCardX() + this.leftCardW() + 5;
   }

   private int rightCardW() {
      return this.panelX() + this.panelWidth() - this.rightCardX();
   }

   private int rightInnerX() {
      return this.rightCardX() + 5;
   }

   private int rightInnerW() {
      return this.rightCardW() - 10;
   }

   private int chatTop() {
      return this.bodyTop() + this.controlHeight() * 2 + 11;
   }

   private int chatBottom() {
      return this.bodyTop() + this.bodyH() - this.controlHeight() - 8;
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

   private static void mergeChatLine(List<ChatLine> list, ChatLine incoming) {
      for (int i = list.size() - 1; i >= Math.max(0, list.size() - 12); i--) {
         if (list.get(i).seq == incoming.seq) {
            list.set(i, incoming);
            return;
         }
      }
      list.add(incoming);
   }

   private static List<BotEntry> parseBots(JsonObject res) {
      List<BotEntry> out = new ArrayList<>();
      if (res == null || !res.has("bots") || !res.get("bots").isJsonArray()) {
         return out;
      }
      for (JsonElement el : res.getAsJsonArray("bots")) {
         if (!el.isJsonObject()) {
            continue;
         }
         JsonObject o = el.getAsJsonObject();
         out.add(new BotEntry(
            str(o, "id"),
            str(o, "uuid"),
            str(o, "username"),
            str(o, "source"),
            str(o, "account_id"),
            str(o, "server"),
            str(o, "route_id"),
            str(o, "egress"),
            str(o, "status"),
            bool(o, "connected", false),
            bool(o, "joining", false),
            str(o, "last_error")
         ));
      }
      return out;
   }

   private static List<ProfileRef> parseProfiles(JsonObject res) {
      List<ProfileRef> out = new ArrayList<>();
      if (res == null || !res.has("profiles") || !res.get("profiles").isJsonArray()) {
         return out;
      }
      for (JsonElement el : res.getAsJsonArray("profiles")) {
         if (!el.isJsonObject()) {
            continue;
         }
         JsonObject o = el.getAsJsonObject();
         out.add(new ProfileRef(str(o, "id"), str(o, "name"), str(o, "server")));
      }
      return out;
   }

   private static List<ChatLine> parseChatList(JsonObject res) {
      List<ChatLine> out = new ArrayList<>();
      if (res == null || !res.has("entries") || !res.get("entries").isJsonArray()) {
         return out;
      }
      for (JsonElement el : res.getAsJsonArray("entries")) {
         if (el.isJsonObject()) {
            out.add(parseChatLine(el.getAsJsonObject()));
         }
      }
      return out;
   }

   private static ChatLine parseChatLine(JsonObject o) {
      List<String> b = new ArrayList<>();
      if (o != null && o.has("bots") && o.get("bots").isJsonArray()) {
         for (JsonElement el : o.getAsJsonArray("bots")) {
            if (el != null && el.isJsonPrimitive()) {
               b.add(el.getAsString());
            }
         }
      }
      return new ChatLine(
         numLong(o, "seq", 0L),
         numLong(o, "ts_ms", System.currentTimeMillis()),
         str(o, "line"),
         bool(o, "system", false),
         b,
         numInt(o, "count", 1)
      );
   }

   private static String str(JsonObject o, String key) {
      if (o == null || !o.has(key)) {
         return "";
      }
      JsonElement el = o.get(key);
      return el != null && el.isJsonPrimitive() ? el.getAsString() : "";
   }

   private static boolean bool(JsonObject o, String key, boolean def) {
      if (o == null || !o.has(key)) {
         return def;
      }
      JsonElement el = o.get(key);
      return el != null && el.isJsonPrimitive() ? el.getAsBoolean() : def;
   }

   private static int numInt(JsonObject o, String key, int def) {
      if (o == null || !o.has(key)) {
         return def;
      }
      JsonElement el = o.get(key);
      return el != null && el.isJsonPrimitive() ? el.getAsInt() : def;
   }

   private static long numLong(JsonObject o, String key, long def) {
      if (o == null || !o.has(key)) {
         return def;
      }
      JsonElement el = o.get(key);
      return el != null && el.isJsonPrimitive() ? el.getAsLong() : def;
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

   private record BotEntry(
      String id,
      String uuid,
      String username,
      String source,
      String accountId,
      String server,
      String routeId,
      String egress,
      String status,
      boolean connected,
      boolean joining,
      String lastError
   ) {
   }

   private record BotRow(BotEntry bot, int y, OverlayActionButton switchButton, OverlayActionButton povButton, OverlayActionButton guiButton, OverlayActionButton connButton) {
   }

   private record ProfileRef(String id, String name, String server) {
   }

   private record ChatLine(long seq, long tsMs, String line, boolean system, List<String> bots, int count) {
   }
}
