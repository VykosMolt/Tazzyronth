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
 * Live modal for answering {@code login_prompt} events (missing/wrong AuthMe or LoginSecurity passwords)
 * with optional encrypted persistence to the account vault or active profile.
 */
public class MultiLoginPromptScreen extends MultiScaledScreen {
   private static final UiPanelRenderer THEME = new UiPanelRenderer();
   private static final int MAX_PANEL_WIDTH = 460;

   private final Screen parent;
   private final String initialWorker;
   private final List<OverlayActionButton> buttons = new ArrayList<>();
   private final List<PromptItem> prompts = new ArrayList<>();

   private int selectedIdx;
   private boolean saveToAccount = true;
   private boolean saveToProfile;
   private EditBox workerField;
   private MsdfEditBox passwordField;

   private volatile boolean closed;
   private boolean loadedOnce;
   private volatile boolean busy;
   private volatile String status = "Loading pending login prompts...";
   private volatile int statusColor = GuiColorPalette.close;

   public MultiLoginPromptScreen(Screen parent, String initialWorker) {
      super(Component.literal("Bot Login Prompt"));
      this.parent = parent;
      this.initialWorker = initialWorker == null ? "" : initialWorker;
   }

   @Override
   protected void init() {
      this.closed = false;
      String prevWorker = this.workerField != null ? this.workerField.getValue() : null;
      String prevPw = this.passwordField != null ? this.passwordField.getValue() : null;

      this.workerField = this.createField("Bot ID");
      this.passwordField = this.createField("Enter AuthMe / server password (masked)");
      this.passwordField.setMasked(true);
      if (prevWorker != null) {
         this.workerField.setValue(prevWorker);
      } else if (!this.initialWorker.isEmpty()) {
         this.workerField.setValue(this.initialWorker);
      }
      if (prevPw != null) {
         this.passwordField.setValue(prevPw);
      }
      this.rebuildLayout();
      if (!this.loadedOnce) {
         this.loadedOnce = true;
         this.refreshAsync(false);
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
      b.setMaxLength(128);
      this.addRenderableWidget(b);
      return b;
   }

   private void refreshAsync(boolean preserveStatus) {
      this.busy = true;
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            JsonObject res = mgr.multiLoginPrompts();
            List<PromptItem> list = new ArrayList<>();
            if (res != null && res.has("prompts") && res.get("prompts").isJsonArray()) {
               for (JsonElement el : res.getAsJsonArray("prompts")) {
                  if (el.isJsonObject()) {
                     JsonObject o = el.getAsJsonObject();
                     list.add(new PromptItem(str(o, "worker"), str(o, "username"), str(o, "kind"), str(o, "prompt_line")));
                  }
               }
            }
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.busy = false;
                  this.prompts.clear();
                  this.prompts.addAll(list);
                  if (this.selectedIdx >= this.prompts.size()) {
                     this.selectedIdx = 0;
                  }
                  if (!this.prompts.isEmpty()) {
                     this.workerField.setValue(this.prompts.get(this.selectedIdx).worker);
                     if (!preserveStatus) {
                        this.status = this.prompts.size() + " bot(s) awaiting password";
                        this.statusColor = -16711;
                     }
                  } else if (!preserveStatus) {
                     this.status = "No pending login prompts (you can still send manually)";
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

   private void submit(String mode) {
      String worker = this.workerField.getValue().trim();
      String pw = this.passwordField.getValue().trim();
      if (worker.isEmpty() || pw.isEmpty()) {
         this.status = "Enter both bot ID and password";
         this.statusColor = GuiColorPalette.poll;
         return;
      }
      this.busy = true;
      this.status = "Sending /" + mode + " to " + worker + "...";
      this.statusColor = -7429889;
      CompletableFuture.runAsync(() -> {
         try {
            MultiDaemonManager mgr = MultiDaemonManager.getInstance();
            mgr.ensureConnected();
            JsonObject res = mgr.multiSubmitLoginPassword(worker, pw, mode, this.saveToAccount, this.saveToProfile);
            boolean sent = res != null && res.has("sent") && res.get("sent").isJsonPrimitive() && res.get("sent").getAsBoolean();
            if (this.minecraft != null) {
               this.minecraft.execute(() -> {
                  if (this.closed) {
                     return;
                  }
                  this.busy = false;
                  this.passwordField.setValue("");
                  this.status = sent ? "Sent /" + mode + " to " + worker : "Saved password (bot currently offline)";
                  this.statusColor = sent ? GuiColorPalette.open : GuiColorPalette.close;
                  this.toast(this.status, this.statusColor);
                  this.refreshAsync(true);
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
      if (this.workerField == null) {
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
      int refW = this.buttonWidth("Refresh");
      this.buttons.add(OverlayActionButton.create(ix + iw - refW, py + 6, refW, ctl, Component.literal("Refresh"), b -> this.refreshAsync(false)).setTone(OverlayActionButton.ButtonTone.SECONDARY));

      int y = py + ctl + 28;
      if (this.prompts.size() > 1) {
         int prevW = this.buttonWidth("< Prev");
         int nextW = this.buttonWidth("Next >");
         this.buttons.add(OverlayActionButton.create(ix, y, prevW, ctl, Component.literal("< Prev"), b -> {
            this.selectedIdx = (this.selectedIdx - 1 + this.prompts.size()) % this.prompts.size();
            this.workerField.setValue(this.prompts.get(this.selectedIdx).worker);
            this.rebuildLayout();
         }).setTone(OverlayActionButton.ButtonTone.SECONDARY));
         this.buttons.add(OverlayActionButton.create(ix + iw - nextW, y, nextW, ctl, Component.literal("Next >"), b -> {
            this.selectedIdx = (this.selectedIdx + 1) % this.prompts.size();
            this.workerField.setValue(this.prompts.get(this.selectedIdx).worker);
            this.rebuildLayout();
         }).setTone(OverlayActionButton.ButtonTone.SECONDARY));
         y += ctl + gap;
      }

      y += 24;
      this.workerField.setX(ix);
      this.workerField.setY(y);
      this.workerField.setSize(iw, ctl);
      y += ctl + gap;

      this.passwordField.setX(ix);
      this.passwordField.setY(y);
      this.passwordField.setSize(iw, ctl);
      y += ctl + gap;

      int half = (iw - gap) / 2;
      this.buttons.add(OverlayActionButton.create(ix, y, half, ctl, Component.literal("Save Account: " + (this.saveToAccount ? "YES" : "NO")), b -> {
         this.saveToAccount = !this.saveToAccount;
         this.rebuildLayout();
      }).setTone(this.saveToAccount ? OverlayActionButton.ButtonTone.SUCCESS : OverlayActionButton.ButtonTone.SECONDARY));
      this.buttons.add(OverlayActionButton.create(ix + half + gap, y, iw - half - gap, ctl, Component.literal("Save Profile: " + (this.saveToProfile ? "YES" : "NO")), b -> {
         this.saveToProfile = !this.saveToProfile;
         this.rebuildLayout();
      }).setTone(this.saveToProfile ? OverlayActionButton.ButtonTone.SUCCESS : OverlayActionButton.ButtonTone.SECONDARY));
      y += ctl + gap + 4;

      OverlayActionButton loginBtn = OverlayActionButton.create(ix, y, half, ctl, Component.literal("Send /login"), b -> this.submit("login")).setTone(OverlayActionButton.ButtonTone.PRIMARY);
      loginBtn.active = !this.busy;
      this.buttons.add(loginBtn);
      OverlayActionButton regBtn = OverlayActionButton.create(ix + half + gap, y, iw - half - gap, ctl, Component.literal("Send /register"), b -> this.submit("register")).setTone(OverlayActionButton.ButtonTone.SUCCESS);
      regBtn.active = !this.busy;
      this.buttons.add(regBtn);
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
         int ph = 185;
         int ctl = this.controlHeight();

         UiPrimitives.init(g, UiRect.init(0, 0, this.virtualWidth(), this.virtualHeight()), GuiColorPalette.init);
         this.drawCard(g, px, py, pw, ph, GuiColorPalette.read);

         this.drawText(g, "Bot Login / Register Prompt", px + 60, py + 10, GuiColorPalette.flush, pw - 140);
         this.drawText(g, this.status, px + 8, py + ctl + 12, this.statusColor, pw - 16);

         int promptY = this.workerField != null ? this.workerField.getY() - 22 : py + 50;
         if (!this.prompts.isEmpty() && this.selectedIdx < this.prompts.size()) {
            PromptItem cur = this.prompts.get(this.selectedIdx);
            this.drawText(g, "[" + cur.kind.toUpperCase() + "] " + cur.username + " (" + cur.worker + ")", px + 8, promptY, -16711, pw - 16);
            this.drawText(g, cur.promptLine, px + 8, promptY + 10, GuiColorPalette.flush, pw - 16);
         } else {
            this.drawText(g, "Enter bot ID and password below to dispatch /login or /register.", px + 8, promptY + 5, -9208941, pw - 16);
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
      if ((key == 257 || key == 335) && this.passwordField != null && this.passwordField.isFocused()) {
         this.submit("login");
         return true;
      }
      return super.keyPressed(event);
   }

   private int controlHeight() {
      return UiDensityMetrics.scaledHeight(16);
   }

   private int panelWidth() {
      return Math.min(MAX_PANEL_WIDTH, Math.max(300, this.virtualWidth() - 16));
   }

   private int panelX() {
      return (this.virtualWidth() - this.panelWidth()) / 2;
   }

   private int panelY() {
      return Math.max(12, (this.virtualHeight() - 185) / 2);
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

   private record PromptItem(String worker, String username, String kind, String promptLine) {
   }
}
