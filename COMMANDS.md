# Commands

Every command is `tazzyronth [-c config.toml] <command> ...`, or the same with `tazzy` if you linked that name to the binary (see the README). Without `-c` the config is `$TAZZY_CONFIG`, or `config.toml` in the current directory. Paths in the config (database, socket, token cache) are relative to the directory you run in, so run everything from the data directory, or use the `tz` shell function from `contrib/desktop/tazzyronth.bash`, which does that for you.

There are two kinds of command. A few run on their own (starting the daemon, signing accounts in, the Prism wrapper). Everything else is a message to the running daemon over its control socket, and fails with "no daemon" if none is running. The dashboard sends the same messages, so anything below that the dashboard has a button for behaves the same in both places.

`<worker>` is a worker's `id` from the config. `<farm>` is a farm's `id`.

## Running the daemon

### `run`
Starts the daemon in the foreground: connects the workers, watches, sells, serves the dashboard. Stop it with `shutdown` or Ctrl+C. The systemd unit in `contrib/systemd/` runs exactly this.

### `serve [--data-dir <dir>] [--client-pid <pid>]`
How the Fabric mod starts the daemon as its sidecar. Without `-c`, it uses `<dir>/config.toml` and creates a default one if there is none (`--data-dir` defaults to `~/.local/share/tazzyronth`). With `--client-pid` it exits when that game process does, unless you detach it from the mod to keep it running. You won't normally type this.

### `restart`
Restarts the daemon in place, by the same binary on disk (so a rebuilt one takes over). Workers leave and join again.

### `restart <worker>`
Drops one worker's connection and lets it join again. Only for active workers.

### `shutdown`
Every worker leaves, then the daemon exits.

## Looking at things

### `status`
One line for the daemon (server, uptime, incidents, packet rate, loop lag, memory), then one line per worker: mode, route, connection, who is near, sneak, balance, next sale, takeover.

### `top`
The daemon's own resource use: memory, CPU, threads and which cores it's on, per-thread CPU, and the machine's load.

### `farms`
Each farm with its worker, its stage, when it last sold and when it sells next.

### `routes`
Each route: whether its last check passed, which address it left from, and the address it is pinned to.

### `guard`
What the protocol guard does (resource packs, transfers, sign editors, chat signing, one address per account) and, per worker, the server probes it has counted.

### `incidents`
Open incidents (failed routes, crash loops, overdue farms, players near), oldest first.

### `close <incident key>`
Closes an open incident (the key is the last column of `incidents`); the dashboard has a Close button on each. It only clears the notice and sends no alert. Nothing else changes: a route that is still failing stays FAILED in `routes` and on the worker, and the incident opens again the next time that problem starts (most are raised when something goes from fine to failing, not on every check; a failing preflight and a game playing outside its route are checked continuously, so closing those opens them again within a minute, with a new alert). A worker stopped by a crash loop still needs `resume`.

### `log [lines]`
The last `lines` events (default 30): connections, alerts, commands, sales, takeovers, pins.

### `locate <worker>`
Where a connected worker is (world, position), plus its recent chat, its scoreboard sidebar and what it last did.

### `dashboard`
Prints the dashboard's address with its key, e.g. `http://127.0.0.1:18421/?key=...`. Open that; the key is what lets the page in. Needs `[dashboard] listen` in the config, and a daemon that has started once (it writes the key).

## The server

### `server`
Shows the server address and what it resolved to.

### `server <address>`
Moves the whole fleet: every worker leaves, the new address is saved to the config, and they join the new server. With no daemon running it just rewrites `server = ...` in the config.

## Workers

### `pause <worker>` (also `stop`)
Takes the worker offline and keeps it there until `resume`. Survives restarts.

### `resume <worker>` (also `start`)
Brings a paused worker back, and clears a crash-loop stop.

### `takeover <worker>`
For playing the account yourself. The worker finishes any menu it's in, leaves, and is reserved for you: nothing reconnects it until `release`. If `[takeover] launch_cmd` is set, your client is launched (Prism, for example). The reply says which address your game will leave from.

### `release <worker> [--force]`
Gives the account back to its worker. It refuses while your game still looks online: the player in another worker's tab list, a game client of that player running on this machine, or a process matching `running_marker`. `--force` skips those checks. Release also pins the account again (see `unpin`). A worker you had paused before the takeover stays paused.

### `sneak <worker> [on|off]`
Keeps the worker crouched while idle. Without on/off it toggles. It still stands up to use a spawner's menu.

### `exec <worker> <command>`
Sends one chat command as the worker (`exec alt-01 /bal`, with or without the slash) and prints what came back in chat within two seconds. Waits for any menu the worker is in to finish first.

### `complete <worker> <text>`
Asks the server for its tab completion of `text`, without running anything. Mind the trailing space: `complete alt-01 "rtp "` lists rtp's arguments.

### `refresh [worker]`
Checks and renews account tokens now, for one worker or all of them. It also runs on its own every `token_refresh_hours`.

## Pinning manual play

A worker always leaves through its route's pinned address. These two commands decide how your own game of that account leaves when you start it from Prism through `play`. They take a worker id or a player name, and also work for players listed only as `[[client]]`.

### `unpin <worker or player>`
From the next launch, the game leaves from this machine's own network instead of the route. If a pinned game of that player is running right now, that game is closed first by killing its network namespace, so that session never shows this machine's address. Start it again from Prism to play unpinned. If the cut fails, nothing changes. `release` pins a worker again.

### `pin <worker or player>`
Undoes `unpin`: the next game goes through the route again. A game already running is left alone.

## Farms

### `collect <farm> [--in <duration>]`
Queues the farm's sale now, or after a delay (`--in 5m`, `30s`, `1h30m`). Also clears a "needs operator" stop.

### `inspect <farm>`
Walks the farm's menus without the final click and saves what it saw to `fixtures/`, so you can check an adapter against the real server.

### `approve <farm> [--reset]`
Same walk, and what it saw becomes the approved fingerprint that later sales must match. `--reset` starts the fingerprint over instead of narrowing the old one.

## Routes and addresses

### `accept-route <route>`
Forgets a route's pinned address and checks it again: whatever it reports now becomes the pin. Use it after you deliberately move a route to another exit. Only for routes in the config file.

### `set-route <worker> <route, relay or proxy>`
Changes the IP an account leaves from. The target is a `[[route]]` id from the config, a relay from your list (by its id, like `se-sto-001`), a Mullvad relay name (`se-sto-wg-001`), or a proxy (`socks5://host:port`, `host:port`). A relay or proxy is looked up first. With `unique_egress` on (the default) its exit address must not belong to another account (a worker, a `[[client]]`, a mod account), its /24 or /48, or this machine, or nothing changes; a route in the config whose exit has never been seen is refused too. Then a `[[route]]` pinned to that exit is added to the config, the worker (and a `[[client]]` of the same player) is pointed at it, and the daemon restarts, so every account reconnects. The dashboard's "Change IP…" button on each account does the same. Refused while a probe runs.

### `forget-egress <address>`
Removes an address from the record of which account used it, so another account may use it. Normally each address (and its /24 or /48) belongs to the first account that used it, for good.

## Relay probe

The probe tests proxies from your list: which ones reach the server quickly, have an exit nobody else uses, and actually let an account join. The list is `relays.txt` beside the database. Edit it in the dashboard's Relays tab (paste it, or import a file), or by hand. One relay per line: `socks5://[user:pass@]host:port`, `host:port` (SOCKS5), or a Mullvad relay name like `se-sto-wg-001`. Only SOCKS5 proxies count: a game connection cannot go through anything else, so `http://` and `socks4://` lines are skipped. A line can carry other text; lines from TOML, a Markdown table or notes are fine as they are.

### `probe list`
The relays in the list with each one's last result.

### `probe run <worker> [options]`
Tests the relays with that worker's account. If the worker is online it is paused for the probe and resumed when it ends (unless you took it over meanwhile). If the daemon is restarted or shut down during a probe, the test daemon is ended and the worker is set back to active; after a crash the worker stays paused until you resume it. Every exit a live test joins from counts as used by that account, like any other login, so no other account will get it. First every relay is timed connecting to the server and its exit is looked up. Relays that already carry a route, have no exit address, or share an address or prefix with another account or with this machine are skipped. The rest are tried fastest first: the account joins the server through the relay in a separate throwaway daemon (its own database and token copy, no webhook) and has to stay connected. It stops at the first pass; `set-route <worker> <relay>` (or "Use for" on the dashboard) puts the account on it. From the CLI it follows the log until done; the dashboard shows the same log.

| option | |
|---|---|
| `-r, --relay <id>` | only this relay (repeatable); also retests one recorded as blocked |
| `-n, --max <n>` | at most n live tests |
| `--max-ping <ms>` | skip relays slower than this to the server |
| `--all` | keep going after a pass |
| `--retest` | also try relays recorded as blocked |
| `--dry-run` | time and rank only, join nothing |
| `--hold <s>` | how long the account must stay connected to pass (default 6) |

Results go to `probes.jsonl` beside the database: PASS, BLOCKED (the server refused the address), REJECTED, ROUTE_FAILED, TIMEOUT or ERROR.

### `probe status`
The running (or last) probe's log.

### `probe stop`
Stops after the relay being tested.

## Accounts

### `add-account <worker> <email> <route>`
Signs a Microsoft account in with a device code (open the link, type the code) and appends a `[[worker]]` for it on that route. Restart the daemon to bring it online.

### `login <worker or email>`
Signs an account in again when its tokens stopped working. For an account taken from Prism or Modrinth App, sign it in there first; this copies the fresh tokens.

### `import-prism [<player>... | --all]`
Without arguments, lists the Microsoft accounts signed in to Prism Launcher and which already have a worker. With names, gives each a worker on a free route, using Prism's tokens (no browser). `--all` takes every account that has no worker and isn't on `ignore_players`. Prism's own files are only read.

### `import-modrinth [<player>... | --all]`
The same for Modrinth App.

## Games from Prism

### `play [--player <name>] -- <game command>`
The wrapper that makes a game leave through its account's route. Set it once in Prism: Settings → Custom commands → Wrapper command:

    tazzyronth -c /home/you/.local/share/tazzyronth/config.toml play --

It reads which player Prism is launching, finds that player's route (its worker's, or its `[[client]]`'s), checks the route's exit against its pin, and starts the game in a network namespace (pasta) whose only way out is that route. If the check fails, the game doesn't start and you get a desktop notification. A player with no route, or one you unpinned, starts the way Prism would start it. A pinned game needs `pasta` and `setpriv` (util-linux), and relay routes also `bin/hev-socks5-tunnel` beside the config. The game ends with its namespace, so Prism's Kill button ends it.

## Other

### `critical <message>`
Sends a CRITICAL alert with your message: Discord, with the mention, and the alarm command.

### `backup <path>`
Writes a consistent copy of the state database to `path`. Daily copies also go to `backups/` on their own (`backup_keep`).
