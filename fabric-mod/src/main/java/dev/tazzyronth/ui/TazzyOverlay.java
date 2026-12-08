package dev.tazzyronth.ui;

import dev.tazzyronth.ui.toolkit.core.UiRect;
import dev.tazzyronth.ui.toolkit.core.UiPrimitives;
import dev.tazzyronth.ui.toolkit.core.UiContextFactory;
import dev.tazzyronth.ui.toolkit.core.UiPanelRenderer;
import dev.tazzyronth.ui.toolkit.core.UiTextStyleHelper;
import dev.tazzyronth.ui.toolkit.core.UiTextStyleRole;
import dev.tazzyronth.ui.toolkit.screens.GuiColorPalette;
import dev.tazzyronth.ui.toolkit.widgets.OverlayActionButton;
import dev.tazzyronth.ui.toolkit.widgets.WindowHeaderHelper;
import dev.tazzyronth.accounts.ActiveAccountRouteState;
import dev.tazzyronth.accounts.MinecraftAccountSwitcher;
import dev.tazzyronth.ipc.MultiDaemonManager;
import dev.tazzyronth.ui.toolkit.window.DraggableOverlayWindow;
import dev.tazzyronth.ui.toolkit.window.OverlayBounds;
import dev.tazzyronth.TazzyOverlayHost;
import dev.tazzyronth.TazzyToast;
import com.google.gson.JsonElement;
import com.google.gson.JsonObject;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.atomic.AtomicBoolean;
import net.minecraft.client.Minecraft;
import net.minecraft.client.gui.Font;
import net.minecraft.client.gui.GuiGraphicsExtractor;
import net.minecraft.network.chat.Component;
import net.minecraft.util.Util;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

/**
 * Draggable in-game Multi Fleet overlay window giving quick access to live bot counts,
 * per-bot Switch/Disconnect, Console, Accounts, and Stop All without leaving the game screen.
 */
public class TazzyOverlay extends DraggableOverlayWindow {
   private static final Logger LOGGER = LoggerFactory.getLogger("TazzyOverlay");
   private static final UiPanelRenderer THEME = new UiPanelRenderer();
   private static final int HEADER_H = 14;
   private static TazzyOverlay instance;

   private final List<OverlayActionButton> buttons = new ArrayList<>();
   private final AtomicBoolean pollInFlight = new AtomicBoolean();
   private List<CompactBot> bots = List.of();
   private long lastPollMs;
   private int lastBtnX = Integer.MIN_VALUE;
   private int lastBtnY = Integer.MIN_VALUE;
   private int lastBtnW = Integer.MIN_VALUE;
   private boolean lastPovBtnState = false;

   private TazzyOverlay() {
      super("tazzyronth", 220, 150);
      this.windowX = 180;
      this.windowY = 24;
      this.windowVisible = false;
      this.loadBounds();
   }

   public static synchronized TazzyOverlay getOrCreate() {
      if (instance == null) {
         instance = new TazzyOverlay();
         TazzyOverlayHost.getInstance().register(instance);
      }
      return instance;
   }

   @Override
   protected boolean supportsPinning() {
      return true;
   }

   @Override
   public int getMinWidth() {
      return 200;
   }

   @Override
   public int getMinHeight() {
      return 120;
   }

   @Override
   public void setVisible(boolean visible) {
      super.setVisible(visible);
      if (visible) {
         TazzyOverlayHost.getInstance().bringToFront(this);
         this.pollRosterAsync();
      }
   }

   @Override
   public OverlayBounds getBounds() {
      int h = this.windowCollapsed ? HEADER_H : this.windowHeight;
      return new OverlayBounds(this.windowX, this.windowY, this.windowWidth, h, this.windowVisible, this.windowCollapsed);
   }

   @Override
   public void setBounds(OverlayBounds bounds) {
      if (bounds != null) {
         OverlayBounds c = this.clampToScreen(this, bounds);
         this.windowX = c.x;
         this.windowY = c.y;
         this.windowWidth = Math.max(this.getMinWidth(), c.width);
         if (!c.collapsed) {
            this.windowHeight = Math.max(this.getMinHeight(), c.height);
         }
         this.windowVisible = c.visible;
         this.windowCollapsed = c.collapsed;
      }
   }

   @Override
   public boolean containsPoint(double mouseX, double mouseY) {
      if (!this.windowVisible) {
         return false;
      }
      OverlayBounds b = this.getBounds();
      return mouseX >= b.x && mouseX < b.x + b.width && mouseY >= b.y && mouseY < b.y + b.height;
   }

   @Override
   public boolean isOverHeader(double mouseX, double mouseY) {
      if (!this.windowVisible) {
         return false;
      }
      return mouseX >= this.windowX && mouseX < this.windowX + this.windowWidth && mouseY >= this.windowY && mouseY < this.windowY + HEADER_H;
   }

   @Override
   public void render(GuiGraphicsExtractor graphics, int mouseX, int mouseY, float delta) {
      if (!this.windowVisible) {
         return;
      }
      long now = System.currentTimeMillis();
      if (now - this.lastPollMs > 2500L) {
         this.lastPollMs = now;
         this.pollRosterAsync();
      }

      Minecraft mc = Minecraft.getInstance();
      Font font = mc.font;
      OverlayBounds b = this.getBounds();
      UiRect rect = UiRect.init(b.x, b.y, b.width, b.height);
      UiPrimitives.load(graphics, rect, 4, GuiColorPalette.load);
      UiRect header = WindowHeaderHelper.headerBounds(rect, HEADER_H);
      UiPrimitives.load(graphics, header, 4, GuiColorPalette.read);
      int online = MultiDaemonManager.getInstance().onlineBotCount();
      this.drawText(graphics, font, "Multi Fleet (" + online + ")", b.x + 6, b.y + 3, GuiColorPalette.flush, b.width - 42);
      this.renderPinButton(graphics, mouseX, mouseY, b);
      UiRect closeRect = WindowHeaderHelper.closeButton(rect, HEADER_H);
      this.drawText(graphics, font, "x", closeRect.read() + 2, closeRect.write() + 1, GuiColorPalette.close, 12);

      if (this.windowCollapsed) {
         return;
      }

      if (this.buttons.isEmpty() || b.x != this.lastBtnX || b.y != this.lastBtnY || b.width != this.lastBtnW
         || this.lastPovBtnState != dev.tazzyronth.pilot.MultiPilotController.isActive()) {
         this.rebuildButtons(b);
      }
      for (OverlayActionButton btn : this.buttons) {
         OverlayActionButton.render(graphics, font, btn, mouseX, mouseY);
      }

      String pin = ActiveAccountRouteState.getInstance().statusBanner();
      int y = b.y + HEADER_H + 22;
      if (!pin.isEmpty()) {
         this.drawText(graphics, font, pin, b.x + 6, y, GuiColorPalette.open, b.width - 12);
         y += 12;
      }

      int maxY = b.y + b.height - 6;
      if (this.bots.isEmpty()) {
         this.drawText(graphics, font, "No bots running. Click Console to launch.", b.x + 6, y, GuiColorPalette.close, b.width - 12);
      } else {
         for (CompactBot bot : this.bots) {
            if (y + 12 > maxY) {
               break;
            }
            int c = bot.connected ? GuiColorPalette.open : ("joining".equals(bot.status) ? -7429889 : GuiColorPalette.close);
            String line = bot.username + " [" + bot.status + "]" + (bot.egress.isEmpty() ? "" : " " + bot.egress);
            this.drawText(graphics, font, line, b.x + 6, y, c, b.width - 12);
            y += 12;
         }
      }
   }

   private void rebuildButtons(OverlayBounds b) {
      this.buttons.clear();
      this.lastBtnX = b.x;
      this.lastBtnY = b.y;
      this.lastBtnW = b.width;
      boolean povActive = dev.tazzyronth.pilot.MultiPilotController.isActive();
      this.lastPovBtnState = povActive;
      int bw = (b.width - 20) / 5;
      int by = b.y + HEADER_H + 4;
      this.buttons.add(OverlayActionButton.create(b.x + 4, by, bw, 14, Component.literal("Console"), btn -> {
         Minecraft mc = Minecraft.getInstance();
         if (mc != null && mc.gui != null) {
            MultiDisclaimerScreen.openOrGate(mc, mc.gui.screen());
         }
      }).setTone(OverlayActionButton.ButtonTone.PRIMARY));
      this.buttons.add(OverlayActionButton.create(b.x + 6 + bw, by, bw, 14, Component.literal("GUI"), btn -> {
         Minecraft mc = Minecraft.getInstance();
         if (mc != null && mc.gui != null) {
            List<String> onlineIds = new ArrayList<>();
            for (CompactBot bot : this.bots) {
               if (bot.connected) {
                  onlineIds.add(bot.id);
               }
            }
            if (onlineIds.isEmpty()) {
               TazzyToast.init("No online bots for Remote GUI", GuiColorPalette.write);
            } else {
               mc.gui.setScreen(new TazzyGuiScreen(mc.gui.screen(), onlineIds));
            }
         }
      }).setTone(OverlayActionButton.ButtonTone.SECONDARY));
      this.buttons.add(OverlayActionButton.create(b.x + 8 + bw * 2, by, bw, 14, Component.literal(povActive ? "Exit" : "POV"), btn -> {
         if (dev.tazzyronth.pilot.MultiPilotController.isActive()) {
            dev.tazzyronth.pilot.MultiPilotController.stopPov("POV ended.");
         } else {
            CompactBot candidate = null;
            for (CompactBot bot : this.bots) {
               if (bot.connected && dev.tazzyronth.pilot.MultiPilotController.canStartPov(bot.id, bot.uuid, bot.username)) {
                  candidate = bot;
                  break;
               }
            }
            if (candidate == null) {
               for (CompactBot bot : this.bots) {
                  if (bot.connected) {
                     candidate = bot;
                     break;
                  }
               }
            }
            if (candidate == null) {
               TazzyToast.init("No online bots for POV", GuiColorPalette.write);
            } else {
               dev.tazzyronth.pilot.MultiPilotController.startPovAsync(candidate.id);
            }
         }
      }).setTone(povActive ? OverlayActionButton.ButtonTone.SUCCESS : OverlayActionButton.ButtonTone.SECONDARY));
      this.buttons.add(OverlayActionButton.create(b.x + 10 + bw * 3, by, bw, 14, Component.literal("Alts"), btn -> {
         Minecraft mc = Minecraft.getInstance();
         if (mc != null && mc.gui != null) {
            mc.gui.setScreen(new AccountsScreen(mc.gui.screen()));
         }
      }).setTone(OverlayActionButton.ButtonTone.SECONDARY));
      this.buttons.add(OverlayActionButton.create(b.x + 12 + bw * 4, by, bw, 14, Component.literal("Stop"), btn ->
         CompletableFuture.runAsync(() -> {
            Minecraft mc = Minecraft.getInstance();
            try {
               MultiDaemonManager mgr = MultiDaemonManager.getInstance();
               if (mgr.isConnected()) {
                  mgr.multiStop(null);
                  mgr.multiRoster();
               }
               if (mc != null) {
                  mc.execute(() -> {
                     TazzyToast.init("Stopped Multi bots", GuiColorPalette.open);
                     this.pollRosterAsync();
                  });
               }
            } catch (Throwable t) {
               String err = t.getMessage() != null && !t.getMessage().isBlank() ? t.getMessage() : t.toString();
               LOGGER.warn("Failed to stop Multi bots from overlay: {}", err);
               if (mc != null) {
                  mc.execute(() -> TazzyToast.init("Stop failed: " + err, GuiColorPalette.poll));
               }
            }
         }, Util.ioPool())
      ).setTone(OverlayActionButton.ButtonTone.DANGER));
   }

   private void pollRosterAsync() {
      if (!this.pollInFlight.compareAndSet(false, true)) {
         return;
      }
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            if (!mgr.isConnected()) {
               return;
            }
            JsonObject res = mgr.multiRoster();
            List<CompactBot> parsed = new ArrayList<>();
            if (res != null && res.has("bots") && res.get("bots").isJsonArray()) {
               for (JsonElement el : res.getAsJsonArray("bots")) {
                  if (!el.isJsonObject()) {
                     continue;
                  }
                  JsonObject o = el.getAsJsonObject();
                  parsed.add(new CompactBot(
                     str(o, "id"),
                     str(o, "uuid"),
                     str(o, "username"),
                     str(o, "source"),
                     str(o, "account_id"),
                     str(o, "status"),
                     bool(o, "connected", false),
                     str(o, "egress")
                  ));
               }
            }
            Minecraft mc = Minecraft.getInstance();
            if (mc != null) {
               mc.execute(() -> this.bots = parsed);
            }
         } catch (Throwable t) {
            LOGGER.debug("Multi overlay roster poll failed: {}", t.getMessage() != null ? t.getMessage() : t.toString());
         } finally {
            this.pollInFlight.set(false);
         }
      }, Util.ioPool());
   }

   @Override
   public boolean mouseClicked(double mouseX, double mouseY, int button) {
      if (!this.windowVisible || button != 0) {
         return false;
      }
      OverlayBounds b = this.getBounds();
      if (this.isOverPinButton(mouseX, mouseY, b)) {
         this.togglePinned();
         return true;
      }
      UiRect rect = UiRect.init(b.x, b.y, b.width, b.height);
      if (WindowHeaderHelper.closeButton(rect, HEADER_H).init_Z((int)mouseX, (int)mouseY)) {
         this.setVisible(false);
         return true;
      }
      if (this.windowCollapsed) {
         return false;
      }
      for (OverlayActionButton btn : this.buttons) {
         if (OverlayActionButton.handleClick(btn, mouseX, mouseY, button)) {
            return true;
         }
      }
      // Clicking a bot line triggers quick switch/takeover only for vault-backed Multi bots
      String pin = ActiveAccountRouteState.getInstance().statusBanner();
      int y = b.y + HEADER_H + 22 + (pin.isEmpty() ? 0 : 12);
      if (mouseX >= b.x + 4 && mouseX < b.x + b.width - 4 && mouseY >= y && mouseY < b.y + b.height - 4) {
         int idx = ((int)mouseY - y) / 12;
         if (idx >= 0 && idx < this.bots.size()) {
            CompactBot target = this.bots.get(idx);
            if ("multi".equals(target.source) && !target.accountId.isEmpty()) {
               MinecraftAccountSwitcher.switchToAccountAsync(target.accountId).thenAccept(res -> {
                  Minecraft mc = Minecraft.getInstance();
                  if (mc != null) {
                     mc.execute(() -> TazzyToast.init(res.message(), res.ok() ? GuiColorPalette.open : GuiColorPalette.poll));
                  }
               });
               return true;
            }
         }
      }
      return this.containsPoint(mouseX, mouseY);
   }

   @Override
   public boolean mouseReleased(double mouseX, double mouseY, int button) {
      return false;
   }

   @Override
   public boolean mouseDragged(double mouseX, double mouseY, int button, double dx, double dy) {
      return false;
   }

   @Override
   public boolean mouseScrolled(double mouseX, double mouseY, double amount) {
      return this.containsPoint(mouseX, mouseY);
   }

   @Override
   public boolean keyPressed(int keyCode, int scanCode, int modifiers) {
      return false;
   }

   @Override
   public boolean charTyped(char chr, int modifiers) {
      return false;
   }

   private void drawText(GuiGraphicsExtractor g, Font font, String text, int x, int y, int color, int maxW) {
      UiContextFactory.init(g, font, -10000, -10000);
      UiTextStyleHelper.init(g, font, text == null ? "" : text, THEME.init_Identifier_l(UiTextStyleRole.read), color, x, y, Math.max(1, maxW), false);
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

   private record CompactBot(String id, String uuid, String username, String source, String accountId, String status, boolean connected, String egress) {
   }
}
