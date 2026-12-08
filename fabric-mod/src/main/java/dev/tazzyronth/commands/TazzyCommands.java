package dev.tazzyronth.commands;

import com.google.gson.JsonArray;
import com.google.gson.JsonElement;
import com.google.gson.JsonObject;
import com.mojang.brigadier.arguments.StringArgumentType;
import dev.tazzyronth.TazzyChat;
import dev.tazzyronth.TazzyConfig;
import dev.tazzyronth.accounts.ActiveAccountRouteState;
import dev.tazzyronth.accounts.MinecraftAccountSwitcher;
import dev.tazzyronth.ipc.MultiDaemonManager;
import dev.tazzyronth.pilot.MultiPilotController;
import dev.tazzyronth.ui.AccountsScreen;
import dev.tazzyronth.ui.MultiDisclaimerScreen;
import java.util.List;
import java.util.concurrent.CompletableFuture;
import net.fabricmc.fabric.api.client.command.v2.ClientCommandRegistrationCallback;
import net.fabricmc.fabric.api.client.command.v2.ClientCommands;
import net.minecraft.client.Minecraft;

/**
 * Fabric client commands (`/tazzy` and `/account`) for managing the Tazzyronth swarm,
 * color themes, POV piloting, and account vault.
 */
public final class TazzyCommands {
   private TazzyCommands() {
   }

   public static void register() {
      ClientCommandRegistrationCallback.EVENT.register((dispatcher, registryAccess) -> {
         dispatcher.register(ClientCommands.literal("tazzy")
            .executes(ctx -> {
               Minecraft mc = Minecraft.getInstance();
               mc.execute(() -> MultiDisclaimerScreen.openOrGate(mc, mc.gui != null ? mc.gui.screen() : null));
               return 1;
            })
            .then(ClientCommands.literal("open").executes(ctx -> {
               Minecraft mc = Minecraft.getInstance();
               mc.execute(() -> MultiDisclaimerScreen.openOrGate(mc, mc.gui != null ? mc.gui.screen() : null));
               return 1;
            }))
            .then(ClientCommands.literal("theme")
               .executes(ctx -> {
                  String next = TazzyConfig.getGlobal().cycleAccentHex();
                  TazzyChat.sendPrefixed("§aAccent color set to §f" + next);
                  return 1;
               })
               .then(ClientCommands.argument("hex", StringArgumentType.greedyString())
                  .executes(ctx -> {
                     String raw = StringArgumentType.getString(ctx, "hex").trim();
                     if ("reset".equalsIgnoreCase(raw) || "default".equalsIgnoreCase(raw)) {
                        String applied = TazzyConfig.getGlobal().applyAccentHex(TazzyConfig.DEFAULT_ACCENT_HEX);
                        TazzyChat.sendPrefixed("§aAccent color reset to §f" + applied);
                        return 1;
                     }
                     String applied = TazzyConfig.getGlobal().applyAccentHex(raw);
                     if (applied == null) {
                        TazzyChat.sendPrefixed("§cInvalid hex color. Use §f/tazzy theme #RRGGBB §cor §f/tazzy theme reset");
                        return 0;
                     }
                     TazzyChat.sendPrefixed("§aAccent color set to §f" + applied);
                     return 1;
                  })))
            .then(ClientCommands.literal("status").executes(ctx -> {
               MultiDaemonManager mgr = MultiDaemonManager.getInstance();
               if (!mgr.isConnected()) {
                  String gw = ActiveAccountRouteState.getInstance().statusBanner();
                  String suffix = gw.isBlank() ? "" : " §7| " + gw;
                  TazzyChat.sendPrefixed("§7Daemon not connected (0 active bots)." + suffix);
                  return 1;
               }
               CompletableFuture.supplyAsync(() -> {
                  try {
                     return mgr.multiRoster();
                  } catch (Exception e) {
                     throw new RuntimeException(e);
                  }
               }, MultiDaemonManager.backgroundExecutor()).whenComplete((res, err) -> {
                  if (err != null || res == null) {
                     TazzyChat.sendPrefixed("§cStatus failed: §f" + (err != null ? err.getMessage() : "empty"));
                     return;
                  }
                  int online = res.has("online") ? res.get("online").getAsInt() : 0;
                  int total = res.has("bots") && res.get("bots").isJsonArray() ? res.getAsJsonArray("bots").size() : 0;
                  String pov = MultiPilotController.isActive() ? " §b| POV: §f" + MultiPilotController.activePlayerName() : "";
                  String gw = ActiveAccountRouteState.getInstance().statusBanner();
                  String gwPart = gw.isBlank() ? "" : " §7| " + gw;
                  TazzyChat.sendPrefixed("§aSwarm: §f" + online + "§7/§f" + total + "§7 online" + pov + gwPart);
               });
               return 1;
            }))
            .then(ClientCommands.literal("stop")
               .executes(ctx -> {
                  CompletableFuture.runAsync(() -> {
                     try {
                        MultiDaemonManager.getInstance().multiStop(List.of());
                     } catch (Exception e) {
                        throw new RuntimeException(e);
                     }
                  }, MultiDaemonManager.backgroundExecutor()).whenComplete((r, e) ->
                     TazzyChat.sendPrefixed(e != null ? "§cStop failed: §f" + e.getMessage() : "§aStopped all dynamic swarm bots.")
                  );
                  return 1;
               })
               .then(ClientCommands.argument("bot", StringArgumentType.word())
                  .executes(ctx -> {
                     String bot = StringArgumentType.getString(ctx, "bot");
                     CompletableFuture.runAsync(() -> {
                        try {
                           MultiDaemonManager.getInstance().multiStop(List.of(bot));
                        } catch (Exception e) {
                           throw new RuntimeException(e);
                        }
                     }, MultiDaemonManager.backgroundExecutor()).whenComplete((r, e) ->
                        TazzyChat.sendPrefixed(e != null ? "§cStop failed: §f" + e.getMessage() : "§aStopped bot §f" + bot)
                     );
                     return 1;
                  })))
            .then(ClientCommands.literal("say")
               .then(ClientCommands.argument("message", StringArgumentType.greedyString())
                  .executes(ctx -> {
                     String msg = StringArgumentType.getString(ctx, "message");
                     CompletableFuture.runAsync(() -> {
                        try {
                           MultiDaemonManager.getInstance().multiBroadcast(msg, List.of(), 0, true);
                        } catch (Exception e) {
                           throw new RuntimeException(e);
                        }
                     }, MultiDaemonManager.backgroundExecutor()).whenComplete((r, e) ->
                        TazzyChat.sendPrefixed(e != null ? "§cBroadcast failed: §f" + e.getMessage() : "§aBroadcast sent.")
                     );
                     return 1;
                  })))
            .then(ClientCommands.literal("pov")
               .executes(ctx -> {
                  if (MultiPilotController.isActive()) {
                     TazzyChat.sendPrefixed("§aPOV active on §f" + MultiPilotController.activePlayerName() + "§7. Use §f/tazzy pov stop §7to exit.");
                  } else {
                     TazzyChat.sendPrefixed("§7POV inactive. Use §f/tazzy pov <bot>§7.");
                  }
                  return 1;
               })
               .then(ClientCommands.literal("stop").executes(ctx -> {
                  MultiPilotController.stopPov("POV stopped.");
                  return 1;
               }))
               .then(ClientCommands.argument("bot", StringArgumentType.word())
                  .executes(ctx -> {
                     String bot = StringArgumentType.getString(ctx, "bot");
                     if ("stop".equalsIgnoreCase(bot)) {
                        MultiPilotController.stopPov("POV stopped.");
                     } else {
                        MultiPilotController.startPovAsync(bot);
                     }
                     return 1;
                  })))
         );

         dispatcher.register(ClientCommands.literal("account")
            .executes(ctx -> {
               Minecraft mc = Minecraft.getInstance();
               mc.execute(() -> {
                  if (mc.gui != null) {
                     mc.gui.setScreen(new AccountsScreen(mc.gui.screen()));
                  }
               });
               return 1;
            })
            .then(ClientCommands.literal("open").executes(ctx -> {
               Minecraft mc = Minecraft.getInstance();
               mc.execute(() -> {
                  if (mc.gui != null) {
                     mc.gui.setScreen(new AccountsScreen(mc.gui.screen()));
                  }
               });
               return 1;
            }))
            .then(ClientCommands.literal("list").executes(ctx -> {
               CompletableFuture.supplyAsync(() -> {
                  try {
                     MultiDaemonManager mgr = MultiDaemonManager.getInstance();
                     mgr.ensureConnected();
                     return mgr.accountList();
                  } catch (Exception e) {
                     throw new RuntimeException(e);
                  }
               }, MultiDaemonManager.backgroundExecutor()).whenComplete((res, err) -> {
                  if (err != null || res == null) {
                     TazzyChat.sendPrefixed("§cFailed listing accounts: §f" + (err != null ? err.getMessage() : "empty"));
                     return;
                  }
                  JsonArray arr = res.has("accounts") && res.get("accounts").isJsonArray() ? res.getAsJsonArray("accounts") : new JsonArray();
                  StringBuilder sb = new StringBuilder("§aAccounts (§f").append(arr.size()).append("§a): ");
                  int i = 0;
                  for (JsonElement el : arr) {
                     if (el.isJsonObject()) {
                        JsonObject o = el.getAsJsonObject();
                        if (i++ > 0) sb.append("§7, ");
                        sb.append("§f").append(o.has("username") ? o.get("username").getAsString() : o.get("id").getAsString());
                     }
                  }
                  TazzyChat.sendPrefixed(sb.toString());
               });
               return 1;
            }))
            .then(ClientCommands.literal("restore").executes(ctx -> {
               MinecraftAccountSwitcher.restoreDefaultAccountAsync().whenComplete((res, err) ->
                  TazzyChat.sendPrefixed(err != null ? "§cRestore failed: §f" + err.getMessage() : "§a" + res.message())
               );
               return 1;
            }))
            .then(ClientCommands.literal("switch")
               .then(ClientCommands.argument("account", StringArgumentType.word())
                  .executes(ctx -> {
                     String acc = StringArgumentType.getString(ctx, "account");
                     MinecraftAccountSwitcher.switchToAccountAsync(acc).whenComplete((res, err) ->
                        TazzyChat.sendPrefixed(err != null ? "§cSwitch failed: §f" + err.getMessage() : (res.ok() ? "§a" : "§c") + res.message())
                     );
                     return 1;
                  })))
         );
      });
   }
}
