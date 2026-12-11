//! ECS systems: packet stamping and policy, sneaking, gravity, sidebar and balance parsing.
use super::*;

#[derive(Clone, Component, Default)]
pub struct State {
    pub worker: String,
}

#[derive(Clone, Default, Resource)]
pub struct SwarmState;

/// When the server last sent this client anything.
#[derive(Component)]
pub struct LastPacket(pub Instant);

pub struct StampPlugin;
impl Plugin for StampPlugin {
    fn build(&self, app: &mut App) {
        app.add_systems(Update, stamp_packets.before(MoveEventsSystems))
            .add_systems(PostUpdate, cleanup_orphaned_auth_tasks.after(remove_components_from_disconnected_players))
            .add_systems(GameTick, sync_sneak.after(player_loaded_packet).before(PhysicsSystems).before(send_player_input_packet))
            .add_systems(
                GameTick,
                crate::pilot_ops::pilot_pre_physics_tick
                    .after(player_loaded_packet)
                    .after(sync_sneak)
                    .before(PhysicsSystems)
                    .before(send_player_input_packet),
            )
            .add_systems(GameTick, apply_gravity_policy.before(PhysicsSystems))
            .add_systems(
                GameTick,
                crate::pilot_ops::pilot_post_physics_tick
                    .after(PhysicsSystems)
                    .before(EntityGeometryUpdateSystems)
                    .before(apply_packet_policy)
                    .before(send_position),
            )
            .add_systems(
                GameTick,
                crate::pilot_ops::pilot_pre_send_position_tick
                    .after(crate::pilot_ops::pilot_post_physics_tick)
                    .after(EntityGeometryUpdateSystems)
                    .before(apply_packet_policy)
                    .before(send_position),
            )
            .add_systems(GameTick, apply_packet_policy.after(PhysicsSystems).after(crate::pilot_ops::pilot_pre_send_position_tick).before(send_position))
            .add_systems(
                GameTick,
                crate::pilot_ops::pilot_after_send_position_tick.after(send_position),
            )
            .add_observer(trace_sent_packets);
    }
}

/// Azalea `ab3f442`'s `RemoveOnDisconnectBundle` omits `AuthTask`, leaving in-flight Mojang auth
/// tasks permanently attached once `RawConnection` dies or is removed (`B-R7-M1`, `B-R8-M2`).
/// Ordered after `remove_components_from_disconnected_players` so stale `AuthTask`s are stripped
/// in the exact same `PostUpdate` frame even on ungraceful TCP EOF.
pub(super) fn cleanup_orphaned_auth_tasks(
    mut commands: Commands,
    mut disconnects: MessageReader<DisconnectEvent>,
    orphaned: Query<(Entity, Option<&RawConnection>), With<AuthTask>>,
) {
    for ev in disconnects.read() {
        if let Ok(mut ec) = commands.get_entity(ev.entity) {
            ec.remove::<AuthTask>();
        }
    }
    for (entity, conn) in &orphaned {
        if conn.is_none_or(|c| !c.is_alive())
            && let Ok(mut ec) = commands.get_entity(entity)
        {
            ec.remove::<AuthTask>();
        }
    }
}

pub(super) static PACKETS: AtomicU64 = AtomicU64::new(0);

/// Load figures for `status` and for sizing the fleet.
#[derive(Default)]
pub struct Metrics {
    pub packets_per_sec: f64,
    pub lag_avg_ms: f64,
    pub lag_max_ms: f64,
}

pub(super) fn should_crouch(connected: bool, sneak: bool, interacting: bool, screen_open: bool) -> bool {
    connected && sneak && !interacting && !screen_open
}

/// Vanilla toggle-sneak sync: keeps `trying_to_crouch` aligned with worker policy once loaded.
/// Azalea's `send_player_input_packet` compares against `LastSentInput` and only sends a single
/// `ServerboundPlayerInput` packet on transitions (no per-tick spam).
pub(super) fn sync_sneak(mut query: Query<(&State, &mut ClientMovementState, Option<&Inventory>), With<HasClientLoaded>>) {
    let Some(c) = CTX.get() else { return };
    let piloted_worker = {
        let prt = c.pilot_rt.lock().unwrap();
        prt.active.as_ref().filter(|s| !s.macro_locked).map(|s| s.worker.clone())
    };
    let ws = c.workers.lock().unwrap();
    for (st, mut movement, inv) in &mut query {
        if piloted_worker.as_deref() == Some(st.worker.as_str()) {
            continue;
        }
        let screen_open = inv.is_some_and(|i| i.id != 0 && i.container_menu.is_some());
        let want = ws.get(&st.worker).is_some_and(|rt| should_crouch(rt.connected, rt.sneak, rt.interacting, screen_open));
        if movement.trying_to_crouch != want {
            movement.trying_to_crouch = want;
        }
    }
}

pub(super) fn apply_gravity_policy(mut query: Query<(&State, &mut Physics), With<HasClientLoaded>>) {
    if CTX.get().is_none() {
        return;
    }
    for (st, mut phys) in &mut query {
        crate::policy_ops::apply_gravity_policy_tick(&st.worker, &mut phys);
    }
}

#[allow(clippy::type_complexity)]
pub(super) fn apply_packet_policy(
    mut commands: Commands,
    mut query: Query<
        (
            Entity,
            &State,
            &Position,
            &LookDirection,
            &mut ClientMovementState,
            &mut Physics,
            &mut LastSentPosition,
            &mut LastSentLookDirection,
        ),
        With<HasClientLoaded>,
    >,
) {
    if CTX.get().is_none() {
        return;
    }
    for (entity, st, pos, dir, mut mv, mut phys, mut last_pos, mut last_dir) in &mut query {
        crate::policy_ops::apply_packet_policy_tick(
            entity,
            &st.worker,
            pos,
            dir,
            &mut mv,
            &mut phys,
            &mut last_pos,
            &mut last_dir,
            &mut commands,
        );
    }
}

/// Redact plaintext credentials from sensitive auth commands before writing to SQLite audit log.
pub fn redact_sensitive_command(raw_cmd: &str) -> String {
    let trimmed = raw_cmd.trim().trim_start_matches('/');
    let mut parts = trimmed.split_whitespace();
    let verb = parts.next().unwrap_or_default();
    let lower = verb.to_ascii_lowercase();
    if matches!(lower.as_str(), "login" | "l" | "register" | "reg" | "changepassword" | "cp" | "auth" | "pass" | "password" | "setpass") {
        return format!("/{verb} <REDACTED>");
    }
    format!("/{trimmed}")
}

pub(super) fn trace_sent_packets(trigger: On<SendGamePacketEvent>, workers: Query<&State>) {
    let ev = trigger.event();
    if let Ok(st) = workers.get(ev.sent_by) {
        crate::policy_ops::note_c2s_sent(st.worker.as_str(), &ev.packet);
    }
    let command = match &ev.packet {
        ServerboundGamePacket::PlayerInput(p) => {
            if let Ok(st) = workers.get(ev.sent_by) {
                let w = st.worker.as_str();
                try_with_worker(w, |rt| rt.crouching = p.shift);
                push_trace(w, format!("send_input shift={}", p.shift));
            }
            return;
        }
        ServerboundGamePacket::ChatCommand(p) => &p.command,
        ServerboundGamePacket::ChatCommandSigned(p) => &p.command,
        _ => return,
    };
    if let Ok(st) = workers.get(ev.sent_by)
        && let Some(c) = CTX.get()
    {
        let worker = st.worker.clone();
        let safe_line = redact_sensitive_command(command);
        c.rt_handle.spawn_blocking(move || {
            ctx().db.log(Some(&worker), None, &Msg::GameCommand { line: &safe_line });
        });
    }
}

#[allow(clippy::type_complexity)]
pub(super) fn stamp_packets(
    mut commands: Commands,
    mut events: MessageReader<ReceiveGamePacketEvent>,
    workers: Query<&State>,
    mut inventories: Query<&mut Inventory>,
    mut movements: Query<(
        &mut ClientMovementState,
        Option<&mut Jumping>,
        Option<&mut Sprinting>,
        Option<&mut Attributes>,
        Option<&mut azalea::entity::PlayerAbilities>,
        Option<&azalea::core::game_type::GameMode>,
    )>,
) {
    let now = Instant::now();
    let mut last = None;
    for e in events.read() {
        PACKETS.fetch_add(1, Ordering::Relaxed);
        if last != Some(e.entity) {
            commands.entity(e.entity).try_insert(LastPacket(now));
            last = Some(e.entity);
        }
        // Azalea 0d38e0d omits LastSentInput from JoinedClientBundle and RemoveOnDisconnectBundle,
        // so after reconnect, configuration switch, or Respawn a stale shift=true would suppress
        // re-sending ServerboundPlayerInput { shift: true } to the server.
        match e.packet.as_ref() {
            ClientboundGamePacket::Login(_) => {
                commands.entity(e.entity).remove::<LastSentInput>();
                if let Ok(st) = workers.get(e.entity) {
                    with_worker(&st.worker, |rt| rt.crouching = false);
                }
            }
            ClientboundGamePacket::Respawn(_) => {
                commands.entity(e.entity).remove::<LastSentInput>();
                let worker_opt = workers.get(e.entity).ok().map(|st| st.worker.clone());
                let cleanup = if let Some(ref w) = worker_opt {
                    with_worker(w, |rt| rt.crouching = false);
                    crate::pilot_ops::on_respawn(w)
                } else {
                    None
                };
                if let Ok((mut mv, mut jumping, mut sprinting, mut attrs, mut abilities, game_mode)) = movements.get_mut(e.entity) {
                    crate::pilot_ops::apply_pilot_cleanup_to_entity(
                        worker_opt.as_deref().unwrap_or(""),
                        e.entity,
                        &mut mv,
                        jumping.as_deref_mut(),
                        sprinting.as_deref_mut(),
                        attrs.as_deref_mut(),
                        abilities.as_deref_mut(),
                        game_mode,
                        cleanup,
                        &mut commands,
                    );
                }
            }
            _ => {}
        }
        // Azalea 0d38e0d omits state_id and carried_item sync on OpenScreen, ContainerClose,
        // ContainerSetContent and SetCursorItem. Without these, a second click in a chained GUI
        // sends a stale state_id and a ghost cursor item from the previous menu.
        if let Ok(mut inv) = inventories.get_mut(e.entity) {
            match e.packet.as_ref() {
                ClientboundGamePacket::OpenScreen(_) => {
                    inv.carried = ItemStack::Empty;
                    inv.state_id = 0;
                }
                ClientboundGamePacket::ContainerClose(_) => {
                    inv.carried = ItemStack::Empty;
                }
                ClientboundGamePacket::ContainerSetContent(p) if p.container_id == inv.id => {
                    inv.state_id = p.state_id;
                    inv.carried = p.carried_item.clone();
                }
                ClientboundGamePacket::ContainerSetSlot(p) if p.container_id == inv.id => {
                    inv.state_id = p.state_id;
                }
                ClientboundGamePacket::SetCursorItem(p) => {
                    inv.carried = p.contents.clone();
                }
                ClientboundGamePacket::SetPlayerInventory(p) => {
                    let menu_slot = match p.slot {
                        0..=8 => Some(36 + p.slot as usize),
                        9..=35 => Some(p.slot as usize),
                        36 => Some(8),
                        37 => Some(7),
                        38 => Some(6),
                        39 => Some(5),
                        40 => Some(45),
                        _ => None,
                    };
                    if let Some(ms) = menu_slot
                        && let Some(slot_ref) = inv.inventory_menu.slot_mut(ms)
                    {
                        *slot_ref = p.contents.clone();
                    }
                    if inv.id != 0
                        && let Some(ref mut cm) = inv.container_menu
                    {
                        let c_slot = match p.slot {
                            0..=8 => Some(*cm.hotbar_slots_range().start() + p.slot as usize),
                            9..=35 => Some(*cm.player_slots_without_hotbar_range().start() + (p.slot as usize - 9)),
                            _ => None,
                        };
                        if let Some(cs) = c_slot
                            && let Some(slot_ref) = cm.slot_mut(cs)
                        {
                            *slot_ref = p.contents.clone();
                        }
                    }
                }
                _ => {}
            }
        }
        let Ok(st) = workers.get(e.entity) else { continue };
        let w = st.worker.as_str();
        crate::policy_ops::note_s2c_received(w, e.packet.as_ref());
        match e.packet.as_ref() {
            ClientboundGamePacket::OpenScreen(p) => {
                push_trace(w, format!("open_screen id={} type={:?} title={:?}", p.container_id, p.menu_type, p.title.to_string()));
                crate::gui_ops::on_open_screen(w, p);
            }
            ClientboundGamePacket::ContainerSetContent(p) => {
                let non_empty = p.items.iter().filter(|s| s.is_present()).count();
                push_trace(
                    w,
                    format!(
                        "set_content id={} state={} total={} non_empty={non_empty} carried={:?}x{}",
                        p.container_id,
                        p.state_id,
                        p.items.len(),
                        p.carried_item.kind(),
                        p.carried_item.count()
                    ),
                );
                crate::gui_ops::on_container_content(w, p);
                crate::pilot_ops::bump_inv_rev(w);
            }
            ClientboundGamePacket::ContainerSetSlot(p) if p.container_id != 0 => {
                push_trace(w, format!("set_slot id={} state={} slot={} item={:?}x{}", p.container_id, p.state_id, p.slot, p.item_stack.kind(), p.item_stack.count()));
                crate::gui_ops::on_container_slot(w, p);
                crate::pilot_ops::bump_inv_rev(w);
            }
            ClientboundGamePacket::ContainerSetSlot(p) => {
                crate::gui_ops::on_container_slot(w, p);
                crate::pilot_ops::bump_inv_rev(w);
            }
            ClientboundGamePacket::SetCursorItem(p) => {
                push_trace(w, format!("set_cursor item={:?}x{}", p.contents.kind(), p.contents.count()));
                crate::gui_ops::on_cursor_item(w, p);
                crate::pilot_ops::bump_inv_rev(w);
            }
            ClientboundGamePacket::SetPlayerInventory(_) => {
                crate::pilot_ops::bump_inv_rev(w);
                crate::ipc::emit_if_ready("gui_update", json!({"worker": w, "event": "player_inventory"}));
            }
            ClientboundGamePacket::ContainerSetData(p) => {
                crate::gui_ops::on_container_data(w, p);
            }
            ClientboundGamePacket::MerchantOffers(p) => {
                crate::gui_ops::on_merchant_offers(w, p);
            }
            ClientboundGamePacket::ContainerClose(p) => {
                push_trace(w, format!("close_screen id={}", p.container_id));
                crate::gui_ops::on_container_close(w, p);
            }
            ClientboundGamePacket::CommandSuggestions(p) => {
                let list: Vec<String> = p.suggestions.list().iter().map(|s| s.text()).collect();
                push_trace(w, format!("suggestions id={} {list:?}", p.id));
                with_worker(w, |rt| rt.suggestions = Some((p.id, list)));
            }
            ClientboundGamePacket::SystemChat(p) => push_trace(w, format!("syschat overlay={} {:?}", p.overlay, p.content.to_string())),
            ClientboundGamePacket::SetActionBarText(p) => {
                let txt = p.text.to_string();
                push_trace(w, format!("actionbar {txt:?}"));
                let worker = w.to_string();
                let ft = p.text.clone();
                if let Some(c) = CTX.get() {
                    c.rt_handle.spawn_blocking(move || {
                        crate::policy_ops::on_bot_text(&worker, Some(&ft), &txt, true);
                    });
                }
            }
            ClientboundGamePacket::SetTitleText(p) => {
                let txt = p.text.to_string();
                push_trace(w, format!("title {txt:?}"));
                let worker = w.to_string();
                let ft = p.text.clone();
                if let Some(c) = CTX.get() {
                    c.rt_handle.spawn_blocking(move || {
                        crate::policy_ops::on_bot_text(&worker, Some(&ft), &txt, true);
                    });
                }
            }
            ClientboundGamePacket::SetSubtitleText(p) => {
                let txt = p.text.to_string();
                push_trace(w, format!("subtitle {txt:?}"));
                let worker = w.to_string();
                let ft = p.text.clone();
                if let Some(c) = CTX.get() {
                    c.rt_handle.spawn_blocking(move || {
                        crate::policy_ops::on_bot_text(&worker, Some(&ft), &txt, true);
                    });
                }
            }
            ClientboundGamePacket::MapItemData(p) => {
                crate::policy_ops::on_map_item_data(w, p);
            }
            ClientboundGamePacket::SetPlayerTeam(p) => match &p.method {
                TeamMethod::Add((params, _)) | TeamMethod::Change(params) => {
                    let line = format!("{}{}", params.player_prefix, params.player_suffix);
                    if !line.trim().is_empty() && (p.name.starts_with("sidebar") || p.name.contains("board") || p.name.contains("line")) {
                        update_sidebar(w, p.name.clone(), line);
                    }
                }
                TeamMethod::Remove => {
                    with_worker(w, |rt| rt.sidebar.remove(&p.name));
                }
                _ => {}
            },
            ClientboundGamePacket::OpenSignEditor(p) => {
                crate::pilot_ops::on_open_sign_editor(w, p);
            }
            ClientboundGamePacket::OpenBook(p) => {
                crate::pilot_ops::on_open_book(w, p);
            }
            ClientboundGamePacket::PlayerPosition(_) => {
                crate::pilot_ops::on_server_teleport(w);
            }
            ClientboundGamePacket::SetHealth(p) => {
                if let Some(cleanup) = crate::pilot_ops::on_health_update(w, p.health, p.food)
                    && let Ok((mut mv, mut jumping, mut sprinting, mut attrs, mut abilities, game_mode)) = movements.get_mut(e.entity)
                {
                    crate::pilot_ops::apply_pilot_cleanup_to_entity(
                        w,
                        e.entity,
                        &mut mv,
                        jumping.as_deref_mut(),
                        sprinting.as_deref_mut(),
                        attrs.as_deref_mut(),
                        abilities.as_deref_mut(),
                        game_mode,
                        Some(cleanup),
                        &mut commands,
                    );
                }
            }
            ClientboundGamePacket::SetScore(p) => {
                if let Some(d) = &p.display {
                    let text = d.to_string();
                    if !text.trim().is_empty() {
                        update_sidebar(w, format!("score:{}:{:02}:{}", p.objective_name, p.score, p.owner), text);
                    }
                }
            }
            _ => {}
        }
    }
}

pub(super) fn update_sidebar(w: &str, key: String, text: String) {
    let changed = try_with_worker(w, |rt| {
        rt.sidebar.insert(key, text);
        let parsed = sidebar_balance(&rt.sidebar);
        if let Some(bal) = parsed
            && rt.balance.as_ref() != Some(&bal)
        {
            rt.balance = Some(bal.clone());
            return Some(bal);
        }
        None
    })
    .flatten();
    if let Some((val, txt)) = changed
        && let Some(c) = CTX.get()
    {
        let worker = w.to_string();
        let dyn_acc_id = c.dyn_bots.lock().unwrap().get(w).map(|s| s.account_id.clone());
        c.rt_handle.spawn_blocking(move || {
            if let Some(acc_id) = dyn_acc_id {
                ctx().db.set_vault_account_balance(&worker, &acc_id, val, &txt);
            } else {
                ctx().db.set_account_balance(&worker, val, &txt);
            }
        });
    }
}

/// Extract a `$...` money amount from a sidebar line (e.g. `"$ 463K"` -> `(463_000.0, "$463K")`).
pub(super) fn parse_balance(line: &str) -> Option<(f64, String)> {
    let idx = line.find('$')?;
    let after = line[idx + 1..].trim_start();
    if !after.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        return None;
    }
    let val = menu::parse_number(after)?;
    if !val.is_finite() || val < 0.0 {
        return None;
    }
    let num_end = after.find(|c: char| !(c.is_ascii_digit() || c == ',' || c == '.')).unwrap_or(after.len());
    let suffix = match after[num_end..].chars().next().map(|c| c.to_ascii_uppercase()) {
        Some(c @ ('K' | 'M' | 'B' | 'T')) => c.to_string(),
        _ => String::new(),
    };
    let num = after[..num_end].trim_end_matches('.');
    Some((val, format!("${num}{suffix}")))
}

pub(super) fn sidebar_balance(sidebar: &HashMap<String, String>) -> Option<(f64, String)> {
    let mut entries: Vec<(&String, &String)> = sidebar.iter().collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));
    entries.into_iter().find_map(|(_, line)| parse_balance(line))
}

pub fn format_money_pub(v: f64) -> String {
    format_money(v)
}

pub(super) fn format_money(v: f64) -> String {
    let trim = |x: f64| {
        let s = format!("{x:.2}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    };
    if v >= 1e12 {
        format!("${}T", trim(v / 1e12))
    } else if v >= 1e9 {
        format!("${}B", trim(v / 1e9))
    } else if v >= 1e6 {
        format!("${}M", trim(v / 1e6))
    } else if v >= 1e3 {
        format!("${}K", trim(v / 1e3))
    } else {
        format!("${}", trim(v))
    }
}

/// Parse a human duration like `"30s"`, `"5m"`, `"1h30m"`, `"2d"` into milliseconds.
pub(super) fn parse_duration_ms(spec: &str) -> Result<i64> {
    let s = spec.trim();
    ensure!(!s.is_empty(), "expected a duration like 30s, 5m, 1h30m");
    let mut total_secs: u64 = 0;
    let mut rest = s;
    while !rest.is_empty() {
        let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
        ensure!(end > 0, "bad duration {spec:?}: expected something like 30s, 5m, 1h30m");
        let n: u64 = rest[..end].parse().with_context(|| format!("bad duration {spec:?}"))?;
        let after = &rest[end..];
        let mut chars = after.chars();
        let unit = chars.next().with_context(|| format!("missing unit in {spec:?} (use s, m, h, or d)"))?;
        let mult: u64 = match unit.to_ascii_lowercase() {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86_400,
            _ => bail!("unknown duration unit {unit:?} in {spec:?} (use s, m, h, or d)"),
        };
        total_secs = total_secs.checked_add(n.checked_mul(mult).context("duration too large")?).context("duration too large")?;
        rest = chars.as_str();
    }
    ensure!(total_secs > 0, "duration must be greater than zero");
    ensure!(total_secs <= 30 * 86_400, "duration must be at most 30d");
    Ok((total_secs * 1000) as i64)
}

pub(super) fn push_trace(w: &str, line: String) {
    let entry = format!("{} {line}", clock(now_ms()));
    with_worker(w, |rt| {
        rt.trace.push_back(entry);
        if rt.trace.len() > 120 {
            rt.trace.pop_front();
        }
    });
}
