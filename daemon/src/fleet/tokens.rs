//! Account tokens: loading, renewing, refreshing.
use super::*;

/// Sign in the Microsoft accounts that are not loaded yet. One that needs a browser
/// sign-in stays offline and is reported; the rest of the fleet is not held up by it.
pub(super) async fn ensure_accounts() {
    let c = ctx();
    let Some((plain, _)) = &c.token_cache else { return };
    let mut loaded = false;
    for w in &c.cfg.workers {
        if with_worker(&w.id, |rt| rt.account.is_some()) {
            continue;
        }
        let key = format!("health:signin:{}", w.id);
        // Without usable tokens the library asks for a browser sign-in and waits; nobody would see that here.
        match timeout(Duration::from_secs(45), crate::account(plain, w)).await {
            Ok(Ok(account)) => {
                let loaded_uuid = account.uuid().simple().to_string();
                c.db.set_account_uuid(&w.account, &loaded_uuid);
                let canon = canonical_worker_egress_owner(w, Some(&loaded_uuid));
                if canon != w.account {
                    c.db.migrate_egress_owner(&w.account, &canon);
                }
                with_worker(&w.id, |rt| {
                    rt.player = account.username().to_string();
                    rt.account = Some(account);
                    rt.fresh();
                });
                invalidate_route_cache(&w.route);
                clear(&key, format!("{}: signed in", w.id));
                loaded = true;
            }
            other => {
                // The reason stays in the local log; an auth error has no place in Discord.
                error!("{}: sign-in failed: {}", w.id, other.map_or_else(|_| "no answer; Microsoft is probably asking for a browser sign-in".into(), |r| format!("{:#}", r.unwrap_err())));
                raise(
                    &key,
                    format!("{}: needs a fresh sign-in and stays offline until then", w.id),
                    vec![("worker", w.id.clone()), ("farms", farm_names(&w.id)), ("action", format!("tazzyronth login {}", w.id))],
                );
            }
        }
    }
    if loaded {
        seal_tokens().await;
    }
}

/// Sign in Microsoft accounts the first time the host passes its preflight (at startup,
/// or once preflight recovers after starting offline, e.g. right after a reboot).
pub(super) async fn ensure_accounts_once() {
    let c = ctx();
    if c.accounts_loaded.load(Ordering::SeqCst) || !host_ok().await {
        return;
    }
    c.accounts_loaded.store(true, Ordering::SeqCst);
    ensure_accounts().await;
}

/// Whether the host passes its preflight, checking again if the last look is old.
pub(super) async fn host_ok() -> bool {
    let c = ctx();
    if c.preflight_at.lock().unwrap().is_none_or(|t| t.elapsed() > FRESH) {
        check_preflight().await;
    }
    c.preflight_ok.load(Ordering::SeqCst)
}

/// Renew one account's Minecraft token if that is due. An account from Prism is renewed
/// here first; the library then only picks the new token up (see prism.rs).
pub(super) async fn renew(w: &Worker, account: &Account) -> Result<(), String> {
    if let (Some(key), Some((plain, _))) = (w.account.strip_prefix("prism:"), &ctx().token_cache) {
        crate::prism::renew(plain, key, crate::prism::MARGIN).await.map_err(|e| format!("{e:#}"))?;
    } else if let (Some(key), Some((plain, _))) = (w.account.strip_prefix("modrinth:"), &ctx().token_cache) {
        crate::modrinth::renew(plain, key, crate::modrinth::MARGIN).await.map_err(|e| format!("{e:#}"))?;
    }
    account.refresh().await.map_err(|e| e.to_string())
}

pub(super) fn renewal_failed(w: &str, e: &str) {
    // The reason stays in the local log; an auth error has no place in Discord.
    error!("{w}: token renewal failed: {e}");
    raise(
        &format!("health:signin:{w}"),
        format!("{w}: its sign-in could not be renewed; it cannot rejoin until that is fixed"),
        vec![("worker", w.into()), ("farms", farm_names(w)), ("action", format!("tazzyronth login {w}"))],
    );
}

/// Renew account tokens. A Minecraft token lasts about a day and is only needed to
/// join: an open session outlives it, and a join refused for a stale token renews it
/// by itself. Doing it here as well finds out when a sign-in has stopped working
/// within the hour after the token ran out, not at the next forced rejoin.
pub(super) async fn refresh_tokens(only: Option<&str>) -> String {
    let c = ctx();
    // Nothing goes to Microsoft from a host that is not in the required state.
    if !host_ok().await {
        return "held: the network preflight is failing, so nothing is sent to Microsoft\n".into();
    }
    c.accounts_loaded.store(true, Ordering::SeqCst);
    ensure_accounts().await;
    let mut out = String::new();
    for w in c.cfg.workers.iter().filter(|w| only.is_none_or(|id| id == w.id)) {
        let Some(account) = with_worker(&w.id, |rt| rt.account.clone()) else {
            out += &format!("{:<12} NOT SIGNED IN: tazzyronth login {}\n", w.id, w.id);
            continue;
        };
        // Failure injection for the test (debug builds only): a real failure needs a revoked Microsoft sign-in.
        // The variable names a file; renewal fails for the worker written in it, for as long as it is there.
        let forced = cfg!(debug_assertions)
            && std::env::var("TAZZY_TEST_REFRESH_FAIL").is_ok_and(|file| std::fs::read_to_string(file).is_ok_and(|id| id.trim() == w.id));
        // Without a usable sign-in the library waits for someone to sign in by browser; do not wait with it.
        let result = match timeout(Duration::from_secs(60), renew(w, &account)).await {
            _ if forced => Err("refused (test)".to_string()),
            Ok(result) => result,
            Err(_) => Err("no answer within a minute; it is probably asking for a browser sign-in".to_string()),
        };
        c.db.log(Some(&w.id), None, &Msg::TokenRefresh { ok: result.is_ok() });
        let key = format!("health:signin:{}", w.id);
        match result {
            Ok(()) => {
                // A sign-in that works again lifts what its failure caused: the worker may rejoin at once.
                if c.incidents.lock().unwrap().contains(&key) {
                    with_worker(&w.id, WorkerRt::fresh);
                    clear(&format!("health:crashloop:{}", w.id), format!("{}: signed in again, reconnecting", w.id));
                }
                clear(&key, format!("{}: sign-in works again", w.id));
                out += &format!("{:<12} token good\n", w.id);
            }
            Err(e) => {
                renewal_failed(&w.id, &e);
                out += &format!("{:<12} RENEWAL FAILED: {e}\n", w.id);
            }
        }
    }
    seal_tokens().await;
    out
}
