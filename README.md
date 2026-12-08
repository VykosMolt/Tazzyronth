# Tazzyronth

**A headless Minecraft 26.3 fleet orchestrator, encrypted account vault, IP-isolated proxy gateway, remote/shared container console, and in-world POV controller** — combining a portable Rust/[Azalea](https://github.com/azalea-rs/azalea) daemon with a companion Fabric mod (Java 25, Minecraft 26.3).

> **Origin:** Tazzyronth came to be first as an automated Rust protocol-based AFK & fleet management system, and later evolved by combining it with a ground-up revamp of AUTISM Client's multi-account and fleet control system into a standalone public project.

---

## Features

- **Headless Rust Fleet Daemon (`daemon/`):**
  - Built on Azalea (Minecraft Java **26.3**) + Tokio + bundled SQLite (WAL) + static `aws-lc-rs`.
  - Runs either **auto-managed as a sidecar** by the Fabric mod or **standalone 24/7** via CLI, optional systemd user service, or loopback web dashboard (`127.0.0.1` with bearer token — a full webapp UI redesign is planned next).
  - **Encrypted Account Vault:** Supports Microsoft OAuth2 + PKCE, Prism Launcher (native Linux, Flatpak, macOS, Windows), Modrinth App (native Linux, Flatpak, macOS, Windows, and custom storage dirs), Session tokens, Cracked/offline, Generated, and TheAltening accounts — via both 1-click UI buttons and headless CLI (`import-prism`, `import-modrinth`). Uses `systemd-creds --user` when available on Linux and transparently falls back to an owner-only (`0600`) AES-256-GCM keyfile on any non-systemd distribution.
  - **Generic Network & Proxy Routing (No Distro or VPN Lock-In):** Works out of the box with `direct` connections, arbitrary `socks5://[user:pass@]host:port`, and `http://[user:pass@]host:port` proxies — plus optional per-account exit-IP pinning (`expect` / `expect_fallback`), `/24` IPv4 & `/48` IPv6 egress prefix tracking, and remote-DNS (`ATYP=3`) isolation.
  - **Automation & Telemetry:** Content-verified container menu adapters (`examples/smart-spawner.toml`), scheduled tasks, proximity alerts with hysteresis, economy/balance tracking, Discord webhook notifications, Auto-Login/Register, Auto-Accept & responders, packet policies, quick actions, and a headless step macro engine.
- **In-Game Fabric Companion Mod (`fabric-mod/`):**
  - **Custom SDF/MSDF UI with Hex Accent Picker:** Defaults to muted Tazzyronth reddish-purple-pink (`#A84A70`) with quick swatches and direct hex input in both the web dashboard and in-game UI (`/tazzy theme #RRGGBB` or `/tazzy theme reset`).
  - **Live In-Game Account Switching & Fail-Closed Gateway:** Switch accounts from the Multiplayer screen or in-game without restarting Minecraft; all Netty connections, Authlib calls, skin downloads, resource packs, server pings, and Realms traffic route cleanly through the active account's gateway socket with zero local DNS leaks.
  - **In-World POV ("Become Bot"):** Seamlessly take first-person camera, look, movement, chat, and interaction control of any loaded swarm bot (`F9` or `/tazzy pov stop` to exit).
  - **Remote & Shared Container GUI:** Inspect and interact with bot inventories across 18 vanilla container types, plus a human Map Viewer and proximity HUD toast alerts.
  - **Client Commands:** `/tazzy` (`open`, `theme`, `status`, `stop`, `say`, `pov`) and `/account` (`open`, `list`, `switch`, `restore`), plus the `[` / `]` (`Right Bracket`) hotkey.

---

## Requirements & Portability

- **Minecraft:** Java Edition `26.3` with **Fabric Loader `>=0.19.5`**, **Fabric API `>=0.165.0+26.3`**, and **Java 25**.
- **Linux Distro Support:** Works on **any modern Linux `x86_64` distribution** (Ubuntu 22.04+, Debian 12+, Fedora 36+, Arch, NixOS, SteamOS, Mint, non-systemd distros). Release binaries statically link `aws-lc-sys` and SQLite, compile for baseline `x86-64`, and cap glibc symbol versions at `GLIBC <= 2.34`.
- **Network Agnostic:** No specific VPN provider is required (`direct`, generic `socks5://`, and `http://` proxies are first-class). Optional Mullvad helper scripts live separately under [`contrib/mullvad/`](contrib/mullvad/README.md).
- **Platform Status:** Primary tested target is **Linux `x86_64`** (with macOS/BSD Unix-socket and Windows/macOS path scaffolding in place; full native Windows IPC transport & prebuilt multi-OS binaries are on the roadmap).

---

## Building & Testing

Install **Java 25** and **Rust** (`rustup`; [`daemon/rust-toolchain.toml`](daemon/rust-toolchain.toml) pins the nightly toolchain required by Azalea).

```bash
# 1. Run Rust daemon unit tests (110 tests) and clippy linter
(cd daemon && cargo test && cargo clippy --all-targets -- -D warnings)

# 2. Build the Fabric mod JAR (automatically builds and bundles the Rust daemon)
(cd fabric-mod && ./gradlew jar)
# Output: fabric-mod/build/libs/tazzyronth-0.1.0-mc26.3.jar
```

To use a custom/prebuilt daemon binary instead of compiling Rust during Gradle packaging:

```bash
(cd fabric-mod && ./gradlew jar -PtazzyronthBin=/path/to/tazzyronth)
```

---

## Running Standalone (24/7 Headless Daemon)

```bash
mkdir -p ~/.local/share/tazzyronth
cp config.example.toml ~/.local/share/tazzyronth/config.toml
chmod 600 ~/.local/share/tazzyronth/config.toml

# Build and run directly (no systemd required)
(cd daemon && cargo build --release --bin tazzyronth)
./daemon/target/release/tazzyronth -c ~/.local/share/tazzyronth/config.toml run

# Print the authenticated loopback web dashboard URL
./daemon/target/release/tazzyronth -c ~/.local/share/tazzyronth/config.toml dashboard
```

Optional Linux systemd service and desktop launcher templates are provided in [`contrib/systemd/`](contrib/systemd/) and [`contrib/desktop/`](contrib/desktop/).

---

## Repository Layout

```text
tazzyronth/
  daemon/             # Rust Azalea MC 26.3 fleet, vault, proxy gateway, automation & web daemon
  fabric-mod/         # MC 26.3 Fabric companion mod (SDF/MSDF UI, accounts, gateway, POV, commands)
  config.example.toml # Generic direct / SOCKS5 / HTTP configuration template
  examples/           # Optional generic menu adapter examples (e.g. SmartSpawner)
  contrib/            # Optional systemd unit, Linux desktop launcher, and optional Mullvad helpers
  tests/              # E2E, mock SOCKS5, webhook, and RCON test harnesses
```

---

## License

MIT — see [LICENSE](LICENSE).
