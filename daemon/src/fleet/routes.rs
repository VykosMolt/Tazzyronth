//! Route health: egress checks, the host preflight, shared exits.
use super::*;

/// Ok((egress the check reported, resolved proxy address)).
pub(super) async fn probe_route(r: &Route) -> Result<(String, Option<SocketAddr>), String> {
    let parsed_proxy = r.parsed_proxy().map_err(|e| e.to_string())?;
    let proxy = match &parsed_proxy {
        Some(p) => {
            let host_port = p.host_port();
            let found = tokio::net::lookup_host(host_port.as_str()).await.ok().and_then(|mut it| it.next());
            Some(found.ok_or("the proxy address does not resolve")?)
        }
        None => None,
    };
    if let Some((program, args)) = r.check_cmd.split_first() {
        // A check that fails to answer says nothing about the route, so it is asked again, up to
        // three times inside the same 20 seconds. Any answer it does give is final, right or wrong.
        let deadline = Instant::now() + Duration::from_secs(20);
        let left = || deadline.saturating_duration_since(Instant::now());
        let mut tries = 0;
        loop {
            tries += 1;
            let run = tokio::process::Command::new(program).args(args).stdin(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true).output();
            let problem = match timeout(left(), run).await {
                Ok(Ok(out)) if out.status.success() => return Ok((String::from_utf8_lossy(&out.stdout).trim().to_string(), proxy)),
                Ok(Ok(out)) => format!("the check exited with {}", out.status),
                Ok(Err(e)) => return Err(format!("the check could not run: {e}")),
                Err(_) => return Err("the check timed out".into()),
            };
            if tries == 3 || left() < Duration::from_secs(2) {
                return Err(problem);
            }
            sleep(Duration::from_secs(1)).await;
        }
    }
    if r.has_egress_check() {
        // With an IPv4 fallback pinned, an answer without IPv6 is judged by check_route, not refused here.
        let need_v6 = ctx().cfg.require_ipv6 && r.expect_fallback.is_none();
        // An answer without the IPv6 the pin has may be a hiccup: asked again like no answer at all.
        let pin = r.expect.clone().or_else(|| ctx().db.pinned_egress(&r.id));
        let wants_v6 = ctx().cfg.require_ipv6 || pin.as_deref().is_some_and(crate::db::has_ipv6);
        // As patient as a check_cmd: no answer is asked again, up to three times inside 20 seconds.
        let deadline = Instant::now() + Duration::from_secs(20);
        let left = || deadline.saturating_duration_since(Instant::now());
        let (mut tries, mut short) = (0, None);
        loop {
            tries += 1;
            let problem = match timeout(left(), crate::egress::probe_urls(parsed_proxy.as_ref(), &r.check_urls, need_v6)).await {
                Ok(Ok(seen)) if !wants_v6 || crate::db::has_ipv6(&seen) => return Ok((seen, proxy)),
                Ok(Ok(seen)) => {
                    short = Some(seen);
                    "the check reported no IPv6 address".to_string()
                }
                Ok(Err(e)) => e,
                // Out of time: an IPv4-only answer from an earlier try still counts.
                Err(_) => return short.map(|seen| (seen, proxy)).ok_or_else(|| "the check timed out".into()),
            };
            if tries == 3 || left() < Duration::from_secs(2) {
                // What it did see is judged by check_route (an IPv4 fallback may accept it).
                return short.map(|seen| (seen, proxy)).ok_or(problem);
            }
            sleep(Duration::from_secs(1)).await;
        }
    }
    Ok((String::new(), proxy))
}

/// The host-wide precondition (VPN connected, lockdown on, ...). Err holds the reason.
pub(super) async fn preflight() -> Result<(), String> {
    let Some((program, args)) = ctx().cfg.preflight_cmd.split_first() else { return Ok(()) };
    let run = tokio::process::Command::new(program).args(args).stdin(Stdio::null()).kill_on_drop(true).output();
    match timeout(Duration::from_secs(20), run).await {
        Ok(Ok(out)) if out.status.success() => Ok(()),
        Ok(Ok(out)) => {
            let said = String::from_utf8_lossy(&out.stdout).lines().next().unwrap_or_default().trim().to_string();
            Err(if said.is_empty() { format!("the preflight exited with {}", out.status) } else { said })
        }
        Ok(Err(e)) => Err(format!("the preflight could not run: {e}")),
        Err(_) => Err("the preflight timed out".into()),
    }
}

/// Run the host preflight and act on a change. Nothing stays connected, and nothing
/// connects, unless the host itself is in the required state.
pub(super) async fn check_preflight() -> bool {
    let c = ctx();
    let result = preflight().await;
    *c.preflight_at.lock().unwrap() = Some(Instant::now());
    let was_ok = c.preflight_ok.swap(result.is_ok(), Ordering::SeqCst);
    match result {
        Err(reason) => {
            if was_ok {
                c.db.log(None, None, &Msg::RouteChecked { route: "preflight", ok: false, detail: &reason });
                for w in &c.cfg.workers {
                    stop(&w.id, "preflight failed");
                }
                let dyn_ids: Vec<String> = c.dyn_bots.lock().unwrap().keys().cloned().collect();
                for id in dyn_ids {
                    stop(&id, "preflight failed");
                }
                c.gateway.abort_all_tunnels();
            }
            raise("health:preflight", format!("network preflight failed, all workers are offline: {reason}"), vec![("problem", reason)]);
            false
        }
        Ok(()) => {
            if !was_ok {
                c.db.log(None, None, &Msg::RouteChecked { route: "preflight", ok: true, detail: "" });
                clear("health:preflight", "network preflight passes again, workers resume".into());
            }
            ensure_server().await;
            true
        }
    }
}

/// Check one route and act on the result. A route that fails, changes its egress, or
/// turns up on another account's address takes its workers offline: nothing falls back
/// to another path. Bringing them back is `connect_loop`'s job.
pub(super) async fn check_route(r: &Route) -> bool {
    let c = ctx();
    let route_id = r.id.as_str();
    if find_route(route_id).is_none() {
        return false;
    }
    // Single-flight coalescing per route_id so concurrent gateway requests don't stampede IP-check endpoints.
    let lock = {
        let mut locks = c.route_check_locks.lock().unwrap();
        locks.entry(route_id.to_string()).or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))).clone()
    };
    let _guard = lock.lock().await;
    // Compute static worker owner BEFORE acquiring `c.routes` to preserve global lock order
    // (`workers` -> `routes` -> `db`) and prevent AB-BA deadlocks with `state`/`multi_roster`.
    let expected_static_owner: Option<String> = if c.cfg.unique_egress {
        c.cfg.workers.iter().find(|w| w.route == route_id).and_then(|w| {
            let loaded_uuid = try_with_worker(&w.id, |wrt| wrt.account.as_ref().map(|a| a.uuid().simple().to_string()))
                .flatten()
                .or_else(|| c.db.account_uuid(&w.account));
            let owner = canonical_worker_egress_owner(w, loaded_uuid.as_deref());
            owner.starts_with("uuid:").then_some(owner)
        })
    } else {
        None
    };
    // Linearizable with both `route_upsert` (DB write before gen bump) and `route_delete`
    // (DB delete before map remove): capture `start_gen` BEFORE loading `live_route`.
    let existing_gen = {
        let rts = c.routes.lock().unwrap();
        if let Some(rt) = rts.get(route_id) {
            let cached_owner_ok = expected_static_owner
                .as_deref()
                .is_none_or(|exp| rt.verified_owner.as_deref() == Some(exp));
            if rt.checked
                && cached_owner_ok
                && rt.checked_at.is_some_and(|t| t.elapsed() < Duration::from_secs(2))
            {
                return rt.ok;
            }
            Some(rt.invalidate_gen)
        } else {
            None
        }
    };
    let drop_orphan_lock = || {
        let mut locks = c.route_check_locks.lock().unwrap();
        if locks.get(route_id).is_some_and(|cur| Arc::ptr_eq(cur, &lock)) {
            locks.remove(route_id);
        }
    };
    let start_gen = match existing_gen {
        Some(g) => g,
        None => {
            if find_route(route_id).is_none() {
                drop_orphan_lock();
                return false;
            }
            let mut rts = c.routes.lock().unwrap();
            rts.entry(route_id.to_string())
                .or_insert_with(RouteRt::new_unchecked)
                .invalidate_gen
        }
    };
    let Some(live_route) = find_route(route_id) else {
        {
            let mut rts = c.routes.lock().unwrap();
            if rts.get(route_id).is_some_and(|rt| rt.invalidate_gen == start_gen) {
                rts.remove(route_id);
            }
        }
        drop_orphan_lock();
        return false;
    };
    let live_proxy_hash = proxy_url_hash(live_route.proxy.as_deref());
    let probe_res = probe_route(&live_route).await;
    // Discard stale probe results if the route was invalidated or deleted while `probe_route` awaited I/O
    // (prevents bypassing `unique_egress` during `ensure_accounts` and pairing new proxy creds with an old IP).
    if c.routes.lock().unwrap().get(route_id).is_none_or(|rt| rt.invalidate_gen != start_gen) {
        return false;
    }
    let db_pinned = c.db.pinned_egress(route_id);
    let pinned = live_route.expect.as_deref().or(db_pinned.as_deref());
    // Compute canonical worker owner AFTER `probe_route` completes (and BEFORE locking `c.routes`)
    // so any concurrent `ensure_accounts` sign-in is observed immediately without inverting lock order.
    let account = if c.cfg.unique_egress {
        c.cfg.workers.iter().find(|w| w.route == route_id).map(|w| {
            let loaded_uuid = try_with_worker(&w.id, |rt| rt.account.as_ref().map(|a| a.uuid().simple().to_string()))
                .flatten()
                .or_else(|| c.db.account_uuid(&w.account));
            let owner = canonical_worker_egress_owner(w, loaded_uuid.as_deref());
            let canonical = owner.starts_with("uuid:");
            (owner, canonical)
        })
    } else {
        None
    };
    let pre_claim = match probe_res {
        Err(e) => Err((String::new(), None, e)),
        Ok((seen, proxy)) if !live_route.matches_pinned(&seen, db_pinned.as_deref()) => {
            Err((seen, proxy, "its egress is not the pinned one".to_string()))
        }
        Ok((seen, proxy)) if account.is_some() && seen.is_empty() => {
            Err((seen, proxy, "its check reported no egress address".to_string()))
        }
        // A route with no check has nothing to report; the config only allows that for a route without workers.
        // An explicit `expect_fallback` allows falling back to the same relay's pinned IPv4 when IPv6 is down.
        Ok((seen, proxy)) if c.cfg.require_ipv6 && live_route.has_egress_check() && !crate::db::has_ipv6(&seen) && !live_route.is_fallback(&seen) => {
            Err((seen, proxy, "its check reported no IPv6 egress address".to_string()))
        }
        Ok((seen, proxy)) => Ok((seen, proxy)),
    };
    // Perform generation check, egress claim, pin-on-first-use, and RouteRt commit atomically under
    // `c.routes` (`routes` -> `db` leaf order) so concurrent `egress_forget` / `route_upsert` / `route_delete`
    // can never have forgotten IPs re-claimed by a stale probe.
    let Some((was, first, ok, seen, problem)) = ({
        let mut routes = c.routes.lock().unwrap();
        match routes.get_mut(route_id) {
            Some(rt) if rt.invalidate_gen == start_gen => {
                let (ok, seen, proxy, problem) = match pre_claim {
                    Err((seen, proxy, problem)) => (false, seen, proxy, problem),
                    Ok((seen, proxy)) => match account.as_ref() {
                        Some((a, true)) => match c.db.claim_egress_checked(&seen, a, c.cfg.unique_egress_v4_prefix, c.cfg.unique_egress_v6_prefix) {
                            Ok(()) => (true, seen, proxy, String::new()),
                            Err(conflict) => (false, seen, proxy, conflict.reason()),
                        },
                        Some((_, false)) | None => (true, seen, proxy, String::new()),
                    },
                };
                let verified_owner = if ok {
                    account.as_ref().and_then(|(a, canon)| canon.then(|| a.clone()))
                } else {
                    None
                };
                let verified_proxy_hash = if ok { live_proxy_hash } else { None };
                let prev = (rt.ok, !rt.checked);
                *rt = RouteRt {
                    ok,
                    checked: true,
                    checked_at: Some(Instant::now()),
                    egress: seen.clone(),
                    proxy: if ok { proxy } else { None },
                    problem: problem.clone(),
                    invalidate_gen: start_gen,
                    verified_owner,
                    verified_proxy_hash,
                };
                if ok && pinned.is_none() && !seen.is_empty() && c.db.pinned_egress(route_id).is_none() {
                    c.db.pin_egress(route_id, Some(&seen));
                }
                Some((prev.0, prev.1, ok, seen, problem))
            }
            _ => None,
        }
    }) else {
        return false;
    };
    c.db.route_checked(route_id, ok, &seen);
    if !first && was == ok {
        return ok;
    }
    c.db.log(None, None, &Msg::RouteChecked { route: route_id, ok, detail: &problem });
    let mut workers: Vec<String> = c.cfg.workers.iter().filter(|w| w.route == route_id).map(|w| w.id.clone()).collect();
    {
        let dyn_map = c.dyn_bots.lock().unwrap();
        for (id, spec) in dyn_map.iter() {
            if spec.route_id.as_deref() == Some(route_id) {
                workers.push(id.clone());
            }
        }
    }
    let key = format!("health:route:{route_id}");
    if ok {
        clear(&key, format!("route {route_id} is healthy again, its workers resume"));
    } else {
        raise(
            &key,
            format!("route {route_id} failed its check, its workers are offline"),
            vec![("route", route_id.to_string()), ("workers", workers.join(", ")), ("problem", problem)],
        );
        for w in &workers {
            stop(w, "route check failed");
        }
    }
    if let crate::gateway::GatewayPolicy::Route { route_id: ref gw_rid, .. } = c.gateway.policy()
        && gw_rid == route_id
    {
        if !ok {
            c.gateway.abort_all_tunnels();
        }
        crate::ipc::emit_if_ready("gateway", json!({"event": "route_health", "status": gateway_status()}));
    }
    ok
}

/// Between the regular checks: look again at whatever is failing, so that a blip does
/// not keep workers offline for a whole interval.
pub(super) async fn recheck_failing() {
    let c = ctx();
    if !c.preflight_ok.load(Ordering::SeqCst) {
        if !check_preflight().await {
            return;
        }
    } else if !c.resolved.load(Ordering::SeqCst) {
        ensure_server().await;
    }
    ensure_accounts_once().await;
    for (r, _, _, _) in all_routes() {
        let failing = c.routes.lock().unwrap().get(&r.id).is_none_or(|rt| !rt.ok);
        if failing {
            check_route(&r).await;
        }
    }
}

pub(super) async fn check_routes() {
    let c = ctx();
    if !check_preflight().await {
        return;
    }
    ensure_accounts_once().await;
    for (r, _, _, _) in all_routes() {
        check_route(&r).await;
    }
    if c.cfg.unique_egress {
        return;
    }
    // Without the hard rule, two routes sharing an exit or prefix are at least reported.
    let mut by_key: HashMap<crate::db::EgressKey, Vec<String>> = HashMap::new();
    for (id, rt) in c.routes.lock().unwrap().iter().filter(|(_, rt)| rt.ok && !rt.egress.is_empty()) {
        for key in crate::db::egress_keys(&rt.egress, c.cfg.unique_egress_v4_prefix, c.cfg.unique_egress_v6_prefix) {
            by_key.entry(key).or_default().push(id.clone());
        }
    }
    let mut shared = HashSet::new();
    for ids in by_key.values_mut().filter(|v| v.len() > 1) {
        ids.sort();
        ids.dedup();
        if ids.len() < 2 {
            continue;
        }
        let key = format!("health:shared-egress:{}", ids.join("+"));
        if shared.insert(key.clone()) {
            raise(&key, format!("routes {} share an exit or network prefix", ids.join(", ")), vec![("routes", ids.join(", "))]);
        }
    }
    let open: Vec<String> = c.incidents.lock().unwrap().iter().filter(|k| k.starts_with("health:shared-egress:")).cloned().collect();
    for key in open.iter().filter(|k| !shared.contains(*k)) {
        clear(key, "routes no longer share an exit".into());
    }
}
