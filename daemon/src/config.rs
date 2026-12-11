use std::{collections::HashMap, os::unix::fs::PermissionsExt, path::PathBuf};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub server: String,
    #[serde(default = "default_db")]
    pub db: PathBuf,
    #[serde(default = "default_socket")]
    pub socket: PathBuf,
    /// Fail-closed local SOCKS5 gateway socket (mode 0600) for in-game IP-pinned account switching.
    #[serde(default = "default_gateway_socket")]
    pub gateway_socket: PathBuf,
    #[serde(default = "default_fixtures")]
    pub fixtures: PathBuf,
    /// Where the daily copies of the state database go.
    #[serde(default = "default_backups")]
    pub backups: PathBuf,
    /// How many daily copies to keep. 0 turns them off.
    #[serde(default = "default_backup_keep")]
    pub backup_keep: usize,
    /// Encrypted token cache (systemd-creds or portable AES-256-GCM depending on vault_mode).
    #[serde(default = "default_auth")]
    pub auth_cache: PathBuf,
    /// "auto" (systemd-creds when available, else AES-256-GCM), "systemd-creds", or "aes-gcm".
    #[serde(default)]
    pub vault_mode: crate::vault::VaultMode,
    /// "auto" pins to the efficiency cores of a hybrid CPU, "off" pins nothing, or a list like "8-23".
    #[serde(default = "default_affinity")]
    pub cpu_affinity: String,
    /// Worker threads of the client engine.
    #[serde(default = "default_threads")]
    pub ecs_threads: usize,
    #[serde(default = "default_route_interval")]
    pub route_interval_secs: f64,
    /// How soon a failing route or preflight is looked at again, between the regular checks.
    #[serde(default = "default_route_retry")]
    pub route_retry_secs: f64,
    /// Each account gets a route of its own and may only leave through an address and
    /// network prefix no other account has ever used. Turn off only for local tests.
    #[serde(default = "default_true")]
    pub unique_egress: bool,
    /// IPv4 prefix length owned exclusively by one account when `unique_egress` is on
    /// (24 = whole /24 subnet; 32 = exact address only).
    #[serde(default = "default_v4_prefix")]
    pub unique_egress_v4_prefix: u8,
    /// IPv6 prefix length owned exclusively by one account when `unique_egress` is on
    /// (48 = whole /48 site prefix, 64 = /64 subnet, 128 = exact address only).
    #[serde(default = "default_v6_prefix")]
    pub unique_egress_v6_prefix: u8,
    /// Require every checked route to report an IPv6 egress address.
    #[serde(default)]
    pub require_ipv6: bool,
    /// How often each account's token is checked and, once expired, renewed. 0 turns it off.
    #[serde(default = "default_token_refresh")]
    pub token_refresh_hours: f64,
    /// Must exit 0 before any worker may be online (e.g., an optional VPN/network preflight script).
    /// Its first line of output is the reason shown when it fails.
    #[serde(default)]
    pub preflight_cmd: Vec<String>,
    #[serde(default)]
    pub guard: Guard,
    #[serde(default)]
    pub dashboard: Dashboard,
    #[serde(default)]
    pub notify: Notify,
    #[serde(default)]
    pub watch: Watch,
    #[serde(default)]
    pub takeover: Takeover,
    #[serde(default)]
    pub collect: Collect,
    #[serde(default)]
    pub reconnect: Reconnect,
    #[serde(default, rename = "route")]
    pub routes: Vec<Route>,
    #[serde(default, rename = "worker")]
    pub workers: Vec<Worker>,
    #[serde(default, rename = "farm")]
    pub farms: Vec<Farm>,
    /// Players whose game client (started from Prism through `tazzyronth play`) must leave through
    /// a route. A worker's own player always uses the worker's route.
    #[serde(default, rename = "client")]
    pub clients: Vec<Client>,
    #[serde(default, rename = "adapter")]
    pub adapters: HashMap<String, Adapter>,
}

fn default_db() -> PathBuf {
    "tazzyronth.db".into()
}
fn default_socket() -> PathBuf {
    "tazzyronth.sock".into()
}
fn default_gateway_socket() -> PathBuf {
    "tazzyronth-gateway.sock".into()
}
fn default_fixtures() -> PathBuf {
    "fixtures".into()
}
fn default_backups() -> PathBuf {
    "backups".into()
}
fn default_backup_keep() -> usize {
    7
}
fn default_auth() -> PathBuf {
    "auth.cred".into()
}
fn default_affinity() -> String {
    "auto".into()
}
fn default_threads() -> usize {
    3
}
fn default_route_interval() -> f64 {
    300.0
}
fn default_route_retry() -> f64 {
    15.0
}
fn default_true() -> bool {
    true
}
fn default_v4_prefix() -> u8 {
    24
}
fn default_v6_prefix() -> u8 {
    48
}
fn default_token_refresh() -> f64 {
    1.0
}

/// ExploitPreventer and OpSec settings (see src/guard.rs).
#[derive(Deserialize, Clone, Debug)]
#[serde(default, deny_unknown_fields)]
pub struct Guard {
    /// OpSec's chat signing switch. Off: no signing key is requested from Mojang or
    /// given to the server. Workers never chat, so nothing is lost.
    pub chat_signing: bool,
    /// Minimum time between two alerts of the same kind for one worker.
    pub alert_cooldown_secs: f64,
}
impl Default for Guard {
    fn default() -> Self {
        Self { chat_signing: false, alert_cooldown_secs: 600.0 }
    }
}

/// Optional status page in the browser.
#[derive(Deserialize, Clone, Debug, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Dashboard {
    /// "127.0.0.1:8377". Empty turns it off. Only loopback addresses are accepted.
    pub listen: String,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(default, deny_unknown_fields)]
pub struct Notify {
    /// TAZZY_WEBHOOK in the environment overrides this.
    pub discord_webhook: String,
    /// Prepended to critical alerts, e.g. "<@123456789>".
    pub mention: String,
    pub alarm_cmd: Vec<String>,
    /// How many times a player warning or critical alert is posted, so one missed
    /// ping is not a missed alert.
    pub repeat: u32,
    pub repeat_gap_secs: f64,
}
impl Default for Notify {
    fn default() -> Self {
        Self { discord_webhook: String::new(), mention: String::new(), alarm_cmd: vec![], repeat: 3, repeat_gap_secs: 2.0 }
    }
}

#[derive(Deserialize, Clone, Debug)]
#[serde(default, deny_unknown_fields)]
pub struct Watch {
    pub warning_blocks: f64,
    pub critical_blocks: f64,
    pub hysteresis_blocks: f64,
    pub dedupe_secs: f64,
    pub stale_secs: f64,
    /// A player closing in at least this fast (blocks/s) warns before the warning range. 0 disables.
    pub approach_speed: f64,
    pub observation_retention_hours: f64,
    pub ignore_players: Vec<String>,
}
impl Default for Watch {
    fn default() -> Self {
        Self {
            warning_blocks: 80.0,
            critical_blocks: 32.0,
            hysteresis_blocks: 12.0,
            dedupe_secs: 30.0,
            stale_secs: 30.0,
            approach_speed: 2.0,
            observation_retention_hours: 24.0,
            ignore_players: vec![],
        }
    }
}

/// A network path. Workers on it are only connected while its check passes.
#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Route {
    pub id: String,
    /// "socks5://[user:pass@]host:port", "socks4://...", or "http://...". Absent means host route.
    pub proxy: Option<String>,
    /// Optional external check command: exit 0 means healthy; stdout names the egress IP(s).
    #[serde(default)]
    pub check_cmd: Vec<String>,
    /// Optional HTTP(S) IP-echo URLs probed natively in Rust through this route's proxy.
    #[serde(default)]
    pub check_urls: Vec<String>,
    /// Use built-in native Rust egress probing (ipify IPv4/IPv6) when `check_cmd` and `check_urls` are empty.
    #[serde(default)]
    pub auto_check: bool,
    /// Required check output. Absent: the first output seen is pinned.
    pub expect: Option<String>,
    /// Optional backup pinned check output (e.g. IPv4-only egress of the same relay when IPv6 is down).
    #[serde(default)]
    pub expect_fallback: Option<String>,
    /// Let manual game clients on this host route use the machine's current egress.
    #[serde(default)]
    pub allow_any_client_ip: bool,
}

impl Route {
    pub fn parsed_proxy(&self) -> Result<Option<crate::egress::ParsedProxy>> {
        let Some(p) = &self.proxy else { return Ok(None) };
        Ok(Some(crate::egress::ParsedProxy::parse(p).with_context(|| format!("route {}", self.id))?))
    }

    /// host:port of the proxy (or None for host route).
    pub fn proxy_host(&self) -> Result<Option<String>> {
        Ok(self.parsed_proxy()?.map(|p| p.host_port()))
    }

    /// Redacted proxy description safe for logs, JSON state, and alerts.
    pub fn redacted_proxy(&self) -> String {
        match &self.proxy {
            None => "host route".into(),
            Some(raw) => match crate::egress::ParsedProxy::parse(raw) {
                Ok(parsed) => parsed.redacted_url(),
                Err(_) => crate::egress::redact_proxy_url(raw),
            },
        }
    }

    /// True if this route has an active egress verification method (custom command or native Rust HTTP probe).
    pub fn has_egress_check(&self) -> bool {
        !self.check_cmd.is_empty() || !self.check_urls.is_empty() || self.auto_check
    }

    /// True if `seen` matches this route's primary pin (`expect`, else `db_pinned`) or `expect_fallback`.
    pub fn matches_pinned(&self, seen: &str, db_pinned: Option<&str>) -> bool {
        let seen = seen.trim();
        let primary = self.expect.as_deref().or(db_pinned).map(str::trim);
        let fallback = self.expect_fallback.as_deref().map(str::trim);
        match (primary, fallback) {
            (None, None) => true,
            (p, f) => p == Some(seen) || f == Some(seen),
        }
    }

    /// True if `seen` matched the configured `expect_fallback` specifically.
    pub fn is_fallback(&self, seen: &str) -> bool {
        self.expect_fallback.as_deref().map(str::trim) == Some(seen.trim())
    }

    /// Human-readable pinned label (primary, plus fallback when set).
    pub fn pinned_label(&self, db_pinned: Option<&str>) -> Option<String> {
        let primary = self.expect.as_deref().or(db_pinned).map(str::trim).filter(|s| !s.is_empty());
        let fallback = self.expect_fallback.as_deref().map(str::trim).filter(|s| !s.is_empty());
        match (primary, fallback) {
            (Some(p), Some(f)) => Some(format!("{p} | fallback {f}")),
            (Some(p), None) => Some(p.to_string()),
            (None, Some(f)) => Some(f.to_string()),
            (None, None) => None,
        }
    }
}

#[derive(Deserialize, Clone, Debug)]
#[serde(default, deny_unknown_fields)]
pub struct Takeover {
    /// {profile}, {server}, {worker}, {route} and {proxy} are substituted.
    pub launch_cmd: Vec<String>,
    /// Release is refused while any process command line contains this.
    pub running_marker: String,
    /// Watch for a Minecraft client started on this machine with one of the fleet's
    /// accounts (from Prism or any launcher) and take that worker offline at once.
    pub watch_clients: bool,
    /// A disconnect or refused login whose text contains one of these (any case) means
    /// the account is in use elsewhere: the worker steps aside instead of retrying.
    pub in_use_messages: Vec<String>,
    /// After a connected worker loses its connection unexpectedly, treat login refusals
    /// matching `in_use_messages` (e.g. a proxy's stale session cache saying "You are
    /// already online") as transient reconnect failures for this many seconds before
    /// reserving the worker for manual control. 0 disables the grace period.
    pub stale_session_secs: f64,
}
impl Default for Takeover {
    fn default() -> Self {
        let in_use = ["another location", "duplicate_login", "already connected", "already online", "already logged in"];
        Self { launch_cmd: vec![], running_marker: String::new(), watch_clients: true, in_use_messages: in_use.map(String::from).to_vec(), stale_session_secs: 90.0 }
    }
}

#[derive(Deserialize, Clone, Debug)]
#[serde(default, deny_unknown_fields)]
pub struct Collect {
    pub retry_secs: f64,
    pub max_retries: u32,
    pub overdue_grace_mins: f64,
}
impl Default for Collect {
    fn default() -> Self {
        Self { retry_secs: 300.0, max_retries: 3, overdue_grace_mins: 30.0 }
    }
}

#[derive(Deserialize, Clone, Debug)]
#[serde(default, deny_unknown_fields)]
pub struct Reconnect {
    pub base_secs: f64,
    pub max_secs: f64,
    pub max_fails: u32,
    /// A join that has had no answer for this long is given up and counted as a failure.
    pub join_secs: f64,
}
impl Default for Reconnect {
    fn default() -> Self {
        Self { base_secs: 5.0, max_secs: 600.0, max_fails: 8, join_secs: 45.0 }
    }
}

#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Worker {
    pub id: String,
    /// "offline:<name>", "microsoft:<email>", or "prism:<profile id>" for an account taken
    /// from Prism Launcher's store (`tazzyronth import-prism`).
    pub account: String,
    pub route: String,
    #[serde(default)]
    pub prism_profile: String,
    /// Keep toggle-sneak on while idle; uncrouches before interacting with a spawner/menu
    /// and crouches again once the interaction ends.
    #[serde(default)]
    pub sneak: bool,
}

impl Worker {
    /// The player name the account plays as: its Prism profile, else the worker's id.
    pub fn player(&self) -> &str {
        if self.prism_profile.is_empty() { &self.id } else { &self.prism_profile }
    }
}

/// A player played by hand whose game must leave through `route` (`tazzyronth play`).
#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Client {
    pub player: String,
    pub route: String,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Farm {
    pub id: String,
    pub worker: String,
    #[serde(default = "default_world")]
    pub world: String,
    pub block: [i32; 3],
    /// Hours between sales: a fixed number, or with `interval_max_hours` a random pick
    /// from that range each time. Neither set: 14.5 to 16.5.
    pub interval_hours: Option<f64>,
    pub interval_max_hours: Option<f64>,
    pub adapter: String,
    pub action: String,
}
fn default_world() -> String {
    "overworld".into()
}
impl Farm {
    /// The wait before the next sale, drawn afresh for each one.
    pub fn interval_ms(&self) -> i64 {
        let (lo, hi) = match (self.interval_hours, self.interval_max_hours) {
            (None, None) => (14.5, 16.5),
            (Some(lo), hi) => (lo, hi.unwrap_or(lo)),
            (None, Some(hi)) => (hi, hi),
        };
        let r = (uuid::Uuid::new_v4().as_u128() >> 64) as f64 / u64::MAX as f64;
        ((lo + (hi - lo) * r) * 3_600_000.0) as i64
    }
}

#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Adapter {
    pub gauge: Gauge,
    /// Named actions; each is the clicks that perform it, the last click being the action itself.
    #[serde(rename = "action")]
    pub actions: HashMap<String, Vec<Step>>,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Step {
    /// Substring the menu title must contain.
    pub title: Option<String>,
    /// Menu type, e.g. "generic_9x3".
    pub kind: Option<String>,
    pub click: ItemMatch,
    /// SmartSpawner spawner menus include the stack size in the title and item name.
    #[serde(default)]
    pub spawner_stack_size_varies: bool,
    /// Click up to this many times if the same menu stays open (e.g. SmartSpawner's
    /// Confirm Sell requires a second click). Defaults to 1.
    #[serde(default = "default_one")]
    pub max_clicks: u32,
}
fn default_one() -> u32 {
    1
}

#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct ItemMatch {
    /// Item id, e.g. "gold_ingot".
    pub item: Option<String>,
    /// Substring of the item's custom name.
    pub name: Option<String>,
    /// Substring that at least one lore line must contain.
    pub lore: Option<String>,
}

/// A number on the first menu that drops when the action worked.
#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Gauge {
    pub item: ItemMatch,
    /// Text in a lore line that the number follows (required unless `sum_lore` is true).
    pub lore: Option<String>,
    /// Sum the leading numbers across matching lore lines instead of reading one line.
    #[serde(default)]
    pub sum_lore: bool,
    /// When `sum_lore` is true, skip lore lines containing this text (and require one to exist).
    pub ignore_lore: Option<String>,
}

/// A host or host:port, in the characters such an address can have.
pub fn valid_server(addr: &str) -> Result<()> {
    let plain = !addr.is_empty() && addr.len() <= 255 && addr.chars().all(|c| c.is_ascii_alphanumeric() || ".-_:[]".contains(c));
    ensure!(plain, "not a server address: {addr:?}");
    Ok(())
}

/// Set the top-level `server = ...` line of the config file, leaving everything else as written.
pub fn write_server(path: &str, addr: &str) -> Result<()> {
    valid_server(addr)?;
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {path}"))?;
    let (mut done, mut in_table) = (false, false);
    let lines: Vec<String> = text
        .lines()
        .map(|line| {
            in_table |= line.trim_start().starts_with('[');
            if !done && !in_table && line.split_once('=').is_some_and(|(key, _)| key.trim() == "server") {
                done = true;
                format!("server = \"{addr}\"")
            } else {
                line.to_string()
            }
        })
        .collect();
    ensure!(done, "{path} has no top-level `server = ...` line");
    std::fs::write(path, lines.join("\n") + if text.ends_with('\n') { "\n" } else { "" })?;
    Ok(())
}

/// Replace a file that only its owner may read, in one step.
pub fn write_private(path: &std::path::Path, text: &str) -> Result<()> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    // A symlinked file is replaced where it really is, and the link kept.
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let tmp = path.with_extension("new");
    // Created fresh, so a leftover temp file cannot lend it wider permissions.
    let _ = std::fs::remove_file(&tmp);
    let written = (|| -> Result<()> {
        let mut f = std::fs::OpenOptions::new().create_new(true).write(true).mode(0o600).open(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written.with_context(|| format!("writing {}", path.display()))
}

/// The config text with worker `id`, and a [[client]] of its player, on `route`, after appending
/// `new_route` (a [[route]] block) when given. Fails, changing nothing, unless the result loads.
pub fn with_worker_route(text: &str, id: &str, player: &str, route: &str, new_route: Option<&str>) -> Result<String> {
    let value = |l: &str, key: &str| l.split_once('=').filter(|(k, _)| k.trim() == key).map(|(_, v)| v.trim().trim_matches('"').to_string());
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    // A table runs from its header to the next header.
    let heads: Vec<usize> = (0..lines.len()).filter(|&i| lines[i].trim_start().starts_with('[')).chain([lines.len()]).collect();
    let mut moved = false;
    for span in heads.windows(2) {
        let (a, b) = (span[0], span[1]);
        let worker = lines[a].trim() == "[[worker]]";
        let ours = match lines[a].trim() {
            "[[worker]]" => (a..b).any(|i| value(&lines[i], "id").as_deref() == Some(id)),
            "[[client]]" => (a..b).any(|i| value(&lines[i], "player").is_some_and(|p| p.eq_ignore_ascii_case(player))),
            _ => false,
        };
        for line in lines[a..b].iter_mut().filter(|_| ours) {
            if value(line, "route").is_some() {
                *line = format!("route = {route:?}");
                moved |= worker;
            }
        }
    }
    ensure!(moved, "worker {id} has no plain `route = ...` line in the config");
    let mut out = lines.join("\n") + "\n";
    if let Some(block) = new_route {
        out = format!("{out}\n{block}");
    }
    let cfg = Config::parse(&out).context("with this change the config would not load, so nothing was changed")?;
    ensure!(cfg.workers.iter().any(|w| w.id == id && w.route == route), "the config did not take the new route, so nothing was changed");
    Ok(out)
}

impl Config {
    pub fn load(path: &str) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {path}"))?;
        // It holds base coordinates and may hold the webhook secret.
        let mode = std::fs::metadata(path)?.permissions().mode();
        ensure!(mode & 0o077 == 0, "{path} is readable by other users; run: chmod 600 {path}");
        let cfg: Config = toml::from_str(&text).with_context(|| format!("parsing {path}"))?;
        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&self) -> Result<()> {
        let mut seen = std::collections::HashSet::new();
        for r in &self.routes {
            ensure!(seen.insert(&r.id), "duplicate route id {}", r.id);
            r.proxy_host()?;
            ensure!(!r.allow_any_client_ip || r.proxy.is_none(), "route {}: allow_any_client_ip requires a host route", r.id);
        }
        let mut seen = std::collections::HashSet::new();
        let mut accounts = std::collections::HashSet::new();
        for w in &self.workers {
            ensure!(seen.insert(&w.id), "duplicate worker id {}", w.id);
            ensure!(accounts.insert(&w.account), "worker {}: account is already used by another worker", w.id);
            ensure!(
                ["offline:", "microsoft:", "prism:", "modrinth:"].iter().any(|kind| w.account.starts_with(kind)),
                "worker {}: account must be offline:<name>, microsoft:<email>, prism:<profile id>, or modrinth:<profile id>",
                w.id
            );
            ensure!(self.routes.iter().any(|r| r.id == w.route), "worker {}: unknown route {}", w.id, w.route);
        }
        ensure!((1..=32).contains(&self.unique_egress_v4_prefix), "unique_egress_v4_prefix must be between 1 and 32");
        ensure!((1..=128).contains(&self.unique_egress_v6_prefix), "unique_egress_v6_prefix must be between 1 and 128");
        if self.unique_egress {
            let mut taken = HashMap::new();
            for w in &self.workers {
                if let Some(other) = taken.insert(&w.route, &w.id) {
                    anyhow::bail!("workers {other} and {} share route {}: each account needs a route of its own (or set unique_egress = false)", w.id, w.route);
                }
                let route = self.routes.iter().find(|r| r.id == w.route).expect("checked above");
                ensure!(
                    route.has_egress_check(),
                    "route {}: needs a check_cmd, check_urls, or auto_check = true that prints its egress address, so that it can be kept unique",
                    route.id
                );
            }
        }
        if self.require_ipv6 {
            for w in &self.workers {
                let route = self.routes.iter().find(|r| r.id == w.route).expect("checked above");
                ensure!(route.has_egress_check(), "route {}: needs a check_cmd, check_urls, or auto_check = true because require_ipv6 is on", route.id);
            }
        }
        for r in &self.routes {
            if let Some(fb) = &r.expect_fallback {
                ensure!(!fb.trim().is_empty(), "route {}: expect_fallback cannot be empty", r.id);
                ensure!(r.expect.as_deref().is_some_and(|e| !e.trim().is_empty()), "route {}: expect_fallback requires expect", r.id);
            }
        }
        for c in &self.clients {
            let route = self.routes.iter().find(|r| r.id == c.route).with_context(|| format!("client {}: unknown route {}", c.player, c.route))?;
            ensure!(
                route.expect.is_some() && route.has_egress_check(),
                "route {}: a client's route needs an egress check and its pinned exit (expect), so a game is never started elsewhere",
                route.id
            );
            if let Some(w) = self.workers.iter().find(|w| w.player().eq_ignore_ascii_case(&c.player)) {
                ensure!(w.route == c.route, "client {}: worker {} plays the same account on route {}, and a player has one exit", c.player, w.id, w.route);
            }
        }
        let mut seen = std::collections::HashSet::new();
        for f in &self.farms {
            ensure!(seen.insert(&f.id), "duplicate farm id {}", f.id);
            ensure!(self.workers.iter().any(|w| w.id == f.worker), "farm {}: unknown worker {}", f.id, f.worker);
            let a = self.adapters.get(&f.adapter).with_context(|| format!("farm {}: unknown adapter {}", f.id, f.adapter))?;
            ensure!(a.actions.contains_key(&f.action), "farm {}: adapter {} has no action {}", f.id, f.adapter, f.action);
            ensure!(f.interval_hours.is_none_or(|h| h > 0.0), "farm {}: interval_hours must be positive", f.id);
            ensure!(f.interval_max_hours.is_none_or(|h| h >= f.interval_hours.unwrap_or(h)), "farm {}: interval_max_hours is below interval_hours", f.id);
        }
        for (name, a) in &self.adapters {
            ensure!(
                a.gauge.sum_lore || a.gauge.lore.as_deref().is_some_and(|l| !l.is_empty()),
                "adapter {name}: gauge needs lore (or sum_lore = true)"
            );
            for (action, steps) in &a.actions {
                ensure!(!steps.is_empty(), "adapter {name}: action {action} needs at least one step");
                for s in steps {
                    ensure!((1..=5).contains(&s.max_clicks), "adapter {name}: action {action} max_clicks must be between 1 and 5");
                }
                for m in steps.iter().map(|s| &s.click).chain([&a.gauge.item]) {
                    ensure!(m.item.is_some() || m.name.is_some() || m.lore.is_some(), "adapter {name}: a matcher needs item, name or lore");
                }
            }
        }
        if !self.dashboard.listen.is_empty() {
            let addr: std::net::SocketAddr = self.dashboard.listen.parse().context("dashboard.listen must be ip:port")?;
            ensure!(addr.ip().is_loopback(), "dashboard.listen must be a loopback address: it has no login");
        }
        let w = &self.watch;
        ensure!(w.critical_blocks < w.warning_blocks, "watch: critical_blocks must be below warning_blocks");
        // Every number that becomes a duration or a distance: a negative or NaN one would end a loop for good.
        let numbers = [
            ("route_interval_secs", self.route_interval_secs, 1.0),
            ("route_retry_secs", self.route_retry_secs, 1.0),
            ("token_refresh_hours", self.token_refresh_hours, 0.0),
            ("watch.warning_blocks", w.warning_blocks, 0.0),
            ("watch.critical_blocks", w.critical_blocks, 0.0),
            ("watch.hysteresis_blocks", w.hysteresis_blocks, 0.0),
            ("watch.dedupe_secs", w.dedupe_secs, 0.0),
            ("watch.stale_secs", w.stale_secs, 1.0),
            ("watch.approach_speed", w.approach_speed, 0.0),
            ("watch.observation_retention_hours", w.observation_retention_hours, 0.0),
            ("notify.repeat_gap_secs", self.notify.repeat_gap_secs, 0.0),
            ("guard.alert_cooldown_secs", self.guard.alert_cooldown_secs, 0.0),
            ("takeover.stale_session_secs", self.takeover.stale_session_secs, 0.0),
            ("collect.retry_secs", self.collect.retry_secs, 0.0),
            ("collect.overdue_grace_mins", self.collect.overdue_grace_mins, 0.0),
            ("reconnect.base_secs", self.reconnect.base_secs, 0.1),
            ("reconnect.max_secs", self.reconnect.max_secs, 0.1),
            ("reconnect.join_secs", self.reconnect.join_secs, 2.0),
        ];
        for (name, value, least) in numbers {
            ensure!(value.is_finite() && value >= least && value < 1e9, "{name} must be a number of at least {least}, not {value}");
        }
        for f in &self.farms {
            for h in [f.interval_hours, f.interval_max_hours].into_iter().flatten() {
                ensure!(h.is_finite() && h < 1e6, "farm {}: interval hours are not a sensible number", f.id);
            }
        }
        Ok(())
    }

    /// The route a player's game client must leave through: its worker's, else its [[client]]'s.
    pub fn client_route(&self, player: &str) -> Option<&Route> {
        let id = self
            .workers
            .iter()
            .find(|w| w.player().eq_ignore_ascii_case(player))
            .map(|w| &w.route)
            .or_else(|| self.clients.iter().find(|c| c.player.eq_ignore_ascii_case(player)).map(|c| &c.route))?;
        self.routes.iter().find(|r| &r.id == id)
    }

    /// The route for a Prism-backed worker matched by its Mojang profile UUID (with or without
    /// dashes), so a username rename cannot silently leave a worker unrouted.
    pub fn client_route_by_uuid(&self, uuid: &str) -> Option<&Route> {
        let compact: String = uuid.chars().filter(|c| *c != '-').collect();
        if compact.is_empty() {
            return None;
        }
        let id = self
            .workers
            .iter()
            .find(|w| {
                w.account
                    .strip_prefix("prism:")
                    .or_else(|| w.account.strip_prefix("modrinth:"))
                    .is_some_and(|p| p.replace('-', "").eq_ignore_ascii_case(&compact))
            })
            .map(|w| &w.route)?;
        self.routes.iter().find(|r| &r.id == id)
    }

    /// Ensure a client-managed data directory has a valid owner-only config.toml, creating a
    /// portable default if none exists yet.
    pub fn ensure_default_config(dir: &std::path::Path) -> Result<PathBuf> {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        let path = dir.join("config.toml");
        if !path.exists() {
            let db = dir.join("tazzyronth.db");
            let sock = dir.join("tazzyronth.sock");
            let gw = dir.join("tazzyronth-gateway.sock");
            let fixtures = dir.join("fixtures");
            let backups = dir.join("backups");
            let auth = dir.join("auth.cred");
            let default_toml = format!(
                "# Auto-generated by Tazzyronth\n\
                 server = \"\"\n\
                 db = {:?}\n\
                 socket = {:?}\n\
                 gateway_socket = {:?}\n\
                 fixtures = {:?}\n\
                 backups = {:?}\n\
                 auth_cache = {:?}\n\
                 vault_mode = \"auto\"\n\
                 unique_egress = true\n\
                 require_ipv6 = false\n",
                db.to_string_lossy(),
                sock.to_string_lossy(),
                gw.to_string_lossy(),
                fixtures.to_string_lossy(),
                backups.to_string_lossy(),
                auth.to_string_lossy(),
            );
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = std::fs::OpenOptions::new().create_new(true).write(true).mode(0o600).open(&path)?;
            f.write_all(default_toml.as_bytes())?;
            f.sync_all()?;
        }
        Ok(path)
    }

    /// Parse and validate config text without touching a file.
    pub fn parse(text: &str) -> Result<Self> {
        let cfg: Config = toml::from_str(text)?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn worker(&self, id: &str) -> &Worker {
        self.workers.iter().find(|w| w.id == id).expect("validated worker")
    }

    pub fn route_of(&self, worker: &str) -> &Route {
        let id = &self.worker(worker).route;
        self.routes.iter().find(|r| &r.id == id).expect("validated route")
    }

    pub fn adapter(&self, farm: &Farm) -> &Adapter {
        &self.adapters[&farm.adapter]
    }

    pub fn steps(&self, farm: &Farm) -> &[Step] {
        &self.adapters[&farm.adapter].actions[&farm.action]
    }

    pub fn farms_of<'a>(&'a self, worker: &'a str) -> impl Iterator<Item = &'a Farm> {
        self.farms.iter().filter(move |f| f.worker == worker)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TWO: &str = r#"
        server = "s"
        [[route]]
        id = "r1"
        check_cmd = ["true"]
        [[route]]
        id = "r2"
        check_cmd = ["true"]
        [[worker]]
        id = "a"
        account = "offline:a"
        route = "r1"
        [[worker]]
        id = "b"
        account = "offline:b"
        route = "ROUTE"
    "#;

    #[test]
    fn a_players_game_leaves_through_its_workers_route_or_its_client_route() {
        let pinned = |text: &str| text.replace("check_cmd = [\"true\"]", "check_cmd = [\"true\"]\n        expect = \"1.2.3.4\"");
        let base = pinned(&TWO.replace("ROUTE", "r2"));
        let cfg = Config::parse(&format!("{base}\n[[client]]\nplayer = \"Human\"\nroute = \"r1\"\n")).unwrap();
        assert_eq!(cfg.client_route("human").map(|r| r.id.as_str()), Some("r1"));
        assert_eq!(cfg.client_route("B").map(|r| r.id.as_str()), Some("r2"), "a worker's player uses the worker's route");
        assert!(cfg.client_route("nobody").is_none());
        let clash = Config::parse(&format!("{base}\n[[client]]\nplayer = \"b\"\nroute = \"r1\"\n")).unwrap_err().to_string();
        assert!(clash.contains("has one exit"), "{clash}");
        let unknown = Config::parse(&format!("{base}\n[[client]]\nplayer = \"x\"\nroute = \"r9\"\n")).unwrap_err().to_string();
        assert!(unknown.contains("unknown route r9"), "{unknown}");
        let unpinned = Config::parse(&format!("{}\n[[client]]\nplayer = \"x\"\nroute = \"r1\"\n", TWO.replace("ROUTE", "r2"))).unwrap_err().to_string();
        assert!(unpinned.contains("pinned exit"), "{unpinned}");
    }

    #[test]
    fn each_account_needs_its_own_checked_route() {
        assert!(Config::parse(&TWO.replace("ROUTE", "r2")).is_ok());
        let shared = Config::parse(&TWO.replace("ROUTE", "r1")).unwrap_err().to_string();
        assert!(shared.contains("share route r1"), "{shared}");
        // a route without a check cannot prove its address is its own
        let blind = Config::parse(&TWO.replace("ROUTE", "r2").replacen("check_cmd = [\"true\"]", "", 1)).unwrap_err().to_string();
        assert!(blind.contains("needs a check_cmd"), "{blind}");
        // the rule can be switched off for local tests
        assert!(Config::parse(&format!("unique_egress = false\n{}", TWO.replace("ROUTE", "r1"))).is_ok());
    }

    #[test]
    fn server_line_is_rewritten_in_place() {
        let path = std::env::temp_dir().join(format!("tazzy-cfg-{}.toml", std::process::id()));
        let path = path.to_str().unwrap();
        let before = "# my notes\nserver = \"old.example:25565\"   # the old one\nbackup_keep = 3\n\n[takeover]\nlaunch_cmd = [\"x\", \"--server\", \"{server}\"]\n";
        std::fs::write(path, before).unwrap();
        write_server(path, "play.example.net:25570").unwrap();
        let after = std::fs::read_to_string(path).unwrap();
        assert_eq!(after, before.replace("server = \"old.example:25565\"   # the old one", "server = \"play.example.net:25570\""));
        // nothing that could break out of the quoted value is accepted
        for bad in ["", "a b", "x\"\nevil = 1", "x # y", "a/b"] {
            assert!(write_server(path, bad).is_err(), "{bad:?}");
        }
        assert_eq!(std::fs::read_to_string(path).unwrap(), after);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn numbers_that_would_break_a_timer_are_refused() {
        for bad in ["route_interval_secs = -5", "route_interval_secs = nan", "[watch]\ndedupe_secs = -1", "[reconnect]\nbase_secs = 0", "[watch]\nstale_secs = inf"] {
            assert!(Config::parse(&format!("server = \"s\"\n{bad}")).is_err(), "{bad}");
        }
        assert!(Config::parse("server = \"s\"\nroute_interval_secs = 2\n[watch]\ndedupe_secs = 0").is_ok());
    }

    #[test]
    fn dashboard_only_on_loopback() {
        assert!(Config::parse("server = \"s\"\n[dashboard]\nlisten = \"127.0.0.1:8377\"").is_ok());
        assert!(Config::parse("server = \"s\"\n[dashboard]\nlisten = \"0.0.0.0:8377\"").is_err());
    }

    #[test]
    fn egress_prefix_lengths_are_validated() {
        let cfg = Config::parse("server = \"s\"").unwrap();
        assert_eq!((cfg.unique_egress_v4_prefix, cfg.unique_egress_v6_prefix, cfg.require_ipv6), (24, 48, false));
        assert!(Config::parse("server = \"s\"\nunique_egress_v4_prefix = 32\nunique_egress_v6_prefix = 32\nrequire_ipv6 = true").is_ok());
        for bad in ["unique_egress_v4_prefix = 0", "unique_egress_v4_prefix = 33", "unique_egress_v6_prefix = 0", "unique_egress_v6_prefix = 129"] {
            assert!(Config::parse(&format!("server = \"s\"\n{bad}")).is_err(), "{bad}");
        }
        // require_ipv6 needs a check_cmd even if unique_egress is off
        let blind = "server = \"s\"\nunique_egress = false\nrequire_ipv6 = true\n[[route]]\nid = \"r\"\n[[worker]]\nid = \"w\"\naccount = \"offline:w\"\nroute = \"r\"\n";
        assert!(Config::parse(blind).unwrap_err().to_string().contains("require_ipv6"));
    }

    #[test]
    fn smart_spawner_adapter_parses_and_validates() {
        let good = r#"
            server = "play.example.net"
            [adapter.smart_spawner_v1]
            gauge = { item = { name = "Spawner" }, sum_lore = true, ignore_lore = "filled" }
            [[adapter.smart_spawner_v1.action.sell_all]]
            title = "ѕᴘᴀᴡɴᴇʀ"
            kind = "generic_9x6"
            spawner_stack_size_varies = true
            click = { item = "gold_ingot", name = "Sell All" }
            [[adapter.smart_spawner_v1.action.sell_all]]
            title = "Confirm Sell"
            kind = "generic_9x3"
            click = { item = "lime_stained_glass_pane", lore = "Click to sell items" }
            max_clicks = 2
        "#;
        let cfg = Config::parse(good).unwrap();
        let steps = &cfg.adapters["smart_spawner_v1"].actions["sell_all"];
        assert_eq!((steps[0].max_clicks, steps[1].max_clicks), (1, 2));
        assert!(steps[0].spawner_stack_size_varies && !steps[1].spawner_stack_size_varies);
        assert!(Config::parse(&good.replace("max_clicks = 2", "max_clicks = 0")).is_err());
        assert!(Config::parse(&good.replace("sum_lore = true, ", "")).is_err());
    }

    #[test]
    fn worker_sneak_defaults_off_and_parses_on() {
        let base = TWO.replace("ROUTE", "r2");
        let cfg = Config::parse(&format!("{base}sneak = true\n")).unwrap();
        assert!(!cfg.worker("a").sneak);
        assert!(cfg.worker("b").sneak);
    }

    #[test]
    fn sale_interval_is_drawn_from_its_range() {
        let farm = |lo, hi| Farm { id: "f".into(), worker: "w".into(), world: "overworld".into(), block: [0; 3], interval_hours: lo, interval_max_hours: hi, adapter: "a".into(), action: "x".into() };
        let picks: Vec<i64> = (0..2000).map(|_| farm(None, None).interval_ms()).collect();
        assert!(picks.iter().all(|&ms| (52_200_000..=59_400_000).contains(&ms)));
        assert!(picks.iter().any(|&ms| ms < 54_000_000) && picks.iter().any(|&ms| ms > 57_600_000), "spread over the range");
        assert_eq!(farm(Some(15.0), None).interval_ms(), 54_000_000);
        let ranged = farm(Some(1.0), Some(2.0)).interval_ms();
        assert!((3_600_000..=7_200_000).contains(&ranged));
    }

    #[test]
    fn a_worker_and_its_client_move_to_another_route() {
        let text = "server = \"s\"\n[[route]]\nid = \"r1\"\nauto_check = true\n[[route]]\nid = \"r2\"\nauto_check = true\n\
                    [[worker]]\nid = \"a\"\naccount = \"offline:a\"\nroute = \"r1\"\nprism_profile = \"Alt\"\n\
                    [[client]]\nplayer = \"alt\"\nroute = \"r1\"\n\
                    [[worker]]\nid = \"b\"\naccount = \"offline:b\"\nroute = \"r2\"\n";
        let new = "[[route]]\nid = \"r3\"\nproxy = \"socks5://10.0.0.1:1080\"\nauto_check = true\nexpect = \"10.0.0.1\"\n";
        let cfg = Config::parse(&with_worker_route(text, "a", "Alt", "r3", Some(new)).unwrap()).unwrap();
        assert_eq!(cfg.worker("a").route, "r3");
        assert_eq!(cfg.clients[0].route, "r3");
        assert_eq!(cfg.worker("b").route, "r2");
        assert_eq!(cfg.routes.len(), 3);
        // A route that does not exist, or a worker that does not, changes nothing.
        assert!(with_worker_route(text, "a", "Alt", "nope", None).is_err());
        assert!(with_worker_route(text, "c", "c", "r2", None).is_err());
    }

    #[test]
    fn route_edits_touch_only_the_worker_and_refuse_layouts_they_cannot_read() {
        let base = "server = \"s\"\n[[route]]\nid = \"r1\"\nauto_check = true\n[[route]]\nid = \"r2\"\nauto_check = true\n\
                    [[route]]\nid = \"r3\"\nauto_check = true\nexpect = \"203.0.113.3\"\n\
                    [[client]]\nplayer = \"z\"\nroute = \"r3\"\n\
                    [[worker]]\nid = \"a\"\naccount = \"offline:a\"\nroute = \"r1\"\n";
        // CRLF line ends read the same; another player's client and every other table stay as they are.
        let crlf = base.replace('\n', "\r\n");
        let moved = with_worker_route(&crlf, "a", "a", "r2", None).unwrap();
        assert_eq!(Config::parse(&moved).unwrap().worker("a").route, "r2");
        assert_eq!(Config::parse(&moved).unwrap().clients[0].route, "r3");
        // A header the edit cannot recognise is refused rather than guessed at.
        let commented = base.replace("[[worker]]\n", "[[worker]] # main alt\n");
        assert!(with_worker_route(&commented, "a", "a", "r2", None).is_err());
        let single = base.replace("id = \"a\"", "id = 'a'");
        assert!(with_worker_route(&single, "a", "a", "r2", None).is_err());
    }

    #[test]
    fn prism_worker_route_also_matches_by_uuid() {
        let cfg = Config::parse(
            "server = \"s\"\nunique_egress = false\n\
             [[route]]\nid = \"r1\"\n\
             [[worker]]\nid = \"alt\"\naccount = \"prism:aaaaaaaa111122223333444455556666\"\nroute = \"r1\"\nprism_profile = \"OldName\"\n",
        )
        .unwrap();
        assert_eq!(cfg.client_route("OldName").map(|r| r.id.as_str()), Some("r1"));
        assert!(cfg.client_route("Renamed").is_none());
        assert_eq!(cfg.client_route_by_uuid("aaaaaaaa111122223333444455556666").map(|r| r.id.as_str()), Some("r1"));
        assert_eq!(cfg.client_route_by_uuid("AAAAAAAA-1111-2222-3333-444455556666").map(|r| r.id.as_str()), Some("r1"));
        assert!(cfg.client_route_by_uuid("00000000000000000000000000000000").is_none());
        assert!(cfg.client_route_by_uuid("").is_none());
    }
}
