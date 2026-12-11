//! Text and JSON views of the fleet: status, farms, routes, the dashboard state, the activity log.
use super::*;

/// "62.0 blocks above", from the worker's point of view.
pub(super) fn height(dy: f64) -> String {
    match dy {
        d if d.abs() < 0.5 => "level".into(),
        d if d > 0.0 => format!("{d:.1} blocks above"),
        d => format!("{:.1} blocks below", -d),
    }
}

pub(super) fn span(ms: i64) -> String {
    let s = ms.max(0) / 1000;
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m{:02}s", s / 60, s % 60),
        _ => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
    }
}

pub(super) fn local(ms: i64) -> libc::tm {
    let t = (ms / 1000) as libc::time_t;
    let mut tm = unsafe { std::mem::zeroed::<libc::tm>() };
    unsafe { libc::localtime_r(&t, &mut tm) };
    tm
}

/// Local "MM-DD HH:MM:SS".
pub(super) fn clock(ms: i64) -> String {
    let tm = local(ms);
    format!("{:02}-{:02} {:02}:{:02}:{:02}", tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec)
}

/// Local "YYYY-MM-DD".
pub(super) fn date(ms: i64) -> String {
    let tm = local(ms);
    format!("{:04}-{:02}-{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday)
}

/// One readable line for an audit event.
pub(super) fn describe(kind: &str, body: &str) -> String {
    let v: Value = serde_json::from_str(body).unwrap_or_default();
    describe_event(kind, &v)
}

pub(super) fn describe_event(kind: &str, v: &Value) -> String {
    let s = |k: &str| v[k].as_str().unwrap_or_default().to_string();
    let num = |k: &str| v[k].as_f64().map_or("-".to_string(), |x| x.to_string());
    match kind {
        "Alert" => format!("{}: {}", s("level"), s("title")),
        "ConnectionChanged" if v["connected"] == true => "connected".into(),
        "ConnectionChanged" => format!("disconnected: {}", s("reason")),
        "ActionResult" => format!("farm {}: {} (menu value {} -> {})", s("farm"), s("outcome"), num("gauge_before"), num("gauge_after")),
        "Error" => format!("error: {}", s("detail")),
        "Takeover" => format!("takeover in {} s. {}", num("seconds"), s("launched")),
        "Release" => if v["forced"] == true { "released (forced)" } else { "released" }.into(),
        "Pinned" if v["pinned"] == true => format!("{} pinned again", s("player")),
        "Pinned" => format!("{} unpinned ({} live game(s) closed first)", s("player"), num("cut")),
        "RouteChecked" => format!("route {} {} {}", s("route"), if v["ok"] == true { "ok" } else { "FAILED" }, s("detail")).trim_end().to_string(),
        "TokenRefresh" if v["ok"] == true => "token good".into(),
        "TokenRefresh" => "token renewal FAILED".into(),
        "GuardEvent" => format!("server probe: {} {}", s("kind"), s("detail")).trim_end().to_string(),
        "Command" => format!("> {}", s("line")),
        "GameCommand" => s("line"),
        "MoneyReceipt" => s("text"),
        "BalanceChanged" => format!("Displayed balance {} → {}", s("before"), s("after")),
        "Task" => format!("task {} {} {}", s("task"), s("event"), s("detail")).trim_end().to_string(),
        "Started" => format!("daemon started (version {})", s("version")),
        other => other.into(),
    }
}

pub fn activity(category: &str, worker: Option<&str>, before: Option<i64>, search: Option<&str>) -> Value {
    const PAGE_SIZE: usize = 50;
    let c = ctx();
    let rows = c.db.activity(category, worker, before, search, PAGE_SIZE + 1);
    let next_before = (rows.len() > PAGE_SIZE).then(|| rows[PAGE_SIZE - 1].id);
    let events: Vec<Value> = rows.into_iter().take(PAGE_SIZE).map(|row| {
        let body: Value = serde_json::from_str(&row.body).unwrap_or_default();
        let (kind, amount, tax, basis) = match row.kind.as_str() {
            "GameCommand" => ("command", None, None, None),
            "Command" => ("operator", None, None, None),
            "MoneyReceipt" => (
                body["kind"].as_str().unwrap_or("transaction"),
                body["amount"].as_f64(),
                body["tax"].as_f64(),
                body["amount"].as_f64().map(|_| "reported"),
            ),
            "BalanceChanged" => ("balance", None, None, None),
            "ActionResult" if matches!(body["outcome"].as_str(), Some("SUCCEEDED" | "RECONCILED")) &&
                body["action"].as_str().unwrap_or_else(|| c.cfg.farms.iter().find(|f| body["farm"] == f.id)
                    .map_or("sell_all", |f| f.action.as_str())) == "sell_all" => (
                "spawner_sale", body["proceeds"].as_f64(), None, body["amount_basis"].as_str(),
            ),
            _ => ("spawner_attempt", None, None, None),
        };
        json!({
            "id": row.id, "at_ms": row.at_ms, "worker": row.worker, "kind": kind, "amount": amount,
            "tax": tax, "amount_basis": basis, "text": describe_event(&row.kind, &body),
        })
    }).collect();
    json!({ "events": events, "next_before": next_before })
}

pub(super) fn rss_mb() -> f64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    status.lines().find(|l| l.starts_with("VmRSS")).and_then(|l| l.split_whitespace().nth(1)?.parse::<f64>().ok()).unwrap_or(0.0) / 1024.0
}

pub(super) struct FarmSnap<'a> {
    farm: &'a Farm,
    row: crate::db::FarmRow,
    approved: bool,
}

pub(super) enum NextSell {
    None,
    Due(i64),
    Unapproved,
    NeedsOperator,
}

pub(super) fn load_farm_snaps(c: &Ctx) -> Vec<FarmSnap<'_>> {
    c.cfg
        .farms
        .iter()
        .map(|f| FarmSnap {
            farm: f,
            row: c.db.farm(&f.id),
            approved: (0..c.cfg.steps(f).len()).all(|i| c.db.fingerprint(&f.id, i).is_some()),
        })
        .collect()
}

pub(super) fn worker_next_sell(snaps: &[FarmSnap<'_>], worker: &str, now: i64) -> NextSell {
    let mine: Vec<&FarmSnap<'_>> = snaps.iter().filter(|s| s.farm.worker == worker).collect();
    if mine.is_empty() {
        return NextSell::None;
    }
    let earliest = mine
        .iter()
        .filter(|s| s.approved && s.row.state != "NEEDS_OPERATOR")
        .map(|s| s.row.next_due_at - now)
        .min();
    if let Some(due_in) = earliest {
        NextSell::Due(due_in)
    } else if mine.iter().any(|s| !s.approved) {
        NextSell::Unapproved
    } else {
        NextSell::NeedsOperator
    }
}

pub(super) fn total_balance(ws: &HashMap<String, WorkerRt>) -> Option<f64> {
    let mut sum = 0.0;
    let mut any = false;
    for rt in ws.values() {
        if let Some((v, _)) = &rt.balance {
            sum += v;
            any = true;
        }
    }
    any.then_some(sum)
}

/// Everything the dashboard shows, as JSON.
pub fn state() -> Value {
    let c = ctx();
    let now = now_ms();
    let farm_snaps = load_farm_snaps(c);
    let summary = {
        let m = c.metrics.lock().unwrap();
        let sock = resolved_socket();
        let (workers_online, total_bal) = {
            let ws = c.workers.lock().unwrap();
            (ws.values().filter(|rt| rt.connected).count(), total_balance(&ws))
        };
        json!({
            "server": server(),
            "server_resolved": sock.map(|s| s.to_string()),
            "server_family": sock.map(ip_family),
            "started_at_ms": now - c.started.elapsed().as_millis() as i64,
            "workers_online": workers_online,
            "total_balance": total_bal,
            "total_balance_text": total_bal.map(format_money),
            "usage": *c.usage.lock().unwrap(),
            "uptime_secs": c.started.elapsed().as_secs(),
            "packets_per_sec": m.packets_per_sec.round(),
            "lag_avg_ms": (m.lag_avg_ms * 10.0).round() / 10.0,
            "lag_max_ms": m.lag_max_ms.round(),
            "rss_mb": rss_mb().round(),
            // For the dashboard's set-up steps.
            "exe": std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default(),
            "dir": std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_default(),
        })
    };
    let workers: Vec<Value> = {
        let dyn_bots = c.dyn_bots.lock().unwrap();
        let (ws, routes, tracker) = (c.workers.lock().unwrap(), c.routes.lock().unwrap(), c.tracker.lock().unwrap());
        let mut out: Vec<Value> = c
            .cfg
            .workers
            .iter()
            .filter_map(|w| {
                let rt = ws.get(&w.id)?;
                let players: Vec<Value> = tracker
                    .view(&w.id)
                    .iter()
                    .map(|v| json!({"name": v.name.as_deref().unwrap_or(&v.uuid), "distance": v.d3, "across": v.dh, "height": height(v.dy), "closing": v.closing, "level": v.level.name()}))
                    .collect();
                let (next_sell_state, next_sell_ms) = match worker_next_sell(&farm_snaps, &w.id, now) {
                    NextSell::None => (None, None),
                    NextSell::Due(ms) => (Some("due"), Some(ms)),
                    NextSell::Unapproved => (Some("unapproved"), None),
                    NextSell::NeedsOperator => (Some("needs_operator"), None),
                };
                Some(json!({
                    "id": w.id,
                    "source": "tazzyronth",
                    "player": rt.player,
                    "signed_in": rt.account.is_some(),
                    "mode": rt.mode.label(),
                    "takeover": if rt.mode == Mode::Manual { c.db.takeover_open(&w.id).map(|(route, egress, at)| json!({"route": route, "egress": egress, "since_ms": at, "allow_any_client_ip": c.cfg.route_of(&w.id).allow_any_client_ip})) } else { None },
                    "route": w.route,
                    "unpinned": c.db.is_unpinned(w.player()),
                    "pin_fixed": c.cfg.route_of(&w.id).allow_any_client_ip,
                    "route_ok": routes.get(&w.route).is_some_and(|r| r.ok) && c.preflight_ok.load(Ordering::SeqCst),
                    "probes": Kind::ALL.iter().filter(|k| k.alert().is_some()).filter_map(|k| rt.guard.counts.get(k).map(|n| format!("{} {n}", k.name()))).collect::<Vec<_>>(),
                    "connected": rt.connected,
                    "connected_secs": rt.since.map(|t| t.elapsed().as_secs()),
                    "crash_loop": rt.crash_loop,
                    "sneak": rt.sneak,
                    "crouching": rt.connected && rt.crouching,
                    "balance": rt.balance.as_ref().map(|(v, _)| *v),
                    "balance_text": rt.balance.as_ref().map(|(_, t)| t.as_str()),
                    "next_sell_state": next_sell_state,
                    "next_sell_ms": next_sell_ms,
                    "sight": if !rt.connected { "off" } else if rt.data_age.is_none() { "stale" } else { "watching" },
                    "data_age_ms": rt.data_age.map(|a| a.as_millis() as u64),
                    "players": players,
                    "farms": c.cfg.farms_of(&w.id).map(|f| f.id.as_str()).collect::<Vec<_>>(),
                    "last_command": rt.last_command.as_ref().map(|(text, at)| json!({"text": text, "ago_secs": at.elapsed().as_secs()})),
                }))
            })
            .collect();
        let mut dyn_specs: Vec<&crate::multi_ops::DynBotSpec> = dyn_bots.values().collect();
        dyn_specs.sort_by(|a, b| a.bot_id.cmp(&b.bot_id));
        for spec in dyn_specs {
            let Some(rt) = ws.get(&spec.bot_id) else { continue };
            let players: Vec<Value> = tracker
                .view(&spec.bot_id)
                .iter()
                .map(|v| json!({"name": v.name.as_deref().unwrap_or(&v.uuid), "distance": v.d3, "across": v.dh, "height": height(v.dy), "closing": v.closing, "level": v.level.name()}))
                .collect();
            let route_ok = match spec.route_id.as_deref() {
                Some(rid) => routes.get(rid).is_some_and(|r| r.ok) && c.preflight_ok.load(Ordering::SeqCst),
                None => spec.pin_mode != "strict_pin",
            };
            out.push(json!({
                "id": spec.bot_id,
                "source": "multi",
                "player": rt.player,
                "signed_in": rt.account.is_some(),
                "mode": rt.mode.label(),
                "takeover": Value::Null,
                "route": spec.route_id.as_deref().unwrap_or("direct"),
                "route_ok": route_ok,
                "probes": Kind::ALL.iter().filter(|k| k.alert().is_some()).filter_map(|k| rt.guard.counts.get(k).map(|n| format!("{} {n}", k.name()))).collect::<Vec<_>>(),
                "connected": rt.connected,
                "connected_secs": rt.since.map(|t| t.elapsed().as_secs()),
                "crash_loop": rt.crash_loop,
                "sneak": rt.sneak,
                "crouching": rt.connected && rt.crouching,
                "balance": rt.balance.as_ref().map(|(v, _)| *v),
                "balance_text": rt.balance.as_ref().map(|(_, t)| t.as_str()),
                "next_sell_state": Value::Null,
                "next_sell_ms": Value::Null,
                "sight": if !rt.connected { "off" } else if rt.data_age.is_none() { "stale" } else { "watching" },
                "data_age_ms": rt.data_age.map(|a| a.as_millis() as u64),
                "players": players,
                "farms": Vec::<String>::new(),
                "last_command": rt.last_command.as_ref().map(|(text, at)| json!({"text": text, "ago_secs": at.elapsed().as_secs()})),
            }));
        }
        out
    };
    let farms: Vec<Value> = farm_snaps
        .iter()
        .map(|s| {
            let f = s.farm;
            let row = &s.row;
            json!({
                "id": f.id,
                "worker": f.worker,
                "state": row.state,
                "last_sold_ms_ago": row.last_confirmed_at.map(|t| now - t),
                "due_in_ms": row.next_due_at - now,
                "approved": s.approved,
                "retries": row.retries,
                "reason": row.reason,
            })
        })
        .collect();
    let routes: Vec<Value> = {
        let all = all_routes();
        let rts = c.routes.lock().unwrap().clone();
        all.into_iter()
            .map(|(r, managed, label, updated_at)| {
                let rt = rts.get(&r.id);
                let state = match rt {
                    None => "unchecked",
                    Some(x) if !x.checked => "unchecked",
                    Some(x) if x.ok => "ok",
                    Some(_) => "FAILED",
                };
                json!({
                    "id": r.id,
                    "label": label,
                    "managed": managed,
                    "via": r.redacted_proxy(),
                    "state": state,
                    "problem": rt.map(|x| x.problem.as_str()).unwrap_or(""),
                    "egress": rt.map(|x| x.egress.as_str()).unwrap_or(""),
                    "pinned": r.pinned_label(c.db.pinned_egress(&r.id).as_deref()),
                    "updated_at": updated_at,
                })
            })
            .collect()
    };
    let incidents: Vec<Value> =
        c.db.open_incidents().iter().map(|(key, level, at, detail)| json!({"key": key, "level": level, "age_ms": now - at, "detail": detail})).collect();
    let events: Vec<Value> =
        c.db.recent_events(60).iter().map(|(at, w, kind, body)| json!({"at_ms": at, "worker": w, "type": kind, "text": describe(kind, body)})).collect();
    // Players played only by hand ([[client]]); a worker's own player is on its card.
    let clients: Vec<Value> = c
        .cfg
        .clients
        .iter()
        .filter(|x| !c.cfg.workers.iter().any(|w| w.player().eq_ignore_ascii_case(&x.player)))
        .map(|x| {
            let fixed = c.cfg.routes.iter().any(|r| r.id == x.route && r.allow_any_client_ip);
            json!({"player": x.player, "route": x.route, "unpinned": c.db.is_unpinned(&x.player), "pin_fixed": fixed})
        })
        .collect();
    json!({"summary": summary, "gateway": gateway_status(), "workers": workers, "farms": farms, "routes": routes, "clients": clients, "probe": crate::relays::state(), "incidents": incidents, "events": events})
}

pub(super) fn status() -> String {
    let c = ctx();
    let now = now_ms();
    let farm_snaps = load_farm_snaps(c);
    let rss = rss_mb();
    let m = c.metrics.lock().unwrap();
    let family = resolved_socket().map(|s| format!(" ({})", ip_family(s))).unwrap_or_default();
    let ws = c.workers.lock().unwrap();
    let total_str = total_balance(&ws).map_or_else(String::new, |v| format!(" | total {}", format_money(v)));
    let mut out = format!(
        "server {}{family} | up {} | {} open incidents | {:.0} packets/s | loop lag {:.1} ms avg, {:.0} ms max | {rss:.0} MB{total_str}\n",
        server(),
        span(c.started.elapsed().as_millis() as i64),
        c.db.open_incidents().len(),
        m.packets_per_sec,
        m.lag_avg_ms,
        m.lag_max_ms
    );
    drop(m);
    let routes = c.routes.lock().unwrap();
    let tracker = c.tracker.lock().unwrap();
    for w in &c.cfg.workers {
        let rt = &ws[&w.id];
        let link = match (rt.connected, rt.since) {
            (true, Some(t)) => format!("connected {}", span(t.elapsed().as_millis() as i64)),
            _ if rt.crash_loop => "CRASH LOOP, reconnecting stopped".into(),
            _ if rt.account.is_none() => "offline: NEEDS SIGN-IN".into(),
            _ if !c.preflight_ok.load(Ordering::SeqCst) => "offline: PREFLIGHT FAILED".into(),
            _ if !c.resolved.load(Ordering::SeqCst) => "offline: SERVER NOT FOUND".into(),
            _ if !routes[&w.route].ok => "offline: ROUTE FAILED".into(),
            _ => "disconnected".into(),
        };
        // Three different answers: nothing seen, cannot tell, and not looking.
        let sight = match (rt.connected, rt.data_age) {
            (false, _) => "NOT WATCHING".to_string(),
            (true, None) => "ENTITY DATA STALE".to_string(),
            (true, Some(age)) => {
                let seen = tracker.view(&w.id);
                if seen.is_empty() {
                    format!("NO PLAYERS OBSERVED (data {} ms old)", age.as_millis())
                } else {
                    seen.iter()
                        .map(|v| {
                            let closing = v.closing.map_or("unknown".into(), |x| format!("{x:+.1}/s"));
                            format!("{} {:.1} blocks ({:.1} across, {}), closing {closing}, {}", v.name.as_deref().unwrap_or(&v.uuid), v.d3, v.dh, height(v.dy), v.level.name())
                        })
                        .collect::<Vec<_>>()
                        .join("; ")
                }
            }
        };
        let sneak_tag = match (rt.sneak, rt.connected, rt.crouching) {
            (false, _, _) => "",
            (true, false, _) => " [sneak]",
            (true, true, true) => " [sneaking]",
            (true, true, false) => " [sneak paused]",
        };
        let bal_tag = rt.balance.as_ref().map_or_else(String::new, |(_, t)| format!(" | bal {t}"));
        let sell_tag = match worker_next_sell(&farm_snaps, &w.id, now) {
            NextSell::None => String::new(),
            NextSell::Due(ms) if ms <= 0 => " | sell due now".into(),
            NextSell::Due(ms) => format!(" | sell in {}", span(ms)),
            NextSell::Unapproved => " | sell not approved".into(),
            NextSell::NeedsOperator => " | sell needs operator".into(),
        };
        let takeover_tag = if rt.mode == Mode::Manual { takeover_label(&w.id).map(|t| format!(" | manual from {t}")).unwrap_or_default() } else { String::new() };
        out += &format!("{:<12} {:<15} {:<10} {link:<22} {sight}{sneak_tag}{bal_tag}{sell_tag}{takeover_tag}\n", w.id, rt.mode.label(), w.route);
    }
    out
}

pub(super) fn farms() -> String {
    let c = ctx();
    let now = now_ms();
    c.cfg
        .farms
        .iter()
        .map(|f| {
            let row = c.db.farm(&f.id);
            let last = row.last_confirmed_at.map_or("never".into(), |t| format!("{} ago", span(now - t)));
            let due = if row.next_due_at <= now { "now".into() } else { format!("in {}", span(row.next_due_at - now)) };
            let approved = (0..c.cfg.steps(f).len()).all(|i| c.db.fingerprint(&f.id, i).is_some());
            let mut line = format!("{:<20} {:<12} {:<22} last sold {last}, due {due}", f.id, f.worker, row.state);
            if !approved {
                line += " | menus NOT APPROVED";
            }
            if let Some(r) = row.reason {
                line += &format!(" | {} failures, last: {r}", row.retries);
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn routes() -> String {
    let c = ctx();
    let rts = c.routes.lock().unwrap().clone();
    c.cfg
        .routes
        .iter()
        .map(|r| {
            let rt = rts.get(&r.id);
            let state = match rt.map(|x| (x.checked, x.ok)) {
                None | Some((false, _)) => "unchecked",
                Some((true, true)) => "ok",
                Some((true, false)) => "FAILED",
            };
            let pinned = r.pinned_label(c.db.pinned_egress(&r.id).as_deref()).unwrap_or_else(|| "-".into());
            let seen = rt.map(|x| x.egress.as_str()).filter(|s| !s.is_empty()).unwrap_or("-");
            let why = rt
                .map(|x| x.problem.as_str())
                .filter(|s| !s.is_empty())
                .map(|p| format!(" | {p}"))
                .unwrap_or_default();
            format!("{:<12} {state:<9} via {:<28} egress {seen} (pinned {pinned}){why}", r.id, r.redacted_proxy())
        })
        .collect::<Vec<_>>()
        .join("\n")
}
