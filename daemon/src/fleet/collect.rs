//! Farm collection: walking a spawner's menus and the sale schedule.
use super::*;

pub(super) fn stage(farm: &str, s: &str) {
    ctx().db.set_farm_state(farm, s);
    // Failure injection for the interrupted-action test, in debug builds only. SIGKILL, not
    // abort(): it dies just as abruptly but leaves no core dump and raises no crash notification.
    if cfg!(debug_assertions) && std::env::var("TAZZY_CRASH_AT").as_deref() == Ok(s) {
        unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
    }
}

pub(super) fn block(farm: &Farm) -> BlockPos {
    BlockPos::new(farm.block[0], farm.block[1], farm.block[2])
}

/// The same coordinates in another dimension are a different block.
pub(super) fn in_world(bot: &Client, farm: &Farm) -> Result<()> {
    let here = bot.world_name()?.0.to_string();
    let short = |s: &str| s.trim_start_matches("minecraft:").to_string();
    ensure!(short(&here) == short(&farm.world), "worker is in {here}, the farm is in {}", farm.world);
    Ok(())
}

pub(super) fn saw_menu(farm: &Farm, step: usize, snap: &Snapshot, corr: &str) {
    let msg = Msg::MenuSnapshot { farm: &farm.id, step, kind: &snap.kind, title: &snap.title, items: snap.slots.len() };
    ctx().db.log(Some(&farm.worker), Some(corr), &msg);
}

pub(super) enum Done {
    Sold(f64, f64),
    Reconciled(f64, f64),
    Nothing,
}

/// How far a collection got, for when it ends in an error.
#[derive(Default)]
pub(super) struct Progress {
    attempt: Option<i64>,
    /// The action's own click was sent. From here an error means the outcome is unknown.
    acted: bool,
}

/// An error after the action click leaves the attempt row open: the next run settles
/// it by comparing the gauge before clicking anything.
pub(super) async fn collect(bot: &Client, farm: &Farm, prints: &[Fingerprint], corr: &str, progress: &mut Progress) -> Result<Done> {
    let c = ctx();
    let (adapter, steps) = (c.cfg.adapter(farm), c.cfg.steps(farm));
    let w = Some(farm.worker.as_str());
    stage(&farm.id, "OPENING");
    in_world(bot, farm)?;
    c.db.log(w, Some(corr), &Msg::OpenSpawner { farm: &farm.id });
    let mut snap = menu::open_root(bot, block(farm)).await?;
    stage(&farm.id, "VERIFY_MENU");
    saw_menu(farm, 0, &snap, corr);
    prints[0].check(&snap, Some(&steps[0]))?;
    steps[0].find(&snap)?;
    let mut before = adapter.gauge.read(&snap)?;
    if let Some((id, was, can_reconcile)) = c.db.open_attempt(&farm.id) {
        if can_reconcile && before < was {
            c.db.finish_sale(id, farm, was, before, true);
            return Ok(Done::Reconciled(was, before));
        }
        c.db.finish_attempt(id, "INTERRUPTED", Some(before), "the action had not gone through");
    }
    if before <= 0.0 {
        // A menu can show zero for a moment before its numbers arrive. Look once more before believing it.
        menu::close(bot);
        sleep(Duration::from_secs(1)).await;
        snap = menu::open_root(bot, block(farm)).await?;
        prints[0].check(&snap, Some(&steps[0]))?;
        before = adapter.gauge.read(&snap)?;
        if before <= 0.0 {
            return Ok(Done::Nothing);
        }
    }
    let attempt = c.db.begin_attempt(&farm.id, corr, before);
    progress.attempt = Some(attempt);
    stage(&farm.id, "SELECT_ACTION");
    let last = steps.len() - 1;
    for (i, step) in steps.iter().enumerate() {
        if i > 0 {
            saw_menu(farm, i, &snap, corr);
        }
        let max_clicks = step.max_clicks.max(1);
        for attempt_click in 0..max_clicks {
            if attempt_click > 0 {
                sleep(Duration::from_millis(500)).await;
                let Some(cur) = menu::snapshot(bot)? else {
                    if i == last {
                        break;
                    }
                    bail!("menu closed after step {}", i + 1);
                };
                if cur.id != snap.id {
                    snap = cur;
                    break;
                }
                snap = cur;
            }
            prints[i].check(&snap, Some(step)).with_context(|| format!("step {}", i + 1))?;
            let slot = step.find(&snap).with_context(|| format!("step {}", i + 1))?;
            if i == last {
                let quote = if farm.action == "sell_all" {
                    snap.slots.iter().find(|item| item.slot == slot)
                        .and_then(|item| item.name.as_deref()).and_then(money::quoted_amount)
                        .or_else(|| (!adapter.gauge.sum_lore && adapter.gauge.lore.as_deref() == Some("Sell value:")).then_some(before))
                        .filter(|amount| amount.is_finite() && *amount > 0.0)
                } else {
                    None
                };
                c.db.record_final_click(attempt, quote);
                with_worker(&farm.worker, |rt| rt.sale_quote = quote.map(|amount| (attempt, amount)));
            }
            c.db.log(w, Some(corr), &Msg::ExecuteMenuAction { farm: &farm.id, action: &farm.action, step: i, slot });
            progress.acted = i == last;
            match menu::click(bot, &snap, slot).await? {
                After::Menu(s) => {
                    snap = s;
                    break;
                }
                After::Closed if i == last => break,
                After::Closed => bail!("menu closed after step {}", i + 1),
                After::Same if attempt_click + 1 < max_clicks => continue,
                After::Same if i == last => break,
                After::Same => bail!("step {} opened no menu", i + 1),
            }
        }
    }
    stage(&farm.id, "WAIT_FOR_CONFIRMATION");
    let mut after = before;
    for _ in 0..3 {
        menu::close(bot);
        sleep(Duration::from_millis(500)).await;
        after = adapter.gauge.read(&menu::open_root(bot, block(farm)).await?)?;
        if after < before {
            c.db.finish_sale(attempt, farm, before, after, false);
            return Ok(Done::Sold(before, after));
        }
    }
    c.db.finish_attempt(attempt, "FAILED", Some(after), "gauge did not drop");
    progress.attempt = None;
    bail!("no confirmation: gauge is {after}, was {before}")
}

pub(super) fn needs_operator(farm: &Farm, reason: &str, action: String) {
    ctx().db.farm_failed(&farm.id, "NEEDS_OPERATOR", reason, 0, false);
    raise(
        &format!("health:operator:{}", farm.id),
        format!("farm {} needs you: {reason}", farm.id),
        vec![("worker", farm.worker.clone()), ("action", action)],
    );
}

/// Holds a worker out of toggle-sneak while it interacts with a spawner/menu,
/// then restores crouch once the interaction finishes (or if the guard drops early).
pub(super) struct StandGuard {
    worker: String,
    had_crouch: bool,
}

impl StandGuard {
    pub(super) async fn enter(w: &str, bot: &Client) -> Self {
        let sneak = with_worker(w, |rt| {
            rt.interacting = true;
            rt.sneak
        });
        let guard = Self { worker: w.to_string(), had_crouch: sneak };
        let crouched = bot.component::<ClientMovementState>().is_ok_and(|p| p.trying_to_crouch)
            || bot.component::<LastSentInput>().is_ok_and(|i| i.0.shift);
        if crouched {
            let _ = bot.set_crouching(false);
            wait_until(Duration::from_millis(500), || {
                !with_worker(w, |rt| rt.connected) || bot.component::<LastSentInput>().is_ok_and(|i| !i.0.shift)
            })
            .await;
            // Let the server process shift=false and Azalea update standing eye height before right-clicking.
            sleep(Duration::from_millis(150)).await;
        }
        guard
    }

    pub(super) async fn finish(self) {
        if self.had_crouch || with_worker(&self.worker, |rt| rt.sneak) {
            // Give ServerboundContainerClose a couple of ticks before toggling crouch back on.
            sleep(Duration::from_millis(150)).await;
        }
        drop(self);
    }
}

impl Drop for StandGuard {
    fn drop(&mut self) {
        with_worker(&self.worker, |rt| rt.interacting = false);
    }
}

pub(super) async fn run_collection(farm: Farm) {
    let c = ctx();
    let (bot, busy) = with_worker(&farm.worker, |rt| (rt.bot.clone(), rt.busy.clone()));
    let prints: Option<Vec<Fingerprint>> = (0..c.cfg.steps(&farm).len()).map(|i| Some(c.db.fingerprint(&farm.id, i)?.0)).collect();
    match (bot, prints) {
        (_, None) => needs_operator(&farm, "its menus have no approved fingerprint", format!("tazzyronth approve {}", farm.id)),
        (None, _) => {}
        (Some(bot), Some(prints)) => {
            let _busy = busy.lock().await;
            let stand = StandGuard::enter(&farm.worker, &bot).await;
            let corr = new_id();
            let (w, corr) = (Some(farm.worker.as_str()), Some(corr.as_str()));
            let mut progress = Progress::default();
            let run = collect(&bot, &farm, &prints, corr.unwrap(), &mut progress);
            let result = timeout(Duration::from_secs(90), run).await.unwrap_or_else(|_| Err(anyhow!("timed out")));
            with_worker(&farm.worker, |rt| rt.sale_quote = None);
            menu::close(&bot);
            stand.finish().await;
            let idle = format!("health:idle:{}", farm.id);
            match result {
                Ok(Done::Nothing) => {
                    // Not a sale: look again next interval, but "last sold" stays what it was.
                    c.db.farm_skipped(&farm.id, farm.interval_ms());
                    info!("farm {}: nothing to sell", farm.id);
                    c.db.log(w, corr, &Msg::ActionResult {
                        farm: &farm.id, action: &farm.action, outcome: "NOTHING_TO_SELL", gauge_before: Some(0.0), gauge_after: None, proceeds: None, amount_basis: None,
                    });
                    raise(&idle, format!("farm {} had nothing to sell", farm.id), vec![("worker", farm.worker.clone())]);
                    // It was looked at, so it is not overdue; the open "nothing to sell" incident says the rest.
                    drop_incident(&format!("health:overdue:{}", farm.id));
                }
                Ok(done) => {
                    let (outcome, a, b) = match done {
                        Done::Sold(a, b) => ("SUCCEEDED", Some(a), Some(b)),
                        Done::Reconciled(a, b) => ("RECONCILED", Some(a), Some(b)),
                        Done::Nothing => unreachable!(),
                    };
                    clear(&idle, format!("farm {} is producing again", farm.id));
                    info!("farm {}: {outcome} {a:?} -> {b:?}", farm.id);
                    clear(&format!("health:overdue:{}", farm.id), format!("farm {} collected", farm.id));
                    clear(&format!("health:operator:{}", farm.id), format!("farm {} collected", farm.id));
                }
                Err(e) => {
                    let reason = format!("{e:#}");
                    info!("farm {}: failed: {reason}", farm.id);
                    if let Some(id) = progress.attempt.filter(|_| !progress.acted) {
                        c.db.finish_attempt(id, "FAILED", None, &format!("stopped before the action: {reason}"));
                    }
                    c.db.log(w, corr, &Msg::Error { detail: &reason });
                    c.db.log(w, corr, &Msg::ActionResult {
                        farm: &farm.id, action: &farm.action, outcome: "FAILED", gauge_before: None, gauge_after: None, proceeds: None, amount_basis: None,
                    });
                    if !with_worker(&farm.worker, |rt| rt.connected) {
                        // Lost the worker mid-way; not the farm's fault. Retried once it is back.
                        c.db.farm_failed(&farm.id, "RETRY_PENDING", &reason, now_ms(), false);
                    } else {
                        let retry_at = now_ms() + (c.cfg.collect.retry_secs * 1000.0) as i64;
                        if c.db.farm_failed(&farm.id, "RETRY_PENDING", &reason, retry_at, true) > c.cfg.collect.max_retries {
                            needs_operator(&farm, &format!("collection keeps failing: {reason}"), format!("tazzyronth collect {}", farm.id));
                        }
                    }
                }
            }
        }
    }
    c.running.lock().unwrap().remove(&farm.id);
}

pub(super) async fn schedule_loop() {
    let c = ctx();
    let grace = (c.cfg.collect.overdue_grace_mins * 60_000.0) as i64;
    loop {
        sleep(Duration::from_secs(1)).await;
        let now = now_ms();
        for farm in &c.cfg.farms {
            if c.running.lock().unwrap().contains(&farm.id) {
                continue;
            }
            let row = c.db.farm(&farm.id);
            let due = match row.state.as_str() {
                "NEEDS_OPERATOR" => false,
                "WAITING" => now >= row.next_due_at,
                "RETRY_PENDING" => now >= row.retry_at,
                // DUE, or a restart cut a collection short.
                _ => true,
            };
            if !due {
                continue;
            }
            if row.state == "WAITING" {
                c.db.set_farm_state(&farm.id, "DUE");
            }
            let ready = with_worker(&farm.worker, |rt| {
                rt.connected && rt.mode == Mode::Active && rt.since.is_some_and(|t| t.elapsed() > Duration::from_secs(3)) && rt.busy.try_lock().is_ok()
            });
            if ready {
                c.running.lock().unwrap().insert(farm.id.clone());
                spawn_local(run_collection(farm.clone()));
            } else if now > row.next_due_at + grace {
                raise(
                    &format!("health:overdue:{}", farm.id),
                    format!("farm {} is overdue", farm.id),
                    vec![("worker", farm.worker.clone()), ("state", row.state), ("reason", row.reason.unwrap_or_default())],
                );
            }
        }
    }
}
