//! Phase 8 In-World POV / Pilot Mode backend.
//!
//! Processes low-latency pilot input frames and discrete C2S policy-checked actions against a
//! single live Azalea 26.3 bot while keeping Azalea's `PhysicsSystems`, `BlockStatePredictionHandler`,
//! `EntityIdIndex`, and `PolicyRuntime` authoritative.
//!
//! Lock ordering invariant: `ctx().pilot_rt` is strictly a **leaf lock** — never acquire
//! `dyn_bots`, `workers`, `routes`, `active_account`, `policy_rt`, `macro_rt`, or `bot.ecs`
//! while holding `pilot_rt`.

use std::{
    collections::{HashMap, VecDeque},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use anyhow::{Result, bail, ensure};
use azalea::{
    BlockPos, Client, ClientMovementState, Identifier, Vec3, WalkDirection,
    client_inventory::{ContainerClickEvent, LastSentSelectedHotbarSlot},
    core::{
        delta::LpVec3,
        direction::Direction,
        entity_id::MinecraftEntityId,
        game_type::GameMode,
    },
    ecs as bevy_ecs,
    ecs::prelude::{Commands, Component, Entity, Or, Query, Res, With},
    entity::{
        ActiveEffects, Attributes, Crouching, EntityKindComponent, EntityUuid, HasClientLoaded,
        Jumping, LastSentPosition, LoadedBy, LookDirection, OnClimbable, Physics,
        PlayerAbilities, Pose, Position,
        attributes::sprinting_modifier,
        dimensions::calculate_dimensions,
        indexing::{EntityIdIndex, EntityUuidIndex},
        inventory::Inventory,
        metadata::{FallFlying, Health, Sprinting},
    },
    interact::{BlockStatePredictionHandler, SwingArmEvent},
    local_player::Hunger,
    packet::game::SendGamePacketEvent,
    physics::collision::{
        MoveCtx, MoverType,
        entity_collisions::{AabbQuery, CollidableEntityQuery},
        move_colliding,
    },
    protocol::{
        common::movements::MoveFlags,
        packets::game::{
            ClientboundOpenBook, ClientboundOpenSignEditor, ServerboundAttack, ServerboundEditBook,
            ServerboundInteract, ServerboundMovePlayerPos, ServerboundMovePlayerPosRot,
            ServerboundMovePlayerRot, ServerboundPlayerAbilities, ServerboundPlayerAction,
            ServerboundPlayerCommand, ServerboundSetCarriedItem, ServerboundSignUpdate,
            ServerboundUseItem, ServerboundUseItemOn,
            s_interact::InteractionHand,
            s_player_action::Action as PlayerAction,
            s_player_command::Action as PlayerCommandAction,
            s_use_item_on::BlockHit,
        },
    },
    registry::{
        builtin::{BlockKind, EntityKind, ItemKind, MobEffect},
        item::{
            ItemStack,
            components::{
                Damage, Enchantments, EquipmentSlot, MaxDamage, WritableBookContent,
                WrittenBookContent,
            },
        },
    },
    world::{WorldName, Worlds},
};
use azalea_inventory::operations::{ClickOperation, PickupClick, SwapClick};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::{
    accounts::now_ms,
    fleet::{State, bot_is_spawned_and_alive, ctx, try_with_worker},
    gui_ops,
    ipc::emit_if_ready,
    policy_ops,
};

const DEADMAN_TTL: Duration = Duration::from_millis(1500);
const DEADMAN_AUTO_STOP_TTL: Duration = Duration::from_secs(10);
const SYNC_INTERVAL: Duration = Duration::from_millis(50); // 20 Hz
const MAX_CHAT_HISTORY: usize = 100;
const MAX_CHAT_WORKERS: usize = 512;
const MAX_CLIP_HORIZ: f64 = 32.0;
const MAX_CLIP_VERT: f64 = 200.0;
const MAX_CLIP_SEGMENTS: usize = 20;

static NEXT_PILOT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

/// ECS component attached right before `send_position` and unconditionally removed/restored
/// right after `send_position` (immune to concurrent `pilot_stop`/`pilot_start` races, `H7`).
#[derive(Component, Clone, Debug)]
pub struct PilotSpoofRestore {
    pub real_y: Option<f64>,
    pub real_on_ground: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PilotModuleParams {
    // Flight
    pub flight_enabled: bool,
    pub flight_mode: String,
    pub flight_speed: f64,
    pub flight_vertical_speed_match: bool,
    pub flight_no_sneak: bool,
    pub flight_anti_break_elytra: bool,
    pub flight_anti_hunger: bool,
    pub flight_anti_kick_mode: String,
    pub flight_delay: i32,
    pub flight_off_time: i32,
    // Sneak
    pub sneak_enabled: bool,
    pub sneak_mode: String,
    // Sprint
    pub sprint_enabled: bool,
    pub sprint_ignore_blindness: bool,
    pub sprint_ignore_collision: bool,
    // Speed
    pub speed_enabled: bool,
    pub speed_mode: String,
    pub speed_vanilla: f64,
    pub speed_strafe: f64,
    pub speed_limit: bool,
    pub speed_in_liquids: bool,
    pub speed_when_sneaking: bool,
    pub speed_only_on_ground: bool,
    // NoFall
    pub no_fall_enabled: bool,
    pub no_fall_mode: String,
    pub no_fall_placed_item: String,
    pub no_fall_air_place_mode: String,
    pub no_fall_anchor: bool,
    pub no_fall_anti_bounce: bool,
    pub no_fall_pause_on_mace: bool,
    pub no_fall_client_rotate: bool,
}

impl Default for PilotModuleParams {
    fn default() -> Self {
        Self {
            flight_enabled: false,
            flight_mode: "Abilities".into(),
            flight_speed: 0.1,
            flight_vertical_speed_match: false,
            flight_no_sneak: false,
            flight_anti_break_elytra: true,
            flight_anti_hunger: false,
            flight_anti_kick_mode: "Packet".into(),
            flight_delay: 20,
            flight_off_time: 1,
            sneak_enabled: false,
            sneak_mode: "Vanilla".into(),
            sprint_enabled: false,
            sprint_ignore_blindness: false,
            sprint_ignore_collision: false,
            speed_enabled: false,
            speed_mode: "Vanilla".into(),
            speed_vanilla: 5.6,
            speed_strafe: 1.6,
            speed_limit: false,
            speed_in_liquids: false,
            speed_when_sneaking: false,
            speed_only_on_ground: false,
            no_fall_enabled: false,
            no_fall_mode: "Packet".into(),
            no_fall_placed_item: "Bucket".into(),
            no_fall_air_place_mode: "BeforeDeath".into(),
            no_fall_anchor: true,
            no_fall_anti_bounce: true,
            no_fall_pause_on_mace: true,
            no_fall_client_rotate: false,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PilotInputFrame {
    pub forward: bool,
    pub backward: bool,
    pub left: bool,
    pub right: bool,
    pub jump: bool,
    pub sneak: bool,
    pub sprint: bool,
    pub yaw: f32,
    pub pitch: f32,
    pub has_look: bool,
    pub mods: PilotModuleParams,
}

#[derive(Debug, Clone)]
pub struct ChatRecord {
    pub ts_ms: i64,
    pub line: String,
    pub system: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct SavedFlightAbilities {
    pub can_fly: bool,
    pub flying_speed: f32,
}

#[derive(Debug, Clone)]
pub struct PilotSession {
    pub session_id: u64,
    pub worker: String,
    pub started_at_ms: i64,
    pub last_input_at: Instant,
    pub input: PilotInputFrame,
    pub macro_locked: bool,
    // Flight runtime (separate Normal & Packet anti-kick counters, C6)
    pub abilities_flying_sent: bool,
    pub saved_abilities: Option<SavedFlightAbilities>,
    pub normal_antikick_delay_ticks: i32,
    pub antikick_off_ticks: i32,
    pub packet_antikick_delay_ticks: i32,
    pub antikick_prev_y: Option<f64>,
    pub vulcan_target_y: Option<f64>,
    pub vulcan_jump_cd: i32,
    pub vulcan_elytra_cd: i32,
    pub vulcan_last_inv_rev: Option<u64>,
    // Strafe speed runtime
    pub strafe_stage: u8,
    pub strafe_speed: f64,
    pub strafe_last_dist: f64,
    // NoFall runtime
    pub fall_distance: f64,
    pub prev_pos: Option<Vec3>,
    pub nofall_clutch_cd: i32,
    pub nofall_restore_slot: Option<u8>,
    pub nofall_restore_ticks: i32,
    // Telemetry throttle
    pub last_sync_emit: Instant,
    pub last_sent_inv_rev: u64,
    pub last_macro_locked_emitted: bool,
}

impl PilotSession {
    fn new(worker: String, inv_rev: u64) -> Self {
        let now = Instant::now();
        Self {
            session_id: NEXT_PILOT_SESSION_ID.fetch_add(1, Ordering::Relaxed),
            worker,
            started_at_ms: now_ms(),
            last_input_at: now,
            input: PilotInputFrame::default(),
            macro_locked: false,
            abilities_flying_sent: false,
            saved_abilities: None,
            normal_antikick_delay_ticks: 20,
            antikick_off_ticks: 0,
            packet_antikick_delay_ticks: 20,
            antikick_prev_y: None,
            vulcan_target_y: None,
            vulcan_jump_cd: 0,
            vulcan_elytra_cd: 0,
            vulcan_last_inv_rev: None,
            strafe_stage: 0,
            strafe_speed: 0.2873,
            strafe_last_dist: 0.0,
            fall_distance: 0.0,
            prev_pos: None,
            nofall_clutch_cd: 0,
            nofall_restore_slot: None,
            nofall_restore_ticks: 0,
            last_sync_emit: now.checked_sub(SYNC_INTERVAL).unwrap_or(now),
            last_sent_inv_rev: inv_rev,
            last_macro_locked_emitted: false,
        }
    }
}

#[derive(Default)]
pub struct PilotRuntime {
    pub active: Option<PilotSession>,
    pub inv_rev: HashMap<String, u64>,
    pub chat_history: HashMap<String, VecDeque<ChatRecord>>,
}

// ---- Pure Helper Functions (Unit-Tested) ----

pub fn walk_direction_from_keys(forward: bool, backward: bool, left: bool, right: bool) -> WalkDirection {
    let f = forward && !backward;
    let b = backward && !forward;
    let l = left && !right;
    let r = right && !left;
    match (f, b, l, r) {
        (true, false, false, false) => WalkDirection::Forward,
        (false, true, false, false) => WalkDirection::Backward,
        (false, false, true, false) => WalkDirection::Left,
        (false, false, false, true) => WalkDirection::Right,
        (true, false, true, false) => WalkDirection::ForwardLeft,
        (true, false, false, true) => WalkDirection::ForwardRight,
        (false, true, true, false) => WalkDirection::BackwardLeft,
        (false, true, false, true) => WalkDirection::BackwardRight,
        _ => WalkDirection::None,
    }
}

pub fn horiz_unit_from_keys(yaw_deg: f32, forward: bool, backward: bool, left: bool, right: bool) -> (f64, f64) {
    let f: f64 = (if forward { 1.0 } else { 0.0 }) - (if backward { 1.0 } else { 0.0 });
    let s: f64 = (if left { 1.0 } else { 0.0 }) - (if right { 1.0 } else { 0.0 });
    let len = (f * f + s * s).sqrt();
    if len < 1e-6 {
        return (0.0, 0.0);
    }
    let nf = f / len;
    let ns = s / len;
    let rad = (yaw_deg as f64).to_radians();
    let sin_y = rad.sin();
    let cos_y = rad.cos();
    let dx = -sin_y * nf + cos_y * ns;
    let dz = cos_y * nf + sin_y * ns;
    (dx, dz)
}

pub fn elytra_min_remaining_durability(max_damage: i32) -> i32 {
    let pct = ((max_damage as f64) * 0.1).ceil() as i32;
    pct.max(40)
}

pub fn nofall_threshold(mode: &str, air_place_mode: &str, health: f32) -> f64 {
    if mode.eq_ignore_ascii_case("AirPlace") {
        if air_place_mode.eq_ignore_ascii_case("BeforeDeath") {
            (health.max(0.0) as f64).max(2.0)
        } else {
            2.0
        }
    } else {
        3.0
    }
}

pub fn should_spoof_nofall_packet(
    mods: &PilotModuleParams,
    on_ground: bool,
    creative: bool,
    fall_flying: bool,
    holding_mace: bool,
    vy: f64,
) -> bool {
    if !mods.no_fall_enabled || !mods.no_fall_mode.eq_ignore_ascii_case("Packet") {
        return false;
    }
    if on_ground || creative || fall_flying {
        return false;
    }
    if mods.no_fall_pause_on_mace && holding_mace {
        return false;
    }
    mods.flight_enabled || vy <= -0.5
}

pub fn nofall_uses_air_item_packet(kind: ItemKind) -> bool {
    // Only WaterBucket places via ServerboundUseItem; PowderSnowBucket is a SolidBucketItem
    // (BlockItem) that requires ServerboundUseItemOn on a block face (`H8`).
    kind == ItemKind::WaterBucket
}

pub fn parse_direction(s: &str) -> Result<Direction> {
    match s.trim().to_ascii_lowercase().as_str() {
        "down" | "d" => Ok(Direction::Down),
        "up" | "u" => Ok(Direction::Up),
        "north" | "n" => Ok(Direction::North),
        "south" | "s" => Ok(Direction::South),
        "west" | "w" => Ok(Direction::West),
        "east" | "e" => Ok(Direction::East),
        other => bail!("invalid direction {other:?}"),
    }
}

pub fn parse_hand(s: Option<&str>) -> InteractionHand {
    match s.unwrap_or("main").trim().to_ascii_lowercase().as_str() {
        "off" | "off_hand" | "offhand" => InteractionHand::OffHand,
        _ => InteractionHand::MainHand,
    }
}

pub fn sanitize_clip_delta(dx: f64, dy: f64, dz: f64) -> Result<(f64, f64, f64)> {
    ensure!(dx.is_finite() && dy.is_finite() && dz.is_finite(), "clip delta must be finite");
    let horiz = (dx * dx + dz * dz).sqrt();
    ensure!(horiz <= MAX_CLIP_HORIZ + 1e-6, "horizontal clip distance {horiz:.2} exceeds max {MAX_CLIP_HORIZ}");
    ensure!(dy.abs() <= MAX_CLIP_VERT + 1e-6, "vertical clip distance {dy:.2} exceeds max {MAX_CLIP_VERT}");
    Ok((dx, dy, dz))
}

pub fn validate_u64_range(val: u64, min: u64, max: u64, label: &str) -> Result<u64> {
    ensure!((min..=max).contains(&val), "{label} out of range ({min}..={max}): {val}");
    Ok(val)
}

fn item_remaining_durability(stack: &ItemStack) -> Option<(i32, i32)> {
    let max_d = stack.get_component::<MaxDamage>().map(|m| m.amount)?;
    let dmg = stack.get_component::<Damage>().map(|d| d.amount).unwrap_or(0);
    Some(((max_d - dmg).max(0), max_d))
}

fn is_usable_elytra(stack: &ItemStack, anti_break: bool) -> bool {
    if stack.kind() != ItemKind::Elytra {
        return false;
    }
    if let Some((rem, max_d)) = item_remaining_durability(stack) {
        if rem <= 1 {
            return false;
        }
        if anti_break && rem <= elytra_min_remaining_durability(max_d) {
            return false;
        }
    }
    true
}

fn find_best_elytra_player_slot(inv: &Inventory, anti_break: bool) -> Option<usize> {
    let mut best: Option<(usize, i32)> = None;
    for slot_idx in 9usize..=44usize {
        let Some(stack) = inv.inventory_menu.slot(slot_idx) else { continue };
        if !is_usable_elytra(stack, anti_break) {
            continue;
        }
        let rem = item_remaining_durability(stack).map(|(r, _)| r).unwrap_or(i32::MAX);
        if best.is_none_or(|(_, b)| rem > b) {
            best = Some((slot_idx, rem));
        }
    }
    best.map(|(s, _)| s)
}

fn is_block_placeable_item(kind: ItemKind) -> bool {
    let name = format!("{kind:?}");
    !matches!(
        kind,
        ItemKind::Air
            | ItemKind::WaterBucket
            | ItemKind::LavaBucket
            | ItemKind::Bucket
            | ItemKind::MilkBucket
            | ItemKind::Bow
            | ItemKind::Crossbow
            | ItemKind::EnderPearl
            | ItemKind::FishingRod
            | ItemKind::TotemOfUndying
            | ItemKind::Mace
            | ItemKind::Elytra
    ) && !name.ends_with("Sword")
        && !name.ends_with("Pickaxe")
        && !name.ends_with("Axe")
        && !name.ends_with("Shovel")
        && !name.ends_with("Hoe")
        && !name.ends_with("Helmet")
        && !name.ends_with("Chestplate")
        && !name.ends_with("Leggings")
        && !name.ends_with("Boots")
        && !name.ends_with("Potion")
}

fn select_nofall_hotbar_slot(inv: &Inventory, placed_item: &str, air_place: bool, in_nether: bool) -> Option<(u8, bool)> {
    let want_kind = match placed_item.trim() {
        "PowderSnow" => Some(ItemKind::PowderSnowBucket),
        "HayBale" => Some(ItemKind::HayBlock),
        "Cobweb" => Some(ItemKind::Cobweb),
        "SlimeBlock" => Some(ItemKind::SlimeBlock),
        _ => Some(if in_nether { ItemKind::PowderSnowBucket } else { ItemKind::WaterBucket }),
    };
    let mut fallback_block: Option<u8> = None;
    for hotbar in 0u8..9u8 {
        let Some(stack) = inv.inventory_menu.slot(36 + hotbar as usize) else { continue };
        if stack.is_empty() {
            continue;
        }
        let kind = stack.kind();
        let is_air_bucket = nofall_uses_air_item_packet(kind);
        if air_place && is_air_bucket {
            continue;
        }
        if want_kind == Some(kind) {
            return Some((hotbar, is_air_bucket));
        }
        if air_place && fallback_block.is_none() && is_block_placeable_item(kind) {
            fallback_block = Some(hotbar);
        }
    }
    fallback_block.map(|s| (s, false))
}

/// Serializes an `ItemStack` with full pilot metadata (enchantment levels + writable/written book pages, `H1`).
fn pilot_item_stack_json(stack: &ItemStack) -> Value {
    let mut val = gui_ops::item_stack_json(stack);
    if stack.is_empty() {
        return val;
    }
    if let Some(obj) = val.as_object_mut() {
        if let Some(enchs) = stack.get_component::<Enchantments>()
            && !enchs.levels.is_empty()
        {
            let mut map = Map::new();
            for (ench, &lvl) in &enchs.levels {
                if lvl > 0 {
                    map.insert(Identifier::from(ench.clone()).to_string(), json!(lvl));
                }
            }
            if !map.is_empty() {
                obj.insert("enchantments".into(), Value::Object(map));
            }
        }
        if let Some(wb) = stack.get_component::<WritableBookContent>() {
            let pages: Vec<Value> = wb.pages.iter().map(|p| json!(p.raw)).collect();
            obj.insert("book_written".into(), Value::Bool(false));
            obj.insert("book_pages".into(), Value::Array(pages));
        } else if let Some(wb) = stack.get_component::<WrittenBookContent>() {
            let pages: Vec<Value> = wb.pages.iter().map(|p| json!(p.raw.to_string())).collect();
            obj.insert("book_written".into(), Value::Bool(true));
            obj.insert("book_title".into(), json!(wb.title.raw));
            obj.insert("book_author".into(), json!(wb.author));
            obj.insert("book_pages".into(), Value::Array(pages));
        }
    }
    val
}

fn serialize_player_inventory(inv: &Inventory) -> Value {
    // Canonical player slots: 0..8 hotbar (menu 36..44), 9..35 main (menu 9..35),
    // 36..39 armor boots..helmet (menu 8,7,6,5), 40 offhand (menu 45).
    let mut slots = Vec::with_capacity(41);
    for hotbar in 0..9 {
        let s = inv.inventory_menu.slot(36 + hotbar).cloned().unwrap_or(ItemStack::Empty);
        slots.push(pilot_item_stack_json(&s));
    }
    for main in 9..36 {
        let s = inv.inventory_menu.slot(main).cloned().unwrap_or(ItemStack::Empty);
        slots.push(pilot_item_stack_json(&s));
    }
    for armor_menu in [8usize, 7, 6, 5] {
        let s = inv.inventory_menu.slot(armor_menu).cloned().unwrap_or(ItemStack::Empty);
        slots.push(pilot_item_stack_json(&s));
    }
    let offhand = inv.inventory_menu.slot(45).cloned().unwrap_or(ItemStack::Empty);
    slots.push(pilot_item_stack_json(&offhand));
    Value::Array(slots)
}

fn is_worker_owned_by_automation(worker: &str) -> bool {
    let macro_busy = {
        let rt = ctx().macro_rt.lock().unwrap();
        rt.runs.values().any(|run| {
            run.finished_at_ms.is_none()
                && run
                    .bots
                    .get(worker)
                    .is_some_and(|b| matches!(b.status.as_str(), "queued" | "connecting" | "running"))
        })
    };
    if macro_busy {
        return true;
    }
    try_with_worker(worker, |rt| rt.task.is_some() || rt.busy.try_lock().is_err()).unwrap_or(false)
}

fn resolve_worker_name(raw: &str) -> Result<String> {
    let key = raw.trim();
    ensure!(!key.is_empty(), "bot identifier cannot be empty");
    let c = ctx();
    let dyn_bots = c.dyn_bots.lock().unwrap();
    let ws = c.workers.lock().unwrap();
    if ws.contains_key(key) {
        return Ok(key.to_string());
    }
    if let Some((bid, _)) = dyn_bots
        .iter()
        .find(|(_, spec)| spec.account_id == key || spec.username.eq_ignore_ascii_case(key))
    {
        return Ok(bid.clone());
    }
    if let Some((wid, _)) = ws.iter().find(|(_, rt)| rt.player.eq_ignore_ascii_case(key)) {
        return Ok(wid.clone());
    }
    bail!("bot {key:?} not found in active fleet")
}

fn connected_live_bot(worker: &str) -> Result<(Client, String)> {
    let (bot, player) = try_with_worker(worker, |rt| {
        if rt.connected {
            rt.bot.clone().map(|b| (b, rt.player.clone()))
        } else {
            None
        }
    })
    .flatten()
    .ok_or_else(|| anyhow::anyhow!("bot {worker:?} is not connected"))?;
    ensure!(bot_is_spawned_and_alive(&bot), "bot {worker:?} is not spawned or is dead");
    Ok((bot, player))
}

fn restore_abilities_on_ecs(
    ecs: &mut azalea::ecs::world::World,
    entity: Entity,
    clear_flying_packet: bool,
    saved: Option<SavedFlightAbilities>,
) {
    let is_creative = ecs.get::<GameMode>(entity).is_some_and(|g| matches!(g, GameMode::Creative));
    if let Some(mut ab) = ecs.get_mut::<PlayerAbilities>(entity) {
        if clear_flying_packet {
            ab.flying = false;
        }
        if let Some(orig) = saved {
            if !is_creative {
                ab.can_fly = orig.can_fly;
            }
            ab.flying_speed = orig.flying_speed;
        }
    }
    if clear_flying_packet {
        ecs.trigger(SendGamePacketEvent::new(
            entity,
            ServerboundPlayerAbilities { is_flying: false },
        ));
    }
}

fn reset_bot_pilot_state(
    bot: &Client,
    worker: &str,
    clear_abilities_flying: bool,
    saved_abilities: Option<SavedFlightAbilities>,
    pending_hotbar_restore: Option<u8>,
) {
    let mut ecs = bot.ecs.write();
    if let Some(mut mv) = ecs.get_mut::<ClientMovementState>(bot.entity) {
        mv.move_direction = WalkDirection::None;
        mv.trying_to_sprint = false;
        mv.trying_to_crouch = false;
    }
    if let Some(mut j) = ecs.get_mut::<Jumping>(bot.entity) {
        j.0 = false;
    }
    if let Some(mut sp) = ecs.get_mut::<Sprinting>(bot.entity) {
        **sp = false;
    }
    if let Some(mut attrs) = ecs.get_mut::<Attributes>(bot.entity) {
        attrs.movement_speed.remove(&sprinting_modifier().id);
    }
    restore_abilities_on_ecs(&mut ecs, bot.entity, clear_abilities_flying, saved_abilities);
    if let Some(slot) = pending_hotbar_restore
        && slot < 9
        && !policy_ops::is_c2s_blocked_for_bot(worker, "set_carried_item")
        && let Some(mut inv) = ecs.get_mut::<Inventory>(bot.entity)
    {
        inv.selected_hotbar_slot = slot;
        ecs.entity_mut(bot.entity).insert(LastSentSelectedHotbarSlot { slot });
        ecs.trigger(SendGamePacketEvent::new(
            bot.entity,
            ServerboundSetCarriedItem { slot: slot as u16 },
        ));
    }
}

fn set_hotbar_slot_immediate(bot: &Client, slot: u8) -> Result<()> {
    ensure!(slot < 9, "hotbar slot out of range: {slot}");
    let mut ecs = bot.ecs.write();
    let Some(mut inv) = ecs.get_mut::<Inventory>(bot.entity) else {
        bail!("bot inventory unavailable");
    };
    inv.selected_hotbar_slot = slot;
    ecs.entity_mut(bot.entity).insert(LastSentSelectedHotbarSlot { slot });
    ecs.trigger(SendGamePacketEvent::new(
        bot.entity,
        ServerboundSetCarriedItem { slot: slot as u16 },
    ));
    Ok(())
}

fn snapshot_bot_state(
    session_id: u64,
    worker: &str,
    player: &str,
    bot: &Client,
    macro_locked: bool,
    include_inventory: bool,
    inv_rev: u64,
) -> Value {
    let dim = bot.world_name().map(|w| w.0.to_string()).unwrap_or_default();
    let ecs = bot.ecs.read();
    let pos = ecs.get::<Position>(bot.entity).map(|p| [p.x, p.y, p.z]).unwrap_or([0.0, 0.0, 0.0]);
    let (vel, on_ground) = ecs
        .get::<Physics>(bot.entity)
        .map(|p| ([p.velocity.x, p.velocity.y, p.velocity.z], p.on_ground()))
        .unwrap_or(([0.0, 0.0, 0.0], false));
    let (yaw, pitch) = ecs
        .get::<LookDirection>(bot.entity)
        .map(|l| (l.y_rot(), l.x_rot()))
        .unwrap_or((0.0, 0.0));
    let health = ecs.get::<Health>(bot.entity).map(|h| **h).unwrap_or(20.0);
    let food = ecs.get::<Hunger>(bot.entity).map(|h| h.food).unwrap_or(20);
    let uuid = ecs.get::<EntityUuid>(bot.entity).map(|u| (**u).to_string()).unwrap_or_default();
    let entity_id = ecs.get::<MinecraftEntityId>(bot.entity).map(|id| id.0).unwrap_or(-1);
    let flying = ecs.get::<PlayerAbilities>(bot.entity).is_some_and(|a| a.flying);
    let fall_flying = ecs.get::<FallFlying>(bot.entity).is_some_and(|f| **f);
    let (selected_slot, inventory_val) = if let Some(inv) = ecs.get::<Inventory>(bot.entity) {
        (
            inv.selected_hotbar_slot,
            if include_inventory {
                Some(serialize_player_inventory(inv))
            } else {
                None
            },
        )
    } else {
        (0, None)
    };
    let mut obj = json!({
        "session_id": session_id,
        "worker": worker,
        "player": player,
        "uuid": uuid,
        "entity_id": entity_id,
        "dim": dim,
        "pos": pos,
        "vel": vel,
        "yaw": yaw,
        "pitch": pitch,
        "on_ground": on_ground,
        "health": health,
        "food": food,
        "selected_slot": selected_slot,
        "flying": flying,
        "fall_flying": fall_flying,
        "macro_locked": macro_locked,
        "inv_rev": inv_rev,
        "connected": true,
        "alive": health > 0.0,
    });
    if let Some(inv_v) = inventory_val {
        obj["inventory"] = inv_v;
    }
    obj
}

// ---- Hooks Called From fleet.rs ----

pub fn bump_inv_rev(worker: &str) {
    let mut rt = ctx().pilot_rt.lock().unwrap();
    let entry = rt.inv_rev.entry(worker.to_string()).or_insert(0);
    *entry = entry.saturating_add(1);
}

pub fn record_bot_chat(worker: &str, line: &str, system: bool) {
    let mut rt = ctx().pilot_rt.lock().unwrap();
    if !rt.chat_history.contains_key(worker)
        && rt.chat_history.len() >= MAX_CHAT_WORKERS
        && let Some(evict) = rt.chat_history.keys().find(|k| rt.active.as_ref().is_none_or(|a| &a.worker != *k)).cloned()
    {
        rt.chat_history.remove(&evict);
    }
    let buf = rt.chat_history.entry(worker.to_string()).or_default();
    buf.push_back(ChatRecord {
        ts_ms: now_ms(),
        line: line.to_string(),
        system,
    });
    while buf.len() > MAX_CHAT_HISTORY {
        buf.pop_front();
    }
}

pub fn on_open_sign_editor(worker: &str, p: &ClientboundOpenSignEditor) {
    let sid = ctx().pilot_rt.lock().unwrap().active.as_ref().filter(|s| s.worker == worker).map(|s| s.session_id);
    if let Some(session_id) = sid {
        emit_if_ready(
            "pilot_prompt",
            json!({
                "session_id": session_id,
                "worker": worker,
                "kind": "open_sign",
                "x": p.pos.x,
                "y": p.pos.y,
                "z": p.pos.z,
                "front": p.is_front_text,
            }),
        );
    }
}

pub fn on_open_book(worker: &str, p: &ClientboundOpenBook) {
    let sid = ctx().pilot_rt.lock().unwrap().active.as_ref().filter(|s| s.worker == worker).map(|s| s.session_id);
    if let Some(session_id) = sid {
        let hand = match p.hand {
            InteractionHand::MainHand => "main",
            InteractionHand::OffHand => "off",
        };
        emit_if_ready(
            "pilot_prompt",
            json!({
                "session_id": session_id,
                "worker": worker,
                "kind": "open_book",
                "hand": hand,
            }),
        );
    }
}

pub fn on_server_teleport(worker: &str) {
    let mut rt = ctx().pilot_rt.lock().unwrap();
    if let Some(s) = rt.active.as_mut()
        && s.worker == worker
    {
        s.vulcan_target_y = None;
        s.antikick_prev_y = None;
        s.strafe_stage = 0;
        s.strafe_last_dist = 0.0;
        s.fall_distance = 0.0;
        s.prev_pos = None;
    }
}

pub fn on_respawn(worker: &str) -> Option<(bool, Option<SavedFlightAbilities>)> {
    let stopped = {
        let mut rt = ctx().pilot_rt.lock().unwrap();
        if rt.active.as_ref().is_some_and(|s| s.worker == worker) {
            rt.active.take()
        } else {
            None
        }
    };
    if let Some(sess) = stopped {
        emit_if_ready(
            "pilot_stopped",
            json!({"session_id": sess.session_id, "worker": worker, "reason": "Bot changed dimension / respawned"}),
        );
        return Some((sess.abilities_flying_sent, sess.saved_abilities));
    }
    None
}

pub fn on_health_update(worker: &str, health: f32, _food: u32) -> Option<(bool, Option<SavedFlightAbilities>)> {
    if health <= 0.0 {
        let stopped = {
            let mut rt = ctx().pilot_rt.lock().unwrap();
            if rt.active.as_ref().is_some_and(|s| s.worker == worker) {
                rt.active.take()
            } else {
                None
            }
        };
        if let Some(sess) = stopped {
            emit_if_ready("pilot_stopped", json!({"session_id": sess.session_id, "worker": worker, "reason": "Bot died"}));
            return Some((sess.abilities_flying_sent, sess.saved_abilities));
        }
    }
    None
}

/// Applies movement/sprint/modifier reset and (when `cleanup` is `Some`) restores saved flight
/// abilities directly inside `stamp_packets` when a piloted bot dies (`SetHealth <= 0`) or respawns.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_pilot_cleanup_to_entity(
    worker: &str,
    entity: Entity,
    mv: &mut ClientMovementState,
    jumping: Option<&mut Jumping>,
    sprinting: Option<&mut Sprinting>,
    attrs: Option<&mut Attributes>,
    abilities: Option<&mut PlayerAbilities>,
    game_mode: Option<&GameMode>,
    cleanup: Option<(bool, Option<SavedFlightAbilities>)>,
    commands: &mut Commands,
) {
    mv.move_direction = WalkDirection::None;
    mv.trying_to_crouch = false;
    mv.trying_to_sprint = false;
    if let Some(j) = jumping {
        j.0 = false;
    }
    if let Some(sp) = sprinting {
        **sp = false;
    }
    if let Some(a) = attrs {
        a.movement_speed.remove(&sprinting_modifier().id);
    }
    if let Some((abilities_flying_sent, saved_abilities)) = cleanup {
        let is_creative = matches!(game_mode, Some(GameMode::Creative));
        let mut send_stop_fly = abilities_flying_sent;
        if let Some(ab) = abilities {
            if let Some(saved) = saved_abilities {
                if ab.flying {
                    send_stop_fly = true;
                }
                ab.flying = false;
                ab.can_fly = saved.can_fly;
                ab.flying_speed = saved.flying_speed;
            } else if !is_creative {
                if ab.flying {
                    send_stop_fly = true;
                }
                ab.flying = false;
                ab.can_fly = false;
                ab.flying_speed = 0.05;
            }
        }
        if send_stop_fly && !policy_ops::is_c2s_blocked_for_bot(worker, "player_abilities") {
            commands.trigger(SendGamePacketEvent::new(
                entity,
                ServerboundPlayerAbilities { is_flying: false },
            ));
        }
    }
}

pub fn on_worker_died_with_bot(worker: &str, bot: &Client) {
    let stopped = {
        let mut rt = ctx().pilot_rt.lock().unwrap();
        if rt.active.as_ref().is_some_and(|s| s.worker == worker) {
            rt.active.take()
        } else {
            None
        }
    };
    if let Some(sess) = stopped {
        reset_bot_pilot_state(bot, worker, sess.abilities_flying_sent, sess.saved_abilities, None);
        emit_if_ready("pilot_stopped", json!({"session_id": sess.session_id, "worker": worker, "reason": "Bot died"}));
    }
}

pub fn on_worker_disconnected(worker: &str, reason: &str) {
    let stopped = {
        let mut rt = ctx().pilot_rt.lock().unwrap();
        if rt.active.as_ref().is_some_and(|s| s.worker == worker) {
            rt.active.take()
        } else {
            None
        }
    };
    if let Some(sess) = stopped {
        emit_if_ready(
            "pilot_stopped",
            json!({"session_id": sess.session_id, "worker": worker, "reason": format!("Disconnected: {reason}")}),
        );
    }
}

// ---- StampPlugin GameTick Systems ----

/// Runs in `GameTick` after `player_loaded_packet` and `sync_sneak`, before `PhysicsSystems` and `send_player_input_packet`.
#[allow(clippy::type_complexity)]
pub fn pilot_pre_physics_tick(
    mut commands: Commands,
    mut query: Query<
        (
            (
                Entity,
                &State,
                &MinecraftEntityId,
                &Position,
                &Physics,
            ),
            (
                &mut LookDirection,
                &mut ClientMovementState,
                &mut Jumping,
                &mut PlayerAbilities,
                &mut FallFlying,
                &mut Sprinting,
                &mut Attributes,
            ),
            (
                Option<&Hunger>,
                Option<&ActiveEffects>,
                Option<&Inventory>,
                Option<&GameMode>,
            ),
        ),
        With<HasClientLoaded>,
    >,
) {
    let active_worker = {
        let rt = ctx().pilot_rt.lock().unwrap();
        rt.active.as_ref().map(|s| (s.worker.clone(), s.session_id))
    };
    let Some((target_worker, target_sid)) = active_worker else { return };

    let macro_locked = is_worker_owned_by_automation(&target_worker);

    for (
        (entity, st, mc_id, pos, physics),
        (mut look, mut mv, mut jumping, mut abilities, mut fall_flying, mut sprinting, mut attrs),
        (hunger, effects, inv, game_mode),
    ) in &mut query
    {
        if st.worker != target_worker {
            continue;
        }

        let (
            input,
            deadman_expired,
            auto_stopped_deadman,
            inv_rev,
            prev_abilities_sent,
            mut saved_abilities,
            mut normal_ak_delay,
            mut antikick_off,
            mut vulcan_target_y,
            mut vulcan_jump_cd,
            mut vulcan_elytra_cd,
            mut vulcan_last_inv_rev,
        ) = {
            let mut rt = ctx().pilot_rt.lock().unwrap();
            let rev = rt.inv_rev.get(&target_worker).copied().unwrap_or(0);
            let Some(s) = rt.active.as_mut() else { return };
            if s.worker != target_worker || s.session_id != target_sid {
                return;
            }
            s.macro_locked = macro_locked;
            let elapsed = s.last_input_at.elapsed();
            if elapsed > DEADMAN_AUTO_STOP_TTL {
                let taken = rt.active.take().unwrap();
                let dead_sid = taken.session_id;
                (
                    PilotInputFrame::default(),
                    true,
                    Some(dead_sid),
                    rev,
                    taken.abilities_flying_sent,
                    taken.saved_abilities,
                    taken.normal_antikick_delay_ticks,
                    0,
                    None,
                    0,
                    0,
                    taken.vulcan_last_inv_rev,
                )
            } else {
                let expired = elapsed > DEADMAN_TTL;
                if expired {
                    // Clear ALL movement & module overrides on deadman timeout (`M5`)
                    s.input.forward = false;
                    s.input.backward = false;
                    s.input.left = false;
                    s.input.right = false;
                    s.input.jump = false;
                    s.input.sneak = false;
                    s.input.sprint = false;
                    s.input.mods.flight_enabled = false;
                    s.input.mods.speed_enabled = false;
                    s.input.mods.sneak_enabled = false;
                    s.input.mods.sprint_enabled = false;
                    s.input.mods.no_fall_enabled = false;
                }
                (
                    s.input.clone(),
                    expired,
                    None,
                    rev,
                    s.abilities_flying_sent,
                    s.saved_abilities,
                    s.normal_antikick_delay_ticks,
                    s.antikick_off_ticks,
                    s.vulcan_target_y,
                    s.vulcan_jump_cd,
                    s.vulcan_elytra_cd,
                    s.vulcan_last_inv_rev,
                )
            }
        };

        let is_creative = matches!(game_mode, Some(GameMode::Creative));

        if let Some(dead_sid) = auto_stopped_deadman {
            mv.move_direction = WalkDirection::None;
            mv.trying_to_sprint = false;
            mv.trying_to_crouch = false;
            jumping.0 = false;
            **sprinting = false;
            attrs.movement_speed.remove(&sprinting_modifier().id);
            if prev_abilities_sent {
                abilities.flying = false;
                commands.trigger(SendGamePacketEvent::new(
                    entity,
                    ServerboundPlayerAbilities { is_flying: false },
                ));
            }
            if let Some(orig) = saved_abilities {
                if !is_creative {
                    abilities.can_fly = orig.can_fly;
                }
                abilities.flying_speed = orig.flying_speed;
            }
            emit_if_ready(
                "pilot_stopped",
                json!({"session_id": dead_sid, "worker": target_worker, "reason": "Pilot heartbeat timed out"}),
            );
            return;
        }

        if macro_locked {
            // Observer-only mode while a Rust macro or Tazzyronth task owns this bot.
            if prev_abilities_sent || saved_abilities.is_some() {
                if prev_abilities_sent {
                    abilities.flying = false;
                    commands.trigger(SendGamePacketEvent::new(
                        entity,
                        ServerboundPlayerAbilities { is_flying: false },
                    ));
                }
                if let Some(orig) = saved_abilities.take() {
                    if !is_creative {
                        abilities.can_fly = orig.can_fly;
                    }
                    abilities.flying_speed = orig.flying_speed;
                }
                let mut rt = ctx().pilot_rt.lock().unwrap();
                if let Some(s) = rt.active.as_mut()
                    && s.session_id == target_sid
                {
                    s.abilities_flying_sent = false;
                    s.saved_abilities = None;
                }
            }
            return;
        }

        let mods = &input.mods;

        // 1. Look direction
        if input.has_look && input.yaw.is_finite() && input.pitch.is_finite() {
            look.update_y_rot(input.yaw);
            look.update_x_rot(input.pitch.clamp(-90.0, 90.0));
        }

        // 2. Flight mode preprocessing (Abilities / Velocity / Vulcan + Normal anti-kick)
        let mut abilities_flying_sent = prev_abilities_sent;
        let mut want_jump = input.jump;
        let mut flight_active_now = false;

        let restore_saved_abilities_inline = |abilities: &mut PlayerAbilities,
                                              saved: &mut Option<SavedFlightAbilities>,
                                              flying_sent: &mut bool,
                                              commands: &mut Commands| {
            if *flying_sent {
                abilities.flying = false;
                *flying_sent = false;
                commands.trigger(SendGamePacketEvent::new(
                    entity,
                    ServerboundPlayerAbilities { is_flying: false },
                ));
            }
            if let Some(orig) = saved.take() {
                if !is_creative {
                    abilities.can_fly = orig.can_fly;
                }
                abilities.flying_speed = orig.flying_speed;
            }
        };

        if mods.flight_enabled && !deadman_expired {
            let delay_cfg = mods.flight_delay.clamp(1, 200);
            let off_cfg = mods.flight_off_time.clamp(1, 20);
            if mods.flight_anti_kick_mode.eq_ignore_ascii_case("Normal") {
                if antikick_off > 0 {
                    antikick_off -= 1;
                } else {
                    normal_ak_delay -= 1;
                    if normal_ak_delay <= 0 {
                        normal_ak_delay = delay_cfg;
                        antikick_off = off_cfg;
                    }
                }
            } else {
                normal_ak_delay = delay_cfg;
                antikick_off = 0;
            }

            if mods.flight_mode.eq_ignore_ascii_case("Abilities") {
                if saved_abilities.is_none() {
                    saved_abilities = Some(SavedFlightAbilities {
                        can_fly: abilities.can_fly,
                        flying_speed: abilities.flying_speed,
                    });
                }
                let want_fly = antikick_off <= 0;
                flight_active_now = want_fly;
                abilities.flying_speed = (mods.flight_speed.clamp(0.0, 2.0)) as f32;
                if !is_creative {
                    abilities.can_fly = true;
                }
                abilities.flying = want_fly;
                if want_fly != abilities_flying_sent {
                    abilities_flying_sent = want_fly;
                    commands.trigger(SendGamePacketEvent::new(
                        entity,
                        ServerboundPlayerAbilities { is_flying: want_fly },
                    ));
                }
            } else if mods.flight_mode.eq_ignore_ascii_case("Velocity") {
                restore_saved_abilities_inline(&mut abilities, &mut saved_abilities, &mut abilities_flying_sent, &mut commands);
                flight_active_now = antikick_off <= 0;
            } else if mods.flight_mode.eq_ignore_ascii_case("Vulcan") {
                restore_saved_abilities_inline(&mut abilities, &mut saved_abilities, &mut abilities_flying_sent, &mut commands);
                if vulcan_jump_cd > 0 {
                    vulcan_jump_cd -= 1;
                }
                if vulcan_elytra_cd > 0 {
                    vulcan_elytra_cd -= 1;
                }
                let mut has_usable_elytra = inv
                    .and_then(|i| i.get_equipment(EquipmentSlot::Chest))
                    .is_some_and(|st| is_usable_elytra(st, mods.flight_anti_break_elytra));
                if !has_usable_elytra
                    && !policy_ops::is_c2s_blocked_for_bot(&target_worker, "container_click")
                    && let Some(i) = inv
                    && i.id == 0
                    && i.carried.is_empty()
                    && vulcan_last_inv_rev != Some(inv_rev)
                    && let Some(src_slot) = find_best_elytra_player_slot(i, mods.flight_anti_break_elytra)
                {
                    vulcan_last_inv_rev = Some(inv_rev);
                    let chest_had_item = i.inventory_menu.slot(6).is_some_and(|s| s.is_present());
                    commands.trigger(ContainerClickEvent {
                        entity,
                        window_id: 0,
                        operation: ClickOperation::Pickup(PickupClick::Left { slot: Some(src_slot as u16) }),
                    });
                    commands.trigger(ContainerClickEvent {
                        entity,
                        window_id: 0,
                        operation: ClickOperation::Pickup(PickupClick::Left { slot: Some(6) }),
                    });
                    if chest_had_item {
                        commands.trigger(ContainerClickEvent {
                            entity,
                            window_id: 0,
                            operation: ClickOperation::Pickup(PickupClick::Left { slot: Some(src_slot as u16) }),
                        });
                    }
                    has_usable_elytra = true;
                }
                if has_usable_elytra {
                    let target_y = *vulcan_target_y.get_or_insert(pos.y);
                    let gliding = **fall_flying;
                    let mut new_target = target_y;
                    if input.jump {
                        new_target = (target_y + if gliding { 0.04 } else { 0.12 }).max(pos.y);
                        if vulcan_jump_cd <= 0 && (!gliding || pos.y < new_target - 0.08 || physics.velocity.y < -0.055) {
                            want_jump = true;
                            vulcan_jump_cd = if gliding { 12 } else { 3 };
                        }
                    } else if input.sneak {
                        new_target = pos.y - 0.35;
                    } else if vulcan_jump_cd <= 0 && pos.y < new_target - 0.22 && physics.velocity.y < -0.02 {
                        want_jump = true;
                        vulcan_jump_cd = 6;
                    }
                    vulcan_target_y = Some(new_target);
                    if !physics.on_ground() && !gliding && vulcan_elytra_cd <= 0 {
                        **fall_flying = true;
                        vulcan_elytra_cd = 20;
                        commands.trigger(SendGamePacketEvent::new(
                            entity,
                            ServerboundPlayerCommand {
                                id: *mc_id,
                                action: PlayerCommandAction::StartFallFlying,
                                data: 0,
                            },
                        ));
                    }
                }
            }
        } else {
            vulcan_target_y = None;
            antikick_off = 0;
            restore_saved_abilities_inline(&mut abilities, &mut saved_abilities, &mut abilities_flying_sent, &mut commands);
        }

        // 3. Movement direction & jump
        mv.move_direction = walk_direction_from_keys(input.forward, input.backward, input.left, input.right);
        jumping.0 = want_jump && !flight_active_now;

        // 4. Sneak (raw shift OR sneak module when not flying; suppressed by Velocity flight no-sneak)
        let suppress_sneak = mods.flight_enabled
            && mods.flight_mode.eq_ignore_ascii_case("Velocity")
            && mods.flight_no_sneak;
        let want_sneak = if suppress_sneak {
            false
        } else {
            input.sneak || (mods.sneak_enabled && !abilities.flying && !flight_active_now)
        };
        mv.trying_to_crouch = want_sneak;

        // 5. Sprint (raw sprint OR sprint module; cleanly remove +30% sprinting_modifier when stopping, H5)
        let has_blindness = effects.is_some_and(|e| e.0.contains_key(&MobEffect::Blindness));
        let hunger_ok = hunger.is_none_or(|h| h.food > 6) || is_creative;
        let collision_ok = mods.sprint_ignore_collision || !physics.horizontal_collision;
        let blindness_ok = mods.sprint_ignore_blindness || !has_blindness;
        let moving_forward = input.forward && !input.backward;
        let want_sprint = !want_sneak
            && hunger_ok
            && blindness_ok
            && collision_ok
            && moving_forward
            && (input.sprint || mods.sprint_enabled)
            && !(mods.flight_enabled && mods.flight_anti_hunger);
        mv.trying_to_sprint = want_sprint;
        if !want_sprint && **sprinting {
            **sprinting = false;
            attrs.movement_speed.remove(&sprinting_modifier().id);
        }

        // Persist updated pilot counters
        {
            let mut rt = ctx().pilot_rt.lock().unwrap();
            if let Some(s) = rt.active.as_mut()
                && s.session_id == target_sid
            {
                s.abilities_flying_sent = abilities_flying_sent;
                s.saved_abilities = saved_abilities;
                s.normal_antikick_delay_ticks = normal_ak_delay;
                s.antikick_off_ticks = antikick_off;
                s.vulcan_target_y = vulcan_target_y;
                s.vulcan_jump_cd = vulcan_jump_cd;
                s.vulcan_elytra_cd = vulcan_elytra_cd;
                s.vulcan_last_inv_rev = vulcan_last_inv_rev;
            }
        }
    }
}

/// Runs in `GameTick` after `PhysicsSystems`, before `EntityGeometryUpdateSystems`, `apply_packet_policy`, and `send_position`.
#[allow(clippy::type_complexity, clippy::too_many_arguments)]
pub fn pilot_post_physics_tick(
    mut commands: Commands,
    worlds: Res<Worlds>,
    aabb_query: AabbQuery,
    collidable_entity_query: CollidableEntityQuery,
    mut query: Query<
        (
            (
                Entity,
                &State,
                &WorldName,
                &Attributes,
                &OnClimbable,
                &Jumping,
                &ClientMovementState,
            ),
            (
                Option<&Sprinting>,
                Option<&Pose>,
                Option<&Crouching>,
                Option<&PlayerAbilities>,
                Option<&FallFlying>,
                Option<&ActiveEffects>,
                Option<&Health>,
                Option<&GameMode>,
            ),
            (
                Option<&mut Inventory>,
                &mut BlockStatePredictionHandler,
                &mut Physics,
                &mut LookDirection,
                &mut Position,
            ),
        ),
        With<HasClientLoaded>,
    >,
) {
    let active_snap = {
        let rt = ctx().pilot_rt.lock().unwrap();
        rt.active.clone()
    };
    let Some(mut sess) = active_snap else { return };
    if sess.macro_locked {
        return;
    }

    for (
        (entity, st, world_name, attributes, on_climbable, jumping, mv),
        (sprinting, pose, crouching, abilities, fall_flying, effects, health, game_mode),
        (mut inv, mut prediction, mut physics, mut look, mut position),
    ) in &mut query
    {
        if st.worker != sess.worker {
            continue;
        }

        let mods = &sess.input.mods;
        let is_creative = matches!(game_mode, Some(GameMode::Creative));
        let is_fall_flying = fall_flying.is_some_and(|f| **f);
        let is_sprinting = sprinting.is_some_and(|s| **s);
        let is_crouching = crouching.is_some_and(|c| **c) || mv.trying_to_crouch;
        let in_liquid = physics.is_in_water() || physics.is_in_lava();
        let deadman_expired = sess.last_input_at.elapsed() > DEADMAN_TTL;
        let player_dims = calculate_dimensions(EntityKind::Player, pose.copied().unwrap_or_default());

        // Restore hotbar after NoFall clutch if pending (with C2S policy + Azalea Inventory sync, H8)
        if sess.nofall_restore_ticks > 0 {
            sess.nofall_restore_ticks -= 1;
            if sess.nofall_restore_ticks == 0
                && let Some(slot) = sess.nofall_restore_slot.take()
                && slot < 9
                && !policy_ops::is_c2s_blocked_for_bot(&sess.worker, "set_carried_item")
                && let Some(ref mut i) = inv
            {
                i.selected_hotbar_slot = slot;
                commands.entity(entity).insert(LastSentSelectedHotbarSlot { slot });
                commands.trigger(SendGamePacketEvent::new(
                    entity,
                    ServerboundSetCarriedItem { slot: slot as u16 },
                ));
            }
        }

        // 1. Abilities / Velocity flight displacement using pose-accurate dimensions & collided velocity (`M8`)
        let flight_handled = if mods.flight_enabled
            && !deadman_expired
            && sess.antikick_off_ticks <= 0
            && (mods.flight_mode.eq_ignore_ascii_case("Abilities")
                || mods.flight_mode.eq_ignore_ascii_case("Velocity"))
        {
            if let Some(world_lock) = worlds.get(world_name) {
                let world = world_lock.read();
                let start = physics.old_position;
                **position = start;
                physics.bounding_box = player_dims.make_bounding_box(start);

                let (dx_u, dz_u) = horiz_unit_from_keys(
                    look.y_rot(),
                    sess.input.forward,
                    sess.input.backward,
                    sess.input.left,
                    sess.input.right,
                );
                let spd = mods.flight_speed.clamp(0.0, 2.0);
                let (h_speed, v_speed) = if mods.flight_mode.eq_ignore_ascii_case("Abilities") {
                    let h = spd * if is_sprinting { 15.0 } else { 10.0 } * 0.1;
                    let v = spd * 3.0;
                    (h, v)
                } else {
                    let h = spd * if is_sprinting { 1.5 } else { 1.0 };
                    let v = spd * if mods.flight_vertical_speed_match { 1.0 } else { 0.5 };
                    (h, v)
                };
                let up = if sess.input.jump { 1.0 } else { 0.0 };
                let down = if sess.input.sneak && !(mods.flight_mode.eq_ignore_ascii_case("Velocity") && mods.flight_no_sneak) {
                    1.0
                } else {
                    0.0
                };
                let delta = Vec3::new(dx_u * h_speed, (up - down) * v_speed, dz_u * h_speed);
                let mut mctx = MoveCtx {
                    mover_type: MoverType::Own,
                    world: &world,
                    position: position.reborrow(),
                    physics: &mut physics,
                    source_entity: entity,
                    aabb_query: &aabb_query,
                    collidable_entity_query: &collidable_entity_query,
                    physics_state: Some(mv),
                    attributes,
                    abilities,
                    direction: *look,
                    sprinting: Sprinting(is_sprinting),
                    on_climbable: *on_climbable,
                    pose: pose.copied(),
                    jumping: *jumping,
                };
                move_colliding(&mut mctx, delta);
                let end = **position;
                physics.bounding_box = player_dims.make_bounding_box(end);
                physics.velocity = Vec3::new(end.x - start.x, end.y - start.y, end.z - start.z);
                true
            } else {
                false
            }
        } else {
            false
        };

        // 2. Speed module (Vanilla / Strafe) — recompute AABB and preserve on_ground/vertical_collision (`C5`)
        if !flight_handled
            && mods.speed_enabled
            && !deadman_expired
            && !is_fall_flying
            && !**on_climbable
            && (mods.speed_when_sneaking || !is_crouching)
            && (mods.speed_in_liquids || !in_liquid)
        {
            let moving = sess.input.forward || sess.input.backward || sess.input.left || sess.input.right;
            let (dx_u, dz_u) = horiz_unit_from_keys(
                look.y_rot(),
                sess.input.forward,
                sess.input.backward,
                sess.input.left,
                sess.input.right,
            );
            let vanilla_ok = !mods.speed_only_on_ground || physics.on_ground() || (in_liquid && mods.speed_in_liquids);
            let mut target_horiz: Option<f64> = None;

            if moving && mods.speed_mode.eq_ignore_ascii_case("Vanilla") && vanilla_ok {
                target_horiz = Some(mods.speed_vanilla.clamp(0.0, 20.0) / 20.0);
            } else if moving && mods.speed_mode.eq_ignore_ascii_case("Strafe") {
                let mut base = 0.2873_f64;
                if let Some(eff) = effects {
                    if let Some(amp) = eff.get_level(MobEffect::Speed) {
                        base *= 1.0 + 0.2 * (amp + 1) as f64;
                    }
                    if let Some(amp) = eff.get_level(MobEffect::Slowness) {
                        base *= (1.0 - 0.15 * (amp + 1) as f64).max(0.1);
                    }
                }
                let jump_amp = effects.and_then(|e| e.get_level(MobEffect::JumpBoost)).unwrap_or(-1);
                let mut step_spd = match sess.strafe_stage {
                    0 => {
                        sess.strafe_stage = 1;
                        1.179_999_947_547_912_6 * base - 0.01
                    }
                    1 => {
                        if physics.on_ground() {
                            physics.velocity.y = 0.401_231_28 + (jump_amp + 1).max(0) as f64 * 0.1;
                            sess.strafe_stage = 2;
                            sess.strafe_speed * mods.speed_strafe.clamp(0.5, 3.0)
                        } else {
                            sess.strafe_stage = 3;
                            sess.strafe_last_dist - sess.strafe_last_dist / 159.0
                        }
                    }
                    2 => {
                        sess.strafe_stage = 3;
                        sess.strafe_last_dist - 0.76 * (sess.strafe_last_dist - base)
                    }
                    _ => {
                        if physics.on_ground() {
                            sess.strafe_stage = 1;
                        }
                        sess.strafe_last_dist - sess.strafe_last_dist / 159.0
                    }
                };
                step_spd = step_spd.max(base);
                if mods.speed_limit {
                    let cap = if (now_ms() % 2500) < 1250 { 0.43 } else { 0.44 };
                    step_spd = step_spd.min(cap);
                }
                sess.strafe_speed = step_spd;
                target_horiz = Some(step_spd);
            } else {
                sess.strafe_stage = 0;
                sess.strafe_speed = 0.2873;
            }

            if let Some(spd) = target_horiz {
                if let Some(world_lock) = worlds.get(world_name) {
                    let world = world_lock.read();
                    let extra = Vec3::new(
                        dx_u * spd - (position.x - physics.old_position.x),
                        0.0,
                        dz_u * spd - (position.z - physics.old_position.z),
                    );
                    if extra.x.abs() + extra.z.abs() > 1e-4 {
                        let saved_ground = physics.on_ground();
                        let saved_last_ground = physics.last_on_ground();
                        let saved_vcoll = physics.vertical_collision;
                        physics.bounding_box = player_dims.make_bounding_box(**position);
                        let mut mctx = MoveCtx {
                            mover_type: MoverType::Own,
                            world: &world,
                            position: position.reborrow(),
                            physics: &mut physics,
                            source_entity: entity,
                            aabb_query: &aabb_query,
                            collidable_entity_query: &collidable_entity_query,
                            physics_state: Some(mv),
                            attributes,
                            abilities,
                            direction: *look,
                            sprinting: Sprinting(is_sprinting),
                            on_climbable: *on_climbable,
                            pose: pose.copied(),
                            jumping: *jumping,
                        };
                        move_colliding(&mut mctx, extra);
                        physics.bounding_box = player_dims.make_bounding_box(**position);
                        physics.set_on_ground(saved_ground);
                        physics.set_last_on_ground(saved_last_ground);
                        physics.vertical_collision = saved_vcoll;
                    }
                }
                physics.velocity.x = dx_u * spd;
                physics.velocity.z = dz_u * spd;
            }
        } else {
            sess.strafe_stage = 0;
        }

        let moved_x = position.x - physics.old_position.x;
        let moved_z = position.z - physics.old_position.z;
        sess.strafe_last_dist = (moved_x * moved_x + moved_z * moved_z).sqrt();

        // 3. NoFall fall distance tracking, anti-bounce, and Place/AirPlace clutch (`H8`)
        if physics.on_ground() || in_liquid || **on_climbable || is_fall_flying || flight_handled {
            if mods.no_fall_enabled
                && mods.no_fall_anti_bounce
                && physics.on_ground()
                && physics.velocity.y > 0.0
                && let Some(world_lock) = worlds.get(world_name)
            {
                let world = world_lock.read();
                let below = BlockPos::new(position.x.floor() as i32, (position.y - 0.2).floor() as i32, position.z.floor() as i32);
                if world.chunks.get_block_state(below).is_some_and(|bs| BlockKind::from(bs) == BlockKind::SlimeBlock) {
                    physics.velocity.y = 0.0;
                }
            }
            sess.fall_distance = 0.0;
        } else if let Some(prev) = sess.prev_pos {
            let dy = position.y - prev.y;
            if dy < 0.0 {
                sess.fall_distance += -dy;
            }
        }
        sess.prev_pos = Some(**position);

        if sess.nofall_clutch_cd > 0 {
            sess.nofall_clutch_cd -= 1;
        }
        let holding_mace = inv
            .as_deref()
            .and_then(|i| i.get_equipment(EquipmentSlot::Mainhand))
            .is_some_and(|st| st.kind() == ItemKind::Mace);
        let clutch_mode = mods.no_fall_mode.eq_ignore_ascii_case("Place") || mods.no_fall_mode.eq_ignore_ascii_case("AirPlace");
        if mods.no_fall_enabled
            && clutch_mode
            && sess.nofall_clutch_cd <= 0
            && !is_creative
            && !is_fall_flying
            && !in_liquid
            && !flight_handled
            && !(mods.no_fall_pause_on_mace && holding_mace)
        {
            let hp = health.map(|h| **h).unwrap_or(20.0);
            let threshold = nofall_threshold(&mods.no_fall_mode, &mods.no_fall_air_place_mode, hp);
            if sess.fall_distance > threshold
                && let Some(ref mut i) = inv
            {
                let is_air_place = mods.no_fall_mode.eq_ignore_ascii_case("AirPlace");
                let in_nether = world_name.0.to_string().contains("the_nether");
                if let Some((slot, is_air_bucket)) = select_nofall_hotbar_slot(i, &mods.no_fall_placed_item, is_air_place, in_nether) {
                    let target_pos = if is_air_place {
                        Some(BlockPos::new(position.x.floor() as i32, position.y.floor() as i32 - 1, position.z.floor() as i32))
                    } else if let Some(world_lock) = worlds.get(world_name) {
                        let world = world_lock.read();
                        let bx = position.x.floor() as i32;
                        let bz = position.z.floor() as i32;
                        let start_y = position.y.floor() as i32;
                        (1..=5).find_map(|dy| {
                            let bp = BlockPos::new(bx, start_y - dy, bz);
                            world
                                .chunks
                                .get_block_state(bp)
                                .filter(|bs| !bs.is_air())
                                .map(|_| bp)
                        })
                    } else {
                        None
                    };
                    if let Some(bp) = target_pos {
                        let prev_slot = i.selected_hotbar_slot;
                        if mods.no_fall_anchor {
                            position.x = position.x.floor() + 0.5;
                            position.z = position.z.floor() + 0.5;
                        }
                        if slot != prev_slot && !policy_ops::is_c2s_blocked_for_bot(&sess.worker, "set_carried_item") {
                            i.selected_hotbar_slot = slot;
                            commands.entity(entity).insert(LastSentSelectedHotbarSlot { slot });
                            commands.trigger(SendGamePacketEvent::new(
                                entity,
                                ServerboundSetCarriedItem { slot: slot as u16 },
                            ));
                            sess.nofall_restore_slot = Some(prev_slot);
                            sess.nofall_restore_ticks = 2;
                        }
                        let rot_look = LookDirection::new(look.y_rot(), 90.0);
                        if mods.no_fall_client_rotate {
                            *look = rot_look;
                        }
                        if !policy_ops::is_c2s_blocked_for_bot(&sess.worker, "move_player_rot") {
                            commands.trigger(SendGamePacketEvent::new(
                                entity,
                                ServerboundMovePlayerRot {
                                    look_direction: rot_look,
                                    flags: MoveFlags {
                                        on_ground: physics.on_ground(),
                                        horizontal_collision: physics.horizontal_collision,
                                    },
                                },
                            ));
                        }
                        let seq = prediction.start_predicting();
                        if is_air_bucket && !is_air_place {
                            if !policy_ops::is_c2s_blocked_for_bot(&sess.worker, "use_item") {
                                commands.trigger(SendGamePacketEvent::new(
                                    entity,
                                    ServerboundUseItem {
                                        hand: InteractionHand::MainHand,
                                        seq,
                                        y_rot: rot_look.y_rot(),
                                        x_rot: 90.0,
                                    },
                                ));
                            }
                        } else if !policy_ops::is_c2s_blocked_for_bot(&sess.worker, "use_item_on") {
                            commands.trigger(SendGamePacketEvent::new(
                                entity,
                                ServerboundUseItemOn {
                                    hand: InteractionHand::MainHand,
                                    block_hit: BlockHit {
                                        block_pos: bp,
                                        direction: Direction::Up,
                                        location: Vec3::new(bp.x as f64 + 0.5, bp.y as f64 + 1.0, bp.z as f64 + 0.5),
                                        inside: false,
                                        world_border: false,
                                    },
                                    seq,
                                },
                            ));
                        }
                        if !policy_ops::is_c2s_blocked_for_bot(&sess.worker, "swing") {
                            commands.trigger(SwingArmEvent { entity });
                        }
                        sess.nofall_clutch_cd = 10;
                        sess.fall_distance = 0.0;
                    }
                }
            }
        }

        // Write back updated session runtime state (matched by session_id)
        {
            let mut rt = ctx().pilot_rt.lock().unwrap();
            if let Some(s) = rt.active.as_mut()
                && s.session_id == sess.session_id
            {
                s.strafe_stage = sess.strafe_stage;
                s.strafe_speed = sess.strafe_speed;
                s.strafe_last_dist = sess.strafe_last_dist;
                s.fall_distance = sess.fall_distance;
                s.prev_pos = sess.prev_pos;
                s.nofall_clutch_cd = sess.nofall_clutch_cd;
                s.nofall_restore_slot = sess.nofall_restore_slot;
                s.nofall_restore_ticks = sess.nofall_restore_ticks;
            }
        }
    }
}

/// Runs in `GameTick` after `pilot_post_physics_tick`, BEFORE `apply_packet_policy` and `send_position`.
/// Attaches `PilotSpoofRestore` directly to the ECS entity so restore cannot race with `pilot_stop` (`H7`).
#[allow(clippy::type_complexity)]
pub fn pilot_pre_send_position_tick(
    mut commands: Commands,
    mut query: Query<
        (
            Entity,
            &State,
            &mut Position,
            &mut Physics,
            Option<&FallFlying>,
            Option<&GameMode>,
            Option<&Inventory>,
        ),
        With<HasClientLoaded>,
    >,
) {
    let active_snap = {
        let rt = ctx().pilot_rt.lock().unwrap();
        rt.active.as_ref().map(|s| {
            (
                s.session_id,
                s.worker.clone(),
                s.macro_locked,
                s.input.mods.clone(),
                s.packet_antikick_delay_ticks,
                s.antikick_prev_y,
            )
        })
    };
    let Some((sid, worker, macro_locked, mods, mut pkt_ak_delay, ak_prev_y)) = active_snap else { return };
    if macro_locked {
        return;
    }

    let auto_pos_ok = policy_ops::is_auto_position_enabled(&worker);
    let pos_blocked = !auto_pos_ok
        || policy_ops::is_c2s_blocked_for_bot(&worker, "move_player_pos")
        || policy_ops::is_c2s_blocked_for_bot(&worker, "move_player_pos_rot");
    let status_blocked = !auto_pos_ok
        || policy_ops::is_c2s_blocked_for_bot(&worker, "move_player_status")
        || policy_ops::is_c2s_blocked_for_bot(&worker, "move_player_pos_rot");

    for (entity, st, mut pos, mut physics, fall_flying, game_mode, inv) in &mut query {
        if st.worker != worker {
            continue;
        }
        let mut restore = PilotSpoofRestore { real_y: None, real_on_ground: None };

        // 1. Flight Packet anti-kick (uses dedicated `packet_antikick_delay_ticks`, C6)
        let next_prev_y = Some(pos.y);
        if mods.flight_enabled
            && !mods.flight_mode.eq_ignore_ascii_case("Vulcan")
            && mods.flight_anti_kick_mode.eq_ignore_ascii_case("Packet")
            && !physics.on_ground()
            && !pos_blocked
        {
            pkt_ak_delay -= 1;
            if pkt_ak_delay <= 0 {
                pkt_ak_delay = mods.flight_delay.clamp(1, 200);
                let baseline = ak_prev_y.unwrap_or(pos.y);
                restore.real_y = Some(pos.y);
                pos.y = baseline - 0.0313;
            }
        } else {
            pkt_ak_delay = mods.flight_delay.clamp(1, 200);
        }

        // 2. NoFall Packet spoof (respects C2S packet policy, H7)
        let is_creative = matches!(game_mode, Some(GameMode::Creative));
        let is_fall_flying = fall_flying.is_some_and(|f| **f);
        let holding_mace = inv
            .and_then(|i| i.get_equipment(EquipmentSlot::Mainhand))
            .is_some_and(|st| st.kind() == ItemKind::Mace);
        if !status_blocked
            && should_spoof_nofall_packet(
                &mods,
                physics.on_ground(),
                is_creative,
                is_fall_flying,
                holding_mace,
                physics.velocity.y,
            )
        {
            let prev_last_g = physics.last_on_ground();
            restore.real_on_ground = Some(physics.on_ground());
            physics.set_on_ground(true);
            physics.set_last_on_ground(prev_last_g);
        }

        if restore.real_y.is_some() || restore.real_on_ground.is_some() {
            commands.entity(entity).insert(restore);
        }

        let mut rt = ctx().pilot_rt.lock().unwrap();
        if let Some(s) = rt.active.as_mut()
            && s.session_id == sid
        {
            s.packet_antikick_delay_ticks = pkt_ak_delay;
            s.antikick_prev_y = next_prev_y;
        }
    }
}

/// Runs in `GameTick` right AFTER `send_position`.
/// Unconditionally restores any `PilotSpoofRestore` component (even if pilot stopped mid-tick, `H7`),
/// preserves wire `last_on_ground`, and emits throttled 20 Hz `pilot_sync`.
#[allow(clippy::type_complexity)]
pub fn pilot_after_send_position_tick(
    mut commands: Commands,
    mut query: Query<
        (
            (
                Entity,
                Option<&State>,
                Option<&WorldName>,
                Option<&MinecraftEntityId>,
                Option<&EntityUuid>,
                Option<&HasClientLoaded>,
                Option<&PilotSpoofRestore>,
            ),
            (
                &mut Position,
                &mut Physics,
                Option<&LookDirection>,
                Option<&Health>,
                Option<&Hunger>,
                Option<&PlayerAbilities>,
                Option<&FallFlying>,
                Option<&Inventory>,
            ),
        ),
        Or<(With<PilotSpoofRestore>, With<HasClientLoaded>)>,
    >,
) {
    // 1. Always restore every spoofed entity regardless of `pilot_rt.active` (`H7`)
    for ((entity, _, _, _, _, _, spoof), (mut pos, mut physics, _, _, _, _, _, _)) in &mut query {
        if let Some(r) = spoof {
            if let Some(real_y) = r.real_y {
                pos.y = real_y;
            }
            if let Some(real_g) = r.real_on_ground {
                // Preserve `physics.last_on_ground()` as sent over the wire by `send_position` (`H7`)
                let wire_last_g = physics.last_on_ground();
                physics.set_on_ground(real_g);
                physics.set_last_on_ground(wire_last_g);
            }
            commands.entity(entity).remove::<PilotSpoofRestore>();
        }
    }

    // 2. Throttled 20 Hz `pilot_sync` event emission
    let active_info = {
        let mut rt = ctx().pilot_rt.lock().unwrap();
        let PilotRuntime { active, inv_rev, .. } = &mut *rt;
        let Some(s) = active.as_mut() else { return };
        let sid = s.session_id;
        let worker = s.worker.clone();
        let should_emit = s.last_sync_emit.elapsed() >= SYNC_INTERVAL || s.macro_locked != s.last_macro_locked_emitted;
        let cur_inv_rev = inv_rev.get(&worker).copied().unwrap_or(0);
        let include_inv = should_emit && cur_inv_rev != s.last_sent_inv_rev;
        if should_emit {
            s.last_sync_emit = Instant::now();
            s.last_sent_inv_rev = cur_inv_rev;
            s.last_macro_locked_emitted = s.macro_locked;
        }
        (sid, worker, s.macro_locked, should_emit, include_inv, cur_inv_rev)
    };
    let (sid, worker, macro_locked, should_emit, include_inv, inv_rev) = active_info;
    if !should_emit {
        return;
    }

    for (
        (_, st, world_name, mc_id, uuid, loaded, _),
        (pos, physics, look, health, hunger, abilities, fall_flying, inv),
    ) in &query
    {
        if loaded.is_none() {
            continue;
        }
        let (Some(st), Some(world_name), Some(mc_id), Some(uuid), Some(look)) =
            (st, world_name, mc_id, uuid, look)
        else {
            continue;
        };
        if st.worker != worker {
            continue;
        }
        let hp = health.map(|h| **h).unwrap_or(20.0);
        let food = hunger.map(|h| h.food).unwrap_or(20);
        let selected_slot = inv.map(|i| i.selected_hotbar_slot).unwrap_or(0);
        let player = try_with_worker(&worker, |w| w.player.clone()).unwrap_or_default();
        let mut payload = json!({
            "session_id": sid,
            "worker": worker,
            "player": player,
            "uuid": (**uuid).to_string(),
            "entity_id": mc_id.0,
            "dim": world_name.0.to_string(),
            "pos": [pos.x, pos.y, pos.z],
            "vel": [physics.velocity.x, physics.velocity.y, physics.velocity.z],
            "yaw": look.y_rot(),
            "pitch": look.x_rot(),
            "on_ground": physics.on_ground(),
            "health": hp,
            "food": food,
            "selected_slot": selected_slot,
            "flying": abilities.is_some_and(|a| a.flying),
            "fall_flying": fall_flying.is_some_and(|f| **f),
            "macro_locked": macro_locked,
            "inv_rev": inv_rev,
            "connected": true,
            "alive": hp > 0.0,
        });
        if include_inv && let Some(i) = inv {
            payload["inventory"] = serialize_player_inventory(i);
        }
        emit_if_ready("pilot_sync", payload);
    }
}

// ---- IPC Endpoints ----

pub fn pilot_start(params: &Value) -> Result<Value> {
    let raw_bot = params
        .get("bot")
        .or_else(|| params.get("worker"))
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("pilot_start requires bot"))?;
    let worker = resolve_worker_name(raw_bot)?;
    // Pre-check target bot is alive before disrupting any existing session
    let _ = connected_live_bot(&worker)?;

    // Stop any previous piloted bot cleanly first (without holding pilot_rt while touching ECS)
    let previous = {
        let mut rt = ctx().pilot_rt.lock().unwrap();
        rt.active.take().map(|s| (s.session_id, s.worker, s.abilities_flying_sent, s.saved_abilities, s.nofall_restore_slot))
    };
    if let Some((prev_sid, prev_worker, prev_fly, prev_saved, prev_slot)) = previous {
        if let Some(prev_bot) = try_with_worker(&prev_worker, |w| w.bot.clone()).flatten() {
            reset_bot_pilot_state(&prev_bot, &prev_worker, prev_fly, prev_saved, prev_slot);
        }
        if prev_worker != worker {
            emit_if_ready(
                "pilot_stopped",
                json!({"session_id": prev_sid, "worker": prev_worker, "reason": "Switched POV bot"}),
            );
        }
    }

    // Re-verify target bot is still connected & alive after releasing previous bot (`M5`)
    let (bot, player) = connected_live_bot(&worker)?;
    let macro_locked = is_worker_owned_by_automation(&worker);
    let (sid, inv_rev, chat_lines) = {
        let mut rt = ctx().pilot_rt.lock().unwrap();
        let rev = rt.inv_rev.get(&worker).copied().unwrap_or(0);
        let mut sess = PilotSession::new(worker.clone(), rev);
        sess.macro_locked = macro_locked;
        sess.last_macro_locked_emitted = macro_locked;
        let sid = sess.session_id;
        rt.active = Some(sess);
        let chat = rt
            .chat_history
            .get(&worker)
            .map(|q| {
                q.iter()
                    .map(|c| json!({"ts_ms": c.ts_ms, "line": c.line, "system": c.system}))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        (sid, rev, chat)
    };

    let mut snap = snapshot_bot_state(sid, &worker, &player, &bot, macro_locked, true, inv_rev);
    snap["chat"] = Value::Array(chat_lines);
    emit_if_ready(
        "pilot_started",
        json!({"session_id": sid, "worker": worker, "player": player, "macro_locked": macro_locked}),
    );
    Ok(snap)
}

pub fn pilot_stop(params: &Value) -> Result<Value> {
    let filter_bot = params.get("bot").or_else(|| params.get("worker")).and_then(Value::as_str);
    let filter_sid = params.get("session_id").and_then(Value::as_u64);
    let stopped = {
        let mut rt = ctx().pilot_rt.lock().unwrap();
        let matches = rt.active.as_ref().is_some_and(|s| {
            filter_bot.is_none_or(|b| s.worker == b) && filter_sid.is_none_or(|id| s.session_id == id)
        });
        if matches {
            rt.active.take().map(|s| (s.session_id, s.worker, s.abilities_flying_sent, s.saved_abilities, s.nofall_restore_slot))
        } else {
            None
        }
    };
    if let Some((sid, worker, fly_sent, saved_abilities, pending_slot)) = stopped {
        if let Some(bot) = try_with_worker(&worker, |w| w.bot.clone()).flatten() {
            reset_bot_pilot_state(&bot, &worker, fly_sent, saved_abilities, pending_slot);
        }
        emit_if_ready("pilot_stopped", json!({"session_id": sid, "worker": worker, "reason": "Stopped"}));
        Ok(json!({"stopped": true, "session_id": sid, "worker": worker}))
    } else {
        Ok(json!({"stopped": false}))
    }
}

pub fn pilot_input(params: &Value) -> Result<Value> {
    let bot_param = params
        .get("bot")
        .or_else(|| params.get("worker"))
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("pilot_input requires bot"))?;
    let frame: PilotInputFrame = serde_json::from_value(params.clone())
        .map_err(|e| anyhow::anyhow!("invalid pilot_input payload: {e}"))?;
    let mut rt = ctx().pilot_rt.lock().unwrap();
    let Some(s) = rt.active.as_mut() else {
        bail!("no active pilot session");
    };
    if s.worker != bot_param {
        bail!("pilot session mismatch: active={:?}, got={:?}", s.worker, bot_param);
    }
    s.input = frame;
    s.last_input_at = Instant::now();
    Ok(json!({"ok": true, "session_id": s.session_id, "macro_locked": s.macro_locked}))
}

fn resolve_target_wire_entity_id(bot: &Client, entity_uuid: Option<&str>, fallback_entity_id: Option<i32>) -> Result<MinecraftEntityId> {
    let ecs = bot.ecs.read();
    let id_index = ecs
        .get::<EntityIdIndex>(bot.entity)
        .ok_or_else(|| anyhow::anyhow!("bot missing EntityIdIndex"))?;
    if let Some(uuid_str) = entity_uuid
        && !uuid_str.is_empty()
        && let Ok(parsed) = Uuid::parse_str(uuid_str)
        && let Some(uuid_index) = ecs.get_resource::<EntityUuidIndex>()
        && let Some(target_ecs) = uuid_index.get(&parsed)
        && let Some(wire_id) = id_index.get_by_ecs_entity(target_ecs)
    {
        return Ok(wire_id);
    }
    if let Some(raw_id) = fallback_entity_id {
        let candidate = MinecraftEntityId(raw_id);
        if id_index.get_by_minecraft_entity(candidate).is_some() {
            return Ok(candidate);
        }
    }
    bail!("target entity not tracked by piloted bot")
}

pub fn pilot_action(params: &Value) -> Result<Value> {
    let bot_param = params
        .get("bot")
        .or_else(|| params.get("worker"))
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("pilot_action requires bot"))?;
    let kind = params
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("pilot_action requires kind"))?;

    let active_worker = {
        let rt = ctx().pilot_rt.lock().unwrap();
        let Some(s) = rt.active.as_ref() else {
            bail!("no active pilot session");
        };
        if s.worker != bot_param {
            bail!("pilot session mismatch: active={:?}, got={:?}", s.worker, bot_param);
        }
        s.worker.clone()
    };

    let (bot, _player) = connected_live_bot(&active_worker)?;
    let macro_locked = is_worker_owned_by_automation(&active_worker);
    if macro_locked && !matches!(kind, "chat" | "command") {
        return Ok(json!({"ok": false, "macro_locked": true, "reason": "Macro or task controls this bot"}));
    }

    match kind {
        "attack" => {
            if policy_ops::is_c2s_blocked_for_bot(&active_worker, "interact") {
                return Ok(json!({"ok": false, "blocked": "interact"}));
            }
            let uuid = params.get("entity_uuid").and_then(Value::as_str);
            let eid = params.get("entity_id").and_then(Value::as_i64).and_then(|v| i32::try_from(v).ok());
            let wire_id = resolve_target_wire_entity_id(&bot, uuid, eid)?;
            let mut ecs = bot.ecs.write();
            ecs.trigger(SendGamePacketEvent::new(bot.entity, ServerboundAttack { entity_id: wire_id }));
            if !policy_ops::is_c2s_blocked_for_bot(&active_worker, "swing") {
                ecs.trigger(SwingArmEvent { entity: bot.entity });
            }
            Ok(json!({"ok": true, "wire_id": wire_id.0}))
        }
        "interact_entity" => {
            if policy_ops::is_c2s_blocked_for_bot(&active_worker, "interact") {
                return Ok(json!({"ok": false, "blocked": "interact"}));
            }
            let uuid = params.get("entity_uuid").and_then(Value::as_str);
            let eid = params.get("entity_id").and_then(Value::as_i64).and_then(|v| i32::try_from(v).ok());
            let wire_id = resolve_target_wire_entity_id(&bot, uuid, eid)?;
            let hand = parse_hand(params.get("hand").and_then(Value::as_str));
            let lx = params.get("x").and_then(Value::as_f64).unwrap_or(0.0);
            let ly = params.get("y").and_then(Value::as_f64).unwrap_or(0.0);
            let lz = params.get("z").and_then(Value::as_f64).unwrap_or(0.0);
            ensure!(lx.is_finite() && ly.is_finite() && lz.is_finite(), "interact location must be finite");
            let sneak = params.get("sneak").and_then(Value::as_bool).unwrap_or(false);
            let mut ecs = bot.ecs.write();
            ecs.trigger(SendGamePacketEvent::new(
                bot.entity,
                ServerboundInteract {
                    entity_id: wire_id,
                    hand,
                    location: LpVec3::from_vec3(Vec3::new(lx, ly, lz)),
                    using_secondary_action: sneak,
                },
            ));
            if params.get("swing").and_then(Value::as_bool).unwrap_or(true)
                && !policy_ops::is_c2s_blocked_for_bot(&active_worker, "swing")
            {
                ecs.trigger(SwingArmEvent { entity: bot.entity });
            }
            Ok(json!({"ok": true, "wire_id": wire_id.0}))
        }
        "use_item" => {
            if policy_ops::is_c2s_blocked_for_bot(&active_worker, "use_item") {
                return Ok(json!({"ok": false, "blocked": "use_item"}));
            }
            let hand = parse_hand(params.get("hand").and_then(Value::as_str));
            let mut ecs = bot.ecs.write();
            let (def_yaw, def_pitch) = ecs
                .get::<LookDirection>(bot.entity)
                .map(|l| (l.y_rot(), l.x_rot()))
                .unwrap_or((0.0, 0.0));
            let raw_yaw = params.get("yaw").and_then(Value::as_f64).unwrap_or(def_yaw as f64);
            let raw_pitch = params.get("pitch").and_then(Value::as_f64).unwrap_or(def_pitch as f64);
            ensure!(raw_yaw.is_finite() && raw_pitch.is_finite(), "use_item look angles must be finite");
            let y_rot = if (raw_yaw as f32).is_finite() { raw_yaw as f32 } else { def_yaw };
            let x_rot = if (raw_pitch as f32).is_finite() { (raw_pitch as f32).clamp(-90.0, 90.0) } else { def_pitch };
            let seq = ecs
                .get_mut::<BlockStatePredictionHandler>(bot.entity)
                .map(|mut p| p.start_predicting())
                .unwrap_or(0);
            ecs.trigger(SendGamePacketEvent::new(
                bot.entity,
                ServerboundUseItem { hand, seq, y_rot, x_rot },
            ));
            Ok(json!({"ok": true, "seq": seq}))
        }
        "release_use_item" => {
            if policy_ops::is_c2s_blocked_for_bot(&active_worker, "player_action") {
                return Ok(json!({"ok": false, "blocked": "player_action"}));
            }
            let mut ecs = bot.ecs.write();
            ecs.trigger(SendGamePacketEvent::new(
                bot.entity,
                ServerboundPlayerAction {
                    action: PlayerAction::ReleaseUseItem,
                    pos: BlockPos::new(0, 0, 0),
                    direction: Direction::Down,
                    seq: 0,
                },
            ));
            Ok(json!({"ok": true}))
        }
        "use_item_on" => {
            if policy_ops::is_c2s_blocked_for_bot(&active_worker, "use_item_on") {
                return Ok(json!({"ok": false, "blocked": "use_item_on"}));
            }
            let x = i32::try_from(params.get("x").and_then(Value::as_i64).ok_or_else(|| anyhow::anyhow!("use_item_on requires x"))?)?;
            let y = i32::try_from(params.get("y").and_then(Value::as_i64).ok_or_else(|| anyhow::anyhow!("use_item_on requires y"))?)?;
            let z = i32::try_from(params.get("z").and_then(Value::as_i64).ok_or_else(|| anyhow::anyhow!("use_item_on requires z"))?)?;
            let dir = parse_direction(params.get("dir").and_then(Value::as_str).unwrap_or("up"))?;
            let hx = params.get("hit_x").and_then(Value::as_f64).unwrap_or(x as f64 + 0.5);
            let hy = params.get("hit_y").and_then(Value::as_f64).unwrap_or(y as f64 + 0.5);
            let hz = params.get("hit_z").and_then(Value::as_f64).unwrap_or(z as f64 + 0.5);
            ensure!(hx.is_finite() && hy.is_finite() && hz.is_finite(), "hit coordinates must be finite");
            let inside = params.get("inside").and_then(Value::as_bool).unwrap_or(false);
            let hand = parse_hand(params.get("hand").and_then(Value::as_str));
            let do_swing = params.get("swing").and_then(Value::as_bool).unwrap_or(true);
            let mut ecs = bot.ecs.write();
            let seq = ecs
                .get_mut::<BlockStatePredictionHandler>(bot.entity)
                .map(|mut p| p.start_predicting())
                .unwrap_or(0);
            ecs.trigger(SendGamePacketEvent::new(
                bot.entity,
                ServerboundUseItemOn {
                    hand,
                    block_hit: BlockHit {
                        block_pos: BlockPos::new(x, y, z),
                        direction: dir,
                        location: Vec3::new(hx, hy, hz),
                        inside,
                        world_border: false,
                    },
                    seq,
                },
            ));
            if do_swing && !policy_ops::is_c2s_blocked_for_bot(&active_worker, "swing") {
                ecs.trigger(SwingArmEvent { entity: bot.entity });
            }
            Ok(json!({"ok": true, "seq": seq}))
        }
        "mine_start" | "mine_stop" | "mine_abort" => {
            if policy_ops::is_c2s_blocked_for_bot(&active_worker, "player_action") {
                return Ok(json!({"ok": false, "blocked": "player_action"}));
            }
            let x = i32::try_from(params.get("x").and_then(Value::as_i64).ok_or_else(|| anyhow::anyhow!("{kind} requires x"))?)?;
            let y = i32::try_from(params.get("y").and_then(Value::as_i64).ok_or_else(|| anyhow::anyhow!("{kind} requires y"))?)?;
            let z = i32::try_from(params.get("z").and_then(Value::as_i64).ok_or_else(|| anyhow::anyhow!("{kind} requires z"))?)?;
            let dir = parse_direction(params.get("dir").and_then(Value::as_str).unwrap_or("up"))?;
            let action = match kind {
                "mine_start" => PlayerAction::StartDestroyBlock,
                "mine_stop" => PlayerAction::StopDestroyBlock,
                _ => PlayerAction::AbortDestroyBlock,
            };
            let do_swing = params.get("swing").and_then(Value::as_bool).unwrap_or(kind != "mine_abort");
            let mut ecs = bot.ecs.write();
            let seq = ecs
                .get_mut::<BlockStatePredictionHandler>(bot.entity)
                .map(|mut p| p.start_predicting())
                .unwrap_or(0);
            ecs.trigger(SendGamePacketEvent::new(
                bot.entity,
                ServerboundPlayerAction {
                    action,
                    pos: BlockPos::new(x, y, z),
                    direction: dir,
                    seq,
                },
            ));
            if do_swing && !policy_ops::is_c2s_blocked_for_bot(&active_worker, "swing") {
                ecs.trigger(SwingArmEvent { entity: bot.entity });
            }
            Ok(json!({"ok": true, "seq": seq}))
        }
        "swing" => {
            if policy_ops::is_c2s_blocked_for_bot(&active_worker, "swing") {
                return Ok(json!({"ok": false, "blocked": "swing"}));
            }
            let mut ecs = bot.ecs.write();
            ecs.trigger(SwingArmEvent { entity: bot.entity });
            Ok(json!({"ok": true}))
        }
        "hotbar" => {
            if policy_ops::is_c2s_blocked_for_bot(&active_worker, "set_carried_item") {
                return Ok(json!({"ok": false, "blocked": "set_carried_item"}));
            }
            let raw_slot = params.get("slot").and_then(Value::as_u64).ok_or_else(|| anyhow::anyhow!("hotbar requires slot 0..8"))?;
            let slot = validate_u64_range(raw_slot, 0, 8, "hotbar slot")? as u8;
            // Send ServerboundSetCarriedItem immediately & sync LastSentSelectedHotbarSlot (`H6`)
            set_hotbar_slot_immediate(&bot, slot)?;
            // Cancel any pending NoFall clutch auto-restore so manual slot selection wins (`H8`)
            {
                let mut rt = ctx().pilot_rt.lock().unwrap();
                if let Some(s) = rt.active.as_mut()
                    && s.worker == active_worker
                {
                    s.nofall_restore_slot = None;
                    s.nofall_restore_ticks = 0;
                }
            }
            bump_inv_rev(&active_worker);
            Ok(json!({"ok": true, "slot": slot}))
        }
        "swap_inv_slot" => {
            if policy_ops::is_c2s_blocked_for_bot(&active_worker, "container_click") {
                return Ok(json!({"ok": false, "blocked": "container_click"}));
            }
            let raw_inv = params.get("inv_slot").and_then(Value::as_u64).ok_or_else(|| anyhow::anyhow!("swap_inv_slot requires inv_slot 9..35"))?;
            let raw_hb = params.get("hotbar_slot").and_then(Value::as_u64).ok_or_else(|| anyhow::anyhow!("swap_inv_slot requires hotbar_slot 0..8"))?;
            let inv_slot = validate_u64_range(raw_inv, 9, 35, "inv_slot")? as u16;
            let hotbar_slot = validate_u64_range(raw_hb, 0, 8, "hotbar_slot")? as u8;
            let mut ecs = bot.ecs.write();
            let inv_id = ecs.get::<Inventory>(bot.entity).map(|i| i.id).unwrap_or(-1);
            ensure!(inv_id == 0, "cannot swap inventory slot while another container is open");
            ecs.trigger(ContainerClickEvent {
                entity: bot.entity,
                window_id: 0,
                operation: ClickOperation::Swap(SwapClick {
                    source_slot: inv_slot,
                    target_slot: hotbar_slot,
                }),
            });
            drop(ecs);
            bump_inv_rev(&active_worker);
            Ok(json!({"ok": true}))
        }
        "drop" => {
            if policy_ops::is_c2s_blocked_for_bot(&active_worker, "player_action") {
                return Ok(json!({"ok": false, "blocked": "player_action"}));
            }
            let all = params.get("all").and_then(Value::as_bool).unwrap_or(false);
            let mut ecs = bot.ecs.write();
            ecs.trigger(SendGamePacketEvent::new(
                bot.entity,
                ServerboundPlayerAction {
                    action: if all { PlayerAction::DropAllItems } else { PlayerAction::DropItem },
                    pos: BlockPos::new(0, 0, 0),
                    direction: Direction::Down,
                    seq: 0,
                },
            ));
            Ok(json!({"ok": true, "all": all}))
        }
        "swap_offhand" => {
            if policy_ops::is_c2s_blocked_for_bot(&active_worker, "player_action") {
                return Ok(json!({"ok": false, "blocked": "player_action"}));
            }
            let mut ecs = bot.ecs.write();
            ecs.trigger(SendGamePacketEvent::new(
                bot.entity,
                ServerboundPlayerAction {
                    action: PlayerAction::SwapItemWithOffhand,
                    pos: BlockPos::new(0, 0, 0),
                    direction: Direction::Down,
                    seq: 0,
                },
            ));
            Ok(json!({"ok": true}))
        }
        "chat" => {
            let text = params.get("text").and_then(Value::as_str).ok_or_else(|| anyhow::anyhow!("chat requires text"))?;
            if let Some(cmd) = text.strip_prefix('/') {
                if policy_ops::is_c2s_blocked_for_bot(&active_worker, "chat_command") {
                    return Ok(json!({"ok": false, "blocked": "chat_command"}));
                }
                bot.write_command_packet(cmd);
            } else {
                if policy_ops::is_c2s_blocked_for_bot(&active_worker, "chat") {
                    return Ok(json!({"ok": false, "blocked": "chat"}));
                }
                bot.write_chat_packet(text);
            }
            Ok(json!({"ok": true}))
        }
        "command" => {
            let raw = params.get("command").and_then(Value::as_str).ok_or_else(|| anyhow::anyhow!("command requires command"))?;
            let cmd = raw.strip_prefix('/').unwrap_or(raw);
            if policy_ops::is_c2s_blocked_for_bot(&active_worker, "chat_command") {
                return Ok(json!({"ok": false, "blocked": "chat_command"}));
            }
            bot.write_command_packet(cmd);
            Ok(json!({"ok": true}))
        }
        "sign_update" => {
            if policy_ops::is_c2s_blocked_for_bot(&active_worker, "other") {
                return Ok(json!({"ok": false, "blocked": "sign_update"}));
            }
            let x = i32::try_from(params.get("x").and_then(Value::as_i64).ok_or_else(|| anyhow::anyhow!("sign_update requires x"))?)?;
            let y = i32::try_from(params.get("y").and_then(Value::as_i64).ok_or_else(|| anyhow::anyhow!("sign_update requires y"))?)?;
            let z = i32::try_from(params.get("z").and_then(Value::as_i64).ok_or_else(|| anyhow::anyhow!("sign_update requires z"))?)?;
            let front = params.get("front").and_then(Value::as_bool).unwrap_or(true);
            let lines_arr = params.get("lines").and_then(Value::as_array);
            let mut lines: [String; 4] = Default::default();
            if let Some(arr) = lines_arr {
                for (i, item) in arr.iter().take(4).enumerate() {
                    lines[i] = item.as_str().unwrap_or_default().chars().take(384).collect();
                }
            }
            let mut ecs = bot.ecs.write();
            ecs.trigger(SendGamePacketEvent::new(
                bot.entity,
                ServerboundSignUpdate {
                    pos: BlockPos::new(x, y, z),
                    is_front_text: front,
                    lines,
                },
            ));
            Ok(json!({"ok": true}))
        }
        "edit_book" => {
            if policy_ops::is_c2s_blocked_for_bot(&active_worker, "other") {
                return Ok(json!({"ok": false, "blocked": "edit_book"}));
            }
            let raw_slot_u64 = params.get("slot").and_then(Value::as_u64).unwrap_or(0);
            let raw_slot = validate_u64_range(raw_slot_u64, 0, 40, "book slot")? as u32;
            let pages: Vec<String> = params
                .get("pages")
                .and_then(Value::as_array)
                .map(|a| a.iter().take(100).filter_map(Value::as_str).map(|s| s.chars().take(1024).collect()).collect())
                .unwrap_or_default();
            let title = params.get("title").and_then(Value::as_str).map(|s| s.chars().take(32).collect());
            let mut ecs = bot.ecs.write();
            let effective_slot = if raw_slot <= 8 {
                ecs.get::<Inventory>(bot.entity)
                    .map(|i| i.selected_hotbar_slot.min(8) as u32)
                    .unwrap_or(raw_slot)
            } else {
                raw_slot
            };
            ecs.trigger(SendGamePacketEvent::new(
                bot.entity,
                ServerboundEditBook {
                    slot: effective_slot,
                    pages,
                    title,
                },
            ));
            Ok(json!({"ok": true, "slot": effective_slot}))
        }
        "clip" => {
            if policy_ops::is_c2s_blocked_for_bot(&active_worker, "move_player_pos") {
                return Ok(json!({"ok": false, "blocked": "move_player_pos"}));
            }
            let dx = params.get("dx").and_then(Value::as_f64).unwrap_or(0.0);
            let dy = params.get("dy").and_then(Value::as_f64).unwrap_or(0.0);
            let dz = params.get("dz").and_then(Value::as_f64).unwrap_or(0.0);
            let (dx, dy, dz) = sanitize_clip_delta(dx, dy, dz)?;
            let segments = params.get("segments").and_then(Value::as_u64).unwrap_or(1).clamp(1, MAX_CLIP_SEGMENTS as u64) as usize;
            let on_ground = params.get("on_ground").and_then(Value::as_bool).unwrap_or(true);
            let mut ecs = bot.ecs.write();
            let start = ecs.get::<Position>(bot.entity).map(|p| **p).ok_or_else(|| anyhow::anyhow!("bot missing Position"))?;
            let pose = ecs.get::<Pose>(bot.entity).copied().unwrap_or_default();
            let dims = calculate_dimensions(EntityKind::Player, pose);
            let target = Vec3::new(start.x + dx, start.y + dy, start.z + dz);
            for i in 1..segments {
                let frac = i as f64 / segments as f64;
                let step = Vec3::new(start.x + dx * frac, start.y + dy * frac, start.z + dz * frac);
                ecs.trigger(SendGamePacketEvent::new(
                    bot.entity,
                    ServerboundMovePlayerPos {
                        pos: step,
                        flags: MoveFlags { on_ground, horizontal_collision: false },
                    },
                ));
            }
            ecs.trigger(SendGamePacketEvent::new(
                bot.entity,
                ServerboundMovePlayerPos {
                    pos: target,
                    flags: MoveFlags { on_ground, horizontal_collision: false },
                },
            ));
            if let Some(mut p) = ecs.get_mut::<Position>(bot.entity) {
                **p = target;
            }
            if let Some(mut lp) = ecs.get_mut::<LastSentPosition>(bot.entity) {
                **lp = target;
            }
            if let Some(mut phys) = ecs.get_mut::<Physics>(bot.entity) {
                phys.velocity = Vec3::ZERO;
                phys.old_position = target;
                phys.bounding_box = dims.make_bounding_box(target);
            }
            drop(ecs);
            // Reset fall distance / prev_pos / vulcan target / strafe after clip (`M2`)
            on_server_teleport(&active_worker);
            Ok(json!({"ok": true, "pos": [target.x, target.y, target.z]}))
        }
        "damage" => {
            if policy_ops::is_c2s_blocked_for_bot(&active_worker, "move_player_pos_rot")
                || policy_ops::is_c2s_blocked_for_bot(&active_worker, "move_player_pos")
            {
                return Ok(json!({"ok": false, "blocked": "move_player_pos_rot"}));
            }
            let raw_amount = params.get("amount").and_then(Value::as_f64).unwrap_or(1.0);
            ensure!(raw_amount.is_finite(), "damage amount must be finite");
            let amount = raw_amount.clamp(1.0, 20.0);
            let hops = ((amount + 3.0) / 0.0625).ceil().min(80.0) as usize;
            let mut ecs = bot.ecs.write();
            let base = ecs.get::<Position>(bot.entity).map(|p| **p).ok_or_else(|| anyhow::anyhow!("bot missing Position"))?;
            let look = ecs.get::<LookDirection>(bot.entity).copied().unwrap_or_default();
            for _ in 0..hops {
                ecs.trigger(SendGamePacketEvent::new(
                    bot.entity,
                    ServerboundMovePlayerPosRot {
                        pos: Vec3::new(base.x, base.y + 0.0625, base.z),
                        look_direction: look,
                        flags: MoveFlags { on_ground: false, horizontal_collision: false },
                    },
                ));
                ecs.trigger(SendGamePacketEvent::new(
                    bot.entity,
                    ServerboundMovePlayerPosRot {
                        pos: base,
                        look_direction: look,
                        flags: MoveFlags { on_ground: false, horizontal_collision: false },
                    },
                ));
            }
            ecs.trigger(SendGamePacketEvent::new(
                bot.entity,
                ServerboundMovePlayerPosRot {
                    pos: base,
                    look_direction: look,
                    flags: MoveFlags { on_ground: true, horizontal_collision: false },
                },
            ));
            Ok(json!({"ok": true, "hops": hops}))
        }
        other => bail!("unknown pilot_action kind {other:?}"),
    }
}

pub fn pilot_entities(params: &Value) -> Result<Value> {
    let raw_bot = params
        .get("bot")
        .or_else(|| params.get("worker"))
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("pilot_entities requires bot"))?;
    let worker = resolve_worker_name(raw_bot)?;
    let (bot, _player) = connected_live_bot(&worker)?;
    let radius = params.get("radius").and_then(Value::as_f64).unwrap_or(16.0).clamp(1.0, 64.0);
    let r2 = radius * radius;

    let mut ecs = bot.ecs.write();
    let bot_pos = ecs.get::<Position>(bot.entity).map(|p| **p).unwrap_or(Vec3::ZERO);
    let mut query = ecs.query::<(Entity, &EntityUuid, &EntityKindComponent, &Position, &LoadedBy)>();
    let mut nearby = Vec::new();
    for (ent, uuid, kind, pos, loaded_by) in query.iter(&ecs) {
        if ent == bot.entity || !loaded_by.contains(&bot.entity) {
            continue;
        }
        let dx = pos.x - bot_pos.x;
        let dy = pos.y - bot_pos.y;
        let dz = pos.z - bot_pos.z;
        if dx * dx + dy * dy + dz * dz > r2 {
            continue;
        }
        nearby.push((ent, (**uuid).to_string(), format!("{:?}", **kind), [pos.x, pos.y, pos.z]));
        if nearby.len() >= 256 {
            break;
        }
    }
    let Some(id_index) = ecs.get::<EntityIdIndex>(bot.entity) else {
        return Ok(json!({"worker": worker, "entities": []}));
    };
    let mut list = Vec::with_capacity(nearby.len());
    for (ent, uuid_s, kind_s, pos_arr) in nearby {
        let Some(wire_id) = id_index.get_by_ecs_entity(ent) else { continue };
        list.push(json!({
            "wire_id": wire_id.0,
            "uuid": uuid_s,
            "kind": kind_s,
            "pos": pos_arr,
        }));
    }
    Ok(json!({"worker": worker, "entities": list}))
}

pub fn pilot_status() -> Value {
    let active = {
        let rt = ctx().pilot_rt.lock().unwrap();
        rt.active.as_ref().map(|s| {
            (
                s.session_id,
                s.worker.clone(),
                s.started_at_ms,
                s.macro_locked,
                rt.inv_rev.get(&s.worker).copied().unwrap_or(0),
            )
        })
    };
    let Some((sid, worker, started_at_ms, macro_locked, inv_rev)) = active else {
        return json!({"active": false});
    };
    if let Ok((bot, player)) = connected_live_bot(&worker) {
        let mut snap = snapshot_bot_state(sid, &worker, &player, &bot, macro_locked, false, inv_rev);
        snap["active"] = Value::Bool(true);
        snap["started_at_ms"] = json!(started_at_ms);
        snap
    } else {
        json!({"active": true, "session_id": sid, "worker": worker, "connected": false, "macro_locked": macro_locked, "started_at_ms": started_at_ms})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walk_direction_maps_all_eight_cardinal_and_diagonal_combinations() {
        assert_eq!(walk_direction_from_keys(false, false, false, false), WalkDirection::None);
        assert_eq!(walk_direction_from_keys(true, true, false, false), WalkDirection::None);
        assert_eq!(walk_direction_from_keys(true, false, false, false), WalkDirection::Forward);
        assert_eq!(walk_direction_from_keys(false, true, false, false), WalkDirection::Backward);
        assert_eq!(walk_direction_from_keys(false, false, true, false), WalkDirection::Left);
        assert_eq!(walk_direction_from_keys(false, false, false, true), WalkDirection::Right);
        assert_eq!(walk_direction_from_keys(true, false, true, false), WalkDirection::ForwardLeft);
        assert_eq!(walk_direction_from_keys(true, false, false, true), WalkDirection::ForwardRight);
        assert_eq!(walk_direction_from_keys(false, true, true, false), WalkDirection::BackwardLeft);
        assert_eq!(walk_direction_from_keys(false, true, false, true), WalkDirection::BackwardRight);
    }

    #[test]
    fn horiz_unit_vector_matches_minecraft_yaw_and_normalizes_diagonals() {
        let (dx, dz) = horiz_unit_from_keys(0.0, true, false, false, false);
        assert!(dx.abs() < 1e-6 && (dz - 1.0).abs() < 1e-6);
        let (dx, dz) = horiz_unit_from_keys(90.0, true, false, false, false);
        assert!((dx + 1.0).abs() < 1e-6 && dz.abs() < 1e-6);
        let (dx, dz) = horiz_unit_from_keys(0.0, true, false, true, false);
        let mag = (dx * dx + dz * dz).sqrt();
        assert!((mag - 1.0).abs() < 1e-6);
        assert_eq!(horiz_unit_from_keys(45.0, false, false, false, false), (0.0, 0.0));
    }

    #[test]
    fn nofall_thresholds_bucket_packets_and_spoof_gates_match_specs() {
        assert_eq!(nofall_threshold("Place", "BeforeDeath", 20.0), 3.0);
        assert_eq!(nofall_threshold("AirPlace", "BeforeDamage", 20.0), 2.0);
        assert_eq!(nofall_threshold("AirPlace", "BeforeDeath", 14.0), 14.0);
        assert_eq!(nofall_threshold("AirPlace", "BeforeDeath", 1.0), 2.0);
        assert!(nofall_uses_air_item_packet(ItemKind::WaterBucket));
        assert!(!nofall_uses_air_item_packet(ItemKind::PowderSnowBucket));
        assert!(!nofall_uses_air_item_packet(ItemKind::HayBlock));

        let mut mods = PilotModuleParams {
            no_fall_enabled: true,
            no_fall_mode: "Packet".into(),
            no_fall_pause_on_mace: true,
            ..Default::default()
        };
        assert!(should_spoof_nofall_packet(&mods, false, false, false, false, -0.6));
        assert!(!should_spoof_nofall_packet(&mods, false, false, false, true, -0.6));
        assert!(!should_spoof_nofall_packet(&mods, true, false, false, false, -0.6));
        assert!(!should_spoof_nofall_packet(&mods, false, true, false, false, -0.6));
        assert!(!should_spoof_nofall_packet(&mods, false, false, true, false, -0.6));
        assert!(!should_spoof_nofall_packet(&mods, false, false, false, false, -0.2));
        mods.flight_enabled = true;
        assert!(should_spoof_nofall_packet(&mods, false, false, false, false, 0.0));
    }

    #[test]
    fn elytra_threshold_clip_bounds_and_u64_range_validate_strictly() {
        assert_eq!(elytra_min_remaining_durability(432), 44);
        assert_eq!(elytra_min_remaining_durability(200), 40);
        assert!(sanitize_clip_delta(10.0, 0.0, -5.0).is_ok());
        assert!(sanitize_clip_delta(33.0, 0.0, 0.0).is_err());
        assert!(sanitize_clip_delta(0.0, 201.0, 0.0).is_err());
        assert!(sanitize_clip_delta(f64::NAN, 0.0, 0.0).is_err());
        assert!(sanitize_clip_delta(f64::INFINITY, 0.0, 0.0).is_err());
        // Prevents truncation wrap e.g. 256u64 as u8 == 0 (`L1`)
        assert!(validate_u64_range(256, 0, 8, "slot").is_err());
        assert!(validate_u64_range(8, 0, 8, "slot").is_ok());
    }

    #[test]
    fn pilot_session_has_independent_normal_and_packet_antikick_counters_and_unique_ids() {
        let s1 = PilotSession::new("bot1".into(), 0);
        let s2 = PilotSession::new("bot1".into(), 0);
        assert_ne!(s1.session_id, s2.session_id);
        assert_eq!(s1.vulcan_last_inv_rev, None);
        assert_eq!(s1.normal_antikick_delay_ticks, 20);
        assert_eq!(s1.packet_antikick_delay_ticks, 20);
    }
}
