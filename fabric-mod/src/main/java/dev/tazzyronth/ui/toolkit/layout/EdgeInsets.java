package dev.tazzyronth.ui.toolkit.layout;

public record EdgeInsets(int init_I, int load, int read, int write) {
   public static final EdgeInsets ZERO = new EdgeInsets(0, 0, 0, 0);

   public static EdgeInsets uniform(int value) {
      return new EdgeInsets(value, value, value, value);
   }

   public int init_I() {
      return this.init_I + this.read;
   }

   public int load() {
      return this.load + this.write;
   }

   public int read() {
      return this.init_I;
   }

   public int write() {
      return this.load;
   }

   public int right() {
      return this.read;
   }

   public int bottom() {
      return this.write;
   }
}
