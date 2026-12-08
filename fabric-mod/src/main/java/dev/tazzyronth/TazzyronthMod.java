package dev.tazzyronth;

import dev.tazzyronth.accounts.ActiveAccountRouteState;
import dev.tazzyronth.commands.TazzyCommands;
import dev.tazzyronth.ipc.MultiDaemonManager;
import dev.tazzyronth.pilot.MultiPilotController;
import dev.tazzyronth.ui.MultiDisclaimerScreen;
import dev.tazzyronth.ui.MultiProximityAlertHandler;
import java.nio.file.Path;
import net.fabricmc.api.ClientModInitializer;
import net.fabricmc.fabric.api.client.event.lifecycle.v1.ClientLifecycleEvents;
import net.fabricmc.fabric.api.client.event.lifecycle.v1.ClientTickEvents;
import net.fabricmc.fabric.api.client.keymapping.v1.KeyMappingHelper;
import net.fabricmc.fabric.api.client.networking.v1.ClientPlayConnectionEvents;
import net.fabricmc.loader.api.FabricLoader;
import net.minecraft.client.KeyMapping;
import net.minecraft.client.Minecraft;
import org.lwjgl.glfw.GLFW;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

/**
 * Tazzyronth Fabric client mod entrypoint.
 */
public final class TazzyronthMod implements ClientModInitializer {
   public static final String MOD_ID = "tazzyronth";
   public static final Logger LOG = LoggerFactory.getLogger("Tazzyronth");

   private static KeyMapping openConsoleKey;

   public static Path configDir() {
      return FabricLoader.getInstance().getConfigDir().resolve(MOD_ID);
   }

   @Override
   public void onInitializeClient() {
      TazzyConfig.getGlobal();
      MultiProximityAlertHandler.install();
      TazzyCommands.register();

      openConsoleKey = KeyMappingHelper.registerKeyMapping(new KeyMapping(
         "key.tazzyronth.open_console",
         GLFW.GLFW_KEY_RIGHT_BRACKET,
         KeyMapping.Category.MISC
      ));

      ClientTickEvents.END_CLIENT_TICK.register(client -> {
         while (openConsoleKey.consumeClick()) {
            if (client.gui != null && client.gui.screen() == null) {
               MultiDisclaimerScreen.openOrGate(client, null);
            }
         }
         MultiPilotController.tick(client);
      });

      ClientPlayConnectionEvents.DISCONNECT.register((handler, client) ->
         MultiPilotController.stopPov(null)
      );

      ClientLifecycleEvents.CLIENT_STOPPING.register(client -> {
         try {
            MultiPilotController.stopPovSyncForShutdown();
            MultiDaemonManager.getInstance().shutdown();
         } catch (Throwable t) {
            LOG.warn("Error shutting down Tazzyronth sidecar: {}", t.getMessage());
         }
      });

      LOG.info("Tazzyronth initialized (MC 26.3)");
   }

   public static void openConsole(Minecraft mc) {
      if (mc != null && mc.gui != null) {
         MultiDisclaimerScreen.openOrGate(mc, mc.gui.screen());
      }
   }
}
