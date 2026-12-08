package dev.tazzyronth.pilot;

import com.google.gson.JsonObject;
import net.minecraft.core.BlockPos;
import net.minecraft.core.Direction;
import net.minecraft.world.InteractionHand;
import net.minecraft.world.level.block.state.BlockState;
import net.minecraft.world.phys.BlockHitResult;
import net.minecraft.world.phys.EntityHitResult;

/**
 * Vanilla-legit POV capability sampler for standalone Tazzyronth.
 */
public final class MultiPilotModuleSampler {
   private MultiPilotModuleSampler() {
   }

   public static JsonObject sampleRustMovementMods() {
      return new JsonObject();
   }

   public static boolean isFlightEnabled() {
      return false;
   }

   public static boolean isNoInteractAttackBlocked(EntityHitResult hit) {
      return false;
   }

   public static boolean isNoInteractBlockMineBlocked(BlockPos pos, Direction dir) {
      return false;
   }

   public static boolean isNoInteractUseBlocked(BlockHitResult hit, InteractionHand hand) {
      return false;
   }

   public static boolean isNoInteractUseBlocked(EntityHitResult hit, InteractionHand hand) {
      return false;
   }

   public static boolean isFastBreakEnabled() {
      return false;
   }

   public static boolean fastBreakMatchesBlock(BlockState state) {
      return false;
   }

   public static String fastBreakMode() {
      return "";
   }

   public static int fastBreakActivationChance() {
      return 0;
   }

   public static boolean fastBreakInstamine() {
      return false;
   }

   public static boolean fastBreakGrimBypass() {
      return false;
   }

   public static double fastBreakModifier() {
      return 1.0;
   }

   public static int fastBreakHasteAmplifier() {
      return 0;
   }

   public static boolean isAirPlaceEnabled() {
      return false;
   }

   public static double airPlaceRange() {
      return 4.5;
   }

   public static boolean isAutoToolEnabled() {
      return false;
   }

   public static boolean autoToolRequireSneaking() {
      return false;
   }

   public static boolean autoToolIgnoreDurability() {
      return false;
   }

   public static boolean autoToolPreferSilkTouch() {
      return false;
   }

   public static boolean autoToolConsiderInventory() {
      return false;
   }

   public static int autoToolSwitchDelayMs() {
      return 0;
   }

   public static boolean autoToolSwitchBack() {
      return false;
   }

   public static int autoToolSwitchBackDelayMs() {
      return 0;
   }

   public static boolean isInstantRebreakEnabled() {
      return false;
   }

   public static boolean instantRebreakOnlyPick() {
      return false;
   }

   public static int instantRebreakDelay() {
      return 0;
   }

   public static boolean instantRebreakRotate() {
      return false;
   }
}
