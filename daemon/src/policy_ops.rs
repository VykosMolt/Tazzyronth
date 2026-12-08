//! Phase 5 Automation Policies & Human-in-the-Loop Inspection:
//! - Auto-Login & Auto-Register (with live `login_prompt` push event for missing/wrong passwords)
//! - Auto-Accept (TPA & Trade) + up to 6 Custom Chat Responders
//! - Per-Profile Packet Policy (`gravity`, `auto_position`, `auto_look`, `auto_swing`, C2S/S2C allow/block telemetry)
//! - 6 Customizable Quick Action Bursts
//! - Human-in-the-Loop Map Frame & Verification Prompt Viewer (strictly display-only; no automated solving or clicking)

use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use azalea::{
    BlockPos, Client, ClientMovementState, FormattedText,
    chat::click_event::ClickEvent,
    client_inventory::{ClientsideCloseContainerEvent, CloseContainerEvent},
    core::direction::Direction,
    entity::{Jumping, LastSentPosition, LookDirection, Physics, Position, inventory::Inventory},
    interact::SwingArmEvent,
    movement::LastSentLookDirection,
    packet::game::SendGamePacketEvent,
    protocol::packets::game::{
        ClientboundGamePacket, ClientboundMapItemData, ServerboundGamePacket, ServerboundPlayerAction,
        s_player_action::Action as PlayerAction,
    },
    registry::item::ItemStack,
};
use base64::Engine as _;
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::sleep;

use crate::{
    accounts::{AccountSecret, now_ms},
    fleet::{ctx, data_dir, try_with_worker},
    ipc::emit_if_ready,
    vault::{decrypt_secret, encrypt_secret},
};

pub const MAX_RESPONDERS: usize = 6;
pub const MAX_QUICK_ACTIONS: usize = 6;
pub const MAX_QUICK_ACTION_STEPS: usize = 16;
const MAX_MAPS_PER_WORKER: usize = 2;
const MAX_TOTAL_MAPS: usize = 64;
const MAX_MAP_DECORATIONS: usize = 64;
const MAX_VERIFICATION_PROMPTS: usize = 32;
const MAX_REGEX_CACHE: usize = 64;
const MAP_EVENT_MIN_INTERVAL_MS: i64 = 250;

/// Protocol-critical C2S packets that can never be blocked by a user's packet policy.
pub const PROTOCOL_CRITICAL_C2S: &[&str] = &[
    "keep_alive",
    "accept_teleportation",
    "pong",
    "client_information",
    "player_loaded",
    "custom_payload",
    "chunk_batch_received",
    "client_tick_end",
    "configuration_acknowledged",
    "resource_pack",
];

// ---- Config Models ----

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AutoLoginConfig {
    pub enabled: bool,
    pub auto_register: bool,
    pub login_command: String,
    pub register_command: String,
    pub login_patterns: Vec<String>,
    pub register_patterns: Vec<String>,
    pub success_patterns: Vec<String>,
    pub wrong_password_patterns: Vec<String>,
    pub delay_ms: u64,
    pub cooldown_ms: u64,
    pub post_login_command: String,
}

impl Default for AutoLoginConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            auto_register: false,
            login_command: "/login {password}".into(),
            register_command: "/register {password} {password}".into(),
            login_patterns: vec![
                "/login".into(),
                "please login".into(),
                "log in with".into(),
                "enter your password".into(),
                "type /l ".into(),
            ],
            register_patterns: vec![
                "/register".into(),
                "please register".into(),
                "create an account".into(),
                "type /reg ".into(),
            ],
            success_patterns: vec![
                "successfully logged".into(),
                "logged in".into(),
                "welcome back".into(),
                "successfully registered".into(),
            ],
            wrong_password_patterns: vec![
                "wrong password".into(),
                "incorrect password".into(),
                "invalid password".into(),
            ],
            delay_ms: 800,
            cooldown_ms: 8_000,
            post_login_command: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ChatResponder {
    pub name: String,
    pub enabled: bool,
    pub pattern: String,
    pub regex: bool,
    pub ignore_case: bool,
    pub reply: String,
    pub delay_ms: u64,
    pub cooldown_ms: u64,
    pub armed_only: bool,
}

impl Default for ChatResponder {
    fn default() -> Self {
        Self {
            name: String::new(),
            enabled: false,
            pattern: String::new(),
            regex: false,
            ignore_case: true,
            reply: String::new(),
            delay_ms: 500,
            cooldown_ms: 5_000,
            armed_only: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AutoAcceptConfig {
    pub tpa_enabled: bool,
    pub tpa_armed_only: bool,
    pub tpa_arm_secs: u64,
    pub tpa_reply: String,
    pub tpa_patterns: Vec<String>,
    pub tpa_delay_ms: u64,
    pub trade_enabled: bool,
    pub trade_armed_only: bool,
    pub trade_arm_secs: u64,
    pub trade_reply: String,
    pub trade_patterns: Vec<String>,
    pub trade_delay_ms: u64,
    pub allow_fleet_only: bool,
    pub whitelist: Vec<String>,
    pub responders: Vec<ChatResponder>,
    pub auto_login: AutoLoginConfig,
}

impl Default for AutoAcceptConfig {
    fn default() -> Self {
        Self {
            tpa_enabled: false,
            tpa_armed_only: true,
            tpa_arm_secs: 60,
            tpa_reply: "/tpaccept {name}".into(),
            tpa_patterns: vec![
                "has requested to teleport to you".into(),
                "wants to teleport to you".into(),
                "requested that you teleport".into(),
                "sent you a teleport request".into(),
            ],
            tpa_delay_ms: 400,
            trade_enabled: false,
            trade_armed_only: true,
            trade_arm_secs: 60,
            trade_reply: "/trade accept {name}".into(),
            trade_patterns: vec![
                "has sent you a trade request".into(),
                "wants to trade with you".into(),
                "trade request from".into(),
            ],
            trade_delay_ms: 400,
            allow_fleet_only: true,
            whitelist: Vec::new(),
            responders: Vec::new(),
            auto_login: AutoLoginConfig::default(),
        }
    }
}

impl AutoAcceptConfig {
    pub fn from_profile_json(raw: &str, profile_auto_login_enabled: bool) -> Self {
        let mut cfg: Self = serde_json::from_str(raw).unwrap_or_default();
        if profile_auto_login_enabled {
            cfg.auto_login.enabled = true;
        }
        cfg.sanitize();
        cfg
    }

    pub fn sanitize(&mut self) {
        self.tpa_arm_secs = self.tpa_arm_secs.clamp(5, 3600);
        self.trade_arm_secs = self.trade_arm_secs.clamp(5, 3600);
        self.tpa_delay_ms = self.tpa_delay_ms.clamp(0, 15_000);
        self.trade_delay_ms = self.trade_delay_ms.clamp(0, 15_000);
        self.auto_login.delay_ms = self.auto_login.delay_ms.clamp(100, 15_000);
        self.auto_login.cooldown_ms = self.auto_login.cooldown_ms.clamp(1_000, 120_000);
        self.responders.truncate(MAX_RESPONDERS);
        for r in &mut self.responders {
            r.delay_ms = r.delay_ms.clamp(0, 15_000);
            r.cooldown_ms = r.cooldown_ms.clamp(500, 300_000);
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PacketPolicyConfig {
    pub gravity: bool,
    pub auto_position: bool,
    pub auto_look: bool,
    pub auto_swing: bool,
    pub auto_swing_interval_ticks: u32,
    pub c2s_blocked: Vec<String>,
    pub s2c_ignored: Vec<String>,
}

impl Default for PacketPolicyConfig {
    fn default() -> Self {
        Self {
            gravity: true,
            auto_position: true,
            auto_look: true,
            auto_swing: false,
            auto_swing_interval_ticks: 20,
            c2s_blocked: Vec::new(),
            s2c_ignored: Vec::new(),
        }
    }
}

impl PacketPolicyConfig {
    pub fn from_profile_json(raw: &str) -> Self {
        let mut cfg: Self = serde_json::from_str(raw).unwrap_or_default();
        cfg.sanitize();
        cfg
    }

    pub fn sanitize(&mut self) {
        self.auto_swing_interval_ticks = self.auto_swing_interval_ticks.clamp(5, 1200);
        let mut seen = HashSet::new();
        self.c2s_blocked = self
            .c2s_blocked
            .iter()
            .map(|s| normalize_packet_name(s))
            .filter(|s| !s.is_empty() && !is_protocol_critical_c2s(s) && seen.insert(s.clone()))
            .collect();
        seen.clear();
        self.s2c_ignored = self
            .s2c_ignored
            .iter()
            .map(|s| normalize_packet_name(s))
            .filter(|s| !s.is_empty() && seen.insert(s.clone()))
            .collect();
    }

    pub fn is_c2s_blocked(&self, packet_name: &str) -> bool {
        let norm = normalize_packet_name(packet_name);
        if is_protocol_critical_c2s(&norm) {
            return false;
        }
        self.c2s_blocked.iter().any(|p| p == &norm)
    }

    pub fn is_s2c_ignored(&self, packet_name: &str) -> bool {
        let norm = normalize_packet_name(packet_name);
        self.s2c_ignored.iter().any(|p| p == &norm)
    }
}

pub fn normalize_packet_name(raw: &str) -> String {
    let trimmed = raw
        .trim()
        .trim_start_matches("Serverbound")
        .trim_start_matches("Clientbound")
        .trim_start_matches("c2s_")
        .trim_start_matches("s2c_");
    let mut out = String::with_capacity(trimmed.len() + 4);
    let mut prev_lower = false;
    for c in trimmed.chars() {
        if c == '-' || c == ' ' || c == '_' {
            if !out.ends_with('_') && !out.is_empty() {
                out.push('_');
            }
            prev_lower = false;
        } else if c.is_ascii_uppercase() {
            if prev_lower && !out.ends_with('_') {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
            prev_lower = false;
        } else {
            out.push(c.to_ascii_lowercase());
            prev_lower = c.is_ascii_alphanumeric();
        }
    }
    out.trim_matches('_').to_string()
}

pub fn is_protocol_critical_c2s(norm: &str) -> bool {
    PROTOCOL_CRITICAL_C2S.contains(&norm)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct QuickActionStep {
    pub kind: String,
    pub arg: String,
    pub value: i64,
}

impl Default for QuickActionStep {
    fn default() -> Self {
        Self { kind: "command".into(), arg: String::new(), value: 0 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct QuickActionSlot {
    pub id: u8,
    pub label: String,
    pub target: String,
    pub steps: Vec<QuickActionStep>,
}

impl Default for QuickActionSlot {
    fn default() -> Self {
        Self { id: 0, label: String::new(), target: "selected".into(), steps: Vec::new() }
    }
}

pub fn parse_quick_actions(raw: &str) -> Vec<QuickActionSlot> {
    let mut slots: Vec<QuickActionSlot> = serde_json::from_str(raw).unwrap_or_default();
    slots.truncate(MAX_QUICK_ACTIONS);
    for (idx, s) in slots.iter_mut().enumerate() {
        s.id = idx as u8;
        s.steps.truncate(MAX_QUICK_ACTION_STEPS);
        if !matches!(s.target.as_str(), "selected" | "all" | "focused") {
            s.target = "selected".into();
        }
    }
    slots
}

// ---- Runtime State ----

#[derive(Debug, Clone, Serialize)]
pub struct PendingLoginPrompt {
    pub worker: String,
    pub username: String,
    pub account_id: Option<String>,
    pub profile_id: Option<String>,
    pub kind: String,
    pub prompt_line: String,
    pub ts_ms: i64,
}

#[derive(Debug, Clone, Default)]
pub struct BotPacketStats {
    pub c2s_sent: u64,
    pub c2s_policy_blocked: u64,
    pub s2c_received: u64,
    pub s2c_ignored: u64,
    pub auto_swing_ticks: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct MapDecorationSnap {
    pub kind: String,
    pub x: i8,
    pub y: i8,
    pub rot: i8,
    pub name: Option<String>,
}

#[derive(Debug, Clone)]
pub struct BotMapFrame {
    pub worker: String,
    pub map_id: u32,
    pub scale: u8,
    pub locked: bool,
    pub colors: Vec<u8>,
    pub decorations: Vec<MapDecorationSnap>,
    pub updated_at_ms: i64,
    pub last_emitted_ms: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ClickableOption {
    pub label: String,
    pub action: String,
    pub value: String,
    pub color: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct VerificationPrompt {
    pub worker: String,
    pub line: String,
    pub clickable_options: Vec<ClickableOption>,
    pub ts_ms: i64,
}

#[derive(Default)]
pub struct PolicyRuntime {
    pub tpa_armed_until: Option<Instant>,
    pub trade_armed_until: Option<Instant>,
    pub responders_armed_until: Option<Instant>,
    pub pending_login_prompts: HashMap<String, PendingLoginPrompt>,
    pub override_passwords: HashMap<String, String>,
    pub authenticated_sessions: HashSet<String>,
    pub login_cooldowns: HashMap<String, Instant>,
    pub responder_cooldowns: HashMap<(String, String), Instant>,
    pub bot_policy_cache: HashMap<String, PacketPolicyConfig>,
    pub bot_captcha_enabled: HashMap<String, bool>,
    pub packet_stats: HashMap<String, BotPacketStats>,
    pub maps: HashMap<(String, u32), BotMapFrame>,
    pub verification_prompts: HashMap<String, VerificationPrompt>,
    pub regex_cache: HashMap<(String, bool), Option<Regex>>,
}

fn zeroize_string(mut s: String) {
    // SAFETY: Overwriting bytes with zeros preserves valid UTF-8 and clears plaintext secrets from RAM.
    unsafe {
        for b in s.as_bytes_mut() {
            std::ptr::write_volatile(b, 0);
        }
    }
    s.clear();
}

/// Clear transient authentication prompts, plaintext override passwords, and stale cooldowns on disconnect.
pub fn on_bot_disconnected(worker: &str) {
    let mut rt = ctx().policy_rt.lock().unwrap();
    rt.pending_login_prompts.remove(worker);
    if let Some(pw) = rt.override_passwords.remove(worker) {
        zeroize_string(pw);
    }
    rt.authenticated_sessions.remove(worker);
    rt.login_cooldowns.remove(worker);
    rt.responder_cooldowns.retain(|(w, _), _| w != worker);
}

impl PolicyRuntime {
    pub fn is_tpa_armed(&self, now: Instant) -> bool {
        self.tpa_armed_until.is_some_and(|t| t > now)
    }

    pub fn is_trade_armed(&self, now: Instant) -> bool {
        self.trade_armed_until.is_some_and(|t| t > now)
    }

    pub fn is_responders_armed(&self, now: Instant) -> bool {
        self.responders_armed_until.is_some_and(|t| t > now)
    }
}

// ---- Map Color Palette (MC 26.3 Vanilla MapColor) ----

/// Vanilla Minecraft MapColor base RGB values (IDs 0..=61).
/// Each byte `idx` in `ClientboundMapItemData` encodes `(base_id << 2) | shade`.
const MAP_BASE_RGB: &[(u8, u8, u8)] = &[
    (0, 0, 0),       // 0 NONE (transparent)
    (127, 178, 56),  // 1 GRASS
    (247, 233, 163), // 2 SAND
    (199, 199, 199), // 3 WOOL
    (255, 0, 0),     // 4 FIRE
    (160, 160, 255), // 5 ICE
    (167, 167, 167), // 6 METAL
    (0, 124, 0),     // 7 PLANT
    (255, 255, 255), // 8 SNOW
    (164, 168, 184), // 9 CLAY
    (151, 109, 77),  // 10 DIRT
    (112, 112, 112), // 11 STONE
    (64, 64, 255),   // 12 WATER
    (143, 119, 72),  // 13 WOOD
    (255, 252, 245), // 14 QUARTZ
    (216, 127, 51),  // 15 COLOR_ORANGE
    (178, 76, 216),  // 16 COLOR_MAGENTA
    (102, 153, 216), // 17 COLOR_LIGHT_BLUE
    (229, 229, 51),  // 18 COLOR_YELLOW
    (127, 204, 25),  // 19 COLOR_LIGHT_GREEN
    (242, 127, 165), // 20 COLOR_PINK
    (76, 76, 76),    // 21 COLOR_GRAY
    (153, 153, 153), // 22 COLOR_LIGHT_GRAY
    (76, 127, 153),  // 23 COLOR_CYAN
    (127, 63, 178),  // 24 COLOR_PURPLE
    (51, 76, 178),   // 25 COLOR_BLUE
    (102, 76, 51),   // 26 COLOR_BROWN
    (102, 127, 51),  // 27 COLOR_GREEN
    (153, 51, 51),   // 28 COLOR_RED
    (25, 25, 25),    // 29 COLOR_BLACK
    (250, 238, 77),  // 30 GOLD
    (92, 219, 213),  // 31 DIAMOND
    (74, 128, 255),  // 32 LAPIS
    (0, 217, 58),    // 33 EMERALD
    (129, 86, 49),   // 34 PODZOL
    (112, 2, 0),     // 35 NETHER
    (209, 177, 161), // 36 TERRACOTTA_WHITE
    (159, 82, 36),   // 37 TERRACOTTA_ORANGE
    (149, 87, 108),  // 38 TERRACOTTA_MAGENTA
    (112, 108, 138), // 39 TERRACOTTA_LIGHT_BLUE
    (186, 133, 36),  // 40 TERRACOTTA_YELLOW
    (103, 117, 53),  // 41 TERRACOTTA_LIGHT_GREEN
    (160, 77, 78),   // 42 TERRACOTTA_PINK
    (57, 41, 35),    // 43 TERRACOTTA_GRAY
    (135, 107, 98),  // 44 TERRACOTTA_LIGHT_GRAY
    (87, 92, 92),    // 45 TERRACOTTA_CYAN
    (122, 73, 88),   // 46 TERRACOTTA_PURPLE
    (76, 62, 92),    // 47 TERRACOTTA_BLUE
    (76, 50, 35),    // 48 TERRACOTTA_BROWN
    (76, 82, 42),    // 49 TERRACOTTA_GREEN
    (142, 60, 46),   // 50 TERRACOTTA_RED
    (37, 22, 16),    // 51 TERRACOTTA_BLACK
    (189, 48, 49),   // 52 CRIMSON_NYLIUM
    (148, 63, 97),   // 53 CRIMSON_STEM
    (92, 25, 29),    // 54 CRIMSON_HYPHAE
    (22, 126, 134),  // 55 WARPED_NYLIUM
    (58, 142, 140),  // 56 WARPED_STEM
    (86, 44, 62),    // 57 WARPED_HYPHAE
    (20, 180, 133),  // 58 WARPED_WART_BLOCK
    (100, 100, 100), // 59 DEEPSLATE
    (216, 175, 147), // 60 RAW_IRON
    (127, 167, 150), // 61 GLOW_LICHEN
];

pub fn map_color_index_to_argb(index: u8) -> u32 {
    let base_id = (index >> 2) as usize;
    if base_id == 0 || base_id >= MAP_BASE_RGB.len() {
        return 0x0000_0000;
    }
    let mult: u32 = match index & 3 {
        0 => 180,
        1 => 220,
        2 => 255,
        _ => 135,
    };
    let (r, g, b) = MAP_BASE_RGB[base_id];
    let r = ((r as u32 * mult) / 255) & 0xFF;
    let g = ((g as u32 * mult) / 255) & 0xFF;
    let b = ((b as u32 * mult) / 255) & 0xFF;
    0xFF00_0000 | (r << 16) | (g << 8) | b
}

pub fn apply_map_patch(canvas: &mut [u8], start_x: u8, start_y: u8, width: u8, height: u8, patch: &[u8]) {
    if canvas.len() != 128 * 128 {
        return;
    }
    let sx = start_x as usize;
    let sy = start_y as usize;
    let w = width as usize;
    let h = height as usize;
    for dy in 0..h {
        let y = sy + dy;
        if y >= 128 {
            break;
        }
        for dx in 0..w {
            let x = sx + dx;
            if x >= 128 {
                break;
            }
            let src = dy * w + dx;
            if let Some(&color) = patch.get(src) {
                canvas[y * 128 + x] = color;
            }
        }
    }
}

// ---- Packet Classification & Policy Enforcement ----

pub fn c2s_packet_kind(p: &ServerboundGamePacket) -> &'static str {
    match p {
        ServerboundGamePacket::KeepAlive(_) => "keep_alive",
        ServerboundGamePacket::AcceptTeleportation(_) => "accept_teleportation",
        ServerboundGamePacket::Pong(_) => "pong",
        ServerboundGamePacket::ClientInformation(_) => "client_information",
        ServerboundGamePacket::PlayerLoaded(_) => "player_loaded",
        ServerboundGamePacket::CustomPayload(_) => "custom_payload",
        ServerboundGamePacket::ChunkBatchReceived(_) => "chunk_batch_received",
        ServerboundGamePacket::ClientTickEnd(_) => "client_tick_end",
        ServerboundGamePacket::ConfigurationAcknowledged(_) => "configuration_acknowledged",
        ServerboundGamePacket::ResourcePack(_) => "resource_pack",
        ServerboundGamePacket::MovePlayerPos(_) => "move_player_pos",
        ServerboundGamePacket::MovePlayerPosRot(_) => "move_player_pos_rot",
        ServerboundGamePacket::MovePlayerRot(_) => "move_player_rot",
        ServerboundGamePacket::MovePlayerStatusOnly(_) => "move_player_status",
        ServerboundGamePacket::PlayerInput(_) => "player_input",
        ServerboundGamePacket::Punch(_) => "swing",
        ServerboundGamePacket::Chat(_) => "chat",
        ServerboundGamePacket::ChatCommand(_) | ServerboundGamePacket::ChatCommandSigned(_) => "chat_command",
        ServerboundGamePacket::ContainerClick(_) => "container_click",
        ServerboundGamePacket::ContainerClose(_) => "container_close",
        ServerboundGamePacket::UseItem(_) => "use_item",
        ServerboundGamePacket::UseItemOn(_) => "use_item_on",
        ServerboundGamePacket::Interact(_) | ServerboundGamePacket::Attack(_) => "interact",
        ServerboundGamePacket::PlayerAction(_) => "player_action",
        ServerboundGamePacket::SetCarriedItem(_) => "set_carried_item",
        _ => "other",
    }
}

pub fn s2c_packet_kind(p: &ClientboundGamePacket) -> &'static str {
    match p {
        ClientboundGamePacket::KeepAlive(_) => "keep_alive",
        ClientboundGamePacket::LevelChunkWithLight(_) => "level_chunk",
        ClientboundGamePacket::LightUpdate(_) => "light_update",
        ClientboundGamePacket::SystemChat(_) | ClientboundGamePacket::PlayerChat(_) | ClientboundGamePacket::DisguisedChat(_) => "chat",
        ClientboundGamePacket::OpenScreen(_) => "open_screen",
        ClientboundGamePacket::ContainerSetContent(_) => "container_set_content",
        ClientboundGamePacket::ContainerSetSlot(_) => "container_set_slot",
        ClientboundGamePacket::ContainerClose(_) => "container_close",
        ClientboundGamePacket::MapItemData(_) => "map_item_data",
        ClientboundGamePacket::MoveEntityPos(_) | ClientboundGamePacket::MoveEntityPosRot(_) | ClientboundGamePacket::MoveEntityRot(_) => "entity_move",
        ClientboundGamePacket::SetEntityData(_) => "entity_data",
        ClientboundGamePacket::LevelParticles(_) => "particles",
        ClientboundGamePacket::Sound(_) | ClientboundGamePacket::SoundEntity(_) => "sound",
        _ => "other",
    }
}

pub fn refresh_bot_policy_cache(worker: &str) {
    let prof = resolve_profile_for_worker(worker);
    let (cfg, captcha_enabled) = match prof {
        Some(p) => (PacketPolicyConfig::from_profile_json(&p.packet_policy_json), p.captcha_enabled),
        None => (PacketPolicyConfig::default(), true),
    };
    let mut rt = ctx().policy_rt.lock().unwrap();
    rt.bot_policy_cache.insert(worker.to_string(), cfg);
    rt.bot_captcha_enabled.insert(worker.to_string(), captcha_enabled);
}

pub fn refresh_all_policy_caches() {
    let dyn_ids: Vec<String> = ctx().dyn_bots.lock().unwrap().keys().cloned().collect();
    for id in dyn_ids {
        refresh_bot_policy_cache(&id);
    }
}

pub fn is_c2s_blocked_for_bot(worker: &str, kind: &str) -> bool {
    ctx()
        .policy_rt
        .lock()
        .unwrap()
        .bot_policy_cache
        .get(worker)
        .is_some_and(|cfg| cfg.is_c2s_blocked(kind))
}

pub fn is_auto_position_enabled(worker: &str) -> bool {
    ctx()
        .policy_rt
        .lock()
        .unwrap()
        .bot_policy_cache
        .get(worker)
        .is_none_or(|cfg| cfg.auto_position)
}

/// Called from `fleet::StampPlugin` every `GameTick` BEFORE `PhysicsSystems`.
/// Zeroes vertical velocity when `gravity` is disabled without spoofing `on_ground = true` in mid-air.
pub fn apply_gravity_policy_tick(worker: &str, physics: &mut Physics) {
    let gravity_on = ctx()
        .policy_rt
        .lock()
        .unwrap()
        .bot_policy_cache
        .get(worker)
        .is_none_or(|p| p.gravity);
    if !gravity_on {
        physics.velocity.y = 0.0;
    }
}

pub fn note_c2s_sent(worker: &str, p: &ServerboundGamePacket) {
    let kind = c2s_packet_kind(p);
    let mut rt = ctx().policy_rt.lock().unwrap();
    let blocked = rt.bot_policy_cache.get(worker).is_some_and(|cfg| cfg.is_c2s_blocked(kind));
    let stats = rt.packet_stats.entry(worker.to_string()).or_default();
    stats.c2s_sent = stats.c2s_sent.saturating_add(1);
    if blocked {
        stats.c2s_policy_blocked = stats.c2s_policy_blocked.saturating_add(1);
    }
}

pub fn note_s2c_received(worker: &str, p: &ClientboundGamePacket) {
    let kind = s2c_packet_kind(p);
    let mut rt = ctx().policy_rt.lock().unwrap();
    let ignored = rt.bot_policy_cache.get(worker).is_some_and(|cfg| cfg.is_s2c_ignored(kind));
    let stats = rt.packet_stats.entry(worker.to_string()).or_default();
    stats.s2c_received = stats.s2c_received.saturating_add(1);
    if ignored {
        stats.s2c_ignored = stats.s2c_ignored.saturating_add(1);
    }
}

/// Called from `fleet::StampPlugin` every `GameTick` after `PhysicsSystems` and before `send_position`.
#[allow(clippy::type_complexity, clippy::too_many_arguments)]
pub fn apply_packet_policy_tick(
    entity: azalea::ecs::prelude::Entity,
    worker: &str,
    pos: &Position,
    dir: &LookDirection,
    movement: &mut ClientMovementState,
    physics: &mut Physics,
    last_pos: &mut LastSentPosition,
    last_dir: &mut LastSentLookDirection,
    commands: &mut azalea::ecs::prelude::Commands,
) {
    let mut rt = ctx().policy_rt.lock().unwrap();
    let Some(policy) = rt.bot_policy_cache.get(worker).cloned() else {
        return;
    };
    if !policy.gravity {
        physics.velocity.y = 0.0;
    }
    let block_pos_rot = policy.is_c2s_blocked("move_player_pos_rot");
    if !policy.auto_position || policy.is_c2s_blocked("move_player_pos") || block_pos_rot {
        **last_pos = **pos;
        movement.position_remainder = 0;
    }
    if !policy.auto_position || policy.is_c2s_blocked("move_player_status") || block_pos_rot {
        physics.set_last_on_ground(physics.on_ground());
    }
    if !policy.auto_look || policy.is_c2s_blocked("move_player_rot") || block_pos_rot {
        last_dir.x_rot = dir.x_rot();
        last_dir.y_rot = dir.y_rot();
    }
    if policy.auto_swing && !policy.is_c2s_blocked("swing") {
        let stats = rt.packet_stats.entry(worker.to_string()).or_default();
        stats.auto_swing_ticks = stats.auto_swing_ticks.saturating_add(1);
        if stats.auto_swing_ticks >= policy.auto_swing_interval_ticks {
            stats.auto_swing_ticks = 0;
            commands.trigger(SwingArmEvent { entity });
        }
    }
}

// ---- Map & Verification Prompt Viewer (Human-in-the-Loop, Display-Only) ----

pub fn on_map_item_data(worker: &str, p: &ClientboundMapItemData) {
    let now = now_ms();
    let should_emit = {
        let mut rt = ctx().policy_rt.lock().unwrap();
        if !rt.bot_captcha_enabled.get(worker).copied().unwrap_or(true) {
            return;
        }
        let key = (worker.to_string(), p.map_id);
        if !rt.maps.contains_key(&key) {
            // Cap per-worker and total cached maps to keep RAM bounded.
            let worker_maps: Vec<((String, u32), i64)> = rt
                .maps
                .iter()
                .filter(|((w, _), _)| w == worker)
                .map(|(k, v)| (k.clone(), v.updated_at_ms))
                .collect();
            if worker_maps.len() >= MAX_MAPS_PER_WORKER
                && let Some((oldest_key, _)) = worker_maps.into_iter().min_by_key(|(_, ts)| *ts)
            {
                rt.maps.remove(&oldest_key);
            }
            if rt.maps.len() >= MAX_TOTAL_MAPS
                && let Some(oldest_key) = rt.maps.iter().min_by_key(|(_, v)| v.updated_at_ms).map(|(k, _)| k.clone())
            {
                rt.maps.remove(&oldest_key);
            }
        }
        let frame = rt.maps.entry(key).or_insert_with(|| BotMapFrame {
            worker: worker.to_string(),
            map_id: p.map_id,
            scale: p.scale,
            locked: p.locked,
            colors: vec![0u8; 128 * 128],
            decorations: Vec::new(),
            updated_at_ms: now,
            last_emitted_ms: 0,
        });
        frame.scale = p.scale;
        frame.locked = p.locked;
        frame.updated_at_ms = now;
        if let Some(ref decs) = p.decorations {
            frame.decorations = decs
                .iter()
                .take(MAX_MAP_DECORATIONS)
                .map(|d| MapDecorationSnap {
                    kind: format!("{:?}", d.decoration_type),
                    x: d.x,
                    y: d.y,
                    rot: d.rot,
                    name: d.name.as_ref().map(ToString::to_string),
                })
                .collect();
        }
        if let Some(ref patch) = p.color_patch.0 {
            apply_map_patch(&mut frame.colors, patch.start_x, patch.start_y, patch.width, patch.height, &patch.map_colors);
        }
        if now - frame.last_emitted_ms >= MAP_EVENT_MIN_INTERVAL_MS {
            frame.last_emitted_ms = now;
            true
        } else {
            false
        }
    };
    if should_emit {
        emit_if_ready(
            "map_frame",
            json!({
                "worker": worker,
                "map_id": p.map_id,
                "scale": p.scale,
                "locked": p.locked,
                "updated_at_ms": now,
            }),
        );
    }
}

pub fn extract_clickable_options(ft: &FormattedText) -> Vec<ClickableOption> {
    let mut out = Vec::new();
    collect_clickables(ft, &mut out, 0);
    out
}

fn collect_clickables(ft: &FormattedText, out: &mut Vec<ClickableOption>, depth: usize) {
    if depth > 16 || out.len() >= 12 {
        return;
    }
    let base = ft.get_base();
    if let Some(ref ev) = base.style.click_event {
        let label = ft.to_string().trim().to_string();
        let color = base.style.color.as_ref().map(ToString::to_string);
        match ev {
            ClickEvent::RunCommand { command } => out.push(ClickableOption {
                label: if label.is_empty() { command.clone() } else { label },
                action: "run_command".into(),
                value: command.clone(),
                color,
            }),
            ClickEvent::SuggestCommand { command } => out.push(ClickableOption {
                label: if label.is_empty() { command.clone() } else { label },
                action: "suggest_command".into(),
                value: command.clone(),
                color,
            }),
            _ => {}
        }
    }
    for sib in &base.siblings {
        collect_clickables(sib, out, depth + 1);
    }
}

fn looks_like_verification_prompt(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    const KEYWORDS: &[&str] = &[
        "captcha",
        "anti-bot",
        "antibot",
        "verify you are",
        "prove you are",
        "human verification",
        "complete the verification",
        "type the code on the map",
    ];
    KEYWORDS.iter().any(|kw| lower.contains(kw))
}

// ---- Chat Engine: Auto-Login, Auto-Accept (TPA/Trade), 6 Custom Responders, Verification Capture ----

fn resolve_profile_for_worker(worker: &str) -> Option<crate::db::MultiProfileRow> {
    let profile_id = ctx().dyn_bots.lock().unwrap().get(worker).and_then(|s| s.profile_id.clone())?;
    ctx().db.get_multi_profile(&profile_id)
}

fn resolve_bot_password(worker: &str, profile: &crate::db::MultiProfileRow) -> Option<String> {
    if let Some(pw) = ctx().policy_rt.lock().unwrap().override_passwords.get(worker).cloned()
        && !pw.is_empty()
    {
        return Some(pw);
    }
    let account_id = ctx().dyn_bots.lock().unwrap().get(worker).map(|s| s.account_id.clone());
    if let Some(acc_id) = account_id
        && let Some(row) = ctx().db.get_vault_account(&acc_id)
        && let Ok(sec) = AccountSecret::unseal(&data_dir(), row.secret_enc.as_deref())
        && let Some(pw) = sec.authme_password
        && !pw.trim().is_empty()
    {
        return Some(pw);
    }
    if let Some(ref enc) = profile.auto_login_password_enc
        && !enc.is_empty()
        && let Ok(raw) = decrypt_secret(&data_dir(), enc)
        && let Ok(pw) = String::from_utf8(raw)
        && !pw.trim().is_empty()
    {
        return Some(pw);
    }
    None
}

/// Extract the most likely Minecraft username from a TPA / Trade / chat request line.
pub fn extract_player_name(line: &str) -> Option<String> {
    let cleaned = strip_formatting_codes(line);
    let lower = cleaned.to_ascii_lowercase();
    // Pattern 1: "... from <name>"
    if let Some(idx) = lower.rfind(" from ") {
        let rest = cleaned[idx + 6..].trim();
        if let Some(tok) = rest.split_whitespace().next() {
            let cand = tok.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_');
            if is_valid_mc_name(cand) {
                return Some(cand.to_string());
            }
        }
    }
    // Pattern 2: "[Rank] <name> has requested..." / "<name> wants to..."
    for marker in [" has requested", " wants to", " requested ", " has sent you", " sent you"] {
        if let Some(idx) = lower.find(marker) {
            let prefix = cleaned[..idx].trim();
            for tok in prefix.split_whitespace().rev() {
                let cand = tok.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_');
                if is_valid_mc_name(cand) {
                    return Some(cand.to_string());
                }
            }
        }
    }
    // Pattern 3: "<Name>:" or "[Rank] <Name>:" chat header (only before the first colon, never arbitrary message words).
    if let Some(colon) = cleaned.find(':') {
        let header = cleaned[..colon].trim();
        for tok in header.split_whitespace().rev() {
            let cand = tok.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_');
            if is_valid_mc_name(cand) {
                return Some(cand.to_string());
            }
        }
    }
    None
}

fn is_valid_mc_name(s: &str) -> bool {
    (3..=16).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

pub fn strip_formatting_codes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '§' {
            let _ = chars.next();
            continue;
        }
        out.push(c);
    }
    out
}

fn sanitize_untrusted_sub(s: &str) -> String {
    let stripped: String = s.chars().filter(|&c| !c.is_control() && c != '§').collect();
    stripped.trim_start_matches('/').to_string()
}

pub fn render_template(template: &str, bot_name: &str, sender: &str, line: &str) -> String {
    let trimmed_tpl = template.trim();
    let is_cmd = trimmed_tpl.starts_with('/');
    let safe_sender = sanitize_untrusted_sub(sender);
    let safe_line = if is_cmd { String::new() } else { sanitize_untrusted_sub(line) };
    let rendered = trimmed_tpl
        .replace("{bot}", bot_name)
        .replace("{name}", &safe_sender)
        .replace("{player}", &safe_sender)
        .replace("{line}", &safe_line);
    if !is_cmd {
        rendered.trim_start_matches('/').to_string()
    } else {
        rendered
    }
}

/// Ensure a password-bearing auth command always begins with '/' and contains no control characters.
fn build_safe_auth_command(template: &str, password: &str) -> Option<String> {
    let clean_pw: String = password.chars().filter(|c| !c.is_control()).collect();
    if clean_pw.is_empty() {
        return None;
    }
    let clean_tpl: String = template.trim().chars().filter(|c| !c.is_control()).collect();
    if clean_tpl.is_empty() {
        return None;
    }
    let rendered = clean_tpl.replace("{password}", &clean_pw);
    let trimmed = rendered.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('/') {
        Some(trimmed.to_string())
    } else {
        Some(format!("/{trimmed}"))
    }
}

fn is_allowed_requester(sender: Option<&str>, cfg: &AutoAcceptConfig) -> bool {
    let Some(name) = sender else {
        return !cfg.allow_fleet_only && cfg.whitelist.is_empty();
    };
    if cfg.whitelist.iter().any(|w| w.eq_ignore_ascii_case(name)) {
        return true;
    }
    if !cfg.allow_fleet_only {
        return cfg.whitelist.is_empty();
    }
    // Fleet-only: allow active interactive account + any online/configured bot username.
    let c = ctx();
    if let Some(acc_id) = c.active_account.lock().unwrap().clone()
        && let Some(acc) = c.db.get_vault_account(&acc_id)
        && acc.username.eq_ignore_ascii_case(name)
    {
        return true;
    }
    let ws = c.workers.lock().unwrap();
    ws.values().any(|rt| !rt.player.is_empty() && rt.player.eq_ignore_ascii_case(name))
}

fn any_pattern_matches(line_lower: &str, patterns: &[String]) -> bool {
    patterns
        .iter()
        .any(|p| !p.trim().is_empty() && line_lower.contains(&p.trim().to_ascii_lowercase()))
}

fn responder_matches(line: &str, r: &ChatResponder) -> bool {
    let pat = r.pattern.trim();
    if !r.enabled || pat.is_empty() {
        return false;
    }
    if r.regex {
        if let Some(c) = crate::fleet::try_ctx() {
            let mut rt = c.policy_rt.lock().unwrap();
            let key = (pat.to_string(), r.ignore_case);
            if let Some(cached) = rt.regex_cache.get(&key) {
                return cached.as_ref().is_some_and(|re| re.is_match(line));
            }
            let compiled = RegexBuilder::new(pat)
                .size_limit(64 * 1024)
                .case_insensitive(r.ignore_case)
                .build()
                .ok();
            let matched = compiled.as_ref().is_some_and(|re| re.is_match(line));
            if rt.regex_cache.len() >= MAX_REGEX_CACHE {
                rt.regex_cache.clear();
            }
            rt.regex_cache.insert(key, compiled);
            return matched;
        }
        RegexBuilder::new(pat)
            .size_limit(64 * 1024)
            .case_insensitive(r.ignore_case)
            .build()
            .is_ok_and(|re| re.is_match(line))
    } else if r.ignore_case {
        line.to_ascii_lowercase().contains(&pat.to_ascii_lowercase())
    } else {
        line.contains(pat)
    }
}

/// Handle a bot chat/title/actionbar line for Auto-Login, Auto-Accept, Custom Responders,
/// and human-in-the-loop Verification Prompt capture (display-only).
/// Security-sensitive automations (Verification capture, Auto-Login, TPA/Trade Auto-Accept)
/// strictly require `is_system == true` so regular player chat cannot spoof them.
pub fn on_bot_text(worker: &str, formatted: Option<&FormattedText>, raw_line: &str, is_system: bool) {
    let plain = strip_formatting_codes(raw_line);
    let trimmed = plain.trim();
    if trimmed.is_empty() {
        return;
    }
    let lower = trimmed.to_ascii_lowercase();
    let profile_opt = resolve_profile_for_worker(worker);
    let captcha_enabled = profile_opt.as_ref().is_none_or(|p| p.captcha_enabled);

    // 1. Human-in-the-loop Verification Prompt capture (NEVER auto-solved or auto-clicked).
    if is_system && captcha_enabled && looks_like_verification_prompt(trimmed) {
        let clickable_options = formatted.map(extract_clickable_options).unwrap_or_default();
        let prompt = VerificationPrompt {
            worker: worker.to_string(),
            line: trimmed.to_string(),
            clickable_options,
            ts_ms: now_ms(),
        };
        {
            let mut rt = ctx().policy_rt.lock().unwrap();
            if rt.verification_prompts.len() >= MAX_VERIFICATION_PROMPTS && !rt.verification_prompts.contains_key(worker)
                && let Some(oldest) = rt.verification_prompts.iter().min_by_key(|(_, v)| v.ts_ms).map(|(k, _)| k.clone())
            {
                rt.verification_prompts.remove(&oldest);
            }
            rt.verification_prompts.insert(worker.to_string(), prompt.clone());
        }
        emit_if_ready("verification_prompt", serde_json::to_value(&prompt).unwrap_or(Value::Null));
    }

    let Some(profile) = profile_opt else {
        return;
    };
    let cfg = AutoAcceptConfig::from_profile_json(&profile.auto_accept_json, profile.auto_login_enabled);
    let Some(bot_name) = try_with_worker(worker, |rt| rt.player.clone()) else {
        return;
    };
    let now = Instant::now();

    // 2. Auto-Login / Auto-Register (system messages / titles / actionbars ONLY)
    if is_system && cfg.auto_login.enabled {
        if any_pattern_matches(&lower, &cfg.auto_login.success_patterns) {
            let first_auth = {
                let mut rt = ctx().policy_rt.lock().unwrap();
                rt.pending_login_prompts.remove(worker);
                if let Some(pw) = rt.override_passwords.remove(worker) {
                    zeroize_string(pw);
                }
                rt.authenticated_sessions.insert(worker.to_string())
            };
            if first_auth && !cfg.auto_login.post_login_command.trim().is_empty() {
                let cmd = render_template(cfg.auto_login.post_login_command.trim(), &bot_name, "", trimmed);
                schedule_bot_chat(worker.to_string(), cmd, cfg.auto_login.delay_ms, false);
            }
        } else if any_pattern_matches(&lower, &cfg.auto_login.wrong_password_patterns) {
            emit_login_prompt(worker, &bot_name, Some(&profile.id), "wrong_password", trimmed);
        } else {
            let is_register = cfg.auto_login.auto_register && any_pattern_matches(&lower, &cfg.auto_login.register_patterns);
            let is_login = !is_register && any_pattern_matches(&lower, &cfg.auto_login.login_patterns);
            if is_register || is_login {
                let on_cooldown = {
                    let rt = ctx().policy_rt.lock().unwrap();
                    rt.login_cooldowns
                        .get(worker)
                        .is_some_and(|t| now.saturating_duration_since(*t) < Duration::from_millis(cfg.auto_login.cooldown_ms))
                };
                if !on_cooldown {
                    if let Some(pw) = resolve_bot_password(worker, &profile) {
                        ctx().policy_rt.lock().unwrap().login_cooldowns.insert(worker.to_string(), now);
                        let tpl = if is_register { &cfg.auto_login.register_command } else { &cfg.auto_login.login_command };
                        if let Some(cmd) = build_safe_auth_command(tpl, &pw) {
                            schedule_bot_chat(worker.to_string(), cmd, cfg.auto_login.delay_ms, true);
                        }
                        zeroize_string(pw);
                    } else {
                        let kind = if is_register { "register" } else { "login" };
                        emit_login_prompt(worker, &bot_name, Some(&profile.id), kind, trimmed);
                    }
                }
            }
        }
    }

    // 3. Auto-Accept TPA (system messages ONLY)
    if is_system && cfg.tpa_enabled {
        let armed_ok = !cfg.tpa_armed_only || ctx().policy_rt.lock().unwrap().is_tpa_armed(now);
        if armed_ok && any_pattern_matches(&lower, &cfg.tpa_patterns) {
            let sender = extract_player_name(trimmed);
            if is_allowed_requester(sender.as_deref(), &cfg)
                && try_acquire_cooldown(worker, "tpa", Duration::from_millis(2_000))
            {
                let reply = render_template(&cfg.tpa_reply, &bot_name, sender.as_deref().unwrap_or(""), trimmed);
                schedule_bot_chat(worker.to_string(), reply.trim().to_string(), cfg.tpa_delay_ms, false);
            }
        }
    }

    // 4. Auto-Accept Trade (system messages ONLY)
    if is_system && cfg.trade_enabled {
        let armed_ok = !cfg.trade_armed_only || ctx().policy_rt.lock().unwrap().is_trade_armed(now);
        if armed_ok && any_pattern_matches(&lower, &cfg.trade_patterns) {
            let sender = extract_player_name(trimmed);
            if is_allowed_requester(sender.as_deref(), &cfg)
                && try_acquire_cooldown(worker, "trade", Duration::from_millis(2_000))
            {
                let reply = render_template(&cfg.trade_reply, &bot_name, sender.as_deref().unwrap_or(""), trimmed);
                schedule_bot_chat(worker.to_string(), reply.trim().to_string(), cfg.trade_delay_ms, false);
            }
        }
    }

    // 5. Up to 6 Custom Chat Responders
    let responders_armed = ctx().policy_rt.lock().unwrap().is_responders_armed(now);
    for (idx, r) in cfg.responders.iter().take(MAX_RESPONDERS).enumerate() {
        if !r.enabled || r.reply.trim().is_empty() || (r.armed_only && !responders_armed) {
            continue;
        }
        if responder_matches(trimmed, r)
            && try_acquire_cooldown(worker, &format!("resp:{idx}"), Duration::from_millis(r.cooldown_ms))
        {
            let sender = extract_player_name(trimmed).unwrap_or_default();
            let reply = render_template(r.reply.trim(), &bot_name, &sender, trimmed);
            schedule_bot_chat(worker.to_string(), reply, r.delay_ms, false);
        }
    }
}

fn try_acquire_cooldown(worker: &str, key: &str, cooldown: Duration) -> bool {
    let now = Instant::now();
    let mut rt = ctx().policy_rt.lock().unwrap();
    let map_key = (worker.to_string(), key.to_string());
    if let Some(prev) = rt.responder_cooldowns.get(&map_key)
        && now.saturating_duration_since(*prev) < cooldown
    {
        return false;
    }
    rt.responder_cooldowns.insert(map_key, now);
    true
}

fn emit_login_prompt(worker: &str, username: &str, profile_id: Option<&str>, kind: &str, line: &str) {
    let account_id = ctx().dyn_bots.lock().unwrap().get(worker).map(|s| s.account_id.clone());
    let prompt = PendingLoginPrompt {
        worker: worker.to_string(),
        username: username.to_string(),
        account_id,
        profile_id: profile_id.map(String::from),
        kind: kind.to_string(),
        prompt_line: line.to_string(),
        ts_ms: now_ms(),
    };
    ctx().policy_rt.lock().unwrap().pending_login_prompts.insert(worker.to_string(), prompt.clone());
    emit_if_ready("login_prompt", serde_json::to_value(&prompt).unwrap_or(Value::Null));
}

fn schedule_bot_chat(worker: String, text: String, delay_ms: u64, force_command: bool) {
    if text.trim().is_empty() {
        return;
    }
    ctx().rt_handle.spawn(async move {
        if delay_ms > 0 {
            sleep(Duration::from_millis(delay_ms)).await;
        }
        let bot = try_with_worker(&worker, |rt| rt.bot.clone().filter(|_| rt.connected)).flatten();
        if let Some(bot) = bot {
            if force_command {
                let cmd = text.trim().trim_start_matches('/');
                if !cmd.is_empty() && !is_c2s_blocked_for_bot(&worker, "chat_command") {
                    bot.write_command_packet(cmd);
                }
            } else if let Some(cmd) = text.trim().strip_prefix('/') {
                if !is_c2s_blocked_for_bot(&worker, "chat_command") {
                    bot.write_command_packet(cmd);
                }
            } else if !is_c2s_blocked_for_bot(&worker, "chat") {
                bot.write_chat_packet(text.trim());
            }
        }
        if force_command {
            zeroize_string(text);
        }
    });
}

// ---- IPC RPC Handlers ----

pub fn multi_arm_auto_accept(params: &Value) -> Result<Value> {
    let scope = params.get("scope").and_then(Value::as_str).unwrap_or("all");
    let armed = params.get("armed").and_then(Value::as_bool).unwrap_or(true);
    let duration_secs = params.get("duration_secs").and_then(Value::as_u64).unwrap_or(60).clamp(5, 3600);
    let until = if armed { Some(Instant::now() + Duration::from_secs(duration_secs)) } else { None };
    {
        let mut rt = ctx().policy_rt.lock().unwrap();
        match scope {
            "tpa" => rt.tpa_armed_until = until,
            "trade" => rt.trade_armed_until = until,
            "responders" => rt.responders_armed_until = until,
            "all" => {
                rt.tpa_armed_until = until;
                rt.trade_armed_until = until;
                rt.responders_armed_until = until;
            }
            other => bail!("unknown auto-accept scope {other:?} (expected all, tpa, trade, responders)"),
        }
    }
    let status = multi_policy_status();
    emit_if_ready("policy_status", status.clone());
    Ok(status)
}

pub fn multi_policy_status() -> Value {
    let now = Instant::now();
    let rt = ctx().policy_rt.lock().unwrap();
    let rem = |opt: Option<Instant>| -> u64 {
        opt.and_then(|t| t.checked_duration_since(now)).map(|d| d.as_secs()).unwrap_or(0)
    };
    let stats: HashMap<&String, Value> = rt
        .packet_stats
        .iter()
        .map(|(w, s)| {
            (
                w,
                json!({
                    "c2s_sent": s.c2s_sent,
                    "c2s_policy_blocked": s.c2s_policy_blocked,
                    "s2c_received": s.s2c_received,
                    "s2c_ignored": s.s2c_ignored,
                }),
            )
        })
        .collect();
    let prompts: Vec<&PendingLoginPrompt> = rt.pending_login_prompts.values().collect();
    json!({
        "tpa_armed": rt.is_tpa_armed(now),
        "tpa_remaining_secs": rem(rt.tpa_armed_until),
        "trade_armed": rt.is_trade_armed(now),
        "trade_remaining_secs": rem(rt.trade_armed_until),
        "responders_armed": rt.is_responders_armed(now),
        "responders_remaining_secs": rem(rt.responders_armed_until),
        "pending_login_prompts": prompts,
        "map_count": rt.maps.len(),
        "verification_prompt_count": rt.verification_prompts.len(),
        "packet_stats": stats,
    })
}

pub fn multi_login_prompts() -> Value {
    let rt = ctx().policy_rt.lock().unwrap();
    let prompts: Vec<&PendingLoginPrompt> = rt.pending_login_prompts.values().collect();
    json!({ "prompts": prompts })
}

pub fn multi_submit_login_password(params: &Value) -> Result<Value> {
    let worker = params.get("worker").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).context("worker is required")?;
    ensure!(ctx().workers.lock().unwrap().contains_key(worker), "unknown worker {worker}");
    let password = params.get("password").and_then(Value::as_str).map(str::trim).unwrap_or("");
    ensure!(!password.is_empty() && password.len() <= 128, "password must be 1..=128 characters");
    let mode = params.get("mode").and_then(Value::as_str).unwrap_or("login");
    let save_to_account = params.get("save_to_account").and_then(Value::as_bool).unwrap_or(false);
    let save_to_profile = params.get("save_to_profile").and_then(Value::as_bool).unwrap_or(false);

    if save_to_account
        && let Some(acc_id) = ctx().dyn_bots.lock().unwrap().get(worker).map(|s| s.account_id.clone())
        && let Some(row) = ctx().db.get_vault_account(&acc_id)
    {
        let mut sec = AccountSecret::unseal(&data_dir(), row.secret_enc.as_deref()).unwrap_or_default();
        sec.authme_password = Some(password.to_string());
        let enc = sec.seal(&data_dir())?;
        ctx().db.update_vault_account_secret(&row.id, &enc);
    }
    if save_to_profile
        && let Some(mut prof) = resolve_profile_for_worker(worker)
    {
        prof.auto_login_enabled = true;
        prof.auto_login_password_enc = Some(encrypt_secret(&data_dir(), password.as_bytes())?);
        prof.updated_at = now_ms();
        ctx().db.upsert_multi_profile(&prof);
    }

    {
        let mut rt = ctx().policy_rt.lock().unwrap();
        if let Some(old) = rt.override_passwords.insert(worker.to_string(), password.to_string()) {
            zeroize_string(old);
        }
        rt.pending_login_prompts.remove(worker);
    }

    let tpl = if let Some(prof) = resolve_profile_for_worker(worker) {
        let cfg = AutoAcceptConfig::from_profile_json(&prof.auto_accept_json, prof.auto_login_enabled);
        if mode == "register" { cfg.auto_login.register_command } else { cfg.auto_login.login_command }
    } else if mode == "register" {
        "/register {password} {password}".to_string()
    } else {
        "/login {password}".to_string()
    };
    let cmd = build_safe_auth_command(&tpl, password).context("invalid auth command template or password")?;

    let bot = try_with_worker(worker, |rt| rt.bot.clone().filter(|_| rt.connected)).flatten();
    let sent = if let Some(bot) = bot {
        bot.write_command_packet(cmd.trim_start_matches('/'));
        true
    } else {
        false
    };
    zeroize_string(cmd);
    emit_if_ready("policy_status", multi_policy_status());
    Ok(json!({ "worker": worker, "sent": sent, "mode": mode }))
}

pub fn profile_update_policy(params: &Value) -> Result<Value> {
    let id = params.get("id").and_then(Value::as_str).context("profile_update_policy requires id")?;
    let mut row = ctx().db.get_multi_profile(id).with_context(|| format!("unknown profile {id}"))?;
    if let Some(v) = params.get("auto_login_enabled").and_then(Value::as_bool) {
        row.auto_login_enabled = v;
    }
    if let Some(pw) = params.get("auto_login_password").and_then(Value::as_str).map(str::trim)
        && !pw.is_empty()
    {
        row.auto_login_password_enc = Some(encrypt_secret(&data_dir(), pw.as_bytes())?);
    }
    if let Some(aa) = params.get("auto_accept") {
        let mut parsed: AutoAcceptConfig = serde_json::from_value(aa.clone()).context("invalid auto_accept config")?;
        parsed.sanitize();
        row.auto_accept_json = serde_json::to_string(&parsed)?;
    }
    if let Some(pp) = params.get("packet_policy") {
        let mut parsed: PacketPolicyConfig = serde_json::from_value(pp.clone()).context("invalid packet_policy config")?;
        parsed.sanitize();
        row.packet_policy_json = serde_json::to_string(&parsed)?;
    }
    if let Some(qa) = params.get("quick_actions") {
        let parsed = parse_quick_actions(&qa.to_string());
        row.quick_actions_json = serde_json::to_string(&parsed)?;
    }
    if let Some(v) = params.get("captcha_enabled").and_then(Value::as_bool) {
        row.captcha_enabled = v;
    }
    row.updated_at = now_ms();
    ctx().db.upsert_multi_profile(&row);
    refresh_all_policy_caches();
    emit_if_ready("state_changed", json!({"profile_policy_updated": id}));
    Ok(json!({
        "id": row.id,
        "auto_login_enabled": row.auto_login_enabled,
        "has_auto_login_password": row.auto_login_password_enc.as_ref().is_some_and(|b| !b.is_empty()),
        "auto_accept": serde_json::from_str::<Value>(&row.auto_accept_json).unwrap_or_else(|_| json!({})),
        "packet_policy": serde_json::from_str::<Value>(&row.packet_policy_json).unwrap_or_else(|_| json!({})),
        "quick_actions": serde_json::from_str::<Value>(&row.quick_actions_json).unwrap_or_else(|_| json!([])),
        "captcha_enabled": row.captcha_enabled,
    }))
}

// ---- Quick Action Burst Executor ----

pub async fn multi_quick_action(params: &Value) -> Result<Value> {
    let run_all = params.get("all").and_then(Value::as_bool).unwrap_or(false);
    let workers_param = params.get("workers").and_then(Value::as_array);
    let workers: Vec<String> = workers_param
        .map(|a| a.iter().filter_map(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect())
        .unwrap_or_default();
    if workers_param.is_some() && workers.is_empty() && !run_all {
        bail!("no target bots selected (select bots or set all=true)");
    }
    let steps: Vec<QuickActionStep> = if let Some(s) = params.get("steps") {
        serde_json::from_value(s.clone()).context("invalid quick action steps")?
    } else {
        let profile_id = params.get("profile_id").and_then(Value::as_str).context("profile_id or steps required")?;
        let slot_index = params.get("slot_index").and_then(Value::as_u64).context("slot_index required")? as usize;
        let prof = ctx().db.get_multi_profile(profile_id).with_context(|| format!("unknown profile {profile_id}"))?;
        let slots = parse_quick_actions(&prof.quick_actions_json);
        slots.get(slot_index).with_context(|| format!("quick action slot {slot_index} not found"))?.steps.clone()
    };
    ensure!(!steps.is_empty(), "quick action has no steps");
    let steps: Vec<QuickActionStep> = steps.into_iter().take(MAX_QUICK_ACTION_STEPS).collect();

    let target_workers = if workers.is_empty() {
        let ws = ctx().workers.lock().unwrap();
        ws.iter().filter(|(_, rt)| rt.connected).map(|(id, _)| id.clone()).collect()
    } else {
        workers
    };
    ensure!(!target_workers.is_empty(), "no connected target bots for quick action");

    let mut results = Vec::new();
    for w in target_workers {
        let Some(bot_opt) = try_with_worker(&w, |rt| rt.bot.clone().filter(|_| rt.connected)) else {
            results.push(json!({"worker": w, "ok": false, "error": "unknown worker"}));
            continue;
        };
        let Some(bot) = bot_opt else {
            results.push(json!({"worker": w, "ok": false, "error": "not connected"}));
            continue;
        };
        let mut err: Option<String> = None;
        for step in &steps {
            if let Err(e) = execute_quick_step(&w, &bot, step).await {
                err = Some(format!("{e:#}"));
                break;
            }
        }
        results.push(json!({
            "worker": w,
            "ok": err.is_none(),
            "error": err,
        }));
    }
    Ok(json!({ "results": results }))
}

async fn execute_quick_step(worker: &str, bot: &Client, step: &QuickActionStep) -> Result<()> {
    let kind = step.kind.trim().to_ascii_lowercase();
    let policy = ctx().policy_rt.lock().unwrap().bot_policy_cache.get(worker).cloned().unwrap_or_default();
    match kind.as_str() {
        "wait" => {
            let ms = step.value.clamp(0, 10_000) as u64;
            if ms > 0 {
                sleep(Duration::from_millis(ms)).await;
            }
        }
        "chat" => {
            let text = step.arg.trim();
            ensure!(!text.is_empty(), "empty chat step");
            if !policy.is_c2s_blocked("chat") {
                bot.write_chat_packet(text);
            }
        }
        "command" => {
            let text = step.arg.trim().trim_start_matches('/');
            ensure!(!text.is_empty(), "empty command step");
            if !policy.is_c2s_blocked("chat_command") {
                bot.write_command_packet(text);
            }
        }
        "hotbar" => {
            if !policy.is_c2s_blocked("set_carried_item") {
                let slot = step.value.clamp(0, 8) as u8;
                crate::fleet::safe_set_selected_hotbar_slot(bot, slot)?;
            }
        }
        "swing" => {
            if !policy.is_c2s_blocked("swing") {
                let mut ecs = bot.ecs.write();
                ecs.trigger(SwingArmEvent { entity: bot.entity });
            }
        }
        "use_held" => {
            if !policy.is_c2s_blocked("use_item") {
                bot.start_use_item();
            }
        }
        "drop_one" | "drop_stack" | "swap_offhand" => {
            if !policy.is_c2s_blocked("player_action") {
                let action = match kind.as_str() {
                    "drop_stack" => PlayerAction::DropAllItems,
                    "swap_offhand" => PlayerAction::SwapItemWithOffhand,
                    _ => PlayerAction::DropItem,
                };
                let mut ecs = bot.ecs.write();
                ecs.trigger(SendGamePacketEvent::new(
                    bot.entity,
                    ServerboundPlayerAction { action, pos: BlockPos::new(0, 0, 0), direction: Direction::Down, seq: 0 },
                ));
            }
        }
        "sneak" => {
            let on = !matches!(step.arg.trim().to_ascii_lowercase().as_str(), "off" | "false" | "0");
            try_with_worker(worker, |rt| rt.sneak = on);
        }
        "jump" => {
            let off = matches!(step.arg.trim().to_ascii_lowercase().as_str(), "off" | "false" | "0");
            {
                let mut ecs = bot.ecs.write();
                if let Some(mut j) = ecs.get_mut::<Jumping>(bot.entity) {
                    j.0 = !off;
                }
            }
            if !off {
                let b = bot.clone();
                ctx().rt_handle.spawn(async move {
                    sleep(Duration::from_millis(150)).await;
                    let mut ecs = b.ecs.write();
                    if let Some(mut j) = ecs.get_mut::<Jumping>(b.entity) {
                        j.0 = false;
                    }
                });
            }
        }
        "look" => {
            let parts: Vec<&str> = step.arg.split(',').map(str::trim).collect();
            ensure!(parts.len() == 2, "look step expects 'yaw,pitch'");
            let yaw: f32 = parts[0].parse().context("invalid yaw")?;
            let pitch: f32 = parts[1].parse().context("invalid pitch")?;
            ensure!(yaw.is_finite() && pitch.is_finite(), "yaw and pitch must be finite numbers");
            let _ = bot.set_direction(yaw, pitch.clamp(-90.0, 90.0));
        }
        "close_gui" => {
            if !policy.is_c2s_blocked("container_close") {
                {
                    let mut ecs = bot.ecs.write();
                    let cid = ecs.get::<Inventory>(bot.entity).map(|i| i.id).unwrap_or(0);
                    if cid != 0 {
                        ecs.trigger(CloseContainerEvent { entity: bot.entity, id: cid });
                    }
                    if let Some(mut inv) = ecs.get_mut::<Inventory>(bot.entity) {
                        inv.carried = ItemStack::Empty;
                        inv.state_id = 0;
                    }
                }
                crate::gui_ops::clear_gui_meta(worker);
                emit_if_ready("gui_update", json!({"worker": worker, "event": "close", "without_packet": false}));
            }
        }
        "close_gui_silent" => {
            {
                let mut ecs = bot.ecs.write();
                if ecs.get::<Inventory>(bot.entity).is_some() {
                    ecs.trigger(ClientsideCloseContainerEvent { entity: bot.entity });
                    if let Some(mut inv) = ecs.get_mut::<Inventory>(bot.entity) {
                        inv.carried = ItemStack::Empty;
                        inv.state_id = 0;
                    }
                }
            }
            crate::gui_ops::clear_gui_meta(worker);
            emit_if_ready("gui_update", json!({"worker": worker, "event": "close", "without_packet": true}));
        }
        other => bail!("unknown quick action step kind {other:?}"),
    }
    Ok(())
}

// ---- Map & Verification Prompt RPC Handlers ----

pub fn multi_map_list() -> Value {
    let rt = ctx().policy_rt.lock().unwrap();
    let maps: Vec<Value> = rt
        .maps
        .values()
        .map(|m| {
            json!({
                "worker": m.worker,
                "map_id": m.map_id,
                "scale": m.scale,
                "locked": m.locked,
                "decorations": m.decorations.len(),
                "opaque_pixels": m.colors.iter().filter(|&&c| map_color_index_to_argb(c) != 0).count(),
                "updated_at_ms": m.updated_at_ms,
            })
        })
        .collect();
    let prompts: Vec<&VerificationPrompt> = rt.verification_prompts.values().collect();
    json!({
        "maps": maps,
        "verification_prompts": prompts,
    })
}

pub fn multi_map_get(params: &Value) -> Result<Value> {
    let worker = params.get("worker").and_then(Value::as_str).context("multi_map_get requires worker")?;
    let map_id = params.get("map_id").and_then(Value::as_u64).map(|v| v as u32);
    let rt = ctx().policy_rt.lock().unwrap();
    let frame = if let Some(id) = map_id {
        rt.maps.get(&(worker.to_string(), id))
    } else {
        rt.maps
            .iter()
            .filter(|((w, _), _)| w == worker)
            .max_by_key(|(_, f)| f.updated_at_ms)
            .map(|(_, f)| f)
    };
    let prompt = rt.verification_prompts.get(worker).cloned();
    let map_val = frame.map(|f| {
        let encoded = base64::engine::general_purpose::STANDARD.encode(&f.colors);
        json!({
            "worker": f.worker,
            "map_id": f.map_id,
            "scale": f.scale,
            "locked": f.locked,
            "width": 128,
            "height": 128,
            "colors_b64": encoded,
            "decorations": f.decorations,
            "updated_at_ms": f.updated_at_ms,
        })
    });
    Ok(json!({
        "worker": worker,
        "map": map_val,
        "verification_prompt": prompt,
    }))
}

pub fn multi_map_clear(params: &Value) -> Value {
    let worker = params.get("worker").and_then(Value::as_str);
    let mut rt = ctx().policy_rt.lock().unwrap();
    if let Some(w) = worker {
        rt.maps.retain(|(mw, _), _| mw != w);
        rt.verification_prompts.remove(w);
    } else {
        rt.maps.clear();
        rt.verification_prompts.clear();
    }
    json!({ "cleared": true })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_critical_c2s_cannot_be_blocked() {
        let mut cfg = PacketPolicyConfig {
            c2s_blocked: vec!["KeepAlive".into(), "accept_teleportation".into(), "Swing".into(), "move_player_pos".into()],
            ..Default::default()
        };
        cfg.sanitize();
        assert!(!cfg.is_c2s_blocked("keep_alive"));
        assert!(!cfg.is_c2s_blocked("accept_teleportation"));
        assert!(cfg.is_c2s_blocked("swing"));
        assert!(cfg.is_c2s_blocked("move_player_pos"));
        assert_eq!(cfg.c2s_blocked, vec!["swing", "move_player_pos"]);
    }

    #[test]
    fn extract_player_name_handles_common_server_formats() {
        assert_eq!(extract_player_name("§eAlice §7has requested to teleport to you.").as_deref(), Some("Alice"));
        assert_eq!(extract_player_name("[VIP] Bob_99 wants to trade with you!").as_deref(), Some("Bob_99"));
        assert_eq!(extract_player_name("Trade request from Charlie.").as_deref(), Some("Charlie"));
        assert_eq!(extract_player_name("§6[TPA] §aDave123 §frequested that you teleport to them.").as_deref(), Some("Dave123"));
    }

    #[test]
    fn template_and_responder_matching_work() {
        let r = ChatResponder {
            name: "greet".into(),
            enabled: true,
            pattern: r"hello\s+bots!".into(),
            regex: true,
            ignore_case: true,
            reply: "Hi {name}, I am {bot}".into(),
            ..Default::default()
        };
        assert!(responder_matches("HELLO  bots!", &r));
        assert!(!responder_matches("goodbye", &r));
        assert_eq!(render_template(&r.reply, "Alt1", "Alex", "HELLO bots!"), "Hi Alex, I am Alt1");
        // Untrusted {line} cannot inject slash commands into non-command or command templates.
        assert_eq!(render_template("{line}", "Alt1", "Evil", "/pay Evil 9999"), "pay Evil 9999");
        assert_eq!(render_template("/tpaccept {name} {line}", "Alt1", "/Evil", "/pay Evil 1"), "/tpaccept Evil ");
        assert_eq!(build_safe_auth_command("login {password}", "s3cr3t").as_deref(), Some("/login s3cr3t"));
        assert_eq!(extract_player_name("Some random sentence without tpa or colon"), None);
    }

    #[test]
    fn map_color_palette_and_patch_apply_accurately() {
        assert_eq!(map_color_index_to_argb(0), 0x0000_0000);
        // Base 4 (FIRE = 255,0,0), shade 2 (full brightness 255/255) -> 0xFFFF0000
        assert_eq!(map_color_index_to_argb((4 << 2) | 2), 0xFFFF_0000);
        // Shade 0 (180/255) -> R=180
        assert_eq!(map_color_index_to_argb(4 << 2), 0xFFB4_0000);

        let mut canvas = vec![0u8; 128 * 128];
        apply_map_patch(&mut canvas, 10, 20, 2, 2, &[14, 15, 16, 17]);
        assert_eq!(canvas[20 * 128 + 10], 14);
        assert_eq!(canvas[20 * 128 + 11], 15);
        assert_eq!(canvas[21 * 128 + 10], 16);
        assert_eq!(canvas[21 * 128 + 11], 17);
    }

    #[test]
    fn quick_actions_and_responders_enforce_caps() {
        let mut aa = AutoAcceptConfig {
            responders: (0..10).map(|i| ChatResponder { name: format!("r{i}"), ..Default::default() }).collect(),
            ..Default::default()
        };
        aa.sanitize();
        assert_eq!(aa.responders.len(), MAX_RESPONDERS);

        let raw = serde_json::to_string(&(0..9).map(|i| QuickActionSlot { id: i, label: format!("Q{i}"), ..Default::default() }).collect::<Vec<_>>()).unwrap();
        let parsed = parse_quick_actions(&raw);
        assert_eq!(parsed.len(), MAX_QUICK_ACTIONS);
    }
}
