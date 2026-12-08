//! Phase 4 Remote Bot GUI & Synchronized Shared GUI backend.
//!
//! Tracks each bot's live open container metadata (`menu_type`, `title`, container data
//! properties, villager merchant offers), serializes full slot + cursor snapshots with canonical
//! Minecraft 26.3 item identifiers/components, and executes single-bot or synchronized multi-bot
//! container clicks, specialized container actions, `Close`, and `Close W/O Pkt`.

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail, ensure};
use azalea::{
    Client,
    client_inventory::{ClientsideCloseContainerEvent, CloseContainerEvent, ContainerClickEvent},
    core::identifier::Identifier,
    entity::inventory::Inventory,
    packet::game::SendGamePacketEvent,
    protocol::packets::game::{
        ClientboundContainerClose, ClientboundContainerSetContent, ClientboundContainerSetData,
        ClientboundContainerSetSlot, ClientboundMerchantOffers, ClientboundOpenScreen, ClientboundSetCursorItem,
        ServerboundContainerButtonClick, ServerboundRenameItem, ServerboundSelectTrade, ServerboundSetBeacon,
        s_container_click::{HashedStack, ServerboundContainerClick},
    },
    registry::item::{
        ItemStack,
        components::{CustomName, Damage, EnchantmentGlintOverride, Enchantments, Lore, MaxDamage},
    },
};
use azalea_inventory::operations::{
    ClickOperation, ClickType, CloneClick, PickupAllClick, PickupClick, QuickMoveClick, SwapClick, ThrowClick,
};
use serde_json::{Value, json};

use crate::{
    fleet::{ctx, try_with_worker},
    ipc::emit_if_ready,
};

const MAX_MERCHANT_OFFERS: usize = 256;

#[derive(Debug, Clone)]
pub struct MerchantOfferSnap {
    pub index: usize,
    pub cost_a_item: String,
    pub cost_a_count: i32,
    pub cost_b_item: Option<String>,
    pub cost_b_count: i32,
    pub result: Value,
    pub out_of_stock: bool,
    pub uses: i32,
    pub max_uses: i32,
    pub special_price_diff: i32,
}

#[derive(Debug, Clone, Default)]
pub struct BotGuiMeta {
    pub container_id: i32,
    pub menu_type: String,
    pub title: String,
    pub properties: BTreeMap<u16, u16>,
    pub merchant_offers: Vec<MerchantOfferSnap>,
    pub villager_level: u32,
    pub villager_xp: u32,
}

pub fn item_stack_json(stack: &ItemStack) -> Value {
    let Some(d) = stack.as_present() else {
        return Value::Null;
    };
    let item_id: Identifier = d.kind.into();
    let name = d.get_component::<CustomName>().map(|n| n.name.to_string());
    let lore: Vec<String> = d
        .get_component::<Lore>()
        .map(|l| l.lines.iter().map(|line| line.to_string()).collect())
        .unwrap_or_default();
    let enchanted = d.get_component::<Enchantments>().is_some_and(|e| !e.levels.is_empty())
        || d.get_component::<EnchantmentGlintOverride>().is_some_and(|g| g.show_glint);
    let damage = d.get_component::<Damage>().map(|x| x.amount).unwrap_or(0);
    let max_damage = d.get_component::<MaxDamage>().map(|x| x.amount).unwrap_or(0);
    json!({
        "item": item_id.to_string(),
        "count": d.count,
        "name": name,
        "lore": lore,
        "enchanted": enchanted,
        "damage": damage,
        "max_damage": max_damage,
    })
}

pub fn normalize_menu_type(raw: &str) -> String {
    let trimmed = raw.trim().strip_prefix("minecraft:").unwrap_or(raw.trim());
    if trimmed.is_empty() {
        "player_inventory".to_string()
    } else {
        trimmed.to_ascii_lowercase()
    }
}

// ---- Packet hooks called from fleet::stamp_packets ----

pub fn on_open_screen(w: &str, p: &ClientboundOpenScreen) {
    let menu_id: Identifier = p.menu_type.into();
    let menu_type = normalize_menu_type(&menu_id.to_string());
    let title = p.title.to_string();
    {
        let mut map = ctx().gui_meta.lock().unwrap();
        let meta = map.entry(w.to_string()).or_default();
        meta.container_id = p.container_id;
        meta.menu_type = menu_type.clone();
        meta.title = title.clone();
        meta.properties.clear();
        meta.merchant_offers.clear();
        meta.villager_level = 0;
        meta.villager_xp = 0;
    }
    emit_if_ready(
        "gui_update",
        json!({"worker": w, "event": "open", "container_id": p.container_id, "menu_type": menu_type, "title": title}),
    );
}

pub fn on_container_content(w: &str, p: &ClientboundContainerSetContent) {
    emit_if_ready(
        "gui_update",
        json!({"worker": w, "event": "content", "container_id": p.container_id, "state_id": p.state_id, "slots_len": p.items.len()}),
    );
}

pub fn on_container_slot(w: &str, p: &ClientboundContainerSetSlot) {
    emit_if_ready(
        "gui_update",
        json!({"worker": w, "event": "slot", "container_id": p.container_id, "state_id": p.state_id, "slot": p.slot}),
    );
}

pub fn on_cursor_item(w: &str, p: &ClientboundSetCursorItem) {
    emit_if_ready("gui_update", json!({"worker": w, "event": "cursor", "carried": item_stack_json(&p.contents)}));
}

pub fn on_container_data(w: &str, p: &ClientboundContainerSetData) {
    let accepted = {
        let mut map = ctx().gui_meta.lock().unwrap();
        let Some(meta) = map.get_mut(w) else { return };
        if meta.container_id != 0 && meta.container_id == p.container_id {
            meta.properties.insert(p.id, p.value);
            true
        } else {
            false
        }
    };
    if accepted {
        emit_if_ready(
            "gui_update",
            json!({"worker": w, "event": "data", "container_id": p.container_id, "prop_id": p.id, "value": p.value}),
        );
    }
}

pub fn on_merchant_offers(w: &str, p: &ClientboundMerchantOffers) {
    let offers: Vec<MerchantOfferSnap> = p
        .offers
        .iter()
        .take(MAX_MERCHANT_OFFERS)
        .enumerate()
        .map(|(index, o)| {
            let cost_a_id: Identifier = o.base_cost_a.item.into();
            let cost_b_item = o.cost_b.as_ref().map(|b| Identifier::from(b.item).to_string());
            let cost_b_count = o.cost_b.as_ref().map_or(0, |b| b.count);
            MerchantOfferSnap {
                index,
                cost_a_item: cost_a_id.to_string(),
                cost_a_count: o.base_cost_a.count,
                cost_b_item,
                cost_b_count,
                result: item_stack_json(&o.result),
                out_of_stock: o.out_of_stock,
                uses: o.uses,
                max_uses: o.max_uses,
                special_price_diff: o.special_price_diff,
            }
        })
        .collect();
    let count = offers.len();
    let accepted = {
        let mut map = ctx().gui_meta.lock().unwrap();
        let Some(meta) = map.get_mut(w) else { return };
        if meta.container_id != 0 && meta.container_id == p.container_id {
            meta.merchant_offers = offers;
            meta.villager_level = p.villager_level;
            meta.villager_xp = p.villager_xp;
            true
        } else {
            false
        }
    };
    if accepted {
        emit_if_ready("gui_update", json!({"worker": w, "event": "merchant_offers", "container_id": p.container_id, "count": count}));
    }
}

pub fn on_container_close(w: &str, p: &ClientboundContainerClose) {
    clear_gui_meta(w);
    emit_if_ready("gui_update", json!({"worker": w, "event": "close", "container_id": p.container_id}));
}

pub fn clear_gui_meta(w: &str) {
    if let Some(meta) = ctx().gui_meta.lock().unwrap().get_mut(w) {
        meta.container_id = 0;
        meta.menu_type = "player_inventory".to_string();
        meta.title.clear();
        meta.properties.clear();
        meta.merchant_offers.clear();
        meta.villager_level = 0;
        meta.villager_xp = 0;
    }
}

// ---- Snapshot Extraction ----

fn snapshot_one_bot(w: &str) -> Result<Value> {
    let bot = connected_bot(w)?;
    let meta = ctx().gui_meta.lock().unwrap().get(w).cloned().unwrap_or_default();
    let inv_snap = bot.query_self::<&Inventory, _>(|inv| {
        let active_menu = inv.menu();
        let all_slots = active_menu.slots();
        let top_len = inv.container_menu.as_ref().map_or(0, |m| m.contents().len());
        let is_container = inv.id != 0 && inv.container_menu.is_some();
        let mut slots_json = Vec::new();
        for (idx, stack) in all_slots.iter().enumerate() {
            if stack.is_present() {
                let mut v = item_stack_json(stack);
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("slot".into(), json!(idx));
                }
                slots_json.push(v);
            }
        }
        let title = if is_container {
            inv.container_menu_title
                .as_ref()
                .map(|t| t.to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| meta.title.clone())
        } else {
            "Player Inventory".to_string()
        };
        let menu_type = if is_container {
            if meta.menu_type.is_empty() || meta.menu_type == "player_inventory" {
                format!("generic_9x{}", (top_len / 9).clamp(1, 6))
            } else {
                meta.menu_type.clone()
            }
        } else {
            "player_inventory".to_string()
        };
        let props: serde_json::Map<String, Value> = meta
            .properties
            .iter()
            .map(|(k, v)| (k.to_string(), json!(*v)))
            .collect();
        let offers: Vec<Value> = meta
            .merchant_offers
            .iter()
            .map(|o| {
                json!({
                    "index": o.index,
                    "cost_a_item": o.cost_a_item,
                    "cost_a_count": o.cost_a_count,
                    "cost_b_item": o.cost_b_item,
                    "cost_b_count": o.cost_b_count,
                    "result": o.result,
                    "out_of_stock": o.out_of_stock,
                    "uses": o.uses,
                    "max_uses": o.max_uses,
                    "special_price_diff": o.special_price_diff,
                })
            })
            .collect();
        json!({
            "worker": w,
            "container_id": inv.id,
            "state_id": inv.state_id,
            "is_container": is_container,
            "menu_type": menu_type,
            "title": title,
            "top_slots": top_len,
            "total_slots": all_slots.len(),
            "hotbar_slot": inv.selected_hotbar_slot,
            "carried": item_stack_json(&inv.carried),
            "slots": slots_json,
            "properties": props,
            "merchant_offers": offers,
            "villager_level": meta.villager_level,
            "villager_xp": meta.villager_xp,
        })
    })?;
    Ok(inv_snap)
}

fn connected_bot(w: &str) -> Result<Client> {
    try_with_worker(w, |rt| rt.bot.clone().filter(|_| rt.connected))
        .with_context(|| format!("unknown bot {w}"))?
        .with_context(|| format!("bot {w} is not connected"))
}

fn resolve_target_bots(params: &Value) -> Result<Vec<String>> {
    if let Some(arr) = params.get("bots").and_then(Value::as_array) {
        let ids: Vec<String> = arr.iter().filter_map(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect();
        if !ids.is_empty() {
            return Ok(ids);
        }
    }
    if let Some(one) = params.get("bot").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(vec![one.to_string()]);
    }
    bail!("operation requires bot or bots: [...]")
}

// ---- Click Operation Parsing ----

pub fn parse_click_operation(action: &str, slot: Option<u16>, hotbar: Option<u8>) -> Result<ClickOperation> {
    match action.trim().to_ascii_lowercase().as_str() {
        "left" | "pickup_left" => Ok(ClickOperation::Pickup(PickupClick::Left { slot })),
        "right" | "pickup_right" => Ok(ClickOperation::Pickup(PickupClick::Right { slot })),
        // Map outside drops to PickupClick::{Left,Right}{slot: None} so Azalea clears inv.carried properly.
        "left_outside" => Ok(ClickOperation::Pickup(PickupClick::Left { slot: None })),
        "right_outside" => Ok(ClickOperation::Pickup(PickupClick::Right { slot: None })),
        "shift_left" | "quick_move" | "quick_move_left" => {
            let s = slot.context("shift_left requires a valid slot")?;
            Ok(ClickOperation::QuickMove(QuickMoveClick::Left { slot: s }))
        }
        "shift_right" | "quick_move_right" => {
            let s = slot.context("shift_right requires a valid slot")?;
            Ok(ClickOperation::QuickMove(QuickMoveClick::Right { slot: s }))
        }
        "swap" => {
            let s = slot.context("swap requires a valid slot")?;
            let target = hotbar.context("swap requires hotbar target (0..8 or 40)")?;
            ensure!(target <= 8 || target == 40, "swap hotbar target must be 0..=8 or 40");
            Ok(ClickOperation::Swap(SwapClick { source_slot: s, target_slot: target }))
        }
        "clone" | "middle" => {
            let s = slot.context("clone requires a valid slot")?;
            Ok(ClickOperation::Clone(CloneClick { slot: s }))
        }
        "drop" | "throw" => {
            let s = slot.context("drop requires a valid slot")?;
            Ok(ClickOperation::Throw(ThrowClick::Single { slot: s }))
        }
        "drop_all" | "throw_all" => {
            let s = slot.context("drop_all requires a valid slot")?;
            Ok(ClickOperation::Throw(ThrowClick::All { slot: s }))
        }
        "pickup_all" | "double_click" => {
            let s = slot.context("pickup_all requires a valid slot")?;
            Ok(ClickOperation::PickupAll(PickupAllClick { slot: s, reversed: false }))
        }
        other => bail!("unsupported gui click action {other:?}"),
    }
}

fn find_matching_slot_index(slots: &[ItemStack], match_item: Option<&str>, match_name: Option<&str>) -> Option<u16> {
    let want_item = match_item.map(|s| s.trim().trim_start_matches("minecraft:").to_ascii_lowercase());
    let want_name = match_name.map(|s| s.trim().to_ascii_lowercase());
    for (idx, stack) in slots.iter().enumerate() {
        let Some(d) = stack.as_present() else { continue };
        if let Some(ref wi) = want_item {
            let id_str = Identifier::from(d.kind).to_string();
            let short = id_str.strip_prefix("minecraft:").unwrap_or(&id_str).to_ascii_lowercase();
            if short != *wi {
                continue;
            }
        }
        if let Some(ref wn) = want_name {
            let nm = d
                .get_component::<CustomName>()
                .map(|n| n.name.to_string().to_ascii_lowercase())
                .unwrap_or_default();
            if !nm.contains(wn.as_str()) {
                continue;
            }
        }
        return u16::try_from(idx).ok();
    }
    None
}

// ---- IPC Handlers ----

pub fn gui_state(params: &Value) -> Result<Value> {
    let targets = resolve_target_bots(params)?;
    if targets.len() == 1 && params.get("bots").is_none() {
        return snapshot_one_bot(&targets[0]);
    }
    let mut snaps = Vec::with_capacity(targets.len());
    let mut errors = Vec::new();
    for bot_id in &targets {
        match snapshot_one_bot(bot_id) {
            Ok(s) => snaps.push(s),
            Err(e) => errors.push(json!({"worker": bot_id, "error": format!("{e:#}")})),
        }
    }
    let first_type = snaps.first().and_then(|s| s.get("menu_type")).and_then(Value::as_str).unwrap_or("");
    let shared_compatible = !snaps.is_empty()
        && snaps
            .iter()
            .all(|s| s.get("menu_type").and_then(Value::as_str) == Some(first_type));
    Ok(json!({
        "bots": snaps,
        "errors": errors,
        "shared_compatible": shared_compatible,
        "menu_type": first_type,
    }))
}

pub fn gui_click(params: &Value) -> Result<Value> {
    let targets = resolve_target_bots(params)?;
    let action = params.get("action").and_then(Value::as_str).unwrap_or("left");
    let action_norm = action.trim().to_ascii_lowercase();
    let is_outside = matches!(action_norm.as_str(), "left_outside" | "right_outside");
    let raw_slot = params.get("slot").and_then(Value::as_i64);
    let hotbar = params.get("hotbar").and_then(Value::as_u64).and_then(|v| u8::try_from(v).ok());
    let match_item = params.get("match_item").and_then(Value::as_str).filter(|s| !s.is_empty());
    let match_name = params.get("match_name").and_then(Value::as_str).filter(|s| !s.is_empty());

    let mut results = Vec::with_capacity(targets.len());
    for bot_id in &targets {
        let res: Result<()> = (|| {
            if crate::policy_ops::is_c2s_blocked_for_bot(bot_id, "container_click") {
                bail!("container_click blocked by packet policy on {bot_id}");
            }
            let bot = connected_bot(bot_id)?;
            // Hold ecs.write() once to prevent TOCTOU entity/Inventory removal and out-of-bounds panics.
            let mut ecs = bot.ecs.write();
            let (window_id, menu_len, resolved_slot) = {
                let Some(inv) = ecs.get::<Inventory>(bot.entity) else {
                    bail!("bot {bot_id} has no active inventory");
                };
                let all_slots = inv.menu().slots();
                let slot_opt = if is_outside {
                    None
                } else if match_item.is_some() || match_name.is_some() {
                    let found = find_matching_slot_index(&all_slots, match_item, match_name)
                        .context("no matching item in container")?;
                    Some(found)
                } else {
                    match raw_slot {
                        Some(s) if s >= 0 => Some(u16::try_from(s).context("slot out of u16 range")?),
                        Some(s) => bail!("invalid negative slot {s} (use left_outside/right_outside to drop)"),
                        None => bail!("gui_click requires slot, match_item, or outside action"),
                    }
                };
                if let Some(s) = slot_opt {
                    ensure!(
                        (s as usize) < all_slots.len(),
                        "slot {s} out of bounds for menu with {} slots on {bot_id}",
                        all_slots.len()
                    );
                }
                (inv.id, all_slots.len(), slot_opt)
            };

            let op = parse_click_operation(&action_norm, resolved_slot, hotbar)?;

            // Vanilla SwapClick workaround: Azalea's simulate_click indexes menu directly by hotbar button
            // instead of mapping 0..=8 to hotbar_slots_range() and fails to clear source_slot when empty.
            if let ClickOperation::Swap(SwapClick { source_slot, target_slot }) = op {
                let pkt = {
                    let Some(mut inv) = ecs.get_mut::<Inventory>(bot.entity) else {
                        bail!("bot {bot_id} inventory removed");
                    };
                    // Vanilla ignores ClickType.SWAP when carrying an item on the cursor.
                    ensure!(inv.carried.is_empty(), "cannot swap slot while carrying an item on {bot_id}");
                    let hotbar_start = *inv.menu().hotbar_slots_range().start();
                    let mut pkt = ServerboundContainerClick {
                        container_id: inv.id,
                        state_id: inv.state_id,
                        slot_num: source_slot as i16,
                        button_num: target_slot,
                        click_type: ClickType::Swap,
                        changed_slots: Default::default(),
                        carried_item: HashedStack::from_item_stack(&inv.carried),
                    };
                    if target_slot == 40 && inv.id != 0 {
                        // Offhand swap while a container is open: swap container slot with player offhand (inventory_menu slot 45).
                        let inv_ref = &mut *inv;
                        if let Some(ref mut cm) = inv_ref.container_menu {
                            let src_item = cm.slot(source_slot as usize).cloned().unwrap_or(ItemStack::Empty);
                            let dst_item = inv_ref.inventory_menu.slot(45).cloned().unwrap_or(ItemStack::Empty);
                            if src_item != dst_item {
                                if let Some(s_mut) = cm.slot_mut(source_slot as usize) {
                                    *s_mut = dst_item.clone();
                                }
                                if let Some(o_mut) = inv_ref.inventory_menu.slot_mut(45) {
                                    *o_mut = src_item;
                                }
                                pkt.changed_slots.insert(source_slot, HashedStack::from_item_stack(&dst_item));
                            }
                        }
                    } else {
                        let target_menu_idx: Option<usize> = if target_slot <= 8 {
                            let idx = hotbar_start + target_slot as usize;
                            (idx < menu_len).then_some(idx)
                        } else if target_slot == 40 && inv.id == 0 && 45 < menu_len {
                            Some(45)
                        } else {
                            None
                        };
                        if let Some(t_idx) = target_menu_idx {
                            let src_item = inv.menu().slot(source_slot as usize).cloned().unwrap_or(ItemStack::Empty);
                            let dst_item = inv.menu().slot(t_idx).cloned().unwrap_or(ItemStack::Empty);
                            if src_item != dst_item {
                                if let Some(s_mut) = inv.menu_mut().slot_mut(source_slot as usize) {
                                    *s_mut = dst_item.clone();
                                }
                                if let Some(t_mut) = inv.menu_mut().slot_mut(t_idx) {
                                    *t_mut = src_item.clone();
                                }
                                pkt.changed_slots.insert(source_slot, HashedStack::from_item_stack(&dst_item));
                                pkt.changed_slots.insert(t_idx as u16, HashedStack::from_item_stack(&src_item));
                            }
                        }
                    }
                    pkt
                };
                ecs.trigger(SendGamePacketEvent::new(bot.entity, pkt));
            } else {
                ecs.trigger(ContainerClickEvent {
                    entity: bot.entity,
                    window_id,
                    operation: op,
                });
            }
            Ok(())
        })();
        match res {
            Ok(()) => results.push(json!({"worker": bot_id, "ok": true})),
            Err(e) => results.push(json!({"worker": bot_id, "ok": false, "error": format!("{e:#}")})),
        }
    }
    Ok(json!({ "results": results }))
}

pub fn gui_button(params: &Value) -> Result<Value> {
    let targets = resolve_target_bots(params)?;
    let button_id = params.get("button_id").and_then(Value::as_u64).context("gui_button requires button_id")? as u32;
    let mut results = Vec::with_capacity(targets.len());
    for bot_id in &targets {
        let res: Result<()> = (|| {
            let bot = connected_bot(bot_id)?;
            if crate::policy_ops::is_c2s_blocked_for_bot(bot_id, "container_click") {
                bail!("blocked by packet policy (container_click)");
            }
            let cid = bot.query_self::<&Inventory, _>(|inv| inv.id)?;
            ensure!(cid != 0, "no container open on {bot_id}");
            bot.write_packet(ServerboundContainerButtonClick { container_id: cid, button_id });
            Ok(())
        })();
        match res {
            Ok(()) => results.push(json!({"worker": bot_id, "ok": true})),
            Err(e) => results.push(json!({"worker": bot_id, "ok": false, "error": format!("{e:#}")})),
        }
    }
    Ok(json!({ "results": results }))
}

pub fn gui_rename(params: &Value) -> Result<Value> {
    let targets = resolve_target_bots(params)?;
    let name = params.get("name").and_then(Value::as_str).context("gui_rename requires name")?;
    let mut results = Vec::with_capacity(targets.len());
    for bot_id in &targets {
        let res: Result<()> = (|| {
            let bot = connected_bot(bot_id)?;
            if crate::policy_ops::is_c2s_blocked_for_bot(bot_id, "container_click") {
                bail!("blocked by packet policy (container_click)");
            }
            let cid = bot.query_self::<&Inventory, _>(|inv| inv.id)?;
            ensure!(cid != 0, "no container open on {bot_id}");
            bot.write_packet(ServerboundRenameItem { name: name.to_string() });
            Ok(())
        })();
        match res {
            Ok(()) => results.push(json!({"worker": bot_id, "ok": true})),
            Err(e) => results.push(json!({"worker": bot_id, "ok": false, "error": format!("{e:#}")})),
        }
    }
    Ok(json!({ "results": results }))
}

pub fn gui_beacon(params: &Value) -> Result<Value> {
    let targets = resolve_target_bots(params)?;
    let primary = params.get("primary").and_then(Value::as_u64).map(|v| v as u32);
    let secondary = params.get("secondary").and_then(Value::as_u64).map(|v| v as u32);
    let mut results = Vec::with_capacity(targets.len());
    for bot_id in &targets {
        let res: Result<()> = (|| {
            let bot = connected_bot(bot_id)?;
            if crate::policy_ops::is_c2s_blocked_for_bot(bot_id, "container_click") {
                bail!("blocked by packet policy (container_click)");
            }
            let cid = bot.query_self::<&Inventory, _>(|inv| inv.id)?;
            ensure!(cid != 0, "no container open on {bot_id}");
            bot.write_packet(ServerboundSetBeacon { primary, secondary });
            Ok(())
        })();
        match res {
            Ok(()) => results.push(json!({"worker": bot_id, "ok": true})),
            Err(e) => results.push(json!({"worker": bot_id, "ok": false, "error": format!("{e:#}")})),
        }
    }
    Ok(json!({ "results": results }))
}

pub fn gui_trade(params: &Value) -> Result<Value> {
    let targets = resolve_target_bots(params)?;
    let trade_idx = params.get("index").and_then(Value::as_u64).context("gui_trade requires index")? as u32;
    let mut results = Vec::with_capacity(targets.len());
    for bot_id in &targets {
        let res: Result<()> = (|| {
            let bot = connected_bot(bot_id)?;
            if crate::policy_ops::is_c2s_blocked_for_bot(bot_id, "container_click") {
                bail!("blocked by packet policy (container_click)");
            }
            let cid = bot.query_self::<&Inventory, _>(|inv| inv.id)?;
            ensure!(cid != 0, "no container open on {bot_id}");
            bot.write_packet(ServerboundSelectTrade { item: trade_idx });
            Ok(())
        })();
        match res {
            Ok(()) => results.push(json!({"worker": bot_id, "ok": true})),
            Err(e) => results.push(json!({"worker": bot_id, "ok": false, "error": format!("{e:#}")})),
        }
    }
    Ok(json!({ "results": results }))
}

pub fn gui_close(params: &Value) -> Result<Value> {
    let targets = resolve_target_bots(params)?;
    let without_packet = params.get("without_packet").and_then(Value::as_bool).unwrap_or(false);
    let mut results = Vec::with_capacity(targets.len());
    for bot_id in &targets {
        let res: Result<()> = (|| {
            if !without_packet && crate::policy_ops::is_c2s_blocked_for_bot(bot_id, "container_close") {
                bail!("container_close blocked by packet policy on {bot_id}");
            }
            let bot = connected_bot(bot_id)?;
            {
                let mut ecs = bot.ecs.write();
                let Some(cid) = ecs.get::<Inventory>(bot.entity).map(|inv| inv.id) else {
                    bail!("bot {bot_id} has no active inventory");
                };
                if cid != 0 {
                    if without_packet {
                        ecs.trigger(ClientsideCloseContainerEvent { entity: bot.entity });
                    } else {
                        ecs.trigger(CloseContainerEvent { entity: bot.entity, id: cid });
                    }
                }
                if let Some(mut inv) = ecs.get_mut::<Inventory>(bot.entity) {
                    inv.carried = ItemStack::Empty;
                    inv.state_id = 0;
                }
            }
            clear_gui_meta(bot_id);
            emit_if_ready("gui_update", json!({"worker": bot_id, "event": "close", "without_packet": without_packet}));
            Ok(())
        })();
        match res {
            Ok(()) => results.push(json!({"worker": bot_id, "ok": true})),
            Err(e) => results.push(json!({"worker": bot_id, "ok": false, "error": format!("{e:#}")})),
        }
    }
    Ok(json!({ "results": results, "without_packet": without_packet }))
}

pub fn gui_hotbar(params: &Value) -> Result<Value> {
    let targets = resolve_target_bots(params)?;
    let slot = params.get("slot").and_then(Value::as_u64).context("gui_hotbar requires slot 0..8")?;
    ensure!(slot <= 8, "hotbar slot must be 0..=8");
    let mut results = Vec::with_capacity(targets.len());
    for bot_id in &targets {
        let res: Result<()> = (|| {
            if crate::policy_ops::is_c2s_blocked_for_bot(bot_id, "set_carried_item") {
                bail!("set_carried_item blocked by packet policy on {bot_id}");
            }
            let bot = connected_bot(bot_id)?;
            crate::fleet::safe_set_selected_hotbar_slot(&bot, slot as u8)?;
            Ok(())
        })();
        match res {
            Ok(()) => results.push(json!({"worker": bot_id, "ok": true})),
            Err(e) => results.push(json!({"worker": bot_id, "ok": false, "error": format!("{e:#}")})),
        }
    }
    Ok(json!({ "results": results }))
}

pub fn gui_use_held(params: &Value) -> Result<Value> {
    let targets = resolve_target_bots(params)?;
    let mut results = Vec::with_capacity(targets.len());
    for bot_id in &targets {
        let res: Result<()> = (|| {
            if crate::policy_ops::is_c2s_blocked_for_bot(bot_id, "use_item") {
                bail!("use_item blocked by packet policy on {bot_id}");
            }
            let bot = connected_bot(bot_id)?;
            bot.start_use_item();
            Ok(())
        })();
        match res {
            Ok(()) => results.push(json!({"worker": bot_id, "ok": true})),
            Err(e) => results.push(json!({"worker": bot_id, "ok": false, "error": format!("{e:#}")})),
        }
    }
    Ok(json!({ "results": results }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use azalea::registry::{builtin::ItemKind, item::ItemStackData};

    #[test]
    fn parses_all_click_operation_variants() {
        assert!(matches!(parse_click_operation("left", Some(5), None).unwrap(), ClickOperation::Pickup(PickupClick::Left { slot: Some(5) })));
        assert!(matches!(parse_click_operation("right", None, None).unwrap(), ClickOperation::Pickup(PickupClick::Right { slot: None })));
        assert!(matches!(parse_click_operation("shift_left", Some(2), None).unwrap(), ClickOperation::QuickMove(QuickMoveClick::Left { slot: 2 })));
        assert!(matches!(parse_click_operation("swap", Some(9), Some(40)).unwrap(), ClickOperation::Swap(SwapClick { source_slot: 9, target_slot: 40 })));
        assert!(matches!(parse_click_operation("drop", Some(1), None).unwrap(), ClickOperation::Throw(ThrowClick::Single { slot: 1 })));
        assert!(matches!(parse_click_operation("drop_all", Some(1), None).unwrap(), ClickOperation::Throw(ThrowClick::All { slot: 1 })));
        assert!(matches!(parse_click_operation("pickup_all", Some(3), None).unwrap(), ClickOperation::PickupAll(PickupAllClick { slot: 3, reversed: false })));
        assert!(parse_click_operation("bogus", Some(0), None).is_err());
    }

    #[test]
    fn item_stack_serializes_with_canonical_minecraft_identifier() {
        assert_eq!(item_stack_json(&ItemStack::Empty), Value::Null);
        let stack = ItemStack::Present(ItemStackData::new(ItemKind::DiamondSword, 1));
        let v = item_stack_json(&stack);
        assert_eq!(v["item"], "minecraft:diamond_sword");
        assert_eq!(v["count"], 1);
    }

    #[test]
    fn shared_gui_item_matcher_finds_item_across_different_slots() {
        let slots = vec![
            ItemStack::Empty,
            ItemStack::Present(ItemStackData::new(ItemKind::Compass, 1)),
            ItemStack::Present(ItemStackData::new(ItemKind::GoldIngot, 64)),
        ];
        assert_eq!(find_matching_slot_index(&slots, Some("gold_ingot"), None), Some(2));
        assert_eq!(find_matching_slot_index(&slots, Some("minecraft:compass"), None), Some(1));
        assert_eq!(find_matching_slot_index(&slots, Some("emerald"), None), None);
    }
}
