//! Watching for players near the workers.
use super::*;

pub(super) async fn watch_loop() {
    let c = ctx();
    let mut written: HashMap<(String, String), Instant> = HashMap::new();
    let mut pruned = Instant::now();
    let mut packets = PACKETS.load(Ordering::Relaxed);
    loop {
        // This task shares a thread with the client engine, so how late it wakes is the engine's lag.
        let slept = Instant::now();
        sleep(Duration::from_millis(500)).await;
        let took = slept.elapsed().as_secs_f64();
        let now_packets = PACKETS.load(Ordering::Relaxed);
        {
            let mut m = c.metrics.lock().unwrap();
            let lag = (took - 0.5).max(0.0) * 1000.0;
            m.lag_avg_ms = 0.9 * m.lag_avg_ms + 0.1 * lag;
            m.lag_max_ms = m.lag_max_ms.max(lag);
            m.packets_per_sec = 0.8 * m.packets_per_sec + 0.2 * (now_packets - packets) as f64 / took;
        }
        packets = now_packets;
        let bots: Vec<(String, Client)> = {
            let ws = c.workers.lock().unwrap();
            ws.iter().filter(|(_, rt)| rt.connected).filter_map(|(id, rt)| Some((id.clone(), rt.bot.clone()?))).collect()
        };
        // The fleet's own players and the ignore list. Rebuilt each pass: an account signed in later gets its name then.
        let ignored: HashSet<String> = {
            let ws = c.workers.lock().unwrap();
            ws.values().map(|rt| rt.player.to_lowercase()).chain(c.cfg.watch.ignore_players.iter().map(|s| s.to_lowercase())).collect()
        };
        for (w, bot) in bots {
            let age = bot.component::<LastPacket>().ok().map(|p| p.0.elapsed());
            let fresh = age.filter(|a| a.as_secs_f64() <= c.cfg.watch.stale_secs);
            with_worker(&w, |rt| rt.data_age = fresh);
            let key = format!("health:stale:{w}");
            let Some(age) = fresh else {
                // No data is not the same as nobody there: leave the tracker untouched.
                raise(&key, format!("{w}: entity data is stale"), vec![("worker", w.clone()), ("farms", farm_names(&w))]);
                continue;
            };
            clear(&key, format!("{w}: entity data is fresh again"));
            let (Ok(me), Ok(players)) = (bot.position(), bot.nearby_players()) else { continue };
            // A server can send a position that is not a number; nothing can be measured from one.
            if !(me.x.is_finite() && me.y.is_finite() && me.z.is_finite()) {
                continue;
            }
            let tab = bot.tab_list().unwrap_or_default();
            let seen: Vec<Seen> = players
                .iter()
                .filter_map(|p| {
                    // The world is shared between workers; count only what this one's server connection delivered.
                    if !p.component::<LoadedBy>().is_ok_and(|by| by.contains(&bot.entity)) {
                        return None;
                    }
                    let (uuid, pos) = (p.uuid().ok()?, p.position().ok()?);
                    // Tab list first, then the profile the entity itself carries.
                    let name = tab
                        .get(&uuid)
                        .map(|i| i.profile.name.clone())
                        .or_else(|| p.component::<GameProfileComponent>().ok().map(|g| g.name.clone()));
                    // The ignore list takes names and UUIDs.
                    if ignored.contains(&uuid.to_string()) || name.as_ref().is_some_and(|n| ignored.contains(&n.to_lowercase())) {
                        return None;
                    }
                    let (dx, dy, dz) = (pos.x - me.x, pos.y - me.y, pos.z - me.z);
                    if !(dx.is_finite() && dy.is_finite() && dz.is_finite()) {
                        return None;
                    }
                    Some(Seen { uuid: uuid.to_string(), name, d3: (dx * dx + dy * dy + dz * dz).sqrt(), dh: (dx * dx + dz * dz).sqrt(), dy })
                })
                .collect();
            let dimension = bot.world_name().map_or_else(|_| "unknown".into(), |n| n.0.to_string());
            let alerts = c.tracker.lock().unwrap().sample(&w, &seen, Instant::now(), &c.cfg.watch);
            let alerted: HashSet<String> = alerts.iter().map(|a| a.uuid.clone()).collect();
            for a in alerts {
                proximity_alert(&w, &dimension, a, age);
            }
            // Short-retention log of what was seen: every 5 s per player, and at each alert.
            let view = c.tracker.lock().unwrap().view(&w);
            let rows: Vec<Observation> = view
                .iter()
                .filter(|v| {
                    let k = (w.clone(), v.uuid.clone());
                    let due = alerted.contains(&v.uuid) || written.get(&k).is_none_or(|t| t.elapsed() >= Duration::from_secs(5));
                    if due {
                        written.insert(k, Instant::now());
                    }
                    due
                })
                .map(|v| Observation {
                    worker: &w,
                    uuid: &v.uuid,
                    name: v.name.as_deref(),
                    dimension: &dimension,
                    distance: v.d3,
                    horizontal: v.dh,
                    vertical: v.dy,
                    closing: v.closing,
                    level: v.level.name(),
                })
                .collect();
            c.db.observe(&rows);
        }
        if pruned.elapsed() > Duration::from_secs(600) {
            pruned = Instant::now();
            c.db.prune_observations((c.cfg.watch.observation_retention_hours * 3_600_000.0) as i64);
            written.retain(|_, t| t.elapsed() < Duration::from_secs(60));
        }
    }
}

pub(super) fn proximity_alert(w: &str, dimension: &str, a: watch::Alert, age: Duration) {
    let c = ctx();
    let key = format!("prox:{w}:{}", a.uuid);
    let who = a.name.clone().unwrap_or_else(|| a.uuid.clone());
    let level = match a.kind {
        AlertKind::Recovered => "RECOVERED",
        AlertKind::Critical => "CRITICAL",
        AlertKind::Warning => "WARNING",
    };
    c.db.log(Some(w), None, &Msg::EntityObserved { player: &who, uuid: &a.uuid, level, distance: a.d3, closing: a.closing });
    if a.kind == AlertKind::Recovered {
        c.db.close_incident(&key);
        alert(
            "RECOVERED",
            format!("{who} is no longer near {w}"),
            vec![
                ("worker", w.into()),
                ("farms", farm_names(w)),
                // An incident carried over a restart whose player never came back has no distance to show.
                ("closest", if a.closest.is_finite() { format!("{:.1} blocks", a.closest) } else { "unknown".into() }),
                ("observed for", span(a.duration.as_millis() as i64)),
            ],
        );
        return;
    }
    c.db.open_incident(&key, level, &who);
    // Distances only: coordinates never leave this machine. A detection is posted several times.
    send_alert(
        level,
        // The essentials are in the title: it is what a phone notification shows.
        format!("{who} {} {w} ({:.1} blocks away{})", if a.approaching { "approaching" } else { "near" }, a.d3, match a.dy {
            d if d.abs() < 0.5 => String::new(),
            d if d > 0.0 => format!(", {d:.1} above"),
            d => format!(", {:.1} below", -d),
        }),
        vec![
            ("worker", w.into()),
            ("farms", farm_names(w)),
            ("player", who),
            ("uuid", a.uuid),
            ("dimension", dimension.into()),
            ("distance", format!("{:.1} blocks", a.d3)),
            ("horizontal", format!("{:.1} blocks", a.dh)),
            ("vertical", height(a.dy)),
            ("closing speed", a.closing.map_or_else(|| "unknown".into(), |v| format!("{v:+.1} blocks/s"))),
            ("observed_at", format!("<t:{}:T>", now_ms() / 1000)),
            ("observation_age_ms", age.as_millis().to_string()),
        ],
        c.cfg.notify.repeat.max(1),
    );
}
