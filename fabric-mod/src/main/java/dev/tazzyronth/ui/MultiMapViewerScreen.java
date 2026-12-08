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
import dev.tazzyronth.ipc.MultiIpcEvent;
import dev.tazzyronth.ui.toolkit.window.ThemePaletteManager;
import dev.tazzyronth.ui.toolkit.core.UiVirtualScale;
import com.google.gson.JsonElement;
import com.google.gson.JsonObject;
import com.mojang.blaze3d.platform.NativeImage;
import java.util.ArrayList;
import java.util.HashSet;
import java.util.List;
import java.util.Set;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicLong;
import java.util.function.Consumer;
import net.minecraft.client.gui.GuiGraphicsExtractor;
import net.minecraft.client.gui.components.EditBox;
import net.minecraft.client.gui.screens.Screen;
import net.minecraft.client.input.KeyEvent;
import net.minecraft.client.input.MouseButtonEvent;
import net.minecraft.client.renderer.RenderPipelines;
import net.minecraft.client.renderer.texture.DynamicTexture;
import net.minecraft.network.chat.Component;
import net.minecraft.resources.Identifier;
import net.minecraft.util.Util;

/**
 * Human-in-the-loop Bot Map &amp; Verification Prompt Viewer.
 *
 * <p>Displays live 128x128 {@code ClientboundMapItemData} frames and raw server verification chat prompts
 * captured from headless bots so the human operator can inspect them directly and optionally type or send
 * a manual reply. Performs zero automated challenge solving or bypassing.
 */
public class MultiMapViewerScreen extends MultiScaledScreen {
   private static final UiPanelRenderer THEME = new UiPanelRenderer();
   private static final int MAX_PANEL_WIDTH = 560;
   private static int texSerial;

   private final Screen parent;
   private final List<OverlayActionButton> buttons = new ArrayList<>();
   private final Consumer<MultiIpcEvent> eventListener = this::onEvent;

   private String activeWorker;
   private Integer activeMapId;
   private final List<MapRef> availableMaps = new ArrayList<>();
   private final List<ClickableBtn> promptOptions = new ArrayList<>();
   private String promptLine = "";
   private String mapInfo = "No map frame received yet.";

   private DynamicTexture mapTexture;
   private Identifier mapTextureId;
   private boolean hasMapPixels;

   private EditBox manualReplyField;
   private volatile boolean busy;
   private volatile boolean closed;
   private final AtomicLong refreshGen = new AtomicLong(0L);
   private final AtomicBoolean refreshInFlight = new AtomicBoolean(false);
   private final AtomicBoolean refreshPending = new AtomicBoolean(false);
   private volatile String status = "Loading bot maps & prompts...";
   private volatile int statusColor = GuiColorPalette.close;

   public MultiMapViewerScreen(Screen parent, String initialWorker) {
      super(Component.literal("Bot Map & Prompt Viewer"));
      this.parent = parent;
      this.activeWorker = initialWorker == null ? "" : initialWorker;
   }

   @Override
   protected void init() {
      this.closed = false;
      MultiDaemonManager.getInstance().addEventListener(this.eventListener);
      String prevReply = this.manualReplyField != null ? this.manualReplyField.getValue() : "";
      this.manualReplyField = new MsdfEditBox(this.font, 0, 0, 120, this.controlHeight(), Component.literal("Manual chat or /command for this bot"));
      this.manualReplyField.setHint(Component.literal("Manual reply to send as this bot..."));
      this.manualReplyField.setMaxLength(256);
      this.manualReplyField.setValue(prevReply);
      this.addRenderableWidget(this.manualReplyField);
      this.rebuildLayout();
      this.refreshListAsync();
   }

   @Override
   public void removed() {
      this.closed = true;
      MultiDaemonManager.getInstance().removeEventListener(this.eventListener);
      this.releaseTexture();
      super.removed();
   }

   @Override
   public void onClose() {
      this.minecraft.gui.setScreen(this.parent);
   }

   private void onEvent(MultiIpcEvent ev) {
      if (ev == null || this.minecraft == null || this.closed) {
         return;
      }
      if ("map_frame".equals(ev.topic()) || "verification_prompt".equals(ev.topic())) {
         this.minecraft.execute(this::refreshListAsync);
      }
   }

   private void refreshListAsync() {
      if (this.closed) {
         return;
      }
      if (!this.refreshInFlight.compareAndSet(false, true)) {
         this.refreshPending.set(true);
         return;
      }
      final long gen = this.refreshGen.incrementAndGet();
      // Snapshot selection on the client thread before hopping to Util.ioPool().
      final String requestedWorker = this.activeWorker == null ? "" : this.activeWorker;
      final Integer requestedMapId = this.activeMapId;
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            JsonObject list = mgr.multiMapList();
            List<MapRef> refs = new ArrayList<>();
            Set<String> seenWorkers = new HashSet<>();
            if (list.has("maps") && list.get("maps").isJsonArray()) {
               for (JsonElement el : list.getAsJsonArray("maps")) {
                  if (el.isJsonObject()) {
                     JsonObject o = el.getAsJsonObject();
                     String w = str(o, "worker");
                     int mid = o.has("map_id") && o.get("map_id").isJsonPrimitive() ? o.get("map_id").getAsInt() : 0;
                     refs.add(new MapRef(w, mid));
                     seenWorkers.add(w);
                  }
               }
            }
            // Always append prompt-only workers even when other bots have active maps.
            if (list.has("verification_prompts") && list.get("verification_prompts").isJsonArray()) {
               for (JsonElement el : list.getAsJsonArray("verification_prompts")) {
                  if (el.isJsonObject()) {
                     String w = str(el.getAsJsonObject(), "worker");
                     if (!w.isEmpty() && seenWorkers.add(w)) {
                        refs.add(new MapRef(w, null));
                     }
                  }
               }
            }
            String pickWorker = requestedWorker;
            Integer pickMap = requestedMapId;
            if (pickWorker.isEmpty() && !refs.isEmpty()) {
               pickWorker = refs.getFirst().worker;
               pickMap = refs.getFirst().mapId;
            }
            JsonObject detail = !pickWorker.isEmpty() ? mgr.multiMapGet(pickWorker, pickMap) : null;
            final String fWorker = pickWorker;
            final Integer fMap = pickMap;
            final JsonObject fDetail = detail;
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed || this.refreshGen.get() != gen) {
                     return;
                  }
                  this.availableMaps.clear();
                  this.availableMaps.addAll(refs);
                  this.activeWorker = fWorker;
                  this.activeMapId = fMap;
                  this.applyDetail(fDetail);
                  this.rebuildLayout();
               });
            }
         } catch (Throwable t) {
            String err = t.getMessage() != null ? t.getMessage() : t.toString();
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed || this.refreshGen.get() != gen) {
                     return;
                  }
                  this.status = err;
                  this.statusColor = GuiColorPalette.poll;
               });
            }
         } finally {
            this.refreshInFlight.set(false);
            if (this.refreshPending.compareAndSet(true, false) && !this.closed && this.minecraft != null) {
               this.minecraft.execute(this::refreshListAsync);
            }
         }
      }, Util.ioPool());
   }

   private void applyDetail(JsonObject detail) {
      if (this.closed) {
         return;
      }
      this.promptOptions.clear();
      this.promptLine = "";
      if (detail == null) {
         this.hasMapPixels = false;
         this.mapInfo = "No bot maps or verification prompts captured.";
         this.status = "Idle (maps appear automatically when a bot receives one)";
         this.statusColor = GuiColorPalette.close;
         return;
      }
      if (detail.has("map") && detail.get("map").isJsonObject()) {
         JsonObject m = detail.getAsJsonObject("map");
         int id = m.has("map_id") && m.get("map_id").isJsonPrimitive() ? m.get("map_id").getAsInt() : 0;
         int scale = m.has("scale") && m.get("scale").isJsonPrimitive() ? m.get("scale").getAsInt() : 0;
         String b64 = str(m, "colors_b64");
         int[] argb = MapColorPalette.decodeBase64ToArgb(b64);
         this.uploadMapPixels(argb);
         this.hasMapPixels = true;
         this.mapInfo = "Bot: " + this.activeWorker + " | Map #" + id + " | Scale " + scale;
      } else {
         this.hasMapPixels = false;
         this.mapInfo = "Bot: " + this.activeWorker + " (no map image)";
      }

      if (detail.has("verification_prompt") && detail.get("verification_prompt").isJsonObject()) {
         JsonObject vp = detail.getAsJsonObject("verification_prompt");
         this.promptLine = str(vp, "line");
         if (vp.has("clickable_options") && vp.get("clickable_options").isJsonArray()) {
            for (JsonElement el : vp.getAsJsonArray("clickable_options")) {
               if (el.isJsonObject()) {
                  JsonObject o = el.getAsJsonObject();
                  this.promptOptions.add(new ClickableBtn(str(o, "label"), str(o, "action"), str(o, "value")));
               }
            }
         }
      }
      this.status = "Viewing live feed for " + this.activeWorker + " (manual human control)";
      this.statusColor = GuiColorPalette.open;
   }

   private void uploadMapPixels(int[] argb) {
      if (this.closed || this.minecraft == null) {
         return;
      }
      if (this.mapTexture == null) {
         NativeImage img = new NativeImage(MapColorPalette.MAP_SIZE, MapColorPalette.MAP_SIZE, true);
         this.mapTexture = new DynamicTexture(() -> "Tazzyronth map viewer", img);
         this.mapTextureId = Identifier.fromNamespaceAndPath("tazzyronth", "dynamic/multi/map_" + ++texSerial);
         this.minecraft.getTextureManager().register(this.mapTextureId, this.mapTexture);
      }
      NativeImage img = this.mapTexture.getPixels();
      if (img != null) {
         for (int y = 0; y < MapColorPalette.MAP_SIZE; y++) {
            for (int x = 0; x < MapColorPalette.MAP_SIZE; x++) {
               img.setPixel(x, y, argb[y * MapColorPalette.MAP_SIZE + x]);
            }
         }
         this.mapTexture.upload();
      }
   }

   private void releaseTexture() {
      if (this.mapTextureId != null) {
         try {
            this.minecraft.getTextureManager().release(this.mapTextureId);
         } catch (Throwable ignored) {
         }
      }
      this.mapTexture = null;
      this.mapTextureId = null;
   }

   private void sendManualReply(String text) {
      if (this.busy) {
         return;
      }
      String trimmed = text == null ? "" : text.trim();
      final String worker = this.activeWorker;
      if (trimmed.isEmpty() || worker == null || worker.isEmpty()) {
         return;
      }
      this.busy = true;
      this.status = "Sending manual reply to " + worker + "...";
      this.statusColor = -7429889;
      this.rebuildLayout();
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            mgr.multiBroadcast(trimmed, List.of(worker), 0);
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.busy = false;
                  this.manualReplyField.setValue("");
                  this.status = "Sent manual reply to " + worker;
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

   private void clearCurrent() {
      final String target = this.activeWorker == null || this.activeWorker.isEmpty() ? null : this.activeWorker;
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            mgr.multiMapClear(target);
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.activeWorker = "";
                  this.activeMapId = null;
                  this.refreshListAsync();
               });
            }
         } catch (Throwable t) {
            String err = t.getMessage() != null ? t.getMessage() : t.toString();
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (!this.closed) {
                     this.status = err;
                     this.statusColor = GuiColorPalette.poll;
                  }
               });
            }
         }
      }, Util.ioPool());
   }

   private void rebuildLayout() {
      this.buttons.clear();
      if (this.manualReplyField == null) {
         return;
      }
      int ctl = this.controlHeight();
      int gap = 4;
      int px = this.panelX();
      int py = this.panelY();
      int pw = this.panelWidth();
      int ph = this.panelHeight();
      int ix = px + 8;
      int iw = pw - 16;

      this.buttons.add(OverlayActionButton.create(ix, py + 6, this.buttonWidth("Back"), ctl, Component.literal("Back"), b -> this.onClose()).setTone(OverlayActionButton.ButtonTone.SECONDARY));
      int refW = this.buttonWidth("Refresh");
      int clrW = this.buttonWidth("Clear");
      this.buttons.add(OverlayActionButton.create(ix + iw - refW, py + 6, refW, ctl, Component.literal("Refresh"), b -> this.refreshListAsync()).setTone(OverlayActionButton.ButtonTone.SECONDARY));
      this.buttons.add(OverlayActionButton.create(ix + iw - refW - gap - clrW, py + 6, clrW, ctl, Component.literal("Clear"), b -> this.clearCurrent()).setTone(OverlayActionButton.ButtonTone.DANGER));

      // Bot selector tabs if multiple maps exist
      int tabY = py + ctl + 24;
      int tx = ix;
      for (int i = 0; i < Math.min(6, this.availableMaps.size()); i++) {
         MapRef ref = this.availableMaps.get(i);
         String lbl = ref.worker + (ref.mapId != null ? " #" + ref.mapId : "");
         int bw = this.buttonWidth(lbl);
         if (tx + bw > ix + iw) {
            break;
         }
         boolean sel = ref.worker.equals(this.activeWorker) && (ref.mapId == null || ref.mapId.equals(this.activeMapId));
         this.buttons.add(OverlayActionButton.create(tx, tabY, bw, ctl, Component.literal(lbl), b -> {
            this.activeWorker = ref.worker;
            this.activeMapId = ref.mapId;
            this.refreshListAsync();
         }).setTone(sel ? OverlayActionButton.ButtonTone.PRIMARY : OverlayActionButton.ButtonTone.SECONDARY));
         tx += bw + 3;
      }

      // Clickable prompt option buttons (manual human click only)
      int rightX = ix + this.mapDisplaySize() + 12;
      int rightW = Math.max(100, ix + iw - rightX);
      int optY = tabY + ctl + 46;
      for (int i = 0; i < Math.min(6, this.promptOptions.size()); i++) {
         ClickableBtn opt = this.promptOptions.get(i);
         String lbl = opt.label.length() > 24 ? opt.label.substring(0, 24) : opt.label;
         this.buttons.add(OverlayActionButton.create(rightX, optY, rightW, ctl, Component.literal(lbl), b -> {
            if ("suggest_command".equals(opt.action)) {
               this.manualReplyField.setValue(opt.value);
            } else {
               this.sendManualReply(opt.value);
            }
         }).setTone(OverlayActionButton.ButtonTone.SECONDARY));
         optY += ctl + 3;
      }

      // Bottom manual reply bar
      int sendW = this.buttonWidth("Send Manual");
      int botY = py + ph - ctl - 8;
      this.manualReplyField.setX(ix);
      this.manualReplyField.setY(botY);
      this.manualReplyField.setSize(iw - sendW - gap, ctl);
      OverlayActionButton sendBtn = OverlayActionButton.create(ix + iw - sendW, botY, sendW, ctl, Component.literal("Send Manual"), b -> this.sendManualReply(this.manualReplyField.getValue())).setTone(OverlayActionButton.ButtonTone.PRIMARY);
      sendBtn.active = !this.busy && !this.activeWorker.isEmpty();
      this.buttons.add(sendBtn);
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
         int ph = this.panelHeight();
         int ctl = this.controlHeight();
         int ix = px + 8;

         UiPrimitives.init(g, UiRect.init(0, 0, this.virtualWidth(), this.virtualHeight()), GuiColorPalette.init);
         this.drawCard(g, px, py, pw, ph, GuiColorPalette.read);

         this.drawText(g, "Bot Map & Prompt Viewer (Manual)", px + 60, py + 10, GuiColorPalette.flush, pw - 180);
         this.drawText(g, this.status, ix, py + ctl + 12, this.statusColor, pw - 16);

         int mapSize = this.mapDisplaySize();
         int mapX = ix;
         int mapY = py + ctl * 2 + 32;
         UiPrimitives.load(g, UiRect.init(mapX - 2, mapY - 2, mapSize + 4, mapSize + 4), 3, 0xFF0E1015);
         if (this.hasMapPixels && this.mapTextureId != null) {
            g.blit(
               RenderPipelines.GUI_TEXTURED,
               this.mapTextureId,
               mapX,
               mapY,
               0.0F,
               0.0F,
               mapSize,
               mapSize,
               MapColorPalette.MAP_SIZE,
               MapColorPalette.MAP_SIZE,
               MapColorPalette.MAP_SIZE,
               MapColorPalette.MAP_SIZE
            );
         } else {
            this.drawText(g, "No 128x128 map frame", mapX + 12, mapY + mapSize / 2 - 4, -9208941, mapSize - 24);
         }

         int rightX = mapX + mapSize + 12;
         int rightW = Math.max(80, px + pw - 8 - rightX);
         this.drawText(g, this.mapInfo, rightX, mapY, -7429889, rightW);
         if (!this.promptLine.isEmpty()) {
            this.drawText(g, "Captured Prompt:", rightX, mapY + 14, -16711, rightW);
            this.drawText(g, this.promptLine, rightX, mapY + 25, GuiColorPalette.flush, rightW);
         } else {
            this.drawText(g, "No verification prompt text captured.", rightX, mapY + 14, -9208941, rightW);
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
      int key = Compat263.keyEventGlfwKey(event);
      if (key == 256) {
         this.onClose();
         return true;
      }
      if ((key == 257 || key == 335) && this.manualReplyField != null && this.manualReplyField.isFocused()) {
         this.sendManualReply(this.manualReplyField.getValue());
         return true;
      }
      return super.keyPressed(event);
   }

   private int controlHeight() {
      return UiDensityMetrics.scaledHeight(16);
   }

   private int mapDisplaySize() {
      return Math.min(160, Math.max(96, this.panelHeight() - this.controlHeight() * 3 - 54));
   }

   private int panelWidth() {
      return Math.min(MAX_PANEL_WIDTH, Math.max(340, this.virtualWidth() - 16));
   }

   private int panelHeight() {
      return Math.min(280, Math.max(210, this.virtualHeight() - 16));
   }

   private int panelX() {
      return (this.virtualWidth() - this.panelWidth()) / 2;
   }

   private int panelY() {
      return Math.max(8, (this.virtualHeight() - this.panelHeight()) / 2);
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

   private record MapRef(String worker, Integer mapId) {
   }

   private record ClickableBtn(String label, String action, String value) {
   }
}
