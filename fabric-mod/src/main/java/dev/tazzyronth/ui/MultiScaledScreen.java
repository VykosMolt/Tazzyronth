package dev.tazzyronth.ui;

import dev.tazzyronth.ui.toolkit.screens.VirtualScaledScreen;
import dev.tazzyronth.ui.toolkit.core.UiVirtualScale;
import net.minecraft.client.input.MouseButtonEvent;
import net.minecraft.network.chat.Component;

/**
 * Shared virtual-scaled base class for Multi UI screens that delegate drag/release events
 * to child widgets (such as {@code MsdfEditBox}) in virtual screen coordinates without
 * disturbing legacy {@link VirtualScaledScreen} subclasses that scale manually.
 */
abstract class MultiScaledScreen extends VirtualScaledScreen {
   protected MultiScaledScreen(Component title) {
      super(title);
   }

   @Override
   public boolean mouseReleased(MouseButtonEvent event) {
      return super.mouseReleased(toVirtual(event));
   }

   @Override
   public boolean mouseDragged(MouseButtonEvent event, double dx, double dy) {
      return super.mouseDragged(toVirtual(event), UiVirtualScale.init_D_D(dx), UiVirtualScale.init_D_D(dy));
   }
}
