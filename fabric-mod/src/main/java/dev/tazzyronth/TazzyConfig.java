package dev.tazzyronth;

import com.google.gson.Gson;
import com.google.gson.GsonBuilder;
import dev.tazzyronth.ui.toolkit.core.UiContextFactory;
import dev.tazzyronth.ui.toolkit.window.OverlayBounds;
import dev.tazzyronth.ui.toolkit.window.ThemePaletteManager;
import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.HashMap;
import java.util.Locale;
import java.util.Map;

/**
 * Standalone JSON configuration for Tazzyronth with hex-based accent theming
 * (defaulting to muted Tazzyronth reddish-purple-pink #A84A70).
 */
public final class TazzyConfig {
   private static final Gson GSON = new GsonBuilder().setPrettyPrinting().create();
   private static volatile TazzyConfig GLOBAL;

   public static final String DEFAULT_ACCENT_HEX = "#A84A70";
   public static final String[] QUICK_ACCENTS = {
      "#A84A70",
      "#4A9BBE",
      "#A84A54",
      "#8265A8",
      "#549E6B",
      "#B38E52",
      "#7C8594"
   };

   public double uiFontScale = 1.0;
   public double overlayScale = 1.0;
   public boolean multiDisclaimerAccepted = false;
   public String accentHex = DEFAULT_ACCENT_HEX;
   public ThemeColors themeColors = ThemeColors.fromHex(DEFAULT_ACCENT_HEX);
   public Map<String, Boolean> pinnedOverlays = new HashMap<>();
   public Map<String, SavedBounds> overlayBounds = new HashMap<>();
   public Map<String, WindowSize> windowSizes = new HashMap<>();

   public static final class WindowSize {
      public int width;
      public int height;
   }

   public static final class SavedBounds {
      public int x, y, width, height;
      public boolean collapsed;
   }

   public static TazzyConfig getGlobal() {
      TazzyConfig cfg = GLOBAL;
      if (cfg == null) {
         synchronized (TazzyConfig.class) {
            cfg = GLOBAL;
            if (cfg == null) {
               cfg = load();
               GLOBAL = cfg;
            }
         }
      }
      return cfg;
   }

   public static Path configPath() {
      return TazzyronthMod.configDir().resolve("config.json");
   }

   public static String normalizeHex(String raw) {
      if (raw == null) {
         return null;
      }
      String s = raw.trim();
      if (s.startsWith("#")) {
         s = s.substring(1);
      }
      if (s.length() == 3) {
         StringBuilder expanded = new StringBuilder(6);
         for (int i = 0; i < 3; i++) {
            char c = s.charAt(i);
            if (!isHexDigit(c)) {
               return null;
            }
            expanded.append(c).append(c);
         }
         return "#" + expanded.toString().toUpperCase(Locale.ROOT);
      }
      if (s.length() == 6) {
         for (int i = 0; i < 6; i++) {
            if (!isHexDigit(s.charAt(i))) {
               return null;
            }
         }
         return "#" + s.toUpperCase(Locale.ROOT);
      }
      return null;
   }

   private static boolean isHexDigit(char c) {
      return (c >= '0' && c <= '9') || (c >= 'a' && c <= 'f') || (c >= 'A' && c <= 'F');
   }

   public static int parseHexArgb(String hex) {
      String norm = normalizeHex(hex);
      if (norm == null) {
         norm = DEFAULT_ACCENT_HEX;
      }
      return 0xFF000000 | Integer.parseInt(norm.substring(1), 16);
   }

   private static int mixRgb(int rgb, int targetRgb, float amount) {
      int r1 = (rgb >> 16) & 0xFF;
      int g1 = (rgb >> 8) & 0xFF;
      int b1 = rgb & 0xFF;
      int r2 = (targetRgb >> 16) & 0xFF;
      int g2 = (targetRgb >> 8) & 0xFF;
      int b2 = targetRgb & 0xFF;
      int r = Math.max(0, Math.min(255, Math.round(r1 + (r2 - r1) * amount)));
      int g = Math.max(0, Math.min(255, Math.round(g1 + (g2 - g1) * amount)));
      int b = Math.max(0, Math.min(255, Math.round(b1 + (b2 - b1) * amount)));
      return 0xFF000000 | (r << 16) | (g << 8) | b;
   }

   public static TazzyConfig load() {
      Path p = configPath();
      if (Files.isRegularFile(p)) {
         try {
            TazzyConfig parsed = GSON.fromJson(Files.readString(p), TazzyConfig.class);
            if (parsed != null) {
               String norm = normalizeHex(parsed.accentHex);
               parsed.accentHex = norm != null ? norm : DEFAULT_ACCENT_HEX;
               if (parsed.themeColors == null) {
                  parsed.themeColors = ThemeColors.fromHex(parsed.accentHex);
               }
               if (parsed.pinnedOverlays == null) {
                  parsed.pinnedOverlays = new HashMap<>();
               }
               if (parsed.overlayBounds == null) {
                  parsed.overlayBounds = new HashMap<>();
               }
               if (parsed.windowSizes == null) {
                  parsed.windowSizes = new HashMap<>();
               }
               return parsed;
            }
         } catch (Exception e) {
            TazzyronthMod.LOG.warn("Failed loading Tazzyronth config {}: {}", p, e.getMessage());
         }
      }
      return new TazzyConfig();
   }

   public void save() {
      saveGlobal();
   }

   public static void saveGlobal() {
      TazzyConfig cfg = getGlobal();
      Path p = configPath();
      try {
         Files.createDirectories(p.getParent());
         Files.writeString(p, GSON.toJson(cfg));
      } catch (IOException e) {
         TazzyronthMod.LOG.warn("Failed saving Tazzyronth config {}: {}", p, e.getMessage());
      }
   }

   public String activeAccentHex() {
      String norm = normalizeHex(this.accentHex);
      return norm != null ? norm : DEFAULT_ACCENT_HEX;
   }

   public String cycleAccentHex() {
      String cur = activeAccentHex();
      int idx = -1;
      for (int i = 0; i < QUICK_ACCENTS.length; i++) {
         if (QUICK_ACCENTS[i].equalsIgnoreCase(cur)) {
            idx = i;
            break;
         }
      }
      String next = QUICK_ACCENTS[(idx + 1) % QUICK_ACCENTS.length];
      applyAccentHex(next);
      return next;
   }

   public String applyAccentHex(String raw) {
      String norm = normalizeHex(raw);
      if (norm == null) {
         return null;
      }
      this.accentHex = norm;
      this.themeColors = ThemeColors.fromHex(norm);
      saveGlobal();
      ThemePaletteManager.reload();
      UiContextFactory.init();
      return norm;
   }

   public boolean isOverlayPinned(String id) {
      return id != null && Boolean.TRUE.equals(this.pinnedOverlays.get(id));
   }

   public void setOverlayPinned(String id, boolean pinned) {
      if (id != null) {
         this.pinnedOverlays.put(id, pinned);
         saveGlobal();
      }
   }

   public OverlayBounds getOverlayBounds(String id) {
      if (id == null) {
         return null;
      }
      SavedBounds sb = this.overlayBounds.get(id);
      if (sb == null || sb.width <= 0 || sb.height <= 0) {
         return null;
      }
      return new OverlayBounds(sb.x, sb.y, sb.width, sb.height, false, sb.collapsed);
   }

   public void setOverlayBounds(String id, OverlayBounds bounds) {
      if (id == null || bounds == null) {
         return;
      }
      SavedBounds sb = new SavedBounds();
      sb.x = bounds.x;
      sb.y = bounds.y;
      sb.width = bounds.width;
      sb.height = bounds.height;
      sb.collapsed = bounds.collapsed;
      this.overlayBounds.put(id, sb);
      saveGlobal();
   }

   public static final class ThemeColors {
      public boolean advanced = true;
      public int master = parseHexArgb(DEFAULT_ACCENT_HEX);
      public int accent = parseHexArgb(DEFAULT_ACCENT_HEX);
      public int outline = mixRgb(parseHexArgb(DEFAULT_ACCENT_HEX), 0x1C1C22, 0.45F);
      public int text = 0xFFD8DAE0;
      public int toggle = mixRgb(parseHexArgb(DEFAULT_ACCENT_HEX), 0xFFFFFF, 0.08F);
      public int backdrop = 0xFF0D0D10;
      public int success = 0xFF63B078;
      public int danger = 0xFFC75A5A;
      public int button = mixRgb(parseHexArgb(DEFAULT_ACCENT_HEX), 0x101014, 0.48F);
      public int header = mixRgb(parseHexArgb(DEFAULT_ACCENT_HEX), 0x090909, 0.14F);
      public int hover = mixRgb(parseHexArgb(DEFAULT_ACCENT_HEX), 0xFFFFFF, 0.16F);

      public static ThemeColors fromHex(String hex) {
         int base = parseHexArgb(hex);
         ThemeColors c = new ThemeColors();
         c.advanced = true;
         c.master = base;
         c.accent = base;
         c.outline = mixRgb(base, 0x1C1C22, 0.45F);
         c.text = 0xFFD8DAE0;
         c.toggle = mixRgb(base, 0xFFFFFF, 0.08F);
         c.backdrop = 0xFF0D0D10;
         c.success = 0xFF63B078;
         c.danger = 0xFFC75A5A;
         c.button = mixRgb(base, 0x101014, 0.48F);
         c.header = mixRgb(base, 0x090909, 0.14F);
         c.hover = mixRgb(base, 0xFFFFFF, 0.16F);
         return c;
      }
   }
}
