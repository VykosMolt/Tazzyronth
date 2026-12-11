//! What the protocol guard counts and reports, and the daily database backup.
use super::*;

/// EP lets a local server's packs come from local addresses.
pub(super) fn server_is_local() -> bool {
    let server = &server();
    let host = server.strip_prefix('[').and_then(|s| s.split(']').next()).or_else(|| server.rsplit_once(':').map(|(h, _)| h)).unwrap_or(server);
    guard::is_local_host(host)
}

/// A server pushed a resource pack. It is acknowledged and never fetched.
pub fn pack_pushed(w: &str, url: &str, hash: &str) {
    guard_event(w, Kind::Pack, "");
    if let Some(host) = guard::url_host(url)
        && guard::is_local_host(host)
        && !server_is_local()
    {
        guard_event(w, Kind::LocalUrl, host);
    }
    if with_worker(w, |rt| rt.guard.track.record(url, hash, now_ms() as u64)) {
        guard_event(w, Kind::TrackPack, "");
    }
}

/// Count it, and tell the operator when it is something a server should not be doing.
pub fn guard_event(w: &str, kind: Kind, detail: &str) {
    let c = ctx();
    // What a server wrote ends up in an alert, so keep it short and plain.
    let detail: String = detail.chars().filter(|ch| !ch.is_control()).take(80).collect();
    let cooldown = Duration::from_secs_f64(c.cfg.guard.alert_cooldown_secs);
    let due = with_worker(w, |rt| {
        *rt.guard.counts.entry(kind).or_default() += 1;
        let due = kind.alert().is_some() && rt.guard.alerted.get(&kind).is_none_or(|t| t.elapsed() >= cooldown);
        if due {
            rt.guard.alerted.insert(kind, Instant::now());
        }
        due
    });
    if let (true, Some(text)) = (due, kind.alert()) {
        c.db.log(Some(w), None, &Msg::GuardEvent { kind: kind.name(), detail: &detail });
        let mut fields = vec![("worker", w.to_string())];
        if !detail.is_empty() {
            fields.push(("target", detail));
        }
        alert("HEALTH", format!("{w}: {text}"), fields);
    }
}

pub(super) fn guard_report() -> String {
    let c = ctx();
    let mut out = format!(
        "resource packs: acknowledged, never fetched | transfers: ignored | sign editors: not answered | chat signing: {} | one address per account: {}\n",
        if c.cfg.guard.chat_signing { "on" } else { "off" },
        if c.cfg.unique_egress {
            format!(
                "enforced (v4 /{}, v6 /{}{})",
                c.cfg.unique_egress_v4_prefix,
                c.cfg.unique_egress_v6_prefix,
                if c.cfg.require_ipv6 { ", ipv6 required" } else { "" }
            )
        } else {
            "OFF".into()
        }
    );
    let ws = c.workers.lock().unwrap();
    for w in &c.cfg.workers {
        let seen: Vec<String> = Kind::ALL.iter().filter_map(|k| ws[&w.id].guard.counts.get(k).map(|n| format!("{} {n}", k.name()))).collect();
        out += &format!("{:<12} {}\n", w.id, if seen.is_empty() { "nothing from the server".into() } else { seen.join(", ") });
    }
    drop(ws);
    // The ledger names an account by its canonical key (uuid:...); older rows by the config's account.
    let owners: Vec<(String, &Worker)> = c.cfg.workers.iter().map(|w| (worker_egress_owner(w), w)).collect();
    for (egress, account, first, last) in c.db.egress_history() {
        let owner = owners.iter().find(|(key, w)| *key == account || w.account == account).map_or("(no worker now)", |(_, w)| w.id.as_str());
        let prefixes = crate::db::egress_prefix_summary(&egress, c.cfg.unique_egress_v4_prefix, c.cfg.unique_egress_v6_prefix);
        let suffix = if prefixes.is_empty() { String::new() } else { format!(" [{prefixes}]") };
        out += &format!("address {egress:<40} belongs to {owner}, first used {}, last {}{suffix}\n", clock(first), clock(last));
    }
    out
}

/// One copy of the state database per day, the newest `backup_keep` kept.
pub(super) async fn backup_loop() {
    let c = ctx();
    let dir = &c.cfg.backups;
    loop {
        let today = dir.join(format!("tazzyronth-{}.db", date(now_ms())));
        if !today.exists() {
            let made = std::fs::create_dir_all(dir).map_err(anyhow::Error::from).and_then(|_| c.db.backup(&today.to_string_lossy()));
            match made {
                Err(e) => error!("backup failed: {e:#}"),
                Ok(()) => {
                    let mut old: Vec<_> = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).collect();
                    old.retain(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("tazzyronth-") && n.ends_with(".db")));
                    old.sort();
                    for path in old.iter().rev().skip(c.cfg.backup_keep) {
                        let _ = std::fs::remove_file(path);
                    }
                }
            }
        }
        sleep(Duration::from_secs(3600)).await;
    }
}
