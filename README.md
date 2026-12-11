# Tazzyronth

Tazzyronth keeps a set of Minecraft 26.3 accounts online without a game client. Each account is a headless bot inside one Rust daemon (built on [Azalea](https://github.com/azalea-rs/azalea)), and each one leaves through its own proxy and its own IP address. The daemon watches who comes near, works container menus such as a spawner's sell screen, and pings you on Discord when something needs you. When you want to play one of the accounts yourself, its bot steps aside and the game you start from Prism goes out through the same address the bot used.

There is also a Fabric mod for 26.3: switching accounts inside the game, taking over a bot's view, looking into bots' containers. The daemon doesn't need it.

It started as a private AFK tool and became this after it absorbed a rewrite of the AUTISM client's multi-account system.

## What it does

**One address per account.** Every account gets a route: a SOCKS5 or HTTP proxy, or this machine's own connection. Before anything connects, the route's exit address is checked against the one it is pinned to (set in the config, or recorded the first time the route is seen). With `unique_egress` on (the default), an address and its whole /24 or /48 belong to the first account that used it, and no other account will ever connect from them. When a check fails, the accounts on that route go offline rather than out some other way.

**Playing an account yourself.** `takeover` reserves the account for you. With Prism's wrapper command set to `tazzyronth play --`, the game you launch runs in a network namespace whose only way out is that account's route. From the dashboard you can unpin an account to play it from your own connection instead. If its pinned game is running when you do that, that game is closed first, so the session never shows your real address. `release` hands the account back to its bot, pinned again.

**Finding relays that work.** Servers block some proxy ranges. Paste or import a list of proxies into the dashboard (SOCKS5 URLs, `host:port`, or Mullvad relay names), pick an idle account, and the probe ranks them by latency to the server. It drops any whose exit collides with an address that's already taken, then has the account join for real through each one, inside a separate throwaway daemon. A relay that passes can be given to the account with one click, which pins its exit and saves it to the config. "Change IP…" on an account does the same for any relay, proxy or route you pick.

**Watching and farming.** Proximity alerts with distance, height and approach speed. Menu adapters that check what they're about to click before clicking (see `examples/smart-spawner.toml`). Balance tracking, Discord alerts, and one-off commands or tab completion as any account.

**Accounts.** Microsoft sign-in with a device code, or tokens borrowed read-only from Prism Launcher or Modrinth App, so no browser is needed. Tokens are sealed with `systemd-creds` where it exists, otherwise with an AES-256-GCM key file only you can read.

**A dashboard.** A page on localhost, behind a key: accounts, farms, routes, pins, the relay probe, incidents and a log.

Every command is listed in [COMMANDS.md](COMMANDS.md).

## Building

You need Rust through rustup (it fetches the nightly pinned in `daemon/rust-toolchain.toml`), clang, and the [wild](https://github.com/davidlattimore/wild) linker, which `daemon/.cargo/config.toml` links with. The mod needs Java 25.

```sh
cd daemon
cargo test
cargo clippy --all-targets -- -D warnings
cargo build --release          # target/release/tazzyronth

cd ../fabric-mod
./gradlew jar                  # build/libs/tazzyronth-0.1.0-mc26.3.jar, daemon included
```

Put the binary on your PATH as `tazzyronth`; `ln -s tazzyronth ~/.local/bin/tazzy` adds `tazzy` as a shorter name for it, which takes every command the same way.

`./gradlew jar -PtazzyronthBin=/path/to/tazzyronth` bundles a daemon you built already, and `-PskipDaemon=true` leaves it out.

Release binaries target baseline x86-64, carry aws-lc statically, and run on glibc 2.34 or newer.

## Running

```sh
mkdir -p ~/.local/share/tazzyronth
cp config.example.toml ~/.local/share/tazzyronth/config.toml
chmod 600 ~/.local/share/tazzyronth/config.toml     # it can hold your webhook
cd ~/.local/share/tazzyronth
tazzyronth run
```

Fill in the server, your routes and your workers first; `config.example.toml` explains each part. Once it runs, `tazzyronth dashboard` prints the address of the page, and every other command talks to the running daemon: `tazzyronth status`, `takeover <worker>`, `unpin <worker>`, `probe run <worker>` and so on.

For Prism, set Settings → Custom commands → Wrapper command to

```
tazzyronth -c /home/you/.local/share/tazzyronth/config.toml play --
```

Pinned games run under [pasta](https://passt.top) and `setpriv` from util-linux. Relay routes also need [hev-socks5-tunnel](https://github.com/heiher/hev-socks5-tunnel) at `bin/hev-socks5-tunnel` next to the config.

`contrib/` holds a systemd user unit, a desktop launcher, shell functions (`tz status`, `tzprobe`, ...) and two Mullvad helpers: a preflight check and a route generator. All of it is optional.

## State of things

Linux on x86-64 is what gets used and tested. There's some groundwork for macOS and Windows, but neither is finished. The dashboard works but isn't pretty yet.

## Layout

```
daemon/        the Rust daemon: bots, routes, the gateway the mod uses, the dashboard
fabric-mod/    the 26.3 Fabric mod
contrib/       systemd unit, desktop launcher, shell functions, Mullvad helpers
examples/      menu adapter examples
tests/         end-to-end test against a local server, plus stand-in SOCKS5, webhook and RCON
```

## License

MIT
