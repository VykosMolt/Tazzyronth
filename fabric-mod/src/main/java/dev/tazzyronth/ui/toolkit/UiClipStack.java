package dev.tazzyronth.ui.toolkit;

import dev.tazzyronth.ui.toolkit.core.UiVirtualScale;
import java.util.ArrayDeque;
import java.util.Deque;
import net.minecraft.client.gui.GuiGraphicsExtractor;
import dev.tazzyronth.ui.toolkit.core.UiRect;

public final class UiClipStack {
   private static final UiClipStack INSTANCE = new UiClipStack();
   private final Deque<UiRect> stack = new ArrayDeque<>();

   public static UiClipStack getInstance() {
      return INSTANCE;
   }

   public void push(GuiGraphicsExtractor graphics, UiRect bounds) {
      UiRect clipped = bounds;
      if (!this.stack.isEmpty()) {
         UiRect parent = this.stack.peek();
         int x0 = Math.max(parent.read(), bounds.read());
         int y0 = Math.max(parent.write(), bounds.write());
         int x1 = Math.min(parent.init(), bounds.init());
         int y1 = Math.min(parent.load(), bounds.load());
         clipped = UiRect.init(x0, y0, Math.max(0, x1 - x0), Math.max(0, y1 - y0));
      }

      this.stack.push(clipped);
      UiVirtualScale.init(graphics, clipped.read(), clipped.write(), clipped.init(), clipped.load());
   }

   public void pop(GuiGraphicsExtractor graphics) {
      if (!this.stack.isEmpty()) {
         this.stack.pop();
         this.disableScissorSafe(graphics);
      }
   }

   public int depth() {
      return this.stack.size();
   }

   public void popToDepth(GuiGraphicsExtractor graphics, int depth) {
      while (this.stack.size() > Math.max(0, depth)) {
         this.stack.pop();
         this.disableScissorSafe(graphics);
      }
   }

   public void clear(GuiGraphicsExtractor graphics) {
      while (!this.stack.isEmpty()) {
         this.stack.pop();
         this.disableScissorSafe(graphics);
      }
   }

   private void disableScissorSafe(GuiGraphicsExtractor graphics) {
      if (graphics != null) {
         try {
            graphics.disableScissor();
         } catch (IllegalStateException ignored) {
            this.stack.clear();
         }
      }
   }
}
