//! Phase 3 Multi Profiles, Dynamic Bot Fleet Launcher, Pacing Engine,
//! Deduplicated Multi-Bot Chat Buffer, Concurrent Route Prober & Diagnostics Export.

use std::{
    collections::{HashSet, VecDeque},
    fmt,
    future::Future,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::{Mutex, atomic::Ordering},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use azalea::{
    JoinOpts,
    account::{Account, AccountTrait},
    auth::{certs::Certificates, sessionserver::{self, ClientSessionServerError, SessionServerJoinOpts}},
    entity::{Position, metadata::Health},
    local_player::Hunger,
    protocol::address::{ResolvedAddr, ServerAddr},
};
use serde_json::{Value, json};
use tokio::{sync::oneshot, time::sleep};
use uuid::Uuid;

use crate::{
    account_ops::{canonical_egress_owner, ensure_fresh_account_token_pub},
    accounts::now_ms,
    db::{MultiProfileRow, VaultAccountRow},
    fleet::{
        Mode, State, WorkerRt, all_routes, check_preflight_pub, check_route_pub, clear_worker_ephemeral_state, ctx,
        data_dir, detach_offline_entity_holders, find_route, gateway_status, halt_bot, halt_swarm_entity,
        halt_uncommitted_bot, prestamp_dead_entity_worker, proxy_url_hash, redact_sensitive_command, stop_bot,
        swarm_entity_for_account, swarm_entity_is_live_or_connecting, try_with_worker, uptime_secs,
        uuid_connect_lock, uuid_owned_by_other_worker,
    },
    ipc::emit_if_ready,
    policy_ops::{AutoAcceptConfig, PacketPolicyConfig, parse_quick_actions},
    vault::encrypt_secret,
};

// ---- Azalea AccountTrait wrapper for online vault accounts ----

struct VaultOnlineAccount {
    username: String,
    uuid: Uuid,
    access_token: Mutex<String>,
    certs: Mutex<Option<Certificates>>,
}

impl fmt::Debug for VaultOnlineAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VaultOnlineAccount")
            .field("username", &self.username)
            .field("uuid", &self.uuid)
            .field("access_token", &"<redacted>")
            .finish()
    }
}

impl AccountTrait for VaultOnlineAccount {
    fn username(&self) -> &str {
        &self.username
    }

    fn uuid(&self) -> Uuid {
        self.uuid
    }

    fn access_token(&self) -> Option<String> {
        Some(self.access_token.lock().unwrap().clone())
    }

    fn certs(&self) -> Option<Certificates> {
        self.certs.lock().unwrap().clone()
    }

    fn set_certs(&self, certs: Certificates) {
        *self.certs.lock().unwrap() = Some(certs);
    }

    fn join<'a>(
        &'a self,
        public_key: &'a [u8],
        private_key: &'a [u8; 16],
        server_id: &'a str,
        proxy: Option<reqwest::Proxy>,
    ) -> Pin<Box<dyn Future<Output = Result<(), ClientSessionServerError>> + Send + 'a>> {
        Box::pin(async move {
            let access_token = self.access_token.lock().unwrap().clone();
            sessionserver::join(SessionServerJoinOpts {
                access_token: &access_token,
                public_key,
                private_key,
                uuid: &self.uuid,
                server_id,
                proxy,
            })
            .await
        })
    }
}

/// Deterministic Azalea ECS `EntityUuidIndex` UUID for a vault account without requiring an active
/// access token (`B-R9-M1`). Online kinds use `player_uuid`; offline kinds use `Account::offline(username)`.
fn expected_azalea_uuid(username: &str, player_uuid: &str, kind: &str) -> Uuid {
    if matches!(kind, "microsoft" | "prism" | "modrinth" | "session") {
        Uuid::parse_str(player_uuid).unwrap_or_else(|_| Account::offline(username).uuid())
    } else {
        Account::offline(username).uuid()
    }
}

fn build_azalea_account(username: &str, player_uuid: &str, kind: &str, access_token: &str) -> Account {
    let online = matches!(kind, "microsoft" | "prism" | "modrinth" | "session") && !access_token.is_empty();
    if online {
        let parsed = expected_azalea_uuid(username, player_uuid, kind);
        Account::from(VaultOnlineAccount {
            username: username.to_string(),
            uuid: parsed,
            access_token: Mutex::new(access_token.to_string()),
            certs: Mutex::new(None),
        })
    } else {
        Account::offline(username)
    }
}

/// Verified route snapshot binding `azalea_proxy` to the exact `RouteRt` generation, proxy URL hash,
/// resolved `SocketAddr`, and claimed `egress` validated by `resolve_route_for_bot` (`B-R9-M2`).
struct VerifiedRoute {
    route_id: String,
    invalidate_gen: u64,
    proxy_hash: Option<[u8; 32]>,
    proxy_addr: Option<SocketAddr>,
    egress: String,
    must_be_healthy: bool,
    azalea_proxy: Option<azalea::protocol::connect::Proxy>,
}

// ---- Dynamic Multi Bot Specification ----

#[derive(Debug, Clone)]
pub struct DynBotSpec {
    pub bot_id: String,
    pub account_id: String,
    pub username: String,
    pub player_uuid: String,
    pub kind: String,
    pub server: String,
    pub proxy_mode: String,
    pub manual_route_id: Option<String>,
    pub route_id: Option<String>,
    pub pin_mode: String,
    pub profile_id: Option<String>,
    pub auto_reconnect: bool,
    pub wanted: bool,
    pub batch_queued: bool,
    pub connect_gen: u64,
    pub last_error: String,
}

/// Canonical dynamic bot ID for a vault account, disambiguating duplicate usernames across distinct account IDs.
pub fn dyn_bot_id(account_id: &str, username: &str) -> String {
    let base = format!("m:{username}");
    let dyn_map = ctx().dyn_bots.lock().unwrap();
    if let Some(existing) = dyn_map.values().find(|s| s.account_id == account_id) {
        return existing.bot_id.clone();
    }
    if let Some(other) = dyn_map.get(&base)
        && other.account_id != account_id
    {
        let suffix: String = account_id.chars().filter(|c| c.is_ascii_alphanumeric()).take(6).collect();
        if !suffix.is_empty() {
            return format!("{base}#{suffix}");
        }
    }
    base
}

// ---- Pacing Policy ----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacingPolicy {
    pub delay_ms: u64,
    pub max_concurrent: usize,
    pub adaptive: bool,
}

impl PacingPolicy {
    pub fn resolve(preset: &str, custom_delay_ms: i64, custom_max_concurrent: i64) -> Self {
        match preset.trim().to_ascii_lowercase().as_str() {
            "gentle" => Self { delay_ms: 6000, max_concurrent: 1, adaptive: false },
            "fast" => Self { delay_ms: 1000, max_concurrent: 4, adaptive: false },
            "auto" => Self { delay_ms: 2500, max_concurrent: 2, adaptive: true },
            "custom" => Self {
                delay_ms: custom_delay_ms.clamp(200, 60_000) as u64,
                max_concurrent: custom_max_concurrent.clamp(1, 16) as usize,
                adaptive: false,
            },
            _ => Self { delay_ms: 3000, max_concurrent: 2, adaptive: false },
        }
    }

    pub fn effective_delay(&self, recent_failures: usize) -> Duration {
        if !self.adaptive || recent_failures == 0 {
            return Duration::from_millis(self.delay_ms);
        }
        let mult = (1u64 << recent_failures.min(4)).min(8);
        Duration::from_millis((self.delay_ms.saturating_mul(mult)).min(30_000))
    }
}

// ---- Deduplicated Multi-Bot Chat Ring Buffer ----

const CHAT_BUFFER_CAP: usize = 400;
const CHAT_DEDUP_WINDOW_MS: i64 = 1500;
const MAX_CHAT_LINE_BYTES: usize = 2048;
const MAX_CHAT_BOTS_PER_ENTRY: usize = 64;

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

#[derive(Debug, Clone)]
pub struct MultiChatEntry {
    pub seq: u64,
    pub ts_ms: i64,
    pub line: String,
    pub system: bool,
    pub bots: Vec<String>,
    pub count: usize,
}

#[derive(Default)]
pub struct MultiChatBuffer {
    next_seq: u64,
    entries: VecDeque<MultiChatEntry>,
}

impl MultiChatBuffer {
    pub fn push(&mut self, bot: &str, line: &str, system: bool) -> MultiChatEntry {
        let now = now_ms();
        let bounded_line = truncate_utf8(line, MAX_CHAT_LINE_BYTES);
        // Merge duplicate chat arriving across multiple bots within CHAT_DEDUP_WINDOW_MS.
        for entry in self.entries.iter_mut().rev().take(12) {
            if now - entry.ts_ms > CHAT_DEDUP_WINDOW_MS {
                break;
            }
            if entry.line == bounded_line && entry.system == system {
                entry.count += 1;
                entry.ts_ms = now;
                if entry.bots.len() < MAX_CHAT_BOTS_PER_ENTRY && !entry.bots.iter().any(|b| b == bot) {
                    entry.bots.push(bot.to_string());
                }
                return entry.clone();
            }
        }
        self.next_seq += 1;
        let entry = MultiChatEntry {
            seq: self.next_seq,
            ts_ms: now,
            line: bounded_line,
            system,
            bots: vec![bot.to_string()],
            count: 1,
        };
        if self.entries.len() >= CHAT_BUFFER_CAP {
            self.entries.pop_front();
        }
        self.entries.push_back(entry.clone());
        entry
    }

    pub fn history(&self, limit: usize, bot_filter: Option<&str>, query: Option<&str>) -> Vec<Value> {
        let q = query.map(|s| s.to_ascii_lowercase());
        let mut out: Vec<Value> = self
            .entries
            .iter()
            .rev()
            .filter(|e| {
                if let Some(b) = bot_filter
                    && !b.is_empty()
                    && !e.bots.iter().any(|x| x.eq_ignore_ascii_case(b))
                {
                    return false;
                }
                if let Some(ref ql) = q
                    && !ql.is_empty()
                    && !e.line.to_ascii_lowercase().contains(ql)
                {
                    return false;
                }
                true
            })
            .take(limit.clamp(1, CHAT_BUFFER_CAP))
            .map(chat_entry_json)
            .collect();
        out.reverse();
        out
    }
}

pub fn chat_entry_json(e: &MultiChatEntry) -> Value {
    json!({
        "seq": e.seq,
        "ts_ms": e.ts_ms,
        "line": e.line,
        "system": e.system,
        "bots": e.bots,
        "count": e.count,
    })
}

pub fn record_multi_chat(bot: &str, line: &str, system: bool) {
    let entry = ctx().multi_chat.lock().unwrap().push(bot, line, system);
    emit_if_ready("multi_chat", chat_entry_json(&entry));
}

// ---- Profile CRUD RPCs ----

fn profile_to_json(row: &MultiProfileRow) -> Value {
    let auto_accept: Value = serde_json::from_str(&row.auto_accept_json).unwrap_or_else(|_| json!({}));
    let packet_policy: Value = serde_json::from_str(&row.packet_policy_json).unwrap_or_else(|_| json!({}));
    let quick_actions: Value = serde_json::from_str(&row.quick_actions_json).unwrap_or_else(|_| json!([]));
    json!({
        "id": row.id,
        "name": row.name,
        "server": row.server,
        "account_ids": row.account_ids,
        "proxy_mode": row.proxy_mode,
        "manual_route_id": row.manual_route_id,
        "pacing_preset": row.pacing_preset,
        "connect_delay_ms": row.connect_delay_ms,
        "max_concurrent": row.max_concurrent,
        "auto_reconnect": row.auto_reconnect,
        "auto_login_enabled": row.auto_login_enabled,
        "has_auto_login_password": row.auto_login_password_enc.as_ref().is_some_and(|b| !b.is_empty()),
        "auto_accept": auto_accept,
        "packet_policy": packet_policy,
        "quick_actions": quick_actions,
        "captcha_enabled": row.captcha_enabled,
        "created_at": row.created_at,
        "updated_at": row.updated_at,
    })
}

pub fn profile_list() -> Value {
    let rows: Vec<Value> = ctx().db.list_multi_profiles().iter().map(profile_to_json).collect();
    json!({ "profiles": rows })
}

pub fn profile_upsert(params: &Value) -> Result<Value> {
    let name = params.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
    ensure!(!name.is_empty() && name.len() <= 64, "profile name must be 1..=64 characters");
    let id = params
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let server = params.get("server").and_then(Value::as_str).unwrap_or("").trim().to_string();
    if !server.is_empty() {
        ensure!(ServerAddr::try_from(server.as_str()).is_ok(), "invalid server address {server:?}");
    }
    let account_ids: Vec<String> = params
        .get("account_ids")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect())
        .unwrap_or_default();
    let proxy_mode = params.get("proxy_mode").and_then(Value::as_str).unwrap_or("account_pin");
    ensure!(
        matches!(proxy_mode, "direct" | "manual_route" | "best_proxy" | "account_pin"),
        "proxy_mode must be direct, manual_route, best_proxy, or account_pin"
    );
    let manual_route_id = params.get("manual_route_id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(String::from);
    if proxy_mode == "manual_route" {
        let rid = manual_route_id.as_deref().context("manual_route_id is required when proxy_mode is manual_route")?;
        ensure!(find_route(rid).is_some(), "unknown route {rid}");
    }
    let pacing_preset = params.get("pacing_preset").and_then(Value::as_str).unwrap_or("balanced");
    ensure!(
        matches!(pacing_preset, "gentle" | "balanced" | "fast" | "auto" | "custom"),
        "pacing_preset must be gentle, balanced, fast, auto, or custom"
    );
    let connect_delay_ms = params.get("connect_delay_ms").and_then(Value::as_i64).unwrap_or(3000).clamp(200, 60_000);
    let max_concurrent = params.get("max_concurrent").and_then(Value::as_i64).unwrap_or(2).clamp(1, 16);
    let prev = ctx().db.get_multi_profile(&id);
    let auto_reconnect = params.get("auto_reconnect").and_then(Value::as_bool).unwrap_or(true);
    let auto_login_enabled = params
        .get("auto_login_enabled")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| prev.as_ref().is_some_and(|p| p.auto_login_enabled));
    let auto_login_password_enc = match params.get("auto_login_password").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        Some(pw) => Some(encrypt_secret(&data_dir(), pw.as_bytes())?),
        None => None,
    };
    let auto_accept_json = match params.get("auto_accept") {
        Some(v) => {
            let mut aa = AutoAcceptConfig::from_profile_json(&v.to_string(), auto_login_enabled);
            aa.sanitize();
            serde_json::to_string(&aa).unwrap_or_else(|_| "{}".into())
        }
        None => prev.as_ref().map(|p| p.auto_accept_json.clone()).unwrap_or_else(|| "{}".into()),
    };
    let packet_policy_json = match params.get("packet_policy") {
        Some(v) => {
            let mut pp = PacketPolicyConfig::from_profile_json(&v.to_string());
            pp.sanitize();
            serde_json::to_string(&pp).unwrap_or_else(|_| "{}".into())
        }
        None => prev.as_ref().map(|p| p.packet_policy_json.clone()).unwrap_or_else(|| "{}".into()),
    };
    let quick_actions_json = match params.get("quick_actions") {
        Some(v) => {
            let qa = parse_quick_actions(&v.to_string());
            serde_json::to_string(&qa).unwrap_or_else(|_| "[]".into())
        }
        None => prev.as_ref().map(|p| p.quick_actions_json.clone()).unwrap_or_else(|| "[]".into()),
    };
    let captcha_enabled = params
        .get("captcha_enabled")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| prev.as_ref().is_some_and(|p| p.captcha_enabled));

    let now = now_ms();
    let row = MultiProfileRow {
        id: id.clone(),
        name: name.to_string(),
        server,
        account_ids,
        proxy_mode: proxy_mode.to_string(),
        manual_route_id,
        pacing_preset: pacing_preset.to_string(),
        connect_delay_ms,
        max_concurrent,
        auto_reconnect,
        auto_login_enabled,
        auto_login_password_enc,
        auto_accept_json,
        packet_policy_json,
        quick_actions_json,
        captcha_enabled,
        created_at: prev.map_or(now, |p| p.created_at),
        updated_at: now,
    };
    ctx().db.upsert_multi_profile(&row);
    crate::policy_ops::refresh_all_policy_caches();
    let stored = ctx().db.get_multi_profile(&id).context("profile disappeared after upsert")?;
    emit_if_ready("state_changed", json!({"profile_upserted": id}));
    Ok(json!({ "profile": profile_to_json(&stored) }))
}

pub fn profile_delete(params: &Value) -> Result<Value> {
    let id = params.get("id").and_then(Value::as_str).context("profile_delete requires id")?;
    let deleted = ctx().db.delete_multi_profile(id);
    emit_if_ready("state_changed", json!({"profile_deleted": id}));
    Ok(json!({ "id": id, "deleted": deleted }))
}

// ---- Unified Fleet & Multi Bot Roster ----

fn bot_vitals(bot: Option<&azalea::Client>) -> (Option<[f64; 3]>, Option<String>, Option<f32>, Option<u32>) {
    let Some(bot) = bot else {
        return (None, None, None, None);
    };
    let dim = bot.world_name().ok().map(|n| n.0.to_string());
    let ecs = bot.ecs.read();
    let pos = ecs.get::<Position>(bot.entity).map(|p| [p.x, p.y, p.z]);
    let hp = ecs.get::<Health>(bot.entity).map(|h| **h);
    let food = ecs.get::<Hunger>(bot.entity).map(|h| h.food);
    (pos, dim, hp, food)
}

pub fn multi_roster() -> Value {
    let c = ctx();
    // Strict lock order: dyn_bots -> workers -> routes -> server -> active_account.
    // Never hold any mutex while reading bot.ecs.
    let (mut rows, online_count, joining_count): (Vec<(Value, Option<azalea::Client>)>, usize, usize) = {
        let dyn_bots = c.dyn_bots.lock().unwrap();
        let ws = c.workers.lock().unwrap();
        let rts = c.routes.lock().unwrap();
        let default_server = c.server.lock().unwrap().clone();
        let active_acc = c.active_account.lock().unwrap().clone();

        let mut rows = Vec::new();
        let mut online_count = 0usize;
        let mut joining_count = 0usize;

        // 1. Static Tazzyronth config.toml workers
        for w in &c.cfg.workers {
            let Some(rt) = ws.get(&w.id) else { continue };
            let route_rt = rts.get(&w.route);
            let status = if rt.connected {
                online_count += 1;
                "online"
            } else if rt.joining.is_some() {
                joining_count += 1;
                "joining"
            } else if rt.mode == Mode::Manual {
                "manual"
            } else if rt.mode == Mode::Paused {
                "paused"
            } else if rt.crash_loop {
                "crashloop"
            } else {
                "offline"
            };
            let client = rt.bot.clone().filter(|_| rt.connected);
            let fallback_uuid = rt.account.as_ref().map(|a| a.uuid().to_string()).unwrap_or_default();
            let balance = rt
                .balance
                .as_ref()
                .map(|(_, t)| t.clone())
                .or_else(|| c.db.account_balance(&w.id).map(|(_, t)| t));
            rows.push((
                json!({
                    "id": w.id,
                    "username": rt.player,
                    "uuid": fallback_uuid,
                    "source": "tazzyronth",
                    "account_id": w.account,
                    "profile_id": Value::Null,
                    "server": default_server,
                    "route_id": w.route,
                    "egress": route_rt.map(|r| r.egress.as_str()).unwrap_or(""),
                    "status": status,
                    "connected": rt.connected,
                    "joining": rt.joining.is_some(),
                    "mode": format!("{:?}", rt.mode).to_ascii_lowercase(),
                    "uptime_secs": rt.since.map(|s| s.elapsed().as_secs()),
                    "balance": balance,
                    "last_error": "",
                }),
                client,
            ));
        }

        // 2. Dynamic Multi bots launched from vault accounts
        let mut dyn_list: Vec<&DynBotSpec> = dyn_bots.values().collect();
        dyn_list.sort_by(|a, b| a.username.cmp(&b.username).then_with(|| a.bot_id.cmp(&b.bot_id)));
        for spec in dyn_list {
            let rt = ws.get(&spec.bot_id);
            let route_rt = spec.route_id.as_deref().and_then(|rid| rts.get(rid));
            let connected = rt.is_some_and(|x| x.connected);
            let joining = rt.is_some_and(|x| x.joining.is_some());
            let mode = rt.map_or(Mode::Paused, |x| x.mode);
            let status = if connected {
                online_count += 1;
                "online"
            } else if joining {
                joining_count += 1;
                "joining"
            } else if mode == Mode::Manual {
                "manual"
            } else if !spec.last_error.is_empty() {
                "error"
            } else {
                "offline"
            };
            let client = rt.and_then(|x| x.bot.clone().filter(|_| x.connected));
            let fallback_uuid = if !spec.player_uuid.is_empty() {
                spec.player_uuid.clone()
            } else {
                rt.and_then(|x| x.account.as_ref().map(|a| a.uuid().to_string())).unwrap_or_default()
            };
            let balance = rt
                .and_then(|x| x.balance.as_ref().map(|(_, t)| t.clone()))
                .or_else(|| c.db.vault_account_balance(&spec.account_id).map(|(_, t)| t));
            let is_claimed = active_acc.as_deref() == Some(spec.account_id.as_str());
            rows.push((
                json!({
                    "id": spec.bot_id,
                    "username": spec.username,
                    "uuid": fallback_uuid,
                    "source": "multi",
                    "kind": spec.kind,
                    "account_id": spec.account_id,
                    "profile_id": spec.profile_id,
                    "server": spec.server,
                    "proxy_mode": spec.proxy_mode,
                    "route_id": spec.route_id,
                    "pin_mode": spec.pin_mode,
                    "egress": route_rt.map(|r| r.egress.as_str()).unwrap_or(""),
                    "status": status,
                    "connected": connected,
                    "joining": joining,
                    "mode": format!("{mode:?}").to_ascii_lowercase(),
                    "claimed_by_human": is_claimed,
                    "uptime_secs": rt.and_then(|x| x.since).map(|s| s.elapsed().as_secs()),
                    "balance": balance,
                    "last_error": spec.last_error,
                }),
                client,
            ));
        }

        (rows, online_count, joining_count)
    };

    let mut bots = Vec::with_capacity(rows.len());
    for (mut obj, client) in rows.drain(..) {
        let (pos, dim, hp, food) = bot_vitals(client.as_ref());
        let live_uuid = client.as_ref().and_then(|c| {
            let ecs = c.ecs.read();
            ecs.get::<azalea::entity::EntityUuid>(c.entity).map(|u| (**u).to_string())
        });
        if let Some(map) = obj.as_object_mut() {
            if let Some(u) = live_uuid
                && !u.is_empty()
            {
                map.insert("uuid".into(), json!(u));
            }
            map.insert("pos".into(), json!(pos));
            map.insert("dimension".into(), json!(dim));
            map.insert("health".into(), json!(hp));
            map.insert("food".into(), json!(food));
        }
        bots.push(obj);
    }

    json!({
        "online": online_count,
        "joining": joining_count,
        "total": bots.len(),
        "bots": bots,
    })
}

// ---- Concurrent Route Prober ----

pub async fn multi_probe_routes() -> Value {
    let c = ctx();
    let routes = all_routes();
    if !c.cfg.preflight_cmd.is_empty() && !check_preflight_pub().await {
        let items: Vec<Value> = routes
            .into_iter()
            .map(|(route, managed, label, _)| {
                let pinned = route.pinned_label(c.db.pinned_egress(&route.id).as_deref());
                json!({
                    "id": route.id,
                    "label": label,
                    "managed": managed,
                    "via": route.redacted_proxy(),
                    "has_proxy": route.proxy.is_some(),
                    "ok": false,
                    "latency_ms": 0,
                    "egress": "",
                    "pinned": pinned,
                    "problem": "network preflight failed",
                })
            })
            .collect();
        return json!({ "routes": items });
    }
    let mut set = tokio::task::JoinSet::new();
    for (route, managed, label, _) in routes {
        set.spawn(async move {
            let started = Instant::now();
            let ok = check_route_pub(&route).await;
            let latency_ms = started.elapsed().as_millis() as u64;
            let c = ctx();
            let rt = c.routes.lock().unwrap().get(&route.id).cloned().unwrap_or_default();
            let live_route = find_route(&route.id);
            let live_ok = ok
                && rt.checked
                && rt.checked_at.is_some()
                && rt.ok
                && live_route
                    .as_ref()
                    .is_some_and(|lr| rt.verified_proxy_hash == proxy_url_hash(lr.proxy.as_deref()));
            let display = live_route.as_ref().unwrap_or(&route);
            let pinned = display.pinned_label(c.db.pinned_egress(&route.id).as_deref());
            (live_ok, latency_ms, json!({
                "id": route.id,
                "label": label,
                "managed": managed,
                "via": display.redacted_proxy(),
                "has_proxy": display.proxy.is_some(),
                "ok": live_ok,
                "latency_ms": latency_ms,
                "egress": if live_ok { rt.egress } else { String::new() },
                "pinned": pinned,
                "problem": rt.problem,
            }))
        });
    }
    let mut items = Vec::new();
    while let Some(res) = set.join_next().await {
        if let Ok(item) = res {
            items.push(item);
        }
    }
    items.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let list: Vec<Value> = items.into_iter().map(|(_, _, v)| v).collect();
    json!({ "routes": list })
}

// ---- Fail-Closed Route Assignment for Dynamic Multi Bots ----

fn check_direct_allowed_for_account(pin_mode: &str, username: &str) -> Result<()> {
    if pin_mode == "strict_pin" {
        bail!("account {username} has strict_pin enabled; refusing direct connection");
    }
    Ok(())
}

fn active_fleet_routes(exclude_bot_id: Option<&str>) -> HashSet<String> {
    let c = ctx();
    let mut occupied = HashSet::new();
    let dyn_bots = c.dyn_bots.lock().unwrap();
    let ws = c.workers.lock().unwrap();
    for w in &c.cfg.workers {
        if ws.get(&w.id).is_some_and(|rt| rt.connected || rt.joining.is_some()) {
            occupied.insert(w.route.clone());
        }
    }
    for (id, spec) in dyn_bots.iter() {
        if exclude_bot_id == Some(id.as_str()) {
            continue;
        }
        if ws.get(id).is_some_and(|rt| rt.connected || rt.joining.is_some())
            && let Some(rid) = &spec.route_id
        {
            occupied.insert(rid.clone());
        }
    }
    occupied
}

async fn resolve_route_for_bot(
    bot_id: &str,
    row: &VaultAccountRow,
    proxy_mode: &str,
    manual_route_id: Option<&str>,
    used_routes: &mut HashSet<String>,
    cached_probe: &mut Option<Vec<Value>>,
) -> Result<Option<VerifiedRoute>> {
    let c = ctx();
    let username = row.username.as_str();
    let account_pin_mode = row.pin_mode.as_str();
    let account_route_id = row.route_id.as_deref();
    let owner_key = canonical_egress_owner(row);

    // Strict account pin ALWAYS overrides profile direct/best_proxy/manual mode (fail-closed!).
    let effective_mode = if account_pin_mode == "strict_pin" { "account_pin" } else { proxy_mode };

    let chosen_route_id: Option<String> = match effective_mode {
        "direct" => {
            check_direct_allowed_for_account(account_pin_mode, username)?;
            None
        }
        "account_pin" => match account_pin_mode {
            "off" => None,
            _ => {
                let rid = account_route_id.with_context(|| format!("account {username} has pin_mode={account_pin_mode} but no route_id"))?;
                Some(rid.to_string())
            }
        },
        "manual_route" => {
            let rid = manual_route_id.context("manual_route proxy mode requires manual_route_id")?;
            Some(rid.to_string())
        }
        "best_proxy" => {
            if cached_probe.is_none() {
                let probed = multi_probe_routes().await;
                *cached_probe = Some(probed.get("routes").and_then(Value::as_array).cloned().unwrap_or_default());
            }
            let occupied = if c.cfg.unique_egress { active_fleet_routes(Some(bot_id)) } else { HashSet::new() };
            let arr = cached_probe.as_deref().unwrap_or(&[]);
            let pick = arr.iter().find_map(|r| {
                let ok = r.get("ok").and_then(Value::as_bool).unwrap_or(false);
                let has_proxy = r.get("has_proxy").and_then(Value::as_bool).unwrap_or(false);
                let id = r.get("id").and_then(Value::as_str)?;
                let egress = r.get("egress").and_then(Value::as_str).unwrap_or("");
                if !ok || !has_proxy {
                    return None;
                }
                if c.cfg.unique_egress && (used_routes.contains(id) || occupied.contains(id)) {
                    return None;
                }
                if c.cfg.unique_egress
                    && !egress.is_empty()
                    && c.db
                        .check_egress_conflict(egress, &owner_key, c.cfg.unique_egress_v4_prefix, c.cfg.unique_egress_v6_prefix)
                        .is_err()
                {
                    return None;
                }
                Some(id.to_string())
            });
            let rid = pick.context("no healthy proxy route available for best_proxy mode (fail-closed)")?;
            used_routes.insert(rid.clone());
            Some(rid)
        }
        other => bail!("unsupported proxy_mode {other:?}"),
    };

    let Some(rid) = chosen_route_id else {
        return Ok(None);
    };

    let route = find_route(&rid).with_context(|| format!("unknown route {rid}"))?;
    let strict = account_pin_mode == "strict_pin" || effective_mode == "manual_route" || effective_mode == "best_proxy";
    if !c.cfg.preflight_cmd.is_empty() && !check_preflight_pub().await {
        bail!("network preflight failed for route {rid} (fail-closed)");
    }
    let check_ok = check_route_pub(&route).await;
    // Re-fetch live route AFTER awaiting `check_route_pub` so proxy credentials and resolved
    // `SocketAddr` cannot split-brain across a concurrent `route_upsert` / `route_delete`.
    let route = find_route(&rid).with_context(|| format!("route {rid} was removed during verification"))?;
    ensure!(
        effective_mode != "best_proxy" || route.proxy.is_some(),
        "route {rid} no longer has a proxy for best_proxy mode (fail-closed)"
    );
    let expected_hash = proxy_url_hash(route.proxy.as_deref());
    let must_be_healthy = strict || route.expect.is_some() || route.proxy.is_some() || !route.allow_any_client_ip;
    // Validate `RouteRt` and claim egress atomically under `c.routes` (`routes -> db` leaf order, `A-R8-L1`, `B-R9-M2`).
    let (invalidate_gen, resolved_proxy, verified_egress, hash_matches) = {
        let rts = c.routes.lock().unwrap();
        let rt = rts
            .get(&rid)
            .with_context(|| format!("route {rid} was removed during verification"))?;
        if !rt.checked || rt.checked_at.is_none() {
            bail!("route {rid} verification was invalidated; refusing join for {username}");
        }
        let hash_matches = rt.verified_proxy_hash == expected_hash;
        let rt_valid = check_ok && rt.ok && hash_matches && (route.proxy.is_none() || rt.proxy.is_some());
        if must_be_healthy && !rt_valid {
            let why = if !rt.problem.is_empty() {
                rt.problem.as_str()
            } else if !hash_matches {
                "route proxy configuration changed during verification"
            } else {
                "route check failed or was invalidated"
            };
            bail!("route {rid} unhealthy ({why}); refusing join for {username}");
        }
        if account_pin_mode == "strict_pin" {
            ensure!(
                route.has_egress_check() && !rt.egress.is_empty(),
                "route {rid} has no verified egress IP; refusing strict_pin join for {username}"
            );
            if route.proxy.is_none() && !route.allow_any_client_ip && c.cfg.preflight_cmd.is_empty() {
                bail!("route {rid} is a host route without proxy or preflight; refusing strict_pin join for {username}");
            }
        }
        if c.cfg.unique_egress
            && !rt.egress.is_empty()
            && let Err(conflict) = c.db.claim_egress_checked(&rt.egress, &owner_key, c.cfg.unique_egress_v4_prefix, c.cfg.unique_egress_v6_prefix)
        {
            bail!("IP/prefix collision on route {rid} for {username}: {}", conflict.reason());
        }
        (rt.invalidate_gen, rt.proxy, rt.egress.clone(), hash_matches)
    };
    let azalea_proxy = match (route.parsed_proxy(), resolved_proxy) {
        (Ok(Some(parsed)), Some(addr)) if hash_matches => Some(parsed.to_azalea_proxy(addr)?),
        (Ok(Some(_)), _) => bail!("proxy address for route {rid} could not be verified (fail-closed)"),
        (Ok(None), _) => None,
        (Err(e), _) => return Err(e),
    };
    Ok(Some(VerifiedRoute {
        route_id: rid,
        invalidate_gen,
        proxy_hash: expected_hash,
        proxy_addr: resolved_proxy,
        egress: verified_egress,
        must_be_healthy,
        azalea_proxy,
    }))
}

async fn resolve_server_addr(parsed_addr: ServerAddr) -> Result<ResolvedAddr> {
    if let Ok(ip) = parsed_addr.host.parse::<IpAddr>() {
        let socket = SocketAddr::new(ip, parsed_addr.port);
        return Ok(ResolvedAddr { server: parsed_addr, socket });
    }
    let res = tokio::time::timeout(Duration::from_secs(10), ResolvedAddr::new(parsed_addr.clone()))
        .await
        .map_err(|_| anyhow!("DNS lookup timed out for {}:{}", parsed_addr.host, parsed_addr.port))?;
    res.map_err(|e| anyhow!("DNS lookup failed for {}:{}: {e}", parsed_addr.host, parsed_addr.port))
}

// ---- Dynamic Bot Launch, Stop, Reconnect, Broadcast ----

async fn connect_dyn_bot(
    bot_id: &str,
    proxy_mode: &str,
    manual_route_id: Option<&str>,
    used_routes: &mut HashSet<String>,
    cached_probe: &mut Option<Vec<Value>>,
    join_began: Option<Instant>,
    expected_gen: Option<u64>,
) -> Result<()> {
    let c = ctx();
    let clear_joining_if_ours = || {
        if let Some(began) = join_began {
            try_with_worker(bot_id, |rt| {
                if rt.joining == Some(began) {
                    rt.joining = None;
                }
            });
        }
    };
    let spec = c.dyn_bots.lock().unwrap().get(bot_id).cloned().with_context(|| format!("unknown bot {bot_id}"))?;
    let my_gen = spec.connect_gen;
    if expected_gen.is_some_and(|g| g != my_gen) || !spec.wanted {
        clear_joining_if_ours();
        return Ok(());
    }
    let mut row = c.db.get_vault_account(&spec.account_id).with_context(|| format!("vault account {} missing", spec.account_id))?;

    let initial_uuid = expected_azalea_uuid(&row.username, &row.player_uuid, &row.kind);
    {
        let active = c.active_account.lock().unwrap();
        if let Some(ref aid) = *active {
            let same_uuid = aid == &row.id
                || c.db
                    .get_vault_account(aid)
                    .is_some_and(|a| expected_azalea_uuid(&a.username, &a.player_uuid, &a.kind) == initial_uuid);
            ensure!(!same_uuid, "account {} is currently active in-game; release it first", row.username);
        }
    }

    // Enforce host network preflight BEFORE any DNS lookup, OAuth refresh, or TCP dial —
    // even for direct / non-strict dynamic bots.
    if !c.cfg.preflight_cmd.is_empty() && !check_preflight_pub().await {
        bail!("network preflight failed; refusing join for {}", row.username);
    }

    let parsed_addr = ServerAddr::try_from(spec.server.as_str()).map_err(|_| anyhow!("invalid server address {:?}", spec.server))?;
    let verified_route = resolve_route_for_bot(
        bot_id,
        &row,
        proxy_mode,
        manual_route_id,
        used_routes,
        cached_probe,
    )
    .await?;

    let resolved_addr = resolve_server_addr(parsed_addr).await?;
    let access_token = ensure_fresh_account_token_pub(
        &mut row,
        false,
        verified_route.as_ref().map(|v| v.route_id.as_str()),
    )
    .await?;
    let account = build_azalea_account(&row.username, &row.player_uuid, &row.kind, &access_token);
    let saved_balance = c.db.vault_account_balance(&row.id);

    let swarm = c.swarm.get().context("Azalea swarm not initialised yet")?.clone();
    let account_uuid = account.uuid();
    let effective_mode = if row.pin_mode == "strict_pin" { "account_pin" } else { proxy_mode };

    // Shared validator comparing live `RouteRt` + fresh DB account + `active_account` against the
    // exact `VerifiedRoute` snapshot used to build `azalea_proxy` (`B-R9-M2`, `B-R9-L2`, `B-R9-L3`).
    // Callers holding `routes` -> `active_account` -> `db` satisfy the global acyclic lock order.
    let check_bound_guards = |rts: &std::collections::HashMap<String, crate::fleet::RouteRt>, active_id: Option<&str>| -> Result<()> {
        ensure!(
            c.cfg.preflight_cmd.is_empty() || c.preflight_ok.load(Ordering::SeqCst),
            "network preflight failed during join prep for {bot_id}"
        );
        if let Some(aid) = active_id {
            let same_uuid = aid == row.id
                || c.db
                    .get_vault_account(aid)
                    .is_some_and(|a| expected_azalea_uuid(&a.username, &a.player_uuid, &a.kind) == account_uuid);
            ensure!(!same_uuid, "account {} became active in-game during join prep", row.username);
        }
        let fresh = c
            .db
            .get_vault_account(&row.id)
            .with_context(|| format!("vault account {} was removed during join prep", row.id))?;
        ensure!(
            fresh.pin_mode == row.pin_mode
                && fresh.route_id == row.route_id
                && fresh.username == row.username
                && fresh.player_uuid == row.player_uuid,
            "account {} configuration changed during join prep; retry join",
            fresh.username
        );
        if let Some(ref vr) = verified_route {
            let live = find_route(&vr.route_id)
                .with_context(|| format!("route {} was removed during join prep", vr.route_id))?;
            ensure!(
                effective_mode != "best_proxy" || live.proxy.is_some(),
                "route {} no longer has a proxy for best_proxy mode",
                vr.route_id
            );
            let live_hash = proxy_url_hash(live.proxy.as_deref());
            ensure!(
                live_hash == vr.proxy_hash,
                "route {} proxy configuration changed during join prep for {bot_id}",
                vr.route_id
            );
            let rt = rts
                .get(&vr.route_id)
                .with_context(|| format!("route {} was removed during join prep", vr.route_id))?;
            ensure!(
                rt.invalidate_gen == vr.invalidate_gen
                    && rt.checked
                    && rt.checked_at.is_some()
                    && rt.verified_proxy_hash == vr.proxy_hash
                    && rt.proxy == vr.proxy_addr
                    && rt.egress == vr.egress,
                "route {} was invalidated or rotated during join prep for {bot_id}",
                vr.route_id
            );
            ensure!(
                !vr.must_be_healthy || (rt.ok && (live.proxy.is_none() || rt.proxy.is_some())),
                "route {} became unhealthy during join prep for {bot_id}",
                vr.route_id
            );
            if row.pin_mode == "strict_pin" {
                ensure!(
                    live.has_egress_check() && !rt.egress.is_empty(),
                    "route {} lost verified egress IP during join prep for {bot_id}",
                    vr.route_id
                );
                if live.proxy.is_none() && !live.allow_any_client_ip && c.cfg.preflight_cmd.is_empty() {
                    bail!(
                        "route {} is a host route without proxy or preflight; refusing strict_pin join for {}",
                        vr.route_id,
                        row.username
                    );
                }
            }
        }
        Ok(())
    };

    // Acquire global per-Minecraft-UUID lock so neither same-worker restarts nor cross-`bot_id`
    // duplicates can race or silently evict each other on Azalea's `EntityUuidIndex` (`B-R8-H1`).
    let connect_lock = uuid_connect_lock(account_uuid);
    let _connect_guard = connect_lock.lock().await;

    // Re-check liveness, `stop()` cancellation (`rt.joining`), preflight, active-human lease,
    // route health, and cross-worker UUID ownership after acquiring `_connect_guard`.
    if let Some(holder) = uuid_owned_by_other_worker(bot_id, account_uuid, &swarm) {
        bail!("account {} (UUID {account_uuid}) is already active on worker {holder}", row.username);
    }
    {
        let rts = c.routes.lock().unwrap();
        let active = c.active_account.lock().unwrap();
        check_bound_guards(&rts, active.as_deref())?;
    }

    let (still_active, cancelled_by_stop, existing_bot) = {
        let dyn_map = c.dyn_bots.lock().unwrap();
        let active = dyn_map
            .get(bot_id)
            .is_some_and(|s| s.wanted && s.connect_gen == my_gen);
        let mut ws = c.workers.lock().unwrap();
        if !active {
            if let Some(began) = join_began
                && let Some(rt) = ws.get_mut(bot_id)
                && rt.joining == Some(began)
            {
                rt.joining = None;
            }
            (false, false, None)
        } else if let Some(began) = join_began
            && ws.get(bot_id).is_some_and(|rt| rt.joining != Some(began))
        {
            (false, true, None)
        } else {
            let old = ws.get_mut(bot_id).and_then(|rt| {
                let prior = rt.bot.clone()?;
                let need_halt = !rt.halting;
                rt.halting = true;
                Some((prior, need_halt))
            });
            (true, false, old)
        }
    };
    if cancelled_by_stop {
        bail!("join for {bot_id} cancelled by preflight/route stop");
    }
    if !still_active {
        return Ok(());
    }
    // Also inspect Azalea's `EntityUuidIndex` when `rt.bot == None` so this worker's reused entity
    // awaiting `PostUpdate` teardown never causes `StartJoinServerEvent` to be dropped (`B-R7-H2`, `B-R8-M2`).
    // Safe against cross-worker eviction because `uuid_owned_by_other_worker` already verified above.
    let existing_entity = existing_bot
        .as_ref()
        .map(|(b, _)| b.entity)
        .or_else(|| swarm_entity_for_account(&swarm, &account));
    if let Some((old, need_halt)) = existing_bot {
        if need_halt {
            halt_bot(&old);
        }
    } else if let Some(ent) = existing_entity
        && swarm_entity_is_live_or_connecting(&swarm, ent)
    {
        halt_swarm_entity(&swarm, ent);
    }
    if let Some(old_entity) = existing_entity {
        for _ in 0..60 {
            let gen_ok = c
                .dyn_bots
                .lock()
                .unwrap()
                .get(bot_id)
                .is_some_and(|s| s.wanted && s.connect_gen == my_gen);
            if !gen_ok {
                clear_joining_if_ours();
                return Ok(());
            }
            if let Some(began) = join_began
                && try_with_worker(bot_id, |rt| rt.joining != Some(began)).unwrap_or(false)
            {
                bail!("join for {bot_id} cancelled by preflight/route stop");
            }
            let ecs_dead = !swarm_entity_is_live_or_connecting(&swarm, old_entity);
            let rt_cleared = try_with_worker(bot_id, |rt| {
                !rt.connected && rt.bot.as_ref().is_none_or(|b| b.entity != old_entity)
            })
            .unwrap_or(true);
            if ecs_dead && rt_cleared {
                break;
            }
            sleep(Duration::from_millis(25)).await;
        }
        // Azalea's `handle_start_join_server_event` silently ignores `StartJoinServerEvent` if the
        // reused entity still has a `RawConnection`/`AuthTask`. Do NOT call `clear_joining_if_ours()`
        // here so `connect_loop` records `last_error` + backoff (`B-R8-L1`).
        ensure!(
            !swarm_entity_is_live_or_connecting(&swarm, old_entity),
            "prior connection for {bot_id} did not close in time"
        );
        try_with_worker(bot_id, |rt| {
            if rt.bot.as_ref().is_some_and(|b| b.entity == old_entity) {
                rt.bot = None;
                rt.connected = false;
                rt.halting = false;
            }
        });
    }

    // Final post-teardown re-check of ECS ownership outside mutexes, then validate bound route /
    // fresh DB pin / active account atomically under strict `dyn_bots -> workers -> routes -> active_account -> db`
    // lock order right alongside stamping `s.route_id` and `rt.joining` (`B-R9-M2`, `B-R9-L2`).
    if let Some(holder) = uuid_owned_by_other_worker(bot_id, account_uuid, &swarm) {
        bail!("account {} (UUID {account_uuid}) is already active on worker {holder}", row.username);
    }

    let join_stamp = join_began.unwrap_or_else(Instant::now);
    let my_seq = {
        let mut dyn_map = c.dyn_bots.lock().unwrap();
        let mut ws = c.workers.lock().unwrap();
        let active_bot = dyn_map
            .get(bot_id)
            .is_some_and(|s| s.wanted && s.connect_gen == my_gen);
        if !active_bot {
            if let Some(began) = join_began
                && let Some(rt) = ws.get_mut(bot_id)
                && rt.joining == Some(began)
            {
                rt.joining = None;
            }
            return Ok(());
        }
        if let Some(began) = join_began
            && ws.get(bot_id).is_some_and(|rt| rt.joining != Some(began))
        {
            bail!("join for {bot_id} cancelled by preflight/route stop");
        }
        if let Some((holder, _)) = ws.iter().find(|(other_id, ort)| {
            other_id.as_str() != bot_id
                && (ort.connected || ort.joining.is_some() || ort.halting)
                && ort.account.as_ref().is_some_and(|a| a.uuid() == account_uuid)
        }) {
            bail!("account {} (UUID {account_uuid}) is already active on worker {holder}", row.username);
        }
        {
            let rts = c.routes.lock().unwrap();
            let active_human = c.active_account.lock().unwrap();
            check_bound_guards(&rts, active_human.as_deref())?;
        }
        let s = dyn_map.get_mut(bot_id).unwrap();
        let rt = ws
            .entry(bot_id.to_string())
            .or_insert_with(|| WorkerRt::new(None, row.username.clone(), Mode::Active, false, saved_balance));
        rt.mode = Mode::Active;
        rt.crash_loop = false;
        rt.player = row.username.clone();
        rt.account = Some(account.clone());
        rt.joining = Some(join_stamp);
        rt.add_seq = rt.add_seq.wrapping_add(1);
        s.batch_queued = false;
        s.username = row.username.clone();
        s.player_uuid = row.player_uuid.clone();
        s.pin_mode = row.pin_mode.clone();
        s.route_id = verified_route.as_ref().map(|v| v.route_id.clone());
        s.last_error.clear();
        rt.add_seq
    };

    if let Some(ent) = swarm_entity_for_account(&swarm, &account) {
        prestamp_dead_entity_worker(&swarm, ent, bot_id);
    }

    let mut opts = JoinOpts::default()
        .custom_server_addr(resolved_addr.server)
        .custom_socket_addr(resolved_addr.socket);
    if let Some(p) = verified_route.and_then(|v| v.azalea_proxy) {
        opts = opts.proxy(p);
    }

    let bot = swarm.add_with_opts(&account, State { worker: bot_id.to_string() }, &opts).await;
    let (still_wanted, should_halt_bot, replaced_prev) = {
        let dyn_map = c.dyn_bots.lock().unwrap();
        let mut ws = c.workers.lock().unwrap();
        // Always detach offline holders because `add_with_opts` overwrote ECS components on `bot.entity` (`B-R9-L5`).
        detach_offline_entity_holders(&mut ws, bot_id, bot.entity);
        let ok = dyn_map
            .get(bot_id)
            .is_some_and(|s| s.wanted && s.connect_gen == my_gen)
            && ws.get(bot_id).is_some_and(|rt| rt.joining == Some(join_stamp));
        let mut prev_to_halt: Option<azalea::Client> = None;
        let mut halt_this_bot = false;
        if let Some(rt) = ws.get_mut(bot_id) {
            if ok {
                // Azalea reuses the same ECS Entity per account UUID forever; unmark any prior halt
                // entry and clear `halting` for this intentional fresh connection.
                rt.unmark_halted_entity(bot.entity);
                rt.halting = false;
                if let Some(prev) = rt.bot.replace(bot.clone())
                    && prev.entity != bot.entity
                {
                    let already_halted = rt.halted_entities.contains(&prev.entity);
                    rt.mark_halted_entity(prev.entity);
                    if !already_halted {
                        prev_to_halt = Some(prev);
                    }
                }
            } else {
                // Never overwrite or halt a newer generation that already started or adopted this reused Entity.
                let owned_by_newer = rt.add_seq != my_seq || rt.bot.as_ref().is_some_and(|b| b.entity == bot.entity);
                if !owned_by_newer {
                    rt.mark_halted_entity(bot.entity);
                    halt_this_bot = true;
                }
                if rt.joining == Some(join_stamp) {
                    rt.joining = None;
                }
            }
        } else if !ok {
            halt_this_bot = true;
        }
        (ok, halt_this_bot, prev_to_halt)
    };
    if let Some(prev) = replaced_prev {
        halt_bot(&prev);
    }
    if !still_wanted {
        if should_halt_bot {
            halt_uncommitted_bot(&bot);
        }
        return Ok(());
    }
    emit_if_ready("state_changed", json!({"bot_joining": bot_id}));
    Ok(())
}

/// Reconnect an existing dynamic bot preserving its configured `proxy_mode` and route policy (fail-closed).
pub async fn reconnect_dyn_bot(bot_id: &str) -> Result<()> {
    let began = Instant::now();
    let my_gen = {
        let c = ctx();
        let mut dyn_map = c.dyn_bots.lock().unwrap();
        let spec = dyn_map.get_mut(bot_id).with_context(|| format!("unknown bot {bot_id}"))?;
        spec.wanted = true;
        spec.batch_queued = false;
        spec.connect_gen = spec.connect_gen.wrapping_add(1);
        let g = spec.connect_gen;
        let mut ws = c.workers.lock().unwrap();
        if let Some(rt) = ws.get_mut(bot_id) {
            rt.joining = Some(began);
        }
        g
    };
    let res = reconnect_dyn_bot_inner(bot_id, Some(began), Some(my_gen)).await;
    if res.is_err() {
        try_with_worker(bot_id, |rt| {
            if rt.joining == Some(began) {
                rt.joining = None;
            }
        });
    }
    res
}

/// Auto-reconnect entry point used by `fleet::connect_loop` (which already bumped `connect_gen`
/// and set `rt.joining = Some(began)` under `(dyn_bots, workers)`).
pub async fn reconnect_dyn_bot_from_loop(bot_id: &str, began: Instant, expected_gen: u64) -> Result<()> {
    reconnect_dyn_bot_inner(bot_id, Some(began), Some(expected_gen)).await
}

async fn reconnect_dyn_bot_inner(bot_id: &str, join_began: Option<Instant>, expected_gen: Option<u64>) -> Result<()> {
    let spec = ctx()
        .dyn_bots
        .lock()
        .unwrap()
        .get(bot_id)
        .cloned()
        .with_context(|| format!("unknown bot {bot_id}"))?;
    let effective_manual = spec.manual_route_id.as_deref().or(spec.route_id.as_deref());
    let mut used = HashSet::new();
    let mut cached_probe = None;
    connect_dyn_bot(
        bot_id,
        &spec.proxy_mode,
        effective_manual,
        &mut used,
        &mut cached_probe,
        join_began,
        expected_gen,
    )
    .await
}

pub async fn multi_start(params: &Value) -> Result<Value> {
    let c = ctx();
    let profile = match params.get("profile_id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        Some(pid) => Some(c.db.get_multi_profile(pid).with_context(|| format!("unknown profile {pid}"))?),
        None => None,
    };

    let server = params
        .get("server")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| profile.as_ref().map(|p| p.server.clone()).filter(|s| !s.is_empty()))
        .or_else(|| {
            let s = c.server.lock().unwrap().clone();
            if s.is_empty() { None } else { Some(s) }
        })
        .context("multi_start requires a server address")?;
    ensure!(ServerAddr::try_from(server.as_str()).is_ok(), "invalid server address {server:?}");

    let account_ids: Vec<String> = params
        .get("account_ids")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect())
        .filter(|v: &Vec<String>| !v.is_empty())
        .or_else(|| profile.as_ref().map(|p| p.account_ids.clone()))
        .unwrap_or_default();
    ensure!(!account_ids.is_empty(), "select at least one account to launch");

    let proxy_mode = params
        .get("proxy_mode")
        .and_then(Value::as_str)
        .or_else(|| profile.as_ref().map(|p| p.proxy_mode.as_str()))
        .unwrap_or("account_pin")
        .to_string();
    let manual_route_id = params
        .get("manual_route_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| profile.as_ref().and_then(|p| p.manual_route_id.clone()));
    let pacing_preset = params
        .get("pacing_preset")
        .and_then(Value::as_str)
        .or_else(|| profile.as_ref().map(|p| p.pacing_preset.as_str()))
        .unwrap_or("balanced");
    let custom_delay = params
        .get("connect_delay_ms")
        .and_then(Value::as_i64)
        .or_else(|| profile.as_ref().map(|p| p.connect_delay_ms))
        .unwrap_or(3000);
    let custom_max = params
        .get("max_concurrent")
        .and_then(Value::as_i64)
        .or_else(|| profile.as_ref().map(|p| p.max_concurrent))
        .unwrap_or(2);
    let auto_reconnect = params
        .get("auto_reconnect")
        .and_then(Value::as_bool)
        .or_else(|| profile.as_ref().map(|p| p.auto_reconnect))
        .unwrap_or(true);
    let pacing = PacingPolicy::resolve(pacing_preset, custom_delay, custom_max);

    let active_human = c.active_account.lock().unwrap().clone();
    let mut seen_uuids: HashSet<String> = HashSet::new();
    let mut queued = Vec::new();
    let mut queued_gens: Vec<(String, u64)> = Vec::new();
    let mut skipped = Vec::new();
    for acc_id in account_ids {
        let Some(row) = c.db.get_vault_account(&acc_id) else {
            skipped.push(json!({"account_id": acc_id, "reason": "account not found"}));
            continue;
        };
        if active_human.as_deref() == Some(row.id.as_str()) {
            skipped.push(json!({"account_id": row.id, "username": row.username, "reason": "active in-game"}));
            continue;
        }
        // Deduplicate colliding Minecraft UUIDs within the same batch using `expected_azalea_uuid`
        // so online accounts use their Mojang UUID rather than offline username hash (`B-R9-M1`).
        let norm_uuid = expected_azalea_uuid(&row.username, &row.player_uuid, &row.kind)
            .simple()
            .to_string();
        if !seen_uuids.insert(norm_uuid) {
            skipped.push(json!({"account_id": row.id, "username": row.username, "reason": "duplicate player UUID in batch"}));
            continue;
        }
        let bot_id = dyn_bot_id(&row.id, &row.username);
        let saved_balance = c.db.vault_account_balance(&row.id);
        let next_gen = {
            let mut dyn_map = c.dyn_bots.lock().unwrap();
            let mut ws = c.workers.lock().unwrap();
            let next_gen = dyn_map.get(&bot_id).map_or(1, |prev| prev.connect_gen.wrapping_add(1));
            let spec = DynBotSpec {
                bot_id: bot_id.clone(),
                account_id: row.id.clone(),
                username: row.username.clone(),
                player_uuid: row.player_uuid.clone(),
                kind: row.kind.clone(),
                server: server.clone(),
                proxy_mode: proxy_mode.clone(),
                manual_route_id: manual_route_id.clone(),
                route_id: row.route_id.clone(),
                pin_mode: row.pin_mode.clone(),
                profile_id: profile.as_ref().map(|p| p.id.clone()),
                auto_reconnect,
                wanted: true,
                batch_queued: true,
                connect_gen: next_gen,
                last_error: String::new(),
            };
            dyn_map.insert(bot_id.clone(), spec);
            let rt = ws
                .entry(bot_id.clone())
                .or_insert_with(|| WorkerRt::new(None, row.username.clone(), Mode::Active, false, saved_balance));
            // Clear any superseded pre-add `rt.joining` stamp so `max_concurrent` pacing isn't stalled (`B-R7-M2`).
            if rt.bot.is_none() {
                rt.joining = None;
            }
            next_gen
        };
        queued.push(bot_id.clone());
        queued_gens.push((bot_id, next_gen));
    }

    let batch_id = Uuid::new_v4().to_string();
    let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();
    c.multi_batches.lock().unwrap().insert(batch_id.clone(), (queued.clone(), cancel_tx));

    let bid_clone = batch_id.clone();
    tokio::task::spawn_local(async move {
        let mut used_routes = active_fleet_routes(None);
        let mut cached_probe: Option<Vec<Value>> = None;
        let mut recent_fails = 0usize;
        let mut processed = 0usize;
        'batch: for (idx, (bot_id, batch_gen)) in queued_gens.iter().enumerate() {
            if cancel_rx.try_recv().is_ok() {
                break 'batch;
            }
            if idx > 0 {
                let wait = pacing.effective_delay(recent_fails);
                tokio::select! {
                    _ = sleep(wait) => {}
                    _ = &mut cancel_rx => break 'batch,
                }
            }
            // Wait if max_concurrent joins are already in flight (up to 15s, still cancelable).
            for _ in 0..60 {
                let in_flight = ctx()
                    .workers
                    .lock()
                    .unwrap()
                    .values()
                    .filter(|rt| rt.joining.is_some())
                    .count();
                if in_flight < pacing.max_concurrent {
                    break;
                }
                tokio::select! {
                    _ = sleep(Duration::from_millis(250)) => {}
                    _ = &mut cancel_rx => break 'batch,
                }
            }
            processed = idx + 1;
            let still_ours = ctx()
                .dyn_bots
                .lock()
                .unwrap()
                .get(bot_id)
                .is_some_and(|s| s.wanted && s.connect_gen == *batch_gen);
            if !still_ours {
                continue 'batch;
            }
            if let Err(e) = connect_dyn_bot(
                bot_id,
                &proxy_mode,
                manual_route_id.as_deref(),
                &mut used_routes,
                &mut cached_probe,
                None,
                Some(*batch_gen),
            )
            .await
            {
                recent_fails += 1;
                let msg = format!("{e:#}");
                if let Some(s) = ctx().dyn_bots.lock().unwrap().get_mut(bot_id)
                    && s.connect_gen == *batch_gen
                {
                    s.last_error = msg.clone();
                    s.wanted = false;
                    s.batch_queued = false;
                }
                emit_if_ready("multi_batch", json!({"batch_id": bid_clone, "bot": bot_id, "ok": false, "error": msg}));
            } else {
                if let Some(s) = ctx().dyn_bots.lock().unwrap().get_mut(bot_id)
                    && s.connect_gen == *batch_gen
                {
                    s.batch_queued = false;
                }
                recent_fails = 0;
                emit_if_ready("multi_batch", json!({"batch_id": bid_clone, "bot": bot_id, "ok": true}));
            }
            emit_if_ready("state_changed", json!({"batch_id": bid_clone, "bot": bot_id}));
        }
        // Clear any remaining unlaunched queued bots on batch cancellation so they neither
        // stay stuck with `batch_queued = true` nor get unpaced auto-reconnected by `connect_loop`.
        if processed < queued_gens.len() {
            let mut dyn_map = ctx().dyn_bots.lock().unwrap();
            for (bot_id, batch_gen) in &queued_gens[processed..] {
                if let Some(s) = dyn_map.get_mut(bot_id)
                    && s.connect_gen == *batch_gen
                {
                    s.batch_queued = false;
                    s.wanted = false;
                    s.connect_gen = s.connect_gen.wrapping_add(1);
                }
            }
        }
        ctx().multi_batches.lock().unwrap().remove(&bid_clone);
        emit_if_ready("multi_batch", json!({"batch_id": bid_clone, "done": true}));
    });

    emit_if_ready("state_changed", json!({"multi_started": batch_id, "queued": queued.len()}));
    Ok(json!({
        "batch_id": batch_id,
        "server": server,
        "queued": queued,
        "skipped": skipped,
        "pacing": {
            "delay_ms": pacing.delay_ms,
            "max_concurrent": pacing.max_concurrent,
            "adaptive": pacing.adaptive,
        }
    }))
}

pub fn multi_stop(params: &Value) -> Value {
    let c = ctx();
    let only_ids: Option<HashSet<String>> = params
        .get("bot_ids")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect());

    // Cancel an active launch batch only when stopping all bots or when EVERY target in the batch
    // is in `only_ids` — individual stopped bots are skipped cleanly via `connect_gen` + `wanted=false`
    // without silently aborting unrelated sibling bots in the same batch (`B-R7-L2`).
    {
        let mut batches = c.multi_batches.lock().unwrap();
        let to_cancel: Vec<String> = batches
            .iter()
            .filter(|(_, (targets, _))| {
                only_ids
                    .as_ref()
                    .is_none_or(|set| targets.iter().all(|t| set.contains(t)))
            })
            .map(|(k, _)| k.clone())
            .collect();
        for key in to_cancel {
            if let Some((_, tx)) = batches.remove(&key) {
                let _ = tx.send(());
            }
        }
    }

    let mut stopped = Vec::new();
    let bot_ids: Vec<String> = c.dyn_bots.lock().unwrap().keys().cloned().collect();
    for id in bot_ids {
        if only_ids.as_ref().is_some_and(|set| !set.contains(&id)) {
            continue;
        }
        if let Some(spec) = c.dyn_bots.lock().unwrap().get_mut(&id) {
            spec.wanted = false;
            spec.batch_queued = false;
            spec.connect_gen = spec.connect_gen.wrapping_add(1);
        }
        stop_bot(&id, "stopped by user");
        clear_worker_ephemeral_state(&id);
        stopped.push(id);
    }
    emit_if_ready("state_changed", json!({"multi_stopped": stopped.len()}));
    json!({ "stopped": stopped })
}

pub fn multi_bot_disconnect(params: &Value) -> Result<Value> {
    let id = params.get("bot").and_then(Value::as_str).context("multi_bot_disconnect requires bot")?;
    let c = ctx();
    let is_dyn = {
        let mut dyn_map = c.dyn_bots.lock().unwrap();
        if let Some(spec) = dyn_map.get_mut(id) {
            spec.wanted = false;
            spec.batch_queued = false;
            spec.connect_gen = spec.connect_gen.wrapping_add(1);
            true
        } else {
            false
        }
    };
    if is_dyn {
        stop_bot(id, "disconnected by user");
        clear_worker_ephemeral_state(id);
        emit_if_ready("state_changed", json!({"bot_disconnected": id}));
        return Ok(json!({ "bot": id, "disconnected": true }));
    }
    if c.cfg.workers.iter().any(|w| w.id == id) {
        crate::fleet::set_worker_paused(id);
        emit_if_ready("state_changed", json!({"bot_disconnected": id}));
        return Ok(json!({ "bot": id, "disconnected": true }));
    }
    bail!("unknown bot {id}")
}

pub async fn multi_bot_reconnect(params: &Value) -> Result<Value> {
    let id = params.get("bot").and_then(Value::as_str).context("multi_bot_reconnect requires bot")?;
    let c = ctx();
    let is_dyn = c.dyn_bots.lock().unwrap().contains_key(id);
    if is_dyn {
        reconnect_dyn_bot(id).await?;
        return Ok(json!({ "bot": id, "reconnecting": true }));
    }
    if c.cfg.workers.iter().any(|w| w.id == id) {
        crate::fleet::set_worker_resumed(id);
        emit_if_ready("state_changed", json!({"bot_reconnecting": id}));
        return Ok(json!({ "bot": id, "reconnecting": true }));
    }
    bail!("unknown bot {id}")
}

pub async fn multi_broadcast(params: &Value) -> Result<Value> {
    let text = params.get("text").and_then(Value::as_str).map(str::trim).unwrap_or("");
    ensure!(!text.is_empty(), "multi_broadcast requires non-empty text");
    let stagger_ms = params.get("stagger_ms").and_then(Value::as_u64).unwrap_or(0).min(10_000);
    let broadcast_all = params.get("all").and_then(Value::as_bool).unwrap_or(false);
    let requested: Option<Vec<String>> = match params.get("bots").and_then(Value::as_array) {
        Some(a) => {
            let list: Vec<String> = a.iter().filter_map(Value::as_str).map(String::from).collect();
            if list.is_empty() && !broadcast_all {
                bail!("no bots selected (specify non-empty bots or set all=true)");
            }
            if list.is_empty() { None } else { Some(list) }
        }
        None => None,
    };

    let targets: Vec<(String, azalea::Client)> = {
        let ws = ctx().workers.lock().unwrap();
        match requested {
            Some(ids) => ids
                .into_iter()
                .filter_map(|id| ws.get(&id).and_then(|rt| rt.bot.clone().filter(|_| rt.connected)).map(|b| (id, b)))
                .collect(),
            None => ws
                .iter()
                .filter_map(|(id, rt)| rt.bot.clone().filter(|_| rt.connected).map(|b| (id.clone(), b)))
                .collect(),
        }
    };
    ensure!(!targets.is_empty(), "no online bots selected to send message");

    let mut sent = Vec::with_capacity(targets.len());
    let mut blocked = Vec::new();
    let is_cmd = text.starts_with('/');
    let pkt_kind = if is_cmd { "chat_command" } else { "chat" };
    for (idx, (id, bot)) in targets.into_iter().enumerate() {
        if crate::policy_ops::is_c2s_blocked_for_bot(&id, pkt_kind) {
            blocked.push(id);
            continue;
        }
        if idx > 0 && stagger_ms > 0 {
            sleep(Duration::from_millis(stagger_ms)).await;
        }
        if let Some(cmd) = text.strip_prefix('/') {
            bot.write_command_packet(cmd);
        } else {
            bot.write_chat_packet(text);
        }
        sent.push(id);
    }
    let safe_text = if let Some(cmd) = text.strip_prefix('/') {
        redact_sensitive_command(cmd)
    } else {
        text.to_string()
    };
    Ok(json!({ "sent": sent, "blocked": blocked, "count": sent.len(), "text": safe_text }))
}

pub fn multi_chat_history(params: &Value) -> Value {
    let limit = params.get("limit").and_then(Value::as_u64).unwrap_or(150) as usize;
    let bot = params.get("bot").and_then(Value::as_str);
    let q = params.get("q").and_then(Value::as_str);
    let entries = ctx().multi_chat.lock().unwrap().history(limit, bot, q);
    json!({ "entries": entries })
}

fn redact_ip_fields(v: &mut Value) {
    match v {
        Value::Object(map) => {
            for (k, val) in map.iter_mut() {
                if matches!(k.as_str(), "egress" | "pinned" | "expect" | "via")
                    && let Some(s) = val.as_str()
                    && !s.is_empty()
                    && s != "host"
                    && s != "direct"
                {
                    *val = Value::String("<redacted>".into());
                } else {
                    redact_ip_fields(val);
                }
            }
        }
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                redact_ip_fields(item);
            }
        }
        _ => {}
    }
}

pub fn multi_diagnostics(params: &Value) -> Value {
    let redact_ips = params.get("redact_ips").and_then(Value::as_bool).unwrap_or(true);
    let c = ctx();
    let roster = multi_roster();
    let gw = gateway_status();
    let routes = crate::account_ops::route_list();
    let profiles = profile_list();
    let incidents: Vec<Value> = c
        .db
        .open_incidents()
        .into_iter()
        .map(|(key, level, at, detail)| json!({"key": key, "level": level, "opened_at": at, "detail": detail}))
        .collect();
    let chat = c.multi_chat.lock().unwrap().history(40, None, None);
    let mut report = json!({
        "daemon_version": env!("CARGO_PKG_VERSION"),
        "mc_version": "26.3",
        "uptime_secs": uptime_secs(),
        "detached": c.detached.load(std::sync::atomic::Ordering::Relaxed),
        "unique_egress": c.cfg.unique_egress,
        "ips_redacted": redact_ips,
        "gateway": gw,
        "roster": roster,
        "routes": routes["routes"],
        "profiles": profiles["profiles"],
        "open_incidents": incidents,
        "recent_chat": chat,
    });
    if redact_ips {
        redact_ip_fields(&mut report);
    }
    let text = serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".into());
    json!({ "report": report, "text": text })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pacing_presets_and_adaptive_backoff_behave_as_expected() {
        let g = PacingPolicy::resolve("gentle", 0, 0);
        assert_eq!((g.delay_ms, g.max_concurrent, g.adaptive), (6000, 1, false));
        let b = PacingPolicy::resolve("balanced", 0, 0);
        assert_eq!((b.delay_ms, b.max_concurrent), (3000, 2));
        let f = PacingPolicy::resolve("fast", 0, 0);
        assert_eq!((f.delay_ms, f.max_concurrent), (1000, 4));
        let c = PacingPolicy::resolve("custom", 50, 99);
        assert_eq!((c.delay_ms, c.max_concurrent), (200, 16));
        let a = PacingPolicy::resolve("auto", 0, 0);
        assert_eq!(a.effective_delay(0), Duration::from_millis(2500));
        assert_eq!(a.effective_delay(1), Duration::from_millis(5000));
        assert_eq!(a.effective_delay(2), Duration::from_millis(10_000));
    }

    #[test]
    fn chat_buffer_deduplicates_across_bots_and_respects_filters() {
        let mut buf = MultiChatBuffer::default();
        let e1 = buf.push("bot-a", "Welcome to the server!", true);
        let e2 = buf.push("bot-b", "Welcome to the server!", true);
        assert_eq!(e1.seq, e2.seq);
        assert_eq!(e2.count, 2);
        assert_eq!(e2.bots, vec!["bot-a".to_string(), "bot-b".to_string()]);

        buf.push("bot-a", "Only bot-a saw this", false);
        assert_eq!(buf.history(50, None, None).len(), 2);
        assert_eq!(buf.history(50, Some("bot-b"), None).len(), 1);
        assert_eq!(buf.history(50, None, Some("only bot-a")).len(), 1);
    }

    #[test]
    fn strict_pin_account_refuses_direct_mode_fail_closed() {
        assert!(check_direct_allowed_for_account("strict_pin", "AltOne").is_err());
        assert!(check_direct_allowed_for_account("proxy", "AltOne").is_ok());
        assert!(check_direct_allowed_for_account("off", "AltOne").is_ok());
    }

    #[test]
    fn expected_azalea_uuid_distinguishes_online_and_offline() {
        let mojang = "069a79f4-44e9-4726-a5be-fca90e38aaf5";
        let ms_uuid = expected_azalea_uuid("Steve", mojang, "microsoft");
        let prism_renamed = expected_azalea_uuid("SteveRenamed", mojang, "prism");
        let cracked_uuid = expected_azalea_uuid("Steve", mojang, "cracked");
        assert_eq!(ms_uuid, Uuid::parse_str(mojang).unwrap());
        assert_eq!(ms_uuid, prism_renamed, "same Mojang UUID deduplicates across rename/provider");
        assert_ne!(ms_uuid, cracked_uuid, "online Mojang UUID must not collide with offline Steve");
    }
}
