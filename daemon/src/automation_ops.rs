//! Phase 6 Tazzyronth Automation Suite IPC layer:
//! - SQLite-managed & TOML Arbitrary Tasks (`task_list`, `task_upsert`, `task_delete`, `task_start`, `task_stop`)
//! - Smart-Spawner / Farm Controls & Redacted Fixture Preview (`farm_list`, `farm_action`, `farm_fixture`)
//! - Unified Fleet Proximity Radar Snapshot (`proximity_snapshot`)
//! - Economy Summary across static + dynamic bots (`economy_summary`)
//! - Live HUD/Sound Alert Testing (`alert_test`)

use std::{
    collections::HashSet,
    io::Read as _,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use azalea::{Identifier, registry::builtin::EntityKind};
use serde_json::{Value, json};

use crate::{
    accounts::now_ms,
    config::{Order, Task},
    db::ManagedTaskRow,
    fleet::{self, ctx, format_money_pub},
    ipc::emit_if_ready,
};

const MAX_FIXTURE_PREVIEW_BYTES: usize = 64 * 1024;
const MAX_MANAGED_TASKS: usize = 256;
const MAX_TASK_COMMAND_LEN: usize = 256;
const MAX_UNTIL_PATTERNS: usize = 32;
const MAX_UNTIL_PATTERN_LEN: usize = 256;

// ---- Task Resolution & Validation ----

pub fn parse_entity_kinds(names: &[String]) -> Result<Vec<EntityKind>> {
    let mut out = Vec::with_capacity(names.len());
    for raw in names {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let id = Identifier::new(trimmed);
        let kind = EntityKind::try_from(id).map_err(|_| anyhow::anyhow!("unknown entity kind {trimmed:?}"))?;
        out.push(kind);
    }
    Ok(out)
}

pub fn managed_row_to_task(row: &ManagedTaskRow) -> Result<Task> {
    let order = match row.order_mode.as_str() {
        "random" => Order::Random,
        _ => Order::InTurn,
    };
    let until_entities = parse_entity_kinds(&row.until_entities)?;
    Ok(Task {
        id: row.id.clone(),
        commands: row.commands.clone(),
        order,
        round_secs: row.round_secs,
        settle_secs: row.settle_secs,
        until_entities,
        until_chat: row.until_chat.clone(),
        max_rounds: row.max_rounds,
        player_alerts: row.player_alerts,
    })
}

pub fn all_tasks() -> Vec<(Task, bool)> {
    let c = ctx();
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for t in &c.cfg.tasks {
        seen.insert(t.id.clone());
        out.push((t.clone(), false));
    }
    for row in c.db.list_managed_tasks() {
        if seen.insert(row.id.clone())
            && let Ok(t) = managed_row_to_task(&row)
        {
            out.push((t, true));
        }
    }
    out
}

pub fn find_task(id: &str) -> Option<Task> {
    let c = ctx();
    if let Some(t) = c.cfg.tasks.iter().find(|t| t.id == id) {
        return Some(t.clone());
    }
    let row = c.db.get_managed_task(id)?;
    managed_row_to_task(&row).ok()
}

fn task_to_json(t: &Task, managed: bool) -> Value {
    let ents: Vec<String> = t.until_entities.iter().map(|k| k.to_str().trim_start_matches("minecraft:").to_string()).collect();
    json!({
        "id": t.id,
        "managed": managed,
        "commands": t.commands,
        "order": if t.order == Order::Random { "random" } else { "in-turn" },
        "round_secs": t.round_secs,
        "settle_secs": t.settle_secs,
        "until_entities": ents,
        "until_chat": t.until_chat,
        "max_rounds": t.max_rounds,
        "player_alerts": t.player_alerts,
    })
}

pub fn task_list() -> Value {
    let tasks: Vec<Value> = all_tasks().iter().map(|(t, m)| task_to_json(t, *m)).collect();
    let active: Vec<Value> = {
        let ws = ctx().workers.lock().unwrap();
        ws.iter()
            .filter_map(|(w, rt)| {
                let t = rt.task.as_ref()?;
                Some(json!({
                    "worker": w,
                    "player": rt.player,
                    "task_id": t.id,
                    "round": t.round,
                    "command": t.command,
                    "running_secs": t.since.elapsed().as_secs(),
                    "player_alerts": t.player_alerts,
                }))
            })
            .collect()
    };
    json!({ "tasks": tasks, "active": active })
}

pub fn task_upsert(params: &Value) -> Result<Value> {
    let id = params.get("id").and_then(Value::as_str).map(str::trim).unwrap_or("");
    ensure!(
        !id.is_empty() && id.len() <= 48 && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "task id must be 1..=48 characters [a-zA-Z0-9_-]"
    );
    ensure!(
        !ctx().cfg.tasks.iter().any(|t| t.id == id),
        "task {id:?} is defined in config.toml and cannot be overwritten via IPC"
    );
    if ctx().db.get_managed_task(id).is_none() {
        ensure!(
            ctx().db.list_managed_tasks().len() < MAX_MANAGED_TASKS,
            "managed task limit ({MAX_MANAGED_TASKS}) reached"
        );
    }
    let raw_commands: Vec<&str> = params
        .get("commands")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut commands = Vec::with_capacity(raw_commands.len());
    for raw in raw_commands {
        let cmd = raw.trim().trim_start_matches('/').trim();
        if cmd.is_empty() {
            continue;
        }
        ensure!(
            cmd.len() <= MAX_TASK_COMMAND_LEN,
            "task command exceeds {MAX_TASK_COMMAND_LEN} characters"
        );
        ensure!(
            !cmd.chars().any(|c| c.is_control() || c == '§'),
            "task command must not contain control characters or formatting codes"
        );
        commands.push(cmd.to_string());
    }
    ensure!(!commands.is_empty() && commands.len() <= 64, "task needs 1..=64 commands");

    let order_raw = params.get("order").and_then(Value::as_str).unwrap_or("in-turn").trim().to_ascii_lowercase();
    let order_mode = match order_raw.as_str() {
        "random" => "random",
        "in-turn" | "sequential" => "in-turn",
        other => bail!("order must be 'in-turn' or 'random', got {other:?}"),
    };
    let round_secs = params.get("round_secs").and_then(Value::as_f64).unwrap_or(20.0);
    let settle_secs = params.get("settle_secs").and_then(Value::as_f64).unwrap_or(6.0);
    ensure!(round_secs.is_finite() && (1.0..=3600.0).contains(&round_secs), "round_secs must be 1..=3600");
    ensure!(settle_secs.is_finite() && (0.5..=round_secs).contains(&settle_secs), "settle_secs must be 0.5..=round_secs");

    let until_entities: Vec<String> = params
        .get("until_entities")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect())
        .unwrap_or_default();
    ensure!(until_entities.len() <= MAX_UNTIL_PATTERNS, "until_entities exceeds cap ({MAX_UNTIL_PATTERNS})");
    // Validate every entity kind against MC 26.3 registry immediately.
    let parsed_ents = parse_entity_kinds(&until_entities)?;
    let canonical_ents: Vec<String> = parsed_ents.iter().map(|k| k.to_str().trim_start_matches("minecraft:").to_string()).collect();

    let until_chat: Vec<String> = params
        .get("until_chat")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect())
        .unwrap_or_default();
    ensure!(until_chat.len() <= MAX_UNTIL_PATTERNS, "until_chat exceeds cap ({MAX_UNTIL_PATTERNS})");
    for pat in &until_chat {
        ensure!(pat.len() <= MAX_UNTIL_PATTERN_LEN, "until_chat pattern exceeds {MAX_UNTIL_PATTERN_LEN} characters");
    }
    let max_rounds = params.get("max_rounds").and_then(Value::as_u64).unwrap_or(0).min(100_000);
    let player_alerts = params.get("player_alerts").and_then(Value::as_bool).unwrap_or(false);

    let row = ManagedTaskRow {
        id: id.to_string(),
        commands,
        order_mode: order_mode.to_string(),
        round_secs,
        settle_secs,
        until_entities: canonical_ents,
        until_chat,
        max_rounds,
        player_alerts,
        updated_at: now_ms(),
    };
    let task = managed_row_to_task(&row)?;
    ctx().db.upsert_managed_task(&row);
    emit_if_ready("state_changed", json!({"task_upserted": id}));
    Ok(json!({ "task": task_to_json(&task, true) }))
}

pub fn task_delete(params: &Value) -> Result<Value> {
    let id = params.get("id").and_then(Value::as_str).context("task_delete requires id")?;
    let deleted = ctx().db.delete_managed_task(id);
    emit_if_ready("state_changed", json!({"task_deleted": id}));
    Ok(json!({ "id": id, "deleted": deleted }))
}

pub fn task_start(params: &Value) -> Result<Value> {
    let worker = params.get("worker").and_then(Value::as_str).context("task_start requires worker")?;
    let task_id = params.get("task_id").and_then(Value::as_str).context("task_start requires task_id")?;
    let task = find_task(task_id).with_context(|| format!("unknown task {task_id}"))?;
    let message = fleet::start_task_pub(worker, &task)?;
    emit_if_ready("state_changed", json!({"worker": worker, "task_started": task_id}));
    Ok(json!({ "worker": worker, "task_id": task_id, "message": message }))
}

pub fn task_stop(params: &Value) -> Result<Value> {
    let worker = params.get("worker").and_then(Value::as_str).context("task_stop requires worker")?;
    let message = fleet::stop_task_pub(worker)?;
    emit_if_ready("state_changed", json!({"worker": worker, "task_stopped": true}));
    Ok(json!({ "worker": worker, "message": message }))
}

// ---- Smart-Spawners / Farms & Redacted Fixture Preview ----

/// Parse exact `<farm_id>-<digits>-menu<digits>.json` fixture filename and return `(timestamp, menu_idx)`.
fn parse_farm_fixture_key(file_name: &str, farm_id: &str) -> Option<(u64, u32)> {
    let rest = file_name.strip_prefix(farm_id)?.strip_prefix('-')?;
    let stem = rest.strip_suffix(".json")?;
    let (ts_str, menu_str) = stem.split_once("-menu")?;
    if ts_str.is_empty() || menu_str.is_empty() {
        return None;
    }
    let ts: u64 = ts_str.parse().ok()?;
    let menu_idx: u32 = menu_str.parse().ok()?;
    Some((ts, menu_idx))
}

fn list_farm_fixture_files(fixtures_dir: &Path, farm_id: &str) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(fixtures_dir) else {
        return Vec::new();
    };
    let mut keyed: Vec<((u64, u32), PathBuf)> = rd
        .flatten()
        .map(|e| e.path())
        .filter_map(|p| {
            if !p.is_file() {
                return None;
            }
            let name = p.file_name()?.to_str()?;
            let key = parse_farm_fixture_key(name, farm_id)?;
            Some((key, p))
        })
        .collect();
    keyed.sort_by_key(|(k, _)| *k);
    keyed.into_iter().map(|(_, p)| p).collect()
}

pub fn farm_list() -> Value {
    let c = ctx();
    let now = now_ms();
    let farms: Vec<Value> = c
        .cfg
        .farms
        .iter()
        .map(|f| {
            let row = c.db.farm(&f.id);
            let fixtures = list_farm_fixture_files(&c.cfg.fixtures, &f.id);
            let approved = (0..c.cfg.steps(f).len()).all(|i| c.db.fingerprint(&f.id, i).is_some());
            json!({
                "id": f.id,
                "worker": f.worker,
                "state": row.state,
                "approved": approved,
                "due_in_ms": row.next_due_at - now,
                "last_sold_ms_ago": row.last_confirmed_at.map(|t| now - t),
                "retries": row.retries,
                "reason": row.reason,
                "fixture_count": fixtures.len(),
            })
        })
        .collect();
    json!({ "farms": farms })
}

pub async fn farm_action(params: &Value) -> Result<Value> {
    let farm = params.get("farm").and_then(Value::as_str).context("farm_action requires farm")?;
    let action = params.get("action").and_then(Value::as_str).context("farm_action requires action")?;
    ensure!(
        !farm.is_empty() && farm.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "invalid farm id {farm:?}"
    );
    let line = match action {
        "collect" => {
            if let Some(delay) = params.get("delay").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                ensure!(delay.bytes().all(|b| b.is_ascii_alphanumeric()), "invalid delay {delay:?}");
                format!("collect {farm} --in {delay}")
            } else {
                format!("collect {farm}")
            }
        }
        "inspect" => format!("inspect {farm}"),
        "approve" => format!("approve {farm}"),
        "reset" => format!("approve {farm} --reset"),
        other => bail!("unknown farm action {other:?} (expected collect, inspect, approve, reset)"),
    };
    let output = fleet::command(&line).await?;
    emit_if_ready("state_changed", json!({"farm": farm, "action": action}));
    Ok(json!({ "farm": farm, "action": action, "output": output }))
}

pub fn farm_fixture(params: &Value) -> Result<Value> {
    let farm = params.get("farm").and_then(Value::as_str).context("farm_fixture requires farm")?;
    ensure!(
        !farm.is_empty() && farm.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "invalid farm id {farm:?}"
    );
    ensure!(
        ctx().cfg.farms.iter().any(|f| f.id == farm),
        "unknown farm {farm:?}"
    );
    let dir = &ctx().cfg.fixtures;
    let files = list_farm_fixture_files(dir, farm);
    let Some(latest) = files.last() else {
        return Ok(json!({ "farm": farm, "files": [], "latest": Value::Null }));
    };
    let content = read_bounded_fixture(dir, latest)?;
    let file_names: Vec<String> = files.iter().filter_map(|p| p.file_name().and_then(|n| n.to_str()).map(String::from)).collect();
    Ok(json!({
        "farm": farm,
        "files": file_names,
        "latest_name": latest.file_name().and_then(|n| n.to_str()),
        "latest": content,
    }))
}

fn read_bounded_fixture(fixtures_dir: &Path, candidate: &Path) -> Result<String> {
    let root = std::fs::canonicalize(fixtures_dir).context("fixtures directory missing")?;
    let path = std::fs::canonicalize(candidate).context("fixture file missing")?;
    ensure!(path.starts_with(&root), "fixture path escapes fixtures directory");
    let file = std::fs::File::open(&path)?;
    let mut bytes = Vec::with_capacity(MAX_FIXTURE_PREVIEW_BYTES.min(8192));
    file.take((MAX_FIXTURE_PREVIEW_BYTES + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() <= MAX_FIXTURE_PREVIEW_BYTES {
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    } else {
        let mut s = String::from_utf8_lossy(&bytes[..MAX_FIXTURE_PREVIEW_BYTES]).into_owned();
        s.push_str("\n... [truncated]");
        Ok(s)
    }
}

// ---- Proximity Radar Snapshot & Economy Summary ----

pub fn proximity_snapshot() -> Value {
    let c = ctx();
    let now = now_ms();
    let ws = c.workers.lock().unwrap();
    let tracker = c.tracker.lock().unwrap();

    let mut bots = Vec::new();
    let mut keys: Vec<String> = ws.keys().cloned().collect();
    keys.sort();
    for id in keys {
        let rt = &ws[&id];
        let players: Vec<Value> = tracker
            .view(&id)
            .iter()
            .map(|v| {
                json!({
                    "uuid": v.uuid,
                    "name": v.name.as_deref().unwrap_or(&v.uuid),
                    "distance": (v.d3 * 10.0).round() / 10.0,
                    "across": (v.dh * 10.0).round() / 10.0,
                    "vertical": (v.dy * 10.0).round() / 10.0,
                    "closing": v.closing.map(|x| (x * 10.0).round() / 10.0),
                    "level": v.level.name(),
                })
            })
            .collect();
        bots.push(json!({
            "id": id,
            "player": rt.player,
            "connected": rt.connected,
            "sight": if !rt.connected { "off" } else if rt.data_age.is_none() { "stale" } else { "watching" },
            "data_age_ms": rt.data_age.map(|a| a.as_millis() as u64),
            "players": players,
        }));
    }
    let incidents: Vec<Value> = c
        .db
        .open_incidents()
        .iter()
        .map(|(key, level, at, detail)| json!({"key": key, "level": level, "age_ms": now - at, "detail": detail}))
        .collect();
    json!({
        "thresholds": {
            "warning_blocks": c.cfg.watch.warning_blocks,
            "critical_blocks": c.cfg.watch.critical_blocks,
            "hysteresis_blocks": c.cfg.watch.hysteresis_blocks,
            "stale_secs": c.cfg.watch.stale_secs,
        },
        "bots": bots,
        "incidents": incidents,
    })
}

pub fn economy_summary() -> Value {
    let c = ctx();
    let dyn_bots = c.dyn_bots.lock().unwrap();
    let ws = c.workers.lock().unwrap();
    let mut keys: Vec<String> = ws.keys().cloned().collect();
    keys.sort();
    let mut balances = Vec::new();
    let mut total = 0.0f64;
    let mut have_any = false;
    for id in keys {
        let rt = &ws[&id];
        let bal = rt.balance.clone().or_else(|| {
            if let Some(spec) = dyn_bots.get(&id) {
                c.db.vault_account_balance(&spec.account_id)
            } else {
                c.db.account_balance(&id)
            }
        });
        if let Some((val, ref txt)) = bal {
            total += val;
            have_any = true;
            balances.push(json!({
                "worker": id,
                "player": rt.player,
                "connected": rt.connected,
                "balance": val,
                "balance_text": txt,
            }));
        } else {
            balances.push(json!({
                "worker": id,
                "player": rt.player,
                "connected": rt.connected,
                "balance": Value::Null,
                "balance_text": "-",
            }));
        }
    }
    json!({
        "total_balance": if have_any { Value::from(total) } else { Value::Null },
        "total_balance_text": if have_any { Value::from(format_money_pub(total)) } else { Value::from("-") },
        "accounts": balances,
    })
}

pub fn alert_test(params: &Value) -> Value {
    let msg = params
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Test proximity & HUD alert from Tazzyronth");
    fleet::send_test_alert(msg);
    json!({ "sent": true, "message": msg })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entity_kind_parser_accepts_vanilla_ids_and_rejects_typos() {
        let ok = parse_entity_kinds(&["allay".into(), "minecraft:zombie".into()]).unwrap();
        assert_eq!(ok.len(), 2);
        assert!(parse_entity_kinds(&["not_a_real_mob_xyz".into()]).is_err());
    }

    #[test]
    fn bounded_fixture_reader_blocks_path_traversal() {
        let base = std::env::temp_dir().join(format!("tazzy-fix-test-{}", std::process::id()));
        let fix = base.join("fixtures");
        std::fs::create_dir_all(&fix).unwrap();
        let good = fix.join("farm1-100-menu0.json");
        let outside = base.join("secret.json");
        std::fs::write(&good, "{\"ok\":true}").unwrap();
        std::fs::write(&outside, "{\"secret\":true}").unwrap();

        assert_eq!(read_bounded_fixture(&fix, &good).unwrap(), "{\"ok\":true}");
        assert!(read_bounded_fixture(&fix, &outside).is_err());

        // Prefix collision check: farm "iron" must NOT pick up "iron-golem-..." fixtures,
        // and timestamps must sort numerically (1000 > 900).
        std::fs::write(fix.join("iron-900-menu0.json"), "{}").unwrap();
        std::fs::write(fix.join("iron-1000-menu0.json"), "{}").unwrap();
        std::fs::write(fix.join("iron-golem-9999-menu0.json"), "{}").unwrap();
        let found = list_farm_fixture_files(&fix, "iron");
        let names: Vec<_> = found.iter().filter_map(|p| p.file_name().and_then(|n| n.to_str())).collect();
        assert_eq!(names, vec!["iron-900-menu0.json", "iron-1000-menu0.json"]);

        let _ = std::fs::remove_dir_all(&base);
    }
}
