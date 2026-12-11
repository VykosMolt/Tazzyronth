//! The control socket, the gateway selector and the operator command dispatch.
use super::*;

pub(super) async fn control_loop() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let path = &ctx().cfg.socket;
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path).with_context(|| format!("binding {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("setting 0600 on {}", path.display()))?;
    loop {
        let (stream, _) = listener.accept().await?;
        if let Err(e) = crate::gateway::verify_peer_uid(&stream) {
            tracing::warn!("rejected control socket peer: {e:#}");
            continue;
        }
        spawn_local(async move {
            let (r, mut w) = stream.into_split();
            let mut reader = BufReader::new(r);
            match crate::ipc::read_bounded_line(&mut reader).await {
                Ok(Some(line)) if line.trim_start().starts_with('{') => {
                    crate::ipc::serve_stream(line, reader, w).await;
                }
                Ok(Some(line)) => {
                    // Only the line ending goes: a trailing space matters to `complete` ("rtp " asks for rtp's arguments).
                    let out = command(line.trim_end_matches(['\r', '\n']).trim_start()).await.unwrap_or_else(|e| format!("error: {e:#}"));
                    let _ = w.write_all(out.trim_end().as_bytes()).await;
                    let _ = w.write_all(b"\n").await;
                }
                Ok(None) => {}
                Err(e) => {
                    let _ = w.write_all(format!("error: {e:#}\n").as_bytes()).await;
                }
            }
        });
    }
}

pub(super) fn gateway_decider() -> crate::gateway::DecisionFn {
    Arc::new(|selector: String| {
        Box::pin(async move { evaluate_gateway_selector(&selector).await })
    })
}

pub(super) async fn evaluate_gateway_selector(selector: &str) -> crate::gateway::UpstreamDecision {
    use crate::gateway::{GatewayPolicy, UpstreamDecision};
    let c = ctx();
    let (policy, start_pgen) = if selector.is_empty() || selector == "active" || selector == "http" || selector == "pack" || selector.starts_with("pack:") {
        // Atomically snapshot active account, gateway policy, and `policy_gen`, verifying persisted DB
        // pin/route still matches (`A-R7-M1`, `A-R8-M4`).
        let active = c.active_account.lock().unwrap();
        let pol = c.gateway.policy();
        let pgen = c.gateway.policy_gen();
        if let Err(e) = ensure_gateway_policy_allowed_for_active_id(active.as_deref(), &pol) {
            return UpstreamDecision::Deny { reason: format!("{e:#}") };
        }
        (pol, Some(pgen))
    } else if let Some(route_id) = selector.strip_prefix("route:") {
        (GatewayPolicy::Route { route_id: route_id.to_string(), strict_pin: true, account_id: None }, None)
    } else if let Some(player) = selector.strip_prefix("account:") {
        match c.cfg.client_route(player).or_else(|| c.cfg.client_route_by_uuid(player)) {
            Some(r) => (GatewayPolicy::Route { route_id: r.id.clone(), strict_pin: true, account_id: Some(player.to_string()) }, None),
            None => return UpstreamDecision::Deny { reason: format!("no route configured for account {player}") },
        }
    } else {
        return UpstreamDecision::Deny { reason: format!("invalid gateway selector {selector:?}") };
    };

    match policy {
        GatewayPolicy::Direct => UpstreamDecision::Direct,
        GatewayPolicy::Route { route_id, strict_pin, account_id } => {
            if !c.cfg.preflight_cmd.is_empty() {
                if c.preflight_at.lock().unwrap().is_none_or(|t| t.elapsed() > FRESH) {
                    check_preflight().await;
                }
                if !c.preflight_ok.load(Ordering::SeqCst) {
                    return UpstreamDecision::Deny { reason: "network preflight failed".into() };
                }
                if start_pgen.is_some_and(|g| c.gateway.policy_gen() != g) {
                    return UpstreamDecision::Deny { reason: "gateway policy changed during preflight check".into() };
                }
            }
            let Some(route) = find_route(&route_id) else {
                return UpstreamDecision::Deny { reason: format!("unknown route {route_id}") };
            };
            let initial_hash = proxy_url_hash(route.proxy.as_deref());
            let stale = c.routes.lock().unwrap().get(&route_id).is_none_or(|rt| {
                !rt.checked
                    || rt.checked_at.is_none_or(|t| t.elapsed() > FRESH)
                    || (rt.ok && (rt.verified_proxy_hash != initial_hash || (route.proxy.is_some() && rt.proxy.is_none())))
            });
            let recheck_ok = if stale { check_route(&route).await } else { true };
            if start_pgen.is_some_and(|g| c.gateway.policy_gen() != g) {
                return UpstreamDecision::Deny { reason: "gateway policy changed during route verification".into() };
            }
            // Re-fetch live route config AFTER awaiting `check_route` so proxy credentials and
            // resolved `SocketAddr` cannot split-brain across a concurrent `route_upsert`.
            let Some(route) = find_route(&route_id) else {
                return UpstreamDecision::Deny { reason: format!("route {route_id} was removed") };
            };
            let Some(rt) = c.routes.lock().unwrap().get(&route_id).cloned() else {
                return UpstreamDecision::Deny { reason: format!("route {route_id} was removed") };
            };
            if !rt.checked || rt.checked_at.is_none() {
                return UpstreamDecision::Deny { reason: format!("route {route_id} verification invalidated; retry") };
            }
            let expected_hash = proxy_url_hash(route.proxy.as_deref());
            let hash_matches = rt.verified_proxy_hash == expected_hash;
            let rt_verified = recheck_ok && rt.ok && hash_matches && (route.proxy.is_none() || rt.proxy.is_some());
            if !rt_verified && (strict_pin || route.expect.is_some() || route.proxy.is_some() || !route.allow_any_client_ip) {
                let reason = if !rt.problem.is_empty() {
                    format!("route {route_id}: {}", rt.problem)
                } else if !hash_matches {
                    format!("route {route_id} proxy configuration changed during verification")
                } else {
                    format!("route {route_id} failed its health/pin check")
                };
                return UpstreamDecision::Deny { reason };
            }
            if strict_pin {
                if !route.has_egress_check() || rt.egress.is_empty() {
                    return UpstreamDecision::Deny {
                        reason: format!("strict_pin on route {route_id} requires verified egress IP"),
                    };
                }
                if c.cfg.unique_egress
                    && let Some(ref acc_id) = account_id
                {
                    let is_account_selector = selector.starts_with("account:");
                    let owner: Option<String> = c
                        .db
                        .get_vault_account(acc_id)
                        .map(|r| crate::account_ops::canonical_egress_owner(&r))
                        .or_else(|| {
                            c.cfg
                                .workers
                                .iter()
                                .find(|w| {
                                    w.player().eq_ignore_ascii_case(acc_id)
                                        || w.id.eq_ignore_ascii_case(acc_id)
                                        || w.account
                                            .strip_prefix("prism:")
                                            .or_else(|| w.account.strip_prefix("modrinth:"))
                                            .is_some_and(|p| p.replace('-', "").eq_ignore_ascii_case(&acc_id.replace('-', "")))
                                })
                                .and_then(|w| {
                                    let loaded_uuid = try_with_worker(&w.id, |rt| rt.account.as_ref().map(|a| a.uuid().simple().to_string()))
                                        .flatten()
                                        .or_else(|| c.db.account_uuid(&w.account));
                                    let canon = canonical_worker_egress_owner(w, loaded_uuid.as_deref());
                                    canon.starts_with("uuid:").then_some(canon)
                                })
                        })
                        .or_else(|| {
                            if !is_account_selector {
                                return None;
                            }
                            let compact: String = acc_id.chars().filter(|ch| *ch != '-').collect::<String>().to_ascii_lowercase();
                            (compact.len() == 32 && compact.bytes().all(|b| b.is_ascii_hexdigit()))
                                .then(|| format!("uuid:{compact}"))
                        });
                    let Some(owner) = owner.filter(|o| o.starts_with("uuid:") || o.starts_with("vault:")) else {
                        return UpstreamDecision::Deny {
                            reason: format!("route {route_id}: canonical UUID unavailable for account {acc_id} under unique_egress"),
                        };
                    };
                    // Verify `policy_gen` + `invalidate_gen` and claim atomically under `c.routes`
                    // (`routes -> db` leaf order) so concurrent policy switches or `egress_forget`
                    // cannot be undone by a stale dial snapshot (`A-R7-M3`, `A-R8-M4`).
                    let claim_res = {
                        let rts = c.routes.lock().unwrap();
                        if start_pgen.is_some_and(|g| c.gateway.policy_gen() != g) {
                            Err("gateway policy changed during route authorization".to_string())
                        } else {
                            match rts.get(&route_id) {
                                Some(cur)
                                    if cur.invalidate_gen == rt.invalidate_gen
                                        && cur.checked
                                        && cur.checked_at.is_some()
                                        && cur.ok
                                        && cur.egress == rt.egress =>
                                {
                                    c.db.claim_egress_checked(
                                        &cur.egress,
                                        &owner,
                                        c.cfg.unique_egress_v4_prefix,
                                        c.cfg.unique_egress_v6_prefix,
                                    )
                                    .map_err(|conflict| format!("route {route_id} egress conflict: {}", conflict.reason()))
                                }
                                _ => Err(format!("route {route_id} verification invalidated; retry")),
                            }
                        }
                    };
                    if let Err(reason) = claim_res {
                        return UpstreamDecision::Deny { reason };
                    }
                }
            }
            match (route.parsed_proxy(), rt.proxy) {
                (Ok(Some(proxy)), Some(addr)) if hash_matches => {
                    UpstreamDecision::Proxy { route_id, proxy, resolved: Some(addr) }
                }
                (Ok(Some(_)), _) => UpstreamDecision::Deny {
                    reason: format!("route {route_id} proxy address not verified for current configuration"),
                },
                (Ok(None), _) => UpstreamDecision::HostRoute { route_id },
                (Err(e), _) => UpstreamDecision::Deny { reason: format!("route {route_id} invalid proxy: {e}") },
            }
        }
    }
}

pub(super) fn ensure_gateway_policy_allowed_for_active_id(active_id: Option<&str>, policy: &crate::gateway::GatewayPolicy) -> Result<()> {
    let c = ctx();
    let Some(acc_id) = active_id else {
        return Ok(());
    };
    let Some(row) = c.db.get_vault_account(acc_id) else {
        bail!("active account {acc_id} no longer exists in vault; call account_release_manual first");
    };
    match row.pin_mode.as_str() {
        "off" => Ok(()),
        "strict_pin" => {
            let ok = matches!(
                policy,
                crate::gateway::GatewayPolicy::Route { route_id, strict_pin: true, account_id }
                    if row.route_id.as_deref() == Some(route_id.as_str())
                        && account_id.as_deref() == Some(acc_id)
            );
            ensure!(
                ok,
                "active account {} requires strict_pin on route {:?} bound to account_id={acc_id}; use account_set_pin or account_release_manual first",
                row.username,
                row.route_id
            );
            Ok(())
        }
        "proxy" => {
            let ok = matches!(
                policy,
                crate::gateway::GatewayPolicy::Route { route_id, account_id, .. }
                    if row.route_id.as_deref() == Some(route_id.as_str())
                        && account_id.as_deref() == Some(acc_id)
            );
            ensure!(
                ok,
                "active account {} requires proxy route {:?} bound to account_id={acc_id}; use account_set_pin or account_release_manual first",
                row.username,
                row.route_id
            );
            Ok(())
        }
        other => bail!("active account {} has unrecognized pin_mode {other:?}; refusing gateway override", row.username),
    }
}

/// IPC-safe `gateway_set_active` entrypoint: validates policy against the active account's persisted
/// DB `(pin_mode, route_id, account_id)` both BEFORE any async probe and atomically under
/// `c.active_account` when committing `c.gateway.set_policy(policy)` (zero async TOCTOU).
pub async fn set_gateway_policy_checked(policy: crate::gateway::GatewayPolicy) -> Result<Value> {
    let c = ctx();
    {
        let active = c.active_account.lock().unwrap();
        ensure_gateway_policy_allowed_for_active_id(active.as_deref(), &policy)?;
    }
    if let crate::gateway::GatewayPolicy::Route { ref route_id, .. } = policy {
        let route = find_route(route_id).with_context(|| format!("unknown route {route_id}"))?;
        let unchecked = c.routes.lock().unwrap().get(route_id).is_none_or(|rt| !rt.checked || rt.checked_at.is_none());
        if unchecked {
            if !c.cfg.preflight_cmd.is_empty() && !check_preflight().await {
                bail!("network preflight failed; refusing route probe for {route_id}");
            }
            check_route(&route).await;
        }
    }
    {
        // Lock order: `active_account` -> `{db, gateway.active_policy, gateway.tunnels}` (matches `account_remove`).
        let active = c.active_account.lock().unwrap();
        ensure_gateway_policy_allowed_for_active_id(active.as_deref(), &policy)?;
        if let crate::gateway::GatewayPolicy::Route { ref route_id, .. } = policy {
            ensure!(find_route(route_id).is_some(), "route {route_id} was deleted during verification");
        }
        c.gateway.set_policy(policy);
    }
    let st = gateway_status();
    crate::ipc::emit_if_ready("gateway", json!({"event": "policy_changed", "status": st}));
    Ok(st)
}

pub fn gateway_status() -> Value {
    let c = ctx();
    // Snapshot active account, persisted DB row, status JSON, and policy atomically under `c.active_account`
    // (`active_account -> {db, gateway}`), dropping it before reading `c.routes` to avoid torn telemetry (`A-R7-L4`).
    let (active_account_id, active_row, mut base, policy) = {
        let active = c.active_account.lock().unwrap();
        let active_id = active.clone();
        let active_row = active_id.as_deref().and_then(|id| c.db.get_vault_account(id));
        let base = c.gateway.status_json();
        let policy = c.gateway.policy();
        (active_id, active_row, base, policy)
    };
    let active_account_pin_mode = active_row.as_ref().map(|a| a.pin_mode.clone());
    let active_account_route_id = active_row.as_ref().and_then(|a| a.route_id.clone());
    if let Some(obj) = base.as_object_mut() {
        obj.insert("active_account_id".into(), active_account_id.map(Value::String).unwrap_or(Value::Null));
        obj.insert("active_account_pin_mode".into(), active_account_pin_mode.map(Value::String).unwrap_or(Value::Null));
        obj.insert("active_account_route_id".into(), active_account_route_id.map(Value::String).unwrap_or(Value::Null));
    }
    if let crate::gateway::GatewayPolicy::Route { route_id, .. } = policy {
        let rt_info = find_route(&route_id).map(|r| {
            let rt = c.routes.lock().unwrap().get(&r.id).cloned();
            let pinned = r.pinned_label(c.db.pinned_egress(&r.id).as_deref());
            json!({
                "id": r.id,
                "via": r.redacted_proxy(),
                "ok": rt.as_ref().is_some_and(|x| x.ok),
                "checked": rt.as_ref().is_some_and(|x| x.checked),
                "egress": rt.as_ref().map(|x| x.egress.as_str()).unwrap_or(""),
                "pinned": pinned,
                "problem": rt.as_ref().map(|x| x.problem.as_str()).unwrap_or(""),
            })
        });
        if let Some(obj) = base.as_object_mut() {
            obj.insert("route".into(), rt_info.unwrap_or(Value::Null));
        }
    }
    base
}

/// Probe a route outside `c.active_account` if it has not yet been checked (or was invalidated).
/// Callers must commit `c.gateway.set_policy(...)` atomically under `c.active_account` afterward
/// after re-reading the fresh DB account row so concurrent claims/releases cannot TOCTOU.
pub async fn probe_route_if_unchecked_for_gateway(route_id: &str) -> Result<()> {
    let c = ctx();
    let route = find_route(route_id).with_context(|| format!("unknown route {route_id}"))?;
    let unchecked = c.routes.lock().unwrap().get(route_id).is_none_or(|rt| !rt.checked || rt.checked_at.is_none());
    if unchecked && (c.cfg.preflight_cmd.is_empty() || check_preflight().await) {
        check_route(&route).await;
    }
    Ok(())
}

pub fn ipc_hello() -> Value {
    let c = ctx();
    json!({
        "protocol": crate::ipc::PROTOCOL_VERSION,
        "version": env!("CARGO_PKG_VERSION"),
        "mc": "26.3",
        "pid": std::process::id(),
        "detached": is_detached(),
        "socket": c.cfg.socket.display().to_string(),
        "gateway_socket": c.cfg.gateway_socket.display().to_string(),
        "gateway_token": c.gateway.token,
        "gateway": gateway_status(),
        "state": state(),
    })
}

pub async fn complete_list(w: &str, text: &str) -> Result<Vec<String>> {
    ensure!(ctx().workers.lock().unwrap().contains_key(w), "unknown worker {w}");
    let bot = with_worker(w, |rt| rt.bot.clone().filter(|_| rt.connected)).with_context(|| format!("{w} is not connected"))?;
    let id = (SUGGEST_IDS.fetch_add(1, Ordering::Relaxed) % u32::MAX as u64) as u32 + 1;
    let command = format!("/{}", text.trim_start().trim_start_matches('/'));
    bot.write_packet(azalea::protocol::packets::game::ServerboundCommandSuggestion { id, command: command.clone() });
    let answered = wait_until(Duration::from_secs(3), || with_worker(w, |rt| rt.suggestions.as_ref().is_some_and(|(i, _)| *i == id))).await;
    ensure!(answered, "{w}: no answer to {command:?} within 3 s");
    Ok(with_worker(w, |rt| rt.suggestions.take().map(|(_, l)| l).unwrap_or_default()))
}

pub async fn exec_lines(w: &str, text: &str) -> Result<Vec<String>> {
    ensure!(ctx().workers.lock().unwrap().contains_key(w), "unknown worker {w}");
    let (bot, busy) = with_worker(w, |rt| (rt.bot.clone().filter(|_| rt.connected), rt.busy.clone()));
    let bot = bot.with_context(|| format!("{w} is not connected"))?;
    let _busy = timeout(Duration::from_secs(30), busy.lock()).await.with_context(|| format!("{w} is busy with a menu"))?;
    let before = with_worker(w, |rt| {
        rt.last_command = Some((format!("/{}", text.trim_start_matches('/')), Instant::now()));
        rt.chat_seen
    });
    bot.write_command_packet(text.strip_prefix('/').unwrap_or(text));
    sleep(Duration::from_secs(2)).await;
    let (seen, chat) = with_worker(w, |rt| (rt.chat_seen, rt.chat.clone()));
    let new = (seen - before).min(chat.len() as u64) as usize;
    Ok(chat.iter().skip(chat.len() - new).cloned().collect())
}

pub fn locate_json(w: &str) -> Result<Value> {
    ensure!(ctx().workers.lock().unwrap().contains_key(w), "unknown worker {w}");
    let (bot, connected, since, chat, sidebar, sneak, interacting, rt_crouching) = with_worker(w, |rt| {
        (rt.bot.clone(), rt.connected, rt.since, rt.chat.clone(), rt.sidebar.clone(), rt.sneak, rt.interacting, rt.crouching)
    });
    let bot = bot.filter(|_| connected).with_context(|| format!("worker {w} is not connected"))?;
    let world_name = bot.world_name()?.0.to_string();
    let pos = bot.position()?;
    let eye = bot.eye_position()?;
    let look = bot.component::<azalea::entity::LookDirection>().ok().map(|l| (l.y_rot(), l.x_rot()));
    let held_slot = bot.selected_hotbar_slot().ok();
    let held = bot.get_held_item().ok();
    let hotbar: Vec<Value> = bot
        .menu()
        .ok()
        .map(|m| {
            let slots = m.slots();
            (36..45)
                .filter_map(|i| {
                    let s = slots.get(i).filter(|s| s.is_present())?;
                    Some(json!({"hotbar_index": i - 36, "slot": i, "item": format!("{:?}", s.kind()), "count": s.count()}))
                })
                .collect()
        })
        .unwrap_or_default();
    let mut sidebar_lines: Vec<Value> = sidebar.into_iter().map(|(k, v)| json!({"key": k, "text": v})).collect();
    sidebar_lines.sort_by(|a, b| a["key"].as_str().cmp(&b["key"].as_str()));
    Ok(json!({
        "worker": w,
        "connected_secs": since.map(|t| t.elapsed().as_secs()),
        "world": world_name,
        "pos": [pos.x, pos.y, pos.z],
        "eye": [eye.x, eye.y, eye.z],
        "look": look.map(|(yaw, pitch)| json!({"yaw": yaw, "pitch": pitch})),
        "sneak": {"toggle": sneak, "interacting": interacting, "crouching": rt_crouching},
        "held_slot": held_slot,
        "held": held.filter(|s| s.is_present()).map(|s| json!({"item": format!("{:?}", s.kind()), "count": s.count()})),
        "hotbar": hotbar,
        "sidebar": sidebar_lines,
        "chat": chat.into_iter().collect::<Vec<_>>(),
    }))
}

pub(super) const HELP: &str = "commands: status | top | server [address] | restart [worker] | shutdown | farms | routes | guard | refresh [worker] | incidents | log [lines] | forget-egress <address> | pause <worker> | resume <worker> | takeover <worker> | \
release <worker> [--force] | exec <worker> <command> | complete <worker> <text> | sneak <worker> [on|off] | locate <worker> | pin|unpin <worker or player> | probe [list|run <worker> ...|stop] | collect <farm> [--in <dur>] | inspect <farm> | approve <farm> [--reset] | accept-route <route> | set-route <worker> <route, relay or proxy> | close <incident key> | \
critical <message> | backup <path>";

pub async fn command(line: &str) -> Result<String> {
    let c = ctx();
    let mut parts = line.split_whitespace();
    let (cmd, arg, extra) = (parts.next().unwrap_or(""), parts.next(), parts.next());
    let worker = || -> Result<&str> {
        let w = arg.context("which worker?")?;
        ensure!(c.cfg.workers.iter().any(|x| x.id == w), "unknown worker {w}");
        Ok(w)
    };
    let farm = || -> Result<&Farm> {
        let f = arg.context("which farm?")?;
        c.cfg.farms.iter().find(|x| x.id == f).with_context(|| format!("unknown farm {f}"))
    };
    let reading = matches!(cmd, "status" | "top" | "farms" | "routes" | "guard" | "incidents" | "log") || (cmd == "probe" && matches!(arg, None | Some("status" | "list")));
    if !reading {
        let target = match cmd {
            "pause" | "stop" | "resume" | "start" | "restart" | "set-route" | "takeover" | "release" | "exec" | "complete" | "sneak" | "locate" | "refresh" => worker().ok(),
            "collect" | "inspect" | "approve" => farm().ok().map(|f| f.worker.as_str()),
            _ => None,
        };
        c.db.log(target, None, &Msg::Command { line: &loggable(line) });
    }
    Ok(match cmd {
        "status" => status(),
        "top" => top(),
        // Failure injection for the test, debug builds only: what any internal fault looks like.
        "panic" if cfg!(debug_assertions) => panic!("injected by the panic command"),
        // With a worker: drop its connection and join again. Without: restart the daemon itself.
        "restart" => match arg {
            Some(_) => {
                let w = worker()?;
                ensure!(with_worker(w, |rt| rt.mode) == Mode::Active, "{w} is not active; use resume or release");
                stop(w, "restart requested");
                wait_until(Duration::from_secs(5), || !with_worker(w, |rt| rt.connected)).await;
                with_worker(w, WorkerRt::fresh);
                clear(&format!("health:crashloop:{w}"), format!("{w} restarted by operator"));
                format!("{w} restarted")
            }
            None => {
                leave(true);
                "restarting the daemon".into()
            }
        },
        "shutdown" => {
            leave(false);
            "shutting down".into()
        }
        "farms" => farms(),
        "routes" => routes(),
        "server" => match arg {
            None => match resolved_socket() {
                Some(sock) => format!("server: {} -> {}", server(), format_resolved(sock)),
                None => format!("server: {}", server()),
            },
            Some(address) => set_server(address).await?,
        },
        "guard" => guard_report(),
        "refresh" => {
            if let Some(w) = arg {
                ensure!(c.cfg.workers.iter().any(|x| x.id == w), "unknown worker {w}");
            }
            refresh_tokens(arg).await
        }
        "close" => {
            let key = line.strip_prefix("close").unwrap_or_default().trim();
            ensure!(!key.is_empty(), "close <incident key> (the keys are in: incidents)");
            ensure!(c.db.open_incidents().iter().any(|(k, ..)| k == key), "no open incident {key}");
            drop_incident(key);
            format!("incident {key} closed; it opens again the next time that problem starts")
        }
        "forget-egress" => {
            let address = line.strip_prefix("forget-egress").unwrap_or_default().trim();
            ensure!(!address.is_empty(), "forget-egress <address>");
            ensure!(forget_egress_atomic(address), "{address} is not on record");
            format!("{address} can be used by any account again")
        }
        "incidents" => {
            let v = c.db.open_incidents();
            if v.is_empty() {
                "no open incidents".into()
            } else {
                v.iter().map(|(key, level, at, detail)| format!("{level:<8} {} ago  {key}  {detail}", span(now_ms() - at))).collect::<Vec<_>>().join("\n")
            }
        }
        "log" => {
            let n = arg.map_or(Ok(30), str::parse).context("log [lines]")?;
            let mut rows = c.db.recent_events(n);
            rows.reverse();
            rows.iter().map(|(at, w, kind, body)| format!("{}  {:<10} {}", clock(*at), w.as_deref().unwrap_or("-"), describe(kind, body))).collect::<Vec<_>>().join("\n")
        }
        "pause" | "stop" => {
            let w = worker()?;
            ensure!(with_worker(w, |rt| rt.mode) != Mode::Manual, "{w} is under manual control; use release");
            pause(w, "paused by operator");
            format!("{w} paused")
        }
        "resume" | "start" => {
            let w = worker()?;
            ensure!(with_worker(w, |rt| rt.mode) != Mode::Manual, "{w} is under manual control; use release");
            resume(w, format!("{w} resumed by operator"));
            format!("{w} resumed")
        }
        "set-route" => {
            let w = c.cfg.worker(worker()?);
            let reply = crate::relays::set_route(w, extra.context("set-route <worker> <route, relay or proxy>")?).await?;
            leave(true);
            reply
        }
        "takeover" => takeover(worker()?).await?,
        "release" => release(worker()?, extra == Some("--force")).await?,
        "sneak" => set_sneak(worker()?, extra)?,
        "collect" => {
            let f = farm()?;
            let fourth = parts.next();
            let rest = parts.next();
            match (extra, fourth, rest) {
                (None, None, None) => {
                    c.db.farm_reset(&f.id, true);
                    // The operator has taken it in hand; if it fails again, that must be able to alert again.
                    clear(&format!("health:operator:{}", f.id), format!("farm {} queued again by operator", f.id));
                    format!("farm {} queued", f.id)
                }
                (Some("--in" | "in"), Some(dur), None) => {
                    let delay_ms = parse_duration_ms(dur)?;
                    c.db.farm_schedule(&f.id, now_ms() + delay_ms);
                    clear(&format!("health:operator:{}", f.id), format!("farm {} scheduled by operator", f.id));
                    drop_incident(&format!("health:overdue:{}", f.id));
                    format!("farm {} scheduled in {}", f.id, span(delay_ms))
                }
                _ => bail!("usage: collect <farm> [--in <duration>]"),
            }
        }
        "inspect" => record(farm()?, false, false).await?,
        "approve" => record(farm()?, true, extra == Some("--reset")).await?,
        "accept-route" => {
            let r = arg.context("which route?")?;
            ensure!(c.cfg.routes.iter().any(|x| x.id == r), "unknown route {r}");
            clear_route_pin_atomic(r);
            check_routes().await;
            format!("route {r}: pinned egress cleared and re-checked\n{}", routes())
        }
        "critical" => {
            let text = line.strip_prefix("critical").unwrap_or_default().trim();
            ensure!(!text.is_empty(), "critical <message>");
            alert("CRITICAL", format!("raised by operator: {text}"), vec![]);
            "critical alert sent".into()
        }
        "backup" => {
            c.db.backup(arg.context("backup <path>")?)?;
            "backup written".into()
        }
        "locate" => locate_worker(worker()?)?,
        "probe" => crate::relays::command(&line.split_whitespace().skip(1).collect::<Vec<_>>())?,
        "pin" => set_pinned(arg.context("pin <worker or player>")?, true)?,
        "unpin" => set_pinned(arg.context("unpin <worker or player>")?, false)?,
        "complete" => {
            let w = worker()?;
            let text = line.splitn(3, char::is_whitespace).nth(2).unwrap_or_default();
            ensure!(!text.trim().is_empty(), "complete <worker> <command text>, e.g. complete alt-01 rtp ");
            complete(w, text).await?
        }
        "exec" => {
            let w = worker()?;
            let text = line.splitn(3, char::is_whitespace).nth(2).unwrap_or_default().trim();
            ensure!(!text.is_empty(), "exec <worker> <command>");
            exec(w, text).await?
        }
        _ => bail!("{HELP}"),
    })
}

pub(super) static SUGGEST_IDS: AtomicU64 = AtomicU64::new(0);

/// Asks the server what it would suggest for `text` (the client's tab completion). Nothing is run.
pub(super) async fn complete(w: &str, text: &str) -> Result<String> {
    let bot = with_worker(w, |rt| rt.bot.clone().filter(|_| rt.connected)).with_context(|| format!("{w} is not connected"))?;
    let id = (SUGGEST_IDS.fetch_add(1, Ordering::Relaxed) % u32::MAX as u64) as u32 + 1;
    let command = format!("/{}", text.trim_start().trim_start_matches('/'));
    bot.write_packet(azalea::protocol::packets::game::ServerboundCommandSuggestion { id, command: command.clone() });
    let answered = wait_until(Duration::from_secs(3), || with_worker(w, |rt| rt.suggestions.as_ref().is_some_and(|(i, _)| *i == id))).await;
    ensure!(answered, "{w}: no answer to {command:?} within 3 s");
    let list = with_worker(w, |rt| rt.suggestions.take().map(|(_, l)| l).unwrap_or_default());
    Ok(if list.is_empty() { format!("{w}: no suggestions for {command:?}") } else { list.join("\n") })
}

/// Sends one chat command as the worker and returns the chat that came back within two seconds.
pub(super) async fn exec(w: &str, text: &str) -> Result<String> {
    let (bot, busy) = with_worker(w, |rt| (rt.bot.clone().filter(|_| rt.connected), rt.busy.clone()));
    let bot = bot.with_context(|| format!("{w} is not connected"))?;
    // Not in the middle of a sale's menus.
    let _busy = timeout(Duration::from_secs(30), busy.lock()).await.with_context(|| format!("{w} is busy with a menu"))?;
    let before = with_worker(w, |rt| {
        rt.last_command = Some((format!("/{}", text.trim_start_matches('/')), Instant::now()));
        rt.chat_seen
    });
    bot.write_command_packet(text.strip_prefix('/').unwrap_or(text));
    sleep(Duration::from_secs(2)).await;
    let (seen, chat) = with_worker(w, |rt| (rt.chat_seen, rt.chat.clone()));
    let new = (seen - before).min(chat.len() as u64) as usize;
    let reply: Vec<_> = chat.iter().skip(chat.len() - new).cloned().collect();
    Ok(if reply.is_empty() { format!("{w}: sent /{}; no reply in chat", text.trim_start_matches('/')) } else { reply.join("\n") })
}

/// A command line as it is logged: a proxy's `user:password@` is left out, with or without a scheme.
fn loggable(line: &str) -> String {
    line.split(' ')
        .map(|w| {
            let Some(at) = w.rfind('@') else { return w.to_string() };
            let start = w.find("://").map_or(0, |i| i + 3);
            let host_port = w[at + 1..].rsplit_once(':').is_some_and(|(_, port)| port.parse::<u16>().is_ok());
            if at > start && (start > 0 || host_port) { format!("{}***{}", &w[..start], &w[at..]) } else { w.to_string() }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod loggable_tests {
    #[test]
    fn proxy_credentials_are_not_logged() {
        assert_eq!(super::loggable("set-route alt-01 socks5://me:secret@10.0.0.1:1080"), "set-route alt-01 socks5://***@10.0.0.1:1080");
        assert_eq!(super::loggable("set-route alt-01 se-sto-wg-001"), "set-route alt-01 se-sto-wg-001");
        assert_eq!(super::loggable("set-route alt-01 me:secret@198.51.100.7:1080"), "set-route alt-01 ***@198.51.100.7:1080");
        assert_eq!(super::loggable("set-route alt-01 socks5://me:secret@proxy.example.net"), "set-route alt-01 socks5://***@proxy.example.net");
        assert_eq!(super::loggable("exec alt-01 /msg a@b hi"), "exec alt-01 /msg a@b hi");
    }
}
