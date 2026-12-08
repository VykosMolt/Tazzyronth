//! Worker lifecycle, collection schedule, proximity sampling, route health, operator commands.
use std::{
    collections::{HashMap, HashSet, VecDeque},
    net::SocketAddr,
    os::unix::process::CommandExt,
    process::Stdio,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use azalea::{
    BlockPos, Client, ClientMovementState, Event, JoinOpts,
    account::Account,
    app::{App, Plugin, PostUpdate, Update},
    auto_reconnect::InternalReconnectAfter,
    client_chat::ChatPacket,
    connection::RawConnection,
    core::tick::GameTick,
    disconnect::{DisconnectEvent, remove_components_from_disconnected_players},
    ecs as bevy_ecs,
    ecs::prelude::{Commands, Component, Entity, IntoScheduleConfigs, MessageReader, On, Query, Resource, With, Without},
    entity::{Attributes, Crouching, EntityGeometryUpdateSystems, EntityKindComponent, HasClientLoaded, InLoadedChunk, Jumping, LastSentPosition, LoadedBy, LocalEntity, LookDirection, Physics, Pose, Position, indexing::EntityUuidIndex, inventory::Inventory, metadata::Sprinting},
    join::{ConnectOpts, CreateConnectionTask},
    loading::player_loaded_packet,
    login::AuthTask,
    movement::{LastSentInput, LastSentLookDirection, MoveEventsSystems, send_player_input_packet, send_position},
    packet::game::{ReceiveGamePacketEvent, SendGamePacketEvent},
    physics::PhysicsSystems,
    player::GameProfileComponent,
    protocol::{
        address::{ResolvedAddr, ServerAddr},
        packets::game::{ClientboundGamePacket, ServerboundGamePacket, c_set_player_team::Method as TeamMethod},
    },
    registry::item::ItemStack,
    swarm::{Swarm, SwarmEvent},
};
use tokio::{
    io::{AsyncWriteExt, BufReader},
    net::UnixListener,
    sync::mpsc::UnboundedSender,
    task::spawn_local,
    time::{sleep, timeout},
};
use serde_json::{Value, json};
use tracing::{error, info};

use crate::{
    config::{Config, Farm, Order, Route, Task, Worker},
    db::{Db, Msg, Observation, new_id, now_ms},
    guard::{self, GuardRt, Kind, TrackPack},
    menu::{self, After, Fingerprint, Snapshot},
    money,
    notify::Alert,
    usage::{Sampler, Usage},
    watch::{self, AlertKind, Level, Seen, Tracker},
};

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
fn cleanup_orphaned_auth_tasks(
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

static PACKETS: AtomicU64 = AtomicU64::new(0);

/// Load figures for `status` and for sizing the fleet.
#[derive(Default)]
pub struct Metrics {
    pub packets_per_sec: f64,
    pub lag_avg_ms: f64,
    pub lag_max_ms: f64,
}

fn should_crouch(connected: bool, sneak: bool, interacting: bool, screen_open: bool) -> bool {
    connected && sneak && !interacting && !screen_open
}

/// Vanilla toggle-sneak sync: keeps `trying_to_crouch` aligned with worker policy once loaded.
/// Azalea's `send_player_input_packet` compares against `LastSentInput` and only sends a single
/// `ServerboundPlayerInput` packet on transitions (no per-tick spam).
fn sync_sneak(mut query: Query<(&State, &mut ClientMovementState, Option<&Inventory>), With<HasClientLoaded>>) {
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

fn apply_gravity_policy(mut query: Query<(&State, &mut Physics), With<HasClientLoaded>>) {
    if CTX.get().is_none() {
        return;
    }
    for (st, mut phys) in &mut query {
        crate::policy_ops::apply_gravity_policy_tick(&st.worker, &mut phys);
    }
}

#[allow(clippy::type_complexity)]
fn apply_packet_policy(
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

fn trace_sent_packets(trigger: On<SendGamePacketEvent>, workers: Query<&State>) {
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
fn stamp_packets(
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

fn update_sidebar(w: &str, key: String, text: String) {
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
fn parse_balance(line: &str) -> Option<(f64, String)> {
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

fn sidebar_balance(sidebar: &HashMap<String, String>) -> Option<(f64, String)> {
    let mut entries: Vec<(&String, &String)> = sidebar.iter().collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));
    entries.into_iter().find_map(|(_, line)| parse_balance(line))
}

pub fn format_money_pub(v: f64) -> String {
    format_money(v)
}

fn format_money(v: f64) -> String {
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
fn parse_duration_ms(spec: &str) -> Result<i64> {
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

fn push_trace(w: &str, line: String) {
    let entry = format!("{} {line}", clock(now_ms()));
    with_worker(w, |rt| {
        rt.trace.push_back(entry);
        if rt.trace.len() > 120 {
            rt.trace.pop_front();
        }
    });
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Active,
    Paused,
    /// The account is reserved for the human: nothing may connect it.
    Manual,
}

impl Mode {
    pub fn parse(s: &str) -> Self {
        match s {
            "paused" => Mode::Paused,
            "manual" => Mode::Manual,
            _ => Mode::Active,
        }
    }
    fn name(self) -> &'static str {
        match self {
            Mode::Active => "active",
            Mode::Paused => "paused",
            Mode::Manual => "manual",
        }
    }
    fn label(self) -> &'static str {
        match self {
            Mode::Manual => "MANUAL_RESERVED",
            other => other.name(),
        }
    }
}

pub struct WorkerRt {
    /// None while a Microsoft account still has to be signed in.
    pub account: Option<Account>,
    /// The player name: from the account once it is loaded, until then from the config.
    pub player: String,
    pub mode: Mode,
    pub bot: Option<Client>,
    pub connected: bool,
    pub since: Option<Instant>,
    pub fails: u32,
    pub crash_loop: bool,
    /// Held for the length of one menu interaction, so actions are serial per worker.
    pub busy: Arc<tokio::sync::Mutex<()>>,
    /// Monotonic counter incremented right before each `Swarm::add_with_opts` (defense-in-depth
    /// so a superseded join can never halt a newer generation sharing the same reused `Entity`).
    pub add_seq: u64,
    pub chat: VecDeque<String>,
    /// Chat lines received so far, so `exec` can tell which ones came after it.
    pub chat_seen: u64,
    pub trace: VecDeque<String>,
    pub sidebar: HashMap<String, String>,
    /// Age of the newest server packet at the last sample; None while stale.
    pub data_age: Option<Duration>,
    /// When the join in flight began; None when there is none.
    pub joining: Option<Instant>,
    /// True while we have already issued an intentional `halt()` on the current `rt.bot`
    /// and are awaiting its `DisconnectEvent` (idempotent against repeated `stop()` calls).
    pub halting: bool,
    /// Superseded/unwanted entities we halted out-of-band so their delayed Spawn/Disconnect
    /// events cannot clobber a newer active connection or join in flight. Always unmarked
    /// via `unmark_halted_entity` when Azalea reuses the entity for a fresh connection.
    pub halted_entities: VecDeque<Entity>,
    /// No connection attempt before this (backoff after a failure).
    pub retry_at: Instant,
    /// When a connected session last dropped (not for in-use). Used to distinguish a proxy's
    /// stale ghost session ("You are already online" right after a TCP drop) from a real login elsewhere.
    pub dropped_at: Option<Instant>,
    pub guard: GuardRt,
    /// Toggle-sneak policy: stay crouched while idle, stand while interacting with a spawner/menu.
    pub sneak: bool,
    /// True while a spawner/menu interaction (`collect`, `inspect`, `approve`) is in progress.
    pub interacting: bool,
    /// Last `shift` bit sent in `ServerboundPlayerInput` for this session.
    pub crouching: bool,
    /// Last-seen account balance from the server scoreboard sidebar: (numeric value, display text).
    pub balance: Option<(f64, String)>,
    /// Attempt and quote while a sale's final click is being confirmed.
    sale_quote: Option<(i64, f64)>,
    /// The task this worker runs (`task <worker> <task>`).
    pub task: Option<TaskRt>,
    /// The last command sent as this account (a task's or `exec`), and when.
    pub last_command: Option<(String, Instant)>,
    /// The server's last answer to a tab-completion request: (request id, suggestions).
    pub suggestions: Option<(u32, Vec<String>)>,
}

impl WorkerRt {
    pub fn new(account: Option<Account>, player: String, mode: Mode, sneak: bool, balance: Option<(f64, String)>) -> Self {
        Self {
            account,
            player,
            mode,
            bot: None,
            connected: false,
            since: None,
            fails: 0,
            crash_loop: false,
            busy: Default::default(),
            add_seq: 0,
            chat: VecDeque::new(),
            chat_seen: 0,
            trace: VecDeque::new(),
            sidebar: HashMap::new(),
            data_age: None,
            joining: None,
            halting: false,
            halted_entities: VecDeque::new(),
            retry_at: Instant::now(),
            dropped_at: None,
            guard: GuardRt::default(),
            sneak,
            interacting: false,
            crouching: false,
            balance,
            sale_quote: None,
            task: None,
            last_command: None,
            suggestions: None,
        }
    }

    pub fn mark_halted_entity(&mut self, entity: Entity) {
        if self.halted_entities.contains(&entity) {
            return;
        }
        if self.halted_entities.len() >= 32 {
            self.halted_entities.pop_front();
        }
        self.halted_entities.push_back(entity);
    }

    pub fn unmark_halted_entity(&mut self, entity: Entity) {
        self.halted_entities.retain(|e| *e != entity);
    }

    /// Start over after the operator stepped in: no backoff, no crash-loop stop.
    fn fresh(&mut self) {
        (self.fails, self.crash_loop, self.retry_at, self.dropped_at) = (0, false, Instant::now(), None);
    }
}

#[derive(Clone, Default)]
pub struct RouteRt {
    pub ok: bool,
    pub checked: bool,
    pub checked_at: Option<Instant>,
    pub egress: String,
    pub proxy: Option<SocketAddr>,
    /// Why the last check failed.
    pub problem: String,
    /// Globally monotonic generation bumped by `RouteRt::new_unchecked` and `invalidate_route_cache*`
    /// so an in-flight `check_route` cannot overwrite a newer invalidation, suffer ABA across
    /// `route_delete` + `route_upsert`, or pair new proxy credentials with an old `SocketAddr`.
    pub invalidate_gen: u64,
    /// Canonical `uuid:<32-hex>` owner for which `claim_egress_checked` succeeded on this check.
    pub verified_owner: Option<String>,
    /// SHA-256 digest of the exact `Route::proxy` URL probed when `ok == true` (`None` for host routes or failed checks).
    pub verified_proxy_hash: Option<[u8; 32]>,
}

static NEXT_ROUTE_GEN: AtomicU64 = AtomicU64::new(1);

pub fn next_route_gen() -> u64 {
    NEXT_ROUTE_GEN.fetch_add(1, Ordering::SeqCst)
}

/// SHA-256 digest of a route's raw proxy URL (including host, port, and credentials).
pub fn proxy_url_hash(proxy: Option<&str>) -> Option<[u8; 32]> {
    let url = proxy?;
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, url.as_bytes());
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    Some(out)
}

impl RouteRt {
    pub fn new_unchecked() -> Self {
        Self { invalidate_gen: next_route_gen(), ..Self::default() }
    }

    pub fn reset_invalidated(&mut self) {
        self.ok = false;
        self.checked = false;
        self.checked_at = None;
        self.egress.clear();
        self.proxy = None;
        self.problem.clear();
        self.invalidate_gen = next_route_gen();
        self.verified_owner = None;
        self.verified_proxy_hash = None;
    }
}

/// Active paced launch batch entry: `(queued_bot_ids, cancel_sender)`.
pub type MultiBatchEntry = (Vec<String>, tokio::sync::oneshot::Sender<()>);
pub type OAuthCancelEntry = (tokio::sync::oneshot::Sender<()>, tokio::task::JoinHandle<()>);

pub struct Ctx {
    pub cfg: Config,
    /// Where the config was read from; the server address is written back there.
    pub config_path: String,
    /// (decrypted token cache in RAM, sealed copy on disk) when Microsoft accounts are in use.
    pub token_cache: Option<(std::path::PathBuf, std::path::PathBuf)>,
    /// The server in use. Starts as `cfg.server`, changed by the `server` command.
    pub server: Mutex<String>,
    pub db: Db,
    pub alerts: UnboundedSender<Alert>,
    pub workers: Mutex<HashMap<String, WorkerRt>>,
    pub routes: Mutex<HashMap<String, RouteRt>>,
    pub gateway: Arc<crate::gateway::GatewayState>,
    /// True for standalone 24/7 daemons or client-spawned daemons explicitly detached by the user.
    pub detached: AtomicBool,
    /// Currently claimed interactive vault account ID (if switched in-game).
    pub active_account: Mutex<Option<String>>,
    /// Active Microsoft OAuth2 PKCE login sessions that can be cancelled by session ID.
    pub oauth_cancels: Mutex<HashMap<String, OAuthCancelEntry>>,
    /// Dynamically launched Multi bots (from `vault_accounts`) keyed by bot ID.
    pub dyn_bots: Mutex<HashMap<String, crate::multi_ops::DynBotSpec>>,
    /// Deduplicated multi-bot live chat ring buffer.
    pub multi_chat: Mutex<crate::multi_ops::MultiChatBuffer>,
    /// Active paced batch launches that can be cancelled on `multi_stop`, storing `(bot_ids, cancel_tx)`.
    pub multi_batches: Mutex<HashMap<String, MultiBatchEntry>>,
    /// Per-bot live open container metadata (menu_type, properties, merchant offers).
    pub gui_meta: Mutex<HashMap<String, crate::gui_ops::BotGuiMeta>>,
    /// Phase 5 automation policy runtime (auto-login prompts, armed states, packet stats, maps).
    pub policy_rt: Mutex<crate::policy_ops::PolicyRuntime>,
    /// Phase 7 Rust headless macro execution registry.
    pub macro_rt: Mutex<crate::macro_ops::MacroRuntime>,
    /// Phase 8 In-World POV / Pilot Mode runtime (leaf lock).
    pub pilot_rt: Mutex<crate::pilot_ops::PilotRuntime>,
    /// Tokio runtime handle for safe async spawning from Bevy ECS worker threads.
    pub rt_handle: tokio::runtime::Handle,
    /// Per-route single-flight mutexes coalescing concurrent `check_route` calls.
    pub route_check_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Per-Minecraft-UUID async mutexes serializing teardown-wait + `Swarm::add_with_opts` + `rt.bot`
    /// commit globally across static and dynamic workers sharing Azalea's `EntityUuidIndex` (`B-R8-H1`).
    pub uuid_connect_locks: Mutex<HashMap<uuid::Uuid, Arc<tokio::sync::Mutex<()>>>>,
    pub preflight_ok: AtomicBool,
    pub preflight_at: Mutex<Option<Instant>>,
    /// True once `ensure_accounts` has run under a passing preflight.
    pub accounts_loaded: AtomicBool,
    /// False while the server is a name that has not been looked up yet. That is done
    /// through the network, so only once the host passes its preflight.
    pub resolved: AtomicBool,
    /// Set while the fleet is being moved to another server: nothing may connect in between.
    pub moving: AtomicBool,
    /// Keys of the health incidents that are open, so that asking again costs no database write.
    pub incidents: Mutex<HashSet<String>>,
    pub tracker: Mutex<Tracker>,
    pub metrics: Mutex<Metrics>,
    pub usage: Mutex<Usage>,
    /// The binary and arguments this daemon was started with, for `restart`.
    pub exe: std::path::PathBuf,
    pub args: Vec<String>,
    pub running: Mutex<HashSet<String>>,
    pub swarm: OnceLock<Swarm>,
    pub started: Instant,
    /// The run before this one ended without logging its stop (crash, kill or power loss).
    pub unclean_start: bool,
}

static CTX: OnceLock<Ctx> = OnceLock::new();

pub fn init(ctx: Ctx) {
    assert!(CTX.set(ctx).is_ok(), "fleet initialised twice");
}

pub(crate) fn ctx() -> &'static Ctx {
    CTX.get().expect("fleet not initialised")
}

pub(crate) fn try_ctx() -> Option<&'static Ctx> {
    CTX.get()
}

/// Directory storing this daemon's DB, vault key, and sockets.
pub fn data_dir() -> std::path::PathBuf {
    let c = ctx();
    c.cfg
        .db
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| std::path::PathBuf::from("."))
}

/// Look up a route by ID across both TOML `config.toml` and SQLite `managed_routes`.
pub fn find_route(id: &str) -> Option<Route> {
    let c = ctx();
    if let Some(r) = c.cfg.routes.iter().find(|r| r.id == id) {
        return Some(r.clone());
    }
    let row = c.db.get_managed_route(id)?;
    managed_row_to_route(&row).ok()
}

pub fn managed_row_to_route(row: &crate::db::ManagedRouteRow) -> Result<Route> {
    let proxy = match &row.proxy_enc {
        Some(blob) if !blob.is_empty() => {
            let plain = crate::vault::decrypt_secret(&data_dir(), blob)?;
            Some(String::from_utf8(plain).context("decrypted proxy URL is not UTF-8")?)
        }
        _ => None,
    };
    Ok(Route {
        id: row.id.clone(),
        proxy,
        check_cmd: row.check_cmd.clone(),
        check_urls: row.check_urls.clone(),
        auto_check: row.auto_check,
        expect: row.expect.clone(),
        expect_fallback: row.expect_fallback.clone(),
        allow_any_client_ip: row.allow_any_client_ip,
    })
}

/// Every route (TOML first, then DB-managed routes whose ID isn't in TOML), paired with `is_managed`, `label`, and `updated_at`.
pub fn all_routes() -> Vec<(Route, bool, String, i64)> {
    let c = ctx();
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for r in &c.cfg.routes {
        seen.insert(r.id.clone());
        out.push((r.clone(), false, String::new(), 0));
    }
    for row in c.db.list_managed_routes() {
        if seen.insert(row.id.clone())
            && let Ok(r) = managed_row_to_route(&row)
        {
            out.push((r, true, row.label, row.updated_at));
        }
    }
    out
}

pub fn invalidate_route_cache(id: &str) {
    let mut routes = ctx().routes.lock().unwrap();
    if let Some(rt) = routes.get_mut(id) {
        rt.reset_invalidated();
    }
}

/// Atomically remove an egress record and invalidate every cached `RouteRt` under `c.routes`
/// (`routes -> db` leaf order) so neither CLI `forget-egress` nor IPC `egress_forget` can leave
/// stale `verified_owner` / `invalidate_gen` entries (`A-R8-M1`).
pub fn forget_egress_atomic(addr: &str) -> bool {
    let c = ctx();
    let removed = {
        let mut rts = c.routes.lock().unwrap();
        let removed = c.db.forget_egress(addr);
        for rt in rts.values_mut() {
            rt.reset_invalidated();
        }
        removed
    };
    crate::ipc::emit_if_ready("state_changed", json!({"egress_forgotten": addr, "removed": removed}));
    removed
}

/// Atomically clear a route's DB pinned egress and invalidate its `RouteRt` under `c.routes`
/// (`routes -> db` leaf order) so a concurrent `check_route` cannot immediately re-pin the old IP (`A-R8-L4`).
pub fn clear_route_pin_atomic(id: &str) {
    let c = ctx();
    let mut rts = c.routes.lock().unwrap();
    c.db.pin_egress(id, None);
    if let Some(rt) = rts.get_mut(id) {
        rt.reset_invalidated();
    }
}

/// Obtain the global per-Minecraft-UUID async serialization mutex (`B-R8-H1`).
/// Standalone leaf lock; MUST be `.lock().await`ed with ZERO `std::sync::Mutex` guards held.
pub fn uuid_connect_lock(uuid: uuid::Uuid) -> Arc<tokio::sync::Mutex<()>> {
    let mut map = ctx().uuid_connect_locks.lock().unwrap();
    map.entry(uuid)
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

/// Returns the conflicting `worker_id` if another static or dynamic worker (`!= self_id`)
/// currently owns a live, joining, or halting session for `uuid` (`B-R8-H1`).
/// Preserves lock order (`ecs` outside `c.workers`).
pub fn uuid_owned_by_other_worker(self_id: &str, uuid: uuid::Uuid, swarm: &Swarm) -> Option<String> {
    if let Some(ent) = {
        let ecs = swarm.ecs.read();
        ecs.get_resource::<EntityUuidIndex>().and_then(|idx| idx.get(&uuid))
    } && swarm_entity_is_live_or_connecting(swarm, ent)
    {
        let ecs = swarm.ecs.read();
        if let Some(st) = ecs.get::<State>(ent)
            && !st.worker.is_empty()
            && st.worker != self_id
        {
            return Some(st.worker.clone());
        }
    }
    let ws = ctx().workers.lock().unwrap();
    for (other_id, rt) in ws.iter() {
        if other_id != self_id
            && (rt.connected || rt.joining.is_some() || rt.halting)
            && rt.account.as_ref().is_some_and(|a| a.uuid() == uuid)
        {
            return Some(other_id.clone());
        }
    }
    None
}

/// Detach any offline worker's stale `rt.bot` handle that points at `entity` when `self_id`
/// legitimately adopts Azalea's reused `Entity` under `uuid_connect_lock` (`B-R8-H1`).
pub fn detach_offline_entity_holders(ws: &mut HashMap<String, WorkerRt>, self_id: &str, entity: Entity) {
    for (other_id, rt) in ws.iter_mut() {
        if other_id != self_id
            && !rt.connected
            && rt.joining.is_none()
            && !rt.halting
            && rt.bot.as_ref().is_some_and(|b| b.entity == entity)
        {
            rt.bot = None;
        }
    }
}

/// Look up any existing Azalea ECS entity for `account`'s UUID (Azalea `ab3f442` reuses entities
/// forever via `EntityUuidIndex`, even after `rt.bot` has been cleared to `None`, `B-R7-H2`).
pub fn swarm_entity_for_account(swarm: &Swarm, account: &Account) -> Option<Entity> {
    let uuid = account.uuid();
    let ecs = swarm.ecs.read();
    ecs.get_resource::<EntityUuidIndex>().and_then(|idx| idx.get(&uuid))
}

/// Teardown gate: true while `entity` still holds any `CreateConnectionTask`, `InternalReconnectAfter`,
/// `RawConnection` (including dead `is_alive == false` awaiting `PostUpdate` removal), or `AuthTask`
/// (`B-R8-M2`). Use `bot_connection_is_live_or_connecting` for `on_disconnect` filtering instead.
pub fn swarm_entity_is_live_or_connecting(swarm: &Swarm, entity: Entity) -> bool {
    let ecs = swarm.ecs.read();
    ecs.get::<CreateConnectionTask>(entity).is_some()
        || ecs.get::<InternalReconnectAfter>(entity).is_some()
        || ecs.get::<RawConnection>(entity).is_some()
        || ecs.get::<AuthTask>(entity).is_some()
}

/// Tear down an arbitrary ECS entity (used when `rt.bot` is `None` but `EntityUuidIndex` still
/// holds this worker's reused entity awaiting `PostUpdate` disconnect cleanup, `B-R7-H2`, `B-R8-M2`).
pub fn halt_swarm_entity(swarm: &Swarm, entity: Entity) {
    let mut ecs = swarm.ecs.write();
    let mut emit_disconnect = false;
    if let Ok(mut e) = ecs.get_entity_mut(entity) {
        emit_disconnect = e.contains::<RawConnection>();
        e.remove::<InternalReconnectAfter>();
        e.remove::<CreateConnectionTask>();
        e.remove::<AuthTask>();
    }
    if emit_disconnect {
        ecs.write_message(DisconnectEvent { entity, reason: None });
    }
}

/// Cancel a superseded uncommitted `Swarm::add_with_opts` client: removes pending connect/auth tasks
/// and ONLY writes a `DisconnectEvent` when `RawConnection` was already inserted so no spurious
/// `PostUpdate` disconnect races the next generation in the same tick (`B-R8-M2`).
pub fn halt_uncommitted_bot(bot: &Client) {
    let mut ecs = bot.ecs.write();
    let mut emit_disconnect = false;
    if let Ok(mut e) = ecs.get_entity_mut(bot.entity) {
        emit_disconnect = e.contains::<RawConnection>();
        e.remove::<InternalReconnectAfter>();
        e.remove::<CreateConnectionTask>();
        e.remove::<AuthTask>();
    }
    if emit_disconnect {
        ecs.write_message(DisconnectEvent { entity: bot.entity, reason: None });
    }
}

/// Pre-stamp `State { worker }` onto an existing disconnected reused entity right before
/// `Swarm::add_with_opts` (under `uuid_connect_lock`, after confirming `!swarm_entity_is_live_or_connecting`)
/// so a fast back-to-back tick cannot dispatch `Event::Spawn` with the prior worker's `State` (`B-R9-L5`).
pub fn prestamp_dead_entity_worker(swarm: &Swarm, entity: Entity, worker_id: &str) {
    let mut ecs = swarm.ecs.write();
    if let Ok(mut e) = ecs.get_entity_mut(entity) {
        e.insert(State { worker: worker_id.to_string() });
    }
}

/// True when `bot.entity`'s current ECS `State.worker` still belongs to `worker_id` (`B-R9-L5`).
fn bot_matches_worker_in_ecs(bot: &Client, worker_id: &str) -> bool {
    let ecs = bot.ecs.read();
    ecs.get::<State>(bot.entity).is_some_and(|st| st.worker == worker_id)
}

/// True when the Azalea client entity currently holds an active in-world connection
/// (used outside `c.workers` lock to ignore stale queued `Event::Spawn` on reused entities).
pub fn bot_is_spawned_and_alive(bot: &Client) -> bool {
    let ecs = bot.ecs.read();
    ecs.get::<InLoadedChunk>(bot.entity).is_some()
        && ecs.get::<RawConnection>(bot.entity).is_some_and(|c| c.is_alive())
}

/// True while the Azalea client entity has an active connection or in-flight join/reconnect task
/// (used outside `c.workers` lock to ignore stale queued `DisconnectEvent`s on reused entities and
/// ensure prior `RawConnection` teardown finished before calling `Swarm::add_with_opts`).
/// Standalone `AuthTask` is intentionally omitted because Azalea only polls `AuthTask` while
/// `RawConnection` is alive (`B-R7-M1`).
pub fn bot_connection_is_live_or_connecting(bot: &Client) -> bool {
    let ecs = bot.ecs.read();
    ecs.get::<CreateConnectionTask>(bot.entity).is_some()
        || ecs.get::<InternalReconnectAfter>(bot.entity).is_some()
        || ecs.get::<RawConnection>(bot.entity).is_some_and(|c| c.is_alive())
}

/// Panic-safe replacement for `bot.set_selected_hotbar_slot(slot)`: verifies the entity still has
/// an `Inventory` component under the ECS write lock so a concurrent disconnect can never panic
/// Azalea's `handle_set_selected_hotbar_slot_event` observer (`exit(101)`).
pub fn safe_set_selected_hotbar_slot(bot: &Client, slot: u8) -> Result<()> {
    ensure!(slot < 9, "hotbar slot {slot} out of range 0..=8");
    let mut ecs = bot.ecs.write();
    if ecs.get::<Inventory>(bot.entity).is_none() {
        bail!("bot disconnected (no active inventory)");
    }
    ecs.trigger(azalea::client_inventory::SetSelectedHotbarSlotEvent { entity: bot.entity, slot });
    Ok(())
}

/// Canonical owner key for `egress_history` on static Tazzyronth workers, matching
/// `account_ops::canonical_egress_owner` (`uuid:<32-hex>`) so a static worker and an imported
/// vault account for the same player never self-collide.
pub fn canonical_worker_egress_owner(worker: &Worker, loaded_uuid: Option<&str>) -> String {
    if let Some(u) = loaded_uuid {
        let compact: String = u.chars().filter(|c| *c != '-').collect::<String>().to_ascii_lowercase();
        if compact.len() == 32 && compact.bytes().all(|b| b.is_ascii_hexdigit()) {
            return format!("uuid:{compact}");
        }
    }
    if let Some(p) = worker.account.strip_prefix("prism:").or_else(|| worker.account.strip_prefix("modrinth:")) {
        let compact: String = p.chars().filter(|c| *c != '-').collect::<String>().to_ascii_lowercase();
        if compact.len() == 32 && compact.bytes().all(|b| b.is_ascii_hexdigit()) {
            return format!("uuid:{compact}");
        }
    }
    if let Some(name) = worker.account.strip_prefix("offline:") {
        let compact: String = crate::accounts::offline_uuid(name)
            .chars()
            .filter(|c| *c != '-')
            .collect::<String>()
            .to_ascii_lowercase();
        if compact.len() == 32 && compact.bytes().all(|b| b.is_ascii_hexdigit()) {
            return format!("uuid:{compact}");
        }
    }
    worker.account.clone()
}

pub async fn check_route_pub(r: &Route) -> bool {
    check_route(r).await
}

pub async fn check_preflight_pub() -> bool {
    check_preflight().await
}

fn static_worker_matches_player(w: &Worker, username: &str, compact_uuid: &str) -> bool {
    if (!username.is_empty() && (w.player().eq_ignore_ascii_case(username) || w.id.eq_ignore_ascii_case(username)))
        || (!compact_uuid.is_empty()
            && w.account
                .strip_prefix("prism:")
                .or_else(|| w.account.strip_prefix("modrinth:"))
                .is_some_and(|p| p.replace('-', "").eq_ignore_ascii_case(compact_uuid)))
    {
        return true;
    }
    let rt_match = try_with_worker(&w.id, |rt| {
        (!username.is_empty() && !rt.player.is_empty() && rt.player.eq_ignore_ascii_case(username))
            || (!compact_uuid.is_empty()
                && rt.account.as_ref().is_some_and(|a| a.uuid().simple().to_string().eq_ignore_ascii_case(compact_uuid)))
    })
    .unwrap_or(false);
    if rt_match {
        return true;
    }
    !compact_uuid.is_empty()
        && ctx()
            .db
            .account_uuid(&w.account)
            .is_some_and(|u| u.eq_ignore_ascii_case(compact_uuid))
}

/// If a fleet worker or dynamic Multi bot plays the same player/UUID, atomically reserve it (`MANUAL_RESERVED`)
/// and wait up to 5 s for a clean disconnect so the interactive client never collides with it.
pub async fn yield_worker_for_player(username: &str, player_uuid: &str) -> Option<String> {
    let c = ctx();
    let compact: String = player_uuid.chars().filter(|ch| *ch != '-').collect();
    let mut first_yielded: Option<String> = None;
    // 1. Yield ALL matching static Tazzyronth workers (do not return early before yielding matching
    //    dynamic bots sharing the same username/UUID, `B-R8-H1`).
    let static_matches: Vec<String> = c
        .cfg
        .workers
        .iter()
        .filter(|w| static_worker_matches_player(w, username, &compact))
        .map(|w| w.id.clone())
        .collect();
    for worker_id in static_matches {
        let already_manual = with_worker(&worker_id, |rt| rt.mode == Mode::Manual);
        if !already_manual {
            set_mode(&worker_id, Mode::Manual);
            stop(&worker_id, "claimed for in-game account switch");
            let _ = wait_until(Duration::from_secs(5), || with_worker(&worker_id, |rt| !rt.connected)).await;
        }
        if first_yielded.is_none() {
            first_yielded = Some(worker_id);
        }
    }
    // 2. Also yield ALL matching active dynamic Multi bots so the interactive client never collides.
    // Only transition to Mode::Manual if the bot was actually active (so release_worker_for_player
    // never auto-starts a dynamic bot the user had explicitly stopped).
    let dyn_ids: Vec<String> = {
        let mut dyn_bots = c.dyn_bots.lock().unwrap();
        let mut ws = c.workers.lock().unwrap();
        let matching: Vec<String> = dyn_bots
            .values()
            .filter(|b| {
                let spec_match = (!username.is_empty() && b.username.eq_ignore_ascii_case(username))
                    || (!compact.is_empty() && b.player_uuid.replace('-', "").eq_ignore_ascii_case(&compact));
                let rt_match = ws.get(&b.bot_id).is_some_and(|rt| {
                    (!username.is_empty() && !rt.player.is_empty() && rt.player.eq_ignore_ascii_case(username))
                        || (!compact.is_empty()
                            && rt.account.as_ref().is_some_and(|a| a.uuid().simple().to_string().eq_ignore_ascii_case(&compact)))
                });
                spec_match || rt_match
            })
            .map(|b| b.bot_id.clone())
            .collect();
        let mut yielded = Vec::new();
        for id in matching {
            if let Some(spec) = dyn_bots.get_mut(&id) {
                let rt_active = ws.get(&id).is_some_and(|rt| rt.connected || rt.joining.is_some());
                if spec.wanted || rt_active {
                    spec.wanted = false;
                    spec.batch_queued = false;
                    spec.connect_gen = spec.connect_gen.wrapping_add(1);
                    if let Some(rt) = ws.get_mut(&id) {
                        rt.mode = Mode::Manual;
                    }
                    yielded.push(id);
                }
            }
        }
        yielded
    };
    for bot_id in dyn_ids {
        stop(&bot_id, "claimed for in-game account switch");
        let _ = wait_until(Duration::from_secs(5), || with_worker(&bot_id, |rt| !rt.connected)).await;
        if first_yielded.is_none() {
            first_yielded = Some(bot_id);
        }
    }
    first_yielded
}

pub fn halt_bot(bot: &Client) {
    halt(bot);
}

pub fn stop_bot(w: &str, reason: &str) {
    stop(w, reason);
}

pub fn set_worker_paused(w: &str) {
    set_mode(w, Mode::Paused);
    stop(w, "paused by user");
}

pub fn set_worker_resumed(w: &str) {
    with_worker(w, |rt| {
        rt.crash_loop = false;
        rt.fails = 0;
        rt.retry_at = Instant::now();
    });
    set_mode(w, Mode::Active);
}

/// Release a worker or dynamic Multi bot previously reserved for an interactive account back to active mode.
pub fn release_worker_for_player(username: &str, player_uuid: &str) -> Option<String> {
    let c = ctx();
    let compact: String = player_uuid.chars().filter(|ch| *ch != '-').collect();
    if let Some(worker_id) = c
        .cfg
        .workers
        .iter()
        .find(|w| static_worker_matches_player(w, username, &compact))
        .map(|w| w.id.clone())
        && with_worker(&worker_id, |rt| rt.mode == Mode::Manual)
    {
        set_mode(&worker_id, Mode::Active);
        return Some(worker_id);
    }
    let dyn_id = {
        let dyn_bots = c.dyn_bots.lock().unwrap();
        dyn_bots
            .values()
            .find(|b| {
                (!username.is_empty() && b.username.eq_ignore_ascii_case(username))
                    || (!compact.is_empty() && b.player_uuid.replace('-', "").eq_ignore_ascii_case(&compact))
            })
            .map(|b| b.bot_id.clone())
    };
    if let Some(bot_id) = dyn_id
        && try_with_worker(&bot_id, |rt| rt.mode == Mode::Manual).unwrap_or(false)
    {
        if let Some(spec) = c.dyn_bots.lock().unwrap().get_mut(&bot_id) {
            spec.wanted = true;
        }
        set_mode(&bot_id, Mode::Active);
        return Some(bot_id);
    }
    None
}

pub fn config() -> &'static Config {
    &ctx().cfg
}

/// The control socket's path once the fleet exists; for the panic hook.
pub fn socket_path() -> Option<&'static std::path::Path> {
    CTX.get().map(|c| c.cfg.socket.as_path())
}

/// The gateway socket's path once the fleet exists; for the panic hook.
pub fn gateway_socket_path() -> Option<&'static std::path::Path> {
    CTX.get().map(|c| c.cfg.gateway_socket.as_path())
}

pub fn is_detached() -> bool {
    CTX.get().is_some_and(|c| c.detached.load(Ordering::SeqCst))
}

pub fn set_detached(detached: bool) {
    if let Some(c) = CTX.get() {
        c.detached.store(detached, Ordering::SeqCst);
        crate::ipc::emit_if_ready("state_changed", json!({"detached": detached}));
    }
}

pub fn uptime_secs() -> u64 {
    ctx().started.elapsed().as_secs()
}

fn server() -> String {
    ctx().server.lock().unwrap().clone()
}

fn resolved_socket() -> Option<SocketAddr> {
    ctx().swarm.get().filter(|_| ctx().resolved.load(Ordering::SeqCst)).map(|s| s.address.read().socket)
}

/// Whether an address is a literal one, which needs no lookup.
pub fn is_literal(address: &ServerAddr) -> bool {
    address.host.parse::<std::net::IpAddr>().is_ok()
}

/// Look the server's name up if that is still to do. Called only with a passing preflight.
async fn ensure_server() -> bool {
    let c = ctx();
    if c.resolved.load(Ordering::SeqCst) {
        return true;
    }
    let address = server();
    if address.trim().is_empty() {
        return false;
    }
    let found = match ServerAddr::try_from(address.as_str()) {
        Ok(parsed) => timeout(Duration::from_secs(10), ResolvedAddr::new(parsed)).await.ok().and_then(Result::ok),
        Err(_) => None,
    };
    let Some(found) = found else {
        raise(
            "health:server",
            format!("cannot find the server {address}; workers stay offline until it is found"),
            vec![("action", "tazzyronth server <address>".into())],
        );
        return false;
    };
    info!("server {address} resolved to {}", format_resolved(found.socket));
    *c.swarm.get().expect("swarm started").address.write() = found;
    c.resolved.store(true, Ordering::SeqCst);
    clear("health:server", format!("server {address} found"));
    true
}

pub fn ip_family(addr: SocketAddr) -> &'static str {
    if addr.is_ipv6() { "IPv6" } else { "IPv4" }
}

pub fn format_resolved(addr: SocketAddr) -> String {
    format!("{addr} ({})", ip_family(addr))
}

pub(crate) fn with_worker<T>(id: &str, f: impl FnOnce(&mut WorkerRt) -> T) -> T {
    f(ctx().workers.lock().unwrap().get_mut(id).expect("known worker"))
}

pub(crate) fn try_with_worker<T>(id: &str, f: impl FnOnce(&mut WorkerRt) -> T) -> Option<T> {
    ctx().workers.lock().unwrap().get_mut(id).map(f)
}

fn farm_names(worker: &str) -> String {
    let v: Vec<&str> = ctx().cfg.farms_of(worker).map(|f| f.id.as_str()).collect();
    if v.is_empty() { "-".into() } else { v.join(", ") }
}

pub fn send_test_alert(message: &str) {
    alert("WARNING", message.to_string(), vec![("source", "test".into())]);
}

fn alert(level: &'static str, title: String, fields: Vec<(&'static str, String)>) {
    send_alert(level, title, fields, 1);
}

fn send_alert(level: &'static str, title: String, fields: Vec<(&'static str, String)>, repeat: u32) {
    ctx().db.log(None, None, &Msg::Alert { level, title: &title });
    let field_map: serde_json::Map<String, Value> = fields.iter().map(|(k, v)| ((*k).to_string(), Value::String(v.clone()))).collect();
    crate::ipc::emit_if_ready("incident", json!({"level": level, "title": title, "fields": field_map}));
    if matches!(level, "WARNING" | "CRITICAL" | "RECOVERED") {
        crate::ipc::emit_if_ready("proximity", json!({"level": level, "title": title, "fields": field_map}));
    } else if matches!(level, "FOUND" | "DONE") {
        crate::ipc::emit_if_ready("task", json!({"level": level, "title": title, "fields": field_map}));
    }
    let _ = ctx().alerts.send(Alert { level, title, fields, repeat });
}

/// Open a health incident. Alerts once per incident; asking again while it is open does nothing.
fn raise(key: &str, title: String, fields: Vec<(&'static str, String)>) {
    if !ctx().incidents.lock().unwrap().insert(key.to_string()) {
        return;
    }
    if ctx().db.open_incident(key, "HEALTH", &title) {
        alert("HEALTH", title, fields);
    }
}

fn clear(key: &str, title: String) {
    if ctx().incidents.lock().unwrap().remove(key) && ctx().db.close_incident(key) {
        alert("RECOVERED", title, vec![]);
    }
}

/// Close an incident that no longer means anything, without announcing a recovery.
fn drop_incident(key: &str) {
    ctx().incidents.lock().unwrap().remove(key);
    ctx().db.close_incident(key);
}

fn set_mode(w: &str, mode: Mode) {
    with_worker(w, |rt| rt.mode = mode);
    ctx().db.set_worker_mode(w, mode.name());
    crate::ipc::emit_if_ready("state_changed", json!({"worker": w, "mode": mode.label()}));
}

/// Should this worker hold or attempt a connection right now?
fn wanted(w: &str) -> bool {
    wanted_inner(w, true)
}

/// Stricter variant for `Event::Spawn`: a `best_proxy` bot whose *assigned* route is failing
/// must disconnect (so `connect_loop` can re-select a healthy proxy) rather than staying online
/// on the failed route just because some other route is healthy (`B-R9-M2`).
fn wanted_to_stay_connected(w: &str) -> bool {
    wanted_inner(w, false)
}

fn wanted_inner(w: &str, allow_best_proxy_failover: bool) -> bool {
    let c = ctx();
    let dyn_spec = c.dyn_bots.lock().unwrap().get(w).cloned();
    if let Some(spec) = dyn_spec {
        if !spec.wanted {
            return false;
        }
        if !c.cfg.preflight_cmd.is_empty() && !c.preflight_ok.load(Ordering::SeqCst) {
            return false;
        }
        if let Some(ref rid) = spec.route_id {
            let rts = c.routes.lock().unwrap();
            if rts.get(rid).is_some_and(|rt| rt.checked && !rt.ok) {
                if spec.pin_mode == "strict_pin" || spec.proxy_mode == "manual_route" {
                    return false;
                }
                if spec.proxy_mode == "best_proxy" {
                    if !allow_best_proxy_failover {
                        return false;
                    }
                    let has_alt = rts.iter().any(|(other_id, other_rt)| other_id != rid && other_rt.ok);
                    if !has_alt {
                        return false;
                    }
                }
            }
        }
        return try_with_worker(w, |rt| rt.mode == Mode::Active && !rt.crash_loop).unwrap_or(false);
    }
    c.preflight_ok.load(Ordering::SeqCst)
        && c.resolved.load(Ordering::SeqCst)
        && !c.moving.load(Ordering::SeqCst)
        && c.routes.lock().unwrap().get(&c.cfg.worker(w).route).is_some_and(|r| r.ok)
        && try_with_worker(w, |rt| rt.mode == Mode::Active && !rt.crash_loop && rt.account.is_some()).unwrap_or(false)
}

/// A host or route check newer than this is not repeated before a connection attempt.
const FRESH: Duration = Duration::from_secs(10);

/// The one place connections are started. Four times a second it compares what should
/// be online with what is. Everything else only changes what is wanted, or stops.
async fn connect_loop() {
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

async fn try_connect(w: String, began: Instant) {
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
fn halt(bot: &Client) {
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
fn stop(w: &str, reason: &str) {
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
enum DisconnectAction {
    /// Kicked while online, or login refused outside the stale-session grace window: reserve for human.
    StepAside,
    /// Login refused with an `in_use` message shortly after our own session dropped (e.g.
    /// a proxy's join-cache still holding the dead socket): retry with backoff.
    RetryStaleSession(Duration),
    /// Ordinary disconnect or failed join.
    Normal,
}

fn classify_disconnect(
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

fn on_disconnect(bot: &Client, w: &str, reason: String) {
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
fn failed(w: &str, reason: String, stable: bool) {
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
fn begin_takeover(w: &str) {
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
fn takeover_label(w: &str) -> Option<String> {
    let c = ctx();
    let (route, egress, _) = c.db.takeover_open(w)?;
    if c.cfg.route_of(w).allow_any_client_ip {
        return Some("this machine's network".into());
    }
    let exit = if egress.is_empty() { "exit not seen yet".to_string() } else { format!("exit {egress}") };
    Some(format!("route {route}, {exit}"))
}

/// The human is using this account: go offline and stay off until released.
fn step_aside(w: &str, why: &str) {
    set_mode(w, Mode::Manual);
    begin_takeover(w);
    stop(w, why);
    alert("HEALTH", format!("{w}: {why}"), vec![("worker", w.into()), ("farms", farm_names(w)), ("action", format!("tazzyronth release {w}"))]);
}

/// Record a resource sample, and step aside for any game client started with one of the fleet's accounts.
fn apply_usage(usage: Usage) {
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
fn outside_route(cfg: &Config, client: &crate::usage::GameClient, failing: impl Fn(&str) -> Option<String>) -> Option<String> {
    let route = cfg.client_route(&client.player).filter(|route| !route.allow_any_client_ip)?;
    if route.proxy.is_some() && client.host_net {
        return Some(format!("it was started without `tazzyronth play`, so it leaves from this machine's network, not route {}", route.id));
    }
    failing(&route.id).map(|problem| format!("its route {} fails its check: {problem}", route.id))
}

/// One incident per game client that is outside its route.
fn check_clients(clients: &[crate::usage::GameClient]) {
    static OPEN: Mutex<Vec<u32>> = Mutex::new(Vec::new());
    let c = ctx();
    let failing = |id: &str| c.routes.lock().unwrap().get(id).filter(|rt| rt.checked && !rt.ok).map(|rt| rt.problem.clone());
    let mut now = Vec::new();
    for client in clients {
        if let Some(why) = outside_route(&c.cfg, client, failing) {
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
async fn resource_loop(mut sampler: Sampler) {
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

async fn seal_tokens() {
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
    c.db.log(None, None, &Msg::Stopped);
    if let Some((plain, sealed)) = &c.token_cache {
        let _ = crate::vault::seal_file(plain, sealed, c.cfg.vault_mode);
        let _ = std::fs::remove_file(plain);
    }
    let _ = std::fs::remove_file(&c.cfg.socket);
    let _ = std::fs::remove_file(&c.cfg.gateway_socket);
}

/// Incidents left open by an earlier run that no longer mean anything now.
fn drop_stale_incidents() {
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

// ---- tokens ----

/// Sign in the Microsoft accounts that are not loaded yet. One that needs a browser
/// sign-in stays offline and is reported; the rest of the fleet is not held up by it.
async fn ensure_accounts() {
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
async fn ensure_accounts_once() {
    let c = ctx();
    if c.accounts_loaded.load(Ordering::SeqCst) || !host_ok().await {
        return;
    }
    c.accounts_loaded.store(true, Ordering::SeqCst);
    ensure_accounts().await;
}

/// Whether the host passes its preflight, checking again if the last look is old.
async fn host_ok() -> bool {
    let c = ctx();
    if c.preflight_at.lock().unwrap().is_none_or(|t| t.elapsed() > FRESH) {
        check_preflight().await;
    }
    c.preflight_ok.load(Ordering::SeqCst)
}

/// Renew one account's Minecraft token if that is due. An account from Prism is renewed
/// here first; the library then only picks the new token up (see prism.rs).
async fn renew(w: &Worker, account: &Account) -> Result<(), String> {
    if let (Some(key), Some((plain, _))) = (w.account.strip_prefix("prism:"), &ctx().token_cache) {
        crate::prism::renew(plain, key, crate::prism::MARGIN).await.map_err(|e| format!("{e:#}"))?;
    } else if let (Some(key), Some((plain, _))) = (w.account.strip_prefix("modrinth:"), &ctx().token_cache) {
        crate::modrinth::renew(plain, key, crate::modrinth::MARGIN).await.map_err(|e| format!("{e:#}"))?;
    }
    account.refresh().await.map_err(|e| e.to_string())
}

fn renewal_failed(w: &str, e: &str) {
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
async fn refresh_tokens(only: Option<&str>) -> String {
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

// ---- guard (ExploitPreventer + OpSec) ----

/// EP lets a local server's packs come from local addresses.
fn server_is_local() -> bool {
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

fn guard_report() -> String {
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
    for (egress, account, first, last) in c.db.egress_history() {
        let owner = c.cfg.workers.iter().find(|w| w.account == account).map_or("(no worker now)", |w| w.id.as_str());
        let prefixes = crate::db::egress_prefix_summary(&egress, c.cfg.unique_egress_v4_prefix, c.cfg.unique_egress_v6_prefix);
        let suffix = if prefixes.is_empty() { String::new() } else { format!(" [{prefixes}]") };
        out += &format!("address {egress:<40} belongs to {owner}, first used {}, last {}{suffix}\n", clock(first), clock(last));
    }
    out
}

/// One copy of the state database per day, the newest `backup_keep` kept.
async fn backup_loop() {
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

// ---- collection ----

fn stage(farm: &str, s: &str) {
    ctx().db.set_farm_state(farm, s);
    // Failure injection for the interrupted-action test, in debug builds only. SIGKILL, not
    // abort(): it dies just as abruptly but leaves no core dump and raises no crash notification.
    if cfg!(debug_assertions) && std::env::var("TAZZY_CRASH_AT").as_deref() == Ok(s) {
        unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
    }
}

fn block(farm: &Farm) -> BlockPos {
    BlockPos::new(farm.block[0], farm.block[1], farm.block[2])
}

/// The same coordinates in another dimension are a different block.
fn in_world(bot: &Client, farm: &Farm) -> Result<()> {
    let here = bot.world_name()?.0.to_string();
    let short = |s: &str| s.trim_start_matches("minecraft:").to_string();
    ensure!(short(&here) == short(&farm.world), "worker is in {here}, the farm is in {}", farm.world);
    Ok(())
}

fn saw_menu(farm: &Farm, step: usize, snap: &Snapshot, corr: &str) {
    let msg = Msg::MenuSnapshot { farm: &farm.id, step, kind: &snap.kind, title: &snap.title, items: snap.slots.len() };
    ctx().db.log(Some(&farm.worker), Some(corr), &msg);
}

enum Done {
    Sold(f64, f64),
    Reconciled(f64, f64),
    Nothing,
}

/// How far a collection got, for when it ends in an error.
#[derive(Default)]
struct Progress {
    attempt: Option<i64>,
    /// The action's own click was sent. From here an error means the outcome is unknown.
    acted: bool,
}

/// An error after the action click leaves the attempt row open: the next run settles
/// it by comparing the gauge before clicking anything.
async fn collect(bot: &Client, farm: &Farm, prints: &[Fingerprint], corr: &str, progress: &mut Progress) -> Result<Done> {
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

fn needs_operator(farm: &Farm, reason: &str, action: String) {
    ctx().db.farm_failed(&farm.id, "NEEDS_OPERATOR", reason, 0, false);
    raise(
        &format!("health:operator:{}", farm.id),
        format!("farm {} needs you: {reason}", farm.id),
        vec![("worker", farm.worker.clone()), ("action", action)],
    );
}

/// Holds a worker out of toggle-sneak while it interacts with a spawner/menu,
/// then restores crouch once the interaction finishes (or if the guard drops early).
struct StandGuard {
    worker: String,
    had_crouch: bool,
}

impl StandGuard {
    async fn enter(w: &str, bot: &Client) -> Self {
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

    async fn finish(self) {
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

async fn run_collection(farm: Farm) {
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

async fn schedule_loop() {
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

// ---- proximity ----

async fn watch_loop() {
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
            // A task takes the worker among strangers: players are tracked and shown, their alerts held back unless
            // the task asks for them.
            let quiet = with_worker(&w, |rt| rt.task.as_ref().is_some_and(|t| !t.player_alerts));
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
            for a in alerts.into_iter().filter(|_| !quiet) {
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

fn proximity_alert(w: &str, dimension: &str, a: watch::Alert, age: Duration) {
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

// ---- routes ----

/// Ok((egress the check reported, resolved proxy address)).
async fn probe_route(r: &Route) -> Result<(String, Option<SocketAddr>), String> {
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
        let seen = crate::egress::probe_urls(parsed_proxy.as_ref(), &r.check_urls, ctx().cfg.require_ipv6).await?;
        return Ok((seen, proxy));
    }
    Ok((String::new(), proxy))
}

/// The host-wide precondition (VPN connected, lockdown on, ...). Err holds the reason.
async fn preflight() -> Result<(), String> {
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
async fn check_preflight() -> bool {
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
async fn check_route(r: &Route) -> bool {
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
async fn recheck_failing() {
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

async fn check_routes() {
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

// ---- operator commands ----

async fn control_loop() -> Result<()> {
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

fn gateway_decider() -> crate::gateway::DecisionFn {
    Arc::new(|selector: String| {
        Box::pin(async move { evaluate_gateway_selector(&selector).await })
    })
}

async fn evaluate_gateway_selector(selector: &str) -> crate::gateway::UpstreamDecision {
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

fn ensure_gateway_policy_allowed_for_active_id(active_id: Option<&str>, policy: &crate::gateway::GatewayPolicy) -> Result<()> {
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

const HELP: &str = "commands: status | top | server [address] | restart [worker] | shutdown | farms | routes | guard | refresh [worker] | incidents | log [lines] | forget-egress <address> | pause <worker> | resume <worker> | takeover <worker> | \
release <worker> [--force] | exec <worker> <command> | complete <worker> <text> | task <worker> <task>|stop | sneak <worker> [on|off] | locate <worker> | collect <farm> [--in <dur>] | inspect <farm> | approve <farm> [--reset] | accept-route <route> | \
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
    if !matches!(cmd, "status" | "top" | "farms" | "routes" | "guard" | "incidents" | "log") {
        let target = match cmd {
            "pause" | "stop" | "resume" | "start" | "restart" | "takeover" | "release" | "exec" | "complete" | "task" | "sneak" | "locate" | "refresh" => worker().ok(),
            "collect" | "inspect" | "approve" => farm().ok().map(|f| f.worker.as_str()),
            _ => None,
        };
        c.db.log(target, None, &Msg::Command { line });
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
            set_mode(w, Mode::Paused);
            c.db.log(Some(w), None, &Msg::Pause);
            stop(w, "paused by operator");
            format!("{w} paused")
        }
        "resume" | "start" => {
            let w = worker()?;
            ensure!(with_worker(w, |rt| rt.mode) != Mode::Manual, "{w} is under manual control; use release");
            with_worker(w, WorkerRt::fresh);
            set_mode(w, Mode::Active);
            clear(&format!("health:crashloop:{w}"), format!("{w} resumed by operator"));
            format!("{w} resumed")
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
        "task" => {
            let w = worker()?;
            match extra {
                Some("stop") => stop_task_pub(w)?,
                Some(id) => {
                    let task = crate::automation_ops::find_task(id).with_context(|| format!("unknown task {id}"))?;
                    start_task(w, &task)?
                }
                None => bail!("usage: task <worker> <task> | task <worker> stop"),
            }
        }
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

static SUGGEST_IDS: AtomicU64 = AtomicU64::new(0);

/// Asks the server what it would suggest for `text` (the client's tab completion). Nothing is run.
async fn complete(w: &str, text: &str) -> Result<String> {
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
async fn exec(w: &str, text: &str) -> Result<String> {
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

static TASK_RUNS: AtomicU64 = AtomicU64::new(0);

/// A task in progress on one worker.
pub struct TaskRt {
    pub id: String,
    /// Which start of it, so a run that was stopped ends for good even if the task is started again.
    run: u64,
    pub round: u64,
    pub command: String,
    pub since: Instant,
    pub player_alerts: bool,
}

pub fn start_task_pub(w: &str, task: &Task) -> Result<String> {
    ensure!(ctx().workers.lock().unwrap().contains_key(w), "unknown worker {w}");
    start_task(w, task)
}

pub fn stop_task_pub(w: &str) -> Result<String> {
    let c = ctx();
    let id = try_with_worker(w, |rt| rt.task.take())
        .with_context(|| format!("unknown worker {w}"))?
        .with_context(|| format!("{w} runs no task"))?
        .id;
    c.db.log(Some(w), None, &Msg::Task { task: &id, event: "stopped", detail: "by operator" });
    Ok(format!("{w}: task {id} stopped"))
}

fn start_task(w: &str, task: &Task) -> Result<String> {
    let c = ctx();
    // A task moves the worker; a farm needs it where the farm is.
    ensure!(c.cfg.farms_of(w).next().is_none(), "{w} looks after farms ({}); a task would take it away from them", farm_names(w));
    let run = TASK_RUNS.fetch_add(1, Ordering::Relaxed) + 1;
    let started = with_worker(w, |rt| {
        if !rt.connected || rt.mode != Mode::Active {
            return Err(anyhow!("{w} is not connected and active"));
        }
        if let Some(t) = &rt.task {
            return Err(anyhow!("{w} already runs task {}; task {w} stop first", t.id));
        }
        rt.task = Some(TaskRt { id: task.id.clone(), run, round: 0, command: String::new(), since: Instant::now(), player_alerts: task.player_alerts });
        Ok(())
    });
    started?;
    c.db.log(Some(w), None, &Msg::Task { task: &task.id, event: "started", detail: "" });
    spawn_local(task_loop(w.to_string(), task.clone(), run));
    let alerts = if task.player_alerts { "player alerts stay on" } else { "players are still tracked; their Discord alerts are off while it runs" };
    Ok(format!("{w}: task {} started ({alerts})", task.id))
}

/// The nearest entity of one of `kinds` that this worker's connection delivered.
struct Sighting {
    kind: String,
    count: usize,
    at: azalea::Vec3,
    me: azalea::Vec3,
}

fn sighting(bot: &Client, kinds: &[azalea::registry::builtin::EntityKind]) -> Option<Sighting> {
    if kinds.is_empty() {
        return None;
    }
    let me = bot.position().ok()?;
    let found: Vec<_> = bot
        .nearest_entities_by::<&EntityKindComponent, Without<LocalEntity>>(|k: &EntityKindComponent| kinds.contains(&k.0))
        .ok()?
        .into_iter()
        .filter(|e| e.component::<LoadedBy>().is_ok_and(|by| by.contains(&bot.entity)))
        .collect();
    let first = found.first()?;
    let (kind, at) = (first.component::<EntityKindComponent>().ok()?.0, first.position().ok()?);
    Some(Sighting { kind: kind.to_str().trim_start_matches("minecraft:").to_string(), count: found.len(), at, me })
}

/// "north-east": where an offset points, Minecraft's way (north is -z, east is +x); "above", "below" or "here"
/// when it is less than a block away across.
fn direction(dx: f64, dy: f64, dz: f64) -> &'static str {
    match (dx.hypot(dz) < 1.0, dy) {
        (true, d) if d > 0.5 => "above",
        (true, d) if d < -0.5 => "below",
        (true, _) => "here",
        (false, _) => compass(dx, dz),
    }
}

fn compass(dx: f64, dz: f64) -> &'static str {
    const NAMES: [&str; 8] = ["south", "south-west", "west", "north-west", "north", "north-east", "east", "south-east"];
    // 0 degrees is south (+z), turning towards west (-x), as Minecraft's yaw does.
    let deg = (-dx).atan2(dz).to_degrees().rem_euclid(360.0);
    NAMES[((deg + 22.5) / 45.0) as usize % 8]
}

fn coords(v: azalea::Vec3) -> String {
    format!("{} {} {}", v.x.floor() as i64, v.y.floor() as i64, v.z.floor() as i64)
}

/// A random order of 0..n (from the system's random source, as everywhere here), not starting with `last`, so random
/// rounds cover every command before any repeats and never send the same one twice running.
fn deal(n: usize, last: Option<usize>) -> Vec<usize> {
    let mut v: Vec<usize> = (0..n).collect();
    for i in (1..n).rev() {
        let j = (uuid::Uuid::new_v4().as_u128() % (i as u128 + 1)) as usize;
        v.swap(i, j);
    }
    if n > 1 && Some(v[0]) == last {
        v.swap(0, n - 1);
    }
    v
}

enum TaskEnd {
    Stopped,
    Lost(&'static str),
    Entity(Sighting, String),
    Chat(String),
    Rounds,
}

async fn task_loop(w: String, task: Task, run: u64) {
    let c = ctx();
    let began = Instant::now();
    let mut rounds = 0u64;
    let mut last = String::new();
    let (mut bag, mut picked) = (VecDeque::<usize>::new(), None);
    let mine = |rt: &WorkerRt| rt.task.as_ref().is_some_and(|t| t.run == run);
    let wanted: Vec<String> = task.until_chat.iter().map(|s| s.to_lowercase()).collect();
    let world = |bot: &Client| bot.world_name().map_or_else(|_| "unknown".to_string(), |n| n.0.to_string());
    let end = 'run: loop {
        if task.max_rounds > 0 && rounds >= task.max_rounds {
            break TaskEnd::Rounds;
        }
        let (bot, busy, chat_seen) = match with_worker(&w, |rt| (mine(rt), rt.bot.clone().filter(|_| rt.connected), rt.busy.clone(), rt.chat_seen)) {
            (false, ..) => break TaskEnd::Stopped,
            (true, None, ..) => break TaskEnd::Lost("the worker disconnected"),
            (true, Some(bot), busy, seen) => (bot, busy, seen),
        };
        // Never send the next command once something is in sight.
        if let Some(s) = sighting(&bot, &task.until_entities) {
            break TaskEnd::Entity(s, world(&bot));
        }
        let pick = match task.order {
            Order::InTurn => (rounds as usize) % task.commands.len(),
            Order::Random => {
                if bag.is_empty() {
                    bag = deal(task.commands.len(), picked).into();
                }
                bag.pop_front().unwrap_or(0)
            }
        };
        picked = Some(pick);
        last = task.commands[pick].trim().trim_start_matches('/').to_string();
        let from = (bot.position().ok(), world(&bot));
        {
            // Not in the middle of someone else's menu.
            let _busy = busy.lock().await;
            bot.write_command_packet(&last);
        }
        rounds += 1;
        with_worker(&w, |rt| {
            if let Some(t) = rt.task.as_mut().filter(|t| t.run == run) {
                (t.round, t.command) = (rounds, last.clone());
            }
            rt.last_command = Some((format!("/{last}"), Instant::now()));
        });
        push_trace(&w, format!("task {} round {rounds}: /{last}", task.id));
        let sent = Instant::now();
        let mut moved: Option<Instant> = None;
        let mut chat_read = chat_seen;
        loop {
            sleep(Duration::from_millis(200)).await;
            let (on, bot, seen, chat) = with_worker(&w, |rt| (mine(rt), rt.bot.clone().filter(|_| rt.connected), rt.chat_seen, rt.chat.clone()));
            if !on {
                break 'run TaskEnd::Stopped;
            }
            let Some(bot) = bot else { break 'run TaskEnd::Lost("the worker disconnected") };
            if let Some(s) = sighting(&bot, &task.until_entities) {
                break 'run TaskEnd::Entity(s, world(&bot));
            }
            let new = (seen - chat_read).min(chat.len() as u64) as usize;
            chat_read = seen;
            if let Some(line) = chat.iter().skip(chat.len() - new).find(|l| wanted.iter().any(|x| l.to_lowercase().contains(x))) {
                break 'run TaskEnd::Chat(line.clone());
            }
            if moved.is_none() {
                let now = (bot.position().ok(), world(&bot));
                let jumped = match (from.0, now.0) {
                    (Some(a), Some(b)) => a.distance_to(b) > 16.0,
                    _ => false,
                };
                if jumped || now.1 != from.1 {
                    moved = Some(Instant::now());
                }
            }
            let settled = moved.is_some_and(|m| m.elapsed().as_secs_f64() >= task.settle_secs);
            if settled || (moved.is_none() && sent.elapsed().as_secs_f64() >= task.round_secs) {
                break;
            }
        }
    };
    // Only the run that is still assigned clears the assignment. Players seen while alerts were off are forgotten,
    // so whoever is near when the task ends is announced as new.
    with_worker(&w, |rt| {
        if mine(rt) {
            rt.task = None;
        }
    });
    if !task.player_alerts {
        c.tracker.lock().unwrap().forget(&w);
    }
    let took = span(began.elapsed().as_millis() as i64);
    let summary = format!("{rounds} rounds in {took}, last command /{last}");
    let (event, detail) = match &end {
        TaskEnd::Stopped => ("stopped", "by operator".to_string()),
        TaskEnd::Lost(why) => ("ended", why.to_string()),
        TaskEnd::Entity(s, _) => ("found", format!("{} at {}", s.kind, coords(s.at))),
        TaskEnd::Chat(line) => ("found", line.clone()),
        TaskEnd::Rounds => ("ended", format!("after {rounds} rounds")),
    };
    c.db.log(Some(&w), None, &Msg::Task { task: &task.id, event, detail: &detail });
    let repeat = c.cfg.notify.repeat.max(1);
    match end {
        TaskEnd::Stopped => {}
        TaskEnd::Entity(s, world) => {
            let (dx, dy, dz) = (s.at.x - s.me.x, s.at.y - s.me.y, s.at.z - s.me.z);
            let d = (dx * dx + dy * dy + dz * dz).sqrt();
            let dyn_spec = c.dyn_bots.lock().unwrap().get(&w).cloned();
            let srv = dyn_spec.as_ref().map(|sp| sp.server.clone()).filter(|s| !s.is_empty()).unwrap_or_else(server);
            let next_hint = if dyn_spec.is_some() {
                format!("the bot stays there: switch to {w} or open Multi Console")
            } else {
                format!("the worker stays there: tazzyronth takeover {w}")
            };
            // What the operator needs to go and get it: where it is, where the worker waits, which server.
            send_alert(
                "FOUND",
                format!("{} found by {w} at {} ({d:.1} blocks {})", s.kind, coords(s.at), direction(dx, dy, dz)),
                vec![
                    ("worker", w.clone()),
                    ("task", task.id.clone()),
                    ("seen", format!("{} {}", s.count, s.kind)),
                    (if s.count > 1 { "nearest at" } else { "at" }, coords(s.at)),
                    ("worker at", coords(s.me)),
                    ("world", world),
                    ("server", format!("{srv} (last command /{last})")),
                    ("distance", format!("{d:.1} blocks")),
                    ("direction", direction(dx, dy, dz).into()),
                    ("vertical", height(dy)),
                    ("search", summary),
                    ("next", next_hint),
                    ("observed_at", format!("<t:{}:T>", now_ms() / 1000)),
                ],
                repeat,
            );
        }
        TaskEnd::Chat(line) => send_alert(
            "FOUND",
            format!("{w}: chat matched for task {}", task.id),
            vec![("worker", w.clone()), ("task", task.id.clone()), ("line", line), ("search", summary), ("observed_at", format!("<t:{}:T>", now_ms() / 1000))],
            repeat,
        ),
        TaskEnd::Lost(why) => alert("HEALTH", format!("{w}: task {} ended: {why}", task.id), vec![("worker", w.clone()), ("search", summary)]),
        TaskEnd::Rounds => alert("DONE", format!("{w}: task {} ended, nothing found", task.id), vec![("worker", w.clone()), ("search", summary)]),
    }
}

/// "62.0 blocks above", from the worker's point of view.
fn height(dy: f64) -> String {
    match dy {
        d if d.abs() < 0.5 => "level".into(),
        d if d > 0.0 => format!("{d:.1} blocks above"),
        d => format!("{:.1} blocks below", -d),
    }
}

fn span(ms: i64) -> String {
    let s = ms.max(0) / 1000;
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m{:02}s", s / 60, s % 60),
        _ => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
    }
}

fn local(ms: i64) -> libc::tm {
    let t = (ms / 1000) as libc::time_t;
    let mut tm = unsafe { std::mem::zeroed::<libc::tm>() };
    unsafe { libc::localtime_r(&t, &mut tm) };
    tm
}

/// Local "MM-DD HH:MM:SS".
fn clock(ms: i64) -> String {
    let tm = local(ms);
    format!("{:02}-{:02} {:02}:{:02}:{:02}", tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec)
}

/// Local "YYYY-MM-DD".
fn date(ms: i64) -> String {
    let tm = local(ms);
    format!("{:04}-{:02}-{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday)
}

/// One readable line for an audit event.
fn describe(kind: &str, body: &str) -> String {
    let v: Value = serde_json::from_str(body).unwrap_or_default();
    describe_event(kind, &v)
}

fn describe_event(kind: &str, v: &Value) -> String {
    let s = |k: &str| v[k].as_str().unwrap_or_default().to_string();
    let num = |k: &str| v[k].as_f64().map_or("-".to_string(), |x| x.to_string());
    match kind {
        "Alert" => format!("{}: {}", s("level"), s("title")),
        "ConnectionChanged" if v["connected"] == true => "connected".into(),
        "ConnectionChanged" => format!("disconnected: {}", s("reason")),
        "ActionResult" => format!("farm {}: {} (menu value {} -> {})", s("farm"), s("outcome"), num("gauge_before"), num("gauge_after")),
        "Error" => format!("error: {}", s("detail")),
        "Takeover" => format!("takeover in {} s. {}", num("seconds"), s("launched")),
        "Release" => if v["forced"] == true { "released (forced)" } else { "released" }.into(),
        "RouteChecked" => format!("route {} {} {}", s("route"), if v["ok"] == true { "ok" } else { "FAILED" }, s("detail")).trim_end().to_string(),
        "TokenRefresh" if v["ok"] == true => "token good".into(),
        "TokenRefresh" => "token renewal FAILED".into(),
        "GuardEvent" => format!("server probe: {} {}", s("kind"), s("detail")).trim_end().to_string(),
        "Command" => format!("> {}", s("line")),
        "GameCommand" => s("line"),
        "MoneyReceipt" => s("text"),
        "BalanceChanged" => format!("Displayed balance {} → {}", s("before"), s("after")),
        "Task" => format!("task {} {} {}", s("task"), s("event"), s("detail")).trim_end().to_string(),
        "Started" => format!("daemon started (version {})", s("version")),
        other => other.into(),
    }
}

pub fn activity(category: &str, worker: Option<&str>, before: Option<i64>, search: Option<&str>) -> Value {
    const PAGE_SIZE: usize = 50;
    let c = ctx();
    let rows = c.db.activity(category, worker, before, search, PAGE_SIZE + 1);
    let next_before = (rows.len() > PAGE_SIZE).then(|| rows[PAGE_SIZE - 1].id);
    let events: Vec<Value> = rows.into_iter().take(PAGE_SIZE).map(|row| {
        let body: Value = serde_json::from_str(&row.body).unwrap_or_default();
        let (kind, amount, tax, basis) = match row.kind.as_str() {
            "GameCommand" => ("command", None, None, None),
            "Command" => ("operator", None, None, None),
            "MoneyReceipt" => (
                body["kind"].as_str().unwrap_or("transaction"),
                body["amount"].as_f64(),
                body["tax"].as_f64(),
                body["amount"].as_f64().map(|_| "reported"),
            ),
            "BalanceChanged" => ("balance", None, None, None),
            "ActionResult" if matches!(body["outcome"].as_str(), Some("SUCCEEDED" | "RECONCILED")) &&
                body["action"].as_str().unwrap_or_else(|| c.cfg.farms.iter().find(|f| body["farm"] == f.id)
                    .map_or("sell_all", |f| f.action.as_str())) == "sell_all" => (
                "spawner_sale", body["proceeds"].as_f64(), None, body["amount_basis"].as_str(),
            ),
            _ => ("spawner_attempt", None, None, None),
        };
        json!({
            "id": row.id, "at_ms": row.at_ms, "worker": row.worker, "kind": kind, "amount": amount,
            "tax": tax, "amount_basis": basis, "text": describe_event(&row.kind, &body),
        })
    }).collect();
    json!({ "events": events, "next_before": next_before })
}

fn rss_mb() -> f64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    status.lines().find(|l| l.starts_with("VmRSS")).and_then(|l| l.split_whitespace().nth(1)?.parse::<f64>().ok()).unwrap_or(0.0) / 1024.0
}

struct FarmSnap<'a> {
    farm: &'a Farm,
    row: crate::db::FarmRow,
    approved: bool,
}

enum NextSell {
    None,
    Due(i64),
    Unapproved,
    NeedsOperator,
}

fn load_farm_snaps(c: &Ctx) -> Vec<FarmSnap<'_>> {
    c.cfg
        .farms
        .iter()
        .map(|f| FarmSnap {
            farm: f,
            row: c.db.farm(&f.id),
            approved: (0..c.cfg.steps(f).len()).all(|i| c.db.fingerprint(&f.id, i).is_some()),
        })
        .collect()
}

fn worker_next_sell(snaps: &[FarmSnap<'_>], worker: &str, now: i64) -> NextSell {
    let mine: Vec<&FarmSnap<'_>> = snaps.iter().filter(|s| s.farm.worker == worker).collect();
    if mine.is_empty() {
        return NextSell::None;
    }
    let earliest = mine
        .iter()
        .filter(|s| s.approved && s.row.state != "NEEDS_OPERATOR")
        .map(|s| s.row.next_due_at - now)
        .min();
    if let Some(due_in) = earliest {
        NextSell::Due(due_in)
    } else if mine.iter().any(|s| !s.approved) {
        NextSell::Unapproved
    } else {
        NextSell::NeedsOperator
    }
}

fn total_balance(ws: &HashMap<String, WorkerRt>) -> Option<f64> {
    let mut sum = 0.0;
    let mut any = false;
    for rt in ws.values() {
        if let Some((v, _)) = &rt.balance {
            sum += v;
            any = true;
        }
    }
    any.then_some(sum)
}

/// Everything the dashboard shows, as JSON.
pub fn state() -> Value {
    let c = ctx();
    let now = now_ms();
    let farm_snaps = load_farm_snaps(c);
    let summary = {
        let m = c.metrics.lock().unwrap();
        let sock = resolved_socket();
        let (workers_online, total_bal) = {
            let ws = c.workers.lock().unwrap();
            (ws.values().filter(|rt| rt.connected).count(), total_balance(&ws))
        };
        json!({
            "server": server(),
            "server_resolved": sock.map(|s| s.to_string()),
            "server_family": sock.map(ip_family),
            "started_at_ms": now - c.started.elapsed().as_millis() as i64,
            "workers_online": workers_online,
            "total_balance": total_bal,
            "total_balance_text": total_bal.map(format_money),
            "usage": *c.usage.lock().unwrap(),
            "uptime_secs": c.started.elapsed().as_secs(),
            "packets_per_sec": m.packets_per_sec.round(),
            "lag_avg_ms": (m.lag_avg_ms * 10.0).round() / 10.0,
            "lag_max_ms": m.lag_max_ms.round(),
            "rss_mb": rss_mb().round(),
            // For the dashboard's set-up steps.
            "exe": std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default(),
            "dir": std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_default(),
        })
    };
    let workers: Vec<Value> = {
        let dyn_bots = c.dyn_bots.lock().unwrap();
        let (ws, routes, tracker) = (c.workers.lock().unwrap(), c.routes.lock().unwrap(), c.tracker.lock().unwrap());
        let mut out: Vec<Value> = c
            .cfg
            .workers
            .iter()
            .filter_map(|w| {
                let rt = ws.get(&w.id)?;
                let players: Vec<Value> = tracker
                    .view(&w.id)
                    .iter()
                    .map(|v| json!({"name": v.name.as_deref().unwrap_or(&v.uuid), "distance": v.d3, "across": v.dh, "height": height(v.dy), "closing": v.closing, "level": v.level.name()}))
                    .collect();
                let (next_sell_state, next_sell_ms) = match worker_next_sell(&farm_snaps, &w.id, now) {
                    NextSell::None => (None, None),
                    NextSell::Due(ms) => (Some("due"), Some(ms)),
                    NextSell::Unapproved => (Some("unapproved"), None),
                    NextSell::NeedsOperator => (Some("needs_operator"), None),
                };
                Some(json!({
                    "id": w.id,
                    "source": "tazzyronth",
                    "player": rt.player,
                    "signed_in": rt.account.is_some(),
                    "mode": rt.mode.label(),
                    "takeover": if rt.mode == Mode::Manual { c.db.takeover_open(&w.id).map(|(route, egress, at)| json!({"route": route, "egress": egress, "since_ms": at, "allow_any_client_ip": c.cfg.route_of(&w.id).allow_any_client_ip})) } else { None },
                    "route": w.route,
                    "route_ok": routes.get(&w.route).is_some_and(|r| r.ok) && c.preflight_ok.load(Ordering::SeqCst),
                    "probes": Kind::ALL.iter().filter(|k| k.alert().is_some()).filter_map(|k| rt.guard.counts.get(k).map(|n| format!("{} {n}", k.name()))).collect::<Vec<_>>(),
                    "connected": rt.connected,
                    "connected_secs": rt.since.map(|t| t.elapsed().as_secs()),
                    "crash_loop": rt.crash_loop,
                    "sneak": rt.sneak,
                    "crouching": rt.connected && rt.crouching,
                    "balance": rt.balance.as_ref().map(|(v, _)| *v),
                    "balance_text": rt.balance.as_ref().map(|(_, t)| t.as_str()),
                    "next_sell_state": next_sell_state,
                    "next_sell_ms": next_sell_ms,
                    "sight": if !rt.connected { "off" } else if rt.data_age.is_none() { "stale" } else { "watching" },
                    "data_age_ms": rt.data_age.map(|a| a.as_millis() as u64),
                    "players": players,
                    "farms": c.cfg.farms_of(&w.id).map(|f| f.id.as_str()).collect::<Vec<_>>(),
                    "task": rt.task.as_ref().map(|t| json!({"id": t.id, "round": t.round, "command": t.command, "running_secs": t.since.elapsed().as_secs(), "player_alerts": t.player_alerts})),
                    "last_command": rt.last_command.as_ref().map(|(text, at)| json!({"text": text, "ago_secs": at.elapsed().as_secs()})),
                }))
            })
            .collect();
        let mut dyn_specs: Vec<&crate::multi_ops::DynBotSpec> = dyn_bots.values().collect();
        dyn_specs.sort_by(|a, b| a.bot_id.cmp(&b.bot_id));
        for spec in dyn_specs {
            let Some(rt) = ws.get(&spec.bot_id) else { continue };
            let players: Vec<Value> = tracker
                .view(&spec.bot_id)
                .iter()
                .map(|v| json!({"name": v.name.as_deref().unwrap_or(&v.uuid), "distance": v.d3, "across": v.dh, "height": height(v.dy), "closing": v.closing, "level": v.level.name()}))
                .collect();
            let route_ok = match spec.route_id.as_deref() {
                Some(rid) => routes.get(rid).is_some_and(|r| r.ok) && c.preflight_ok.load(Ordering::SeqCst),
                None => spec.pin_mode != "strict_pin",
            };
            out.push(json!({
                "id": spec.bot_id,
                "source": "multi",
                "player": rt.player,
                "signed_in": rt.account.is_some(),
                "mode": rt.mode.label(),
                "takeover": Value::Null,
                "route": spec.route_id.as_deref().unwrap_or("direct"),
                "route_ok": route_ok,
                "probes": Kind::ALL.iter().filter(|k| k.alert().is_some()).filter_map(|k| rt.guard.counts.get(k).map(|n| format!("{} {n}", k.name()))).collect::<Vec<_>>(),
                "connected": rt.connected,
                "connected_secs": rt.since.map(|t| t.elapsed().as_secs()),
                "crash_loop": rt.crash_loop,
                "sneak": rt.sneak,
                "crouching": rt.connected && rt.crouching,
                "balance": rt.balance.as_ref().map(|(v, _)| *v),
                "balance_text": rt.balance.as_ref().map(|(_, t)| t.as_str()),
                "next_sell_state": Value::Null,
                "next_sell_ms": Value::Null,
                "sight": if !rt.connected { "off" } else if rt.data_age.is_none() { "stale" } else { "watching" },
                "data_age_ms": rt.data_age.map(|a| a.as_millis() as u64),
                "players": players,
                "farms": Vec::<String>::new(),
                "task": rt.task.as_ref().map(|t| json!({"id": t.id, "round": t.round, "command": t.command, "running_secs": t.since.elapsed().as_secs(), "player_alerts": t.player_alerts})),
                "last_command": rt.last_command.as_ref().map(|(text, at)| json!({"text": text, "ago_secs": at.elapsed().as_secs()})),
            }));
        }
        out
    };
    let farms: Vec<Value> = farm_snaps
        .iter()
        .map(|s| {
            let f = s.farm;
            let row = &s.row;
            json!({
                "id": f.id,
                "worker": f.worker,
                "state": row.state,
                "last_sold_ms_ago": row.last_confirmed_at.map(|t| now - t),
                "due_in_ms": row.next_due_at - now,
                "approved": s.approved,
                "retries": row.retries,
                "reason": row.reason,
            })
        })
        .collect();
    let routes: Vec<Value> = {
        let all = all_routes();
        let rts = c.routes.lock().unwrap().clone();
        all.into_iter()
            .map(|(r, managed, label, updated_at)| {
                let rt = rts.get(&r.id);
                let state = match rt {
                    None => "unchecked",
                    Some(x) if !x.checked => "unchecked",
                    Some(x) if x.ok => "ok",
                    Some(_) => "FAILED",
                };
                json!({
                    "id": r.id,
                    "label": label,
                    "managed": managed,
                    "via": r.redacted_proxy(),
                    "state": state,
                    "problem": rt.map(|x| x.problem.as_str()).unwrap_or(""),
                    "egress": rt.map(|x| x.egress.as_str()).unwrap_or(""),
                    "pinned": r.pinned_label(c.db.pinned_egress(&r.id).as_deref()),
                    "updated_at": updated_at,
                })
            })
            .collect()
    };
    let incidents: Vec<Value> =
        c.db.open_incidents().iter().map(|(key, level, at, detail)| json!({"key": key, "level": level, "age_ms": now - at, "detail": detail})).collect();
    let events: Vec<Value> =
        c.db.recent_events(60).iter().map(|(at, w, kind, body)| json!({"at_ms": at, "worker": w, "type": kind, "text": describe(kind, body)})).collect();
    let tasks: Vec<Value> = crate::automation_ops::all_tasks()
        .iter()
        .map(|(t, managed)| {
            let until: Vec<String> = t.until_entities.iter().map(|k| k.to_str().trim_start_matches("minecraft:").to_string()).chain(t.until_chat.iter().map(|s| format!("chat \"{s}\""))).collect();
            json!({"id": t.id, "managed": managed, "commands": t.commands, "until": until})
        })
        .collect();
    json!({"summary": summary, "gateway": gateway_status(), "workers": workers, "farms": farms, "routes": routes, "incidents": incidents, "events": events, "tasks": tasks})
}

fn status() -> String {
    let c = ctx();
    let now = now_ms();
    let farm_snaps = load_farm_snaps(c);
    let rss = rss_mb();
    let m = c.metrics.lock().unwrap();
    let family = resolved_socket().map(|s| format!(" ({})", ip_family(s))).unwrap_or_default();
    let ws = c.workers.lock().unwrap();
    let total_str = total_balance(&ws).map_or_else(String::new, |v| format!(" | total {}", format_money(v)));
    let mut out = format!(
        "server {}{family} | up {} | {} open incidents | {:.0} packets/s | loop lag {:.1} ms avg, {:.0} ms max | {rss:.0} MB{total_str}\n",
        server(),
        span(c.started.elapsed().as_millis() as i64),
        c.db.open_incidents().len(),
        m.packets_per_sec,
        m.lag_avg_ms,
        m.lag_max_ms
    );
    drop(m);
    let routes = c.routes.lock().unwrap();
    let tracker = c.tracker.lock().unwrap();
    for w in &c.cfg.workers {
        let rt = &ws[&w.id];
        let link = match (rt.connected, rt.since) {
            (true, Some(t)) => format!("connected {}", span(t.elapsed().as_millis() as i64)),
            _ if rt.crash_loop => "CRASH LOOP, reconnecting stopped".into(),
            _ if rt.account.is_none() => "offline: NEEDS SIGN-IN".into(),
            _ if !c.preflight_ok.load(Ordering::SeqCst) => "offline: PREFLIGHT FAILED".into(),
            _ if !c.resolved.load(Ordering::SeqCst) => "offline: SERVER NOT FOUND".into(),
            _ if !routes[&w.route].ok => "offline: ROUTE FAILED".into(),
            _ => "disconnected".into(),
        };
        // Three different answers: nothing seen, cannot tell, and not looking.
        let sight = match (rt.connected, rt.data_age) {
            (false, _) => "NOT WATCHING".to_string(),
            (true, None) => "ENTITY DATA STALE".to_string(),
            (true, Some(age)) => {
                let seen = tracker.view(&w.id);
                if seen.is_empty() {
                    format!("NO PLAYERS OBSERVED (data {} ms old)", age.as_millis())
                } else {
                    seen.iter()
                        .map(|v| {
                            let closing = v.closing.map_or("unknown".into(), |x| format!("{x:+.1}/s"));
                            format!("{} {:.1} blocks ({:.1} across, {}), closing {closing}, {}", v.name.as_deref().unwrap_or(&v.uuid), v.d3, v.dh, height(v.dy), v.level.name())
                        })
                        .collect::<Vec<_>>()
                        .join("; ")
                }
            }
        };
        let sneak_tag = match (rt.sneak, rt.connected, rt.crouching) {
            (false, _, _) => "",
            (true, false, _) => " [sneak]",
            (true, true, true) => " [sneaking]",
            (true, true, false) => " [sneak paused]",
        };
        let bal_tag = rt.balance.as_ref().map_or_else(String::new, |(_, t)| format!(" | bal {t}"));
        let sell_tag = match worker_next_sell(&farm_snaps, &w.id, now) {
            NextSell::None => String::new(),
            NextSell::Due(ms) if ms <= 0 => " | sell due now".into(),
            NextSell::Due(ms) => format!(" | sell in {}", span(ms)),
            NextSell::Unapproved => " | sell not approved".into(),
            NextSell::NeedsOperator => " | sell needs operator".into(),
        };
        let takeover_tag = if rt.mode == Mode::Manual { takeover_label(&w.id).map(|t| format!(" | manual from {t}")).unwrap_or_default() } else { String::new() };
        let task_tag = rt.task.as_ref().map_or_else(String::new, |t| {
            let alerts = if t.player_alerts { "" } else { ", player alerts held" };
            format!("TASK {} round {} /{} ({}{alerts}) | ", t.id, t.round, t.command, span(t.since.elapsed().as_millis() as i64))
        });
        out += &format!("{:<12} {:<15} {:<10} {link:<22} {task_tag}{sight}{sneak_tag}{bal_tag}{sell_tag}{takeover_tag}\n", w.id, rt.mode.label(), w.route);
    }
    out
}

fn farms() -> String {
    let c = ctx();
    let now = now_ms();
    c.cfg
        .farms
        .iter()
        .map(|f| {
            let row = c.db.farm(&f.id);
            let last = row.last_confirmed_at.map_or("never".into(), |t| format!("{} ago", span(now - t)));
            let due = if row.next_due_at <= now { "now".into() } else { format!("in {}", span(row.next_due_at - now)) };
            let approved = (0..c.cfg.steps(f).len()).all(|i| c.db.fingerprint(&f.id, i).is_some());
            let mut line = format!("{:<20} {:<12} {:<22} last sold {last}, due {due}", f.id, f.worker, row.state);
            if !approved {
                line += " | menus NOT APPROVED";
            }
            if let Some(r) = row.reason {
                line += &format!(" | {} failures, last: {r}", row.retries);
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn routes() -> String {
    let c = ctx();
    let rts = c.routes.lock().unwrap().clone();
    c.cfg
        .routes
        .iter()
        .map(|r| {
            let rt = rts.get(&r.id);
            let state = match rt.map(|x| (x.checked, x.ok)) {
                None | Some((false, _)) => "unchecked",
                Some((true, true)) => "ok",
                Some((true, false)) => "FAILED",
            };
            let pinned = r.pinned_label(c.db.pinned_egress(&r.id).as_deref()).unwrap_or_else(|| "-".into());
            let seen = rt.map(|x| x.egress.as_str()).filter(|s| !s.is_empty()).unwrap_or("-");
            let why = rt
                .map(|x| x.problem.as_str())
                .filter(|s| !s.is_empty())
                .map(|p| format!(" | {p}"))
                .unwrap_or_default();
            format!("{:<12} {state:<9} via {:<28} egress {seen} (pinned {pinned}){why}", r.id, r.redacted_proxy())
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Move the whole fleet to another server: everyone leaves the old one first, the
/// address is saved to the config, and then they join the new one.
async fn set_server(address: &str) -> Result<String> {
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
fn leave(restart: bool) {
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

fn top() -> String {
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

async fn wait_until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + limit;
    while !done() {
        if Instant::now() > end {
            return false;
        }
        sleep(Duration::from_millis(50)).await;
    }
    true
}

async fn takeover(w: &str) -> Result<String> {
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

fn launch(w: &str) -> Result<String> {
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

fn process_running(marker: &str) -> bool {
    let me = std::process::id().to_string();
    std::fs::read_dir("/proc").into_iter().flatten().flatten().any(|e| {
        let pid = e.file_name();
        pid.to_str().is_some_and(|p| p != me && p.bytes().all(|b| b.is_ascii_digit()))
            && std::fs::read(e.path().join("cmdline")).is_ok_and(|raw| String::from_utf8_lossy(&raw).replace('\0', " ").contains(marker))
    })
}

async fn release(w: &str, force: bool) -> Result<String> {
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
    c.db.takeover_end(w, force);
    c.db.log(Some(w), None, &Msg::Release { forced: force });
    Ok(format!("{w} handed back to its worker{}", if mode == Mode::Paused { " (still paused, as it was: tazzyronth resume)" } else { "" }))
}

fn set_sneak(w: &str, mode: Option<&str>) -> Result<String> {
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
async fn record(farm: &Farm, learn: bool, reset: bool) -> Result<String> {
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

fn locate_worker(w: &str) -> Result<String> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compass_names_directions_the_minecraft_way() {
        assert_eq!(compass(0.0, -10.0), "north");
        assert_eq!(compass(10.0, 0.0), "east");
        assert_eq!(compass(0.0, 10.0), "south");
        assert_eq!(compass(-10.0, 0.0), "west");
        assert_eq!(compass(7.0, -7.0), "north-east");
        assert_eq!(compass(-7.0, 7.0), "south-west");
        assert_eq!(compass(10.0, 3.0), "east");
        assert_eq!(direction(0.2, 1.0, -0.3), "above");
        assert_eq!(direction(0.0, -3.0, 0.0), "below");
        assert_eq!(direction(0.1, 0.0, 0.1), "here");
        assert_eq!(direction(0.0, 1.0, -5.0), "north");
    }

    #[test]
    fn random_rounds_cover_every_command_and_never_repeat_one() {
        let (mut last, mut seen) = (None, vec![0; 6]);
        for _ in 0..200 {
            let d = deal(6, last);
            let mut sorted = d.clone();
            sorted.sort();
            assert_eq!(sorted, (0..6).collect::<Vec<_>>());
            assert_ne!(Some(d[0]), last);
            for w in d.windows(2) {
                assert_ne!(w[0], w[1]);
            }
            seen[d[0]] += 1;
            last = d.last().copied();
        }
        // every command gets to go first now and then: the order really is random
        assert!(seen.iter().all(|&n| n > 0), "{seen:?}");
        assert_eq!(deal(1, Some(0)), vec![0]);
    }

    #[test]
    fn a_routed_players_game_must_leave_through_its_route() {
        let cfg = Config::parse(
            r#"
            server = "s"
            [[route]]
            id = "relay"
            proxy = "socks5://10.0.0.1:1080"
            check_cmd = ["true"]
            expect = "1.1.1.1"
            [[route]]
            id = "host"
            check_cmd = ["true"]
            expect = "2.2.2.2"
            [[route]]
            id = "flexible-host"
            check_cmd = ["true"]
            expect = "3.3.3.3"
            allow_any_client_ip = true
            [[worker]]
            id = "AltOne"
            account = "offline:AltOne"
            route = "relay"
            [[client]]
            player = "MainPlayer"
            route = "host"
            [[client]]
            player = "Flexible"
            route = "flexible-host"
            "#,
        )
        .unwrap();
        let game = |player: &str, host_net: bool| crate::usage::GameClient { pid: 1, player: player.into(), host_net, rss_mb: 0.0, cpu_pct: 0.0 };
        let fine = |_: &str| None;
        assert!(outside_route(&cfg, &game("altone", true), fine).unwrap().contains("without `tazzyronth play`"));
        assert_eq!(outside_route(&cfg, &game("AltOne", false), fine), None, "in a namespace of its own");
        assert_eq!(outside_route(&cfg, &game("MainPlayer", true), fine), None, "a host route runs on this machine's network");
        let moved = |id: &str| matches!(id, "host" | "flexible-host").then(|| "its egress is not the pinned one".to_string());
        assert!(outside_route(&cfg, &game("MainPlayer", true), moved).unwrap().contains("fails its check"));
        assert_eq!(outside_route(&cfg, &game("Flexible", true), moved), None);
        assert_eq!(outside_route(&cfg, &game("Someone", true), moved), None, "a player without a route");
    }

    #[test]
    fn toggle_sneak_policy_uncrouches_for_interaction_and_screens() {
        assert!(should_crouch(true, true, false, false));
        assert!(!should_crouch(false, true, false, false), "must not crouch before connected");
        assert!(!should_crouch(true, false, false, false), "sneak disabled");
        assert!(!should_crouch(true, true, true, false), "must uncrouch while interacting with spawner");
        assert!(!should_crouch(true, true, false, true), "must uncrouch while a container screen is open");
        assert!(!should_crouch(true, true, true, true));
    }

    #[test]
    fn sidebar_balance_and_money_formatting() {
        assert_eq!(parse_balance("$ 463K"), Some((463_000.0, "$463K".into())));
        assert_eq!(parse_balance("$ 0"), Some((0.0, "$0".into())));
        assert_eq!(parse_balance("~$ 607k"), Some((607_000.0, "$607K".into())));
        assert_eq!(parse_balance("Balance: $1.25M"), Some((1_250_000.0, "$1.25M".into())));
        assert_eq!(parse_balance("★ 109 "), None);
        assert_eq!(parse_balance("$ not-a-number"), None);

        let mut sb = HashMap::new();
        sb.insert("sidebar_line_1".into(), "★ 109 ".into());
        sb.insert("sidebar_line_0".into(), "$ 463K".into());
        assert_eq!(sidebar_balance(&sb), Some((463_000.0, "$463K".into())));

        assert_eq!(format_money(0.0), "$0");
        assert_eq!(format_money(500.0), "$500");
        assert_eq!(format_money(463_000.0), "$463K");
        assert_eq!(format_money(1_070_000.0), "$1.07M");
        assert_eq!(format_money(2_500_000_000.0), "$2.5B");
    }

    #[test]
    fn duration_parsing_for_delayed_collect() {
        assert_eq!(parse_duration_ms("30s").unwrap(), 30_000);
        assert_eq!(parse_duration_ms("5m").unwrap(), 300_000);
        assert_eq!(parse_duration_ms("1h30m").unwrap(), 5_400_000);
        assert_eq!(parse_duration_ms("1d2h3m4s").unwrap(), 93_784_000);
        for bad in ["", "0s", "5", "5x", "-5m", "31d", "abc"] {
            assert!(parse_duration_ms(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn stale_proxy_session_retries_but_real_takeover_steps_aside() {
        let patterns = crate::config::Takeover::default().in_use_messages;
        let t0 = Instant::now();
        let proxy_cache = "You are already online\nYou are connected to proxy: 98741ad647a7\nConnect reason: proxy request-join-cache login";

        // Login refused 8s after our own connected session dropped: retry with backoff.
        assert_eq!(
            classify_disconnect(Mode::Active, false, proxy_cache, &patterns, Some(t0), t0 + Duration::from_secs(8), 90.0),
            DisconnectAction::RetryStaleSession(Duration::from_secs(8))
        );
        // Once the grace period expires, a persistent refusal steps aside into MANUAL_RESERVED.
        assert_eq!(
            classify_disconnect(Mode::Active, false, proxy_cache, &patterns, Some(t0), t0 + Duration::from_secs(90), 90.0),
            DisconnectAction::StepAside
        );
        // Kicked while actively connected ("another location"): step aside immediately, never retry.
        assert_eq!(
            classify_disconnect(Mode::Active, true, "You logged in from another location", &patterns, Some(t0), t0 + Duration::from_secs(2), 90.0),
            DisconnectAction::StepAside
        );
        // Login refused with no prior drop (e.g. human was already playing before daemon started): step aside.
        assert_eq!(
            classify_disconnect(Mode::Active, false, proxy_cache, &patterns, None, t0, 90.0),
            DisconnectAction::StepAside
        );
        // Grace period disabled (0.0): step aside immediately.
        assert_eq!(
            classify_disconnect(Mode::Active, false, proxy_cache, &patterns, Some(t0), t0 + Duration::from_secs(8), 0.0),
            DisconnectAction::StepAside
        );
        // Ordinary disconnect is never treated as in-use.
        assert_eq!(
            classify_disconnect(Mode::Active, true, "connection closed", &patterns, None, t0, 90.0),
            DisconnectAction::Normal
        );
        // Non-active worker does not step aside.
        assert_eq!(
            classify_disconnect(Mode::Paused, false, proxy_cache, &patterns, None, t0, 90.0),
            DisconnectAction::Normal
        );
    }

    #[test]
    fn route_expect_fallback_pins_primary_and_backup_strictly() {
        let cfg = Config::parse(
            r#"
            server = "s"
            require_ipv6 = true
            [[route]]
            id = "route-host"
            expect = "198.51.100.54 2001:db8:29:b4::e02a"
            expect_fallback = "198.51.100.54"
            check_cmd = ["true"]
            [[worker]]
            id = "MainPlayer"
            account = "offline:MainPlayer"
            route = "route-host"
            "#,
        )
        .unwrap();
        let r = &cfg.routes[0];
        assert!(r.matches_pinned("198.51.100.54 2001:db8:29:b4::e02a", None));
        assert!(!r.is_fallback("198.51.100.54 2001:db8:29:b4::e02a"));
        assert!(r.matches_pinned("198.51.100.54", None));
        assert!(r.is_fallback("198.51.100.54"));
        assert!(!r.matches_pinned("203.0.113.133", None), "must reject other relays");
        assert!(!r.matches_pinned("198.51.100.54 2001:db8:29:b4::9999", None), "must reject wrong IPv6");
        assert_eq!(r.pinned_label(None).as_deref(), Some("198.51.100.54 2001:db8:29:b4::e02a | fallback 198.51.100.54"));

        // expect_fallback without primary expect is rejected.
        let bad = r#"
            server = "s"
            [[route]]
            id = "r1"
            expect_fallback = "198.51.100.54"
            check_cmd = ["true"]
        "#;
        assert!(Config::parse(bad).is_err());
    }

    #[test]
    fn route_rt_invalidation_resets_fields_and_monotonic_gen_prevents_aba() {
        let mut rt = RouteRt::new_unchecked();
        let g1 = rt.invalidate_gen;
        assert!(g1 > 0);
        rt.ok = true;
        rt.checked = true;
        rt.checked_at = Some(Instant::now());
        rt.egress = "203.0.113.42".into();
        rt.proxy = Some("127.0.0.1:1080".parse().unwrap());
        rt.problem = "old".into();
        rt.verified_owner = Some("uuid:0123456789abcdef0123456789abcdef".into());
        rt.verified_proxy_hash = proxy_url_hash(Some("socks5://userA:passA@127.0.0.1:1080"));

        rt.reset_invalidated();
        assert!(!rt.ok);
        assert!(!rt.checked);
        assert!(rt.checked_at.is_none());
        assert!(rt.egress.is_empty());
        assert!(rt.proxy.is_none());
        assert!(rt.problem.is_empty());
        assert!(rt.verified_owner.is_none());
        assert!(rt.verified_proxy_hash.is_none());
        assert!(rt.invalidate_gen > g1, "invalidation must advance global monotonic generation");

        // Simulating route_delete + route_upsert must never wrap back to an earlier generation (no ABA).
        let g2 = rt.invalidate_gen;
        let recreated = RouteRt::new_unchecked();
        assert!(recreated.invalidate_gen > g2);

        // Proxy hash binds credentials and host:port tightly and separates host routes (None).
        let h_none = proxy_url_hash(None);
        let h_a = proxy_url_hash(Some("socks5://userA:passA@127.0.0.1:1080"));
        let h_b = proxy_url_hash(Some("socks5://userB:passA@127.0.0.1:1080"));
        let h_c = proxy_url_hash(Some("socks5://userA:passA@127.0.0.1:1081"));
        assert!(h_none.is_none());
        assert_ne!(h_a, h_none);
        assert_ne!(h_a, h_b);
        assert_ne!(h_a, h_c);
        assert_eq!(h_a, proxy_url_hash(Some("socks5://userA:passA@127.0.0.1:1080")));
    }
}
