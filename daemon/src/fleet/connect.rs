//! Connecting workers, handling their events and disconnects, takeover hand-off, clients outside their route.
use super::*;

/// A host or route check newer than this is not repeated before a connection attempt.
pub(super) const FRESH: Duration = Duration::from_secs(10);

/// The one place connections are started. Four times a second it compares what should
/// be online with what is. Everything else only changes what is wanted, or stops.
pub(super) async fn connect_loop() {
    let c = ctx();
    let limit = Duration::from_secs_f64(c.cfg.reconnect.join_secs);
    loop {
        sleep(Duration::from_millis(250)).await;
        let now = Instant::now();
        for w in &c.cfg.workers {
            let (start, stuck) = with_worker(&w.id, |rt| match rt.joining {
                _ if rt.connected => (false, false),
                Some(began) => (false, now.duration_since(began) > limit),
                None => (now >= rt.retry_at, false),
            });
            if stuck {
                stop(&w.id, "the join got no answer");
                failed(&w.id, format!("the join got no answer within {} s", limit.as_secs()), false);
            } else if start && wanted(&w.id) {
                with_worker(&w.id, |rt| rt.joining = Some(now));
                spawn_local(try_connect(w.id.clone(), now));
            }
        }
        // Also enforce stuck-join timeouts and auto_reconnect for dynamic Multi bots.
        // Skip bots still owned by a paced `multi_start` batch (`spec.batch_queued`).
        let dyn_ids: Vec<(String, bool)> = c
            .dyn_bots
            .lock()
            .unwrap()
            .iter()
            .map(|(id, spec)| (id.clone(), spec.auto_reconnect && spec.wanted && !spec.batch_queued))
            .collect();
        for (id, want_auto) in dyn_ids {
            let (start, stuck) = try_with_worker(&id, |rt| match rt.joining {
                _ if rt.connected => (false, false),
                Some(began) => (false, now.duration_since(began) > limit),
                None => (want_auto && now >= rt.retry_at, false),
            })
            .unwrap_or((false, false));
            if stuck {
                let err_msg = format!("the join got no answer within {} s", limit.as_secs());
                if let Some(spec) = c.dyn_bots.lock().unwrap().get_mut(&id) {
                    spec.batch_queued = false;
                    spec.connect_gen = spec.connect_gen.wrapping_add(1);
                    spec.last_error = err_msg.clone();
                }
                stop(&id, "the join got no answer");
                failed(&id, err_msg, false);
            } else if start && wanted(&id) {
                let claimed_gen = {
                    let mut dyn_map = c.dyn_bots.lock().unwrap();
                    if let Some(s) = dyn_map.get_mut(&id)
                        && s.auto_reconnect
                        && s.wanted
                        && !s.batch_queued
                    {
                        let mut ws = c.workers.lock().unwrap();
                        if let Some(rt) = ws.get_mut(&id)
                            && !rt.connected
                            && rt.joining.is_none()
                        {
                            s.connect_gen = s.connect_gen.wrapping_add(1);
                            rt.joining = Some(now);
                            Some(s.connect_gen)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };
                if let Some(expected_gen) = claimed_gen {
                    spawn_local(async move {
                        if let Err(e) = crate::multi_ops::reconnect_dyn_bot_from_loop(&id, now, expected_gen).await {
                            let err_msg = format!("{e:#}");
                            let still_ours = {
                                let c = ctx();
                                let mut dyn_map = c.dyn_bots.lock().unwrap();
                                let mut ws = c.workers.lock().unwrap();
                                // Unconditionally release our own `rt.joining` stamp even if `multi_start`
                                // already bumped `connect_gen` so `max_concurrent` never stalls (`B-R7-M2`).
                                let mut cleared_ours = false;
                                if let Some(rt) = ws.get_mut(&id)
                                    && rt.joining == Some(now)
                                {
                                    rt.joining = None;
                                    cleared_ours = true;
                                }
                                if cleared_ours
                                    && let Some(s) = dyn_map.get_mut(&id)
                                    && s.connect_gen == expected_gen
                                {
                                    s.last_error = err_msg.clone();
                                    true
                                } else {
                                    false
                                }
                            };
                            if still_ours {
                                failed(&id, err_msg, false);
                            }
                        }
                    });
                }
            }
        }
    }
}

pub(super) async fn try_connect(w: String, began: Instant) {
    let c = ctx();
    let w = w.as_str();
    let give_up = || {
        with_worker(w, |rt| {
            if rt.joining == Some(began) {
                rt.joining = None;
            }
        })
    };
    // The host and the route are looked at again right before every connection, not only on the timer.
    if c.preflight_at.lock().unwrap().is_none_or(|t| t.elapsed() > FRESH) {
        check_preflight().await;
    }
    let route = c.cfg.route_of(w);
    let worker = c.cfg.worker(w);
    let want_owner = if c.cfg.unique_egress {
        let loaded_uuid = with_worker(w, |rt| rt.account.as_ref().map(|a| a.uuid().simple().to_string()))
            .or_else(|| c.db.account_uuid(&worker.account));
        let owner = canonical_worker_egress_owner(worker, loaded_uuid.as_deref());
        owner.starts_with("uuid:").then_some(owner)
    } else {
        None
    };
    let expected_proxy_hash = proxy_url_hash(route.proxy.as_deref());
    let needs_route_check = {
        let rts = c.routes.lock().unwrap();
        rts.get(&route.id).is_none_or(|rt| {
            !rt.checked
                || rt.checked_at.is_none_or(|t| t.elapsed() > FRESH)
                || (rt.ok && (rt.verified_proxy_hash != expected_proxy_hash || (route.proxy.is_some() && rt.proxy.is_none())))
                || (c.cfg.unique_egress && (want_owner.is_none() || rt.verified_owner != want_owner))
        })
    };
    if needs_route_check && !check_route(route).await {
        return give_up();
    }
    // The library renews a token when a join is refused, but not one that came from Prism: that
    // is done here, before it runs out. Like everything sent to Microsoft, only past the preflight.
    if (worker.account.starts_with("prism:") || worker.account.starts_with("modrinth:"))
        && c.preflight_ok.load(Ordering::SeqCst)
        && let Some(account) = with_worker(w, |rt| rt.account.clone())
        && let Err(e) = timeout(Duration::from_secs(60), renew(worker, &account)).await.unwrap_or_else(|_| Err("no answer within a minute".into()))
    {
        renewal_failed(w, &e);
    }
    // Stopped while those ran, or no longer wanted because of what they found.
    if with_worker(w, |rt| rt.joining != Some(began)) {
        return;
    }
    if !wanted(w) {
        return give_up();
    }
    let (account, player) = with_worker(w, |rt| (rt.account.clone(), rt.player.clone()));
    // The human may already be in the game with this account.
    let in_game = c.usage.lock().unwrap().clients.iter().find(|g| g.player.eq_ignore_ascii_case(&player)).map(|g| g.pid);
    if let (true, Some(pid)) = (c.cfg.takeover.watch_clients, in_game) {
        give_up();
        return step_aside(w, &format!("its account is in use in a game client (pid {pid}), worker reserved for manual control"));
    }
    let Some(account) = account else { return give_up() };
    let Some(rt) = c.routes.lock().unwrap().get(&route.id).cloned() else {
        return give_up();
    };
    if !rt.checked || rt.checked_at.is_none() || !rt.ok || rt.verified_proxy_hash != expected_proxy_hash {
        return give_up();
    }
    if c.cfg.unique_egress {
        let expected = canonical_worker_egress_owner(worker, Some(&account.uuid().simple().to_string()));
        if rt.verified_owner.as_deref() != Some(expected.as_str()) {
            return give_up();
        }
    }
    let defer = |delay: Duration| {
        with_worker(w, |rt| {
            if rt.joining == Some(began) {
                rt.joining = None;
                rt.retry_at = Instant::now() + delay;
            }
        });
    };
    // Serialize teardown-check + `add_with_opts` + `rt.bot` commit globally by Minecraft UUID
    // so neither same-worker restarts nor cross-`bot_id` duplicates can race Azalea's `EntityUuidIndex` (`B-R8-H1`).
    let uuid = account.uuid();
    let connect_lock = uuid_connect_lock(uuid);
    let _connect_guard = connect_lock.lock().await;
    if with_worker(w, |rt| rt.joining != Some(began)) {
        return;
    }
    // Re-verify `wanted(w)` and live `RouteRt` (rebuilding `proxy` from `rt_live.proxy`) AFTER waiting
    // on `_connect_guard` and BEFORE logging `Msg::Start` (`B-R8-M1`, `B-R9-M3`, `B-R9-L1`).
    if !wanted(w) {
        return give_up();
    }
    let rt_live = {
        let Some(rt_live) = c.routes.lock().unwrap().get(&route.id).cloned() else {
            return give_up();
        };
        if !rt_live.checked || rt_live.checked_at.is_none() || !rt_live.ok || rt_live.verified_proxy_hash != expected_proxy_hash {
            return give_up();
        }
        if c.cfg.unique_egress {
            let expected = canonical_worker_egress_owner(worker, Some(&uuid.simple().to_string()));
            if rt_live.verified_owner.as_deref() != Some(expected.as_str()) {
                return give_up();
            }
        }
        rt_live
    };
    let proxy = match (route.parsed_proxy(), rt_live.proxy) {
        (Ok(Some(parsed)), Some(addr)) => match parsed.to_azalea_proxy(addr) {
            Ok(p) => Some(p),
            Err(e) => {
                tracing::warn!("worker {w}: {e}");
                return defer(Duration::from_secs(5));
            }
        },
        (Ok(None), _) => None,
        (Ok(Some(_)), None) => return give_up(),
        (Err(e), _) => {
            tracing::warn!("worker {w}: {e}");
            return defer(Duration::from_secs(5));
        }
    };
    let swarm = c.swarm.get().expect("swarm started");
    if let Some(holder) = uuid_owned_by_other_worker(w, uuid, swarm) {
        tracing::debug!("worker {w}: UUID {uuid} currently owned by {holder}; deferring reconnect 5s");
        return defer(Duration::from_secs(5));
    }
    let bot = match with_worker(w, |rt| (rt.joining == Some(began)).then(|| rt.bot.clone())) {
        Some(b) => b,
        None => return,
    };
    match bot {
        Some(bot) => {
            if swarm_entity_is_live_or_connecting(swarm, bot.entity) {
                return defer(Duration::from_millis(250));
            }
            let (still_ours, collision) = {
                let mut ws = c.workers.lock().unwrap();
                let collision = ws.iter().any(|(other_id, ort)| {
                    other_id != w
                        && (ort.connected || ort.joining.is_some() || ort.halting)
                        && ort.account.as_ref().is_some_and(|a| a.uuid() == uuid)
                });
                if collision {
                    (false, true)
                } else if let Some(rt) = ws.get_mut(w)
                    && rt.joining == Some(began)
                {
                    rt.unmark_halted_entity(bot.entity);
                    rt.halting = false;
                    detach_offline_entity_holders(&mut ws, w, bot.entity);
                    (true, false)
                } else {
                    (false, false)
                }
            };
            if collision {
                return defer(Duration::from_secs(5));
            }
            if !still_ours {
                return;
            }
            c.db.log(Some(w), None, &Msg::Start);
            {
                let mut ecs = bot.ecs.write();
                let mut entity = ecs.entity_mut(bot.entity);
                // The client keeps its own copy of the route's proxy, which may have moved since.
                if let Some(mut opts) = entity.get_mut::<ConnectOpts>() {
                    (opts.server_proxy, opts.sessionserver_proxy) = (proxy.clone(), proxy);
                }
                entity.insert(InternalReconnectAfter { instant: Instant::now() });
            }
            // Post-insert check: if a multi-threaded `check_route -> stop(w)` ran between releasing
            // `c.workers` and inserting `InternalReconnectAfter`, strip it immediately (`B-R9-L1`).
            if with_worker(w, |rt| rt.joining != Some(began) || rt.halting) {
                halt_uncommitted_bot(&bot);
            }
        }
        None => {
            // Even when `rt.bot == None`, Azalea's `EntityUuidIndex` may still hold a reused entity
            // whose `RawConnection` or `AuthTask` is awaiting `PostUpdate` teardown (`B-R7-H2`, `B-R8-M2`).
            let existing = swarm_entity_for_account(swarm, &account);
            if let Some(ent) = existing
                && swarm_entity_is_live_or_connecting(swarm, ent)
            {
                return defer(Duration::from_millis(250));
            }
            let (my_seq, collision) = {
                let mut ws = c.workers.lock().unwrap();
                let collision = ws.iter().any(|(other_id, ort)| {
                    other_id != w
                        && (ort.connected || ort.joining.is_some() || ort.halting)
                        && ort.account.as_ref().is_some_and(|a| a.uuid() == uuid)
                });
                if collision {
                    (None, true)
                } else if let Some(rt) = ws.get_mut(w)
                    && rt.joining == Some(began)
                {
                    rt.add_seq = rt.add_seq.wrapping_add(1);
                    (Some(rt.add_seq), false)
                } else {
                    (None, false)
                }
            };
            if collision {
                return defer(Duration::from_secs(5));
            }
            let Some(my_seq) = my_seq else {
                return;
            };
            if let Some(ent) = existing {
                prestamp_dead_entity_worker(swarm, ent, w);
            }
            c.db.log(Some(w), None, &Msg::Start);
            let opts = proxy.map_or_else(JoinOpts::default, |p| JoinOpts::default().proxy(p));
            let bot = swarm.add_with_opts(&account, State { worker: w.into() }, &opts).await;
            let should_halt = {
                let mut ws = c.workers.lock().unwrap();
                // Always detach offline holders because `add_with_opts` overwrote ECS components on `bot.entity` (`B-R9-L5`).
                detach_offline_entity_holders(&mut ws, w, bot.entity);
                if let Some(rt) = ws.get_mut(w) {
                    if rt.joining != Some(began) {
                        // Only mark & halt if a newer join did not already start or adopt this reused Entity.
                        let owned_by_newer = rt.add_seq != my_seq || rt.bot.as_ref().is_some_and(|b| b.entity == bot.entity);
                        if !owned_by_newer {
                            rt.mark_halted_entity(bot.entity);
                            true
                        } else {
                            false
                        }
                    } else {
                        rt.unmark_halted_entity(bot.entity);
                        rt.halting = false;
                        rt.bot = Some(bot.clone());
                        false
                    }
                } else {
                    true
                }
            };
            if should_halt {
                halt_uncommitted_bot(&bot);
            }
        }
    }
}

/// Close a client's connection, including one that is still being opened.
pub(super) fn halt(bot: &Client) {
    {
        let mut ecs = bot.ecs.write();
        let mut entity = ecs.entity_mut(bot.entity);
        entity.remove::<InternalReconnectAfter>();
        // Without this a connection still being opened would finish and log in afterwards.
        entity.remove::<CreateConnectionTask>();
        // A login waiting on Microsoft (a dead sign-in makes it wait for a browser) ends here too.
        entity.remove::<AuthTask>();
    }
    bot.disconnect();
}

/// Clear stale proximity sightings, transient incidents, GUI metadata, and secrets for a worker.
pub fn clear_worker_ephemeral_state(w: &str) {
    crate::pilot_ops::on_worker_disconnected(w, "stopped");
    let c = ctx();
    c.tracker.lock().unwrap().forget(w);
    drop_incident(&format!("health:stale:{w}"));
    let prox_prefix = format!("prox:{w}:");
    let stale_prox: Vec<String> = c
        .db
        .open_incidents()
        .into_iter()
        .map(|(k, ..)| k)
        .filter(|k| k.starts_with(&prox_prefix))
        .collect();
    for key in stale_prox {
        drop_incident(&key);
    }
    c.gui_meta.lock().unwrap().remove(w);
    crate::policy_ops::on_bot_disconnected(w);
}

/// Take a worker offline: close its connection, or the join in flight. Idempotent while a
/// halt is already pending on the current `rt.bot` so duplicate `stop()` calls cannot leak state.
pub(super) fn stop(w: &str, reason: &str) {
    let bot = with_worker(w, |rt| {
        let live = rt.connected || rt.joining.is_some();
        rt.joining = None;
        if rt.halting {
            return None;
        }
        let bot = rt.bot.clone().filter(|_| live);
        if bot.is_some() {
            rt.halting = true;
        }
        bot
    });
    if let Some(bot) = bot {
        ctx().db.log(Some(w), None, &Msg::Disconnect { reason });
        halt(&bot);
    }
}

pub async fn handle(bot: Client, event: Event, state: State) -> Result<()> {
    let w = state.worker.as_str();
    match event {
        Event::Spawn => {
            // Check live ECS outside `c.workers` lock (preserves `ecs -> workers` order) to silently
            // drop stale queued `Event::Spawn` events from an already-disconnected prior session on
            // this reused Azalea Entity.
            if !bot_is_spawned_and_alive(&bot) || !bot_matches_worker_in_ecs(&bot, w) {
                return Ok(());
            }
            let (ignore_spawn, halt_once) = with_worker(w, |rt| {
                if rt.halted_entities.contains(&bot.entity) {
                    // Entity finished spawning while marked halted (live RawConnection confirmed above):
                    // tear it down so it cannot linger as an untracked ghost.
                    return (true, true);
                }
                if rt.bot.as_ref().is_none_or(|b| b.entity != bot.entity) {
                    rt.mark_halted_entity(bot.entity);
                    return (true, true);
                }
                if rt.halting {
                    // Already halted by `stop()` or `connect_dyn_bot` while Spawn was queued.
                    // Move into `halted_entities`, clear `rt.halting`/`rt.bot`/`rt.connected` without
                    // touching a replacement join's `rt.joining`, and halt once.
                    rt.mark_halted_entity(bot.entity);
                    rt.halting = false;
                    rt.bot = None;
                    rt.connected = false;
                    rt.since = None;
                    return (true, true);
                }
                (false, false)
            });
            if ignore_spawn {
                if halt_once && bot_matches_worker_in_ecs(&bot, w) {
                    halt(&bot);
                }
                return Ok(());
            }
            if !wanted_to_stay_connected(w) {
                // Its lease or route went while this join was already past cancelling.
                let is_current = with_worker(w, |rt| {
                    if rt.bot.as_ref().is_some_and(|b| b.entity == bot.entity) {
                        rt.connected = true;
                        true
                    } else {
                        rt.mark_halted_entity(bot.entity);
                        false
                    }
                });
                ctx().db.log(Some(w), None, &Msg::Error { detail: "joined after being taken offline; disconnected again" });
                if is_current {
                    stop(w, "not wanted online");
                } else {
                    halt(&bot);
                }
                return Ok(());
            }
            // Re-check halting/entity ownership atomically so a concurrent `check_route -> stop()`
            // on a Tokio worker thread between `wanted(w)` and commit cannot lose `rt.halting` (`B-R8-L2`).
            let first = with_worker(w, |rt| {
                if rt.halting
                    || rt.halted_entities.contains(&bot.entity)
                    || rt.bot.as_ref().is_none_or(|b| b.entity != bot.entity)
                {
                    return None;
                }
                let first = !rt.connected;
                (rt.connected, rt.joining, rt.halting, rt.dropped_at) = (true, None, false, None);
                if first {
                    rt.since = Some(Instant::now());
                    rt.guard.track = TrackPack::default();
                }
                Some(first)
            });
            if first == Some(true) {
                info!("{w} connected");
                crate::policy_ops::refresh_bot_policy_cache(w);
                ctx().db.log(Some(w), None, &Msg::ConnectionChanged { connected: true, reason: "" });
                clear(&format!("health:disconnect:{w}"), format!("{w} reconnected"));
                crate::ipc::emit_if_ready("state_changed", json!({"worker": w, "connected": true}));
            }
        }
        Event::Disconnect(reason) => on_disconnect(&bot, w, reason.map_or_else(|| "connection closed".into(), |r| r.to_string())),
        Event::ConnectionFailed(e) => on_disconnect(&bot, w, format!("connection failed: {e}")),
        Event::Death(_) => {
            crate::pilot_ops::on_worker_died_with_bot(w, &bot);
            ctx().db.log(Some(w), None, &Msg::Error { detail: "died" });
            alert("HEALTH", format!("{w} died"), vec![("worker", w.into()), ("farms", farm_names(w))]);
        }
        Event::Chat(m) => {
            let formatted = m.message();
            let line = formatted.to_string();
            let is_system = matches!(&m, ChatPacket::System(p) if !p.overlay);
            if is_system {
                if let Some(receipt) = money::receipt(&line) {
                    ctx().db.log(Some(w), None, &Msg::MoneyReceipt {
                        kind: receipt.kind, text: receipt.text, amount: receipt.amount, tax: receipt.tax,
                    });
                    crate::ipc::emit_if_ready(
                        "money",
                        json!({"worker": w, "kind": receipt.kind, "amount": receipt.amount, "tax": receipt.tax, "text": receipt.text}),
                    );
                } else if let Some(amount) = money::bare_amount(&line)
                    && let Some((id, quote)) = with_worker(w, |rt| rt.sale_quote)
                    && amount == quote
                {
                    // The server also uses bare amounts for other replies. Require the active
                    // sale and its quoted amount before attaching one to the attempt.
                    ctx().db.report_sale(id, amount);
                    crate::ipc::emit_if_ready("money", json!({"worker": w, "kind": "spawner_sale", "amount": amount}));
                }
            }
            crate::ipc::emit_if_ready("chat", json!({"worker": w, "line": line, "system": is_system}));
            crate::pilot_ops::record_bot_chat(w, &line, is_system);
            crate::multi_ops::record_multi_chat(w, &line, is_system);
            crate::policy_ops::on_bot_text(w, Some(&formatted), &line, is_system);
            with_worker(w, |rt| {
                rt.chat.push_back(line);
                rt.chat_seen += 1;
                if rt.chat.len() > 20 {
                    rt.chat.pop_front();
                }
            });
        }
        _ => {}
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum DisconnectAction {
    /// Kicked while online, or login refused outside the stale-session grace window: reserve for human.
    StepAside,
    /// Login refused with an `in_use` message shortly after our own session dropped (e.g.
    /// a proxy's join-cache still holding the dead socket): retry with backoff.
    RetryStaleSession(Duration),
    /// Ordinary disconnect or failed join.
    Normal,
}

pub(super) fn classify_disconnect(
    mode: Mode,
    was_connected: bool,
    reason: &str,
    in_use_messages: &[String],
    dropped_at: Option<Instant>,
    now: Instant,
    stale_session_secs: f64,
) -> DisconnectAction {
    if mode != Mode::Active {
        return DisconnectAction::Normal;
    }
    let text = reason.to_lowercase();
    if !in_use_messages.iter().any(|m| !m.is_empty() && text.contains(&m.to_lowercase())) {
        return DisconnectAction::Normal;
    }
    if !was_connected
        && stale_session_secs > 0.0
        && let Some(at) = dropped_at
        && let Some(elapsed) = now.checked_duration_since(at)
        && elapsed.as_secs_f64() < stale_session_secs
    {
        return DisconnectAction::RetryStaleSession(elapsed);
    }
    DisconnectAction::StepAside
}

pub(super) fn on_disconnect(bot: &Client, w: &str, reason: String) {
    // Inspect live ECS outside `c.workers` lock (preserves `ecs -> workers` lock order):
    // ignore stale/duplicate DisconnectEvent or ConnectionFailed from a prior session on a reused
    // Azalea Entity once a newer connection attempt has already started on that same entity.
    if bot_connection_is_live_or_connecting(bot) {
        return;
    }
    let bot_entity = bot.entity;
    let c = ctx();
    let now = Instant::now();
    let outcome = with_worker(w, |rt| {
        // Keep halted entity IDs in `halted_entities` until explicitly unmarked on the next
        // intentional join (never pop on first event, because Azalea can emit duplicate DisconnectEvents).
        if rt.halted_entities.contains(&bot_entity) {
            return None;
        }
        if rt.bot.as_ref().is_none_or(|b| b.entity != bot_entity) {
            return None;
        }
        rt.data_age = None;
        rt.crouching = false;
        let was_connected = rt.connected;
        if rt.halting {
            // The end of a connection we closed ourselves; leave any replacement `rt.joining` untouched.
            rt.halting = false;
            (rt.connected, rt.since, rt.bot) = (false, None, None);
            if was_connected && rt.mode == Mode::Active {
                // A route/tunnel drop may leave a half-open session on the proxy; remember
                // when we dropped so an immediate reconnect isn't mistaken for another login.
                rt.dropped_at = Some(now);
            }
            return Some((rt.mode, was_connected, false, true, rt.dropped_at));
        }
        (rt.connected, rt.joining, rt.bot) = (false, None, None);
        let stable = rt.since.take().is_some_and(|t| t.elapsed() > Duration::from_secs(60));
        let prev_dropped = rt.dropped_at;
        if was_connected {
            rt.dropped_at = Some(now);
        }
        Some((rt.mode, was_connected, stable, false, prev_dropped))
    });
    let Some((mode, was_connected, stable, ours, dropped_at)) = outcome else {
        return;
    };
    info!("{w} disconnected: {reason}");
    crate::pilot_ops::on_worker_disconnected(w, &reason);
    c.db.log(Some(w), None, &Msg::ConnectionChanged { connected: false, reason: &reason });
    crate::ipc::emit_if_ready("state_changed", json!({"worker": w, "connected": false, "reason": reason}));
    let is_dyn = c.dyn_bots.lock().unwrap().contains_key(w);
    if is_dyn {
        clear_worker_ephemeral_state(w);
        if !ours {
            let auto_rec = {
                let mut dyn_map = c.dyn_bots.lock().unwrap();
                if let Some(spec) = dyn_map.get_mut(w) {
                    spec.last_error = reason.clone();
                    if !spec.auto_reconnect {
                        spec.wanted = false;
                    }
                    spec.auto_reconnect && spec.wanted
                } else {
                    false
                }
            };
            if auto_rec {
                failed(w, reason, stable);
            }
        }
        return;
    }
    if ours {
        return;
    }
    // The account may be in use elsewhere, or the server's proxy may still hold our own
    // just-dropped session for a few seconds ("You are already online").
    match classify_disconnect(mode, was_connected, &reason, &c.cfg.takeover.in_use_messages, dropped_at, now, c.cfg.takeover.stale_session_secs) {
        DisconnectAction::StepAside => {
            with_worker(w, |rt| rt.dropped_at = None);
            return step_aside(w, "account logged in elsewhere, worker reserved for manual control");
        }
        DisconnectAction::RetryStaleSession(elapsed) => {
            info!(
                "{w}: server still holds previous session ({:.0}s since disconnect, grace {:.0}s); retrying after backoff",
                elapsed.as_secs_f64(),
                c.cfg.takeover.stale_session_secs
            );
        }
        DisconnectAction::Normal => {}
    }
    if wanted(w) {
        failed(w, reason, stable);
    }
}

/// Count a failed or lost connection and set when the next attempt may be made.
pub(super) fn failed(w: &str, reason: String, stable: bool) {
    let r = &ctx().cfg.reconnect;
    let fails = with_worker(w, |rt| {
        rt.fails = if stable { 1 } else { rt.fails + 1 };
        rt.fails
    });
    if fails > r.max_fails {
        with_worker(w, |rt| rt.crash_loop = true);
        return raise(
            &format!("health:crashloop:{w}"),
            format!("{w} could not stay connected ({fails} tries); reconnecting stopped"),
            vec![("worker", w.into()), ("farms", farm_names(w)), ("last reason", reason), ("action", format!("tazzyronth resume {w}"))],
        );
    }
    raise(&format!("health:disconnect:{w}"), format!("{w} disconnected"), vec![("worker", w.into()), ("farms", farm_names(w)), ("reason", reason)]);
    let delay = (r.base_secs * 2f64.powi(fails as i32 - 1)).min(r.max_secs);
    with_worker(w, |rt| rt.retry_at = Instant::now() + Duration::from_secs_f64(delay));
}

/// Record a takeover with the route and its current egress, when the client is bound to it.
pub(super) fn begin_takeover(w: &str) {
    let c = ctx();
    let route = c.cfg.route_of(w);
    let egress = if route.allow_any_client_ip {
        String::new()
    } else {
        c.routes.lock().unwrap().get(&route.id).map(|r| r.egress.clone()).unwrap_or_default()
    };
    c.db.takeover_begin(w, &route.id, &egress);
}

/// "route relay-01, exit 198.51.100.33 2001:db8::..." for a worker under manual control.
pub(super) fn takeover_label(w: &str) -> Option<String> {
    let c = ctx();
    let (route, egress, _) = c.db.takeover_open(w)?;
    if c.cfg.route_of(w).allow_any_client_ip || c.db.is_unpinned(c.cfg.worker(w).player()) {
        return Some("this machine's network".into());
    }
    let exit = if egress.is_empty() { "exit not seen yet".to_string() } else { format!("exit {egress}") };
    Some(format!("route {route}, {exit}"))
}

/// The human is using this account: go offline and stay off until released.
pub(super) fn step_aside(w: &str, why: &str) {
    set_mode(w, Mode::Manual);
    begin_takeover(w);
    stop(w, why);
    alert("HEALTH", format!("{w}: {why}"), vec![("worker", w.into()), ("farms", farm_names(w)), ("action", format!("tazzyronth release {w}"))]);
}

/// Record a resource sample, and step aside for any game client started with one of the fleet's accounts.
pub(super) fn apply_usage(usage: Usage) {
    let c = ctx();
    if c.cfg.takeover.watch_clients {
        for client in &usage.clients {
            // Before it reaches the server: on a proxy network a second login is refused, not swapped in.
            let ours = c.cfg.workers.iter().find(|w| with_worker(&w.id, |rt| rt.mode != Mode::Manual && !rt.player.is_empty() && rt.player.eq_ignore_ascii_case(&client.player)));
            if let Some(w) = ours {
                step_aside(&w.id, &format!("its account was started in a game client (pid {}), worker reserved for manual control", client.pid));
            }
        }
    }
    check_clients(&usage.clients);
    *c.usage.lock().unwrap() = usage;
}

/// Why a game client of a player with a route ([[client]], or a worker's) is not leaving through
/// it, if it isn't: started without `tazzyronth play` while its route is a relay, or its route
/// failing its check (a host route whose exit moved). `failing` gives a route's problem.
pub(super) fn outside_route(cfg: &Config, client: &crate::usage::GameClient, failing: impl Fn(&str) -> Option<String>, unpinned: impl Fn(&str) -> bool) -> Option<String> {
    let route = cfg.client_route(&client.player).filter(|route| !route.allow_any_client_ip)?;
    if unpinned(&client.player) {
        return None;
    }
    if route.proxy.is_some() && client.host_net {
        return Some(format!("it was started without `tazzyronth play`, so it leaves from this machine's network, not route {}", route.id));
    }
    failing(&route.id).map(|problem| format!("its route {} fails its check: {problem}", route.id))
}

/// One incident per game client that is outside its route.
pub(super) fn check_clients(clients: &[crate::usage::GameClient]) {
    static OPEN: Mutex<Vec<u32>> = Mutex::new(Vec::new());
    let c = ctx();
    let failing = |id: &str| c.routes.lock().unwrap().get(id).filter(|rt| rt.checked && !rt.ok).map(|rt| rt.problem.clone());
    let mut now = Vec::new();
    for client in clients {
        if let Some(why) = outside_route(&c.cfg, client, failing, |p| c.db.is_unpinned(p)) {
            now.push(client.pid);
            raise(&format!("client {}", client.pid), format!("{} is playing outside its route", client.player), vec![("why", why), ("pid", client.pid.to_string())]);
        }
    }
    let mut open = OPEN.lock().unwrap();
    for pid in open.iter().filter(|pid| !now.contains(pid)) {
        drop_incident(&format!("client {pid}"));
    }
    *open = now;
}

/// Samples resource use every two seconds, off the engine's thread.
pub(super) async fn resource_loop(mut sampler: Sampler) {
    loop {
        sleep(Duration::from_secs(2)).await;
        let Ok((back, usage)) = tokio::task::spawn_blocking(move || {
            let usage = sampler.sample();
            (sampler, usage)
        })
        .await
        else {
            return;
        };
        sampler = back;
        apply_usage(usage);
    }
}

pub(super) async fn seal_tokens() {
    let Some((plain, sealed)) = ctx().token_cache.clone() else { return };
    let mode = ctx().cfg.vault_mode;
    // May run systemd-creds or disk I/O: keep off the engine's thread.
    match tokio::task::spawn_blocking(move || crate::vault::seal_file(&plain, &sealed, mode)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => error!("sealing the token cache failed: {e:#}"),
        Err(e) => error!("sealing the token cache failed: {e}"),
    }
}

/// Leave nothing behind: seal the tokens, drop their plaintext copy, remove the sockets.
pub fn cleanup() {
    let c = ctx();
    crate::relays::on_exit();
    c.db.log(None, None, &Msg::Stopped);
    if let Some((plain, sealed)) = &c.token_cache {
        let _ = crate::vault::seal_file(plain, sealed, c.cfg.vault_mode);
        let _ = std::fs::remove_file(plain);
    }
    let _ = std::fs::remove_file(&c.cfg.socket);
    let _ = std::fs::remove_file(&c.cfg.gateway_socket);
}

/// Incidents left open by an earlier run that no longer mean anything now.
pub(super) fn drop_stale_incidents() {
    let c = ctx();
    let worker = |id: &str| c.cfg.workers.iter().any(|w| w.id == id);
    let farm = |id: &str| c.cfg.farms.iter().any(|f| f.id == id);
    for (key, ..) in c.db.open_incidents() {
        let parts: Vec<&str> = key.splitn(3, ':').collect();
        let stale = match parts.as_slice() {
            // A new process has no crash loop yet.
            ["health", "crashloop", _] => true,
            ["health", "disconnect" | "stale" | "signin", id] => !worker(id),
            ["health", "operator" | "overdue" | "idle", id] => !farm(id),
            ["health", "route", id] => !c.cfg.routes.iter().any(|r| r.id == *id),
            ["prox", rest, ..] => !worker(rest),
            _ => false,
        };
        if stale {
            drop_incident(&key);
        }
    }
}

pub async fn swarm_handle(swarm: Swarm, event: SwarmEvent, _: SwarmState) -> Result<()> {
    let SwarmEvent::Init = event else { return Ok(()) };
    let c = ctx();
    let _ = c.swarm.set(swarm);
    if let Some(sock) = resolved_socket() {
        info!("server {} resolved to {}", server(), format_resolved(sock));
    }
    spawn_local(async {
        if let Err(e) = control_loop().await {
            error!("control socket: {e:#}");
            std::process::exit(1);
        }
    });
    {
        let gw_path = c.cfg.gateway_socket.clone();
        let gw_state = c.gateway.clone();
        tokio::spawn(async move {
            if let Err(e) = crate::gateway::serve(&gw_path, gw_state, gateway_decider()).await {
                error!("gateway socket: {e:#}");
                std::process::exit(1);
            }
        });
    }
    *c.incidents.lock().unwrap() = c.db.open_incidents().into_iter().map(|(key, ..)| key).collect();
    drop_stale_incidents();
    // Up before the first route checks: with many routes those take a while, and the page shows them as they finish.
    if !c.cfg.dashboard.listen.is_empty() {
        spawn_local(async {
            if let Err(e) = crate::dashboard::serve(&ctx().cfg.dashboard.listen).await {
                error!("dashboard: {e:#}");
            }
        });
    }
    if c.unclean_start {
        alert("HEALTH", "the daemon did not shut down cleanly last time (crash or kill) and has started again".into(), vec![]);
    }
    for (key, level, _, _) in c.db.open_incidents() {
        if let Some((w, uuid)) = key.strip_prefix("prox:").and_then(|k| k.rsplit_once(':')) {
            let level = if level == "CRITICAL" { Level::Critical } else { Level::Warning };
            c.tracker.lock().unwrap().preload(w, uuid, level, Instant::now());
        }
    }
    // Before anything connects: is one of the accounts already in a game the human started?
    let sampler = tokio::task::spawn_blocking(|| {
        let mut sampler = Sampler::new();
        let usage = sampler.sample();
        (sampler, usage)
    })
    .await;
    if let Ok((sampler, usage)) = sampler {
        apply_usage(usage);
        spawn_local(resource_loop(sampler));
    }
    // Run the initial route checks non-blockingly so a dead managed proxy never delays
    // `connect_loop`, `schedule_loop`, or `watch_loop` readiness. Static workers stay offline
    // until their own route passes `check_route` and preflight/accounts finish.
    spawn_local(async {
        check_routes().await;
        let c = ctx();
        let (every, quick) = (c.cfg.route_interval_secs, c.cfg.route_retry_secs.min(c.cfg.route_interval_secs));
        let mut waited = 0.0;
        loop {
            sleep(Duration::from_secs_f64(quick)).await;
            waited += quick;
            if waited >= every {
                waited = 0.0;
                check_routes().await;
            } else {
                recheck_failing().await;
            }
        }
    });
    spawn_local(connect_loop());
    spawn_local(schedule_loop());
    spawn_local(watch_loop());
    if c.cfg.backup_keep > 0 {
        spawn_local(backup_loop());
    }
    if c.cfg.token_refresh_hours > 0.0 {
        spawn_local(async {
            loop {
                sleep(Duration::from_secs_f64(ctx().cfg.token_refresh_hours * 3600.0)).await;
                refresh_tokens(None).await;
            }
        });
    }
    Ok(())
}
