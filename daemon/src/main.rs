mod account_ops;
mod accounts;
mod automation_ops;
mod config;
mod dashboard;
mod db;
mod egress;
mod fleet;
mod gateway;
mod guard;
mod gui_ops;
mod ipc;
mod macro_ops;
mod menu;
mod modrinth;
mod money;
mod multi_ops;
mod notify;
mod pilot_ops;
mod policy_ops;
mod pins;
mod prism;
mod relays;
mod usage;
mod vault;
mod watch;

use std::{
    collections::HashMap,
    io::{Read, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::Command,
    sync::{Mutex, OnceLock, atomic::AtomicBool},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use azalea::{
    DefaultPlugins,
    account::{Account, microsoft::MicrosoftAccountOpts},
    app::PluginGroup,
    bot::DefaultBotPlugins,
    chat_signing::ChatSigningPlugin,
    swarm::{DefaultSwarmPlugins, SwarmBuilder},
    task_pool::{TaskPoolOptions, TaskPoolPlugin, TaskPoolThreadAssignmentPolicy},
};
use tokio::signal::unix::{SignalKind, signal};

use crate::{
    config::{Config, Worker},
    db::{Db, Msg},
    fleet::{Ctx, Mode, RouteRt, WorkerRt},
};

const USAGE: &str = "usage: tazzyronth [-c config.toml] serve [--data-dir <dir>] [--client-pid <pid>] | run | import-prism [<player>... | --all] | import-modrinth [<player>... | --all] | add-account <worker> <email> <route> | login <worker|email> | dashboard | <command>
commands: status | server [address] | refresh [worker] | farms | routes | incidents | log [lines] | pause|resume|takeover <worker> | release <worker> [--force] | pin|unpin <worker or player> | probe [list|run <worker> ...|stop] | sneak <worker> [on|off] |
          collect <farm> [--in <dur>] | inspect <farm> | approve <farm> [--reset] | accept-route <route> | set-route <worker> <route, relay or proxy> | close <incident key> | critical <message> | backup <path>";

fn main() -> Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut explicit_config = false;
    let mut path = std::env::var("TAZZY_CONFIG").unwrap_or_else(|_| "config.toml".into());
    if args.first().is_some_and(|a| a == "-c") {
        path = args.get(1).context(USAGE)?.clone();
        args.drain(..2);
        explicit_config = true;
    }
    let Some(cmd) = args.first() else { bail!("{USAGE}") };
    if cmd == "serve" {
        let mut data_dir: Option<PathBuf> = None;
        let mut client_pid: Option<i32> = None;
        let mut i = 1;
        while i < args.len() {
            match args[i].as_str() {
                "--data-dir" => {
                    data_dir = Some(PathBuf::from(args.get(i + 1).context("--data-dir requires a path")?));
                    i += 2;
                }
                "--client-pid" => {
                    client_pid = Some(args.get(i + 1).context("--client-pid requires a pid")?.parse().context("invalid --client-pid")?);
                    i += 2;
                }
                other => bail!("unknown serve flag {other:?}\n{USAGE}"),
            }
        }
        if !explicit_config {
            let dir = data_dir.unwrap_or_else(|| {
                std::env::var("XDG_DATA_HOME")
                    .map(PathBuf::from)
                    .or_else(|_| std::env::var("HOME").map(|h| PathBuf::from(h).join(".local/share")))
                    .unwrap_or_else(|_| PathBuf::from("."))
                    .join("tazzyronth")
            });
            path = Config::ensure_default_config(&dir)?.to_string_lossy().into_owned();
        }
        let cfg = Config::load(&path)?;
        vault::set_preferred_vault_mode(cfg.vault_mode);
        if let Some(cpus) = pin_cpus(&cfg.cpu_affinity)? {
            eprintln!("pinned to cpus {cpus}");
        }
        return runtime()?.block_on(run(cfg, path, client_pid));
    }
    let cfg = Config::load(&path)?;
    vault::set_preferred_vault_mode(cfg.vault_mode);
    match cmd.as_str() {
        "run" => {
            // Before any thread exists, so all of them inherit it.
            if let Some(cpus) = pin_cpus(&cfg.cpu_affinity)? {
                eprintln!("pinned to cpus {cpus}");
            }
            runtime()?.block_on(run(cfg, path, None))
        }
        // Sign an account in again (expired or revoked tokens). Takes a worker id or an email.
        // An account from Prism gets Prism's tokens again: sign it in there first.
        "login" => {
            let who = args.get(1).context(USAGE)?;
            let worker = cfg.workers.iter().find(|w| &w.id == who);
            let account = worker.map_or_else(|| format!("microsoft:{who}"), |w| w.account.clone());
            println!("signed in as {}; tokens sealed in {}", sign_in(&cfg, who, &account, true)?, cfg.auth_cache.display());
            // A running daemon picks the account up now rather than at its next hourly look.
            if let Some(w) = worker.filter(|_| UnixStream::connect(&cfg.socket).is_ok()) {
                ask(&cfg, &format!("refresh {}", w.id))?;
            }
            Ok(())
        }
        // Sign a new Microsoft account in and give it a worker.
        "add-account" => {
            let (Some(id), Some(email), Some(route)) = (args.get(1), args.get(2), args.get(3)) else { bail!("{USAGE}") };
            ensure!(!cfg.workers.iter().any(|w| &w.id == id), "worker {id} already exists");
            ensure!(!cfg.workers.iter().any(|w| w.account == format!("microsoft:{email}")), "{email} already has a worker");
            ensure!(cfg.routes.iter().any(|r| &r.id == route), "unknown route {route}: add a [[route]] with that id to {path} first");
            if let Some(taken) = cfg.workers.iter().find(|w| cfg.unique_egress && &w.route == route) {
                bail!("route {route} already carries {}: each account needs a route of its own", taken.id);
            }
            // Checked before anyone signs in or anything is written: a config that no longer loads would lock out every command.
            let before = std::fs::read_to_string(&path)?;
            let account = format!("microsoft:{email}");
            Config::parse(&format!("{before}{}", worker_block(id, &account, route, "")))
                .context("with this worker added the config would not load, so nothing was changed")?;
            let player = sign_in(&cfg, id, &account, false)?;
            let mut file = std::fs::OpenOptions::new().append(true).open(&path)?;
            file.write_all(worker_block(id, &account, route, &player).as_bytes())?;
            println!("added {id} for {player}, tokens sealed in {}.\nRestart the daemon to bring it online.", cfg.auth_cache.display());
            Ok(())
        }
        "import-prism" => import_prism(&cfg, &path, &args[1..]),
        "import-modrinth" => import_modrinth(&cfg, &path, &args[1..]),
        // Prism's wrapper command (Settings > Custom commands > Wrapper command):
        // `tazzyronth -c <config> play --`. The game Prism starts leaves through its player's route.
        "play" => play(&cfg, &path, &args[1..]),
        "dashboard" => {
            ensure!(!cfg.dashboard.listen.is_empty(), "the dashboard is off: set [dashboard] listen in {path}");
            let key = std::fs::read_to_string(dashboard::key_path(&cfg)).context("no dashboard key yet: the daemon writes it when it starts")?;
            println!("http://{}/?key={}", cfg.dashboard.listen, key.trim());
            Ok(())
        }
        // Without a daemon the address is simply read from, or written to, the config.
        "server" if UnixStream::connect(&cfg.socket).is_err() => {
            match args.get(1) {
                None => println!("server: {}{} (no daemon running)", cfg.server, resolved_note(&cfg, &cfg.server)),
                Some(address) => {
                    // The same test the daemon applies, so a start is not what finds the mistake.
                    ensure!(azalea::protocol::address::ServerAddr::try_from(address.as_str()).is_ok(), "not a server address: {address}");
                    config::write_server(&path, address)?;
                    println!("server is now {address}{} (saved to {path}); no daemon is running", resolved_note(&cfg, address));
                }
            }
            Ok(())
        }
        "probe" if args.get(1).is_some_and(|a| a == "run") => {
            ask(&cfg, &args.join(" "))?;
            follow_probe(&cfg)
        }
        _ => ask(&cfg, &args.join(" ")),
    }
}

fn worker_block(id: &str, account: &str, route: &str, player: &str) -> String {
    // Prism names its account profiles after the player.
    format!("\n[[worker]]\nid = {id:?}\naccount = {account:?}\nroute = {route:?}\nprism_profile = {player:?}\n")
}

/// The worker a Prism account already has, whichever way it was added.
fn worker_of_account<'a>(cfg: &'a Config, id: &str, name: &str) -> Option<&'a Worker> {
    let compact = id.replace('-', "");
    cfg.workers.iter().find(|w| {
        w.account
            .strip_prefix("prism:")
            .or_else(|| w.account.strip_prefix("modrinth:"))
            .is_some_and(|p| p.replace('-', "").eq_ignore_ascii_case(&compact))
            || w.id.eq_ignore_ascii_case(name)
            || (!w.prism_profile.is_empty() && w.prism_profile.eq_ignore_ascii_case(name))
    })
}

fn worker_of<'a>(cfg: &'a Config, a: &prism::Found) -> Option<&'a Worker> {
    worker_of_account(cfg, &a.id, &a.name)
}

fn plan_import_modrinth<'a>(cfg: &'a Config, found: &'a [modrinth::Found], want: &[String], path: &str) -> Result<Vec<(&'a modrinth::Found, &'a str)>> {
    let ignored = |a: &modrinth::Found| {
        let compact = a.id.replace('-', "");
        cfg.watch
            .ignore_players
            .iter()
            .any(|p| p.eq_ignore_ascii_case(&a.name) || p.replace('-', "").eq_ignore_ascii_case(&compact))
    };
    let picked: Vec<&modrinth::Found> = if want == ["--all"] {
        found.iter().filter(|a| !ignored(a) && worker_of_account(cfg, &a.id, &a.name).is_none()).collect()
    } else {
        let mut picked = vec![];
        for name in want {
            let a = found
                .iter()
                .find(|a| a.name.eq_ignore_ascii_case(name))
                .with_context(|| format!("Modrinth App is not signed in to an account named {name}"))?;
            if let Some(w) = worker_of_account(cfg, &a.id, &a.name) {
                bail!("{} already has the worker {}", a.name, w.id);
            }
            if !picked.contains(&a) {
                picked.push(a);
            }
        }
        picked
    };
    ensure!(!picked.is_empty(), "nothing to import: every account in Modrinth App has a worker or is on the ignore list");
    let checked = |r: &&config::Route| !(cfg.unique_egress || cfg.require_ipv6) || r.has_egress_check();
    let free: Vec<&str> = cfg.routes.iter().filter(|r| !cfg.workers.iter().any(|w| w.route == r.id)).filter(checked).map(|r| r.id.as_str()).collect();
    ensure!(
        free.len() >= picked.len(),
        "{} to import but {} free: each account needs a [[route]] of its own. Add {} [[route]] block(s) (direct, socks5://, or http://) to {path} (see config.example.toml).",
        count(picked.len(), "account"),
        count(free.len(), "route"),
        picked.len() - free.len()
    );
    Ok(picked.into_iter().zip(free).collect())
}

/// Which of Prism's accounts to import, each with a route of its own. `want` is player
/// names, or "--all": every account that has no worker yet and is not on the ignore list
/// (those are the operator's own).
fn plan_import<'a>(cfg: &'a Config, found: &'a [prism::Found], want: &[String], path: &str) -> Result<Vec<(&'a prism::Found, &'a str)>> {
    let ignored = |a: &prism::Found| cfg.watch.ignore_players.iter().any(|p| p.eq_ignore_ascii_case(&a.name) || p.eq_ignore_ascii_case(&a.id));
    let picked: Vec<&prism::Found> = if want == ["--all"] {
        found.iter().filter(|a| !ignored(a) && worker_of(cfg, a).is_none()).collect()
    } else {
        let mut picked = vec![];
        for name in want {
            let a = found.iter().find(|a| a.name.eq_ignore_ascii_case(name)).with_context(|| format!("Prism is not signed in to an account named {name}"))?;
            if let Some(w) = worker_of(cfg, a) {
                bail!("{} already has the worker {}", a.name, w.id);
            }
            if !picked.contains(&a) {
                picked.push(a);
            }
        }
        picked
    };
    ensure!(!picked.is_empty(), "nothing to import: every account in Prism has a worker or is on the ignore list");
    // A route that carries a worker has to have a check wherever the config demands one.
    let checked = |r: &&config::Route| !(cfg.unique_egress || cfg.require_ipv6) || r.has_egress_check();
    let free: Vec<&str> = cfg.routes.iter().filter(|r| !cfg.workers.iter().any(|w| w.route == r.id)).filter(checked).map(|r| r.id.as_str()).collect();
    ensure!(
        free.len() >= picked.len(),
        "{} to import but {} free: each account needs a [[route]] of its own. Add {} [[route]] block(s) (direct, socks5://, or http://) to {path} (see config.example.toml).",
        count(picked.len(), "account"),
        count(free.len(), "route"),
        picked.len() - free.len()
    );
    Ok(picked.into_iter().zip(free).collect())
}

/// Inside pasta's namespace, where this script is root of a user namespace: everything leaves
/// through hev-socks5-tunnel to the SOCKS5 relay $1:$2, names included (its mapped DNS resolves
/// them at the relay); then "$@" runs. The relay is the one address reachable directly, so when
/// the tunnel goes, nothing gets out.
const ROUTED: &str = r#"set -e
relay=$1; port=$2; shift 2
run=$(mktemp -d)
cat > "$run/tunnel.yml" <<YML
tunnel:
  name: tun0
  mtu: 8500
  ipv4: 198.18.0.1
  ipv6: 'fc00::1'
socks5:
  address: $relay
  port: $port
  udp: 'udp'
mapdns:
  address: 198.18.0.2
  port: 53
  network: 100.64.0.0
  netmask: 255.192.0.0
  cache-size: 10000
misc:
  log-level: warn
YML
gw=$(ip -4 route show default | awk '{print $3; exit}')
dev=$(ip -4 route show default | awk '{print $5; exit}')
"$TAZZY_TUNNEL" "$run/tunnel.yml" &
for i in $(seq 50); do ip link show tun0 >/dev/null 2>&1 && break; sleep 0.1; done
ip link set tun0 up
ip -4 route flush default
ip -6 route flush default
ip -4 route flush dev "$dev"
ip -6 route flush dev "$dev"
ip route add "$relay/32" via "$gw" dev "$dev" onlink
ip route add default dev tun0
ip -6 route add default dev tun0
echo "nameserver 198.18.0.2" > "$run/resolv.conf"
exec unshare -m sh -c 'mount --bind "$1/resolv.conf" /etc/resolv.conf && { [ ! -d /run/systemd/resolve ] || mount -t tmpfs tmpfs /run/systemd/resolve; } && shift && exec "$@"' sh "$run" "$@"
"#;

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    let prefix = format!("{flag}=");
    for (i, arg) in args.iter().enumerate() {
        if arg == flag {
            if let Some(val) = args.get(i + 1).map(|s| s.trim()).filter(|s| !s.is_empty()) {
                return Some(val.to_string());
            }
        } else if let Some(val) = arg.strip_prefix(&prefix).map(str::trim).filter(|s| !s.is_empty()) {
            return Some(val.to_string());
        }
    }
    None
}

fn write_all_fd(fd: libc::c_int, mut buf: &[u8]) -> std::io::Result<()> {
    while !buf.is_empty() {
        let n = unsafe { libc::write(fd, buf.as_ptr().cast(), buf.len()) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        buf = &buf[n as usize..];
    }
    Ok(())
}

/// Build an in-memory readable fd holding `bytes` (never touching disk: Prism's launch script
/// carries the session token). Uses a kernel pipe when `bytes` fits so reading consumes it;
/// falls back to an anonymous memfd for larger scripts.
fn stage_stdin_fd(bytes: &[u8]) -> Result<libc::c_int> {
    let mut fds = [0 as libc::c_int; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } == 0 {
        let cap = unsafe { libc::fcntl(fds[1], libc::F_GETPIPE_SZ) };
        if cap > 0 && bytes.len() <= cap as usize {
            let res = write_all_fd(fds[1], bytes);
            unsafe { libc::close(fds[1]) };
            if let Err(e) = res {
                unsafe { libc::close(fds[0]) };
                return Err(e).context("writing launch input to stdin pipe");
            }
            return Ok(fds[0]);
        }
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }
    let fd = unsafe { libc::memfd_create(c"tazzyronth-play".as_ptr(), 0) };
    ensure!(fd >= 0, "memfd_create failed: {}", std::io::Error::last_os_error());
    if let Err(e) = write_all_fd(fd, bytes) {
        unsafe { libc::close(fd) };
        return Err(e).context("writing launch input to memfd");
    }
    if unsafe { libc::lseek(fd, 0, libc::SEEK_SET) } < 0 {
        let err = std::io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(err).context("seeking launch input memfd");
    }
    Ok(fd)
}

fn stage_stdin(bytes: &[u8]) -> Result<()> {
    let fd = stage_stdin_fd(bytes)?;
    if fd == 0 {
        return Ok(());
    }
    loop {
        if unsafe { libc::dup2(fd, 0) } >= 0 {
            unsafe { libc::close(fd) };
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            unsafe { libc::close(fd) };
            return Err(err).context("replacing stdin with staged launch input");
        }
    }
}

fn resolve_play_route<'a>(cfg: &'a Config, player: Option<&str>, uuid: Option<&str>) -> Result<Option<&'a config::Route>> {
    let by_name = player.and_then(|p| cfg.client_route(p));
    let by_uuid = uuid.and_then(|u| cfg.client_route_by_uuid(u));
    if let (Some(a), Some(b)) = (by_name, by_uuid)
        && a.id != b.id
    {
        bail!("player name maps to route {} but UUID maps to route {}", a.id, b.id);
    }
    Ok(by_name.or(by_uuid).filter(|route| !route.allow_any_client_ip))
}

/// Start a game (Prism's wrapper command) so that it leaves through its player's route: the
/// player actually being launched (read from Prism's `EntryPoint` launch script on stdin so
/// `--profile` takeovers and per-instance accounts never follow the wrong `active` entry in
/// `accounts.json`, else `--player` / `--username`, else Prism's selected account), and the
/// route its worker or [[client]] names. The route's exit is checked against its pinned one
/// first, and nothing starts on any other. A relayed route runs the game in a network namespace
/// of its own whose only way out is the relay. A host route runs the game on the machine's
/// network and can opt out of the pinned-exit check. A player with no route starts as Prism
/// would start it.
fn play(cfg: &Config, path: &str, args: &[String]) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let mut explicit_player: Option<String> = None;
    let mut slice = args;
    if let [flag, name, rest @ ..] = slice
        && flag == "--player"
    {
        explicit_player = Some(name.clone());
        slice = rest;
    }
    let game = slice.strip_prefix(&["--".to_string()]).unwrap_or(slice);
    let (program, rest) = game.split_first().context("usage: tazzyronth play [--player <name>] -- <the game's command>")?;
    let refuse = |why: String| -> anyhow::Error {
        let _ = std::process::Command::new("notify-send").args(["-a", "Tazzyronth", "-i", "dialog-error", "Tazzyronth: game not started", &why]).status();
        anyhow::anyhow!(why)
    };

    let (player, uuid, replay_stdin) = if game.iter().any(|a| a == "org.prismlauncher.EntryPoint") {
        let stdin = std::io::stdin();
        match prism::read_launch(stdin.lock()).map_err(|e| refuse(format!("reading Prism launch input: {e}")))? {
            prism::LaunchScript::Aborted => bail!("launch aborted by Prism"),
            prism::LaunchScript::Conflict { user_name, param_user } => {
                return Err(refuse(format!("Prism launch input names two different players ({user_name:?} and {param_user:?})")));
            }
            prism::LaunchScript::Launch { raw, player, uuid } => {
                let Some(p) = player else {
                    return Err(refuse("could not identify the player from Prism's launch input".into()));
                };
                if let Some(exp) = &explicit_player
                    && !exp.eq_ignore_ascii_case(&p)
                {
                    return Err(refuse(format!("--player {exp:?} disagrees with Prism's {p:?}")));
                }
                (Some(p), uuid, Some(raw))
            }
        }
    } else {
        let player = match explicit_player.or_else(|| arg_value(game, "--username")) {
            Some(p) => Some(p),
            None => prism::active_player(&prism::store())?,
        };
        (player, arg_value(game, "--uuid"), None)
    };

    let label = player.as_deref().unwrap_or("<unknown>");
    let route = resolve_play_route(cfg, player.as_deref(), uuid.as_deref()).map_err(|e| refuse(format!("{label}: {e}")))?;
    let unrouted = |replay: Option<Vec<u8>>| -> Result<()> {
        if let Some(bytes) = replay {
            stage_stdin(&bytes).map_err(|e| refuse(format!("{label}: passing Prism launch input to game: {e:#}")))?;
        }
        Err(std::process::Command::new(program).args(rest).exec().into())
    };
    let Some(route) = route else { return unrouted(replay_stdin) };
    // The name the pin is kept under: the worker's or [[client]]'s, also when the launch named the player differently.
    let owner = play_owner(cfg, player.as_deref(), uuid.as_deref()).unwrap_or(label).to_string();
    let home = std::fs::canonicalize(path)?.parent().map(Path::to_path_buf).unwrap_or_default();
    let state = pins::State::open(&home.join(&cfg.db));
    if state.unpinned(&[&owner, label]) {
        return unrouted(replay_stdin);
    }
    let db_pin = state.route_pin(&route.id);
    if (route.expect.is_none() && db_pin.is_none()) || !route.has_egress_check() {
        return Err(refuse(format!("{label}'s route {} has no egress check and pinned exit", route.id)));
    }
    let seen = if let Some((check, check_args)) = route.check_cmd.split_first() {
        let out = std::process::Command::new(check).args(check_args).output().with_context(|| format!("route {}: running its check", route.id))?;
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !out.status.success() {
            let pinned = route.pinned_label(db_pin.as_deref()).unwrap_or_default();
            return Err(refuse(format!("{label}: route {} check failed (pinned {pinned})", route.id)));
        }
        text
    } else {
        let parsed = route.parsed_proxy()?;
        runtime()?
            .block_on(egress::probe_urls(parsed.as_ref(), &route.check_urls, cfg.require_ipv6))
            .map_err(|e| refuse(format!("{label}: route {} check failed: {e}", route.id)))?
    };
    if !route.matches_pinned(&seen, db_pin.as_deref()) {
        let pinned = route.pinned_label(db_pin.as_deref()).unwrap_or_default();
        return Err(refuse(format!("{label}: route {} leaves from {:?}, not its pinned {pinned}", route.id, seen)));
    }
    if let Some(bytes) = replay_stdin {
        stage_stdin(&bytes).map_err(|e| refuse(format!("{label}: passing Prism launch input to game: {e:#}")))?;
    }
    // Every pinned game runs under pasta, carrying the marker that `unpin` finds it by. The game dies with
    // its pasta (setpriv's parent-death signal), whether `unpin` or Prism's Kill ended it, so no game is
    // left running without its network. A relayed route's only way out is the relay.
    let marker = format!("{}{owner}", pins::MARKER);
    let mut pasta = std::process::Command::new("pasta");
    pasta.args(["--config-net", "-q", "-t", "none", "-u", "none", "-T", "none", "-U", "none", "--", "setpriv", "--pdeathsig", "KILL", "sh", "-c"]);
    match route.proxy_host()? {
        Some(relay) => {
            let relay = std::net::ToSocketAddrs::to_socket_addrs(relay.as_str())?
                .find(std::net::SocketAddr::is_ipv4)
                .with_context(|| format!("route {}: no IPv4 address for {relay}", route.id))?;
            pasta.args([ROUTED, marker.as_str()]).args([relay.ip().to_string(), relay.port().to_string()]).env("TAZZY_TUNNEL", home.join("bin/hev-socks5-tunnel"));
        }
        // ponytail: the namespace uses the host's /etc/resolv.conf; a loopback resolver (systemd-resolved's stub)
        // is not reachable from inside it, so DNS would fail closed there. Bind a resolv.conf as ROUTED does if that shows up.
        None => {
            pasta.args([r#"exec "$@""#, marker.as_str()]);
        }
    }
    let err = pasta.arg(program).args(rest).exec();
    Err(refuse(format!("{label}: could not start pasta: {err}")))
}

/// The worker's or [[client]]'s player name a launched game belongs to.
fn play_owner<'a>(cfg: &'a Config, player: Option<&str>, uuid: Option<&str>) -> Option<&'a str> {
    let compact = uuid.map(|u| u.replace('-', "")).unwrap_or_default();
    cfg.workers
        .iter()
        .find(|w| {
            player.is_some_and(|p| w.player().eq_ignore_ascii_case(p))
                || (!compact.is_empty()
                    && w.account.strip_prefix("prism:").or_else(|| w.account.strip_prefix("modrinth:")).is_some_and(|k| k.replace('-', "").eq_ignore_ascii_case(&compact)))
        })
        .map(|w| w.player())
        .or_else(|| cfg.clients.iter().find(|c| player.is_some_and(|p| c.player.eq_ignore_ascii_case(p))).map(|c| c.player.as_str()))
}

fn count(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

/// Give accounts that are signed in inside Prism Launcher a worker each, without a browser:
/// Prism's tokens are copied into the sealed cache. Without arguments it only lists them.
fn import_prism(cfg: &Config, path: &str, want: &[String]) -> Result<()> {
    let store = prism::store();
    let found = prism::accounts(&store)?;
    if want.is_empty() {
        println!("Microsoft accounts in Prism ({}):", store.display());
        for a in &found {
            let state = match worker_of(cfg, a) {
                Some(w) => format!("worker {}", w.id),
                None if cfg.watch.ignore_players.iter().any(|p| p.eq_ignore_ascii_case(&a.name)) => "not imported; on the ignore list, so --all leaves it out".into(),
                None => "not imported".into(),
            };
            println!("  {:<18} {state}", a.name);
        }
        println!("import with: tazzyronth import-prism <player>... | --all");
        return Ok(());
    }
    let plan = plan_import(cfg, &found, want, path)?;
    let block = |a: &prism::Found, route: &str| worker_block(&a.name, &format!("prism:{}", a.id), route, &a.name);
    // Checked before anything is written: a config that no longer loads would lock out every command.
    let all: String = plan.iter().map(|(a, route)| block(a, route)).collect();
    Config::parse(&format!("{}{all}", std::fs::read_to_string(path)?)).context("with these workers added the config would not load, so nothing was changed")?;
    let mut failed = 0;
    for (a, route) in &plan {
        match sign_in(cfg, &a.name, &format!("prism:{}", a.id), false) {
            Ok(_) => {
                std::fs::OpenOptions::new().append(true).open(path)?.write_all(block(a, route).as_bytes())?;
                println!("{:<18} imported as worker {} on route {route}", a.name, a.name);
            }
            Err(e) => {
                failed += 1;
                println!("{:<18} NOT imported: {e:#}", a.name);
            }
        }
    }
    println!("tokens sealed in {}. Restart the daemon to bring them online.", cfg.auth_cache.display());
    ensure!(failed == 0, "{} could not be imported", count(failed, "account"));
    Ok(())
}

/// Give accounts that are signed in inside Modrinth App a worker each, without a browser:
/// Modrinth's tokens are copied read-only into the sealed cache. Without arguments it only lists them.
fn import_modrinth(cfg: &Config, path: &str, want: &[String]) -> Result<()> {
    let store = modrinth::store();
    let found = modrinth::accounts(&store)?;
    if want.is_empty() {
        println!("Microsoft accounts in Modrinth App ({}):", store.display());
        for a in &found {
            let state = match worker_of_account(cfg, &a.id, &a.name) {
                Some(w) => format!("worker {}", w.id),
                None if cfg.watch.ignore_players.iter().any(|p| p.eq_ignore_ascii_case(&a.name)) => "not imported; on the ignore list, so --all leaves it out".into(),
                None => "not imported".into(),
            };
            println!("  {:<18} {state}", a.name);
        }
        println!("import with: tazzyronth import-modrinth <player>... | --all");
        return Ok(());
    }
    let plan = plan_import_modrinth(cfg, &found, want, path)?;
    let compact = |id: &str| id.replace('-', "").to_ascii_lowercase();
    let block = |a: &modrinth::Found, route: &str| worker_block(&a.name, &format!("modrinth:{}", compact(&a.id)), route, &a.name);
    let all: String = plan.iter().map(|(a, route)| block(a, route)).collect();
    Config::parse(&format!("{}{all}", std::fs::read_to_string(path)?)).context("with these workers added the config would not load, so nothing was changed")?;
    let mut failed = 0;
    for (a, route) in &plan {
        let key = compact(&a.id);
        match sign_in(cfg, &a.name, &format!("modrinth:{key}"), false) {
            Ok(_) => {
                std::fs::OpenOptions::new().append(true).open(path)?.write_all(block(a, route).as_bytes())?;
                println!("{:<18} imported as worker {} on route {route}", a.name, a.name);
            }
            Err(e) => {
                failed += 1;
                println!("{:<18} NOT imported: {e:#}", a.name);
            }
        }
    }
    println!("tokens sealed in {}. Restart the daemon to bring them online.", cfg.auth_cache.display());
    ensure!(failed == 0, "{} could not be imported", count(failed, "account"));
    Ok(())
}

/// Sign an account in from this terminal and store its tokens sealed: Microsoft's device-code
/// sign-in, or for an account from Prism / Modrinth App a fresh copy of the tokens it holds. `check`
/// also renews such a copy at once, which is what tells a sign-in that works from one that does not.
/// Returns the player name.
fn sign_in(cfg: &Config, id: &str, account_spec: &str, check: bool) -> Result<String> {
    // Nothing goes to Microsoft from a host that is not in the required state.
    preflight(cfg).map_err(|e| anyhow!("{e}; nothing was sent to Microsoft"))?;
    unsafe { libc::umask(0o077) };
    let worker = Worker { id: id.into(), account: account_spec.into(), route: String::new(), prism_profile: String::new(), sneak: false };
    // A running daemon is using the decrypted cache: add to it in place and leave it there.
    let live = || UnixStream::connect(&cfg.socket).is_ok();
    let was_live = live();
    let plain = if was_live { vault::plain_cache_path(&cfg.auth_cache)? } else { vault::unseal_to_runtime(&cfg.auth_cache)? };
    let result = runtime()?.block_on(async {
        if let Some(key) = account_spec.strip_prefix("prism:") {
            prism::import(&prism::store(), &plain, key).await?;
            if check {
                prism::renew(&plain, key, Duration::MAX).await?;
            }
        } else if let Some(key) = account_spec.strip_prefix("modrinth:") {
            modrinth::import(&modrinth::store(), &plain, key).await?;
            if check {
                modrinth::renew(&plain, key, Duration::MAX).await?;
            }
        }
        account(&plain, &worker).await
    });
    vault::seal_file(&plain, &cfg.auth_cache, cfg.vault_mode)?;
    // Asked again: a daemon started while the sign-in was open is using this file by now.
    if !was_live && !live() {
        let _ = std::fs::remove_file(&plain);
    }
    Ok(result?.username().to_string())
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?)
}

/// The host-wide precondition, for the commands that work without the daemon.
fn preflight(cfg: &Config) -> Result<()> {
    let Some((program, args)) = cfg.preflight_cmd.split_first() else { return Ok(()) };
    let out = Command::new(program).args(args).output().with_context(|| format!("running the preflight {program}"))?;
    let said = String::from_utf8_lossy(&out.stdout).lines().next().unwrap_or_default().trim().to_string();
    ensure!(out.status.success(), "the network preflight fails ({})", if said.is_empty() { out.status.to_string() } else { said });
    Ok(())
}

/// " -> address (family)" for display. A name is looked up through the network, so only
/// from a host that passes its preflight; a literal address needs no lookup.
fn resolved_note(cfg: &Config, address: &str) -> String {
    let literal = azalea::protocol::address::ServerAddr::try_from(address).is_ok_and(|a| fleet::is_literal(&a));
    if !literal && let Err(e) = preflight(cfg) {
        return format!(" (not looked up: {e})");
    }
    try_resolve(address).map(|s| format!(" -> {}", fleet::format_resolved(s))).unwrap_or_default()
}

fn try_resolve(address: &str) -> Option<std::net::SocketAddr> {
    let parsed = azalea::protocol::address::ServerAddr::try_from(address).ok()?;
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().ok()?;
    rt.block_on(async move { tokio::time::timeout(Duration::from_secs(2), azalea::protocol::address::ResolvedAddr::new(parsed)).await })
        .ok()?
        .ok()
        .map(|r| r.socket)
}

/// Keep the fleet off performance cores when configured on Linux (`cpu_affinity`).
#[cfg(target_os = "linux")]
fn pin_cpus(spec: &str) -> Result<Option<String>> {
    let list = match spec {
        "off" | "" => return Ok(None),
        // Present on hybrid Intel CPUs only.
        "auto" => match std::fs::read_to_string("/sys/devices/cpu_atom/cpus") {
            Ok(s) => s.trim().to_string(),
            Err(_) => return Ok(None),
        },
        other => other.to_string(),
    };
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    let cpus = usage::parse_cpu_list(&list).filter(|v| !v.is_empty() && v.iter().all(|&c| c < libc::CPU_SETSIZE as usize));
    for cpu in cpus.with_context(|| format!("cpu_affinity: not a cpu list: {list}"))? {
        unsafe { libc::CPU_SET(cpu, &mut set) };
    }
    let rc = unsafe { libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set) };
    ensure!(rc == 0, "pinning to cpus {list}: {}", std::io::Error::last_os_error());
    Ok(Some(list))
}

#[cfg(not(target_os = "linux"))]
fn pin_cpus(spec: &str) -> Result<Option<String>> {
    if spec == "off" || spec.is_empty() || spec == "auto" {
        return Ok(None);
    }
    usage::parse_cpu_list(spec).filter(|v| !v.is_empty()).with_context(|| format!("cpu_affinity: not a cpu list: {spec}"))?;
    Ok(None)
}

/// Send one command to the running daemon and print its answer.
fn ask_text(cfg: &Config, line: &str) -> Result<String> {
    let mut s = UnixStream::connect(&cfg.socket).with_context(|| format!("no daemon on {} (start one with: tazzyronth run)", cfg.socket.display()))?;
    writeln!(s, "{line}")?;
    let mut out = String::new();
    s.read_to_string(&mut out)?;
    Ok(out)
}

/// The probe runs inside the daemon; print its log here as it grows, until it ends.
fn follow_probe(cfg: &Config) -> Result<()> {
    let mut shown = 0;
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let out = ask_text(cfg, "probe status")?;
        let mut lines = out.lines();
        let head = lines.next().unwrap_or_default();
        let log: Vec<&str> = lines.collect();
        for l in log.iter().skip(shown) {
            println!("{l}");
        }
        shown = shown.max(log.len());
        if !head.starts_with("probe running") {
            return Ok(());
        }
    }
}

fn ask(cfg: &Config, line: &str) -> Result<()> {
    let out = ask_text(cfg, line)?;
    print!("{out}");
    if out.starts_with("error:") {
        std::process::exit(1);
    }
    Ok(())
}

// ---- token cache: encrypted on disk (systemd-creds or AES-256-GCM via src/vault.rs) ----

fn unseal(sealed: &Path) -> Result<PathBuf> {
    vault::unseal_to_runtime(sealed)
}

async fn account(plain_cache: &Path, w: &Worker) -> Result<Account> {
    match w.account.split_once(':') {
        Some(("offline", name)) => Ok(Account::offline(name)),
        Some((kind, key)) => {
            if kind == "prism" {
                // Renewed here, so that the library finds a token that is still good: it could not renew this one.
                prism::renew(plain_cache, key, prism::MARGIN).await.with_context(|| format!("renewing {}; sign it in again in Prism, then: tazzyronth login {}", w.id, w.id))?;
            } else if kind == "modrinth" {
                modrinth::renew(plain_cache, key, modrinth::MARGIN).await.with_context(|| format!("renewing {}; sign it in again in Modrinth App, then: tazzyronth login {}", w.id, w.id))?;
            }
            let opts = MicrosoftAccountOpts { cache_file: Some(plain_cache.to_path_buf()), ..Default::default() };
            Account::microsoft_with_opts(key, opts).await.map_err(|e| anyhow!("microsoft login for {}: {e}", w.id))
        }
        None => bail!("worker {}: bad account", w.id),
    }
}

async fn run(cfg: Config, path: String, client_pid: Option<i32>) -> Result<()> {
    // Everything the daemon creates (state, socket, fixtures, token cache) is owner-only.
    unsafe { libc::umask(0o077) };
    if UnixStream::connect(&cfg.socket).is_ok() {
        bail!("a daemon is already running on {}", cfg.socket.display());
    }
    let db = Db::open(&cfg.db)?;
    db.sync(&cfg);

    // A task that panics would otherwise die quietly while the rest runs on without it:
    // no alerts, no schedule, and a process that still looks healthy. Stop instead, so it
    // is restarted and says so. Exiting rather than aborting leaves no core dump.
    std::panic::set_hook(Box::new(|info| {
        eprintln!("fatal: {info}");
        if let Some(socket) = fleet::socket_path() {
            let _ = std::fs::remove_file(socket);
        }
        if let Some(gw) = fleet::gateway_socket_path() {
            let _ = std::fs::remove_file(gw);
        }
        std::process::exit(101);
    }));
    let unclean_start = db.last_lifecycle().as_deref() == Some("Started");

    // Configure preferred vault sealing mode BEFORE unsealing auth cache or opening vault keys.
    let vault_mode = cfg.vault_mode;
    vault::set_preferred_vault_mode(vault_mode);

    // Offline accounts need nothing. Microsoft accounts are signed in by the fleet once the
    // host passes its preflight, each on its own, so one that needs a fresh sign-in holds
    // back only itself.
    let online = cfg.workers.iter().any(|w| !w.account.starts_with("offline:"));
    let plain = if online { Some(unseal(&cfg.auth_cache)?) } else { None };
    let mut workers = HashMap::new();
    for w in &cfg.workers {
        let (account, player) = match w.account.split_once(':') {
            Some(("offline", name)) => (Some(Account::offline(name)), name.to_string()),
            _ => (None, w.prism_profile.clone()),
        };
        workers.insert(w.id.clone(), WorkerRt::new(account, player, Mode::parse(&db.worker_mode(&w.id)), w.sneak, db.account_balance(&w.id)));
    }
    let sealed = cfg.auth_cache.clone();
    let token_cache = plain.clone().map(|p| (p, sealed.clone()));
    if let Some(plain) = plain {
        // Tokens get refreshed while running; keep the sealed copy current.
        tokio::spawn(async move {
            let mut last = std::fs::metadata(&plain).and_then(|m| m.modified()).ok();
            loop {
                tokio::time::sleep(Duration::from_secs(600)).await;
                let now = std::fs::metadata(&plain).and_then(|m| m.modified()).ok();
                if now != last && vault::seal_file(&plain, &sealed, vault_mode).is_ok() {
                    last = now;
                }
            }
        });
    }
    if let Some(pid) = client_pid {
        // Client-managed sidecar mode: exit cleanly if the launching Minecraft process dies,
        // unless the operator explicitly detached this daemon into persistent 24/7 mode.
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                if fleet::is_detached() {
                    continue;
                }
                let alive = unsafe { libc::kill(pid, 0) == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM) };
                if !alive {
                    fleet::cleanup();
                    std::process::exit(0);
                }
            }
        });
    }

    let (alerts, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(notify::run(rx, cfg.notify.clone()));

    tokio::spawn(async move {
        let (mut int, mut term) = (signal(SignalKind::interrupt()).unwrap(), signal(SignalKind::terminate()).unwrap());
        tokio::select! { _ = int.recv() => {}, _ = term.recv() => {} }
        fleet::cleanup();
        std::process::exit(0);
    });

    // A handful of clients needs a handful of threads, not one pool per core.
    let threads = cfg.ecs_threads.max(3);
    let fixed = |n| TaskPoolThreadAssignmentPolicy { min_threads: n, max_threads: n, percent: 1.0 };
    let pools = TaskPoolOptions { min_total_threads: threads, max_total_threads: threads, io: fixed(1), async_compute: fixed(1), compute: fixed(threads - 2) };

    let mut engine = DefaultPlugins.build().set(TaskPoolPlugin { task_pool_options: pools });
    if !cfg.guard.chat_signing {
        // OpSec's chat signing OFF: no key is fetched from Mojang or handed to the server.
        engine = engine.disable::<ChatSigningPlugin>();
    }
    let server = cfg.server.clone();
    // A literal address needs no lookup. A name is looked up by the fleet, and only once the
    // host passes its preflight; until then (or when server is empty in zero-config mode) the
    // swarm holds a placeholder nothing connects to.
    let (parsed, literal) = if server.trim().is_empty() {
        (azalea::protocol::address::ServerAddr { host: "0.0.0.0".into(), port: 0 }, None)
    } else {
        let parsed = azalea::protocol::address::ServerAddr::try_from(server.as_str()).map_err(|_| anyhow!("not a server address: {server}"))?;
        let literal = parsed.host.parse::<std::net::IpAddr>().ok().map(|ip| std::net::SocketAddr::new(ip, parsed.port));
        (parsed, literal)
    };
    let start_at = azalea::protocol::address::ResolvedAddr { server: parsed, socket: literal.unwrap_or_else(|| std::net::SocketAddr::from(([0, 0, 0, 0], 0))) };
    let config_path = std::fs::canonicalize(&path).map_or(path.clone(), |p| p.to_string_lossy().into_owned());
    let routes = cfg.routes.iter().map(|r| (r.id.clone(), RouteRt::new_unchecked())).collect();
    let gateway_token = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    let gateway_state = std::sync::Arc::new(gateway::GatewayState::new(gateway_token));
    ipc::init_bus(ipc::EventBus::new());
    db.log(None, None, &Msg::Started { version: env!("CARGO_PKG_VERSION") });
    fleet::init(Ctx {
        config_path,
        token_cache,
        server: Mutex::new(server.clone()),
        cfg,
        db,
        alerts,
        workers: Mutex::new(workers),
        routes: Mutex::new(routes),
        gateway: gateway_state,
        detached: AtomicBool::new(client_pid.is_none()),
        active_account: Mutex::new(None),
        oauth_cancels: Mutex::new(HashMap::new()),
        dyn_bots: Mutex::new(HashMap::new()),
        multi_chat: Mutex::new(Default::default()),
        multi_batches: Mutex::new(HashMap::new()),
        gui_meta: Mutex::new(HashMap::new()),
        policy_rt: Mutex::new(crate::policy_ops::PolicyRuntime::default()),
        macro_rt: Mutex::new(crate::macro_ops::MacroRuntime::default()),
        pilot_rt: Mutex::new(crate::pilot_ops::PilotRuntime::default()),
        rt_handle: tokio::runtime::Handle::current(),
        route_check_locks: Mutex::new(HashMap::new()),
        uuid_connect_locks: Mutex::new(HashMap::new()),
        preflight_ok: AtomicBool::new(true),
        preflight_at: Default::default(),
        accounts_loaded: AtomicBool::new(false),
        resolved: AtomicBool::new(literal.is_some()),
        moving: AtomicBool::new(false),
        incidents: Default::default(),
        unclean_start,
        tracker: Default::default(),
        metrics: Default::default(),
        usage: Default::default(),
        exe: std::env::current_exe().context("finding this binary")?,
        args: std::env::args().skip(1).collect(),
        running: Default::default(),
        swarm: OnceLock::new(),
        started: Instant::now(),
    });
    let exit = SwarmBuilder::new_without_plugins()
        .add_plugins((engine, DefaultBotPlugins, DefaultSwarmPlugins))
        .add_plugins((fleet::StampPlugin, guard::GuardPlugin))
        .set_handler(fleet::handle)
        .set_swarm_handler(fleet::swarm_handle)
        .reconnect_after(None)
        .start(&start_at)
        .await;
    bail!("swarm stopped: {exit:?}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_cache_is_ciphertext_on_disk_and_round_trips() {
        let dir = std::env::temp_dir().join(format!("tazzyronth-seal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (plain, sealed, back) = (dir.join("plain"), dir.join("auth.cred"), dir.join("back"));
        std::fs::write(&plain, "{\"refresh_token\":\"secret-value\"}").unwrap();
        vault::seal_file(&plain, &sealed, vault::VaultMode::Auto).unwrap();
        let on_disk = std::fs::read(&sealed).unwrap();
        assert!(!String::from_utf8_lossy(&on_disk).contains("secret-value"));
        vault::unseal_file(&sealed, &back).unwrap();
        assert_eq!(std::fs::read_to_string(&back).unwrap(), "{\"refresh_token\":\"secret-value\"}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn added_worker_parses() {
        let base = "server = \"s\"\n[[route]]\nid = \"r1\"\n";
        let text = format!("{base}{}", worker_block("alt-09", "microsoft:a.b@example.com", "r1", "Some_Player"));
        let cfg: Config = toml::from_str(&text).unwrap();
        let w = &cfg.workers[0];
        assert_eq!((w.id.as_str(), w.account.as_str(), w.route.as_str(), w.prism_profile.as_str()), ("alt-09", "microsoft:a.b@example.com", "r1", "Some_Player"));
    }

    #[test]
    fn prism_accounts_each_get_a_free_route() {
        let found: Vec<prism::Found> = ["Main_Acc", "Alt_One", "Alt_Two", "Alt_Three"].iter().enumerate().map(|(i, n)| prism::Found { id: format!("{i:032x}"), name: n.to_string() }).collect();
        let route = |id: &str, check: bool| format!("[[route]]\nid = \"{id}\"\n{}", if check { "check_cmd = [\"true\"]\n" } else { "" });
        let base = format!(
            "server = \"s\"\n[watch]\nignore_players = [\"main_acc\"]\n{}{}{}{}[[worker]]\nid = \"alt-01\"\naccount = \"microsoft:x@example.com\"\nroute = \"r1\"\nprism_profile = \"Alt_One\"\n",
            route("r1", true),
            route("blind", false),
            route("r2", true),
            route("r3", true)
        );
        let cfg = Config::parse(&base).unwrap();
        let plan = |want: &[&str]| {
            let want: Vec<String> = want.iter().map(|s| s.to_string()).collect();
            plan_import(&cfg, &found, &want, "c.toml").map(|v| v.into_iter().map(|(a, r)| (a.name.clone(), r.to_string())).collect::<Vec<_>>())
        };
        // --all: not the ignored main account, not the one that has a worker; routes in use or without a check are passed over
        assert_eq!(plan(&["--all"]).unwrap(), [("Alt_Two".to_string(), "r2".to_string()), ("Alt_Three".to_string(), "r3".to_string())]);
        // by name, in any case; naming the main account is the operator's own choice
        assert_eq!(plan(&["alt_three", "Main_Acc"]).unwrap(), [("Alt_Three".to_string(), "r2".to_string()), ("Main_Acc".to_string(), "r3".to_string())]);
        assert!(plan(&["Alt_One"]).unwrap_err().to_string().contains("already has the worker alt-01"));
        assert!(plan(&["Nobody"]).unwrap_err().to_string().contains("not signed in"));
        let short = plan(&["Alt_Two", "Alt_Three", "Main_Acc"]).unwrap_err().to_string();
        assert!(short.contains("3 accounts to import but 2 routes free") && short.contains("Add 1 [[route]] block(s)"), "{short}");
        // what gets appended loads, and is recognised the next time
        let (a, r) = (&found[2], "r2");
        let after = Config::parse(&format!("{base}{}", worker_block(&a.name, &format!("prism:{}", a.id), r, &a.name))).unwrap();
        assert_eq!(worker_of(&after, a).map(|w| w.account.as_str()), Some("prism:00000000000000000000000000000002"));
        assert!(plan_import(&after, &found, &["--all".to_string()], "c.toml").unwrap().iter().all(|(a, _)| a.name == "Alt_Three"));
    }

    #[test]
    fn modrinth_accounts_each_get_a_free_route() {
        let found = vec![
            modrinth::Found { id: "00000000-0000-0000-0000-000000000001".into(), name: "Mod_One".into(), active: true },
            modrinth::Found { id: "00000000-0000-0000-0000-000000000002".into(), name: "Mod_Two".into(), active: false },
        ];
        let base = "server = \"s\"\n[[route]]\nid = \"r1\"\ncheck_cmd = [\"true\"]\n[[route]]\nid = \"r2\"\ncheck_cmd = [\"true\"]\n";
        let cfg = Config::parse(base).unwrap();
        let plan = plan_import_modrinth(&cfg, &found, &["--all".to_string()], "c.toml").unwrap();
        assert_eq!(plan.len(), 2);
        let key = found[0].id.replace('-', "");
        let after = Config::parse(&format!("{base}{}", worker_block(&found[0].name, &format!("modrinth:{key}"), "r1", &found[0].name))).unwrap();
        assert_eq!(
            worker_of_account(&after, &found[0].id, &found[0].name).map(|w| w.account.as_str()),
            Some("modrinth:00000000000000000000000000000001")
        );
        let rest = plan_import_modrinth(&after, &found, &["--all".to_string()], "c.toml").unwrap();
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].0.name, "Mod_Two");
        assert_eq!(rest[0].1, "r2");
    }

    #[test]
    fn cpu_list_parsing() {
        assert!(pin_cpus("off").unwrap().is_none());
        assert!(pin_cpus("x-3").is_err());
        assert!(pin_cpus("9-2").is_err());
    }

    #[test]
    fn offline_server_resolution_handles_ip_and_invalid_without_panicking() {
        assert_eq!(try_resolve("127.0.0.1:25599"), Some("127.0.0.1:25599".parse().unwrap()));
        assert_eq!(try_resolve("no-such-host.invalid"), None);
    }

    #[test]
    fn play_helpers_extract_args_resolve_routes_and_stage_stdin_in_memory() {
        use std::os::fd::FromRawFd;

        let args: Vec<String> = ["java", "-Xmx4G", "--username", "AltPlayer", "--uuid=aaaaaaaa111122223333444455556666"].map(String::from).to_vec();
        assert_eq!(arg_value(&args, "--username").as_deref(), Some("AltPlayer"));
        assert_eq!(arg_value(&args, "--uuid").as_deref(), Some("aaaaaaaa111122223333444455556666"));
        assert_eq!(arg_value(&args, "--missing"), None);

        let cfg = Config::parse(
            "server = \"s\"\nunique_egress = false\n\
             [[route]]\nid = \"host\"\nallow_any_client_ip = true\n\
             [[route]]\nid = \"cz\"\nproxy = \"socks5://127.0.0.1:1080\"\n\
             [[worker]]\nid = \"MainPlayer\"\naccount = \"prism:11111111222233334444555566667777\"\nroute = \"host\"\nprism_profile = \"MainPlayer\"\n\
             [[worker]]\nid = \"AltPlayer\"\naccount = \"prism:aaaaaaaa111122223333444455556666\"\nroute = \"cz\"\nprism_profile = \"AltPlayer\"\n",
        )
        .unwrap();
        assert!(resolve_play_route(&cfg, Some("MainPlayer"), None).unwrap().is_none());
        assert!(resolve_play_route(&cfg, Some("RenamedMain"), Some("11111111222233334444555566667777")).unwrap().is_none());
        assert_eq!(resolve_play_route(&cfg, Some("AltPlayer"), Some("aaaaaaaa111122223333444455556666")).unwrap().map(|r| r.id.as_str()), Some("cz"));
        assert_eq!(resolve_play_route(&cfg, Some("RenamedAlt"), Some("aaaaaaaa111122223333444455556666")).unwrap().map(|r| r.id.as_str()), Some("cz"));
        assert!(resolve_play_route(&cfg, Some("MainPlayer"), Some("aaaaaaaa111122223333444455556666")).is_err());

        // Small payload (pipe path) and large payload >64 KiB (memfd fallback path) both round-trip verbatim.
        for payload in [b"userName AltPlayer\nsessionId secret\nlaunch\n".to_vec(), vec![b'x'; 131_072]] {
            let fd = stage_stdin_fd(&payload).unwrap();
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            assert_eq!(flags & libc::FD_CLOEXEC, 0, "staged stdin fd must survive exec");
            let mut f = unsafe { std::fs::File::from_raw_fd(fd) };
            let mut got = Vec::new();
            f.read_to_end(&mut got).unwrap();
            assert_eq!(got, payload);
        }
    }
}
