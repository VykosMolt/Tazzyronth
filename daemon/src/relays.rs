//! Relay probe: which proxies from the operator's list let an account onto the server.
//!
//! The list is plain text kept beside the state database (`relays.txt`), pasted or imported from the
//! dashboard. Each relay is ranked by how fast it opens a connection to the server, its exit is checked
//! against every address and network prefix already owned by another account, and then the account
//! really joins through it in a throwaway daemon of its own (own database, socket and token-cache copy,
//! no webhook), so the running daemon, its egress ledger and its alerts are left alone.
use std::{
    collections::HashSet,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use crate::{
    accounts::now_ms,
    config::Worker,
    db::{EgressKey, egress_keys},
    egress::ParsedProxy,
    fleet::{self, Mode, ctx},
    gateway::TargetAddr,
};

#[derive(Debug, Clone, PartialEq)]
pub struct Relay {
    pub id: String,
    pub proxy: String,
    pub label: String,
}

impl Relay {
    fn parsed(&self) -> ParsedProxy {
        ParsedProxy::parse(&self.proxy).expect("checked when the list was read")
    }
}

/// One relay from a single word: a proxy URL, `host:port` (SOCKS5), or a Mullvad WireGuard relay name such as
/// `se-sto-wg-001`, which stands for that relay's SOCKS5 proxy.
fn relay_of(word: &str) -> Option<(String, String)> {
    let mullvad = |cc: &str, city: &str, num: &str| (format!("{cc}-{city}-{num}"), format!("socks5://{cc}-{city}-wg-socks5-{num}.relays.mullvad.net:1080"));
    let alpha = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_lowercase());
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if let [cc, city, "wg", num] = word.split('-').collect::<Vec<_>>()[..]
        && alpha(cc, 2)
        && alpha(city, 3)
        && digits(num)
    {
        return Some(mullvad(cc, city, num));
    }
    let url = if word.contains("://") {
        word.to_string()
    } else {
        let (host, port) = word.rsplit_once(':')?;
        // A host has a dot or is a bracketed IPv6 address, so "12:30" in a note is not a relay.
        (port.parse::<u16>().is_ok() && (host.contains('.') || host.starts_with('['))).then(|| format!("socks5://{word}"))?
    };
    let p = ParsedProxy::parse(&url).ok()?;
    // A game connection can only go through SOCKS5, so nothing else is a relay here.
    if p.scheme != crate::egress::ProxyScheme::Socks5 {
        return None;
    }
    if let Some(rest) = p.host.strip_suffix(".relays.mullvad.net")
        && let [cc, city, "wg", "socks5", num] = rest.split('-').collect::<Vec<_>>()[..]
    {
        return Some((format!("{cc}-{city}-{num}"), url));
    }
    // Route ids stay plain: "198.51.100.7-1080".
    let id = p.host_port().chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_') { c } else { '-' }).collect::<String>();
    Some((id.trim_matches('-').to_string(), url))
}

/// Every relay in a pasted or imported list, one per line at most, in order, without repeats. Lines are
/// scanned for the first word that is a relay, so lists from TOML, Markdown tables or notes read as they are.
pub fn parse(text: &str) -> Vec<Relay> {
    let mut out: Vec<Relay> = vec![];
    for line in text.lines().map(str::trim).filter(|l| !l.starts_with('#')) {
        let words = line.split(|c: char| c.is_whitespace() || matches!(c, ',' | '|' | ';'));
        let strip = |w: &str| {
            let w = w.trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | '<' | '>' | '(' | ')' | '*'));
            // Brackets go, except around an IPv6 address ("[2001:db8::1]:1080").
            if w.starts_with('[') && w.contains("]:") { w.to_string() } else { w.trim_matches(|c: char| matches!(c, '[' | ']')).to_string() }
        };
        let Some((word, (id, proxy))) = words.map(strip).find_map(|w| relay_of(&w).map(|r| (w, r))) else { continue };
        if out.iter().any(|r| r.id == id) {
            continue;
        }
        // The rest of a plain line is its label; a `key = value` line has none worth showing.
        let label = if line.contains('=') { String::new() } else { line.replacen(&word, "", 1).trim_matches(|c: char| c.is_whitespace() || "|-,;:\"'`".contains(c)).to_string() };
        out.push(Relay { id, proxy, label });
    }
    out
}

pub fn list_path() -> PathBuf {
    fleet::data_dir().join("relays.txt")
}

fn results_path() -> PathBuf {
    fleet::data_dir().join("probes.jsonl")
}

pub fn read_list() -> String {
    std::fs::read_to_string(list_path()).unwrap_or_default()
}

/// Replace the list; it may hold proxy credentials, so only the owner can read it.
pub fn write_list(text: &str) -> Result<usize> {
    crate::config::write_private(&list_path(), text)?;
    Ok(parse(text).len())
}

/// The last recorded result for each relay id.
fn last_results() -> std::collections::HashMap<String, Value> {
    let text = std::fs::read_to_string(results_path()).unwrap_or_default();
    text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).filter_map(|v| Some((v["id"].as_str()?.to_string(), v))).collect()
}

fn record(row: &Value) -> Result<()> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let mut f = std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(results_path())?;
    writeln!(f, "{row}")?;
    Ok(())
}

#[derive(Debug, Clone, Default)]
pub struct Options {
    pub worker: String,
    pub relays: Vec<String>,
    pub max_tests: usize,
    pub max_ping: f64,
    pub all: bool,
    pub retest: bool,
    pub dry_run: bool,
    pub hold_secs: f64,
}

impl Options {
    pub fn parse(args: &[&str]) -> Result<Self> {
        let mut o = Options { hold_secs: 6.0, ..Default::default() };
        let mut it = args.iter();
        let value = |flag: &str, it: &mut std::slice::Iter<&str>| it.next().map(|s| s.to_string()).with_context(|| format!("{flag} needs a value"));
        while let Some(a) = it.next() {
            match *a {
                "-r" | "--relay" => o.relays.push(value(a, &mut it)?),
                "-n" | "--max" => o.max_tests = value(a, &mut it)?.parse().context("--max takes a number")?,
                "--max-ping" => o.max_ping = value(a, &mut it)?.parse().context("--max-ping takes milliseconds")?,
                "--hold" => o.hold_secs = value(a, &mut it)?.parse().context("--hold takes seconds")?,
                "--all" => o.all = true,
                "--retest" => o.retest = true,
                "--dry-run" => o.dry_run = true,
                w if !w.starts_with('-') && o.worker.is_empty() => o.worker = w.to_string(),
                other => bail!("unknown probe option {other}"),
            }
        }
        ensure!(!o.worker.is_empty(), "probe run <worker> [-r <relay>]... [-n <tests>] [--max-ping <ms>] [--all] [--retest] [--dry-run] [--hold <s>]");
        ensure!(o.hold_secs.is_finite() && (1.0..=120.0).contains(&o.hold_secs), "--hold must be 1 to 120 seconds");
        Ok(o)
    }
}

struct Job {
    running: bool,
    worker: String,
    started_ms: i64,
    log: Vec<String>,
    passes: Vec<String>,
    cancel: Arc<AtomicBool>,
    /// The worker this probe paused, until it is resumed.
    paused: Option<String>,
    /// The throwaway daemon running now, and its folder (it holds a copy of the token cache).
    child: Option<(u32, PathBuf)>,
}

static JOB: Mutex<Option<Job>> = Mutex::new(None);

fn say(line: String) {
    tracing::info!("probe: {line}");
    if let Some(j) = JOB.lock().unwrap().as_mut() {
        j.log.push(line);
        let over = j.log.len().saturating_sub(500);
        j.log.drain(..over);
    }
}

fn cancelled() -> bool {
    JOB.lock().unwrap().as_ref().is_none_or(|j| j.cancel.load(Ordering::SeqCst))
}

/// `probe [status] | probe run <worker> [options] | probe stop | probe list`
pub fn command(args: &[&str]) -> Result<String> {
    match args.first().copied().unwrap_or("status") {
        "status" => Ok(status_text()),
        "list" => {
            let last = last_results();
            let relays = parse(&read_list());
            ensure!(!relays.is_empty(), "the relay list is empty: paste or import one in the dashboard (Relays), or write {}", list_path().display());
            Ok(relays
                .iter()
                .map(|r| {
                    let l = last.get(&r.id);
                    let verdict = l.and_then(|v| v["result"].as_str()).unwrap_or("untested");
                    format!("{:<16} {:<12} {:<34} {}", r.id, verdict, ParsedProxy::parse(&r.proxy).map(|p| p.redacted_url()).unwrap_or_default(), r.label)
                })
                .collect::<Vec<_>>()
                .join("\n"))
        }
        "stop" => {
            let j = JOB.lock().unwrap();
            let j = j.as_ref().filter(|j| j.running).context("no probe is running")?;
            j.cancel.store(true, Ordering::SeqCst);
            Ok("stopping after the current relay".into())
        }
        "run" => {
            let o = Options::parse(&args[1..])?;
            start(o)
        }
        other => bail!("unknown probe command {other}: probe [status|list|run|stop]"),
    }
}

fn status_text() -> String {
    let j = JOB.lock().unwrap();
    let Some(j) = j.as_ref() else { return "no probe has run since the daemon started".into() };
    let head = if j.running { format!("probe running with {}", j.worker) } else { format!("last probe with {} (finished)", j.worker) };
    format!("{head}\n{}", j.log.join("\n"))
}

pub fn state() -> Value {
    let last = last_results();
    let relays: Vec<Value> = parse(&read_list())
        .iter()
        .map(|r| json!({"id": r.id, "label": r.label, "via": ParsedProxy::parse(&r.proxy).map(|p| p.redacted_url()).unwrap_or_default(), "last": last.get(&r.id)}))
        .collect();
    let j = JOB.lock().unwrap();
    let job = j.as_ref().map(|j| {
        let passes: Vec<Value> = j.passes.iter().map(|id| json!({"id": id})).collect();
        json!({"running": j.running, "worker": j.worker, "started_ms": j.started_ms, "log": j.log.iter().rev().take(200).rev().collect::<Vec<_>>(), "passes": passes})
    });
    json!({"relays": relays, "job": job})
}

fn start(o: Options) -> Result<String> {
    let c = ctx();
    let w = c.cfg.workers.iter().find(|w| w.id == o.worker).with_context(|| format!("unknown worker {}", o.worker))?.clone();
    let (mode, connected, crash_loop) = fleet::try_with_worker(&w.id, |rt| (rt.mode, rt.connected, rt.crash_loop)).context("worker not loaded")?;
    // A live test would kick an account that is online in the daemon: it sits the probe out, paused.
    // One stopped by a crash loop stays stopped (resuming it afterwards would clear that stop).
    let pause = mode == Mode::Active && !crash_loop && !o.dry_run;
    ensure!(pause || o.dry_run || !connected, "{} is still connected; try again in a moment", w.id);
    ensure!(!parse(&read_list()).is_empty(), "the relay list is empty: paste or import one in the dashboard first");
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let mut j = JOB.lock().unwrap();
        ensure!(!j.as_ref().is_some_and(|j| j.running), "a probe is already running; probe stop first");
        *j = Some(Job { running: true, worker: w.id.clone(), started_ms: now_ms(), log: vec![], passes: vec![], cancel, paused: pause.then(|| w.id.clone()), child: None });
    }
    let what = if o.dry_run { "dry run" } else { "live tests" };
    let reply = format!("probe started with {} ({what}); follow it with: probe status, or on the dashboard", o.worker);
    tokio::task::spawn_local(async move {
        if pause {
            fleet::pause(&w.id, "paused for a relay probe");
            say(format!("{} paused for the probe; it resumes when the probe ends", w.id));
        }
        let offline = !pause || fleet::wait_until(Duration::from_secs(10), || fleet::try_with_worker(&w.id, |rt| !rt.connected).unwrap_or(true)).await;
        if !offline {
            say(format!("stopped: {} is still online after 10 s, so a test would kick it", w.id));
        } else if let Err(e) = run(&w, &o).await {
            say(format!("stopped: {e:#}"));
        }
        // Unless the operator took it in hand meanwhile.
        if pause && fleet::try_with_worker(&w.id, |rt| rt.mode) == Some(Mode::Paused) {
            fleet::resume(&w.id, format!("{} resumed after the probe", w.id));
            say(format!("{} resumed", w.id));
        }
        if let Some(j) = JOB.lock().unwrap().as_mut() {
            j.running = false;
            j.paused = None;
        }
    });
    Ok(reply)
}

struct Measured {
    relay: Relay,
    ms: f64,
    exit: String,
}

/// Milliseconds for the relay to open a connection to the server (best of two), or None.
async fn connect_ms(proxy: &ParsedProxy, target: SocketAddr) -> Option<f64> {
    let to = TargetAddr::Ip(target.ip(), target.port());
    let mut best: Option<f64> = None;
    for _ in 0..2 {
        let t0 = Instant::now();
        if let Ok(Ok(_)) = tokio::time::timeout(Duration::from_millis(3500), crate::gateway::dial_via_proxy(proxy, None, &to)).await {
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            best = Some(best.map_or(ms, |b: f64| b.min(ms)));
        }
    }
    best
}

fn keys(egress: &str) -> HashSet<EgressKey> {
    let c = ctx();
    egress_keys(egress, c.cfg.unique_egress_v4_prefix, c.cfg.unique_egress_v6_prefix).into_iter().collect()
}

async fn run(w: &Worker, o: &Options) -> Result<()> {
    let c = ctx();
    let target = fleet::resolved_socket().context("the server address is not resolved yet (is the preflight passing?)")?;
    let last = last_results();
    let wanted: Vec<String> = o.relays.iter().map(|r| r.replace("-wg-", "-")).collect();
    let taken = taken_keys(&[&w.route]).await.map_err(|e| anyhow::anyhow!("cannot look up this machine's own exit, so nothing can be checked against it: {e}"))?;
    let in_use: HashSet<String> = fleet::all_routes().iter().filter_map(|(r, ..)| r.parsed_proxy().ok().flatten().map(|p| p.host_port())).collect();
    let owner = fleet::worker_egress_owner(w);

    let pool: Vec<Relay> = parse(&read_list())
        .into_iter()
        .filter(|r| wanted.is_empty() || wanted.contains(&r.id))
        .filter(|r| !in_use.contains(&r.parsed().host_port()))
        .filter(|r| o.retest || !wanted.is_empty() || last.get(&r.id).and_then(|v| v["verdict"].as_str()) != Some("blocked"))
        .collect();
    ensure!(!pool.is_empty(), "no relay left to test (already used by a route, recorded as blocked, or not in the list)");
    say(format!("measuring {} relays to {} ({target})...", pool.len(), fleet::server()));
    let mut set = tokio::task::JoinSet::new();
    let gate = Arc::new(tokio::sync::Semaphore::new(12));
    let (taken, owner) = (Arc::new(taken), Arc::new(owner));
    for r in pool {
        let (gate, taken, owner) = (gate.clone(), taken.clone(), owner.clone());
        let require_ipv6 = c.cfg.require_ipv6;
        set.spawn(async move {
            let _slot = gate.acquire().await.ok()?;
            let p = r.parsed();
            let exit = lookup_exit(&p, require_ipv6).await.unwrap_or_default();
            // A relay whose exit cannot be this account's is never dialled to the server.
            if let Some(why) = excluded(&exit, &taken, &owner) {
                return Some(Err(format!("{:<16} skipped: {why}", r.id)));
            }
            let ms = connect_ms(&p, target).await?;
            Some(Ok(Measured { relay: r, ms, exit }))
        });
    }
    let mut ranked: Vec<Measured> = vec![];
    while let Some(done) = set.join_next().await {
        match done {
            Ok(Some(Ok(m))) if o.max_ping <= 0.0 || m.ms <= o.max_ping => ranked.push(m),
            Ok(Some(Err(skipped))) => say(skipped),
            _ => {}
        }
    }
    ranked.sort_by(|a, b| a.ms.total_cmp(&b.ms));
    say(format!("{} answered{}", ranked.len(), if o.max_ping > 0.0 { format!(" within {} ms", o.max_ping) } else { String::new() }));

    let (mut tested, mut passed) = (0, 0);
    for m in ranked {
        if cancelled() {
            say("stopped by the operator".into());
            break;
        }
        if o.max_tests > 0 && tested >= o.max_tests {
            break;
        }
        let label = format!("{:<16} {:6.1} ms {}", m.relay.id, m.ms, m.relay.label);
        if o.dry_run {
            say(format!("{label}  {}  (dry run)", m.exit));
            continue;
        }
        // The test logs the account in from this exit, so from now on it is that account's, like any login.
        if c.cfg.unique_egress
            && let Err(conflict) = c.db.claim_egress_checked(&m.exit, &owner, c.cfg.unique_egress_v4_prefix, c.cfg.unique_egress_v6_prefix)
        {
            say(format!("{label}  skipped: {}", conflict.reason()));
            continue;
        }
        let (verdict, detail) = live_test(w, &m.relay, &m.exit, o.hold_secs).await;
        tested += 1;
        say(format!("{label}  {}  {verdict}: {detail}", m.exit));
        let lasting = match verdict {
            "PASS" => "pass",
            "BLOCKED" => "blocked",
            _ => "unknown",
        };
        record(&json!({"id": m.relay.id, "at_ms": now_ms(), "verdict": lasting, "result": verdict, "worker": w.id, "ms": (m.ms * 10.0).round() / 10.0, "exit": m.exit, "detail": detail}))?;
        if verdict == "PASS" {
            passed += 1;
            if let Some(j) = JOB.lock().unwrap().as_mut() {
                j.passes.push(m.relay.id.clone());
            }
            if !o.all {
                break;
            }
        }
    }
    say(match (o.dry_run, passed) {
        (true, _) => "dry run done".into(),
        (false, 0) => format!("none passed ({tested} tested)"),
        (false, n) => format!("{n} passed: `set-route {} <relay>` (Use for on the dashboard) puts the account on one", w.id),
    });
    Ok(())
}

/// Why an exit cannot be this worker's, if it cannot: none seen, another account's or this
/// machine's (pins), or on record for another account.
fn excluded(exit: &str, taken: &HashSet<EgressKey>, owner: &str) -> Option<String> {
    let c = ctx();
    if exit.is_empty() {
        return Some(format!("no exit address{}", if c.cfg.require_ipv6 { " with IPv6" } else { "" }));
    }
    if !keys(exit).is_disjoint(taken) {
        return Some("shares an address or prefix with another account or this machine".into());
    }
    if c.cfg.unique_egress
        && let Err(conflict) = c.db.check_egress_conflict(exit, owner, c.cfg.unique_egress_v4_prefix, c.cfg.unique_egress_v6_prefix)
    {
        return Some(conflict.reason());
    }
    None
}

/// Exits other accounts own: pins of the routes not named (configured or recorded) and this
/// machine's own exit. The ledger is checked on its own, per address.
async fn taken_keys(skip: &[&str]) -> Result<HashSet<EgressKey>, String> {
    let c = ctx();
    let mut taken: HashSet<EgressKey> = HashSet::new();
    for (r, ..) in fleet::all_routes().iter().filter(|(r, ..)| !skip.contains(&r.id.as_str())) {
        for pin in [r.expect.as_deref(), r.expect_fallback.as_deref(), c.db.pinned_egress(&r.id).as_deref()].into_iter().flatten() {
            taken.extend(keys(pin));
        }
    }
    taken.extend(keys(&crate::egress::probe_urls(None, &[], false).await?));
    Ok(taken)
}

/// `set-route <worker> <to>`: put a worker on another route, saved to the config; the caller restarts
/// the daemon. `to` is a route in the config, or a relay or proxy, which becomes a new route pinned
/// to the exit it shows now. An exit another account or this machine owns is refused.
pub async fn set_route(w: &Worker, to: &str) -> Result<String> {
    let c = ctx();
    let probing = || JOB.lock().unwrap().as_ref().is_some_and(|j| j.running);
    ensure!(!probing(), "a probe is running; wait for it to end or stop it first");
    // A relay is named by its id in the list, or written out (Mullvad name, proxy URL, host:port).
    let relay = if c.cfg.routes.iter().any(|r| r.id == to) { None } else { parse(&read_list()).into_iter().find(|r| r.id == to).or_else(|| parse(to).pop()) };
    let id = relay.as_ref().map_or(to, |r| r.id.as_str()).to_string();
    let existing = c.cfg.routes.iter().find(|r| r.id == id);
    ensure!(existing.is_some() || relay.is_some(), "{to} is not a route in the config, a relay name or a proxy");
    ensure!(id != w.route, "{} is already on {id}", w.id);
    if c.cfg.unique_egress {
        if let Some(other) = c.cfg.workers.iter().find(|o| o.route == id) {
            bail!("{id} already carries {}: each account needs a route of its own", other.id);
        }
        let mod_bot = c.dyn_bots.lock().unwrap().values().find(|b| b.route_id.as_deref() == Some(id.as_str())).map(|b| b.username.clone());
        if let Some(bot) = mod_bot {
            bail!("{id} carries the mod's account {bot}: each account needs a route of its own");
        }
        // A [[client]]'s route is where that player's own game leaves from.
        if let Some(cl) = c.cfg.clients.iter().find(|cl| cl.route == id && !cl.player.eq_ignore_ascii_case(w.player())) {
            bail!("{id} is the route of {}'s own game: each account needs a route of its own", cl.player);
        }
    }
    // Where it will leave from: the pin of a configured route, what a new one shows now.
    let (exit, block) = match (existing, relay) {
        (Some(r), _) => {
            let pin = r.expect.clone().or_else(|| c.db.pinned_egress(&r.id));
            (pin.with_context(|| format!("{id} has not shown its exit yet, so it cannot be checked; nothing changed"))?, None)
        }
        (None, Some(r)) => {
            let exit = lookup_exit(&r.parsed(), c.cfg.require_ipv6).await.map_err(|e| anyhow::anyhow!("no exit address through {}: {e}", r.id))?;
            let block = route_block(&r, &exit);
            (exit, Some(block))
        }
        (None, None) => unreachable!(),
    };
    if c.cfg.unique_egress {
        let taken = taken_keys(&[&w.route, &id]).await.map_err(|e| anyhow::anyhow!("cannot look up this machine's own exit ({e}); nothing changed"))?;
        ensure!(keys(&exit).is_disjoint(&taken), "{exit} shares an address or prefix with another account or this machine; nothing changed");
        if let Err(conflict) = c.db.check_egress_conflict(&exit, &fleet::worker_egress_owner(w), c.cfg.unique_egress_v4_prefix, c.cfg.unique_egress_v6_prefix) {
            bail!("{}; nothing changed", conflict.reason());
        }
    }
    ensure!(!probing(), "a probe started meanwhile; nothing changed");
    let path = Path::new(&c.config_path);
    let text = std::fs::read_to_string(path)?;
    crate::config::write_private(path, &crate::config::with_worker_route(&text, &w.id, w.player(), &id, block.as_deref())?)?;
    Ok(format!("{} now leaves through {id}, pinned to {exit} (saved to {}); restarting the daemon", w.id, c.config_path))
}

/// A relay's exit, asked up to three times while IPv6 is missing, so a passing hiccup is not
/// taken (and pinned) for an IPv4-only exit.
async fn lookup_exit(p: &ParsedProxy, require_ipv6: bool) -> Result<String, String> {
    let mut best = Err("no answer".to_string());
    for _ in 0..3 {
        match crate::egress::probe_urls(Some(p), &[], require_ipv6).await {
            Ok(seen) if crate::db::has_ipv6(&seen) => return Ok(seen),
            Ok(seen) => best = Ok(seen),
            Err(e) if best.is_err() => best = Err(e),
            Err(_) => {}
        }
    }
    best
}

pub fn route_block(r: &Relay, exit: &str) -> String {
    let v4 = exit.split_whitespace().find(|a| a.parse::<std::net::Ipv4Addr>().is_ok());
    let fallback = match v4 {
        Some(v4) if v4 != exit.trim() => format!("expect_fallback = {v4:?}\n"),
        _ => String::new(),
    };
    format!("[[route]]\nid = {:?}\nproxy = {:?}\nauto_check = true\nexpect = {:?}\n{fallback}", r.id, r.proxy, exit.trim())
}

fn toml_str(s: &str) -> String {
    format!("{s:?}")
}

/// The throwaway daemon's config: the one account, on the relay under test, nothing else.
fn probe_config(dir: &Path, w: &Worker, r: &Relay, exit: &str) -> String {
    let c = ctx();
    let p = |name: &str| toml_str(&dir.join(name).to_string_lossy());
    // The throwaway runs in `dir`, so a preflight script given relative to this daemon's directory is made absolute.
    let cwd = std::env::current_dir().unwrap_or_default();
    let preflight: Vec<String> = c
        .cfg
        .preflight_cmd
        .iter()
        .enumerate()
        .map(|(i, a)| if i == 0 && a.contains('/') && !a.starts_with('/') { toml_str(&cwd.join(a).to_string_lossy()) } else { toml_str(a) })
        .collect();
    let mut route = route_block(r, exit);
    route.push('\n');
    format!(
        "server = {}\ndb = {}\nsocket = {}\ngateway_socket = {}\nauth_cache = {}\nfixtures = {}\nbackups = {}\nbackup_keep = 0\n\
         cpu_affinity = \"off\"\nunique_egress = true\nunique_egress_v4_prefix = {}\nunique_egress_v6_prefix = {}\nrequire_ipv6 = {}\npreflight_cmd = [{}]\n\n\
         {route}[[worker]]\nid = {}\naccount = {}\nroute = {}\nprism_profile = {}\n",
        toml_str(&fleet::server()),
        p("probe.db"),
        // Relative (it runs in `dir`): a socket path must stay under 108 bytes, and runtime directories can be long.
        toml_str("probe.sock"),
        toml_str("gateway.sock"),
        p("auth.cred"),
        p("fixtures"),
        p("backups"),
        c.cfg.unique_egress_v4_prefix,
        c.cfg.unique_egress_v6_prefix,
        c.cfg.require_ipv6,
        preflight.join(", "),
        toml_str(&w.id),
        toml_str(&w.account),
        toml_str(&r.id),
        toml_str(&w.prism_profile),
    )
}

/// What the throwaway daemon's audit log says so far: a verdict once there is one.
fn verdict_of(db: &Path, connected_since: &mut Option<Instant>, hold: Duration) -> Option<(&'static str, String)> {
    let con = rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    let mut stmt = con.prepare("SELECT type, body FROM audit_events ORDER BY id").ok()?;
    let rows: Vec<(String, String)> = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).ok()?.flatten().collect();
    let (mut online, mut reasons) = (false, Vec::<String>::new());
    for (kind, body) in rows {
        let v: Value = serde_json::from_str(&body).unwrap_or_default();
        match kind.as_str() {
            "RouteChecked" if v["ok"] == false => return Some(("ROUTE_FAILED", v["detail"].as_str().unwrap_or_default().to_string())),
            "ConnectionChanged" => {
                online = v["connected"] == true;
                if let Some(r) = v["reason"].as_str().filter(|r| !online && !r.is_empty()) {
                    reasons.push(r.to_string());
                }
            }
            "Disconnect" => reasons.extend(v["reason"].as_str().filter(|r| !r.is_empty()).map(String::from)),
            _ => {}
        }
    }
    let first_line = |t: &str| t.lines().next().unwrap_or_default().to_string();
    if !online && let Some(text) = reasons.last() {
        if text.to_lowercase().contains("internet provider") {
            return Some(("BLOCKED", first_line(text)));
        }
        if reasons.len() > 1 {
            return Some(("REJECTED", first_line(text)));
        }
    }
    if online {
        let since = *connected_since.get_or_insert_with(Instant::now);
        if since.elapsed() >= hold {
            return Some(("PASS", "stayed connected".into()));
        }
    } else {
        *connected_since = None;
    }
    None
}

/// Join with the account through `r` in a throwaway daemon: PASS, BLOCKED, REJECTED, ROUTE_FAILED, TIMEOUT or ERROR.
async fn live_test(w: &Worker, r: &Relay, exit: &str, hold_secs: f64) -> (&'static str, String) {
    let runtime = std::env::var("XDG_RUNTIME_DIR").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| format!("/run/user/{}", unsafe { libc::getuid() }));
    let dir = PathBuf::from(&runtime).join(format!("tazzyronth-probe-{}", crate::db::new_id()));
    let res = live_test_in(&dir, &runtime, w, r, exit, hold_secs).await;
    let _ = std::fs::remove_dir_all(&dir);
    res.unwrap_or_else(|e| ("ERROR", format!("{e:#}")))
}

async fn live_test_in(dir: &Path, runtime: &str, w: &Worker, r: &Relay, exit: &str, hold_secs: f64) -> Result<(&'static str, String)> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let c = ctx();
    std::fs::DirBuilder::new().mode(0o700).create(dir)?;
    // Its decrypted token cache goes under a runtime directory of its own; systemd-creds still needs the real one.
    let fake = dir.join("run");
    std::fs::DirBuilder::new().mode(0o700).create(&fake)?;
    std::os::unix::fs::symlink(Path::new(runtime).join("systemd"), fake.join("systemd"))?;
    // Offline accounts have no tokens, so there may be no cache to copy.
    let sealed = &c.cfg.auth_cache;
    if sealed.exists() {
        std::fs::copy(sealed, dir.join("auth.cred")).with_context(|| format!("copying {}", sealed.display()))?;
    }
    for key in ["tazzy-seal.key", "tazzy-seal.key.cred"] {
        let from = sealed.parent().unwrap_or(Path::new(".")).join(key);
        if from.exists() {
            std::fs::copy(&from, dir.join(key))?;
        }
    }
    let cfg_path = dir.join("probe.toml");
    std::fs::write(&cfg_path, probe_config(dir, w, r, exit))?;
    std::fs::set_permissions(&cfg_path, std::fs::Permissions::from_mode(0o600))?;
    let log = std::fs::File::create(dir.join("daemon.log"))?;
    let exe = std::env::current_exe()?;
    let mut cmd = tokio::process::Command::new(&exe);
    // A daemon that dies takes its throwaway along; a restart in place (exec) is handled by on_exit.
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            Ok(())
        });
    }
    let mut child = cmd
        .args(["-c".as_ref(), cfg_path.as_os_str(), "run".as_ref()])
        .current_dir(dir)
        .env("XDG_RUNTIME_DIR", &fake)
        .env("NO_COLOR", "1")
        .env_remove("TAZZY_WEBHOOK")
        .env_remove("TAZZY_CONFIG")
        .stdin(std::process::Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .kill_on_drop(true)
        .spawn()
        .context("starting the throwaway daemon")?;
    set_child(child.id().map(|pid| (pid, dir.to_path_buf())));
    let (db, hold) = (dir.join("probe.db"), Duration::from_secs_f64(hold_secs));
    let deadline = Instant::now() + Duration::from_secs(40) + hold;
    let mut since = None;
    let verdict = loop {
        if let Ok(Some(status)) = child.try_wait() {
            let tail = std::fs::read_to_string(dir.join("daemon.log")).unwrap_or_default();
            let tail: Vec<&str> = tail.lines().filter(|l| !l.trim().is_empty()).collect();
            let tail = tail[tail.len().saturating_sub(2)..].join(" / ");
            break ("ERROR", format!("the throwaway daemon exited ({status}): {tail}"));
        }
        if let Some(v) = verdict_of(&db, &mut since, hold) {
            break (v.0, v.1);
        }
        if Instant::now() >= deadline {
            break ("TIMEOUT", "no connection within 40 s".into());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    // Leave the server cleanly, then make sure it is gone.
    let bye = tokio::process::Command::new(&exe).args(["-c".as_ref(), cfg_path.as_os_str(), "shutdown".as_ref()]).current_dir(dir).kill_on_drop(true).output();
    let _ = tokio::time::timeout(Duration::from_secs(10), bye).await;
    if tokio::time::timeout(Duration::from_secs(5), child.wait()).await.is_err() {
        let _ = child.kill().await;
    }
    set_child(None);
    Ok(verdict)
}

fn set_child(child: Option<(u32, PathBuf)>) {
    if let Some(j) = JOB.lock().unwrap().as_mut() {
        j.child = child;
    }
}

/// The daemon is about to exit or exec itself: end a throwaway daemon still running (an exec
/// keeps it alive otherwise) and hand a worker the probe paused back as active, so the next
/// start connects it.
pub fn on_exit() {
    // Taken out under the lock (held only briefly anywhere), acted on after it is released.
    let (child, paused) = match JOB.lock().unwrap_or_else(|e| e.into_inner()).as_mut().filter(|j| j.running) {
        Some(j) => (j.child.take(), j.paused.take()),
        None => return,
    };
    if let Some((pid, dir)) = child {
        // Our own unreaped child, so the pid cannot have been reused. Reaped here: after an exec nothing would.
        unsafe {
            libc::kill(pid as i32, libc::SIGKILL);
            libc::waitpid(pid as i32, std::ptr::null_mut(), 0);
        }
        let _ = std::fs::remove_dir_all(dir);
    }
    if let Some(w) = paused
        && fleet::try_with_worker(&w, |rt| rt.mode) == Some(Mode::Paused)
    {
        ctx().db.set_worker_mode(&w, Mode::Active.name());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_are_read_from_any_text() {
        let text = r#"
# my relays
[[relay]]
host = "at-vie-wg-002"
city = "Vienna, Austria"
entry = "198.51.100.2"
note = "2026-11-21 12:30 checked"

| se-sto-wg-001 | Stockholm |
socks5://user:p%40ss@proxy.example.net:1080 office
http://10.0.0.5:3128 not usable for a game
socks4://10.0.0.6:1080
198.51.100.7:1080 rented
at-vie-wg-002 again
bg-sof-wg-socks5-002.relays.mullvad.net:1080
`[2001:db8::7]:1080` v6 only
"#;
        let got = parse(text);
        let ids: Vec<&str> = got.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["at-vie-002", "se-sto-001", "proxy.example.net-1080", "198.51.100.7-1080", "bg-sof-002", "2001-db8--7--1080"], "HTTP and SOCKS4 proxies are not relays");
        assert_eq!(got[0].proxy, "socks5://at-vie-wg-socks5-002.relays.mullvad.net:1080");
        assert_eq!(got[0].label, "", "a key = value line has no label");
        assert_eq!(got[1].label, "Stockholm");
        assert_eq!(got[2].proxy, "socks5://user:p%40ss@proxy.example.net:1080", "credentials are kept for use");
        assert_eq!(got[2].label, "office");
        assert_eq!(got[3].proxy, "socks5://198.51.100.7:1080");
        assert_eq!(got[4].proxy, "socks5://bg-sof-wg-socks5-002.relays.mullvad.net:1080");
        assert_eq!(got[5].proxy, "socks5://[2001:db8::7]:1080");
        assert!(parse("12:30 lunch\nentry = \"198.51.100.2\"\nnot-a-relay-name").is_empty());
    }

    #[test]
    fn route_blocks_pin_both_exits_with_the_v4_one_as_fallback() {
        let r = Relay { id: "se-sto-001".into(), proxy: "socks5://se-sto-wg-socks5-001.relays.mullvad.net:1080".into(), label: String::new() };
        let block = route_block(&r, "203.0.113.40 2001:db8:40::1");
        let parsed: toml::Value = toml::from_str(&block).unwrap();
        let route = &parsed["route"][0];
        assert_eq!(route["expect"].as_str(), Some("203.0.113.40 2001:db8:40::1"));
        assert_eq!(route["expect_fallback"].as_str(), Some("203.0.113.40"));
        assert_eq!(route["auto_check"].as_bool(), Some(true));
        assert!(!route_block(&r, "203.0.113.40").contains("expect_fallback"), "no fallback when there is only one exit");
    }

    #[test]
    fn options_parse_and_refuse_nonsense() {
        let o = Options::parse(&["alt-01", "-r", "se-sto-wg-001", "-n", "3", "--max-ping", "80", "--dry-run"]).unwrap();
        assert_eq!((o.worker.as_str(), o.relays.len(), o.max_tests, o.max_ping, o.dry_run, o.all), ("alt-01", 1, 3, 80.0, true, false));
        assert!(Options::parse(&[]).is_err());
        assert!(Options::parse(&["alt-01", "--hold", "0"]).is_err());
        assert!(Options::parse(&["alt-01", "--bogus"]).is_err());
    }
}
