package dev.tazzyronth.mixin.accessor;

import net.minecraft.client.renderer.item.ItemStackRenderState.LayerRenderState;
import net.minecraft.client.resources.model.geometry.ItemQuads;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.gen.Accessor;

@Mixin(LayerRenderState.class)
public interface TazzyLayerRenderStateAccessor {
   @Accessor("quads")
   ItemQuads tazzy$getQuads();
}
