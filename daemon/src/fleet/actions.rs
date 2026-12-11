//! What operator commands do: server moves, restart, takeover and release, pinning, sneaking, fixtures, locating.
use super::*;

/// Move the whole fleet to another server: everyone leaves the old one first, the
/// address is saved to the config, and then they join the new one.
pub(super) async fn set_server(address: &str) -> Result<String> {
    let c = ctx();
    crate::config::valid_server(address)?;
    // Giving the address it already has looks the name up again (its DNS record may have moved).
    let parsed = ServerAddr::try_from(address).map_err(|_| anyhow!("not a server address: {address}"))?;
    // A name is looked up through the network: not from a host that fails its preflight.
    ensure!(is_literal(&parsed) || check_preflight().await, "the network preflight is failing, so {address} cannot be looked up; nothing changed");
    // Looked up before anything changes: a typo must not take the fleet offline.
    let resolved = ResolvedAddr::new(parsed).await.map_err(|e| anyhow!("cannot find {address}: {e}"))?;
    if address != server() {
        crate::config::write_server(&c.config_path, address)?;
    }
    let ids: Vec<&str> = c.cfg.workers.iter().map(|w| w.id.as_str()).collect();
    // From here until every client carries the new address nothing may connect: a worker
    // that has already dropped would otherwise be sent straight back to the old server.
    c.moving.store(true, Ordering::SeqCst);
    for w in &ids {
        stop(w, "server changed");
    }
    wait_until(Duration::from_secs(5), || ids.iter().all(|w| !with_worker(w, |rt| rt.connected))).await;
    *c.swarm.get().expect("swarm started").address.write() = resolved.clone();
    for w in &ids {
        // A client that already exists carries its own copy of where to connect.
        if let Some(bot) = with_worker(w, |rt| {
            rt.fresh();
            rt.bot.clone()
        }) && let Some(mut opts) = bot.ecs.write().entity_mut(bot.entity).get_mut::<ConnectOpts>()
        {
            opts.address = resolved.clone();
        }
    }
    *c.server.lock().unwrap() = address.to_string();
    c.resolved.store(true, Ordering::SeqCst);
    drop_incident("health:server");
    c.moving.store(false, Ordering::SeqCst);
    for w in &ids {
        clear(&format!("health:crashloop:{w}"), format!("{w}: new server"));
    }
    let resolved_text = format_resolved(resolved.socket);
    info!("server changed to {address} -> {resolved_text}");
    Ok(format!("server is now {address} -> {resolved_text} (saved to {}); workers are joining it", c.config_path))
}

/// End this process once the command's answer is out: either for good, or replaced by
/// a fresh start of the same binary (which picks up a rebuilt one).
pub(super) fn leave(restart: bool) {
    spawn_local(async move {
        sleep(Duration::from_millis(300)).await;
        let c = ctx();
        cleanup();
        if restart {
            let failed = std::process::Command::new(&c.exe).args(&c.args).exec();
            error!("could not restart {}: {failed}", c.exe.display());
            std::process::exit(1);
        }
        std::process::exit(0);
    });
}

pub(super) fn top() -> String {
    let c = ctx();
    let u = c.usage.lock().unwrap().clone();
    let workers = c.workers.lock().unwrap().values().filter(|rt| rt.connected).count();
    let mut out = format!(
        "tazzyronth   pid {}  {:.0} MB  {:.1}% of one core  {} threads  on cpus {}\n",
        u.pid, u.rss_mb, u.cpu_pct, u.thread_count, u.allowed_cpus
    );
    if workers > 0 {
        out += &format!("           {workers} workers online share that process: {:.1} MB each on average\n", u.rss_mb / workers as f64);
    }
    for t in &u.threads {
        out += &format!("  {:<22} x{:<2} {:>5.1}%\n", t.name, t.count, t.cpu_pct);
    }
    for g in &u.clients {
        out += &format!("game client pid {}  {}  {:.0} MB  {:.1}% of one core\n", g.pid, g.player, g.rss_mb, g.cpu_pct);
    }
    let all = u.rss_mb + u.clients.iter().map(|g| g.rss_mb).sum::<f64>();
    out += &format!("total      {:.0} MB, {:.1}% of one core\n", all, u.cpu_pct + u.clients.iter().map(|g| g.cpu_pct).sum::<f64>());
    out += &format!("machine    memory {:.1} of {:.1} GB used | cpu {:.1}% over {} cores, load {:.2}", u.mem_used_mb / 1024.0, u.mem_total_mb / 1024.0, u.system_cpu_pct, u.cpu_count, u.load1);
    for g in &u.core_groups {
        out += &format!(" | {} ({}) {:.1}%", g.name, g.cpus, g.cpu_pct);
    }
    out += "\n";
    for g in &u.gpus {
        out += &format!("gpu        {} {}\n", g.device, if g.state == "suspended" { "asleep" } else { "AWAKE" });
    }
    out
}

pub(crate) async fn wait_until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + limit;
    while !done() {
        if Instant::now() > end {
            return false;
        }
        sleep(Duration::from_millis(50)).await;
    }
    true
}

pub(super) async fn takeover(w: &str) -> Result<String> {
    let c = ctx();
    ensure!(with_worker(w, |rt| rt.mode) != Mode::Manual, "{w} is already under manual control");
    let t0 = Instant::now();
    // The lease comes first: from here nothing reconnects this account.
    set_mode(w, Mode::Manual);
    begin_takeover(w);
    let busy = with_worker(w, |rt| rt.busy.clone());
    let _menu_done = timeout(Duration::from_secs(10), busy.lock()).await;
    stop(w, "manual takeover");
    let gone = wait_until(Duration::from_secs(10), || !with_worker(w, |rt| rt.connected)).await;
    ensure!(gone, "{w} did not confirm its disconnect, so no client was launched; {w} stays reserved");
    let launched = launch(w).unwrap_or_else(|e| format!("Could not launch the client ({e:#}); start it yourself."));
    let seconds = t0.elapsed().as_secs_f64();
    c.db.log(Some(w), None, &Msg::Takeover { seconds, launched: &launched });
    let from = takeover_label(w).map(|t| format!("\nYour client leaves from {t}.")).unwrap_or_default();
    Ok(format!("{w} is offline and reserved for you ({seconds:.1} s). {launched}{from}\nWhen done: tazzyronth release {w}"))
}

pub(super) fn launch(w: &str) -> Result<String> {
    let c = ctx();
    let (worker, route) = (c.cfg.worker(w), c.cfg.route_of(w));
    let args: Vec<String> = c
        .cfg
        .takeover
        .launch_cmd
        .iter()
        .map(|a| {
            a.replace("{profile}", &worker.prism_profile)
                .replace("{server}", &server())
                .replace("{worker}", w)
                .replace("{route}", &route.id)
                .replace("{proxy}", route.proxy.as_deref().unwrap_or(""))
        })
        .collect();
    let Some((program, rest)) = args.split_first() else {
        return Ok("No launch_cmd is configured; start your client yourself.".into());
    };
    let mut child = std::process::Command::new(program)
        .args(rest)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .with_context(|| format!("running {program}"))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(format!("Launched: {}", args.join(" ")))
}

pub(super) fn process_running(marker: &str) -> bool {
    let me = std::process::id().to_string();
    std::fs::read_dir("/proc").into_iter().flatten().flatten().any(|e| {
        let pid = e.file_name();
        pid.to_str().is_some_and(|p| p != me && p.bytes().all(|b| b.is_ascii_digit()))
            && std::fs::read(e.path().join("cmdline")).is_ok_and(|raw| String::from_utf8_lossy(&raw).replace('\0', " ").contains(marker))
    })
}

pub(super) async fn release(w: &str, force: bool) -> Result<String> {
    let c = ctx();
    ensure!(with_worker(w, |rt| rt.mode) == Mode::Manual, "{w} is not under manual control");
    if !force {
        // Reconnecting while the human is still on would kick them, so look first.
        let name = with_worker(w, |rt| rt.player.to_lowercase());
        let others: Vec<Client> = {
            let ws = c.workers.lock().unwrap();
            ws.iter().filter(|(id, rt)| id.as_str() != w && rt.connected).filter_map(|(_, rt)| rt.bot.clone()).collect()
        };
        let mut checked = false;
        for bot in others {
            if let Ok(tab) = bot.tab_list() {
                checked = true;
                ensure!(!tab.values().any(|p| p.profile.name.to_lowercase() == name), "{name} is still online; log out first (or: release {w} --force)");
            }
        }
        if c.cfg.takeover.watch_clients {
            checked = true;
            let running = c.usage.lock().unwrap().clients.iter().find(|g| g.player.to_lowercase() == name).map(|g| g.pid);
            if let Some(pid) = running {
                bail!("{name} is running in a game client on this machine (pid {pid}); close it first (or: release {w} --force)");
            }
        }
        let marker = &c.cfg.takeover.running_marker;
        if !marker.is_empty() {
            checked = true;
            ensure!(!process_running(marker), "a process matching {marker:?} is still running; close the client first (or: release {w} --force)");
        }
        ensure!(checked, "cannot tell whether your client is offline (no other worker online, no running_marker set); if it is: release {w} --force");
    }
    // Back to what it was before: a worker you had paused stays paused.
    let mode = Mode::parse(&c.db.release_account(w));
    with_worker(w, |rt| {
        rt.mode = mode;
        rt.fresh();
    });
    clear(&format!("health:crashloop:{w}"), format!("{w} released"));
    repin(w);
    c.db.takeover_end(w, force);
    c.db.log(Some(w), None, &Msg::Release { forced: force });
    Ok(format!("{w} handed back to its worker{}", if mode == Mode::Paused { " (still paused, as it was: tazzyronth resume)" } else { "" }))
}

/// Pin or unpin how `name`'s manual game (Prism, through `tazzyronth play`) leaves: through its route's pinned
/// address, or from this machine's own network. Unpinning cuts any live pinned game first, so nothing of that
/// session ever leaves from this machine's address; if the cut fails, nothing changes. Workers always stay pinned.
pub(super) fn set_pinned(name: &str, pinned: bool) -> Result<String> {
    let c = ctx();
    let player = c
        .cfg
        .workers
        .iter()
        .find(|w| w.id.eq_ignore_ascii_case(name) || w.player().eq_ignore_ascii_case(name))
        .map(|w| w.player())
        .or_else(|| c.cfg.clients.iter().find(|x| x.player.eq_ignore_ascii_case(name)).map(|x| x.player.as_str()))
        .with_context(|| format!("{name} is neither a worker nor a [[client]]"))?;
    let route = c.cfg.client_route(player).with_context(|| format!("{player} has no route"))?;
    ensure!(!route.allow_any_client_ip, "{player}'s route {} lets its game use this machine's network anyway (allow_any_client_ip)", route.id);
    if pinned {
        c.db.set_unpinned(player, false);
        c.db.log(None, None, &Msg::Pinned { player, pinned: true, cut: 0 });
        return Ok(format!("{player} pinned: its game leaves through route {} from its next launch", route.id));
    }
    let cut = crate::pins::cut(player)?;
    c.db.set_unpinned(player, true);
    c.db.log(None, None, &Msg::Pinned { player, pinned: false, cut });
    let cut_note = if cut > 0 { format!("; its pinned game was closed ({cut})") } else { String::new() };
    Ok(format!("{player} unpinned: its next game leaves from this machine's own network{cut_note}. Release re-pins a worker."))
}

pub(super) fn set_sneak(w: &str, mode: Option<&str>) -> Result<String> {
    let want = match mode {
        None => None,
        Some("on" | "true") => Some(true),
        Some("off" | "false") => Some(false),
        Some(_) => bail!("usage: sneak <worker> [on|off]"),
    };
    let (on, connected, interacting) = with_worker(w, |rt| {
        rt.sneak = want.unwrap_or(!rt.sneak);
        (rt.sneak, rt.connected, rt.interacting)
    });
    let note = if !connected {
        " (offline; will apply on join)"
    } else if on && interacting {
        " (will crouch once spawner interaction ends)"
    } else {
        ""
    };
    Ok(format!("{w} sneak {}{note}", if on { "on" } else { "off" }))
}

/// Fixture recorder. Walks the navigation clicks of the farm's action and writes each
/// menu the worker sees to a file; the action's own click (the last step) is never
/// taken. With `learn`, what it saw becomes (or narrows) the approved fingerprint.
pub(super) async fn record(farm: &Farm, learn: bool, reset: bool) -> Result<String> {
    let c = ctx();
    let steps = c.cfg.steps(farm);
    let (bot, busy, connected) = with_worker(&farm.worker, |rt| (rt.bot.clone(), rt.busy.clone(), rt.connected));
    let bot = bot.filter(|_| connected).with_context(|| format!("worker {} is not connected", farm.worker))?;
    let own: Vec<String> = c.workers.lock().unwrap().values().map(|rt| rt.player.clone()).filter(|p| !p.is_empty()).collect();
    let _busy = busy.lock().await;
    let stand = StandGuard::enter(&farm.worker, &bot).await;
    let corr = new_id();
    c.db.log(Some(&farm.worker), Some(&corr), &Msg::InspectMenu { farm: &farm.id, learn });
    let result: Result<(String, usize)> = async {
        in_world(&bot, farm)?;
        let mut snap = menu::open_root(&bot, block(farm)).await?;
        std::fs::create_dir_all(&c.cfg.fixtures)?;
        let (mut out, mut reached) = (String::new(), 0);
        for (i, step) in steps.iter().enumerate() {
            let path = c.cfg.fixtures.join(format!("{}-{}-menu{i}.json", farm.id, now_ms() / 1000));
            let mut text = serde_json::to_string_pretty(&menu::fixture(&bot)?.context("the menu closed")?)?;
            // Redacted: the fixture names no account.
            for name in &own {
                text = text.replace(name.as_str(), "<worker>");
            }
            std::fs::write(&path, text)?;
            saw_menu(farm, i, &snap, &corr);
            out += &format!("menu {i}: {:?} ({}) -> {}\n", snap.title, snap.kind, path.display());
            for s in &snap.slots {
                out += &format!("  slot {:>2}  {:<24} {}\n", s.slot, s.item, s.name.as_deref().unwrap_or(""));
            }
            // A menu is recorded as approved only if this step's own rule recognises it:
            // approving whatever happens to be open would teach the fingerprint the wrong menu.
            let slot = match step.find(&snap) {
                Ok(slot) => slot,
                Err(e) => {
                    out += &format!("stopped here: {e:#}\n");
                    break;
                }
            };
            if learn {
                let mine = Fingerprint::of_step(&snap, Some(step));
                let (print, n) = match c.db.fingerprint(&farm.id, i).filter(|_| !reset) {
                    Some((old, n)) => (old.merge(&mine, Some(step))?, n + 1),
                    None => (mine, 1),
                };
                c.db.set_fingerprint(&farm.id, i, &print, n);
                let title = if print.title.is_none() { ", title varies" } else { "" };
                out += &format!("  approved: {} fixed items from {n} fixture(s){title}\n", print.items.len() + print.lore_items.len());
            }
            reached = i + 1;
            if reached == steps.len() {
                break;
            }
            match menu::click(&bot, &snap, slot).await? {
                After::Menu(s) => snap = s,
                After::Same => {
                    out += &format!("stopped here: the click for step {} opened no menu (a sell button needs something to sell)\n", i + 1);
                    break;
                }
                After::Closed => {
                    out += "stopped here: the menu closed\n";
                    break;
                }
            }
        }
        Ok((out, reached))
    }
    .await;
    menu::close(&bot);
    stand.finish().await;
    let (out, reached) = result?;
    if learn && reached == steps.len() && c.db.farm(&farm.id).state == "NEEDS_OPERATOR" {
        c.db.farm_reset(&farm.id, false);
        clear(&format!("health:operator:{}", farm.id), format!("farm {} approved", farm.id));
    }
    Ok(out)
}

pub(super) fn locate_worker(w: &str) -> Result<String> {
    let (bot, connected, since, chat, trace, sidebar, sneak, interacting, rt_crouching) = with_worker(w, |rt| {
        (rt.bot.clone(), rt.connected, rt.since, rt.chat.clone(), rt.trace.clone(), rt.sidebar.clone(), rt.sneak, rt.interacting, rt.crouching)
    });
    let bot = bot.filter(|_| connected).with_context(|| format!("worker {w} is not connected"))?;
    let world_name = bot.world_name()?.0.to_string();
    let pos = bot.position()?;
    let eye = bot.eye_position()?;
    let look = bot.component::<azalea::entity::LookDirection>().ok().map(|l| *l);
    let hit = bot.hit_result().ok();
    let held_slot = bot.selected_hotbar_slot().ok();
    let held = bot.get_held_item().ok();
    let trying_crouch = bot.component::<ClientMovementState>().ok().map(|p| p.trying_to_crouch).unwrap_or(false);
    let sent_shift = bot.component::<LastSentInput>().ok().map(|i| i.0.shift);
    let pose = bot.component::<Pose>().ok().map(|p| *p);
    let crouching_comp = bot.component::<Crouching>().ok().map(|c| **c);
    let mut out = format!(
        "worker {w} | connected {} | world {world_name}\npos: ({:.2}, {:.2}, {:.2}) eye: ({:.2}, {:.2}, {:.2}) look: {:?}\nsneak: toggle={sneak} interacting={interacting} trying={trying_crouch} sent_shift={sent_shift:?} tracked={rt_crouching} pose={pose:?} crouching={crouching_comp:?}\nhit: {:?}\nheld slot {:?}: {:?}\n",
        since.map_or("-".into(), |t| span(t.elapsed().as_millis() as i64)),
        pos.x,
        pos.y,
        pos.z,
        eye.x,
        eye.y,
        eye.z,
        look,
        hit,
        held_slot,
        held.as_ref().map(|s| (s.kind(), s.count()))
    );
    if let Ok(m) = bot.menu() {
        let slots = m.slots();
        out += "hotbar:\n";
        for i in 36..45 {
            if let Some(s) = slots.get(i).filter(|s| s.is_present()) {
                out += &format!("  hotbar[{}] (slot {i}): {:?} x{}\n", i - 36, s.kind(), s.count());
            }
        }
    }
    if let Ok(world) = bot.world() {
        let wlock = world.read();
        let (cx, cy, cz) = (eye.x.floor() as i32, eye.y.floor() as i32, eye.z.floor() as i32);
        let mut notable = Vec::new();
        for dx in -5..=5 {
            for dy in -4..=4 {
                for dz in -5..=5 {
                    let bp = BlockPos::new(cx + dx, cy + dy, cz + dz);
                    let dist = eye.distance_to(bp.center());
                    if dist > 5.0 {
                        continue;
                    }
                    if let Some(bs) = wlock.get_block_state(bp) {
                        let id = bs.to_trait().id();
                        if !matches!(id, "air" | "cave_air" | "void_air" | "bedrock" | "deepslate" | "stone" | "tuff") {
                            notable.push((dist, bp, id));
                        }
                    }
                }
            }
        }
        notable.sort_by(|a, b| a.0.total_cmp(&b.0));
        out += "nearby notable blocks (<=5.0m):\n";
        for (dist, bp, id) in notable.iter().take(40) {
            out += &format!("  [{}, {}, {}]  {id:<24} dist={dist:.2}\n", bp.x, bp.y, bp.z);
        }
    }
    if !sidebar.is_empty() {
        let mut lines: Vec<_> = sidebar.into_iter().collect();
        lines.sort_by(|a, b| a.0.cmp(&b.0));
        out += "sidebar:\n";
        for (k, v) in lines {
            out += &format!("  {k}: {v}\n");
        }
    }
    if !chat.is_empty() {
        out += "recent chat:\n";
        for line in &chat {
            out += &format!("  {line}\n");
        }
    }
    if !trace.is_empty() {
        out += "recent packets (last 30):\n";
        for line in trace.iter().rev().take(30).rev() {
            out += &format!("  {line}\n");
        }
    }
    Ok(out)
}
