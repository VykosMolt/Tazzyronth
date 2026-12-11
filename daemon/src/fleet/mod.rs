//! Worker lifecycle, collection schedule, proximity sampling, route health, operator commands.
use std::{
    collections::{HashMap, HashSet, VecDeque},
    net::SocketAddr,
    os::unix::process::CommandExt,
    process::Stdio,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use azalea::{
    BlockPos, Client, ClientMovementState, Event, JoinOpts,
    account::Account,
    app::{App, Plugin, PostUpdate, Update},
    auto_reconnect::InternalReconnectAfter,
    client_chat::ChatPacket,
    connection::RawConnection,
    core::tick::GameTick,
    disconnect::{DisconnectEvent, remove_components_from_disconnected_players},
    ecs as bevy_ecs,
    ecs::prelude::{Commands, Component, Entity, IntoScheduleConfigs, MessageReader, On, Query, Resource, With},
    entity::{Attributes, Crouching, EntityGeometryUpdateSystems, HasClientLoaded, InLoadedChunk, Jumping, LastSentPosition, LoadedBy, LookDirection, Physics, Pose, Position, indexing::EntityUuidIndex, inventory::Inventory, metadata::Sprinting},
    join::{ConnectOpts, CreateConnectionTask},
    loading::player_loaded_packet,
    login::AuthTask,
    movement::{LastSentInput, LastSentLookDirection, MoveEventsSystems, send_player_input_packet, send_position},
    packet::game::{ReceiveGamePacketEvent, SendGamePacketEvent},
    physics::PhysicsSystems,
    player::GameProfileComponent,
    protocol::{
        address::{ResolvedAddr, ServerAddr},
        packets::game::{ClientboundGamePacket, ServerboundGamePacket, c_set_player_team::Method as TeamMethod},
    },
    registry::item::ItemStack,
    swarm::{Swarm, SwarmEvent},
};
use tokio::{
    io::{AsyncWriteExt, BufReader},
    net::UnixListener,
    sync::mpsc::UnboundedSender,
    task::spawn_local,
    time::{sleep, timeout},
};
use serde_json::{Value, json};
use tracing::{error, info};

use crate::{
    config::{Config, Farm, Route, Worker},
    db::{Db, Msg, Observation, new_id, now_ms},
    guard::{self, GuardRt, Kind, TrackPack},
    menu::{self, After, Fingerprint, Snapshot},
    money,
    notify::Alert,
    usage::{Sampler, Usage},
    watch::{self, AlertKind, Level, Seen, Tracker},
};

mod systems;
mod connect;
mod tokens;
mod opsec;
mod collect;
mod proximity;
mod routes;
mod commands;
mod report;
mod actions;
pub use systems::*;
pub use connect::*;
use tokens::*;
pub use opsec::*;
use collect::*;
use proximity::*;
use routes::*;
pub use commands::*;
pub use report::*;
pub(crate) use actions::*;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Active,
    Paused,
    /// The account is reserved for the human: nothing may connect it.
    Manual,
}

impl Mode {
    pub fn parse(s: &str) -> Self {
        match s {
            "paused" => Mode::Paused,
            "manual" => Mode::Manual,
            _ => Mode::Active,
        }
    }
    pub(crate) fn name(self) -> &'static str {
        match self {
            Mode::Active => "active",
            Mode::Paused => "paused",
            Mode::Manual => "manual",
        }
    }
    fn label(self) -> &'static str {
        match self {
            Mode::Manual => "MANUAL_RESERVED",
            other => other.name(),
        }
    }
}

pub struct WorkerRt {
    /// None while a Microsoft account still has to be signed in.
    pub account: Option<Account>,
    /// The player name: from the account once it is loaded, until then from the config.
    pub player: String,
    pub mode: Mode,
    pub bot: Option<Client>,
    pub connected: bool,
    pub since: Option<Instant>,
    pub fails: u32,
    pub crash_loop: bool,
    /// Held for the length of one menu interaction, so actions are serial per worker.
    pub busy: Arc<tokio::sync::Mutex<()>>,
    /// Monotonic counter incremented right before each `Swarm::add_with_opts` (defense-in-depth
    /// so a superseded join can never halt a newer generation sharing the same reused `Entity`).
    pub add_seq: u64,
    pub chat: VecDeque<String>,
    /// Chat lines received so far, so `exec` can tell which ones came after it.
    pub chat_seen: u64,
    pub trace: VecDeque<String>,
    pub sidebar: HashMap<String, String>,
    /// Age of the newest server packet at the last sample; None while stale.
    pub data_age: Option<Duration>,
    /// When the join in flight began; None when there is none.
    pub joining: Option<Instant>,
    /// True while we have already issued an intentional `halt()` on the current `rt.bot`
    /// and are awaiting its `DisconnectEvent` (idempotent against repeated `stop()` calls).
    pub halting: bool,
    /// Superseded/unwanted entities we halted out-of-band so their delayed Spawn/Disconnect
    /// events cannot clobber a newer active connection or join in flight. Always unmarked
    /// via `unmark_halted_entity` when Azalea reuses the entity for a fresh connection.
    pub halted_entities: VecDeque<Entity>,
    /// No connection attempt before this (backoff after a failure).
    pub retry_at: Instant,
    /// When a connected session last dropped (not for in-use). Used to distinguish a proxy's
    /// stale ghost session ("You are already online" right after a TCP drop) from a real login elsewhere.
    pub dropped_at: Option<Instant>,
    pub guard: GuardRt,
    /// Toggle-sneak policy: stay crouched while idle, stand while interacting with a spawner/menu.
    pub sneak: bool,
    /// True while a spawner/menu interaction (`collect`, `inspect`, `approve`) is in progress.
    pub interacting: bool,
    /// Last `shift` bit sent in `ServerboundPlayerInput` for this session.
    pub crouching: bool,
    /// Last-seen account balance from the server scoreboard sidebar: (numeric value, display text).
    pub balance: Option<(f64, String)>,
    /// Attempt and quote while a sale's final click is being confirmed.
    sale_quote: Option<(i64, f64)>,
    /// The last command sent as this account (`exec`), and when.
    pub last_command: Option<(String, Instant)>,
    /// The server's last answer to a tab-completion request: (request id, suggestions).
    pub suggestions: Option<(u32, Vec<String>)>,
}

impl WorkerRt {
    pub fn new(account: Option<Account>, player: String, mode: Mode, sneak: bool, balance: Option<(f64, String)>) -> Self {
        Self {
            account,
            player,
            mode,
            bot: None,
            connected: false,
            since: None,
            fails: 0,
            crash_loop: false,
            busy: Default::default(),
            add_seq: 0,
            chat: VecDeque::new(),
            chat_seen: 0,
            trace: VecDeque::new(),
            sidebar: HashMap::new(),
            data_age: None,
            joining: None,
            halting: false,
            halted_entities: VecDeque::new(),
            retry_at: Instant::now(),
            dropped_at: None,
            guard: GuardRt::default(),
            sneak,
            interacting: false,
            crouching: false,
            balance,
            sale_quote: None,
            last_command: None,
            suggestions: None,
        }
    }

    pub fn mark_halted_entity(&mut self, entity: Entity) {
        if self.halted_entities.contains(&entity) {
            return;
        }
        if self.halted_entities.len() >= 32 {
            self.halted_entities.pop_front();
        }
        self.halted_entities.push_back(entity);
    }

    pub fn unmark_halted_entity(&mut self, entity: Entity) {
        self.halted_entities.retain(|e| *e != entity);
    }

    /// Start over after the operator stepped in: no backoff, no crash-loop stop.
    fn fresh(&mut self) {
        (self.fails, self.crash_loop, self.retry_at, self.dropped_at) = (0, false, Instant::now(), None);
    }
}

#[derive(Clone, Default)]
pub struct RouteRt {
    pub ok: bool,
    pub checked: bool,
    pub checked_at: Option<Instant>,
    pub egress: String,
    pub proxy: Option<SocketAddr>,
    /// Why the last check failed.
    pub problem: String,
    /// Globally monotonic generation bumped by `RouteRt::new_unchecked` and `invalidate_route_cache*`
    /// so an in-flight `check_route` cannot overwrite a newer invalidation, suffer ABA across
    /// `route_delete` + `route_upsert`, or pair new proxy credentials with an old `SocketAddr`.
    pub invalidate_gen: u64,
    /// Canonical `uuid:<32-hex>` owner for which `claim_egress_checked` succeeded on this check.
    pub verified_owner: Option<String>,
    /// SHA-256 digest of the exact `Route::proxy` URL probed when `ok == true` (`None` for host routes or failed checks).
    pub verified_proxy_hash: Option<[u8; 32]>,
}

static NEXT_ROUTE_GEN: AtomicU64 = AtomicU64::new(1);

pub fn next_route_gen() -> u64 {
    NEXT_ROUTE_GEN.fetch_add(1, Ordering::SeqCst)
}

/// SHA-256 digest of a route's raw proxy URL (including host, port, and credentials).
pub fn proxy_url_hash(proxy: Option<&str>) -> Option<[u8; 32]> {
    let url = proxy?;
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, url.as_bytes());
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    Some(out)
}

impl RouteRt {
    pub fn new_unchecked() -> Self {
        Self { invalidate_gen: next_route_gen(), ..Self::default() }
    }

    pub fn reset_invalidated(&mut self) {
        self.ok = false;
        self.checked = false;
        self.checked_at = None;
        self.egress.clear();
        self.proxy = None;
        self.problem.clear();
        self.invalidate_gen = next_route_gen();
        self.verified_owner = None;
        self.verified_proxy_hash = None;
    }
}

/// Active paced launch batch entry: `(queued_bot_ids, cancel_sender)`.
pub type MultiBatchEntry = (Vec<String>, tokio::sync::oneshot::Sender<()>);
pub type OAuthCancelEntry = (tokio::sync::oneshot::Sender<()>, tokio::task::JoinHandle<()>);

pub struct Ctx {
    pub cfg: Config,
    /// Where the config was read from; the server address is written back there.
    pub config_path: String,
    /// (decrypted token cache in RAM, sealed copy on disk) when Microsoft accounts are in use.
    pub token_cache: Option<(std::path::PathBuf, std::path::PathBuf)>,
    /// The server in use. Starts as `cfg.server`, changed by the `server` command.
    pub server: Mutex<String>,
    pub db: Db,
    pub alerts: UnboundedSender<Alert>,
    pub workers: Mutex<HashMap<String, WorkerRt>>,
    pub routes: Mutex<HashMap<String, RouteRt>>,
    pub gateway: Arc<crate::gateway::GatewayState>,
    /// True for standalone 24/7 daemons or client-spawned daemons explicitly detached by the user.
    pub detached: AtomicBool,
    /// Currently claimed interactive vault account ID (if switched in-game).
    pub active_account: Mutex<Option<String>>,
    /// Active Microsoft OAuth2 PKCE login sessions that can be cancelled by session ID.
    pub oauth_cancels: Mutex<HashMap<String, OAuthCancelEntry>>,
    /// Dynamically launched Multi bots (from `vault_accounts`) keyed by bot ID.
    pub dyn_bots: Mutex<HashMap<String, crate::multi_ops::DynBotSpec>>,
    /// Deduplicated multi-bot live chat ring buffer.
    pub multi_chat: Mutex<crate::multi_ops::MultiChatBuffer>,
    /// Active paced batch launches that can be cancelled on `multi_stop`, storing `(bot_ids, cancel_tx)`.
    pub multi_batches: Mutex<HashMap<String, MultiBatchEntry>>,
    /// Per-bot live open container metadata (menu_type, properties, merchant offers).
    pub gui_meta: Mutex<HashMap<String, crate::gui_ops::BotGuiMeta>>,
    /// Phase 5 automation policy runtime (auto-login prompts, armed states, packet stats, maps).
    pub policy_rt: Mutex<crate::policy_ops::PolicyRuntime>,
    /// Phase 7 Rust headless macro execution registry.
    pub macro_rt: Mutex<crate::macro_ops::MacroRuntime>,
    /// Phase 8 In-World POV / Pilot Mode runtime (leaf lock).
    pub pilot_rt: Mutex<crate::pilot_ops::PilotRuntime>,
    /// Tokio runtime handle for safe async spawning from Bevy ECS worker threads.
    pub rt_handle: tokio::runtime::Handle,
    /// Per-route single-flight mutexes coalescing concurrent `check_route` calls.
    pub route_check_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Per-Minecraft-UUID async mutexes serializing teardown-wait + `Swarm::add_with_opts` + `rt.bot`
    /// commit globally across static and dynamic workers sharing Azalea's `EntityUuidIndex` (`B-R8-H1`).
    pub uuid_connect_locks: Mutex<HashMap<uuid::Uuid, Arc<tokio::sync::Mutex<()>>>>,
    pub preflight_ok: AtomicBool,
    pub preflight_at: Mutex<Option<Instant>>,
    /// True once `ensure_accounts` has run under a passing preflight.
    pub accounts_loaded: AtomicBool,
    /// False while the server is a name that has not been looked up yet. That is done
    /// through the network, so only once the host passes its preflight.
    pub resolved: AtomicBool,
    /// Set while the fleet is being moved to another server: nothing may connect in between.
    pub moving: AtomicBool,
    /// Keys of the health incidents that are open, so that asking again costs no database write.
    pub incidents: Mutex<HashSet<String>>,
    pub tracker: Mutex<Tracker>,
    pub metrics: Mutex<Metrics>,
    pub usage: Mutex<Usage>,
    /// The binary and arguments this daemon was started with, for `restart`.
    pub exe: std::path::PathBuf,
    pub args: Vec<String>,
    pub running: Mutex<HashSet<String>>,
    pub swarm: OnceLock<Swarm>,
    pub started: Instant,
    /// The run before this one ended without logging its stop (crash, kill or power loss).
    pub unclean_start: bool,
}

static CTX: OnceLock<Ctx> = OnceLock::new();

pub fn init(ctx: Ctx) {
    assert!(CTX.set(ctx).is_ok(), "fleet initialised twice");
}

pub(crate) fn ctx() -> &'static Ctx {
    CTX.get().expect("fleet not initialised")
}

pub(crate) fn try_ctx() -> Option<&'static Ctx> {
    CTX.get()
}

/// Directory storing this daemon's DB, vault key, and sockets.
pub fn data_dir() -> std::path::PathBuf {
    let c = ctx();
    c.cfg
        .db
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| std::path::PathBuf::from("."))
}

/// Look up a route by ID across both TOML `config.toml` and SQLite `managed_routes`.
pub fn find_route(id: &str) -> Option<Route> {
    let c = ctx();
    if let Some(r) = c.cfg.routes.iter().find(|r| r.id == id) {
        return Some(r.clone());
    }
    let row = c.db.get_managed_route(id)?;
    managed_row_to_route(&row).ok()
}

pub fn managed_row_to_route(row: &crate::db::ManagedRouteRow) -> Result<Route> {
    let proxy = match &row.proxy_enc {
        Some(blob) if !blob.is_empty() => {
            let plain = crate::vault::decrypt_secret(&data_dir(), blob)?;
            Some(String::from_utf8(plain).context("decrypted proxy URL is not UTF-8")?)
        }
        _ => None,
    };
    Ok(Route {
        id: row.id.clone(),
        proxy,
        check_cmd: row.check_cmd.clone(),
        check_urls: row.check_urls.clone(),
        auto_check: row.auto_check,
        expect: row.expect.clone(),
        expect_fallback: row.expect_fallback.clone(),
        allow_any_client_ip: row.allow_any_client_ip,
    })
}

/// Every route (TOML first, then DB-managed routes whose ID isn't in TOML), paired with `is_managed`, `label`, and `updated_at`.
pub fn all_routes() -> Vec<(Route, bool, String, i64)> {
    let c = ctx();
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for r in &c.cfg.routes {
        seen.insert(r.id.clone());
        out.push((r.clone(), false, String::new(), 0));
    }
    for row in c.db.list_managed_routes() {
        if seen.insert(row.id.clone())
            && let Ok(r) = managed_row_to_route(&row)
        {
            out.push((r, true, row.label, row.updated_at));
        }
    }
    out
}

pub fn invalidate_route_cache(id: &str) {
    let mut routes = ctx().routes.lock().unwrap();
    if let Some(rt) = routes.get_mut(id) {
        rt.reset_invalidated();
    }
}

/// Atomically remove an egress record and invalidate every cached `RouteRt` under `c.routes`
/// (`routes -> db` leaf order) so neither CLI `forget-egress` nor IPC `egress_forget` can leave
/// stale `verified_owner` / `invalidate_gen` entries (`A-R8-M1`).
pub fn forget_egress_atomic(addr: &str) -> bool {
    let c = ctx();
    let removed = {
        let mut rts = c.routes.lock().unwrap();
        let removed = c.db.forget_egress(addr);
        for rt in rts.values_mut() {
            rt.reset_invalidated();
        }
        removed
    };
    crate::ipc::emit_if_ready("state_changed", json!({"egress_forgotten": addr, "removed": removed}));
    removed
}

/// Atomically clear a route's DB pinned egress and invalidate its `RouteRt` under `c.routes`
/// (`routes -> db` leaf order) so a concurrent `check_route` cannot immediately re-pin the old IP (`A-R8-L4`).
pub fn clear_route_pin_atomic(id: &str) {
    let c = ctx();
    let mut rts = c.routes.lock().unwrap();
    c.db.pin_egress(id, None);
    if let Some(rt) = rts.get_mut(id) {
        rt.reset_invalidated();
    }
}

/// Obtain the global per-Minecraft-UUID async serialization mutex (`B-R8-H1`).
/// Standalone leaf lock; MUST be `.lock().await`ed with ZERO `std::sync::Mutex` guards held.
pub fn uuid_connect_lock(uuid: uuid::Uuid) -> Arc<tokio::sync::Mutex<()>> {
    let mut map = ctx().uuid_connect_locks.lock().unwrap();
    map.entry(uuid)
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

/// Returns the conflicting `worker_id` if another static or dynamic worker (`!= self_id`)
/// currently owns a live, joining, or halting session for `uuid` (`B-R8-H1`).
/// Preserves lock order (`ecs` outside `c.workers`).
pub fn uuid_owned_by_other_worker(self_id: &str, uuid: uuid::Uuid, swarm: &Swarm) -> Option<String> {
    if let Some(ent) = {
        let ecs = swarm.ecs.read();
        ecs.get_resource::<EntityUuidIndex>().and_then(|idx| idx.get(&uuid))
    } && swarm_entity_is_live_or_connecting(swarm, ent)
    {
        let ecs = swarm.ecs.read();
        if let Some(st) = ecs.get::<State>(ent)
            && !st.worker.is_empty()
            && st.worker != self_id
        {
            return Some(st.worker.clone());
        }
    }
    let ws = ctx().workers.lock().unwrap();
    for (other_id, rt) in ws.iter() {
        if other_id != self_id
            && (rt.connected || rt.joining.is_some() || rt.halting)
            && rt.account.as_ref().is_some_and(|a| a.uuid() == uuid)
        {
            return Some(other_id.clone());
        }
    }
    None
}

/// Detach any offline worker's stale `rt.bot` handle that points at `entity` when `self_id`
/// legitimately adopts Azalea's reused `Entity` under `uuid_connect_lock` (`B-R8-H1`).
pub fn detach_offline_entity_holders(ws: &mut HashMap<String, WorkerRt>, self_id: &str, entity: Entity) {
    for (other_id, rt) in ws.iter_mut() {
        if other_id != self_id
            && !rt.connected
            && rt.joining.is_none()
            && !rt.halting
            && rt.bot.as_ref().is_some_and(|b| b.entity == entity)
        {
            rt.bot = None;
        }
    }
}

/// Look up any existing Azalea ECS entity for `account`'s UUID (Azalea `ab3f442` reuses entities
/// forever via `EntityUuidIndex`, even after `rt.bot` has been cleared to `None`, `B-R7-H2`).
pub fn swarm_entity_for_account(swarm: &Swarm, account: &Account) -> Option<Entity> {
    let uuid = account.uuid();
    let ecs = swarm.ecs.read();
    ecs.get_resource::<EntityUuidIndex>().and_then(|idx| idx.get(&uuid))
}

/// Teardown gate: true while `entity` still holds any `CreateConnectionTask`, `InternalReconnectAfter`,
/// `RawConnection` (including dead `is_alive == false` awaiting `PostUpdate` removal), or `AuthTask`
/// (`B-R8-M2`). Use `bot_connection_is_live_or_connecting` for `on_disconnect` filtering instead.
pub fn swarm_entity_is_live_or_connecting(swarm: &Swarm, entity: Entity) -> bool {
    let ecs = swarm.ecs.read();
    ecs.get::<CreateConnectionTask>(entity).is_some()
        || ecs.get::<InternalReconnectAfter>(entity).is_some()
        || ecs.get::<RawConnection>(entity).is_some()
        || ecs.get::<AuthTask>(entity).is_some()
}

/// Tear down an arbitrary ECS entity (used when `rt.bot` is `None` but `EntityUuidIndex` still
/// holds this worker's reused entity awaiting `PostUpdate` disconnect cleanup, `B-R7-H2`, `B-R8-M2`).
pub fn halt_swarm_entity(swarm: &Swarm, entity: Entity) {
    let mut ecs = swarm.ecs.write();
    let mut emit_disconnect = false;
    if let Ok(mut e) = ecs.get_entity_mut(entity) {
        emit_disconnect = e.contains::<RawConnection>();
        e.remove::<InternalReconnectAfter>();
        e.remove::<CreateConnectionTask>();
        e.remove::<AuthTask>();
    }
    if emit_disconnect {
        ecs.write_message(DisconnectEvent { entity, reason: None });
    }
}

/// Cancel a superseded uncommitted `Swarm::add_with_opts` client: removes pending connect/auth tasks
/// and ONLY writes a `DisconnectEvent` when `RawConnection` was already inserted so no spurious
/// `PostUpdate` disconnect races the next generation in the same tick (`B-R8-M2`).
pub fn halt_uncommitted_bot(bot: &Client) {
    let mut ecs = bot.ecs.write();
    let mut emit_disconnect = false;
    if let Ok(mut e) = ecs.get_entity_mut(bot.entity) {
        emit_disconnect = e.contains::<RawConnection>();
        e.remove::<InternalReconnectAfter>();
        e.remove::<CreateConnectionTask>();
        e.remove::<AuthTask>();
    }
    if emit_disconnect {
        ecs.write_message(DisconnectEvent { entity: bot.entity, reason: None });
    }
}

/// Pre-stamp `State { worker }` onto an existing disconnected reused entity right before
/// `Swarm::add_with_opts` (under `uuid_connect_lock`, after confirming `!swarm_entity_is_live_or_connecting`)
/// so a fast back-to-back tick cannot dispatch `Event::Spawn` with the prior worker's `State` (`B-R9-L5`).
pub fn prestamp_dead_entity_worker(swarm: &Swarm, entity: Entity, worker_id: &str) {
    let mut ecs = swarm.ecs.write();
    if let Ok(mut e) = ecs.get_entity_mut(entity) {
        e.insert(State { worker: worker_id.to_string() });
    }
}

/// True when `bot.entity`'s current ECS `State.worker` still belongs to `worker_id` (`B-R9-L5`).
fn bot_matches_worker_in_ecs(bot: &Client, worker_id: &str) -> bool {
    let ecs = bot.ecs.read();
    ecs.get::<State>(bot.entity).is_some_and(|st| st.worker == worker_id)
}

/// True when the Azalea client entity currently holds an active in-world connection
/// (used outside `c.workers` lock to ignore stale queued `Event::Spawn` on reused entities).
pub fn bot_is_spawned_and_alive(bot: &Client) -> bool {
    let ecs = bot.ecs.read();
    ecs.get::<InLoadedChunk>(bot.entity).is_some()
        && ecs.get::<RawConnection>(bot.entity).is_some_and(|c| c.is_alive())
}

/// True while the Azalea client entity has an active connection or in-flight join/reconnect task
/// (used outside `c.workers` lock to ignore stale queued `DisconnectEvent`s on reused entities and
/// ensure prior `RawConnection` teardown finished before calling `Swarm::add_with_opts`).
/// Standalone `AuthTask` is intentionally omitted because Azalea only polls `AuthTask` while
/// `RawConnection` is alive (`B-R7-M1`).
pub fn bot_connection_is_live_or_connecting(bot: &Client) -> bool {
    let ecs = bot.ecs.read();
    ecs.get::<CreateConnectionTask>(bot.entity).is_some()
        || ecs.get::<InternalReconnectAfter>(bot.entity).is_some()
        || ecs.get::<RawConnection>(bot.entity).is_some_and(|c| c.is_alive())
}

/// Panic-safe replacement for `bot.set_selected_hotbar_slot(slot)`: verifies the entity still has
/// an `Inventory` component under the ECS write lock so a concurrent disconnect can never panic
/// Azalea's `handle_set_selected_hotbar_slot_event` observer (`exit(101)`).
pub fn safe_set_selected_hotbar_slot(bot: &Client, slot: u8) -> Result<()> {
    ensure!(slot < 9, "hotbar slot {slot} out of range 0..=8");
    let mut ecs = bot.ecs.write();
    if ecs.get::<Inventory>(bot.entity).is_none() {
        bail!("bot disconnected (no active inventory)");
    }
    ecs.trigger(azalea::client_inventory::SetSelectedHotbarSlotEvent { entity: bot.entity, slot });
    Ok(())
}

/// Canonical owner key for `egress_history` on static Tazzyronth workers, matching
/// `account_ops::canonical_egress_owner` (`uuid:<32-hex>`) so a static worker and an imported
/// vault account for the same player never self-collide.
pub fn canonical_worker_egress_owner(worker: &Worker, loaded_uuid: Option<&str>) -> String {
    if let Some(u) = loaded_uuid {
        let compact: String = u.chars().filter(|c| *c != '-').collect::<String>().to_ascii_lowercase();
        if compact.len() == 32 && compact.bytes().all(|b| b.is_ascii_hexdigit()) {
            return format!("uuid:{compact}");
        }
    }
    if let Some(p) = worker.account.strip_prefix("prism:").or_else(|| worker.account.strip_prefix("modrinth:")) {
        let compact: String = p.chars().filter(|c| *c != '-').collect::<String>().to_ascii_lowercase();
        if compact.len() == 32 && compact.bytes().all(|b| b.is_ascii_hexdigit()) {
            return format!("uuid:{compact}");
        }
    }
    if let Some(name) = worker.account.strip_prefix("offline:") {
        let compact: String = crate::accounts::offline_uuid(name)
            .chars()
            .filter(|c| *c != '-')
            .collect::<String>()
            .to_ascii_lowercase();
        if compact.len() == 32 && compact.bytes().all(|b| b.is_ascii_hexdigit()) {
            return format!("uuid:{compact}");
        }
    }
    worker.account.clone()
}

/// The key the egress ledger records this worker's addresses under.
pub(crate) fn worker_egress_owner(w: &Worker) -> String {
    let loaded_uuid = try_with_worker(&w.id, |rt| rt.account.as_ref().map(|a| a.uuid().simple().to_string())).flatten().or_else(|| ctx().db.account_uuid(&w.account));
    canonical_worker_egress_owner(w, loaded_uuid.as_deref())
}

pub async fn check_route_pub(r: &Route) -> bool {
    check_route(r).await
}

pub async fn check_preflight_pub() -> bool {
    check_preflight().await
}

fn static_worker_matches_player(w: &Worker, username: &str, compact_uuid: &str) -> bool {
    if (!username.is_empty() && (w.player().eq_ignore_ascii_case(username) || w.id.eq_ignore_ascii_case(username)))
        || (!compact_uuid.is_empty()
            && w.account
                .strip_prefix("prism:")
                .or_else(|| w.account.strip_prefix("modrinth:"))
                .is_some_and(|p| p.replace('-', "").eq_ignore_ascii_case(compact_uuid)))
    {
        return true;
    }
    let rt_match = try_with_worker(&w.id, |rt| {
        (!username.is_empty() && !rt.player.is_empty() && rt.player.eq_ignore_ascii_case(username))
            || (!compact_uuid.is_empty()
                && rt.account.as_ref().is_some_and(|a| a.uuid().simple().to_string().eq_ignore_ascii_case(compact_uuid)))
    })
    .unwrap_or(false);
    if rt_match {
        return true;
    }
    !compact_uuid.is_empty()
        && ctx()
            .db
            .account_uuid(&w.account)
            .is_some_and(|u| u.eq_ignore_ascii_case(compact_uuid))
}

/// If a fleet worker or dynamic Multi bot plays the same player/UUID, atomically reserve it (`MANUAL_RESERVED`)
/// and wait up to 5 s for a clean disconnect so the interactive client never collides with it.
pub async fn yield_worker_for_player(username: &str, player_uuid: &str) -> Option<String> {
    let c = ctx();
    let compact: String = player_uuid.chars().filter(|ch| *ch != '-').collect();
    let mut first_yielded: Option<String> = None;
    // 1. Yield ALL matching static Tazzyronth workers (do not return early before yielding matching
    //    dynamic bots sharing the same username/UUID, `B-R8-H1`).
    let static_matches: Vec<String> = c
        .cfg
        .workers
        .iter()
        .filter(|w| static_worker_matches_player(w, username, &compact))
        .map(|w| w.id.clone())
        .collect();
    for worker_id in static_matches {
        let already_manual = with_worker(&worker_id, |rt| rt.mode == Mode::Manual);
        if !already_manual {
            set_mode(&worker_id, Mode::Manual);
            stop(&worker_id, "claimed for in-game account switch");
            let _ = wait_until(Duration::from_secs(5), || with_worker(&worker_id, |rt| !rt.connected)).await;
        }
        if first_yielded.is_none() {
            first_yielded = Some(worker_id);
        }
    }
    // 2. Also yield ALL matching active dynamic Multi bots so the interactive client never collides.
    // Only transition to Mode::Manual if the bot was actually active (so release_worker_for_player
    // never auto-starts a dynamic bot the user had explicitly stopped).
    let dyn_ids: Vec<String> = {
        let mut dyn_bots = c.dyn_bots.lock().unwrap();
        let mut ws = c.workers.lock().unwrap();
        let matching: Vec<String> = dyn_bots
            .values()
            .filter(|b| {
                let spec_match = (!username.is_empty() && b.username.eq_ignore_ascii_case(username))
                    || (!compact.is_empty() && b.player_uuid.replace('-', "").eq_ignore_ascii_case(&compact));
                let rt_match = ws.get(&b.bot_id).is_some_and(|rt| {
                    (!username.is_empty() && !rt.player.is_empty() && rt.player.eq_ignore_ascii_case(username))
                        || (!compact.is_empty()
                            && rt.account.as_ref().is_some_and(|a| a.uuid().simple().to_string().eq_ignore_ascii_case(&compact)))
                });
                spec_match || rt_match
            })
            .map(|b| b.bot_id.clone())
            .collect();
        let mut yielded = Vec::new();
        for id in matching {
            if let Some(spec) = dyn_bots.get_mut(&id) {
                let rt_active = ws.get(&id).is_some_and(|rt| rt.connected || rt.joining.is_some());
                if spec.wanted || rt_active {
                    spec.wanted = false;
                    spec.batch_queued = false;
                    spec.connect_gen = spec.connect_gen.wrapping_add(1);
                    if let Some(rt) = ws.get_mut(&id) {
                        rt.mode = Mode::Manual;
                    }
                    yielded.push(id);
                }
            }
        }
        yielded
    };
    for bot_id in dyn_ids {
        stop(&bot_id, "claimed for in-game account switch");
        let _ = wait_until(Duration::from_secs(5), || with_worker(&bot_id, |rt| !rt.connected)).await;
        if first_yielded.is_none() {
            first_yielded = Some(bot_id);
        }
    }
    first_yielded
}

pub fn halt_bot(bot: &Client) {
    halt(bot);
}

pub fn stop_bot(w: &str, reason: &str) {
    stop(w, reason);
}

pub fn set_worker_paused(w: &str) {
    set_mode(w, Mode::Paused);
    stop(w, "paused by user");
}

pub fn set_worker_resumed(w: &str) {
    with_worker(w, |rt| {
        rt.crash_loop = false;
        rt.fails = 0;
        rt.retry_at = Instant::now();
    });
    set_mode(w, Mode::Active);
}

/// Release a worker or dynamic Multi bot previously reserved for an interactive account back to active mode.
pub fn release_worker_for_player(username: &str, player_uuid: &str) -> Option<String> {
    let c = ctx();
    let compact: String = player_uuid.chars().filter(|ch| *ch != '-').collect();
    if let Some(worker_id) = c
        .cfg
        .workers
        .iter()
        .find(|w| static_worker_matches_player(w, username, &compact))
        .map(|w| w.id.clone())
        && with_worker(&worker_id, |rt| rt.mode == Mode::Manual)
    {
        set_mode(&worker_id, Mode::Active);
        return Some(worker_id);
    }
    let dyn_id = {
        let dyn_bots = c.dyn_bots.lock().unwrap();
        dyn_bots
            .values()
            .find(|b| {
                (!username.is_empty() && b.username.eq_ignore_ascii_case(username))
                    || (!compact.is_empty() && b.player_uuid.replace('-', "").eq_ignore_ascii_case(&compact))
            })
            .map(|b| b.bot_id.clone())
    };
    if let Some(bot_id) = dyn_id
        && try_with_worker(&bot_id, |rt| rt.mode == Mode::Manual).unwrap_or(false)
    {
        if let Some(spec) = c.dyn_bots.lock().unwrap().get_mut(&bot_id) {
            spec.wanted = true;
        }
        set_mode(&bot_id, Mode::Active);
        return Some(bot_id);
    }
    None
}

pub fn config() -> &'static Config {
    &ctx().cfg
}

/// The control socket's path once the fleet exists; for the panic hook.
pub fn socket_path() -> Option<&'static std::path::Path> {
    CTX.get().map(|c| c.cfg.socket.as_path())
}

/// The gateway socket's path once the fleet exists; for the panic hook.
pub fn gateway_socket_path() -> Option<&'static std::path::Path> {
    CTX.get().map(|c| c.cfg.gateway_socket.as_path())
}

pub fn is_detached() -> bool {
    CTX.get().is_some_and(|c| c.detached.load(Ordering::SeqCst))
}

pub fn set_detached(detached: bool) {
    if let Some(c) = CTX.get() {
        c.detached.store(detached, Ordering::SeqCst);
        crate::ipc::emit_if_ready("state_changed", json!({"detached": detached}));
    }
}

pub fn uptime_secs() -> u64 {
    ctx().started.elapsed().as_secs()
}

pub(crate) fn server() -> String {
    ctx().server.lock().unwrap().clone()
}

pub(crate) fn resolved_socket() -> Option<SocketAddr> {
    ctx().swarm.get().filter(|_| ctx().resolved.load(Ordering::SeqCst)).map(|s| s.address.read().socket)
}

/// Whether an address is a literal one, which needs no lookup.
pub fn is_literal(address: &ServerAddr) -> bool {
    address.host.parse::<std::net::IpAddr>().is_ok()
}

/// Look the server's name up if that is still to do. Called only with a passing preflight.
async fn ensure_server() -> bool {
    let c = ctx();
    if c.resolved.load(Ordering::SeqCst) {
        return true;
    }
    let address = server();
    if address.trim().is_empty() {
        return false;
    }
    let found = match ServerAddr::try_from(address.as_str()) {
        Ok(parsed) => timeout(Duration::from_secs(10), ResolvedAddr::new(parsed)).await.ok().and_then(Result::ok),
        Err(_) => None,
    };
    let Some(found) = found else {
        raise(
            "health:server",
            format!("cannot find the server {address}; workers stay offline until it is found"),
            vec![("action", "tazzyronth server <address>".into())],
        );
        return false;
    };
    info!("server {address} resolved to {}", format_resolved(found.socket));
    *c.swarm.get().expect("swarm started").address.write() = found;
    c.resolved.store(true, Ordering::SeqCst);
    clear("health:server", format!("server {address} found"));
    true
}

pub fn ip_family(addr: SocketAddr) -> &'static str {
    if addr.is_ipv6() { "IPv6" } else { "IPv4" }
}

pub fn format_resolved(addr: SocketAddr) -> String {
    format!("{addr} ({})", ip_family(addr))
}

pub(crate) fn with_worker<T>(id: &str, f: impl FnOnce(&mut WorkerRt) -> T) -> T {
    f(ctx().workers.lock().unwrap().get_mut(id).expect("known worker"))
}

pub(crate) fn try_with_worker<T>(id: &str, f: impl FnOnce(&mut WorkerRt) -> T) -> Option<T> {
    ctx().workers.lock().unwrap().get_mut(id).map(f)
}

fn farm_names(worker: &str) -> String {
    let v: Vec<&str> = ctx().cfg.farms_of(worker).map(|f| f.id.as_str()).collect();
    if v.is_empty() { "-".into() } else { v.join(", ") }
}

pub fn send_test_alert(message: &str) {
    alert("WARNING", message.to_string(), vec![("source", "test".into())]);
}

fn alert(level: &'static str, title: String, fields: Vec<(&'static str, String)>) {
    send_alert(level, title, fields, 1);
}

fn send_alert(level: &'static str, title: String, fields: Vec<(&'static str, String)>, repeat: u32) {
    ctx().db.log(None, None, &Msg::Alert { level, title: &title });
    let field_map: serde_json::Map<String, Value> = fields.iter().map(|(k, v)| ((*k).to_string(), Value::String(v.clone()))).collect();
    crate::ipc::emit_if_ready("incident", json!({"level": level, "title": title, "fields": field_map}));
    if matches!(level, "WARNING" | "CRITICAL" | "RECOVERED") {
        crate::ipc::emit_if_ready("proximity", json!({"level": level, "title": title, "fields": field_map}));
    }
    let _ = ctx().alerts.send(Alert { level, title, fields, repeat });
}

/// Open a health incident. Alerts once per incident; asking again while it is open does nothing.
fn raise(key: &str, title: String, fields: Vec<(&'static str, String)>) {
    if !ctx().incidents.lock().unwrap().insert(key.to_string()) {
        return;
    }
    if ctx().db.open_incident(key, "HEALTH", &title) {
        alert("HEALTH", title, fields);
    }
}

fn clear(key: &str, title: String) {
    if ctx().incidents.lock().unwrap().remove(key) && ctx().db.close_incident(key) {
        alert("RECOVERED", title, vec![]);
    }
}

/// Close an incident that no longer means anything, without announcing a recovery.
fn drop_incident(key: &str) {
    ctx().incidents.lock().unwrap().remove(key);
    ctx().db.close_incident(key);
}

pub(crate) fn pause(w: &str, why: &str) {
    set_mode(w, Mode::Paused);
    ctx().db.log(Some(w), None, &Msg::Pause);
    stop(w, why);
}

pub(crate) fn resume(w: &str, why: String) {
    with_worker(w, WorkerRt::fresh);
    set_mode(w, Mode::Active);
    clear(&format!("health:crashloop:{w}"), why);
}

fn set_mode(w: &str, mode: Mode) {
    let was = with_worker(w, |rt| std::mem::replace(&mut rt.mode, mode));
    ctx().db.set_worker_mode(w, mode.name());
    if was == Mode::Manual && mode != Mode::Manual {
        repin(w);
    }
    crate::ipc::emit_if_ready("state_changed", json!({"worker": w, "mode": mode.label()}));
}

/// Unpinning is for one manual session: an account leaving manual control is pinned again.
fn repin(w: &str) {
    let c = ctx();
    if let Some(worker) = c.cfg.workers.iter().find(|x| x.id == w)
        && c.db.is_unpinned(worker.player())
    {
        c.db.set_unpinned(worker.player(), false);
        c.db.log(Some(w), None, &Msg::Pinned { player: worker.player(), pinned: true, cut: 0 });
    }
}

/// Should this worker hold or attempt a connection right now?
fn wanted(w: &str) -> bool {
    wanted_inner(w, true)
}

/// Stricter variant for `Event::Spawn`: a `best_proxy` bot whose *assigned* route is failing
/// must disconnect (so `connect_loop` can re-select a healthy proxy) rather than staying online
/// on the failed route just because some other route is healthy (`B-R9-M2`).
fn wanted_to_stay_connected(w: &str) -> bool {
    wanted_inner(w, false)
}

fn wanted_inner(w: &str, allow_best_proxy_failover: bool) -> bool {
    let c = ctx();
    let dyn_spec = c.dyn_bots.lock().unwrap().get(w).cloned();
    if let Some(spec) = dyn_spec {
        if !spec.wanted {
            return false;
        }
        if !c.cfg.preflight_cmd.is_empty() && !c.preflight_ok.load(Ordering::SeqCst) {
            return false;
        }
        if let Some(ref rid) = spec.route_id {
            let rts = c.routes.lock().unwrap();
            if rts.get(rid).is_some_and(|rt| rt.checked && !rt.ok) {
                if spec.pin_mode == "strict_pin" || spec.proxy_mode == "manual_route" {
                    return false;
                }
                if spec.proxy_mode == "best_proxy" {
                    if !allow_best_proxy_failover {
                        return false;
                    }
                    let has_alt = rts.iter().any(|(other_id, other_rt)| other_id != rid && other_rt.ok);
                    if !has_alt {
                        return false;
                    }
                }
            }
        }
        return try_with_worker(w, |rt| rt.mode == Mode::Active && !rt.crash_loop).unwrap_or(false);
    }
    c.preflight_ok.load(Ordering::SeqCst)
        && c.resolved.load(Ordering::SeqCst)
        && !c.moving.load(Ordering::SeqCst)
        && c.routes.lock().unwrap().get(&c.cfg.worker(w).route).is_some_and(|r| r.ok)
        && try_with_worker(w, |rt| rt.mode == Mode::Active && !rt.crash_loop && rt.account.is_some()).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_routed_players_game_must_leave_through_its_route() {
        let cfg = Config::parse(
            r#"
            server = "s"
            [[route]]
            id = "relay"
            proxy = "socks5://10.0.0.1:1080"
            check_cmd = ["true"]
            expect = "1.1.1.1"
            [[route]]
            id = "host"
            check_cmd = ["true"]
            expect = "2.2.2.2"
            [[route]]
            id = "flexible-host"
            check_cmd = ["true"]
            expect = "3.3.3.3"
            allow_any_client_ip = true
            [[worker]]
            id = "AltOne"
            account = "offline:AltOne"
            route = "relay"
            [[client]]
            player = "MainPlayer"
            route = "host"
            [[client]]
            player = "Flexible"
            route = "flexible-host"
            "#,
        )
        .unwrap();
        let game = |player: &str, host_net: bool| crate::usage::GameClient { pid: 1, player: player.into(), host_net, rss_mb: 0.0, cpu_pct: 0.0 };
        let fine = |_: &str| None;
        let pinned = |_: &str| false;
        assert!(outside_route(&cfg, &game("altone", true), fine, pinned).unwrap().contains("without `tazzyronth play`"));
        assert_eq!(outside_route(&cfg, &game("AltOne", false), fine, pinned), None, "in a namespace of its own");
        assert_eq!(outside_route(&cfg, &game("MainPlayer", true), fine, pinned), None, "a host route runs on this machine's network");
        let moved = |id: &str| matches!(id, "host" | "flexible-host").then(|| "its egress is not the pinned one".to_string());
        assert!(outside_route(&cfg, &game("MainPlayer", true), moved, pinned).unwrap().contains("fails its check"));
        assert_eq!(outside_route(&cfg, &game("Flexible", true), moved, pinned), None);
        assert_eq!(outside_route(&cfg, &game("Someone", true), moved, pinned), None, "a player without a route");
        let unpinned = |p: &str| p.eq_ignore_ascii_case("altone");
        assert_eq!(outside_route(&cfg, &game("AltOne", true), fine, unpinned), None, "an unpinned game is meant to use this machine's network");
    }

    #[test]
    fn toggle_sneak_policy_uncrouches_for_interaction_and_screens() {
        assert!(should_crouch(true, true, false, false));
        assert!(!should_crouch(false, true, false, false), "must not crouch before connected");
        assert!(!should_crouch(true, false, false, false), "sneak disabled");
        assert!(!should_crouch(true, true, true, false), "must uncrouch while interacting with spawner");
        assert!(!should_crouch(true, true, false, true), "must uncrouch while a container screen is open");
        assert!(!should_crouch(true, true, true, true));
    }

    #[test]
    fn sidebar_balance_and_money_formatting() {
        assert_eq!(parse_balance("$ 463K"), Some((463_000.0, "$463K".into())));
        assert_eq!(parse_balance("$ 0"), Some((0.0, "$0".into())));
        assert_eq!(parse_balance("~$ 607k"), Some((607_000.0, "$607K".into())));
        assert_eq!(parse_balance("Balance: $1.25M"), Some((1_250_000.0, "$1.25M".into())));
        assert_eq!(parse_balance("★ 109 "), None);
        assert_eq!(parse_balance("$ not-a-number"), None);

        let mut sb = HashMap::new();
        sb.insert("sidebar_line_1".into(), "★ 109 ".into());
        sb.insert("sidebar_line_0".into(), "$ 463K".into());
        assert_eq!(sidebar_balance(&sb), Some((463_000.0, "$463K".into())));

        assert_eq!(format_money(0.0), "$0");
        assert_eq!(format_money(500.0), "$500");
        assert_eq!(format_money(463_000.0), "$463K");
        assert_eq!(format_money(1_070_000.0), "$1.07M");
        assert_eq!(format_money(2_500_000_000.0), "$2.5B");
    }

    #[test]
    fn duration_parsing_for_delayed_collect() {
        assert_eq!(parse_duration_ms("30s").unwrap(), 30_000);
        assert_eq!(parse_duration_ms("5m").unwrap(), 300_000);
        assert_eq!(parse_duration_ms("1h30m").unwrap(), 5_400_000);
        assert_eq!(parse_duration_ms("1d2h3m4s").unwrap(), 93_784_000);
        for bad in ["", "0s", "5", "5x", "-5m", "31d", "abc"] {
            assert!(parse_duration_ms(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn stale_proxy_session_retries_but_real_takeover_steps_aside() {
        let patterns = crate::config::Takeover::default().in_use_messages;
        let t0 = Instant::now();
        let proxy_cache = "You are already online\nYou are connected to proxy: 98741ad647a7\nConnect reason: proxy request-join-cache login";

        // Login refused 8s after our own connected session dropped: retry with backoff.
        assert_eq!(
            classify_disconnect(Mode::Active, false, proxy_cache, &patterns, Some(t0), t0 + Duration::from_secs(8), 90.0),
            DisconnectAction::RetryStaleSession(Duration::from_secs(8))
        );
        // Once the grace period expires, a persistent refusal steps aside into MANUAL_RESERVED.
        assert_eq!(
            classify_disconnect(Mode::Active, false, proxy_cache, &patterns, Some(t0), t0 + Duration::from_secs(90), 90.0),
            DisconnectAction::StepAside
        );
        // Kicked while actively connected ("another location"): step aside immediately, never retry.
        assert_eq!(
            classify_disconnect(Mode::Active, true, "You logged in from another location", &patterns, Some(t0), t0 + Duration::from_secs(2), 90.0),
            DisconnectAction::StepAside
        );
        // Login refused with no prior drop (e.g. human was already playing before daemon started): step aside.
        assert_eq!(
            classify_disconnect(Mode::Active, false, proxy_cache, &patterns, None, t0, 90.0),
            DisconnectAction::StepAside
        );
        // Grace period disabled (0.0): step aside immediately.
        assert_eq!(
            classify_disconnect(Mode::Active, false, proxy_cache, &patterns, Some(t0), t0 + Duration::from_secs(8), 0.0),
            DisconnectAction::StepAside
        );
        // Ordinary disconnect is never treated as in-use.
        assert_eq!(
            classify_disconnect(Mode::Active, true, "connection closed", &patterns, None, t0, 90.0),
            DisconnectAction::Normal
        );
        // Non-active worker does not step aside.
        assert_eq!(
            classify_disconnect(Mode::Paused, false, proxy_cache, &patterns, None, t0, 90.0),
            DisconnectAction::Normal
        );
    }

    #[test]
    fn route_expect_fallback_pins_primary_and_backup_strictly() {
        let cfg = Config::parse(
            r#"
            server = "s"
            require_ipv6 = true
            [[route]]
            id = "route-host"
            expect = "198.51.100.54 2001:db8:29:b4::e02a"
            expect_fallback = "198.51.100.54"
            check_cmd = ["true"]
            [[worker]]
            id = "MainPlayer"
            account = "offline:MainPlayer"
            route = "route-host"
            "#,
        )
        .unwrap();
        let r = &cfg.routes[0];
        assert!(r.matches_pinned("198.51.100.54 2001:db8:29:b4::e02a", None));
        assert!(!r.is_fallback("198.51.100.54 2001:db8:29:b4::e02a"));
        assert!(r.matches_pinned("198.51.100.54", None));
        assert!(r.is_fallback("198.51.100.54"));
        assert!(!r.matches_pinned("203.0.113.133", None), "must reject other relays");
        assert!(!r.matches_pinned("198.51.100.54 2001:db8:29:b4::9999", None), "must reject wrong IPv6");
        assert_eq!(r.pinned_label(None).as_deref(), Some("198.51.100.54 2001:db8:29:b4::e02a | fallback 198.51.100.54"));

        // expect_fallback without primary expect is rejected.
        let bad = r#"
            server = "s"
            [[route]]
            id = "r1"
            expect_fallback = "198.51.100.54"
            check_cmd = ["true"]
        "#;
        assert!(Config::parse(bad).is_err());
    }

    #[test]
    fn route_rt_invalidation_resets_fields_and_monotonic_gen_prevents_aba() {
        let mut rt = RouteRt::new_unchecked();
        let g1 = rt.invalidate_gen;
        assert!(g1 > 0);
        rt.ok = true;
        rt.checked = true;
        rt.checked_at = Some(Instant::now());
        rt.egress = "203.0.113.42".into();
        rt.proxy = Some("127.0.0.1:1080".parse().unwrap());
        rt.problem = "old".into();
        rt.verified_owner = Some("uuid:0123456789abcdef0123456789abcdef".into());
        rt.verified_proxy_hash = proxy_url_hash(Some("socks5://userA:passA@127.0.0.1:1080"));

        rt.reset_invalidated();
        assert!(!rt.ok);
        assert!(!rt.checked);
        assert!(rt.checked_at.is_none());
        assert!(rt.egress.is_empty());
        assert!(rt.proxy.is_none());
        assert!(rt.problem.is_empty());
        assert!(rt.verified_owner.is_none());
        assert!(rt.verified_proxy_hash.is_none());
        assert!(rt.invalidate_gen > g1, "invalidation must advance global monotonic generation");

        // Simulating route_delete + route_upsert must never wrap back to an earlier generation (no ABA).
        let g2 = rt.invalidate_gen;
        let recreated = RouteRt::new_unchecked();
        assert!(recreated.invalidate_gen > g2);

        // Proxy hash binds credentials and host:port tightly and separates host routes (None).
        let h_none = proxy_url_hash(None);
        let h_a = proxy_url_hash(Some("socks5://userA:passA@127.0.0.1:1080"));
        let h_b = proxy_url_hash(Some("socks5://userB:passA@127.0.0.1:1080"));
        let h_c = proxy_url_hash(Some("socks5://userA:passA@127.0.0.1:1081"));
        assert!(h_none.is_none());
        assert_ne!(h_a, h_none);
        assert_ne!(h_a, h_b);
        assert_ne!(h_a, h_c);
        assert_eq!(h_a, proxy_url_hash(Some("socks5://userA:passA@127.0.0.1:1080")));
    }
}
