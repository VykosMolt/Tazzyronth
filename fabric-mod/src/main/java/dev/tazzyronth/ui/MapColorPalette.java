package dev.tazzyronth.ui;

import java.util.Base64;

/**
 * Pure vanilla Minecraft 26.3 MapColor palette decoder matching Rust's {@code policy_ops::map_color_index_to_argb}.
 * Converts 128x128 raw map color-index buffers (from {@code ClientboundMapItemData}) into ARGB pixels
 * for human-in-the-loop map inspection in {@link MultiMapViewerScreen}.
 */
public final class MapColorPalette {
   public static final int MAP_SIZE = 128;
   public static final int MAP_PIXELS = MAP_SIZE * MAP_SIZE;

   private static final int[] BASE_RGB = {
      0x000000, // 0 NONE
      0x7FB238, // 1 GRASS
      0xF7E9A3, // 2 SAND
      0xC7C7C7, // 3 WOOL
      0xFF0000, // 4 FIRE
      0xA0A0FF, // 5 ICE
      0xA7A7A7, // 6 METAL
      0x007C00, // 7 PLANT
      0xFFFFFF, // 8 SNOW
      0xA4A8B8, // 9 CLAY
      0x976D4D, // 10 DIRT
      0x707070, // 11 STONE
      0x4040FF, // 12 WATER
      0x8F7748, // 13 WOOD
      0xFFFCF5, // 14 QUARTZ
      0xD87F33, // 15 COLOR_ORANGE
      0xB24CD8, // 16 COLOR_MAGENTA
      0x6699D8, // 17 COLOR_LIGHT_BLUE
      0xE5E533, // 18 COLOR_YELLOW
      0x7FCC19, // 19 COLOR_LIGHT_GREEN
      0xF27FA5, // 20 COLOR_PINK
      0x4C4C4C, // 21 COLOR_GRAY
      0x999999, // 22 COLOR_LIGHT_GRAY
      0x4C7F99, // 23 COLOR_CYAN
      0x7F3FB2, // 24 COLOR_PURPLE
      0x334CB2, // 25 COLOR_BLUE
      0x664C33, // 26 COLOR_BROWN
      0x667F33, // 27 COLOR_GREEN
      0x993333, // 28 COLOR_RED
      0x191919, // 29 COLOR_BLACK
      0xFAEE4D, // 30 GOLD
      0x5CDBD5, // 31 DIAMOND
      0x4A80FF, // 32 LAPIS
      0x00D93A, // 33 EMERALD
      0x815631, // 34 PODZOL
      0x700200, // 35 NETHER
      0xD1B1A1, // 36 TERRACOTTA_WHITE
      0x9F5224, // 37 TERRACOTTA_ORANGE
      0x95576C, // 38 TERRACOTTA_MAGENTA
      0x706C8A, // 39 TERRACOTTA_LIGHT_BLUE
      0xBA8524, // 40 TERRACOTTA_YELLOW
      0x677535, // 41 TERRACOTTA_LIGHT_GREEN
      0xA04D4E, // 42 TERRACOTTA_PINK
      0x392923, // 43 TERRACOTTA_GRAY
      0x876B62, // 44 TERRACOTTA_LIGHT_GRAY
      0x575C5C, // 45 TERRACOTTA_CYAN
      0x7A4958, // 46 TERRACOTTA_PURPLE
      0x4C3E5C, // 47 TERRACOTTA_BLUE
      0x4C3223, // 48 TERRACOTTA_BROWN
      0x4C522A, // 49 TERRACOTTA_GREEN
      0x8E3C2E, // 50 TERRACOTTA_RED
      0x251610, // 51 TERRACOTTA_BLACK
      0xBD3031, // 52 CRIMSON_NYLIUM
      0x943F61, // 53 CRIMSON_STEM
      0x5C191D, // 54 CRIMSON_HYPHAE
      0x167E86, // 55 WARPED_NYLIUM
      0x3A8E8C, // 56 WARPED_STEM
      0x562C3E, // 57 WARPED_HYPHAE
      0x14B485, // 58 WARPED_WART_BLOCK
      0x646464, // 59 DEEPSLATE
      0xD8AF93, // 60 RAW_IRON
      0x7FA796  // 61 GLOW_LICHEN
   };

   private MapColorPalette() {
   }

   public static int indexToArgb(int rawUnsignedByte) {
      int idx = rawUnsignedByte & 0xFF;
      int baseId = idx >>> 2;
      if (baseId <= 0 || baseId >= BASE_RGB.length) {
         return 0xFF1A1D24;
      }
      int mult = switch (idx & 3) {
         case 0 -> 180;
         case 1 -> 220;
         case 2 -> 255;
         default -> 135;
      };
      int rgb = BASE_RGB[baseId];
      int r = (((rgb >>> 16) & 0xFF) * mult) / 255;
      int g = (((rgb >>> 8) & 0xFF) * mult) / 255;
      int b = ((rgb & 0xFF) * mult) / 255;
      return 0xFF000000 | (r << 16) | (g << 8) | b;
   }

   public static int[] decodeBase64ToArgb(String colorsB64) {
      int[] pixels = new int[MAP_PIXELS];
      if (colorsB64 == null || colorsB64.isBlank()) {
         for (int i = 0; i < MAP_PIXELS; i++) {
            pixels[i] = 0xFF1A1D24;
         }
         return pixels;
      }
      byte[] raw;
      try {
         raw = Base64.getDecoder().decode(colorsB64);
      } catch (IllegalArgumentException ignored) {
         for (int i = 0; i < MAP_PIXELS; i++) {
            pixels[i] = 0xFF1A1D24;
         }
         return pixels;
      }
      int n = Math.min(MAP_PIXELS, raw.length);
      for (int i = 0; i < n; i++) {
         pixels[i] = indexToArgb(raw[i] & 0xFF);
      }
      for (int i = n; i < MAP_PIXELS; i++) {
         pixels[i] = 0xFF1A1D24;
      }
      return pixels;
   }
}
