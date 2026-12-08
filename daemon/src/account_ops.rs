//! IPC handlers for Phase 2 dynamic routes, egress pinning, and multi-provider account vault.

use std::{collections::HashSet, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::{
    accounts::{
        AccountSecret, account_public_json, authenticate_altening, await_oauth_code, bind_oauth_callback,
        build_authorize_url, exchange_oauth_code, format_dashed_uuid, generate_cracked_names, generate_pkce,
        ms_client_id, now_ms, offline_uuid, parse_account_lines, random_password, refresh_microsoft_token,
        refresh_modrinth_token, valid_username, validate_session_token,
    },
    db::{ManagedRouteRow, VaultAccountRow},
    egress::{ParsedProxy, redact_proxy_url},
    fleet::{
        RouteRt, all_routes, check_preflight_pub, check_route_pub, clear_route_pin_atomic, ctx, data_dir,
        find_route, forget_egress_atomic, gateway_status, invalidate_route_cache,
        probe_route_if_unchecked_for_gateway, proxy_url_hash, release_worker_for_player, yield_worker_for_player,
    },
    gateway::GatewayPolicy,
    ipc::emit_if_ready,
    modrinth,
    prism,
    vault::encrypt_secret,
};

// ---- Dynamic Route & Egress History RPCs ----

pub fn route_list() -> Value {
    let c = ctx();
    let all = all_routes();
    let rts = c.routes.lock().unwrap().clone();
    let items: Vec<Value> = all
        .into_iter()
        .map(|(r, managed, label, updated_at)| {
            let rt = rts.get(&r.id);
            json!({
                "id": r.id,
                "label": label,
                "managed": managed,
                "via": r.redacted_proxy(),
                "has_proxy": r.proxy.is_some(),
                "auto_check": r.auto_check,
                "check_urls": r.check_urls,
                "has_check_cmd": !r.check_cmd.is_empty(),
                "expect": r.expect,
                "expect_fallback": r.expect_fallback,
                "allow_any_client_ip": r.allow_any_client_ip,
                "checked": rt.is_some_and(|x| x.checked),
                "ok": rt.is_some_and(|x| x.ok),
                "egress": rt.map(|x| x.egress.as_str()).unwrap_or(""),
                "pinned": r.pinned_label(c.db.pinned_egress(&r.id).as_deref()),
                "problem": rt.map(|x| x.problem.as_str()).unwrap_or(""),
                "updated_at": updated_at,
            })
        })
        .collect();
    json!({ "routes": items })
}

pub async fn route_upsert(params: &Value) -> Result<Value> {
    let c = ctx();
    let id = params.get("id").and_then(Value::as_str).map(str::trim).unwrap_or("");
    ensure!(
        !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')),
        "route id must be 1..=64 ASCII alphanumeric/dash/underscore/dot characters"
    );
    ensure!(!c.cfg.routes.iter().any(|r| r.id == id), "route {id} is defined in config.toml and cannot be overwritten from UI");

    let prev = c.db.get_managed_route(id);
    let clear_proxy = params.get("clear_proxy").and_then(Value::as_bool).unwrap_or(false);
    let label = params.get("label").and_then(Value::as_str).unwrap_or("").trim().to_string();
    let proxy_raw = params.get("proxy").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let (proxy_enc, proxy_redacted) = match proxy_raw {
        Some(url) => {
            let parsed = ParsedProxy::parse(url).context("validating route proxy URL")?;
            let enc = encrypt_secret(&data_dir(), url.as_bytes())?;
            (Some(enc), parsed.redacted_url())
        }
        None if !clear_proxy && prev.as_ref().is_some_and(|p| p.proxy_enc.is_some()) => {
            let p = prev.as_ref().unwrap();
            (p.proxy_enc.clone(), p.proxy_redacted.clone())
        }
        None => (None, "host route".to_string()),
    };
    let check_urls: Vec<String> = params
        .get("check_urls")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect())
        .unwrap_or_default();
    let auto_check = params.get("auto_check").and_then(Value::as_bool).unwrap_or(true);
    let expect = params.get("expect").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(String::from);
    let expect_fallback = params.get("expect_fallback").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(String::from);
    let allow_any_client_ip = params.get("allow_any_client_ip").and_then(Value::as_bool).unwrap_or(false);
    ensure!(!allow_any_client_ip || proxy_enc.is_none(), "allow_any_client_ip requires a host route (no proxy)");
    if expect_fallback.is_some() {
        ensure!(expect.is_some(), "expect_fallback requires expect");
    }

    let now = now_ms();
    let row = ManagedRouteRow {
        id: id.to_string(),
        label,
        proxy_enc,
        proxy_redacted: redact_proxy_url(&proxy_redacted),
        check_cmd: prev.as_ref().map(|p| p.check_cmd.clone()).unwrap_or_default(),
        check_urls,
        auto_check,
        expect,
        expect_fallback,
        allow_any_client_ip,
        created_at: prev.as_ref().map_or(now, |p| p.created_at),
        updated_at: now,
    };
    let proxy_or_policy_changed = proxy_raw.is_some()
        || (clear_proxy && prev.as_ref().is_some_and(|p| p.proxy_enc.is_some()))
        || prev.as_ref().is_some_and(|p| {
            p.expect != row.expect
                || p.expect_fallback != row.expect_fallback
                || p.allow_any_client_ip != row.allow_any_client_ip
                || p.auto_check != row.auto_check
                || p.check_urls != row.check_urls
        });
    // Atomically write SQLite and invalidate/insert `RouteRt` under `c.routes` (`routes -> db` leaf order)
    // so `check_route`'s 2 s cache cannot observe stale `ok` after an `expect`/policy-only upsert (`A-R7-L7`).
    {
        let mut rts = c.routes.lock().unwrap();
        c.db.upsert_managed_route(&row);
        rts.entry(id.to_string())
            .and_modify(RouteRt::reset_invalidated)
            .or_insert_with(RouteRt::new_unchecked);
    }
    if proxy_or_policy_changed
        && let GatewayPolicy::Route { route_id, .. } = c.gateway.policy()
        && route_id == id
    {
        c.gateway.abort_all_tunnels();
        emit_if_ready("gateway", json!({"event": "policy_changed", "status": gateway_status()}));
    }

    let probe_now = params.get("probe").and_then(Value::as_bool).unwrap_or(false);
    if probe_now
        && let Some(route) = find_route(id)
    {
        if !c.cfg.preflight_cmd.is_empty() && !check_preflight_pub().await {
            bail!("network preflight failed; refusing route probe for {id}");
        }
        check_route_pub(&route).await;
    }
    emit_if_ready("state_changed", json!({"route": id}));
    route_probe_info(id)
}

pub fn route_delete(params: &Value) -> Result<Value> {
    let c = ctx();
    let id = params.get("id").and_then(Value::as_str).context("route_delete requires id")?;
    ensure!(!c.cfg.routes.iter().any(|r| r.id == id), "route {id} is defined in config.toml and cannot be deleted from UI");
    // Atomically delete from SQLite and remove `RouteRt` under `c.routes` (`routes -> db` leaf order).
    let deleted = {
        let mut rts = c.routes.lock().unwrap();
        let deleted = c.db.delete_managed_route(id);
        rts.remove(id);
        deleted
    };
    c.route_check_locks.lock().unwrap().remove(id);
    // If the live gateway was bound to this route, rewrite its policy under `c.active_account` to an
    // uncreatable `!deleted:<id>` sentinel (rejected by `route_upsert`'s `[A-Za-z0-9._-]` validator)
    // so re-creating a route with the same ID can NEVER silently re-bind an orphaned account (`A-R7-M1`).
    let gw_rewritten = {
        let _active = c.active_account.lock().unwrap();
        if let GatewayPolicy::Route { route_id, strict_pin, account_id } = c.gateway.policy()
            && route_id == id
        {
            c.gateway.set_policy(GatewayPolicy::Route {
                route_id: format!("!deleted:{id}"),
                strict_pin,
                account_id,
            });
            c.gateway.abort_all_tunnels();
            true
        } else {
            false
        }
    };
    if gw_rewritten {
        emit_if_ready("gateway", json!({"event": "policy_changed", "status": gateway_status()}));
    }
    emit_if_ready("state_changed", json!({"route_deleted": id}));
    Ok(json!({ "id": id, "deleted": deleted }))
}

pub async fn route_probe(params: &Value) -> Result<Value> {
    let c = ctx();
    let id = params.get("id").and_then(Value::as_str).context("route_probe requires id")?;
    let route = find_route(id).with_context(|| format!("unknown route {id}"))?;
    if !c.cfg.preflight_cmd.is_empty() && !check_preflight_pub().await {
        bail!("network preflight failed; refusing route probe for {id}");
    }
    invalidate_route_cache(id);
    check_route_pub(&route).await;
    route_probe_info(id)
}

pub async fn route_accept(params: &Value) -> Result<Value> {
    let c = ctx();
    let id = params.get("id").and_then(Value::as_str).context("route_accept requires id")?;
    let route = find_route(id).with_context(|| format!("unknown route {id}"))?;
    if !c.cfg.preflight_cmd.is_empty() && !check_preflight_pub().await {
        bail!("network preflight failed; refusing route probe for {id}");
    }
    clear_route_pin_atomic(id);
    check_route_pub(&route).await;
    route_probe_info(id)
}

fn route_probe_info(id: &str) -> Result<Value> {
    let c = ctx();
    let r = find_route(id).with_context(|| format!("unknown route {id}"))?;
    let rt = c.routes.lock().unwrap().get(id).cloned();
    let pinned = r.pinned_label(c.db.pinned_egress(id).as_deref());
    Ok(json!({
        "id": r.id,
        "via": r.redacted_proxy(),
        "checked": rt.as_ref().is_some_and(|x| x.checked),
        "ok": rt.as_ref().is_some_and(|x| x.ok),
        "egress": rt.as_ref().map(|x| x.egress.as_str()).unwrap_or(""),
        "pinned": pinned,
        "problem": rt.as_ref().map(|x| x.problem.as_str()).unwrap_or(""),
    }))
}

pub fn egress_history() -> Value {
    let c = ctx();
    let rows: Vec<Value> = c
        .db
        .egress_history()
        .into_iter()
        .map(|(egress, account, first, last)| {
            let prefixes: Vec<String> = crate::db::egress_keys(&egress, c.cfg.unique_egress_v4_prefix, c.cfg.unique_egress_v6_prefix)
                .into_iter()
                .map(|k| k.to_string())
                .collect();
            json!({
                "egress": egress,
                "account": account,
                "prefixes": prefixes,
                "first_seen": first,
                "last_seen": last,
            })
        })
        .collect();
    json!({
        "unique_egress": c.cfg.unique_egress,
        "v4_prefix": c.cfg.unique_egress_v4_prefix,
        "v6_prefix": c.cfg.unique_egress_v6_prefix,
        "entries": rows,
    })
}

pub fn egress_forget(params: &Value) -> Result<Value> {
    let addr = params.get("address").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).context("egress_forget requires address")?;
    let removed = forget_egress_atomic(addr);
    Ok(json!({ "address": addr, "removed": removed }))
}

// ---- Vault Account RPCs ----

fn row_to_public(row: &VaultAccountRow) -> Value {
    let has_pw = AccountSecret::unseal(&data_dir(), row.secret_enc.as_deref())
        .ok()
        .is_some_and(|s| s.authme_password.as_deref().is_some_and(|p| !p.is_empty()));
    account_public_json(row, has_pw)
}

pub fn account_list() -> Value {
    let c = ctx();
    let active_id = c.active_account.lock().unwrap().clone();
    let rows: Vec<Value> = c.db.list_vault_accounts().iter().map(row_to_public).collect();
    json!({
        "active_account_id": active_id,
        "gateway": gateway_status(),
        "accounts": rows,
    })
}

pub fn account_add_cracked(params: &Value) -> Result<Value> {
    let username = params.get("username").and_then(Value::as_str).map(str::trim).unwrap_or("");
    ensure!(valid_username(username), "invalid Minecraft username {username:?} (1..=16 ASCII letters, digits, or _)");
    let password = params.get("password").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(String::from);
    let label = params.get("label").and_then(Value::as_str).unwrap_or("").trim().to_string();
    let kind = params.get("kind").and_then(Value::as_str).filter(|k| *k == "generated").unwrap_or("cracked");

    let secret = AccountSecret { authme_password: password, ..Default::default() };
    let enc = secret.seal(&data_dir())?;
    let now = now_ms();
    let row = VaultAccountRow {
        id: uuid::Uuid::new_v4().to_string(),
        kind: kind.to_string(),
        username: username.to_string(),
        player_uuid: offline_uuid(username),
        label,
        secret_enc: Some(enc),
        route_id: None,
        pin_mode: "off".to_string(),
        pinned_egress: None,
        last_checked_at: Some(now),
        last_status: "offline".to_string(),
        created_at: now,
        updated_at: now,
    };
    ctx().db.upsert_vault_account(&row);
    emit_if_ready("state_changed", json!({"account_added": row.id}));
    Ok(json!({ "account": row_to_public(&row) }))
}

pub fn account_generate_cracked(params: &Value) -> Result<Value> {
    let count = params.get("count").and_then(Value::as_u64).unwrap_or(1).clamp(1, 5000) as usize;
    let pw_mode = params.get("password_mode").and_then(Value::as_str).unwrap_or("none");
    let shared_pw = params.get("shared_password").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());

    let c = ctx();
    let existing: HashSet<String> = c.db.list_vault_accounts().into_iter().map(|a| a.username).collect();
    let names = generate_cracked_names(count, &existing);
    let now = now_ms();
    let mut rows = Vec::with_capacity(names.len());
    let mut added = Vec::with_capacity(names.len());
    for name in names {
        let pw = match pw_mode {
            "shared" => shared_pw.map(String::from),
            "random" => Some(random_password()?),
            _ => None,
        };
        let has_pw = pw.as_deref().is_some_and(|p| !p.is_empty());
        let enc = AccountSecret { authme_password: pw, ..Default::default() }.seal(&data_dir())?;
        let row = VaultAccountRow {
            id: uuid::Uuid::new_v4().to_string(),
            kind: "generated".to_string(),
            username: name.clone(),
            player_uuid: offline_uuid(&name),
            label: "Generated".to_string(),
            secret_enc: Some(enc),
            route_id: None,
            pin_mode: "off".to_string(),
            pinned_egress: None,
            last_checked_at: Some(now),
            last_status: "offline".to_string(),
            created_at: now,
            updated_at: now,
        };
        added.push(account_public_json(&row, has_pw));
        rows.push(row);
    }
    c.db.upsert_vault_accounts_batch(&rows);
    emit_if_ready("state_changed", json!({"accounts_generated": added.len()}));
    Ok(json!({ "count": added.len(), "accounts": added }))
}

pub fn account_import_lines(params: &Value) -> Result<Value> {
    let raw = params.get("lines").and_then(Value::as_str).context("account_import_lines requires lines")?;
    let pw_mode = params.get("password_mode").and_then(Value::as_str).unwrap_or("none");
    let shared_pw = params.get("shared_password").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let parsed = parse_account_lines(raw);
    let c = ctx();
    let now = now_ms();
    let mut rows = Vec::with_capacity(parsed.len());
    let mut added = Vec::with_capacity(parsed.len());
    for (name, line_pw) in parsed {
        let pw = match line_pw {
            Some(p) => Some(p),
            None => match pw_mode {
                "shared" => shared_pw.map(String::from),
                "random" => Some(random_password()?),
                _ => None,
            },
        };
        let has_pw = pw.as_deref().is_some_and(|p| !p.is_empty());
        let enc = AccountSecret { authme_password: pw, ..Default::default() }.seal(&data_dir())?;
        let row = VaultAccountRow {
            id: uuid::Uuid::new_v4().to_string(),
            kind: "generated".to_string(),
            username: name.clone(),
            player_uuid: offline_uuid(&name),
            label: "Imported".to_string(),
            secret_enc: Some(enc),
            route_id: None,
            pin_mode: "off".to_string(),
            pinned_egress: None,
            last_checked_at: Some(now),
            last_status: "offline".to_string(),
            created_at: now,
            updated_at: now,
        };
        added.push(account_public_json(&row, has_pw));
        rows.push(row);
    }
    c.db.upsert_vault_accounts_batch(&rows);
    emit_if_ready("state_changed", json!({"accounts_imported": added.len()}));
    Ok(json!({ "count": added.len(), "accounts": added }))
}

/// Canonical owner key for `egress_history`: uses Mojang player UUID when available so a
/// vault account and an Tazzyronth static worker for the same player never self-collide.
pub fn canonical_egress_owner(row: &VaultAccountRow) -> String {
    let compact: String = row.player_uuid.chars().filter(|c| *c != '-').collect::<String>().to_ascii_lowercase();
    if compact.len() == 32 && compact.bytes().all(|b| b.is_ascii_hexdigit()) {
        format!("uuid:{compact}")
    } else {
        format!("vault:{}", row.id)
    }
}

async fn verified_route_proxy(
    route_id: Option<&str>,
    require_strict: bool,
    owner_key: Option<&str>,
) -> Result<Option<ParsedProxy>> {
    let c = ctx();
    let norm_route = route_id.map(str::trim).filter(|s| !s.is_empty());
    if !c.cfg.preflight_cmd.is_empty() && !check_preflight_pub().await {
        match norm_route {
            Some(rid) => bail!("network preflight failed; refusing outbound auth traffic on route {rid}"),
            None => bail!("network preflight failed; refusing direct outbound auth traffic"),
        }
    }
    let Some(rid) = norm_route else {
        ensure!(!require_strict, "strict_pin account has no assigned route");
        return Ok(None);
    };
    let mut route = find_route(rid).with_context(|| format!("unknown route {rid}"))?;
    let has_pin = route.expect.is_some() || c.db.pinned_egress(rid).is_some();
    let must_verify = require_strict || has_pin || (route.proxy.is_none() && !route.allow_any_client_ip);
    if must_verify {
        let check_ok = check_route_pub(&route).await;
        route = find_route(rid).with_context(|| format!("route {rid} was removed during verification"))?;
        let rt = c.routes.lock().unwrap().get(rid).cloned().unwrap_or_default();
        let expected_hash = proxy_url_hash(route.proxy.as_deref());
        let rt_valid = check_ok
            && rt.checked
            && rt.checked_at.is_some()
            && rt.ok
            && rt.verified_proxy_hash == expected_hash
            && (route.proxy.is_none() || rt.proxy.is_some());
        if !rt_valid {
            let why = if !rt.problem.is_empty() {
                rt.problem
            } else if rt.verified_proxy_hash != expected_hash {
                "route proxy configuration changed during verification".into()
            } else {
                "route check failed or was invalidated".into()
            };
            bail!("route {rid} verification failed ({why}); refusing outbound auth traffic");
        }
        if require_strict {
            ensure!(
                route.has_egress_check() && !rt.egress.is_empty(),
                "strict IP pin on route {rid} requires active egress check (auto_check=true)"
            );
            if c.cfg.unique_egress
                && let Some(owner) = owner_key
                && let Err(conflict) = c.db.check_egress_conflict(
                    &rt.egress,
                    owner,
                    c.cfg.unique_egress_v4_prefix,
                    c.cfg.unique_egress_v6_prefix,
                )
            {
                bail!("IP/prefix collision on route {rid}: {}; refusing outbound auth traffic", conflict.reason());
            }
        }
    }
    route.parsed_proxy()
}

pub async fn account_add_session(params: &Value) -> Result<Value> {
    let token = params.get("token").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).context("account_add_session requires token")?;
    let route_id = params.get("route_id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let label = params.get("label").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).unwrap_or("Session Token");
    let proxy = verified_route_proxy(route_id, false, None).await?;
    let (username, player_uuid) = validate_session_token(token, proxy.as_ref()).await?;
    let now = now_ms();
    let enc = AccountSecret {
        access_token: Some(token.to_string()),
        expires_at_ms: now + 23 * 3_600_000,
        ..Default::default()
    }
    .seal(&data_dir())?;
    let row = VaultAccountRow {
        id: uuid::Uuid::new_v4().to_string(),
        kind: "session".to_string(),
        username,
        player_uuid,
        label: label.to_string(),
        secret_enc: Some(enc),
        route_id: route_id.map(String::from),
        pin_mode: if route_id.is_some() { "proxy".into() } else { "off".into() },
        pinned_egress: None,
        last_checked_at: Some(now),
        last_status: "valid".to_string(),
        created_at: now,
        updated_at: now,
    };
    let is_static = route_id.is_some_and(|rid| ctx().cfg.routes.iter().any(|r| r.id == rid));
    let row = ctx().db.insert_vault_account_checked_route(&row, is_static);
    emit_if_ready("state_changed", json!({"account_added": row.id}));
    Ok(json!({ "account": row_to_public(&row) }))
}

pub async fn account_add_altening(params: &Value) -> Result<Value> {
    let token = params.get("token").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).context("account_add_altening requires token")?;
    let route_id = params.get("route_id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let label = params.get("label").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).unwrap_or("TheAltening");
    let proxy = verified_route_proxy(route_id, false, None).await?;
    let (username, player_uuid, access_token) = authenticate_altening(token, proxy.as_ref()).await?;
    let now = now_ms();
    let enc = AccountSecret {
        access_token: Some(access_token),
        expires_at_ms: now + 5 * 60_000,
        altening_token: Some(token.to_string()),
        ..Default::default()
    }
    .seal(&data_dir())?;
    let row = VaultAccountRow {
        id: uuid::Uuid::new_v4().to_string(),
        kind: "altening".to_string(),
        username,
        player_uuid,
        label: label.to_string(),
        secret_enc: Some(enc),
        route_id: route_id.map(String::from),
        pin_mode: if route_id.is_some() { "proxy".into() } else { "off".into() },
        pinned_egress: None,
        last_checked_at: Some(now),
        last_status: "valid".to_string(),
        created_at: now,
        updated_at: now,
    };
    let is_static = route_id.is_some_and(|rid| ctx().cfg.routes.iter().any(|r| r.id == rid));
    let row = ctx().db.insert_vault_account_checked_route(&row, is_static);
    emit_if_ready("state_changed", json!({"account_added": row.id}));
    Ok(json!({ "account": row_to_public(&row) }))
}

pub async fn account_oauth_start(params: &Value) -> Result<Value> {
    let route_id = params.get("route_id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(String::from);
    let _ = verified_route_proxy(route_id.as_deref(), false, None).await?;
    // Cancel and join any stale pending OAuth listener so port 9675 is cleanly released before binding.
    let prior: Vec<(oneshot::Sender<()>, tokio::task::JoinHandle<()>)> = {
        let mut cancels = ctx().oauth_cancels.lock().unwrap();
        cancels.drain().map(|(_, entry)| entry).collect()
    };
    for (tx, handle) in prior {
        let _ = tx.send(());
        handle.abort();
        let _ = handle.await;
    }
    let pkce = generate_pkce()?;
    let (listener, redirect_uri) = bind_oauth_callback().await?;
    let auth_url = build_authorize_url(&ms_client_id(), &redirect_uri, &pkce)?;
    let session_id = uuid::Uuid::new_v4().to_string();
    let (cancel_tx, cancel_rx) = oneshot::channel();

    let sid = session_id.clone();
    let redir = redirect_uri.clone();
    let route_for_task = route_id.clone();
    let handle = tokio::spawn(async move {
        let outcome = async {
            let code = await_oauth_code(listener, &pkce.state, cancel_rx, Duration::from_secs(300)).await?;
            // Re-verify preflight and route health right before exchanging the OAuth code.
            let live_proxy = verified_route_proxy(route_for_task.as_deref(), false, None).await?;
            exchange_oauth_code(&code, &redir, &pkce.verifier, live_proxy.as_ref()).await
        }
        .await;
        ctx().oauth_cancels.lock().unwrap().remove(&sid);
        match outcome {
            Ok(auth) => {
                let dir = data_dir();
                let is_static = route_for_task
                    .as_deref()
                    .is_some_and(|rid| ctx().cfg.routes.iter().any(|r| r.id == rid));
                let stored = ctx().db.upsert_oauth_account_atomic(
                    "microsoft",
                    &auth.username,
                    &auth.uuid,
                    "Microsoft",
                    route_for_task.as_deref(),
                    is_static,
                    |prev_enc| {
                        let prev_pw = prev_enc
                            .and_then(|b| AccountSecret::unseal(&dir, Some(b)).ok())
                            .and_then(|s| s.authme_password);
                        AccountSecret {
                            refresh_token: Some(auth.refresh_token),
                            access_token: Some(auth.access_token),
                            expires_at_ms: auth.expires_at_ms,
                            authme_password: prev_pw,
                            ..Default::default()
                        }
                        .seal(&dir)
                    },
                );
                match stored {
                    Ok(row) => {
                        emit_if_ready("account_oauth_done", json!({"session_id": sid, "ok": true, "account": row_to_public(&row)}));
                        emit_if_ready("state_changed", json!({"account_added": row.id}));
                    }
                    Err(e) => {
                        emit_if_ready("account_oauth_done", json!({"session_id": sid, "ok": false, "error": format!("saving account failed: {e:#}")}));
                    }
                }
            }
            Err(e) => {
                emit_if_ready("account_oauth_done", json!({"session_id": sid, "ok": false, "error": format!("{e:#}")}));
            }
        }
    });
    ctx().oauth_cancels.lock().unwrap().insert(session_id.clone(), (cancel_tx, handle));

    Ok(json!({
        "session_id": session_id,
        "authorize_url": auth_url,
        "redirect_uri": redirect_uri,
    }))
}

pub fn account_oauth_cancel(params: &Value) -> Result<Value> {
    let mut map = ctx().oauth_cancels.lock().unwrap();
    if let Some(sid) = params.get("session_id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        let cancelled = map
            .remove(sid)
            .map(|(tx, handle)| {
                let sent = tx.send(()).is_ok();
                handle.abort();
                sent || !handle.is_finished()
            })
            .unwrap_or(false);
        Ok(json!({ "session_id": sid, "cancelled": cancelled }))
    } else {
        let mut count = 0usize;
        for (_, (tx, handle)) in map.drain() {
            let sent = tx.send(()).is_ok();
            handle.abort();
            if sent || !handle.is_finished() {
                count += 1;
            }
        }
        Ok(json!({ "cancelled": count > 0, "count": count }))
    }
}

pub fn account_prism_discover() -> Value {
    let store = prism::store();
    if !store.exists() {
        return json!({ "available": false, "path": store.display().to_string(), "accounts": [] });
    }
    let existing = ctx().db.list_vault_accounts();
    match prism::accounts(&store) {
        Ok(found) => {
            let items: Vec<Value> = found
                .into_iter()
                .map(|a| {
                    let dashed = format_dashed_uuid(&a.id);
                    let imported = existing.iter().any(|e| e.player_uuid.eq_ignore_ascii_case(&dashed) || e.username.eq_ignore_ascii_case(&a.name));
                    json!({ "id": a.id, "name": a.name, "uuid": dashed, "imported": imported })
                })
                .collect();
            json!({ "available": true, "path": store.display().to_string(), "accounts": items })
        }
        Err(e) => json!({ "available": false, "path": store.display().to_string(), "error": format!("{e:#}"), "accounts": [] }),
    }
}

pub fn account_prism_import(params: &Value) -> Result<Value> {
    let store = prism::store();
    ensure!(store.exists(), "Prism Launcher accounts.json not found at {}", store.display());
    let want_ids: Vec<String> = params
        .get("ids")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect())
        .unwrap_or_else(|| vec!["*".into()]);
    let all_found = prism::accounts(&store)?;
    let selected: Vec<prism::Found> = if want_ids.iter().any(|s| s == "*" || s == "--all") {
        all_found
    } else {
        all_found
            .into_iter()
            .filter(|f| want_ids.iter().any(|w| w.eq_ignore_ascii_case(&f.id) || w.eq_ignore_ascii_case(&f.name)))
            .collect()
    };
    let c = ctx();
    let dir = data_dir();
    let mut imported = Vec::new();
    for f in selected {
        let entry = prism::export_entry(&store, &f.id)?;
        let dashed = format_dashed_uuid(&entry.id);
        let row = c.db.upsert_oauth_account_atomic(
            "prism",
            &entry.name,
            &dashed,
            "Prism Launcher",
            None,
            false,
            |prev_enc| {
                let prev_pw = prev_enc
                    .and_then(|b| AccountSecret::unseal(&dir, Some(b)).ok())
                    .and_then(|s| s.authme_password);
                AccountSecret {
                    refresh_token: Some(entry.refresh_token),
                    access_token: entry.access_token,
                    expires_at_ms: entry.expires_at_ms,
                    altening_token: None,
                    authme_password: prev_pw,
                    msa_client_id: entry.msa_client_id,
                }
                .seal(&dir)
            },
        )?;
        imported.push(row_to_public(&row));
    }
    emit_if_ready("state_changed", json!({"prism_imported": imported.len()}));
    Ok(json!({ "count": imported.len(), "accounts": imported }))
}

pub fn account_modrinth_discover() -> Value {
    let store = modrinth::store();
    if !store.is_file() {
        return json!({ "available": false, "path": store.display().to_string(), "accounts": [] });
    }
    let existing = ctx().db.list_vault_accounts();
    match modrinth::accounts(&store) {
        Ok(found) => {
            let items: Vec<Value> = found
                .into_iter()
                .map(|a| {
                    let dashed = format_dashed_uuid(&a.id);
                    let imported = existing
                        .iter()
                        .any(|e| e.player_uuid.eq_ignore_ascii_case(&dashed) || e.username.eq_ignore_ascii_case(&a.name));
                    json!({ "id": a.id, "name": a.name, "uuid": dashed, "active": a.active, "imported": imported })
                })
                .collect();
            json!({ "available": true, "path": store.display().to_string(), "accounts": items })
        }
        Err(e) => json!({ "available": false, "path": store.display().to_string(), "error": format!("{e:#}"), "accounts": [] }),
    }
}

pub fn account_modrinth_import(params: &Value) -> Result<Value> {
    let store = modrinth::store();
    ensure!(store.is_file(), "Modrinth App database not found at {}", store.display());
    let want_ids: Vec<String> = params
        .get("ids")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect())
        .unwrap_or_else(|| vec!["*".into()]);
    let all_found = modrinth::accounts(&store)?;
    let selected: Vec<modrinth::Found> = if want_ids.iter().any(|s| s == "*" || s == "--all") {
        all_found
    } else {
        all_found
            .into_iter()
            .filter(|f| {
                let compact_f = f.id.replace('-', "");
                want_ids.iter().any(|w| {
                    w.eq_ignore_ascii_case(&f.id)
                        || w.replace('-', "").eq_ignore_ascii_case(&compact_f)
                        || w.eq_ignore_ascii_case(&f.name)
                })
            })
            .collect()
    };
    let c = ctx();
    let dir = data_dir();
    let mut imported = Vec::new();
    for f in selected {
        let entry = modrinth::export_entry(&store, &f.id)?;
        let dashed = format_dashed_uuid(&entry.id);
        let row = c.db.upsert_oauth_account_atomic(
            "modrinth",
            &entry.name,
            &dashed,
            "Modrinth App",
            None,
            false,
            |prev_enc| {
                let prev_pw = prev_enc
                    .and_then(|b| AccountSecret::unseal(&dir, Some(b)).ok())
                    .and_then(|s| s.authme_password);
                AccountSecret {
                    refresh_token: entry.refresh_token,
                    access_token: entry.access_token,
                    expires_at_ms: entry.expires_at_ms,
                    altening_token: None,
                    authme_password: prev_pw,
                    msa_client_id: Some(modrinth::CLIENT_ID.to_string()),
                }
                .seal(&dir)
            },
        )?;
        imported.push(row_to_public(&row));
    }
    emit_if_ready("state_changed", json!({"modrinth_imported": imported.len()}));
    Ok(json!({ "count": imported.len(), "accounts": imported }))
}

pub fn account_remove(params: &Value) -> Result<Value> {
    let id = params.get("id").and_then(Value::as_str).context("account_remove requires id")?;
    let c = ctx();
    let (deleted, gw_changed) = {
        let mut active = c.active_account.lock().unwrap();
        let mut gw_changed = false;
        if active.as_deref() == Some(id) {
            *active = None;
            c.gateway.set_policy(GatewayPolicy::Direct);
            gw_changed = true;
        }
        let deleted = c.db.delete_vault_account(id);
        (deleted, gw_changed)
    };
    if gw_changed {
        emit_if_ready("gateway", json!({"event": "policy_changed", "status": gateway_status()}));
    }
    emit_if_ready("state_changed", json!({"account_removed": id}));
    Ok(json!({ "id": id, "deleted": deleted }))
}

pub fn account_rename(params: &Value) -> Result<Value> {
    let id = params.get("id").and_then(Value::as_str).context("account_rename requires id")?;
    let username = params.get("username").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let label = params.get("label").and_then(Value::as_str).map(str::trim);
    ensure!(username.is_some() || label.is_some(), "account_rename requires username or label");
    let c = ctx();
    let mut row = c.db.get_vault_account(id).with_context(|| format!("unknown account {id}"))?;
    if let Some(new_name) = username {
        ensure!(valid_username(new_name), "invalid username {new_name:?}");
        ensure!(matches!(row.kind.as_str(), "cracked" | "generated"), "only cracked/generated accounts can be renamed locally");
        row.username = new_name.to_string();
        row.player_uuid = offline_uuid(new_name);
    }
    if let Some(new_label) = label {
        row.label = new_label.to_string();
    }
    row.updated_at = now_ms();
    ensure!(
        c.db.update_vault_account_identity(&row.id, &row.username, &row.player_uuid, &row.label),
        "account {id} was removed concurrently"
    );
    let updated = c.db.get_vault_account(id).with_context(|| format!("account {id} vanished"))?;
    emit_if_ready("state_changed", json!({"account_renamed": id}));
    Ok(json!({ "account": row_to_public(&updated) }))
}

pub async fn ensure_fresh_account_token_pub(row: &mut VaultAccountRow, force_check: bool, route_override: Option<&str>) -> Result<String> {
    ensure_fresh_account_token(row, force_check, route_override).await
}

fn ensure_auth_route_not_orphaned(row: &VaultAccountRow, route_override: Option<&str>) -> Result<()> {
    let norm_override = route_override.map(str::trim).filter(|s| !s.is_empty());
    let norm_row_route = row.route_id.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let eff_route = norm_override.or(norm_row_route);
    if norm_override.is_none() && eff_route.is_none() && row.pin_mode != "off" {
        bail!(
            "account {} has pin_mode={} with no assigned route (refusing direct auth request)",
            row.username,
            row.pin_mode
        );
    }
    Ok(())
}

async fn ensure_fresh_account_token(row: &mut VaultAccountRow, force_check: bool, route_override: Option<&str>) -> Result<String> {
    let c = ctx();
    if matches!(row.kind.as_str(), "cracked" | "generated") {
        c.db.update_vault_account_status(&row.id, "offline");
        row.last_status = "offline".into();
        return Ok(String::new());
    }
    let dir = data_dir();
    let mut secret = AccountSecret::unseal(&dir, row.secret_enc.as_deref())?;
    let now = now_ms();
    ensure_auth_route_not_orphaned(row, route_override)?;
    let norm_override = route_override.map(str::trim).filter(|s| !s.is_empty());
    let norm_row_route = row.route_id.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let eff_route = norm_override.or(norm_row_route);
    // Preserve strict_pin enforcement even when `route_override` is passed (e.g. `connect_dyn_bot`, `A-R7-L2`).
    let require_strict = row.pin_mode == "strict_pin";
    let owner_key = canonical_egress_owner(row);
    let proxy = verified_route_proxy(eff_route, require_strict, Some(&owner_key)).await?;

    match row.kind.as_str() {
        "session" => {
            let tok = secret.access_token.clone().context("session account has no token")?;
            if force_check || !secret.token_valid(now) {
                match validate_session_token(&tok, proxy.as_ref()).await {
                    Ok((name, uuid)) => {
                        row.username = name;
                        row.player_uuid = uuid;
                        row.last_status = "valid".into();
                        row.last_checked_at = Some(now);
                        c.db.update_vault_account_auth(&row.id, &row.username, &row.player_uuid, None, "valid", now);
                    }
                    Err(e) => {
                        c.db.update_vault_account_status(&row.id, "expired");
                        row.last_status = "expired".into();
                        return Err(e);
                    }
                }
            }
            Ok(tok)
        }
        "altening" => {
            if !force_check && secret.token_valid(now) {
                return Ok(secret.access_token.unwrap_or_default());
            }
            let alt_tok = secret.altening_token.clone().context("TheAltening account missing token")?;
            match authenticate_altening(&alt_tok, proxy.as_ref()).await {
                Ok((name, uuid, access)) => {
                    // Preserve any `authme_password` saved concurrently while HTTP awaited (`A-R8-L5`).
                    if let Some(latest_pw) = c
                        .db
                        .get_vault_account(&row.id)
                        .and_then(|r| AccountSecret::unseal(&dir, r.secret_enc.as_deref()).ok())
                        .and_then(|s| s.authme_password)
                    {
                        secret.authme_password = Some(latest_pw);
                    }
                    secret.access_token = Some(access.clone());
                    secret.expires_at_ms = now + 5 * 60_000;
                    let enc = secret.seal(&dir)?;
                    row.username = name;
                    row.player_uuid = uuid;
                    row.secret_enc = Some(enc.clone());
                    row.last_status = "valid".into();
                    row.last_checked_at = Some(now);
                    c.db.update_vault_account_auth(&row.id, &row.username, &row.player_uuid, Some(&enc), "valid", now);
                    Ok(access)
                }
                Err(e) => {
                    c.db.update_vault_account_status(&row.id, "expired");
                    row.last_status = "expired".into();
                    Err(e)
                }
            }
        }
        "microsoft" | "prism" | "modrinth" => {
            if !force_check && secret.token_valid(now) {
                return Ok(secret.access_token.unwrap_or_default());
            }
            if row.kind == "modrinth" && secret.refresh_token.as_deref().map(str::trim).unwrap_or("").is_empty() {
                let tok = secret.access_token.clone().context("Modrinth account missing refresh and access tokens; re-import from Modrinth App")?;
                match validate_session_token(&tok, proxy.as_ref()).await {
                    Ok((name, uuid)) => {
                        row.username = name;
                        row.player_uuid = uuid;
                        row.last_status = "valid".into();
                        row.last_checked_at = Some(now);
                        c.db.update_vault_account_auth(&row.id, &row.username, &row.player_uuid, None, "valid", now);
                        return Ok(tok);
                    }
                    Err(e) => {
                        c.db.update_vault_account_status(&row.id, "expired");
                        row.last_status = "expired".into();
                        return Err(e);
                    }
                }
            }
            let rt = secret.refresh_token.clone().context("account missing refresh token; sign in again")?;
            let refresh_result = if row.kind == "modrinth" {
                refresh_modrinth_token(&rt, proxy.as_ref()).await
            } else {
                let is_prism = row.kind == "prism";
                refresh_microsoft_token(&rt, is_prism, secret.msa_client_id.as_deref(), proxy.as_ref()).await
            };
            match refresh_result {
                Ok(auth) => {
                    if let Some(latest_pw) = c
                        .db
                        .get_vault_account(&row.id)
                        .and_then(|r| AccountSecret::unseal(&dir, r.secret_enc.as_deref()).ok())
                        .and_then(|s| s.authme_password)
                    {
                        secret.authme_password = Some(latest_pw);
                    }
                    secret.refresh_token = Some(auth.refresh_token);
                    secret.access_token = Some(auth.access_token.clone());
                    secret.expires_at_ms = auth.expires_at_ms;
                    let enc = secret.seal(&dir)?;
                    row.username = auth.username;
                    row.player_uuid = auth.uuid;
                    row.secret_enc = Some(enc.clone());
                    row.last_status = "valid".into();
                    row.last_checked_at = Some(now);
                    c.db.update_vault_account_auth(&row.id, &row.username, &row.player_uuid, Some(&enc), "valid", now);
                    Ok(auth.access_token)
                }
                Err((e, rotated)) => {
                    if let Some(new_rt) = rotated {
                        if let Some(latest_pw) = c
                            .db
                            .get_vault_account(&row.id)
                            .and_then(|r| AccountSecret::unseal(&dir, r.secret_enc.as_deref()).ok())
                            .and_then(|s| s.authme_password)
                        {
                            secret.authme_password = Some(latest_pw);
                        }
                        secret.refresh_token = Some(new_rt);
                        if let Ok(enc) = secret.seal(&dir) {
                            row.secret_enc = Some(enc.clone());
                            c.db.update_vault_account_secret(&row.id, &enc);
                        }
                    }
                    c.db.update_vault_account_status(&row.id, "expired");
                    row.last_status = "expired".into();
                    Err(e)
                }
            }
        }
        other => bail!("unsupported account kind {other}"),
    }
}

pub async fn account_check(params: &Value) -> Result<Value> {
    let c = ctx();
    let target_ids: Vec<String> = match params.get("id").and_then(Value::as_str) {
        Some(id) => {
            c.db.get_vault_account(id).with_context(|| format!("unknown account {id}"))?;
            vec![id.to_string()]
        }
        None => c.db.list_vault_accounts().into_iter().map(|r| r.id).collect(),
    };
    let mut results = Vec::with_capacity(target_ids.len());
    for id in target_ids {
        // Re-fetch each account immediately before checking so concurrent pin/route edits or deletions
        // made while earlier accounts awaited HTTP are always observed (`A-R7-H1`).
        let Some(mut row) = c.db.get_vault_account(&id) else {
            continue;
        };
        let outcome = ensure_fresh_account_token(&mut row, true, None).await;
        results.push(json!({
            "id": row.id,
            "username": row.username,
            "ok": outcome.is_ok(),
            "status": row.last_status,
            "error": outcome.err().map(|e| format!("{e:#}")),
        }));
    }
    emit_if_ready("state_changed", json!({"accounts_checked": results.len()}));
    Ok(json!({ "results": results }))
}

pub fn account_clear_expired() -> Value {
    let c = ctx();
    let removed = {
        let active = c.active_account.lock().unwrap();
        c.db.clear_expired_vault_accounts(active.as_deref())
    };
    emit_if_ready("state_changed", json!({"accounts_cleared": removed}));
    json!({ "removed": removed })
}

pub async fn account_set_pin(params: &Value) -> Result<Value> {
    let c = ctx();
    let id = params.get("id").and_then(Value::as_str).context("account_set_pin requires id")?;
    let pin_mode = params.get("pin_mode").and_then(Value::as_str).unwrap_or("off");
    ensure!(matches!(pin_mode, "off" | "proxy" | "strict_pin"), "pin_mode must be off, proxy, or strict_pin");
    let route_id = params.get("route_id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let pinned_egress = params.get("pinned_egress").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());

    let _ = c.db.get_vault_account(id).with_context(|| format!("unknown account {id}"))?;
    if pin_mode != "off" {
        let rid = route_id.context("route_id is required when pin_mode is proxy or strict_pin")?;
        let route = find_route(rid).with_context(|| format!("unknown route {rid}"))?;
        let verify = params.get("verify").and_then(Value::as_bool).unwrap_or(true);
        if verify && !c.cfg.preflight_cmd.is_empty() && !check_preflight_pub().await {
            bail!("network preflight failed; refusing route verification for {rid}");
        }
        let prev_pinned = c.db.pinned_egress(rid);
        if let Some(pin_ip) = pinned_egress {
            c.db.pin_egress(rid, Some(pin_ip));
        }
        invalidate_route_cache(rid);
        if verify {
            let verify_res: Result<()> = async {
                let check_ok = check_route_pub(&route).await;
                let live_route = find_route(rid).with_context(|| format!("route {rid} was removed during verification"))?;
                let expected_hash = proxy_url_hash(live_route.proxy.as_deref());
                // Re-fetch live account after `.await` and hold `c.routes` across `rt` validation +
                // `claim_egress_checked` (`routes -> db` leaf order, `A-R8-L1`).
                let live_acc = c.db.get_vault_account(id).with_context(|| format!("account {id} was removed during verification"))?;
                let rts = c.routes.lock().unwrap();
                let rt = rts.get(rid).with_context(|| format!("route {rid} was removed during verification"))?;
                let rt_valid = check_ok
                    && rt.checked
                    && rt.checked_at.is_some()
                    && rt.ok
                    && rt.verified_proxy_hash == expected_hash
                    && (live_route.proxy.is_none() || rt.proxy.is_some());
                if !rt_valid {
                    let why = if !rt.problem.is_empty() {
                        rt.problem.clone()
                    } else if rt.verified_proxy_hash != expected_hash {
                        "route proxy configuration changed during verification".into()
                    } else {
                        "route check failed or was invalidated".into()
                    };
                    bail!("route {rid} verification failed: {why}");
                }
                if pin_mode == "strict_pin" {
                    ensure!(
                        live_route.has_egress_check() && !rt.egress.is_empty(),
                        "strict_pin on route {rid} requires auto_check / egress verification"
                    );
                    if c.cfg.unique_egress {
                        let owner_key = canonical_egress_owner(&live_acc);
                        if let Err(conflict) = c.db.claim_egress_checked(&rt.egress, &owner_key, c.cfg.unique_egress_v4_prefix, c.cfg.unique_egress_v6_prefix) {
                            bail!("egress conflict for {}: {}", live_acc.username, conflict.reason());
                        }
                    }
                }
                Ok(())
            }
            .await;
            if let Err(e) = verify_res {
                if pinned_egress.is_some() {
                    let mut rts = c.routes.lock().unwrap();
                    c.db.pin_egress(rid, prev_pinned.as_deref());
                    if let Some(rt) = rts.get_mut(rid) {
                        rt.reset_invalidated();
                    }
                }
                return Err(e);
            }
        }
    }

    // Atomically persist DB pin AND update `c.gateway` under `c.active_account` (`active_account -> {db, gateway}`)
    // BEFORE running any async route probe so open stale/Direct tunnels are aborted immediately (`A-R7-M2`, `A-R8-L2`).
    let (is_active, route_live, probe_target) = {
        let active = c.active_account.lock().unwrap();
        let active_matches = active.as_deref() == Some(id);
        let route_live = pin_mode == "off" || route_id.is_some_and(|r| find_route(r).is_some());
        if !active_matches {
            ensure!(route_live, "route {} was deleted concurrently", route_id.unwrap_or(""));
        }
        let db_route = if pin_mode == "off" || !route_live {
            None
        } else {
            route_id
        };
        let existed = c.db.update_vault_account_pin(id, db_route, pin_mode, pinned_egress);
        ensure!(existed, "unknown account {id}");
        if active_matches {
            let live_policy = match (pin_mode, db_route) {
                ("off", _) => GatewayPolicy::Direct,
                (mode, Some(live_rid)) => GatewayPolicy::Route {
                    route_id: live_rid.to_string(),
                    strict_pin: mode == "strict_pin",
                    account_id: Some(id.to_string()),
                },
                (mode, None) => GatewayPolicy::Route {
                    route_id: format!("!deleted:{}", route_id.unwrap_or("unknown")),
                    strict_pin: mode == "strict_pin",
                    account_id: Some(id.to_string()),
                },
            };
            c.gateway.set_policy(live_policy);
            if pinned_egress.is_some() {
                // Force tunnel reset even when `(route_id, strict_pin)` matches prior policy (`A-R8-L2`).
                c.gateway.abort_all_tunnels();
            }
            (true, route_live, db_route.map(String::from))
        } else {
            (false, route_live, None)
        }
    };
    if is_active {
        emit_if_ready("gateway", json!({"event": "policy_changed", "status": gateway_status()}));
        if !route_live {
            emit_if_ready("state_changed", json!({"account_pin_updated": id}));
            bail!("route {} was deleted concurrently", route_id.unwrap_or(""));
        }
        if let Some(ref rid) = probe_target {
            let probe_res = probe_route_if_unchecked_for_gateway(rid).await;
            emit_if_ready("gateway", json!({"event": "route_health", "status": gateway_status()}));
            probe_res?;
        }
    }
    let updated = c.db.get_vault_account(id).context("account vanished")?;
    emit_if_ready("state_changed", json!({"account_pin_updated": id}));
    Ok(json!({ "account": row_to_public(&updated), "gateway": gateway_status() }))
}

/// Atomically claim a vault account for live interactive play in Tazzyronth:
/// 1. Yields & disconnects any Tazzyronth headless bot using the same account (`MANUAL_RESERVED`).
/// 2. Verifies preflight, pinned route health, and `egress_history` `/24` + `/48` prefix uniqueness.
/// 3. Refreshes/validates credentials and configures the fail-closed SOCKS5 gateway.
pub async fn account_claim_manual(params: &Value) -> Result<Value> {
    let c = ctx();
    let id = params.get("id").and_then(Value::as_str).context("account_claim_manual requires id")?;
    let mut row = c.db.get_vault_account(id).with_context(|| format!("unknown account {id}"))?;

    // 1. Validate IP pin fail-closed BEFORE mutating live gateway policy or yielding workers.
    let mut verified_egress: Option<String> = None;
    let policy = match (row.pin_mode.as_str(), row.route_id.as_deref().map(str::trim).filter(|s| !s.is_empty())) {
        ("off", _) => GatewayPolicy::Direct,
        ("strict_pin" | "proxy", None) => {
            bail!("account {} has pin_mode={} with no assigned route (refusing direct connection)", row.username, row.pin_mode);
        }
        (mode @ ("strict_pin" | "proxy"), Some(rid)) => {
            let strict_pin = mode == "strict_pin";
            if !c.cfg.preflight_cmd.is_empty() && !check_preflight_pub().await {
                bail!("network preflight failed; refusing to switch to IP-pinned account {}", row.username);
            }
            let route = find_route(rid).with_context(|| format!("pinned route {rid} no longer exists"))?;
            let check_ok = check_route_pub(&route).await;
            let live_route = find_route(rid).with_context(|| format!("pinned route {rid} was removed during verification"))?;
            let rt = c.routes.lock().unwrap().get(rid).cloned().unwrap_or_default();
            let expected_hash = proxy_url_hash(live_route.proxy.as_deref());
            let rt_valid = check_ok
                && rt.checked
                && rt.checked_at.is_some()
                && rt.ok
                && rt.verified_proxy_hash == expected_hash
                && (live_route.proxy.is_none() || rt.proxy.is_some());
            if strict_pin {
                if !rt_valid {
                    let why = if !rt.problem.is_empty() {
                        rt.problem.clone()
                    } else if rt.verified_proxy_hash != expected_hash {
                        "route proxy configuration changed during verification".into()
                    } else {
                        "route check failed or was invalidated".into()
                    };
                    bail!("strict IP pin on route {rid} failed ({why}); refusing switch to {}", row.username);
                }
                ensure!(
                    live_route.has_egress_check() && !rt.egress.is_empty(),
                    "strict IP pin on route {rid} requires active egress check (auto_check=true)"
                );
                verified_egress = Some(rt.egress.clone());
            }
            GatewayPolicy::Route {
                route_id: rid.to_string(),
                strict_pin,
                account_id: Some(row.id.clone()),
            }
        }
        (other, _) => bail!("account {} has unrecognized pin_mode {other:?}; refusing switch", row.username),
    };

    // 2. Check egress_history prefix collisions BEFORE making any outbound auth/token refresh requests.
    if let Some(ref egress) = verified_egress
        && c.cfg.unique_egress
    {
        let owner_key = canonical_egress_owner(&row);
        if let Err(conflict) = c.db.check_egress_conflict(
            egress,
            &owner_key,
            c.cfg.unique_egress_v4_prefix,
            c.cfg.unique_egress_v6_prefix,
        ) {
            bail!("IP/prefix collision for {}: {}", row.username, conflict.reason());
        }
    }

    // 3. Ensure fresh access token (through the route's proxy) BEFORE yielding workers or claiming egress.
    let access_token = ensure_fresh_account_token(&mut row, false, None).await?;

    // 4. Yield any running headless bot for this account BEFORE switching the player in.
    let yielded_worker = yield_worker_for_player(&row.username, &row.player_uuid).await;

    // 5. Re-probe if invalidated while refreshing token (outside `c.active_account`), verify the fresh
    //    `RouteRt` and claim its live egress atomically under `c.routes` (`routes -> db` leaf order, `A-R7-M3`),
    //    then atomically verify `(pin_mode, route_id)` didn't change mid-claim and arm `c.gateway`.
    if let GatewayPolicy::Route { ref route_id, strict_pin, .. } = policy {
        probe_route_if_unchecked_for_gateway(route_id).await?;
        if strict_pin {
            let live_acc = c.db.get_vault_account(id).with_context(|| format!("account {id} was removed during claim"))?;
            ensure!(
                live_acc.player_uuid == row.player_uuid && live_acc.username == row.username,
                "account {} was renamed during claim; retry switch",
                live_acc.username
            );
            let live_route = find_route(route_id).with_context(|| format!("pinned route {route_id} was removed during claim"))?;
            let expected_hash = proxy_url_hash(live_route.proxy.as_deref());
            let owner_key = canonical_egress_owner(&live_acc);
            let rts = c.routes.lock().unwrap();
            let rt = rts
                .get(route_id)
                .with_context(|| format!("pinned route {route_id} was removed during claim"))?;
            ensure!(
                rt.checked
                    && rt.checked_at.is_some()
                    && rt.ok
                    && rt.verified_proxy_hash == expected_hash
                    && (live_route.proxy.is_none() || rt.proxy.is_some())
                    && live_route.has_egress_check()
                    && !rt.egress.is_empty(),
                "strict IP pin on route {route_id} became unhealthy during claim; refusing switch to {}",
                row.username
            );
            if c.cfg.unique_egress
                && let Err(conflict) = c.db.claim_egress_checked(
                    &rt.egress,
                    &owner_key,
                    c.cfg.unique_egress_v4_prefix,
                    c.cfg.unique_egress_v6_prefix,
                )
            {
                bail!("IP/prefix collision for {}: {}", row.username, conflict.reason());
            }
        }
    }
    {
        // Lock order: `active_account` -> `db` and `active_account` -> `gateway` (zero `.await` held).
        let mut active = c.active_account.lock().unwrap();
        let fresh = c.db.get_vault_account(id).with_context(|| format!("account {id} was removed during claim"))?;
        ensure!(
            fresh.pin_mode == row.pin_mode
                && fresh.route_id == row.route_id
                && fresh.player_uuid == row.player_uuid
                && fresh.username == row.username,
            "account {} configuration or identity changed during claim (was {}/{:?}, now {}/{:?}); retry switch",
            fresh.username,
            row.pin_mode,
            row.route_id,
            fresh.pin_mode,
            fresh.route_id
        );
        if let GatewayPolicy::Route { ref route_id, .. } = policy {
            ensure!(find_route(route_id).is_some(), "pinned route {route_id} was removed during claim");
        }
        *active = Some(fresh.id.clone());
        c.gateway.set_policy(policy);
        row = fresh;
    }
    let gw = gateway_status();
    emit_if_ready("gateway", json!({"event": "policy_changed", "status": gw}));
    emit_if_ready(
        "state_changed",
        json!({"active_account_id": row.id, "username": row.username, "yielded_worker": yielded_worker}),
    );

    let is_online = matches!(row.kind.as_str(), "microsoft" | "prism" | "modrinth" | "session") && !access_token.is_empty();
    Ok(json!({
        "account": row_to_public(&row),
        "username": row.username,
        "player_uuid": row.player_uuid,
        "kind": row.kind,
        "online": is_online,
        "access_token": access_token,
        "yielded_worker": yielded_worker,
        "gateway": gw,
    }))
}

pub async fn account_release_manual(params: &Value) -> Result<Value> {
    let c = ctx();
    let release_worker = params.get("release_worker").and_then(Value::as_bool).unwrap_or(false);
    let explicit_id = params
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    // Atomically release `c.active_account` and disarm `c.gateway` under the same lock so a
    // concurrent `account_claim_manual` cannot have its newly armed route overwritten to `Direct`.
    let (prev_id, released_active, remaining_active) = {
        let mut active = c.active_account.lock().unwrap();
        match explicit_id {
            Some(req_id) => {
                if active.as_deref() == Some(req_id.as_str()) {
                    *active = None;
                    c.gateway.set_policy(GatewayPolicy::Direct);
                    (Some(req_id), true, None)
                } else {
                    (Some(req_id), false, active.clone())
                }
            }
            None => {
                let prev = active.take();
                c.gateway.set_policy(GatewayPolicy::Direct);
                (prev, true, None)
            }
        }
    };
    let released_worker = if release_worker
        && let Some(ref id) = prev_id
        && let Some(row) = c.db.get_vault_account(id)
    {
        let same_as_active = remaining_active
            .as_deref()
            .and_then(|aid| c.db.get_vault_account(aid))
            .is_some_and(|act| {
                let u_match = !row.username.is_empty() && act.username.eq_ignore_ascii_case(&row.username);
                let row_uuid = row.player_uuid.replace('-', "");
                let act_uuid = act.player_uuid.replace('-', "");
                let id_match = !row_uuid.is_empty() && row_uuid.eq_ignore_ascii_case(&act_uuid);
                u_match || id_match
            });
        if same_as_active {
            None
        } else {
            release_worker_for_player(&row.username, &row.player_uuid)
        }
    } else {
        None
    };
    let gw = gateway_status();
    if released_active {
        emit_if_ready("gateway", json!({"event": "policy_changed", "status": gw}));
    }
    emit_if_ready(
        "state_changed",
        json!({"active_account_id": remaining_active, "released_worker": released_worker}),
    );
    Ok(json!({
        "released_account_id": if released_active { prev_id } else { None },
        "released_active": released_active,
        "released_worker": released_worker,
        "gateway": gw,
    }))
}

pub fn account_export_token(params: &Value) -> Result<Value> {
    let id = params.get("id").and_then(Value::as_str).context("account_export_token requires id")?;
    let row = ctx().db.get_vault_account(id).with_context(|| format!("unknown account {id}"))?;
    let secret = AccountSecret::unseal(&data_dir(), row.secret_enc.as_deref())?;
    let token = secret.access_token.or(secret.altening_token).unwrap_or_default();
    ensure!(!token.is_empty(), "account {} has no exportable session token", row.username);
    Ok(json!({ "id": row.id, "username": row.username, "access_token": token }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_row(pin_mode: &str, route_id: Option<&str>) -> VaultAccountRow {
        VaultAccountRow {
            id: "acc-1".into(),
            kind: "session".into(),
            username: "Alice".into(),
            player_uuid: "0123456789abcdef0123456789abcdef".into(),
            label: String::new(),
            secret_enc: None,
            route_id: route_id.map(String::from),
            pin_mode: pin_mode.into(),
            pinned_egress: None,
            last_status: "valid".into(),
            last_checked_at: None,
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn orphaned_proxy_and_strict_pin_refuse_direct_auth() {
        assert!(ensure_auth_route_not_orphaned(&dummy_row("off", None), None).is_ok());
        assert!(ensure_auth_route_not_orphaned(&dummy_row("proxy", Some("r1")), None).is_ok());
        assert!(ensure_auth_route_not_orphaned(&dummy_row("proxy", None), Some("override-r")).is_ok());
        assert!(ensure_auth_route_not_orphaned(&dummy_row("proxy", None), None).is_err());
        assert!(ensure_auth_route_not_orphaned(&dummy_row("proxy", Some("")), None).is_err());
        assert!(ensure_auth_route_not_orphaned(&dummy_row("proxy", Some("   ")), Some("  ")).is_err());
        assert!(ensure_auth_route_not_orphaned(&dummy_row("strict_pin", None), None).is_err());
        assert!(ensure_auth_route_not_orphaned(&dummy_row("unknown", None), None).is_err());
    }
}
