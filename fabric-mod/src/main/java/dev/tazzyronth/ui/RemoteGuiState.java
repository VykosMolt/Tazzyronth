package dev.tazzyronth.ui;

import com.google.gson.JsonElement;
import com.google.gson.JsonObject;
import java.util.ArrayList;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import net.minecraft.core.component.DataComponents;
import net.minecraft.core.registries.BuiltInRegistries;
import net.minecraft.network.chat.Component;
import net.minecraft.resources.Identifier;
import net.minecraft.world.item.Item;
import net.minecraft.world.item.ItemStack;
import net.minecraft.world.item.Items;
import net.minecraft.world.item.component.ItemLore;

/**
 * Codec & 18-menu-type vanilla container slot layout engine for Rust-backed Remote Bot GUI and
 * synchronized {@code Shared GUI}.
 */
public final class RemoteGuiState {
   public static final int SLOT_PITCH = 18;
   public static final int SLOT_SIZE = 16;

   public record SlotItem(
      int slot,
      String itemId,
      int count,
      String customName,
      List<String> lore,
      boolean enchanted,
      int damage,
      int maxDamage,
      ItemStack stack
   ) {
      public String displayTitle() {
         if (this.customName != null && !this.customName.isBlank()) {
            return this.customName;
         }
         if (this.stack != null && !this.stack.isEmpty()) {
            return this.stack.getHoverName().getString();
         }
         return this.itemId == null ? "" : this.itemId;
      }
   }

   public record MerchantOffer(
      int index,
      String costAItem,
      int costACount,
      String costBItem,
      int costBCount,
      SlotItem result,
      boolean outOfStock,
      int uses,
      int maxUses,
      int specialPriceDiff
   ) {
   }

   public record GuiSnapshot(
      String worker,
      int containerId,
      int stateId,
      boolean isContainer,
      String menuType,
      String title,
      int topSlots,
      int totalSlots,
      int hotbarSlot,
      SlotItem carried,
      Map<Integer, SlotItem> slots,
      Map<Integer, Integer> properties,
      List<MerchantOffer> merchantOffers,
      int villagerLevel,
      int villagerXp
   ) {
      public int prop(int id, int fallback) {
         return this.properties.getOrDefault(id, fallback);
      }
   }

   public record SlotPos(int index, int x, int y, boolean playerSection) {
   }

   public record ComputedLayout(int width, int height, int playerSectionTopY, List<SlotPos> positions) {
   }

   private RemoteGuiState() {
   }

   public static GuiSnapshot parseSnapshot(JsonObject o) {
      if (o == null) {
         return new GuiSnapshot("", 0, 0, false, "player_inventory", "Player Inventory", 0, 46, 0, null, Map.of(), Map.of(), List.of(), 0, 0);
      }
      Map<Integer, SlotItem> slotMap = new LinkedHashMap<>();
      if (o.has("slots") && o.get("slots").isJsonArray()) {
         for (JsonElement el : o.getAsJsonArray("slots")) {
            if (el.isJsonObject()) {
               SlotItem si = parseSlotItem(el.getAsJsonObject());
               if (si != null) {
                  slotMap.put(si.slot, si);
               }
            }
         }
      }
      Map<Integer, Integer> props = new LinkedHashMap<>();
      if (o.has("properties") && o.get("properties").isJsonObject()) {
         for (var entry : o.getAsJsonObject("properties").entrySet()) {
            try {
               props.put(Integer.parseInt(entry.getKey()), entry.getValue().getAsInt());
            } catch (Exception ignored) {
            }
         }
      }
      List<MerchantOffer> offers = new ArrayList<>();
      if (o.has("merchant_offers") && o.get("merchant_offers").isJsonArray()) {
         for (JsonElement el : o.getAsJsonArray("merchant_offers")) {
            if (!el.isJsonObject()) {
               continue;
            }
            JsonObject mo = el.getAsJsonObject();
            SlotItem res = mo.has("result") && mo.get("result").isJsonObject() ? parseSlotItem(mo.getAsJsonObject("result")) : null;
            offers.add(new MerchantOffer(
               intVal(mo, "index", offers.size()),
               str(mo, "cost_a_item"),
               intVal(mo, "cost_a_count", 1),
               str(mo, "cost_b_item"),
               intVal(mo, "cost_b_count", 0),
               res,
               boolVal(mo, "out_of_stock", false),
               intVal(mo, "uses", 0),
               intVal(mo, "max_uses", 0),
               intVal(mo, "special_price_diff", 0)
            ));
         }
      }
      SlotItem carried = o.has("carried") && o.get("carried").isJsonObject()
         ? parseSlotItem(o.getAsJsonObject("carried"))
         : null;

      return new GuiSnapshot(
         str(o, "worker"),
         intVal(o, "container_id", 0),
         intVal(o, "state_id", 0),
         boolVal(o, "is_container", false),
         str(o, "menu_type").isEmpty() ? "player_inventory" : str(o, "menu_type"),
         str(o, "title"),
         intVal(o, "top_slots", 0),
         intVal(o, "total_slots", 46),
         intVal(o, "hotbar_slot", 0),
         carried,
         Collections.unmodifiableMap(slotMap),
         Collections.unmodifiableMap(props),
         Collections.unmodifiableList(offers),
         intVal(o, "villager_level", 0),
         intVal(o, "villager_xp", 0)
      );
   }

   public static SlotItem parseSlotItem(JsonObject o) {
      if (o == null || !o.has("item")) {
         return null;
      }
      int slot = intVal(o, "slot", -1);
      String itemId = str(o, "item");
      int count = Math.max(1, intVal(o, "count", 1));
      String name = str(o, "name");
      List<String> lore = new ArrayList<>();
      if (o.has("lore") && o.get("lore").isJsonArray()) {
         for (JsonElement el : o.getAsJsonArray("lore")) {
            if (!el.isJsonNull()) {
               lore.add(el.getAsString());
            }
         }
      }
      boolean enchanted = boolVal(o, "enchanted", false);
      int damage = intVal(o, "damage", 0);
      int maxDamage = intVal(o, "max_damage", 0);
      ItemStack stack = buildItemStack(itemId, count, name, lore, enchanted, damage, maxDamage);
      return new SlotItem(slot, itemId, count, name, Collections.unmodifiableList(lore), enchanted, damage, maxDamage, stack);
   }

   public static ItemStack buildItemStack(
      String itemId,
      int count,
      String customName,
      List<String> lore,
      boolean enchanted,
      int damage,
      int maxDamage
   ) {
      try {
         Identifier id = Identifier.tryParse(itemId == null ? "" : itemId);
         Item item = id != null ? BuiltInRegistries.ITEM.getOptional(id).orElse(Items.AIR) : Items.AIR;
         if (item == Items.AIR) {
            return ItemStack.EMPTY;
         }
         ItemStack stack = new ItemStack(item, Math.max(1, Math.min(99, count)));
         if (customName != null && !customName.isBlank()) {
            stack.set(DataComponents.CUSTOM_NAME, Component.literal(customName));
         }
         if (lore != null && !lore.isEmpty()) {
            List<Component> lines = new ArrayList<>(lore.size());
            for (String l : lore) {
               lines.add(Component.literal(l));
            }
            stack.set(DataComponents.LORE, new ItemLore(lines));
         }
         if (enchanted) {
            stack.set(DataComponents.ENCHANTMENT_GLINT_OVERRIDE, Boolean.TRUE);
         }
         if (maxDamage > 0) {
            stack.set(DataComponents.MAX_DAMAGE, maxDamage);
         }
         if (damage > 0) {
            stack.set(DataComponents.DAMAGE, damage);
         }
         return stack;
      } catch (Throwable ignored) {
         return ItemStack.EMPTY;
      }
   }

   /**
    * Computes clean, non-overlapping 2D slot coordinates for all 18 vanilla container menu types
    * plus {@code player_inventory}. Coordinates are relative to the grid origin {@code (0, 0)}.
    */
   public static ComputedLayout computeLayout(String rawMenuType, int topSlots, int totalSlots) {
      String type = rawMenuType == null ? "player_inventory" : rawMenuType.toLowerCase(Locale.ROOT).replace("minecraft:", "");
      List<SlotPos> pos = new ArrayList<>();
      int width = 9 * SLOT_PITCH;
      int topHeight;
      int playerStart;

      switch (type) {
         case "player_inventory" -> {
            // 0 = craft output, 1..4 = 2x2 craft grid, 5..8 = armor, 9..35 = main, 36..44 = hotbar, 45 = offhand
            pos.add(new SlotPos(5, 0, 0, false));
            pos.add(new SlotPos(6, 0, 18, false));
            pos.add(new SlotPos(7, 0, 36, false));
            pos.add(new SlotPos(8, 0, 54, false));
            pos.add(new SlotPos(45, 36, 54, false)); // offhand
            pos.add(new SlotPos(1, 72, 9, false));
            pos.add(new SlotPos(2, 90, 9, false));
            pos.add(new SlotPos(3, 72, 27, false));
            pos.add(new SlotPos(4, 90, 27, false));
            pos.add(new SlotPos(0, 134, 18, false));
            topHeight = 76;
            appendPlayerGrid(pos, 9, topHeight, totalSlots);
            return new ComputedLayout(width, topHeight + 4 * SLOT_PITCH + 4, topHeight, pos);
         }
         case "generic_9x1", "generic_9x2", "generic_9x3", "generic_9x4", "generic_9x5", "generic_9x6", "shulker_box" -> {
            int rows = switch (type) {
               case "generic_9x1" -> 1;
               case "generic_9x2" -> 2;
               case "generic_9x3", "shulker_box" -> 3;
               case "generic_9x4" -> 4;
               case "generic_9x5" -> 5;
               default -> 6;
            };
            int count = Math.min(rows * 9, topSlots > 0 ? topSlots : rows * 9);
            for (int i = 0; i < count; i++) {
               pos.add(new SlotPos(i, (i % 9) * SLOT_PITCH, (i / 9) * SLOT_PITCH, false));
            }
            topHeight = rows * SLOT_PITCH + 8;
            playerStart = count;
         }
         case "generic_3x3", "crafter_3x3" -> {
            int ox = 3 * SLOT_PITCH;
            for (int i = 0; i < 9; i++) {
               pos.add(new SlotPos(i, ox + (i % 3) * SLOT_PITCH, (i / 3) * SLOT_PITCH, false));
            }
            if ("crafter_3x3".equals(type) && topSlots >= 10) {
               pos.add(new SlotPos(9, ox + 4 * SLOT_PITCH, SLOT_PITCH, false));
               playerStart = 10;
            } else {
               playerStart = 9;
            }
            topHeight = 3 * SLOT_PITCH + 8;
         }
         case "crafting" -> {
            // 0 = result, 1..9 = 3x3 crafting grid
            int ox = 18;
            for (int i = 0; i < 9; i++) {
               pos.add(new SlotPos(i + 1, ox + (i % 3) * SLOT_PITCH, (i / 3) * SLOT_PITCH, false));
            }
            pos.add(new SlotPos(0, ox + 4 * SLOT_PITCH + 12, SLOT_PITCH, false));
            topHeight = 3 * SLOT_PITCH + 8;
            playerStart = 10;
         }
         case "furnace", "blast_furnace", "smoker" -> {
            // 0 = input, 1 = fuel, 2 = output
            pos.add(new SlotPos(0, 44, 0, false));
            pos.add(new SlotPos(1, 44, 36, false));
            pos.add(new SlotPos(2, 104, 18, false));
            topHeight = 58;
            playerStart = 3;
         }
         case "brewing_stand" -> {
            // 0..2 = bottles, 3 = ingredient, 4 = blaze powder
            pos.add(new SlotPos(4, 10, 0, false));
            pos.add(new SlotPos(3, 72, 0, false));
            pos.add(new SlotPos(0, 48, 36, false));
            pos.add(new SlotPos(1, 72, 42, false));
            pos.add(new SlotPos(2, 96, 36, false));
            topHeight = 64;
            playerStart = 5;
         }
         case "hopper" -> {
            int ox = 2 * SLOT_PITCH;
            for (int i = 0; i < 5; i++) {
               pos.add(new SlotPos(i, ox + i * SLOT_PITCH, 4, false));
            }
            topHeight = 28;
            playerStart = 5;
         }
         case "anvil", "grindstone", "merchant", "cartography_table" -> {
            // 0 = first input, 1 = second input, 2 = output
            pos.add(new SlotPos(0, 20, 10, false));
            pos.add(new SlotPos(1, 64, 10, false));
            pos.add(new SlotPos(2, 124, 10, false));
            topHeight = 36;
            playerStart = 3;
         }
         case "smithing" -> {
            // 0 = template, 1 = base, 2 = addition, 3 = result
            pos.add(new SlotPos(0, 8, 10, false));
            pos.add(new SlotPos(1, 32, 10, false));
            pos.add(new SlotPos(2, 56, 10, false));
            pos.add(new SlotPos(3, 124, 10, false));
            topHeight = 36;
            playerStart = 4;
         }
         case "enchantment" -> {
            // 0 = item, 1 = lapis
            pos.add(new SlotPos(0, 10, 18, false));
            pos.add(new SlotPos(1, 32, 18, false));
            topHeight = 52;
            playerStart = 2;
         }
         case "loom" -> {
            // 0 = banner, 1 = dye, 2 = pattern, 3 = result
            pos.add(new SlotPos(0, 10, 8, false));
            pos.add(new SlotPos(1, 32, 8, false));
            pos.add(new SlotPos(2, 21, 30, false));
            pos.add(new SlotPos(3, 126, 18, false));
            topHeight = 54;
            playerStart = 4;
         }
         case "stonecutter" -> {
            // 0 = input, 1 = result
            pos.add(new SlotPos(0, 16, 14, false));
            pos.add(new SlotPos(1, 126, 14, false));
            topHeight = 42;
            playerStart = 2;
         }
         case "beacon" -> {
            // 0 = payment item
            pos.add(new SlotPos(0, 72, 10, false));
            topHeight = 36;
            playerStart = 1;
         }
         case "lectern" -> {
            // 0 = book slot (no player inventory below)
            pos.add(new SlotPos(0, 72, 10, false));
            return new ComputedLayout(width, 40, 40, pos);
         }
         default -> {
            int count = Math.max(0, topSlots);
            int rows = Math.max(1, (count + 8) / 9);
            for (int i = 0; i < count; i++) {
               pos.add(new SlotPos(i, (i % 9) * SLOT_PITCH, (i / 9) * SLOT_PITCH, false));
            }
            topHeight = rows * SLOT_PITCH + 8;
            playerStart = count;
         }
      }

      if (totalSlots > playerStart) {
         appendPlayerGrid(pos, playerStart, topHeight, totalSlots);
      }
      int totalH = topHeight + (totalSlots > playerStart ? 4 * SLOT_PITCH + 4 : 0);
      return new ComputedLayout(width, totalH, topHeight, pos);
   }

   private static void appendPlayerGrid(List<SlotPos> pos, int startIndex, int topY, int totalSlots) {
      int maxMain = Math.min(totalSlots, startIndex + 27);
      for (int i = startIndex; i < maxMain; i++) {
         int rel = i - startIndex;
         pos.add(new SlotPos(i, (rel % 9) * SLOT_PITCH, topY + (rel / 9) * SLOT_PITCH, true));
      }
      int hotbarStart = startIndex + 27;
      int hotbarY = topY + 3 * SLOT_PITCH + 4;
      int maxHotbar = Math.min(totalSlots, hotbarStart + 9);
      for (int i = hotbarStart; i < maxHotbar; i++) {
         int rel = i - hotbarStart;
         pos.add(new SlotPos(i, rel * SLOT_PITCH, hotbarY, true));
      }
   }

   private static String str(JsonObject o, String key) {
      if (o == null || !o.has(key)) {
         return "";
      }
      JsonElement el = o.get(key);
      return el != null && !el.isJsonNull() ? el.getAsString() : "";
   }

   private static int intVal(JsonObject o, String key, int def) {
      if (o == null || !o.has(key) || o.get(key).isJsonNull()) {
         return def;
      }
      return o.get(key).getAsInt();
   }

   private static boolean boolVal(JsonObject o, String key, boolean def) {
      if (o == null || !o.has(key) || o.get(key).isJsonNull()) {
         return def;
      }
      return o.get(key).getAsBoolean();
   }
}
