package dev.tazzyronth.pilot;

import com.mojang.blaze3d.platform.InputConstants.Key;
import com.mojang.blaze3d.platform.Window;
import net.minecraft.client.KeyMapping;

public interface KeyMappingControl {
   static KeyMappingControl of(KeyMapping mapping) {
      return (KeyMappingControl)mapping;
   }

   Key tazzy$primaryKey();

   boolean tazzy$isActuallyDown();

   boolean tazzy$physicalForBody();

   void tazzy$resetPressedState();

   void tazzy$simulatePress(boolean var1);

   void tazzy$countClick();

   void tazzy$refocus(Window var1);
}
