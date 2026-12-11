//! Phase 6 Tazzyronth Automation Suite IPC layer:
//! - SQLite-managed & TOML Arbitrary Tasks (`task_list`, `task_upsert`, `task_delete`, `task_start`, `task_stop`)
//! - Smart-Spawner / Farm Controls & Redacted Fixture Preview (`farm_list`, `farm_action`, `farm_fixture`)
//! - Unified Fleet Proximity Radar Snapshot (`proximity_snapshot`)
//! - Economy Summary across static + dynamic bots (`economy_summary`)
//! - Live HUD/Sound Alert Testing (`alert_test`)

use std::{
    io::Read as _,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use crate::{
    accounts::now_ms,
    fleet::{self, ctx, format_money_pub},
    ipc::emit_if_ready,
};

const MAX_FIXTURE_PREVIEW_BYTES: usize = 64 * 1024;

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
