//! Phase 7 Rust Headless Macro Engine:
//! Executes Tazzyronth `MultiAction` step programs directly against live Azalea 26.3 bots
//! with real chunks, blocks, entities (`LoadedBy`-isolated), containers, movement, waits,
//! variables, loops, conditionals, and `Join`/reconnect lifecycle management.

use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use azalea::{
    BlockPos, Client, Identifier, SprintDirection, StartSprintEvent, StartWalkEvent, Vec3, WalkDirection,
    core::direction::Direction,
    entity::{EntityKindComponent, Jumping, LoadedBy, LocalEntity, Position, inventory::Inventory, metadata::Health},
    interact::SwingArmEvent,
    local_player::Hunger,
    packet::game::SendGamePacketEvent,
    protocol::packets::game::{
        ServerboundPlayerAction, ServerboundUseItemOn,
        s_interact::InteractionHand,
        s_player_action::Action as PlayerAction,
        s_use_item_on::BlockHit,
    },
    registry::builtin::EntityKind,
};
use regex::RegexBuilder;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::sleep;
use uuid::Uuid;

use crate::{
    accounts::now_ms,
    fleet::{ctx, try_with_worker},
    gui_ops,
    ipc::emit_if_ready,
    multi_ops,
};

const MAX_MACRO_STEPS: usize = 512;
const MAX_JUMPS_PER_RUN: usize = 10_000;
const MAX_RECENT_RUNS: usize = 32;
const MAX_NESTING_DEPTH: usize = 16;
const MAX_VARS_PER_RUN: usize = 256;
const MAX_VAR_VALUE_BYTES: usize = 4096;
const PROGRESS_EMIT_MIN_MS: u64 = 100;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MacroStep {
    pub kind: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct BotRunProgress {
    pub worker: String,
    pub status: String,
    pub step_index: usize,
    pub total_steps: usize,
    pub error: Option<String>,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone)]
pub struct MacroRunEntry {
    pub run_id: String,
    pub started_at_ms: i64,
    pub finished_at_ms: Option<i64>,
    pub cancelled: Arc<AtomicBool>,
    pub bots: HashMap<String, BotRunProgress>,
}

#[derive(Default)]
pub struct MacroRuntime {
    pub runs: HashMap<String, MacroRunEntry>,
}

// ---- Math, Templates & Condition Helpers ----

/// Computes Minecraft `(yaw, pitch)` in degrees from eye position to target point.
pub fn look_angles_to(eye: Vec3, target: Vec3) -> (f32, f32) {
    let dx = target.x - eye.x;
    let dy = target.y - eye.y;
    let dz = target.z - eye.z;
    let horiz = (dx * dx + dz * dz).sqrt().max(1e-6);
    let yaw = ((-dx).atan2(dz).to_degrees()) as f32;
    let pitch = ((-dy).atan2(horiz).to_degrees()).clamp(-90.0, 90.0) as f32;
    (yaw, pitch)
}

/// Single-pass `{key}` variable interpolator (immune to recursive/exponential expansion and untrusted value re-expansion).
pub fn interpolate_vars(raw: &str, vars: &HashMap<String, String>) -> String {
    let mut out = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'{'
            && let Some(rel_end) = raw[i + 1..].find('}')
        {
            let key = &raw[i + 1..i + 1 + rel_end];
            if !key.is_empty() && !key.contains('{')
                && let Some(val) = vars.get(key)
            {
                out.push_str(val);
                i += rel_end + 2;
                continue;
            }
        }
        let ch = raw[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn clamp_var_value(s: String) -> String {
    if s.len() <= MAX_VAR_VALUE_BYTES {
        return s;
    }
    let mut end = MAX_VAR_VALUE_BYTES;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

pub fn eval_comparison(actual: &str, op: &str, target: &str) -> bool {
    let op = op.trim().to_ascii_lowercase();
    match op.as_str() {
        "contains" => return actual.to_ascii_lowercase().contains(&target.to_ascii_lowercase()),
        "not_contains" => return !actual.to_ascii_lowercase().contains(&target.to_ascii_lowercase()),
        _ => {}
    }
    if let (Ok(a), Ok(b)) = (actual.trim().parse::<f64>(), target.trim().parse::<f64>())
        && a.is_finite()
        && b.is_finite()
    {
        return match op.as_str() {
            "eq" | "==" | "=" => (a - b).abs() < 1e-6,
            "ne" | "!=" => (a - b).abs() >= 1e-6,
            "gt" | ">" => a > b,
            "ge" | ">=" => a >= b,
            "lt" | "<" => a < b,
            "le" | "<=" => a <= b,
            _ => false,
        };
    }
    match op.as_str() {
        "eq" | "==" | "=" => actual.eq_ignore_ascii_case(target),
        "ne" | "!=" => !actual.eq_ignore_ascii_case(target),
        _ => false,
    }
}

/// Resolve user-supplied target identifiers (worker ID, account ID, or username) into concrete worker/account pairs.
fn resolve_targets(targets: &[String]) -> Vec<(String, Option<String>)> {
    let c = ctx();
    let dyn_bots = c.dyn_bots.lock().unwrap();
    let ws = c.workers.lock().unwrap();
    let vault = c.db.list_vault_accounts();

    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();

    if targets.is_empty() {
        for (id, rt) in ws.iter() {
            if rt.connected && seen.insert(id.clone()) {
                let acc = dyn_bots.get(id).map(|d| d.account_id.clone());
                out.push((id.clone(), acc));
            }
        }
        return out;
    }

    for raw in targets {
        let key = raw.trim();
        if key.is_empty() {
            continue;
        }
        // 1. Direct match on worker ID
        if ws.contains_key(key) {
            if seen.insert(key.to_string()) {
                let acc = dyn_bots.get(key).map(|d| d.account_id.clone());
                out.push((key.to_string(), acc));
            }
            continue;
        }
        // 2. Match dynamic bot by account_id or username
        if let Some((bid, spec)) = dyn_bots.iter().find(|(_, s)| s.account_id == key || s.username.eq_ignore_ascii_case(key)) {
            if seen.insert(bid.clone()) {
                out.push((bid.clone(), Some(spec.account_id.clone())));
            }
            continue;
        }
        // 3. Match static worker by player username
        if let Some((wid, _)) = ws.iter().find(|(_, rt)| rt.player.eq_ignore_ascii_case(key)) {
            if seen.insert(wid.clone()) {
                out.push((wid.clone(), None));
            }
            continue;
        }
        // 4. Match vault account by id or username (may need connect_if_down)
        if let Some(acc) = vault.iter().find(|a| a.id == key || a.username.eq_ignore_ascii_case(key)) {
            let base = format!("m:{}", acc.username);
            let bot_id = if let Some(existing) = dyn_bots.values().find(|s| s.account_id == acc.id) {
                existing.bot_id.clone()
            } else if dyn_bots.get(&base).is_some_and(|other| other.account_id != acc.id) {
                let suffix: String = acc.id.chars().filter(|c| c.is_ascii_alphanumeric()).take(6).collect();
                if suffix.is_empty() { base } else { format!("{base}#{suffix}") }
            } else {
                base
            };
            if seen.insert(bot_id.clone()) {
                out.push((bot_id, Some(acc.id.clone())));
            }
        }
    }
    out
}

fn bot_builtin_vars(worker: &str, bot: &Client, vars: &mut HashMap<String, String>) {
    let (player, connected) = try_with_worker(worker, |rt| (rt.player.clone(), rt.connected)).unwrap_or_default();
    vars.insert("bot".into(), if player.is_empty() { worker.to_string() } else { player });
    vars.insert("worker".into(), worker.to_string());
    vars.insert("connected".into(), if connected { "true".into() } else { "false".into() });
    if let Ok(dim) = bot.world_name() {
        vars.insert("dim".into(), dim.0.to_string());
    }
    let gui_open = {
        let ecs = bot.ecs.read();
        if let Some(p) = ecs.get::<Position>(bot.entity) {
            vars.insert("x".into(), format!("{:.2}", p.x));
            vars.insert("y".into(), format!("{:.2}", p.y));
            vars.insert("z".into(), format!("{:.2}", p.z));
        }
        if let Some(h) = ecs.get::<Health>(bot.entity) {
            vars.insert("health".into(), format!("{:.1}", **h));
        }
        if let Some(f) = ecs.get::<Hunger>(bot.entity) {
            vars.insert("food".into(), f.food.to_string());
        }
        ecs.get::<Inventory>(bot.entity).is_some_and(|inv| inv.id != 0 && inv.container_menu.is_some())
    };
    // Drop ecs guard BEFORE acquiring ctx().gui_meta lock!
    vars.insert("gui_open".into(), gui_open.to_string());
    if gui_open
        && let Some(meta) = ctx().gui_meta.lock().unwrap().get(worker)
    {
        vars.insert("gui_title".into(), meta.title.clone());
        vars.insert("gui_type".into(), meta.menu_type.clone());
    } else {
        vars.insert("gui_title".into(), String::new());
        vars.insert("gui_type".into(), "player_inventory".into());
    }
}

fn reset_bot_motion(bot: &Client) {
    let mut ecs = bot.ecs.write();
    ecs.write_message(StartWalkEvent { entity: bot.entity, direction: WalkDirection::None });
    if let Some(mut j) = ecs.get_mut::<Jumping>(bot.entity) {
        j.0 = false;
    }
}

fn check_gui_result(res: &Value, worker: &str) -> Result<()> {
    if let Some(arr) = res.get("results").and_then(Value::as_array)
        && let Some(first) = arr.iter().find(|r| r.get("worker").and_then(Value::as_str) == Some(worker)).or_else(|| arr.first())
    {
        let ok = first.get("ok").and_then(Value::as_bool).unwrap_or(false);
        if !ok {
            let err = first.get("error").and_then(Value::as_str).unwrap_or("gui operation failed");
            bail!("{err}");
        }
    }
    Ok(())
}

fn ensure_bot_still_online(worker: &str) -> Result<()> {
    let connected = try_with_worker(worker, |rt| rt.connected).unwrap_or(false);
    ensure!(connected, "bot {worker} disconnected");
    Ok(())
}

fn eval_bot_metric(worker: &str, bot: &Client, metric: &str, vars: &HashMap<String, String>) -> String {
    let trimmed = metric.trim();
    if trimmed.contains('{') && trimmed.contains('}') {
        return interpolate_vars(trimmed, vars);
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "health" => {
            let ecs = bot.ecs.read();
            ecs.get::<Health>(bot.entity).map(|h| format!("{}", **h)).unwrap_or_else(|| "0".into())
        }
        "food" => {
            let ecs = bot.ecs.read();
            ecs.get::<Hunger>(bot.entity).map(|h| h.food.to_string()).unwrap_or_else(|| "0".into())
        }
        "gui_open" => {
            let ecs = bot.ecs.read();
            ecs.get::<Inventory>(bot.entity)
                .is_some_and(|i| i.id != 0 && i.container_menu.is_some())
                .to_string()
        }
        "gui_title" => {
            let gui_open = {
                let ecs = bot.ecs.read();
                ecs.get::<Inventory>(bot.entity)
                    .is_some_and(|i| i.id != 0 && i.container_menu.is_some())
            };
            if gui_open {
                ctx().gui_meta.lock().unwrap().get(worker).map(|m| m.title.clone()).unwrap_or_default()
            } else {
                String::new()
            }
        }
        "free_slots" => count_free_player_slots(bot).to_string(),
        "used_slots" => 36usize.saturating_sub(count_free_player_slots(bot)).to_string(),
        "pos_x" => bot.ecs.read().get::<Position>(bot.entity).map(|p| p.x.to_string()).unwrap_or_default(),
        "pos_y" => bot.ecs.read().get::<Position>(bot.entity).map(|p| p.y.to_string()).unwrap_or_default(),
        "pos_z" => bot.ecs.read().get::<Position>(bot.entity).map(|p| p.z.to_string()).unwrap_or_default(),
        lower => vars
            .get(trimmed)
            .or_else(|| vars.get(lower))
            .or_else(|| vars.iter().find(|(k, _)| k.eq_ignore_ascii_case(trimmed)).map(|(_, v)| v))
            .cloned()
            .unwrap_or_default(),
    }
}

fn count_free_player_slots(bot: &Client) -> usize {
    let ecs = bot.ecs.read();
    let Some(inv) = ecs.get::<Inventory>(bot.entity) else {
        return 0;
    };
    let active = inv.menu();
    let active_range = active.player_slots_range();
    // Azalea's `declare_menus!` appends 36 phantom empty `player` slots to `Menu::Lectern`
    // even though vanilla LecternMenu only sends slot 0 (`book`). Always fall back to
    // `inv.inventory_menu` when closed, empty range, or viewing a Lectern.
    let (menu, range) = if inv.id == 0
        || matches!(active, azalea_inventory::Menu::Lectern { .. })
        || active_range.is_empty()
    {
        (inv.inventory_menu.as_ref(), inv.inventory_menu.player_slots_range())
    } else {
        (active, active_range)
    };
    let slots = menu.slots();
    range.filter(|&i| slots.get(i).is_some_and(|s| s.is_empty())).count()
}

fn count_matching_items(bot: &Client, item_sub: &str, name_sub: &str) -> i64 {
    let ecs = bot.ecs.read();
    let Some(inv) = ecs.get::<Inventory>(bot.entity) else {
        return 0;
    };
    let slots = if inv.id != 0
        && let Some(ref cm) = inv.container_menu
    {
        if matches!(cm.as_ref(), azalea_inventory::Menu::Lectern { .. }) {
            // Azalea's Menu::Lectern has 36 phantom empty player slots; scan the book plus `inventory_menu`.
            let mut combined = cm.contents();
            combined.extend(inv.inventory_menu.slots());
            combined
        } else {
            cm.slots()
        }
    } else {
        inv.inventory_menu.slots()
    };
    let item_q = item_sub.trim().to_ascii_lowercase();
    let name_q = name_sub.trim().to_ascii_lowercase();
    let mut total = 0i64;
    for s in slots {
        let Some(d) = s.as_present() else { continue };
        let id: Identifier = d.kind.into();
        let id_str = id.to_string().to_ascii_lowercase();
        if !item_q.is_empty() && !id_str.contains(&item_q) {
            continue;
        }
        if !name_q.is_empty() {
            let n = d
                .get_component::<azalea::registry::item::components::CustomName>()
                .map(|c| c.name.to_string().to_ascii_lowercase())
                .unwrap_or_default();
            if !n.contains(&name_q) {
                continue;
            }
        }
        total += d.count as i64;
    }
    total
}

// ---- Core Step Execution Loop ----

async fn ensure_bot_connected(
    worker: &str,
    account_id: Option<&str>,
    server: Option<&str>,
    timeout_ms: u64,
    cancelled: &AtomicBool,
) -> Result<(String, Client)> {
    if let Some(bot) = try_with_worker(worker, |rt| rt.bot.clone().filter(|_| rt.connected)).flatten() {
        return Ok((worker.to_string(), bot));
    }
    let mut effective_worker = worker.to_string();
    if let Some(acc_id) = account_id {
        let mut req = json!({
            "account_ids": [acc_id],
            "proxy_mode": "account_pin",
            "pacing_preset": "fast",
            "auto_reconnect": true,
        });
        if let Some(srv) = server.filter(|s| !s.trim().is_empty()) {
            req["server"] = Value::String(srv.trim().to_string());
        }
        let started = multi_ops::multi_start(&req).await?;
        if let Some(queued_id) = started
            .get("queued")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_str)
        {
            effective_worker = queued_id.to_string();
        }
    } else {
        let _ = multi_ops::multi_bot_reconnect(&json!({"bot": worker})).await?;
    }
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.clamp(2_000, 120_000));
    while Instant::now() < deadline {
        if cancelled.load(Ordering::Relaxed) {
            bail!("macro cancelled while waiting for bot connection");
        }
        if let Some(bot) = try_with_worker(&effective_worker, |rt| rt.bot.clone().filter(|_| rt.connected)).flatten() {
            return Ok((effective_worker, bot));
        }
        sleep(Duration::from_millis(200)).await;
    }
    bail!("{effective_worker} did not finish joining within {} ms", timeout_ms)
}

struct ExecCtx<'a> {
    run_id: &'a str,
    worker: &'a str,
    account_id: Option<&'a str>,
    default_server: Option<&'a str>,
    all_steps: &'a [MacroStep],
    labels: &'a HashMap<String, usize>,
    vars: &'a mut HashMap<String, String>,
    jumps: &'a mut usize,
    ops_since_yield: &'a mut usize,
    last_emit: &'a mut Instant,
    cancelled: &'a AtomicBool,
}

impl<'a> ExecCtx<'a> {
    fn emit_progress(&mut self, status: &str, idx: usize, err: Option<String>, force: bool) -> BotRunProgress {
        let prog = BotRunProgress {
            worker: self.worker.to_string(),
            status: status.to_string(),
            step_index: idx,
            total_steps: self.all_steps.len(),
            error: err.clone(),
            updated_at_ms: now_ms(),
        };
        if let Some(entry) = ctx().macro_rt.lock().unwrap().runs.get_mut(self.run_id) {
            entry.bots.insert(self.worker.to_string(), prog.clone());
        }
        if force || self.last_emit.elapsed() >= Duration::from_millis(PROGRESS_EMIT_MIN_MS) {
            *self.last_emit = Instant::now();
            emit_if_ready(
                "macro_progress",
                json!({
                    "run_id": self.run_id,
                    "worker": self.worker,
                    "status": status,
                    "step_index": idx,
                    "total_steps": self.all_steps.len(),
                    "error": err,
                }),
            );
        }
        prog
    }
}

enum ControlFlow {
    Completed,
    JumpTo(usize),
}

fn execute_range<'a, 'b>(
    ec: &'b mut ExecCtx<'a>,
    bot: &'b mut Client,
    start_pc: usize,
    end_excl: usize,
    depth: usize,
    last_pc: &'b mut usize,
) -> Pin<Box<dyn Future<Output = Result<ControlFlow>> + 'b>> {
    Box::pin(async move {
        ensure!(depth <= MAX_NESTING_DEPTH, "macro nesting depth exceeded ({MAX_NESTING_DEPTH})");
        let mut pc = start_pc;
        'outer: while pc < end_excl && pc < ec.all_steps.len() {
            if ec.cancelled.load(Ordering::Relaxed) {
                bail!("cancelled");
            }
            *ec.ops_since_yield = ec.ops_since_yield.saturating_add(1);
            if *ec.ops_since_yield >= 16 {
                *ec.ops_since_yield = 0;
                tokio::task::yield_now().await;
            }
            if let Some(live) = try_with_worker(ec.worker, |rt| rt.bot.clone().filter(|_| rt.connected)).flatten() {
                *bot = live;
            }
            *last_pc = pc;
            bot_builtin_vars(ec.worker, bot, ec.vars);
            ec.emit_progress("running", pc, None, false);

            let step = &ec.all_steps[pc];
            let p = &step.params;
            match step.kind.as_str() {
                "label" | "noop" => {}
                "delay" => {
                    let ms = p.get("ms").and_then(Value::as_u64).unwrap_or(0).min(120_000);
                    sleep_cancelable(ms, ec.cancelled).await?;
                }
                "tick_sync" => {
                    let ticks = p.get("ticks").and_then(Value::as_u64).unwrap_or(1).clamp(1, 200);
                    sleep_cancelable(ticks * 50, ec.cancelled).await?;
                }
                "goto_label" | "jump_label" => {
                    let target = p.get("label").and_then(Value::as_str).unwrap_or("").trim().to_ascii_lowercase();
                    let dest = *ec.labels.get(&target).with_context(|| format!("unknown label {target:?}"))?;
                    *ec.jumps = ec.jumps.saturating_add(1);
                    ensure!(*ec.jumps <= MAX_JUMPS_PER_RUN, "macro exceeded jump limit ({MAX_JUMPS_PER_RUN})");
                    if dest >= start_pc && dest < end_excl {
                        pc = dest;
                        continue;
                    }
                    return Ok(ControlFlow::JumpTo(dest));
                }
                "repeat" => {
                    let step_count = p.get("step_count").and_then(Value::as_u64).unwrap_or(1).min(MAX_MACRO_STEPS as u64) as usize;
                    let repeat_count = p.get("repeat_count").and_then(Value::as_u64).unwrap_or(1).clamp(1, 1000);
                    let body_start = pc.saturating_add(1);
                    let body_end_excl = body_start.saturating_add(step_count).min(end_excl);
                    for _ in 0..repeat_count {
                        if ec.cancelled.load(Ordering::Relaxed) {
                            bail!("cancelled");
                        }
                        if body_start < body_end_excl {
                            match execute_range(ec, bot, body_start, body_end_excl, depth + 1, last_pc).await? {
                                ControlFlow::Completed => {}
                                ControlFlow::JumpTo(dest) => {
                                    if dest >= start_pc && dest < end_excl {
                                        pc = dest;
                                        continue 'outer;
                                    }
                                    return Ok(ControlFlow::JumpTo(dest));
                                }
                            }
                        }
                    }
                    pc = body_end_excl;
                    continue;
                }
                "if_cond" => {
                    let metric = p.get("metric").and_then(Value::as_str).unwrap_or("");
                    let op = p.get("op").and_then(Value::as_str).unwrap_or("eq");
                    let target = interpolate_vars(p.get("target").and_then(Value::as_str).unwrap_or(""), ec.vars);
                    let actual = eval_bot_metric(ec.worker, bot, metric, ec.vars);
                    let then_steps = p.get("then_steps").and_then(Value::as_u64).unwrap_or(1).min(MAX_MACRO_STEPS as u64) as usize;
                    let else_steps = p.get("else_steps").and_then(Value::as_u64).unwrap_or(0).min(MAX_MACRO_STEPS as u64) as usize;
                    let then_start = pc.saturating_add(1);
                    let then_end = then_start.saturating_add(then_steps).min(end_excl);
                    let else_end = then_end.saturating_add(else_steps).min(end_excl);
                    let cond_ok = eval_comparison(&actual, op, &target);
                    let (branch_start, branch_end) = if cond_ok { (then_start, then_end) } else { (then_end, else_end) };
                    if branch_start < branch_end {
                        match execute_range(ec, bot, branch_start, branch_end, depth + 1, last_pc).await? {
                            ControlFlow::Completed => {}
                            ControlFlow::JumpTo(dest) => {
                                if dest >= start_pc && dest < end_excl {
                                    pc = dest;
                                    continue;
                                }
                                return Ok(ControlFlow::JumpTo(dest));
                            }
                        }
                    }
                    pc = else_end;
                    continue;
                }
                "assert" => {
                    let metric = p.get("metric").and_then(Value::as_str).unwrap_or("");
                    let op = p.get("op").and_then(Value::as_str).unwrap_or("eq");
                    let target = interpolate_vars(p.get("target").and_then(Value::as_str).unwrap_or(""), ec.vars);
                    let actual = eval_bot_metric(ec.worker, bot, metric, ec.vars);
                    ensure!(
                        eval_comparison(&actual, op, &target),
                        "assert failed: {metric} ({actual:?}) {op} {target:?}"
                    );
                }
                _ => {
                    execute_atomic_step(ec.worker, bot, ec.account_id, ec.default_server, step, ec.vars, ec.cancelled).await?;
                }
            }
            pc = pc.saturating_add(1);
        }
        Ok(ControlFlow::Completed)
    })
}

#[allow(clippy::too_many_arguments)]
async fn run_steps_on_bot(
    run_id: &str,
    worker: &str,
    account_id: Option<String>,
    steps: Vec<MacroStep>,
    connect_if_down: bool,
    disconnect_after: bool,
    default_server: Option<String>,
    connect_timeout_ms: u64,
    cancelled: Arc<AtomicBool>,
) -> BotRunProgress {
    let total = steps.len();
    let emit_final = |w_key: &str, status: &str, idx: usize, err: Option<String>| {
        let prog = BotRunProgress {
            worker: w_key.to_string(),
            status: status.to_string(),
            step_index: idx,
            total_steps: total,
            error: err.clone(),
            updated_at_ms: now_ms(),
        };
        if let Some(entry) = ctx().macro_rt.lock().unwrap().runs.get_mut(run_id) {
            entry.bots.insert(w_key.to_string(), prog.clone());
        }
        emit_if_ready(
            "macro_progress",
            json!({
                "run_id": run_id,
                "worker": w_key,
                "status": status,
                "step_index": idx,
                "total_steps": total,
                "error": err,
            }),
        );
        prog
    };

    emit_final(worker, "starting", 0, None);
    let bot_res = if connect_if_down {
        ensure_bot_connected(worker, account_id.as_deref(), default_server.as_deref(), connect_timeout_ms, &cancelled).await
    } else {
        try_with_worker(worker, |rt| rt.bot.clone().filter(|_| rt.connected))
            .flatten()
            .map(|b| (worker.to_string(), b))
            .with_context(|| format!("{worker} is offline"))
    };
    let (effective_worker, mut bot) = match bot_res {
        Ok(pair) => pair,
        Err(e) => return emit_final(worker, "failed", 0, Some(format!("{e:#}"))),
    };

    // Index labels once for fast goto_label jumps.
    let mut labels: HashMap<String, usize> = HashMap::new();
    for (idx, st) in steps.iter().enumerate() {
        if st.kind == "label"
            && let Some(n) = st.params.get("name").and_then(Value::as_str)
            && !n.trim().is_empty()
        {
            labels.insert(n.trim().to_ascii_lowercase(), idx);
        }
    }

    let mut vars: HashMap<String, String> = HashMap::new();
    let mut jumps = 0usize;
    let mut ops_since_yield = 0usize;
    let mut last_emit = Instant::now() - Duration::from_secs(1);
    let mut last_pc = 0usize;

    let run_outcome: Result<()> = async {
        let mut ec = ExecCtx {
            run_id,
            worker: &effective_worker,
            account_id: account_id.as_deref(),
            default_server: default_server.as_deref(),
            all_steps: &steps,
            labels: &labels,
            vars: &mut vars,
            jumps: &mut jumps,
            ops_since_yield: &mut ops_since_yield,
            last_emit: &mut last_emit,
            cancelled: &cancelled,
        };
        let mut pc = 0usize;
        loop {
            match execute_range(&mut ec, &mut bot, pc, steps.len(), 0, &mut last_pc).await? {
                ControlFlow::Completed => break,
                ControlFlow::JumpTo(dest) => pc = dest,
            }
        }
        Ok(())
    }
    .await;

    // Always clear movement and jump latches on exit, error, or cancellation.
    reset_bot_motion(&bot);

    if disconnect_after {
        let _ = multi_ops::multi_bot_disconnect(&json!({"bot": effective_worker}));
    }

    match run_outcome {
        Ok(()) => emit_final(&effective_worker, "done", total, None),
        Err(e) if cancelled.load(Ordering::Relaxed) => emit_final(&effective_worker, "cancelled", last_pc, Some(format!("{e:#}"))),
        Err(e) => emit_final(&effective_worker, "failed", last_pc, Some(format!("{e:#}"))),
    }
}

async fn execute_atomic_step(
    worker: &str,
    bot: &mut Client,
    account_id: Option<&str>,
    default_server: Option<&str>,
    step: &MacroStep,
    vars: &mut HashMap<String, String>,
    cancelled: &AtomicBool,
) -> Result<()> {
    let p = &step.params;
    match step.kind.as_str() {
        "delay" => {
            let ms = p.get("ms").and_then(Value::as_u64).unwrap_or(0).min(120_000);
            sleep_cancelable(ms, cancelled).await?;
        }
        "tick_sync" => {
            let ticks = p.get("ticks").and_then(Value::as_u64).unwrap_or(1).clamp(1, 200);
            sleep_cancelable(ticks * 50, cancelled).await?;
        }
        "set_var" => {
            let k = p.get("name").and_then(Value::as_str).unwrap_or("").trim();
            let v = clamp_var_value(interpolate_vars(p.get("value").and_then(Value::as_str).unwrap_or(""), vars));
            if !k.is_empty() && (vars.contains_key(k) || vars.len() < MAX_VARS_PER_RUN) {
                vars.insert(k.to_string(), v);
            }
        }
        "chat" => {
            ensure!(!crate::policy_ops::is_c2s_blocked_for_bot(worker, "chat"), "chat blocked by packet policy on {worker}");
            let msg = interpolate_vars(p.get("message").and_then(Value::as_str).unwrap_or(""), vars);
            let trimmed = msg.trim();
            if !trimmed.is_empty() {
                // Always send as chat packet so interpolated untrusted text cannot inject commands.
                bot.write_chat_packet(trimmed);
            }
        }
        "command" => {
            ensure!(
                !crate::policy_ops::is_c2s_blocked_for_bot(worker, "chat_command"),
                "chat_command blocked by packet policy on {worker}"
            );
            let raw = interpolate_vars(p.get("command").and_then(Value::as_str).unwrap_or(""), vars);
            let trimmed = raw.trim().trim_start_matches('/').trim();
            if !trimmed.is_empty() {
                bot.write_command_packet(trimmed);
            }
        }
        "pay" => {
            ensure!(
                !crate::policy_ops::is_c2s_blocked_for_bot(worker, "chat_command"),
                "chat_command blocked by packet policy on {worker}"
            );
            let player = interpolate_vars(p.get("player").and_then(Value::as_str).unwrap_or(""), vars);
            let amount = interpolate_vars(p.get("amount").and_then(Value::as_str).unwrap_or(""), vars);
            let pl = player.trim();
            let am = amount.trim();
            ensure!(
                !pl.is_empty()
                    && !am.is_empty()
                    && !pl.chars().any(|c| c.is_whitespace() || c.is_control())
                    && !am.chars().any(|c| c.is_whitespace() || c.is_control()),
                "pay requires single-token player and amount without whitespace/control characters"
            );
            bot.write_command_packet(&format!("pay {pl} {am}"));
        }
        "select_slot" => {
            ensure!(
                !crate::policy_ops::is_c2s_blocked_for_bot(worker, "set_carried_item"),
                "set_carried_item blocked by packet policy on {worker}"
            );
            let slot = p.get("slot").and_then(Value::as_u64).unwrap_or(0).min(8) as u8;
            crate::fleet::safe_set_selected_hotbar_slot(bot, slot)?;
        }
        "click" => {
            let mut req = p.clone();
            if req.get("action").is_none()
                && let Some(btn) = req.get("button").cloned()
            {
                req["action"] = btn;
            }
            req["bots"] = json!([worker]);
            let res = gui_ops::gui_click(&req)?;
            check_gui_result(&res, worker)?;
        }
        "swap_slots" => {
            let from_slot = p.get("from_slot").and_then(Value::as_i64).context("swap_slots requires from_slot")?;
            let to_slot = p.get("to_slot").and_then(Value::as_i64).context("swap_slots requires to_slot")?;
            if from_slot == to_slot {
                return Ok(());
            }
            let r1 = gui_ops::gui_click(&json!({"bots": [worker], "action": "left", "slot": from_slot}))?;
            check_gui_result(&r1, worker)?;
            let r2 = gui_ops::gui_click(&json!({"bots": [worker], "action": "left", "slot": to_slot}))?;
            check_gui_result(&r2, worker)?;
            let r3 = gui_ops::gui_click(&json!({"bots": [worker], "action": "left", "slot": from_slot}))?;
            check_gui_result(&r3, worker)?;
        }
        "close_gui" => {
            let without_packet = p.get("without_packet").and_then(Value::as_bool).unwrap_or(false);
            let res = gui_ops::gui_close(&json!({"bots": [worker], "without_packet": without_packet}))?;
            check_gui_result(&res, worker)?;
        }
        "trade" => {
            let offer = p.get("index").or_else(|| p.get("offer_index")).and_then(Value::as_u64).unwrap_or(0);
            let res = gui_ops::gui_trade(&json!({"bots": [worker], "index": offer}))?;
            check_gui_result(&res, worker)?;
        }
        "rename_item" => {
            let raw = p.get("name").or_else(|| p.get("text")).and_then(Value::as_str).unwrap_or("");
            let text = interpolate_vars(raw, vars);
            let res = gui_ops::gui_rename(&json!({"bots": [worker], "name": text}))?;
            check_gui_result(&res, worker)?;
        }
        "set_beacon" => {
            let mut req = p.clone();
            req["bots"] = json!([worker]);
            let res = gui_ops::gui_beacon(&req)?;
            check_gui_result(&res, worker)?;
        }
        "use_item" => {
            ensure!(
                !crate::policy_ops::is_c2s_blocked_for_bot(worker, "use_item"),
                "use_item blocked by packet policy on {worker}"
            );
            let count = p.get("count").and_then(Value::as_u64).unwrap_or(1).clamp(1, 32);
            for _ in 0..count {
                bot.start_use_item();
                if count > 1 {
                    sleep_cancelable(100, cancelled).await?;
                }
            }
        }
        "swing" => {
            ensure!(
                !crate::policy_ops::is_c2s_blocked_for_bot(worker, "swing"),
                "swing blocked by packet policy on {worker}"
            );
            let mut ecs = bot.ecs.write();
            ecs.trigger(SwingArmEvent { entity: bot.entity });
        }
        "drop" | "swap_offhand" => {
            ensure!(
                !crate::policy_ops::is_c2s_blocked_for_bot(worker, "player_action"),
                "player_action blocked by packet policy on {worker}"
            );
            let action = if step.kind == "swap_offhand" {
                PlayerAction::SwapItemWithOffhand
            } else if p.get("all").and_then(Value::as_bool).unwrap_or(false) {
                PlayerAction::DropAllItems
            } else {
                PlayerAction::DropItem
            };
            let mut ecs = bot.ecs.write();
            ecs.trigger(SendGamePacketEvent::new(
                bot.entity,
                ServerboundPlayerAction { action, pos: BlockPos::new(0, 0, 0), direction: Direction::Down, seq: 0 },
            ));
        }
        "rotate" => {
            let yaw = p.get("yaw").and_then(Value::as_f64).unwrap_or(0.0) as f32;
            let pitch = p.get("pitch").and_then(Value::as_f64).unwrap_or(0.0) as f32;
            ensure!(yaw.is_finite() && pitch.is_finite(), "rotate requires finite yaw and pitch");
            let _ = bot.set_direction(yaw, pitch.clamp(-90.0, 90.0));
        }
        "look_at_block" => {
            let x = p.get("x").and_then(Value::as_f64).unwrap_or(0.0) + 0.5;
            let y = p.get("y").and_then(Value::as_f64).unwrap_or(0.0) + 0.5;
            let z = p.get("z").and_then(Value::as_f64).unwrap_or(0.0) + 0.5;
            if let Ok(me) = bot.position() {
                let eye = Vec3::new(me.x, me.y + 1.62, me.z);
                let (yaw, pitch) = look_angles_to(eye, Vec3::new(x, y, z));
                let _ = bot.set_direction(yaw, pitch);
            }
        }
        "sneak" => {
            let on = p.get("enabled").and_then(Value::as_bool).unwrap_or(true);
            try_with_worker(worker, |rt| rt.sneak = on);
        }
        "sprint" => {
            let on = p.get("enabled").and_then(Value::as_bool).unwrap_or(true);
            let mut ecs = bot.ecs.write();
            if on {
                ecs.write_message(StartSprintEvent { entity: bot.entity, direction: SprintDirection::Forward });
            } else {
                ecs.write_message(StartWalkEvent { entity: bot.entity, direction: WalkDirection::None });
            }
        }
        "jump" => {
            let ms = p.get("duration_ms").and_then(Value::as_u64).unwrap_or(150).clamp(50, 5_000);
            {
                let mut ecs = bot.ecs.write();
                if let Some(mut j) = ecs.get_mut::<Jumping>(bot.entity) {
                    j.0 = true;
                }
            }
            let wait_res = sleep_cancelable(ms, cancelled).await;
            {
                let mut ecs = bot.ecs.write();
                if let Some(mut j) = ecs.get_mut::<Jumping>(bot.entity) {
                    j.0 = false;
                }
            }
            wait_res?;
        }
        "move" => {
            let dir = match p.get("direction").and_then(Value::as_str).unwrap_or("forward").to_ascii_lowercase().as_str() {
                "backward" | "back" => WalkDirection::Backward,
                "left" => WalkDirection::Left,
                "right" => WalkDirection::Right,
                "stop" | "none" => WalkDirection::None,
                _ => WalkDirection::Forward,
            };
            let duration_ms = p.get("duration_ms").and_then(Value::as_u64).unwrap_or(500).min(30_000);
            let sprint = p.get("sprint").and_then(Value::as_bool).unwrap_or(false);
            {
                let mut ecs = bot.ecs.write();
                if sprint && dir == WalkDirection::Forward {
                    ecs.write_message(StartSprintEvent { entity: bot.entity, direction: SprintDirection::Forward });
                } else {
                    ecs.write_message(StartWalkEvent { entity: bot.entity, direction: dir });
                }
            }
            if duration_ms > 0 && dir != WalkDirection::None {
                let res = sleep_cancelable(duration_ms, cancelled).await;
                let mut ecs = bot.ecs.write();
                ecs.write_message(StartWalkEvent { entity: bot.entity, direction: WalkDirection::None });
                res?;
            }
        }
        "go_to" => {
            let tx = p.get("x").and_then(Value::as_f64).context("go_to requires x")?;
            let ty = p.get("y").and_then(Value::as_f64).unwrap_or(64.0);
            let tz = p.get("z").and_then(Value::as_f64).context("go_to requires z")?;
            let radius = p.get("radius").and_then(Value::as_f64).unwrap_or(1.5).clamp(0.4, 32.0);
            let timeout_ms = p.get("timeout_ms").and_then(Value::as_u64).unwrap_or(15_000).clamp(500, 120_000);
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            let mut arrived = false;
            while Instant::now() < deadline {
                if cancelled.load(Ordering::Relaxed) {
                    let mut ecs = bot.ecs.write();
                    ecs.write_message(StartWalkEvent { entity: bot.entity, direction: WalkDirection::None });
                    bail!("cancelled");
                }
                let Ok(me) = bot.position() else { break };
                let dist = ((me.x - tx).powi(2) + (me.z - tz).powi(2)).sqrt();
                if dist <= radius {
                    arrived = true;
                    break;
                }
                let (yaw, _) = look_angles_to(Vec3::new(me.x, me.y + 1.62, me.z), Vec3::new(tx, ty, tz));
                let _ = bot.set_direction(yaw, 0.0);
                {
                    let mut ecs = bot.ecs.write();
                    ecs.write_message(StartWalkEvent { entity: bot.entity, direction: WalkDirection::Forward });
                }
                sleep(Duration::from_millis(100)).await;
            }
            {
                let mut ecs = bot.ecs.write();
                ecs.write_message(StartWalkEvent { entity: bot.entity, direction: WalkDirection::None });
            }
            ensure!(arrived, "go_to ({tx:.1}, {ty:.1}, {tz:.1}) timed out");
        }
        "open_container" => {
            ensure!(
                !crate::policy_ops::is_c2s_blocked_for_bot(worker, "use_item_on"),
                "use_item_on blocked by packet policy on {worker}"
            );
            let bx = p.get("x").and_then(Value::as_i64).context("open_container requires x")? as i32;
            let by = p.get("y").and_then(Value::as_i64).context("open_container requires y")? as i32;
            let bz = p.get("z").and_then(Value::as_i64).context("open_container requires z")? as i32;
            let target = Vec3::new(bx as f64 + 0.5, by as f64 + 0.5, bz as f64 + 0.5);
            if let Ok(me) = bot.position() {
                let (yaw, pitch) = look_angles_to(Vec3::new(me.x, me.y + 1.62, me.z), target);
                let _ = bot.set_direction(yaw, pitch);
            }
            let hit = BlockHit {
                block_pos: BlockPos::new(bx, by, bz),
                direction: Direction::Up,
                location: target,
                inside: false,
                world_border: false,
            };
            let mut ecs = bot.ecs.write();
            ecs.trigger(SendGamePacketEvent::new(
                bot.entity,
                ServerboundUseItemOn { hand: InteractionHand::MainHand, block_hit: hit, seq: 0 },
            ));
        }
        "wait_chat" => {
            let pattern = interpolate_vars(p.get("pattern").and_then(Value::as_str).unwrap_or(""), vars);
            ensure!(!pattern.trim().is_empty(), "wait_chat requires non-empty pattern");
            let is_regex = p.get("regex").and_then(Value::as_bool).unwrap_or(false);
            let timeout_ms = p.get("timeout_ms").and_then(Value::as_u64).unwrap_or(10_000).clamp(200, 120_000);
            let start_seen = try_with_worker(worker, |rt| rt.chat_seen).unwrap_or(0);
            let re = if is_regex {
                Some(RegexBuilder::new(&pattern).size_limit(64 * 1024).case_insensitive(true).build()?)
            } else {
                None
            };
            let pat_lower = pattern.to_ascii_lowercase();
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            while Instant::now() < deadline {
                if cancelled.load(Ordering::Relaxed) {
                    bail!("cancelled");
                }
                ensure_bot_still_online(worker)?;
                let matched = try_with_worker(worker, |rt| {
                    if rt.chat_seen <= start_seen {
                        return false;
                    }
                    let delta = (rt.chat_seen - start_seen) as usize;
                    rt.chat.iter().rev().take(delta).any(|line| {
                        if let Some(ref rx) = re {
                            rx.is_match(line)
                        } else {
                            line.to_ascii_lowercase().contains(&pat_lower)
                        }
                    })
                })
                .unwrap_or(false);
                if matched {
                    return Ok(());
                }
                sleep(Duration::from_millis(100)).await;
            }
            bail!("wait_chat {pattern:?} timed out after {timeout_ms} ms");
        }
        "wait_gui" => {
            let want_open = p.get("open").and_then(Value::as_bool).unwrap_or(true);
            let title_sub = interpolate_vars(p.get("title_contains").and_then(Value::as_str).unwrap_or(""), vars).to_ascii_lowercase();
            let timeout_ms = p.get("timeout_ms").and_then(Value::as_u64).unwrap_or(10_000).clamp(200, 120_000);
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            while Instant::now() < deadline {
                if cancelled.load(Ordering::Relaxed) {
                    bail!("cancelled");
                }
                ensure_bot_still_online(worker)?;
                let is_open = {
                    let ecs = bot.ecs.read();
                    ecs.get::<Inventory>(bot.entity).is_some_and(|i| i.id != 0 && i.container_menu.is_some())
                };
                if is_open == want_open {
                    if !want_open || title_sub.is_empty() {
                        return Ok(());
                    }
                    let title = ctx().gui_meta.lock().unwrap().get(worker).map(|m| m.title.to_ascii_lowercase()).unwrap_or_default();
                    if title.contains(&title_sub) {
                        return Ok(());
                    }
                }
                sleep(Duration::from_millis(100)).await;
            }
            bail!("wait_gui timed out after {timeout_ms} ms");
        }
        "wait_item" => {
            let item = p.get("item").and_then(Value::as_str).unwrap_or("");
            let name = p.get("name_contains").and_then(Value::as_str).unwrap_or("");
            let min_count = p.get("min_count").and_then(Value::as_i64).unwrap_or(1).max(1);
            let timeout_ms = p.get("timeout_ms").and_then(Value::as_u64).unwrap_or(10_000).clamp(200, 120_000);
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            while Instant::now() < deadline {
                if cancelled.load(Ordering::Relaxed) {
                    bail!("cancelled");
                }
                ensure_bot_still_online(worker)?;
                if count_matching_items(bot, item, name) >= min_count {
                    return Ok(());
                }
                sleep(Duration::from_millis(150)).await;
            }
            bail!("wait_item {item:?} x{min_count} timed out");
        }
        "wait_health" => {
            let op = p.get("op").and_then(Value::as_str).unwrap_or("le");
            let target = p.get("value").and_then(Value::as_f64).unwrap_or(10.0).to_string();
            let timeout_ms = p.get("timeout_ms").and_then(Value::as_u64).unwrap_or(10_000).clamp(200, 120_000);
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            while Instant::now() < deadline {
                if cancelled.load(Ordering::Relaxed) {
                    bail!("cancelled");
                }
                ensure_bot_still_online(worker)?;
                let hp = eval_bot_metric(worker, bot, "health", vars);
                if eval_comparison(&hp, op, &target) {
                    return Ok(());
                }
                sleep(Duration::from_millis(150)).await;
            }
            bail!("wait_health timed out");
        }
        "wait_entity" => {
            let kind_str = p.get("entity_type").and_then(Value::as_str).unwrap_or("player");
            let max_dist = p.get("max_distance").and_then(Value::as_f64).unwrap_or(32.0);
            let timeout_ms = p.get("timeout_ms").and_then(Value::as_u64).unwrap_or(10_000).clamp(200, 120_000);
            let want_kind = EntityKind::try_from(Identifier::new(kind_str)).map_err(|_| anyhow!("unknown entity {kind_str:?}"))?;
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            while Instant::now() < deadline {
                if cancelled.load(Ordering::Relaxed) {
                    bail!("cancelled");
                }
                ensure_bot_still_online(worker)?;
                if let (Ok(me), Ok(list)) = (
                    bot.position(),
                    bot.nearest_entities_by::<&EntityKindComponent, azalea::ecs::prelude::Without<LocalEntity>>(|k: &EntityKindComponent| k.0 == want_kind),
                ) {
                    let found = list.into_iter().any(|e| {
                        e.component::<LoadedBy>().is_ok_and(|by| by.contains(&bot.entity))
                            && e.position().ok().is_some_and(|ep| {
                                ((ep.x - me.x).powi(2) + (ep.y - me.y).powi(2) + (ep.z - me.z).powi(2)).sqrt() <= max_dist
                            })
                    });
                    if found {
                        return Ok(());
                    }
                }
                sleep(Duration::from_millis(200)).await;
            }
            bail!("wait_entity {kind_str:?} timed out");
        }
        "wait_pos" => {
            let tx = p.get("x").and_then(Value::as_f64).unwrap_or(0.0);
            let ty = p.get("y").and_then(Value::as_f64).unwrap_or(64.0);
            let tz = p.get("z").and_then(Value::as_f64).unwrap_or(0.0);
            let radius = p.get("radius").and_then(Value::as_f64).unwrap_or(2.0).max(0.2);
            let timeout_ms = p.get("timeout_ms").and_then(Value::as_u64).unwrap_or(15_000).clamp(200, 120_000);
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            while Instant::now() < deadline {
                if cancelled.load(Ordering::Relaxed) {
                    bail!("cancelled");
                }
                ensure_bot_still_online(worker)?;
                if let Ok(me) = bot.position() {
                    let d = ((me.x - tx).powi(2) + (me.y - ty).powi(2) + (me.z - tz).powi(2)).sqrt();
                    if d <= radius {
                        return Ok(());
                    }
                }
                sleep(Duration::from_millis(150)).await;
            }
            bail!("wait_pos timed out");
        }
        "wait_free_slots" => {
            let target = p
                .get("count")
                .or_else(|| p.get("min_slots"))
                .and_then(Value::as_u64)
                .unwrap_or(1) as usize;
            let mode = p.get("mode").and_then(Value::as_str).unwrap_or("free_slots");
            let op = p.get("op").and_then(Value::as_str).unwrap_or("ge");
            let timeout_ms = p.get("timeout_ms").and_then(Value::as_u64).unwrap_or(10_000).clamp(200, 120_000);
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            while Instant::now() < deadline {
                if cancelled.load(Ordering::Relaxed) {
                    bail!("cancelled");
                }
                ensure_bot_still_online(worker)?;
                let free = count_free_player_slots(bot);
                let val = if mode == "used_slots" { 36usize.saturating_sub(free) } else { free };
                let matched = match op {
                    "lt" => val < target,
                    "le" => val <= target,
                    "eq" => val == target,
                    "gt" => val > target,
                    _ => val >= target,
                };
                if matched {
                    return Ok(());
                }
                sleep(Duration::from_millis(150)).await;
            }
            bail!("wait_free_slots ({mode} {op} {target}) timed out");
        }
        "join" => {
            let srv = p.get("server").and_then(Value::as_str).filter(|s| !s.trim().is_empty()).or(default_server);
            let timeout_ms = p.get("timeout_ms").and_then(Value::as_u64).unwrap_or(30_000);
            let (_, new_bot) = ensure_bot_connected(worker, account_id, srv, timeout_ms, cancelled).await?;
            *bot = new_bot;
        }
        "disconnect" => {
            let _ = multi_ops::multi_bot_disconnect(&json!({"bot": worker}));
        }
        other => bail!("unsupported headless macro step {other:?}"),
    }
    Ok(())
}

async fn sleep_cancelable(ms: u64, cancelled: &AtomicBool) -> Result<()> {
    let deadline = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < deadline {
        if cancelled.load(Ordering::Relaxed) {
            bail!("cancelled");
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        sleep(rem.min(Duration::from_millis(100))).await;
    }
    Ok(())
}

// ---- IPC RPC Entrypoints ----

pub async fn macro_run(params: &Value) -> Result<Value> {
    let steps_val = params.get("steps").and_then(Value::as_array).context("macro_run requires steps array")?;
    ensure!(!steps_val.is_empty() && steps_val.len() <= MAX_MACRO_STEPS, "steps must be 1..={MAX_MACRO_STEPS}");
    let steps: Vec<MacroStep> = serde_json::from_value(Value::Array(steps_val.clone())).context("invalid steps payload")?;

    let raw_targets: Vec<String> = params
        .get("workers")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect())
        .unwrap_or_default();
    let resolved = resolve_targets(&raw_targets);
    ensure!(!resolved.is_empty(), "no matching bots or vault accounts found for macro_run");

    let connect_if_down = params.get("connect_if_down").and_then(Value::as_bool).unwrap_or(true);
    let disconnect_after = params.get("disconnect_after").and_then(Value::as_bool).unwrap_or(false);
    let server = params.get("server").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(String::from);
    let stagger_ms = params.get("stagger_ms").and_then(Value::as_u64).unwrap_or(0).min(10_000);
    let wait_mode = params.get("wait_mode").and_then(Value::as_str).unwrap_or("until_ready").to_ascii_lowercase();
    let wait_ms = params.get("wait_ms").and_then(Value::as_u64).unwrap_or(30_000).clamp(0, 300_000);

    let run_id = params
        .get("run_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let cancelled = Arc::new(AtomicBool::new(false));
    {
        let mut rt = ctx().macro_rt.lock().unwrap();
        if let Some(existing) = rt.runs.get(&run_id)
            && existing.finished_at_ms.is_none()
        {
            bail!("macro run {run_id:?} is already active");
        }
        // Only evict finished runs; never evict an active run whose cancellation handle is still needed.
        while rt.runs.len() >= MAX_RECENT_RUNS {
            let Some(oldest_finished) = rt
                .runs
                .iter()
                .filter(|(_, r)| r.finished_at_ms.is_some())
                .min_by_key(|(_, r)| r.started_at_ms)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            rt.runs.remove(&oldest_finished);
        }
        let mut bots_map = HashMap::new();
        for (w, _) in &resolved {
            bots_map.insert(
                w.clone(),
                BotRunProgress {
                    worker: w.clone(),
                    status: "queued".into(),
                    step_index: 0,
                    total_steps: steps.len(),
                    error: None,
                    updated_at_ms: now_ms(),
                },
            );
        }
        rt.runs.insert(
            run_id.clone(),
            MacroRunEntry { run_id: run_id.clone(), started_at_ms: now_ms(), finished_at_ms: None, cancelled: cancelled.clone(), bots: bots_map },
        );
    }

    let mut handles = Vec::with_capacity(resolved.len());
    for (idx, (worker, acc_id)) in resolved.into_iter().enumerate() {
        let rid = run_id.clone();
        let st = steps.clone();
        let srv = server.clone();
        let canc = cancelled.clone();
        let delay = stagger_ms.saturating_mul(idx as u64);
        let h = tokio::task::spawn_local(async move {
            if delay > 0 && sleep_cancelable(delay, &canc).await.is_err() {
                let prog = BotRunProgress {
                    worker: worker.clone(),
                    status: "cancelled".into(),
                    step_index: 0,
                    total_steps: st.len(),
                    error: Some("cancelled".into()),
                    updated_at_ms: now_ms(),
                };
                if let Some(entry) = ctx().macro_rt.lock().unwrap().runs.get_mut(&rid) {
                    entry.bots.insert(worker, prog.clone());
                }
                return prog;
            }
            run_steps_on_bot(&rid, &worker, acc_id, st, connect_if_down, disconnect_after, srv, wait_ms.max(15_000), canc).await
        });
        handles.push(h);
    }

    let rid_fin = run_id.clone();
    let finisher = tokio::task::spawn_local(async move {
        let mut results = Vec::new();
        for h in handles {
            if let Ok(prog) = h.await {
                results.push(prog);
            }
        }
        if let Some(entry) = ctx().macro_rt.lock().unwrap().runs.get_mut(&rid_fin) {
            entry.finished_at_ms = Some(now_ms());
        }
        emit_if_ready("macro_progress", json!({"run_id": rid_fin, "status": "completed", "results": results}));
        results
    });

    match wait_mode.as_str() {
        "no_wait" => Ok(json!({ "run_id": run_id, "wait_mode": "no_wait", "started": true })),
        "fixed_delay" => {
            if wait_ms > 0 {
                let _ = sleep_cancelable(wait_ms, &cancelled).await;
            }
            Ok(macro_status(&json!({"run_id": run_id})))
        }
        _ => {
            // "until_ready": honor caller's wait_ms (minimum 1s).
            let cap = Duration::from_millis(wait_ms.max(1_000));
            match tokio::time::timeout(cap, finisher).await {
                Ok(Ok(results)) => Ok(json!({ "run_id": run_id, "wait_mode": "until_ready", "completed": true, "results": results })),
                _ => Ok(macro_status(&json!({"run_id": run_id}))),
            }
        }
    }
}

pub fn macro_cancel(params: &Value) -> Value {
    let run_id = params.get("run_id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let mut cancelled_ids = Vec::new();
    let rt = ctx().macro_rt.lock().unwrap();
    for (id, entry) in &rt.runs {
        if entry.finished_at_ms.is_none() && (run_id.is_none() || run_id == Some(id.as_str())) {
            entry.cancelled.store(true, Ordering::Relaxed);
            cancelled_ids.push(id.clone());
        }
    }
    json!({ "cancelled": cancelled_ids })
}

pub fn macro_status(params: &Value) -> Value {
    let filter_id = params.get("run_id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let rt = ctx().macro_rt.lock().unwrap();
    let runs: Vec<Value> = rt
        .runs
        .values()
        .filter(|e| filter_id.is_none() || filter_id == Some(e.run_id.as_str()))
        .map(|e| {
            let bots: Vec<&BotRunProgress> = e.bots.values().collect();
            json!({
                "run_id": e.run_id,
                "started_at_ms": e.started_at_ms,
                "finished_at_ms": e.finished_at_ms,
                "cancelled": e.cancelled.load(Ordering::Relaxed),
                "bots": bots,
            })
        })
        .collect();
    json!({ "runs": runs })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn look_angles_match_minecraft_coordinate_axes() {
        // +Z is south -> yaw 0, level -> pitch 0
        let (yaw, pitch) = look_angles_to(Vec3::new(0.0, 64.0, 0.0), Vec3::new(0.0, 64.0, 10.0));
        assert!(yaw.abs() < 1e-3 && pitch.abs() < 1e-3, "south: ({yaw}, {pitch})");
        // +X is east -> yaw -90
        let (yaw_e, _) = look_angles_to(Vec3::new(0.0, 64.0, 0.0), Vec3::new(10.0, 64.0, 0.0));
        assert!((yaw_e + 90.0).abs() < 1e-3, "east: {yaw_e}");
        // Straight up -> pitch -90
        let (_, pitch_up) = look_angles_to(Vec3::new(0.0, 64.0, 0.0), Vec3::new(0.0, 74.0, 0.0));
        assert!((pitch_up + 90.0).abs() < 1e-2, "up: {pitch_up}");
    }

    #[test]
    fn variable_interpolation_and_comparisons_work() {
        let mut vars = HashMap::new();
        vars.insert("bot".into(), "Alt01".into());
        vars.insert("x".into(), "12.5".into());
        assert_eq!(interpolate_vars("/msg {bot} at {x}", &vars), "/msg Alt01 at 12.5");
        // Single-pass interpolation must NOT recursively expand values containing {other}.
        vars.insert("a".into(), "{b}{b}".into());
        vars.insert("b".into(), "BOOM".into());
        assert_eq!(interpolate_vars("{a}", &vars), "{b}{b}");
        assert!(eval_comparison("12.5", "gt", "10"));
        assert!(!eval_comparison("12.5", "lt", "10"));
        assert!(eval_comparison("Auction House", "contains", "auction"));
        assert!(eval_comparison("12345", "contains", "23"));
        assert!(eval_comparison("12345", "not_contains", "99"));
        assert!(!eval_comparison("12345", "not_contains", "23"));
    }
}
