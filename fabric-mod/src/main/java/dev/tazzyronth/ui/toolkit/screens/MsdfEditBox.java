package dev.tazzyronth.ui.toolkit.screens;

import dev.tazzyronth.ui.toolkit.widgets.Utf16TextCursor;
import dev.tazzyronth.mixin.accessor.TazzyEditBoxAccessor;
import com.mojang.blaze3d.platform.cursor.CursorTypes;
import net.minecraft.client.Minecraft;
import net.minecraft.client.gui.Font;
import net.minecraft.client.gui.GuiGraphicsExtractor;
import net.minecraft.client.gui.components.EditBox;
import net.minecraft.client.input.MouseButtonEvent;
import net.minecraft.client.input.PreeditEvent;
import net.minecraft.network.chat.Component;
import net.minecraft.util.Util;
import org.jspecify.annotations.Nullable;

public class MsdfEditBox extends EditBox {
   private float caret;
   private boolean centered;
   private boolean load;
   private int cursor = -1;
   private String lastValue = "";
   private long blinkResetMs;
   private boolean masked;

   public MsdfEditBox(Font font, int width, int height, Component narration) {
      super(font, width, height, narration);
   }

   public MsdfEditBox(Font font, int x, int y, int width, int height, Component narration) {
      super(font, x, y, width, height, narration);
   }

   public MsdfEditBox(Font font, int x, int y, int width, int height, @Nullable EditBox oldBox, Component narration) {
      super(font, x, y, width, height, oldBox, narration);
   }

   public void setMasked(boolean masked) {
      this.masked = masked;
   }

   public boolean isMasked() {
      return this.masked;
   }

   private String displayValue() {
      String value = this.getValue();
      return this.masked && !value.isEmpty() ? "*".repeat(value.length()) : value;
   }

   @Override
   public void setCentered(boolean centered) {
      this.centered = centered;
      super.setCentered(centered);
   }

   @Override
   public boolean preeditUpdated(@Nullable PreeditEvent event) {
      this.load = event != null;
      return super.preeditUpdated(event);
   }

   private boolean canUseMsdf() {
      TazzyEditBoxAccessor acc = (TazzyEditBoxAccessor)this;
      String display = this.displayValue();
      if (this.masked) {
         // Masked fields always render pure ASCII '*' via MSDF so IME preedit or vanilla EditBox
         // fallback can never expose raw secret characters on screen.
         return true;
      }
      return !this.load
         && acc.tazzy$formatters().isEmpty()
         && (display.isEmpty() || dev.tazzyronth.ui.toolkit.sdf.MsdfTextRenderer.canRender(dev.tazzyronth.ui.toolkit.sdf.MsdfFontFace.BODY, display));
   }

   private float textWidth(String text) {
      return dev.tazzyronth.ui.toolkit.sdf.MsdfTextRenderer.measureWidthFloat(
         dev.tazzyronth.ui.toolkit.sdf.MsdfFontFace.BODY,
         text,
         dev.tazzyronth.ui.toolkit.sdf.MsdfTextRenderer.scaledFontSize(dev.tazzyronth.ui.toolkit.sdf.MsdfFontFace.BODY)
      );
   }

   private void updateScroll() {
      String display = this.displayValue();
      int cursor = Utf16TextCursor.clampIndex(display, this.getCursorPosition());
      float available = Math.max(1, this.getInnerWidth() - 1);
      float caret = this.textWidth(display.substring(0, cursor));
      float maxScroll = Math.max(0.0F, this.textWidth(display) - available);
      this.caret = Math.max(0.0F, Math.min(this.caret, maxScroll));
      if (caret < this.caret) {
         this.caret = caret;
      } else if (caret > this.caret + available) {
         this.caret = caret - available;
      }
   }

   private float textStartX() {
      float width = this.textWidth(this.displayValue());
      return this.centered && width < this.getInnerWidth() ? this.getX() + (this.getWidth() - width) / 2.0F : this.getX() + (this.isBordered() ? 4 : 0);
   }

   private int cursorIndexAt(double mouseX) {
      this.updateScroll();
      String display = this.displayValue();
      float target = (float)mouseX - this.textStartX() + this.caret;
      float previousWidth = 0.0F;
      int previous = 0;

      for (int next = Utf16TextCursor.next(display, 0); next > previous; next = Utf16TextCursor.next(display, previous)) {
         float nextWidth = this.textWidth(display.substring(0, next));
         if (target < (previousWidth + nextWidth) / 2.0F) {
            return previous;
         }

         previous = next;
         previousWidth = nextWidth;
      }

      return display.length();
   }

   @Override
   public void onClick(MouseButtonEvent event, boolean doubleClick) {
      if (!this.canUseMsdf()) {
         super.onClick(event, doubleClick);
      } else {
         int clicked = this.cursorIndexAt(event.x());
         if (doubleClick) {
            if (this.masked) {
               this.moveCursorTo(0, false);
               this.moveCursorTo(this.getValue().length(), true);
            } else {
               this.setCursorPosition(clicked);
               int start = this.getWordPosition(-1);
               int end = this.getWordPosition(1);
               this.moveCursorTo(start, false);
               this.moveCursorTo(end, true);
            }
         } else {
            this.moveCursorTo(clicked, event.hasShiftDown());
         }

         this.blinkResetMs = Util.getMillis();
      }
   }

   @Override
   protected void onDrag(MouseButtonEvent event, double dx, double dy) {
      if (!this.canUseMsdf()) {
         super.onDrag(event, dx, dy);
      } else {
         this.moveCursorTo(this.cursorIndexAt(event.x()), true);
         this.blinkResetMs = Util.getMillis();
      }
   }

   @Override
   public int getScreenX(int charIndex) {
      if (!this.canUseMsdf()) {
         return super.getScreenX(charIndex);
      }

      if (charIndex > this.getValue().length()) {
         return this.getX();
      }

      this.updateScroll();
      String display = this.displayValue();
      int end = Utf16TextCursor.clampIndex(display, charIndex);
      return Math.round(this.textStartX() - this.caret + this.textWidth(display.substring(0, end)));
   }

   @Override
   public void extractWidgetRenderState(GuiGraphicsExtractor graphics, int mouseX, int mouseY, float delta) {
      if (this.isVisible()) {
         TazzyEditBoxAccessor acc = (TazzyEditBoxAccessor)this;
         if (!this.canUseMsdf()) {
            super.extractWidgetRenderState(graphics, mouseX, mouseY, delta);
         } else {
            String value = this.getValue();
            String display = this.displayValue();
            this.updateScroll();
            dev.tazzyronth.ui.toolkit.core.UiRenderContext context = dev.tazzyronth.ui.toolkit.core.UiContextFactory.init(graphics, MsdfEditBox.FontSource.font(), mouseX, mouseY);
            dev.tazzyronth.ui.toolkit.UiColorScheme colors = context.init_TableIndex().colors();
            dev.tazzyronth.ui.toolkit.sdf.MsdfFontFace face = dev.tazzyronth.ui.toolkit.sdf.MsdfFontFace.BODY;
            float size = dev.tazzyronth.ui.toolkit.sdf.MsdfTextRenderer.scaledFontSize(face);
            if (this.isBordered()) {
               dev.tazzyronth.ui.toolkit.core.UiPrimitives.load(
                  graphics,
                  dev.tazzyronth.ui.toolkit.core.UiRect.init(this.getX(), this.getY(), this.getWidth(), this.getHeight()),
                  3,
                  this.isFocused() ? colors.inputSurfaceFocused : colors.inputSurface,
                  this.isActive() ? (this.isFocused() ? colors.accent : colors.borderControl) : colors.borderSubtle
               );
            }

            int cursor = Utf16TextCursor.clampIndex(display, acc.tazzy$cursorPos());
            int highlight = Utf16TextCursor.clampIndex(display, acc.tazzy$highlightPos());
            if (cursor != this.cursor || !value.equals(this.lastValue)) {
               this.cursor = cursor;
               this.lastValue = value;
               this.blinkResetMs = Util.getMillis();
            }

            int textColor = acc.tazzy$isEditable() ? colors.textPrimary : colors.textMuted;
            float drawX = this.textStartX() - this.caret;
            float textY = dev.tazzyronth.ui.toolkit.sdf.MsdfTextRenderer.centerVertically(face, this.getY(), this.getHeight(), size);
            float textTop = dev.tazzyronth.ui.toolkit.sdf.MsdfTextRenderer.alignToVanillaTop(face, textY, size);
            float cursorX = drawX + this.textWidth(display.substring(0, cursor));
            int padding = this.isBordered() ? 4 : 0;
            int clipLeft = this.getX() + padding;
            int clipRight = Math.max(clipLeft, this.getX() + this.getWidth() - padding);
            int selectionTop = this.getY() + Math.min(3, Math.max(0, this.getHeight() / 4));
            int selectionBottom = this.getY() + this.getHeight() - Math.min(3, Math.max(0, this.getHeight() / 4));
            graphics.enableScissor(clipLeft, this.getY(), clipRight, this.getY() + this.getHeight());

            try {
               if (this.isFocused() && highlight != cursor) {
                  float highlightX = drawX + this.textWidth(display.substring(0, highlight));
                  int left = Math.round(Math.min(cursorX, highlightX));
                  int right = Math.round(Math.max(cursorX, highlightX));
                  graphics.fill(left, selectionTop, Math.max(left + 1, right), selectionBottom, dev.tazzyronth.ui.toolkit.core.UiPrimitives.init(colors.accent, 0.35F));
               }

               dev.tazzyronth.ui.toolkit.sdf.MsdfTextRenderer.draw(graphics, face, display, drawX, textTop, size, textColor, false);
               if (value.isEmpty() && acc.tazzy$hint() != null && !this.isFocused()) {
                  graphics.text(MsdfEditBox.FontSource.font(), acc.tazzy$hint(), Math.round(this.textStartX()), Math.round(textY), colors.textMuted);
               }

               if (!this.masked && cursor == value.length() && value.length() < acc.tazzy$maxLength() && acc.tazzy$suggestion() != null) {
                  context.init_PoolEntry().draw(graphics, acc.tazzy$suggestion(), Math.round(cursorX), Math.round(textY), colors.textMuted);
               }

               long blinkStart = Math.max(this.blinkResetMs, acc.tazzy$focusedTime());
               if (this.isFocused() && (Util.getMillis() - blinkStart) / 500L % 2L == 0L) {
                  int caret = Math.max(clipLeft, Math.min(clipRight - 1, Math.round(cursorX)));
                  graphics.fill(caret, selectionTop, caret + 1, selectionBottom, textColor | 0xFF000000);
               }
            } finally {
               graphics.disableScissor();
            }

            if (this.isHovered()) {
               graphics.requestCursor(acc.tazzy$isEditable() ? CursorTypes.IBEAM : CursorTypes.NOT_ALLOWED);
            }
         }
      }
   }

   private static final class FontSource {
      private static Font font() {
         return Minecraft.getInstance().font;
      }
   }
}
