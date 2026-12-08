//! Structured bidirectional NDJSON RPC & broadcast event stream on `tazzyronth.sock`.
//!
//! Coexists transparently with Tazzyronth's one-shot CLI text protocol: any connection whose first
//! line begins with `{` enters persistent NDJSON framing; all other lines use the legacy text CLI.

use std::{
    collections::HashSet,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::Result;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::unix::{OwnedReadHalf, OwnedWriteHalf},
    sync::{Semaphore, broadcast, mpsc},
};

use crate::gateway::GatewayPolicy;

pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
const MAX_CONCURRENT_RPCS: usize = 32;
const EVENT_BUS_CAPACITY: usize = 512;

#[derive(Clone)]
pub struct EventBus {
    tx: broadcast::Sender<Arc<BusEvent>>,
    seq: Arc<AtomicU64>,
}

pub struct BusEvent {
    pub topic: String,
    pub wire_line: String,
}

impl EventBus {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(EVENT_BUS_CAPACITY);
        Self { tx, seq: Arc::new(AtomicU64::new(1)) }
    }

    pub fn emit(&self, topic: &str, data: Value) {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let ts_ms = now_ms();
        let line = json!({
            "event": topic,
            "seq": seq,
            "ts_ms": ts_ms,
            "data": data,
        })
        .to_string();
        let _ = self.tx.send(Arc::new(BusEvent { topic: topic.to_string(), wire_line: line }));
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Arc<BusEvent>> {
        self.tx.subscribe()
    }
}

static BUS: OnceLock<EventBus> = OnceLock::new();

pub fn init_bus(bus: EventBus) {
    let _ = BUS.set(bus);
}

/// Emit an event if the daemon's global event bus has been initialized (no-op in isolated unit tests).
pub fn emit_if_ready(topic: &str, data: Value) {
    if let Some(bus) = BUS.get() {
        bus.emit(topic, data);
    }
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

#[derive(Deserialize)]
struct Request {
    #[serde(default)]
    id: Option<Value>,
    op: String,
    #[serde(default)]
    params: Value,
}

/// Read one line capped at `MAX_LINE_BYTES` so a misbehaving peer cannot exhaust memory.
pub async fn read_bounded_line<R: AsyncBufRead + Unpin>(reader: &mut R) -> Result<Option<String>> {
    let mut buf = Vec::new();
    let n = reader.take(MAX_LINE_BYTES as u64 + 1).read_until(b'\n', &mut buf).await?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > MAX_LINE_BYTES {
        anyhow::bail!("IPC line exceeded {MAX_LINE_BYTES} bytes");
    }
    let text = String::from_utf8(buf).map_err(|_| anyhow::anyhow!("IPC line is not valid UTF-8"))?;
    Ok(Some(text))
}

/// Serve a persistent NDJSON stream after `first_line` (starting with `{`) was already read.
pub async fn serve_stream(first_line: String, mut reader: BufReader<OwnedReadHalf>, mut writer: OwnedWriteHalf) {
    let (out_tx, mut out_rx) = mpsc::channel::<String>(256);
    let writer_task = tokio::task::spawn_local(async move {
        while let Some(mut line) = out_rx.recv().await {
            if !line.ends_with('\n') {
                line.push('\n');
            }
            if writer.write_all(line.as_bytes()).await.is_err() {
                break;
            }
        }
    });

    // Shared topic subscription filter for this connection.
    let topics = Arc::new(std::sync::Mutex::new(HashSet::<String>::new()));
    let push_task = BUS.get().map(|bus| {
        let mut rx = bus.subscribe();
        let tx = out_tx.clone();
        let topics = topics.clone();
        tokio::task::spawn_local(async move {
            loop {
                match rx.recv().await {
                    Ok(ev) => {
                        let wants = {
                            let set = topics.lock().unwrap();
                            set.contains("*") || set.contains(&ev.topic)
                        };
                        if wants && tx.try_send(ev.wire_line.clone()).is_err() {
                            // Slow subscriber; drop individual push rather than stalling the fleet.
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(dropped)) => {
                        let wants = !topics.lock().unwrap().is_empty();
                        if wants {
                            let msg = json!({
                                "event": "resync_required",
                                "ts_ms": now_ms(),
                                "data": {"dropped": dropped},
                            })
                            .to_string();
                            let _ = tx.try_send(msg);
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        })
    });

    let inflight_limit = Arc::new(Semaphore::new(MAX_CONCURRENT_RPCS));
    let mut next = Some(first_line);
    while let Some(raw) = next {
        let trimmed = raw.trim().to_string();
        if !trimmed.is_empty() {
            // Dispatch each RPC concurrently on the LocalSet so long-running ops (route_probe,
            // account_check, macro_run) never head-of-line block ping/cancel/stop/UI queries.
            let permit = match inflight_limit.clone().acquire_owned().await {
                Ok(p) => p,
                Err(_) => break,
            };
            let tx = out_tx.clone();
            let topics_ref = topics.clone();
            tokio::task::spawn_local(async move {
                let _permit = permit;
                let reply = dispatch_raw(&trimmed, &topics_ref).await;
                let _ = tx.send(reply.to_string()).await;
            });
        }
        next = match read_bounded_line(&mut reader).await {
            Ok(Some(line)) => Some(line),
            Ok(None) => None,
            Err(e) => {
                let err = json!({"id": Value::Null, "ok": false, "error": {"code": "bad_frame", "message": e.to_string()}});
                let _ = out_tx.send(err.to_string()).await;
                None
            }
        };
    }

    if let Some(t) = push_task {
        t.abort();
    }
    drop(out_tx);
    let _ = writer_task.await;
}

async fn dispatch_raw(raw: &str, topics: &std::sync::Mutex<HashSet<String>>) -> Value {
    let req: Request = match serde_json::from_str(raw) {
        Ok(r) => r,
        Err(e) => return err_reply(None, "invalid_json", &e.to_string()),
    };
    let id = req.id.clone();
    match dispatch_op(&req.op, &req.params, topics).await {
        Ok(result) => ok_reply(id, result),
        Err((code, msg)) => err_reply(id, code, &msg),
    }
}

fn ok_reply(id: Option<Value>, result: Value) -> Value {
    json!({
        "id": id.unwrap_or(Value::Null),
        "ok": true,
        "result": result,
    })
}

fn err_reply(id: Option<Value>, code: &str, message: &str) -> Value {
    json!({
        "id": id.unwrap_or(Value::Null),
        "ok": false,
        "error": {
            "code": code,
            "message": message,
        }
    })
}

async fn dispatch_op(op: &str, params: &Value, topics: &std::sync::Mutex<HashSet<String>>) -> std::result::Result<Value, (&'static str, String)> {
    match op {
        "hello" => {
            let client_ver = params.get("protocol").and_then(Value::as_u64).unwrap_or(PROTOCOL_VERSION as u64) as u32;
            if client_ver != PROTOCOL_VERSION {
                return Err(("unsupported_protocol", format!("expected protocol v{PROTOCOL_VERSION}, got v{client_ver}")));
            }
            Ok(crate::fleet::ipc_hello())
        }
        "ping" => Ok(json!({
            "pong": true,
            "uptime_secs": crate::fleet::uptime_secs(),
            "ts_ms": now_ms(),
        })),
        "subscribe" => {
            let list = params
                .get("topics")
                .and_then(Value::as_array)
                .ok_or(("bad_params", "subscribe requires topics: [string]".to_string()))?;
            let mut set = topics.lock().unwrap();
            set.clear();
            for item in list {
                if let Some(s) = item.as_str()
                    && !s.is_empty()
                {
                    set.insert(s.to_string());
                }
            }
            let subscribed: Vec<String> = set.iter().cloned().collect();
            Ok(json!({ "topics": subscribed }))
        }
        "state" => Ok(crate::fleet::state()),
        "activity" => {
            let category = params.get("category").and_then(Value::as_str).unwrap_or("all");
            if !matches!(category, "all" | "money" | "commands" | "payments" | "spawners") {
                return Err(("bad_params", format!("invalid activity category {category:?}")));
            }
            let worker = params.get("worker").and_then(Value::as_str);
            let before = params.get("before").and_then(Value::as_i64);
            if before.is_some_and(|b| b <= 0) {
                return Err(("bad_params", "before must be positive".into()));
            }
            let q = params.get("q").and_then(Value::as_str);
            Ok(crate::fleet::activity(category, worker, before, q))
        }
        "locate" => {
            let worker = params.get("worker").and_then(Value::as_str).ok_or(("bad_params", "locate requires worker".to_string()))?;
            crate::fleet::locate_json(worker).map_err(|e| ("locate_failed", format!("{e:#}")))
        }
        "command" => {
            let line = params.get("line").and_then(Value::as_str).ok_or(("bad_params", "command requires line".to_string()))?;
            let out = crate::fleet::command(line).await.map_err(|e| ("command_failed", format!("{e:#}")))?;
            Ok(json!({ "output": out }))
        }
        "exec" => {
            let worker = params.get("worker").and_then(Value::as_str).ok_or(("bad_params", "exec requires worker".to_string()))?;
            let cmd = params.get("command").and_then(Value::as_str).ok_or(("bad_params", "exec requires command".to_string()))?;
            let lines = crate::fleet::exec_lines(worker, cmd).await.map_err(|e| ("exec_failed", format!("{e:#}")))?;
            Ok(json!({ "worker": worker, "lines": lines }))
        }
        "complete" => {
            let worker = params.get("worker").and_then(Value::as_str).ok_or(("bad_params", "complete requires worker".to_string()))?;
            let text = params.get("text").and_then(Value::as_str).ok_or(("bad_params", "complete requires text".to_string()))?;
            let suggestions = crate::fleet::complete_list(worker, text).await.map_err(|e| ("complete_failed", format!("{e:#}")))?;
            Ok(json!({ "worker": worker, "suggestions": suggestions }))
        }
        "gateway_status" => Ok(crate::fleet::gateway_status()),
        "gateway_set_active" => {
            let policy: GatewayPolicy = serde_json::from_value(params.clone())
                .map_err(|e| ("bad_params", format!("invalid gateway policy: {e}")))?;
            crate::fleet::set_gateway_policy_checked(policy).await.map_err(|e| ("gateway_error", format!("{e:#}")))
        }
        "set_detached" => {
            let detached = params.get("detached").and_then(Value::as_bool).ok_or(("bad_params", "set_detached requires boolean detached".to_string()))?;
            crate::fleet::set_detached(detached);
            Ok(json!({ "detached": detached }))
        }
        // ---- Phase 2: Dynamic Routes & Egress History ----
        "route_list" => Ok(crate::account_ops::route_list()),
        "route_upsert" => crate::account_ops::route_upsert(params).await.map_err(|e| ("route_error", format!("{e:#}"))),
        "route_delete" => crate::account_ops::route_delete(params).map_err(|e| ("route_error", format!("{e:#}"))),
        "route_probe" => crate::account_ops::route_probe(params).await.map_err(|e| ("route_error", format!("{e:#}"))),
        "route_accept" => crate::account_ops::route_accept(params).await.map_err(|e| ("route_error", format!("{e:#}"))),
        "egress_history" => Ok(crate::account_ops::egress_history()),
        "egress_forget" => crate::account_ops::egress_forget(params).map_err(|e| ("route_error", format!("{e:#}"))),
        // ---- Phase 2: Unified Account Vault & In-Game Switching ----
        "account_list" => Ok(crate::account_ops::account_list()),
        "account_add_cracked" => crate::account_ops::account_add_cracked(params).map_err(|e| ("account_error", format!("{e:#}"))),
        "account_generate_cracked" => crate::account_ops::account_generate_cracked(params).map_err(|e| ("account_error", format!("{e:#}"))),
        "account_import_lines" => crate::account_ops::account_import_lines(params).map_err(|e| ("account_error", format!("{e:#}"))),
        "account_add_session" => crate::account_ops::account_add_session(params).await.map_err(|e| ("account_error", format!("{e:#}"))),
        "account_add_altening" => crate::account_ops::account_add_altening(params).await.map_err(|e| ("account_error", format!("{e:#}"))),
        "account_oauth_start" => crate::account_ops::account_oauth_start(params).await.map_err(|e| ("account_error", format!("{e:#}"))),
        "account_oauth_cancel" => crate::account_ops::account_oauth_cancel(params).map_err(|e| ("account_error", format!("{e:#}"))),
        "account_prism_discover" => Ok(crate::account_ops::account_prism_discover()),
        "account_prism_import" => crate::account_ops::account_prism_import(params).map_err(|e| ("account_error", format!("{e:#}"))),
        "account_modrinth_discover" => Ok(crate::account_ops::account_modrinth_discover()),
        "account_modrinth_import" => crate::account_ops::account_modrinth_import(params).map_err(|e| ("account_error", format!("{e:#}"))),
        "account_remove" => crate::account_ops::account_remove(params).map_err(|e| ("account_error", format!("{e:#}"))),
        "account_rename" => crate::account_ops::account_rename(params).map_err(|e| ("account_error", format!("{e:#}"))),
        "account_check" => crate::account_ops::account_check(params).await.map_err(|e| ("account_error", format!("{e:#}"))),
        "account_clear_expired" => Ok(crate::account_ops::account_clear_expired()),
        "account_set_pin" => crate::account_ops::account_set_pin(params).await.map_err(|e| ("pin_error", format!("{e:#}"))),
        "account_claim_manual" => crate::account_ops::account_claim_manual(params).await.map_err(|e| ("claim_error", format!("{e:#}"))),
        "account_release_manual" => crate::account_ops::account_release_manual(params).await.map_err(|e| ("claim_error", format!("{e:#}"))),
        "account_export_token" => crate::account_ops::account_export_token(params).map_err(|e| ("account_error", format!("{e:#}"))),
        // ---- Phase 3: Multi Profiles, Dynamic Fleet Console, Chat & Diagnostics ----
        "profile_list" => Ok(crate::multi_ops::profile_list()),
        "profile_upsert" => crate::multi_ops::profile_upsert(params).map_err(|e| ("profile_error", format!("{e:#}"))),
        "profile_delete" => crate::multi_ops::profile_delete(params).map_err(|e| ("profile_error", format!("{e:#}"))),
        "multi_roster" => Ok(crate::multi_ops::multi_roster()),
        "multi_start" => crate::multi_ops::multi_start(params).await.map_err(|e| ("multi_error", format!("{e:#}"))),
        "multi_stop" => Ok(crate::multi_ops::multi_stop(params)),
        "multi_bot_disconnect" => crate::multi_ops::multi_bot_disconnect(params).map_err(|e| ("multi_error", format!("{e:#}"))),
        "multi_bot_reconnect" => crate::multi_ops::multi_bot_reconnect(params).await.map_err(|e| ("multi_error", format!("{e:#}"))),
        "multi_broadcast" => crate::multi_ops::multi_broadcast(params).await.map_err(|e| ("multi_error", format!("{e:#}"))),
        "multi_chat_history" => Ok(crate::multi_ops::multi_chat_history(params)),
        "multi_probe_routes" => Ok(crate::multi_ops::multi_probe_routes().await),
        "multi_diagnostics" => Ok(crate::multi_ops::multi_diagnostics(params)),
        // ---- Phase 4: Remote Bot GUI & Synchronized Shared GUI ----
        "gui_state" => crate::gui_ops::gui_state(params).map_err(|e| ("gui_error", format!("{e:#}"))),
        "gui_click" => crate::gui_ops::gui_click(params).map_err(|e| ("gui_error", format!("{e:#}"))),
        "gui_button" => crate::gui_ops::gui_button(params).map_err(|e| ("gui_error", format!("{e:#}"))),
        "gui_rename" => crate::gui_ops::gui_rename(params).map_err(|e| ("gui_error", format!("{e:#}"))),
        "gui_beacon" => crate::gui_ops::gui_beacon(params).map_err(|e| ("gui_error", format!("{e:#}"))),
        "gui_trade" => crate::gui_ops::gui_trade(params).map_err(|e| ("gui_error", format!("{e:#}"))),
        "gui_close" => crate::gui_ops::gui_close(params).map_err(|e| ("gui_error", format!("{e:#}"))),
        "gui_hotbar" => crate::gui_ops::gui_hotbar(params).map_err(|e| ("gui_error", format!("{e:#}"))),
        "gui_use_held" => crate::gui_ops::gui_use_held(params).map_err(|e| ("gui_error", format!("{e:#}"))),
        // ---- Phase 5: Auto-Login, Auto-Accept/Responders, Packet Policy, Quick Actions & Map Viewer ----
        "profile_update_policy" => crate::policy_ops::profile_update_policy(params).map_err(|e| ("policy_error", format!("{e:#}"))),
        "multi_arm_auto_accept" => crate::policy_ops::multi_arm_auto_accept(params).map_err(|e| ("policy_error", format!("{e:#}"))),
        "multi_policy_status" => Ok(crate::policy_ops::multi_policy_status()),
        "multi_login_prompts" => Ok(crate::policy_ops::multi_login_prompts()),
        "multi_submit_login_password" => crate::policy_ops::multi_submit_login_password(params).map_err(|e| ("policy_error", format!("{e:#}"))),
        "multi_quick_action" => crate::policy_ops::multi_quick_action(params).await.map_err(|e| ("policy_error", format!("{e:#}"))),
        "multi_map_list" => Ok(crate::policy_ops::multi_map_list()),
        "multi_map_get" => crate::policy_ops::multi_map_get(params).map_err(|e| ("policy_error", format!("{e:#}"))),
        "multi_map_clear" => Ok(crate::policy_ops::multi_map_clear(params)),
        // ---- Phase 6: Tazzyronth Automation Suite (Spawners, Tasks, Proximity, Economy) ----
        "task_list" => Ok(crate::automation_ops::task_list()),
        "task_upsert" => crate::automation_ops::task_upsert(params).map_err(|e| ("task_error", format!("{e:#}"))),
        "task_delete" => crate::automation_ops::task_delete(params).map_err(|e| ("task_error", format!("{e:#}"))),
        "task_start" => crate::automation_ops::task_start(params).map_err(|e| ("task_error", format!("{e:#}"))),
        "task_stop" => crate::automation_ops::task_stop(params).map_err(|e| ("task_error", format!("{e:#}"))),
        "farm_list" => Ok(crate::automation_ops::farm_list()),
        "farm_action" => crate::automation_ops::farm_action(params).await.map_err(|e| ("farm_error", format!("{e:#}"))),
        "farm_fixture" => crate::automation_ops::farm_fixture(params).map_err(|e| ("farm_error", format!("{e:#}"))),
        "proximity_snapshot" => Ok(crate::automation_ops::proximity_snapshot()),
        "economy_summary" => Ok(crate::automation_ops::economy_summary()),
        "alert_test" => Ok(crate::automation_ops::alert_test(params)),
        // ---- Phase 7: Rust Headless Macro Engine ----
        "macro_run" => crate::macro_ops::macro_run(params).await.map_err(|e| ("macro_error", format!("{e:#}"))),
        "macro_cancel" => Ok(crate::macro_ops::macro_cancel(params)),
        "macro_status" => Ok(crate::macro_ops::macro_status(params)),
        // ---- Phase 8: In-World POV / Pilot Mode ----
        "pilot_start" => crate::pilot_ops::pilot_start(params).map_err(|e| ("pilot_error", format!("{e:#}"))),
        "pilot_stop" => crate::pilot_ops::pilot_stop(params).map_err(|e| ("pilot_error", format!("{e:#}"))),
        "pilot_input" => crate::pilot_ops::pilot_input(params).map_err(|e| ("pilot_error", format!("{e:#}"))),
        "pilot_action" => crate::pilot_ops::pilot_action(params).map_err(|e| ("pilot_error", format!("{e:#}"))),
        "pilot_entities" => crate::pilot_ops::pilot_entities(params).map_err(|e| ("pilot_error", format!("{e:#}"))),
        "pilot_status" => Ok(crate::pilot_ops::pilot_status()),
        other => Err(("unknown_op", format!("unknown IPC op {other:?}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_bus_delivers_sequenced_ndjson_frames() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        bus.emit("chat", json!({"worker": "alt-01", "line": "hello"}));
        let ev = rx.try_recv().unwrap();
        assert_eq!(ev.topic, "chat");
        let parsed: Value = serde_json::from_str(&ev.wire_line).unwrap();
        assert_eq!(parsed["event"], "chat");
        assert_eq!(parsed["seq"], 1);
        assert_eq!(parsed["data"]["worker"], "alt-01");
        assert!(parsed["ts_ms"].as_i64().unwrap() > 0);
    }

    #[tokio::test]
    async fn bounded_line_reader_rejects_oversized_frames() {
        let big = vec![b'a'; MAX_LINE_BYTES + 10];
        let mut reader = BufReader::new(&big[..]);
        let err = read_bounded_line(&mut reader).await.unwrap_err().to_string();
        assert!(err.contains("exceeded"), "{err}");

        let ok = b"{\"op\":\"ping\"}\n";
        let mut reader = BufReader::new(&ok[..]);
        assert_eq!(read_bounded_line(&mut reader).await.unwrap().as_deref(), Some("{\"op\":\"ping\"}\n"));
    }
}
