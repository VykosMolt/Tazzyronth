package dev.tazzyronth.ui.toolkit;

public final class UiTheme {
   private final UiColorScheme colors = new UiColorScheme();
   private final UiSpacingMetrics spacing = new UiSpacingMetrics();
   private final UiTypographyMetrics typography = new UiTypographyMetrics();

   public UiColorScheme colors() {
      return this.colors;
   }

   public void refresh() {
      this.colors.refresh();
   }
}
