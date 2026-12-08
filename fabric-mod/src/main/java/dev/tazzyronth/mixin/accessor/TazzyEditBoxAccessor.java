package dev.tazzyronth.mixin.accessor;

import java.util.List;
import net.minecraft.client.gui.components.EditBox;
import net.minecraft.network.chat.Component;
import org.jspecify.annotations.Nullable;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.gen.Accessor;

@Mixin(EditBox.class)
public interface TazzyEditBoxAccessor {
   @Accessor("value")
   String tazzy$value();

   @Accessor("maxLength")
   int tazzy$maxLength();

   @Accessor("isEditable")
   boolean tazzy$isEditable();

   @Accessor("displayPos")
   int tazzy$displayPos();

   @Accessor("cursorPos")
   int tazzy$cursorPos();

   @Accessor("highlightPos")
   int tazzy$highlightPos();

   @Accessor("suggestion")
   @Nullable String tazzy$suggestion();

   @Accessor("formatters")
   List<?> tazzy$formatters();

   @Accessor("hint")
   @Nullable Component tazzy$hint();

   @Accessor("focusedTime")
   long tazzy$focusedTime();

   @Accessor("textX")
   int tazzy$textX();

   @Accessor("textY")
   int tazzy$textY();
}
