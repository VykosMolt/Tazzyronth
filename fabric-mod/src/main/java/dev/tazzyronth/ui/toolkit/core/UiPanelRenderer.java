package dev.tazzyronth.ui.toolkit.core;

import dev.tazzyronth.ui.toolkit.window.ThemePaletteManager;
import net.minecraft.resources.Identifier;
import dev.tazzyronth.ui.toolkit.widgets.OverlayActionButton;
import dev.tazzyronth.ui.toolkit.widgets.UiLayoutMath;

public final class UiPanelRenderer {
   public static final float init_F = 2.0F;
   private static final int init_I = 11;
   private static final int load = 12;
   private static final int read = 13;
   private static final int write = 14;
   private static final int update = 3;
   private static final int sync = 2;
   private static final int flush = 13;
   private static final int close = 1;
   private dev.tazzyronth.ui.toolkit.UiColorScheme init_JsonUtil;
   private int open = -2147483648;

   private static int init_I_I_ct_DataUtil(int color, ThemePaletteManager.ColorRole channel) {
      return ThemePaletteManager.recolor(color, channel);
   }

   private dev.tazzyronth.ui.toolkit.UiColorScheme init_JsonUtil() {
      int generation = ThemePaletteManager.generation();
      if (this.init_JsonUtil == null) {
         this.init_JsonUtil = new dev.tazzyronth.ui.toolkit.UiColorScheme();
         this.open = generation;
      } else if (this.open != generation) {
         this.init_JsonUtil.refresh();
         this.open = generation;
      }

      return this.init_JsonUtil;
   }

   public Identifier init_Identifier_l(UiTextStyleRole tone) {
      Identifier var10000;
      switch (tone) {
         case init:
            var10000 = dev.tazzyronth.ui.toolkit.core.UiAssetIds.read;
            break;
         case load:
            var10000 = dev.tazzyronth.ui.toolkit.core.UiAssetIds.load;
            break;
         case read:
         case write:
         case update:
            var10000 = dev.tazzyronth.ui.toolkit.core.UiAssetIds.init;
            break;
         default:
            throw new MatchException(null, null);
      }

      return var10000;
   }

   public int load() {
      return Math.max(14, this.init_I_l_I(UiTextStyleRole.load, 3));
   }

   public int read() {
      return 3;
   }

   public int write() {
      return 2;
   }

   public int update() {
      return Math.max(13, this.init_I_l_I(UiTextStyleRole.read, 3));
   }

   public int sync() {
      return 1;
   }

   public int load(int value) {
      return value;
   }

   public float init_F_F(float value) {
      return value;
   }

   public dev.tazzyronth.ui.toolkit.layout.EdgeInsets init_IoWorker_IoWorker(dev.tazzyronth.ui.toolkit.layout.EdgeInsets insets) {
      return insets == null
         ? dev.tazzyronth.ui.toolkit.layout.EdgeInsets.ZERO
         : new dev.tazzyronth.ui.toolkit.layout.EdgeInsets(this.load(insets.read()), this.load(insets.write()), this.load(insets.right()), this.load(insets.bottom()));
   }

   public int init_I_l(UiTextStyleRole tone) {
      int vanillaHeight = UiTextStyleHelper.init(this.init_Identifier_l(tone));
      if (vanillaHeight > 0) {
         return vanillaHeight;
      }

      byte var10000;
      switch (tone) {
         case init:
            var10000 = 13;
            break;
         case load:
            var10000 = 12;
            break;
         case read:
         case write:
         case update:
            var10000 = 11;
            break;
         default:
            throw new MatchException(null, null);
      }

      return var10000;
   }

   public int init_I_l_I(UiTextStyleRole tone, int extraSpacing) {
      byte var10000;
      switch (tone) {
         case init:
            var10000 = 3;
            break;
         case load:
            var10000 = 2;
            break;
         case read:
         case write:
         case update:
            var10000 = 2;
            break;
         default:
            throw new MatchException(null, null);
      }

      int minimumSpacing = var10000;
      return this.init_I_l(tone) + Math.max(this.load(extraSpacing), minimumSpacing);
   }

   public int flush() {
      return 1;
   }

   public int close() {
      return 1;
   }

   public int open() {
      return 1;
   }

   public int load(UiTextStyleRole tone) {
      int var10000;
      switch (tone) {
         case init:
         case load:
         case read:
            var10000 = init_I_I_ct_DataUtil(-854534, ThemePaletteManager.ColorRole.TEXT);
            break;
         case write:
            var10000 = init_I_I_ct_DataUtil(-6774093, ThemePaletteManager.ColorRole.TEXT);
            break;
         case update:
            var10000 = init_I_I_ct_DataUtil(-45747, ThemePaletteManager.ColorRole.ACCENT);
            break;
         default:
            throw new MatchException(null, null);
      }

      return var10000;
   }

   public int read(int rgb) {
      return this.init_I_I(rgb, 212, 0.035F);
   }

   public int write(int rgb) {
      return this.init_I_I(rgb, 196, 0.035F);
   }

   public int update(int rgb) {
      return this.init_I_I(rgb, 230, 0.035F);
   }

   private int init_I_I(int rgb, int alpha, float tint) {
      int accent = init_I_I_ct_DataUtil(-50373, ThemePaletteManager.ColorRole.ACCENT);
      int tinted = UiLayoutMath.lerpColor(0xFF000000 | rgb & 16777215, 0xFF000000 | accent & 16777215, tint);
      return alpha << 24 | tinted & 16777215;
   }

   public int poll() {
      return this.init_JsonUtil().windowSurface;
   }

   public int push() {
      return UiLayoutMath.lerpColor(this.init_JsonUtil().windowSurface, -736814558, 0.16F);
   }

   public int pop() {
      return this.init_JsonUtil().headerSurface;
   }

   public int tick() {
      return dev.tazzyronth.ui.toolkit.core.UiPrimitives.init(this.init_JsonUtil().headerSurface, 0.8F);
   }

   public int run() {
      return init_I_I_ct_DataUtil(-50373, ThemePaletteManager.ColorRole.HEADER);
   }

   public int get() {
      return this.init_JsonUtil().borderStrong;
   }

   public int set() {
      return this.init_JsonUtil().borderSubtle;
   }

   public int add() {
      return init_I_I_ct_DataUtil(this.read(2756114), ThemePaletteManager.ColorRole.DANGER);
   }

   public int clear() {
      return init_I_I_ct_DataUtil(-33411, ThemePaletteManager.ColorRole.DANGER);
   }

   private int flush(dev.tazzyronth.ui.toolkit.layout.ButtonNode.Variant variant) {
      int var10000;
      switch (variant) {
         case PRIMARY:
            var10000 = init_I_I_ct_DataUtil(-50373, ThemePaletteManager.ColorRole.BUTTON);
            break;
         case DANGER:
            var10000 = this.init_JsonUtil().danger;
            break;
         case SUCCESS:
            var10000 = this.init_JsonUtil().success;
            break;
         case SECONDARY:
         case GHOST:
            var10000 = this.init_JsonUtil().borderControl;
            break;
         default:
            throw new MatchException(null, null);
      }

      return var10000;
   }

   private int close(dev.tazzyronth.ui.toolkit.layout.ButtonNode.Variant variant) {
      int var10000;
      switch (variant) {
         case PRIMARY:
         case DANGER:
         case SUCCESS:
            var10000 = UiLayoutMath.lerpColor(this.init_JsonUtil().buttonSurface, this.flush(variant), 0.07F);
            break;
         case SECONDARY:
            var10000 = this.init_JsonUtil().buttonSurface;
            break;
         case GHOST:
            var10000 = this.init_JsonUtil().cardSurface;
            break;
         default:
            throw new MatchException(null, null);
      }

      return var10000;
   }

   public int load(dev.tazzyronth.ui.toolkit.layout.ButtonNode.Variant variant) {
      int var10000;
      switch (variant) {
         case PRIMARY:
         case DANGER:
         case SUCCESS:
            var10000 = this.flush(variant);
            break;
         case SECONDARY:
         case GHOST:
            var10000 = this.init_JsonUtil().borderControl;
            break;
         default:
            throw new MatchException(null, null);
      }

      return var10000;
   }

   public int read(dev.tazzyronth.ui.toolkit.layout.ButtonNode.Variant variant) {
      int var10000;
      switch (variant) {
         case PRIMARY:
         case DANGER:
         case SUCCESS:
            var10000 = UiLayoutMath.lerpColor(this.close(variant), this.flush(variant), 0.5F);
            break;
         case SECONDARY:
         case GHOST:
            var10000 = dev.tazzyronth.ui.toolkit.core.UiPrimitives.init(this.init_JsonUtil().borderControl, 0.75F);
            break;
         default:
            throw new MatchException(null, null);
      }

      return var10000;
   }

   public int write(dev.tazzyronth.ui.toolkit.layout.ButtonNode.Variant variant) {
      int var10000;
      switch (variant) {
         case PRIMARY:
         case DANGER:
         case SUCCESS:
            var10000 = UiLayoutMath.lerpColor(this.flush(variant), -1, 0.18F);
            break;
         case SECONDARY:
         case GHOST:
            var10000 = this.init_JsonUtil().borderStrong;
            break;
         default:
            throw new MatchException(null, null);
      }

      return var10000;
   }

   public int update(dev.tazzyronth.ui.toolkit.layout.ButtonNode.Variant variant) {
      int var10000;
      switch (variant) {
         case PRIMARY:
            var10000 = init_I_I_ct_DataUtil(-2828, ThemePaletteManager.ColorRole.TEXT);
            break;
         case DANGER:
            var10000 = init_I_I_ct_DataUtil(-42406, ThemePaletteManager.ColorRole.DANGER);
            break;
         case SUCCESS:
            var10000 = init_I_I_ct_DataUtil(-4656181, ThemePaletteManager.ColorRole.SUCCESS);
            break;
         case SECONDARY:
         case GHOST:
            var10000 = this.load(UiTextStyleRole.read);
            break;
         default:
            throw new MatchException(null, null);
      }

      return var10000;
   }

   public int sync(dev.tazzyronth.ui.toolkit.layout.ButtonNode.Variant variant) {
      int var10000;
      switch (variant) {
         case PRIMARY:
            var10000 = init_I_I_ct_DataUtil(-2828, ThemePaletteManager.ColorRole.TEXT);
            break;
         case DANGER:
            var10000 = init_I_I_ct_DataUtil(-6521989, ThemePaletteManager.ColorRole.DANGER);
            break;
         case SUCCESS:
            var10000 = init_I_I_ct_DataUtil(-7821680, ThemePaletteManager.ColorRole.SUCCESS);
            break;
         case SECONDARY:
         case GHOST:
            var10000 = this.load(UiTextStyleRole.write);
            break;
         default:
            throw new MatchException(null, null);
      }

      return var10000;
   }

   private int load(OverlayActionButton.ButtonTone variant) {
      return this.close(this.init_ByteReader_StreamU_ByteReader_StreamU(variant));
   }

   public int load(OverlayActionButton.ButtonTone variant, boolean active) {
      if (variant == OverlayActionButton.ButtonTone.FILTER_ON) {
         return -9466369;
      } else if (variant == OverlayActionButton.ButtonTone.FILTER_OFF) {
         return -11117210;
      } else {
         return active
            ? this.load(this.init_ByteReader_StreamU_ByteReader_StreamU(variant))
            : this.read(this.init_ByteReader_StreamU_ByteReader_StreamU(variant));
      }
   }

   private int read(OverlayActionButton.ButtonTone variant) {
      return this.read(this.init_ByteReader_StreamU_ByteReader_StreamU(variant));
   }

   public int read(OverlayActionButton.ButtonTone variant, boolean active) {
      if (variant == OverlayActionButton.ButtonTone.FILTER_ON) {
         return -1;
      } else if (variant == OverlayActionButton.ButtonTone.FILTER_OFF) {
         return -4669753;
      } else {
         return active
            ? this.update(this.init_ByteReader_StreamU_ByteReader_StreamU(variant))
            : this.sync(this.init_ByteReader_StreamU_ByteReader_StreamU(variant));
      }
   }

   private int write(OverlayActionButton.ButtonTone variant) {
      return this.sync(this.init_ByteReader_StreamU_ByteReader_StreamU(variant));
   }

   private dev.tazzyronth.ui.toolkit.layout.ButtonNode.Variant init_ByteReader_StreamU_ByteReader_StreamU(OverlayActionButton.ButtonTone variant) {
      dev.tazzyronth.ui.toolkit.layout.ButtonNode.Variant var10000;
      switch (variant) {
         case PRIMARY:
            var10000 = dev.tazzyronth.ui.toolkit.layout.ButtonNode.Variant.PRIMARY;
            break;
         case SECONDARY:
            var10000 = dev.tazzyronth.ui.toolkit.layout.ButtonNode.Variant.SECONDARY;
            break;
         case GHOST:
            var10000 = dev.tazzyronth.ui.toolkit.layout.ButtonNode.Variant.GHOST;
            break;
         case DANGER:
            var10000 = dev.tazzyronth.ui.toolkit.layout.ButtonNode.Variant.DANGER;
            break;
         case SUCCESS:
            var10000 = dev.tazzyronth.ui.toolkit.layout.ButtonNode.Variant.SUCCESS;
            break;
         case FILTER_ON:
            var10000 = dev.tazzyronth.ui.toolkit.layout.ButtonNode.Variant.PRIMARY;
            break;
         case FILTER_OFF:
            var10000 = dev.tazzyronth.ui.toolkit.layout.ButtonNode.Variant.GHOST;
            break;
         default:
            throw new MatchException(null, null);
      }

      return var10000;
   }

   public int reset() {
      return this.init_JsonUtil().inputSurface;
   }

   public int start() {
      return this.init_JsonUtil().inputSurfaceFocused;
   }

   public int stop() {
      return this.init_JsonUtil().cardSurface;
   }

   public int next() {
      return this.init_JsonUtil().cardSurfaceElevated;
   }

   public int prev() {
      return init_I_I_ct_DataUtil(this.read(2308139), ThemePaletteManager.ColorRole.TOGGLE);
   }

   public int size() {
      return 905969664;
   }

   public int data() {
      return this.read(592139);
   }
}
