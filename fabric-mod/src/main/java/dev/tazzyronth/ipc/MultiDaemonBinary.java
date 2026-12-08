package dev.tazzyronth.ipc;

import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.AtomicMoveNotSupportedException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardCopyOption;
import java.nio.file.attribute.PosixFilePermission;
import java.security.DigestInputStream;
import java.security.MessageDigest;
import java.security.NoSuchAlgorithmException;
import java.util.EnumSet;
import java.util.Locale;
import java.util.Set;
import java.util.UUID;

/**
 * Resolves, extracts, and SHA-256 verifies the bundled {@code tazzyronth} Rust daemon binary
 * for the current host OS and CPU architecture (or uses an explicit binary override).
 */
public final class MultiDaemonBinary {
   public static final String OVERRIDE_PROPERTY = "tazzyronth.binary";
   public static final String OVERRIDE_ENV = "TAZZY_BIN";

   private static final Set<PosixFilePermission> OWNER_EXEC = EnumSet.of(
      PosixFilePermission.OWNER_READ,
      PosixFilePermission.OWNER_WRITE,
      PosixFilePermission.OWNER_EXECUTE
   );
   private static final Set<PosixFilePermission> OWNER_DIR = EnumSet.of(
      PosixFilePermission.OWNER_READ,
      PosixFilePermission.OWNER_WRITE,
      PosixFilePermission.OWNER_EXECUTE
   );

   private MultiDaemonBinary() {
   }

   public static String hostPlatformTag() {
      String os = System.getProperty("os.name", "").toLowerCase(Locale.ROOT);
      String arch = System.getProperty("os.arch", "").toLowerCase(Locale.ROOT);
      String osTag = os.contains("win") ? "windows" : (os.contains("mac") ? "macos" : "linux");
      String archTag = (arch.contains("aarch64") || arch.contains("arm64")) ? "aarch64" : "x86_64";
      return osTag + "-" + archTag;
   }

   private static String exeName() {
      return System.getProperty("os.name", "").toLowerCase(Locale.ROOT).contains("win") ? "tazzyronth.exe" : "tazzyronth";
   }

   public static String binaryResourcePath() {
      return "/tazzyronth/bin/" + hostPlatformTag() + "/" + exeName();
   }

   public static String sha256ResourcePath() {
      return binaryResourcePath() + ".sha256";
   }

   public static String expectedSha256() throws IOException {
      String shaRes = sha256ResourcePath();
      try (InputStream in = MultiDaemonBinary.class.getResourceAsStream(shaRes)) {
         if (in == null) {
            throw new IOException(
               "Bundled Tazzyronth daemon manifest not found for " + hostPlatformTag()
                  + " (" + shaRes + "). Build daemon/ locally or set -D" + OVERRIDE_PROPERTY + "=/path/to/tazzyronth."
            );
         }
         String raw = new String(in.readAllBytes(), StandardCharsets.UTF_8).trim();
         String hex = raw.split("\\s+")[0].toLowerCase(Locale.ROOT);
         if (hex.length() != 64 || !hex.matches("[0-9a-f]{64}")) {
            throw new IOException("Malformed SHA-256 manifest in " + shaRes + ": " + raw);
         }
         return hex;
      }
   }

   public static Path resolveOrExtract(Path dataDir) throws IOException {
      String override = System.getProperty(OVERRIDE_PROPERTY);
      if (override == null || override.isBlank()) {
         override = System.getenv(OVERRIDE_ENV);
      }
      if (override != null && !override.isBlank()) {
         Path custom = Path.of(override).toAbsolutePath().normalize();
         if (!Files.isRegularFile(custom)) {
            throw new IOException("Configured Tazzyronth binary does not exist: " + custom);
         }
         if (!Files.isExecutable(custom)) {
            throw new IOException("Configured Tazzyronth binary is not executable: " + custom);
         }
         return custom;
      }

      String expected = expectedSha256();
      Path binDir = dataDir.toAbsolutePath().normalize().resolve("bin");
      Files.createDirectories(binDir);
      trySetPosixPermissions(binDir, OWNER_DIR);

      String binName = exeName();
      Path target = binDir.resolve(binName);
      if (Files.isRegularFile(target) && expected.equals(sha256File(target))) {
         trySetPosixPermissions(target, OWNER_EXEC);
         return target;
      }

      String binRes = binaryResourcePath();
      Path tmp = binDir.resolve("." + binName + "-" + UUID.randomUUID() + ".tmp");
      try (InputStream rawIn = MultiDaemonBinary.class.getResourceAsStream(binRes)) {
         if (rawIn == null) {
            throw new IOException(
               "Bundled Tazzyronth daemon binary not found for " + hostPlatformTag()
                  + " (" + binRes + "). Set -D" + OVERRIDE_PROPERTY + "=/path/to/tazzyronth."
            );
         }
         MessageDigest md = newSha256();
         try (DigestInputStream din = new DigestInputStream(rawIn, md);
              OutputStream out = Files.newOutputStream(tmp)) {
            byte[] buf = new byte[65536];
            int n;
            while ((n = din.read(buf)) > 0) {
               out.write(buf, 0, n);
            }
         }
         String actual = toHex(md.digest());
         if (!expected.equals(actual)) {
            throw new IOException("SHA-256 mismatch extracting tazzyronth: expected " + expected + ", got " + actual);
         }
         trySetPosixPermissions(tmp, OWNER_EXEC);
         try {
            Files.move(tmp, target, StandardCopyOption.REPLACE_EXISTING, StandardCopyOption.ATOMIC_MOVE);
         } catch (AtomicMoveNotSupportedException ignored) {
            Files.move(tmp, target, StandardCopyOption.REPLACE_EXISTING);
         }
         trySetPosixPermissions(target, OWNER_EXEC);
         return target;
      } catch (Throwable t) {
         Files.deleteIfExists(tmp);
         if (t instanceof IOException io) {
            throw io;
         }
         throw new IOException("Failed extracting tazzyronth sidecar", t);
      }
   }

   public static String sha256File(Path path) throws IOException {
      MessageDigest md = newSha256();
      try (InputStream in = Files.newInputStream(path)) {
         byte[] buf = new byte[65536];
         int n;
         while ((n = in.read(buf)) > 0) {
            md.update(buf, 0, n);
         }
      }
      return toHex(md.digest());
   }

   private static void trySetPosixPermissions(Path path, Set<PosixFilePermission> perms) {
      try {
         Files.setPosixFilePermissions(path, perms);
      } catch (UnsupportedOperationException | IOException ignored) {
         path.toFile().setExecutable(true, true);
      }
   }

   private static MessageDigest newSha256() {
      try {
         return MessageDigest.getInstance("SHA-256");
      } catch (NoSuchAlgorithmException e) {
         throw new IllegalStateException("SHA-256 unavailable", e);
      }
   }

   private static String toHex(byte[] bytes) {
      StringBuilder sb = new StringBuilder(bytes.length * 2);
      for (byte b : bytes) {
         sb.append(Character.forDigit((b >>> 4) & 0xF, 16));
         sb.append(Character.forDigit(b & 0xF, 16));
      }
      return sb.toString();
   }
}
