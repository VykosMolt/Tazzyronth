//! Menu snapshots, matching by observed contents, and the clicks themselves.
use std::{borrow::Cow, collections::BTreeSet, time::Duration};

use anyhow::{Result, anyhow, bail, ensure};
use azalea::{
    BlockPos, Client, Vec3,
    bot::direction_looking_at,
    core::hit_result::HitResult,
    entity::inventory::Inventory,
    interact::pick::pick_block,
    registry::item::components::{CustomName, Lore},
    world::ChunkStorage,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::sleep;

use crate::config::{Gauge, ItemMatch, Step};

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Slot {
    pub slot: usize,
    pub item: String,
    pub count: i32,
    pub name: Option<String>,
    pub lore: Vec<String>,
}

/// What the server showed us. Only the container's own slots, never the player inventory.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub id: i32,
    pub state_id: u32,
    pub kind: String,
    pub title: String,
    pub slots: Vec<Slot>,
}

fn norm(s: &str) -> String {
    s.trim_start_matches("minecraft:").chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

impl ItemMatch {
    pub fn matches(&self, s: &Slot) -> bool {
        self.item.as_ref().is_none_or(|i| norm(i) == norm(&s.item))
            && self.name.as_ref().is_none_or(|n| s.name.as_ref().is_some_and(|x| x.contains(n.as_str())))
            && self.lore.as_ref().is_none_or(|l| s.lore.iter().any(|x| x.contains(l.as_str())))
    }
}

/// The one slot that matches. Zero or several is an error: never guess.
fn unique<'a>(m: &ItemMatch, snap: &'a Snapshot) -> Result<&'a Slot> {
    let hits: Vec<&Slot> = snap.slots.iter().filter(|s| m.matches(s)).collect();
    match hits.as_slice() {
        [one] => Ok(one),
        [] => bail!("no item matching {m:?} in menu {:?}", snap.title),
        many => bail!("{} items match {m:?} in menu {:?}", many.len(), snap.title),
    }
}

impl Step {
    /// Check this is the expected menu and return the slot to click.
    pub fn find(&self, snap: &Snapshot) -> Result<usize> {
        if let Some(t) = &self.title {
            ensure!(snap.title.contains(t.as_str()), "menu title {:?} does not contain {t:?}", snap.title);
        }
        if let Some(k) = &self.kind {
            ensure!(norm(k) == norm(&snap.kind), "menu type is {}, expected {k}", snap.kind);
        }
        Ok(unique(&self.click, snap)?.slot)
    }
}

impl Gauge {
    pub fn read(&self, snap: &Snapshot) -> Result<f64> {
        let slot = unique(&self.item, snap)?;
        if self.sum_lore {
            if let Some(ig) = &self.ignore_lore {
                ensure!(
                    slot.lore.iter().any(|l| l.contains(ig.as_str())),
                    "no lore line containing {:?} on {:?}",
                    ig,
                    slot.name
                );
            }
            let total: f64 = slot
                .lore
                .iter()
                .filter(|l| self.ignore_lore.as_ref().is_none_or(|ig| !l.contains(ig.as_str())))
                .filter_map(|l| match &self.lore {
                    Some(prefix) => l.split_once(prefix.as_str()).and_then(|(_, rest)| parse_number(rest)),
                    None => parse_number(l),
                })
                .fold(0.0, |a, b| a + b);
            return Ok(total);
        }
        let marker = self.lore.as_deref().ok_or_else(|| anyhow!("gauge has no lore marker"))?;
        let line = slot
            .lore
            .iter()
            .find_map(|l| l.split_once(marker).map(|(_, rest)| rest))
            .ok_or_else(|| anyhow!("no lore line containing {:?} on {:?}", marker, slot.name))?;
        parse_number(line).ok_or_else(|| anyhow!("no number after {:?} in {line:?}", marker))
    }
}

/// What an approved menu always contains. Learned from fixtures: approving again
/// keeps only what every fixture had, so contents that vary drop out.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Fingerprint {
    pub kind: String,
    /// None once approved fixtures disagreed on it.
    pub title: Option<String>,
    /// (slot, item, custom name)
    pub items: BTreeSet<(usize, String, String)>,
    /// (slot, item, joined lore) for buttons whose custom name varies dynamically (e.g. a price).
    #[serde(default)]
    pub lore_items: BTreeSet<(usize, String, String)>,
}

/// SmartSpawner prefixes the menu title and spawner icon name with the stack size.
fn fingerprint_label<'a>(label: &'a str, step: Option<&Step>) -> Cow<'a, str> {
    let unchanged = Cow::Borrowed(label);
    if !step.is_some_and(|step| step.spawner_stack_size_varies) {
        return unchanged;
    }
    let Some((count, name)) = label.split_once(' ') else { return unchanged };
    let Some((mob, suffix)) = name.rsplit_once(' ') else { return unchanged };
    if count.is_empty() || !count.bytes().all(|c| c.is_ascii_digit()) || mob.is_empty() || mob.trim() != mob {
        return unchanged;
    }
    let singular = match suffix {
        "Spawner" | "Spawnerѕ" | "Spawners" => "Spawner",
        "ѕᴘᴀᴡɴᴇʀ" | "ѕᴘᴀᴡɴᴇʀѕ" => "ѕᴘᴀᴡɴᴇʀ",
        _ => return unchanged,
    };
    if count == "1" && suffix == singular {
        unchanged
    } else {
        Cow::Owned(format!("1 {mob} {singular}"))
    }
}

impl Fingerprint {
    #[cfg(test)]
    pub fn of(snap: &Snapshot) -> Self {
        Self::of_step(snap, None)
    }

    /// Like `of`, but if `step`'s click matcher identifies a button by lore without
    /// pinning its custom name (such as a confirm button whose name is a live dollar
    /// total), fingerprint that slot by its item and lore instead of its volatile name.
    pub fn of_step(snap: &Snapshot, step: Option<&Step>) -> Self {
        let mut items = BTreeSet::new();
        let mut lore_items = BTreeSet::new();
        let dynamic_button = |s: &Slot| step.is_some_and(|st| st.click.name.is_none() && st.click.lore.is_some() && st.click.matches(s));
        for s in &snap.slots {
            if dynamic_button(s) {
                lore_items.insert((s.slot, s.item.clone(), s.lore.join("\n")));
            } else if let Some(name) = &s.name {
                items.insert((s.slot, s.item.clone(), fingerprint_label(name, step).into_owned()));
            }
        }
        Self { kind: snap.kind.clone(), title: Some(fingerprint_label(&snap.title, step).into_owned()), items, lore_items }
    }

    fn named_items(&self, step: Option<&Step>) -> BTreeSet<(usize, &str, Cow<'_, str>)> {
        self.items.iter().map(|(slot, item, name)| (*slot, item.as_str(), fingerprint_label(name, step))).collect()
    }

    pub fn merge(&self, other: &Self, step: Option<&Step>) -> Result<Self> {
        ensure!(self.kind == other.kind, "menu type changed from {} to {}", self.kind, other.kind);
        let title = self.title.as_deref().map(|title| fingerprint_label(title, step));
        let other_title = other.title.as_deref().map(|title| fingerprint_label(title, step));
        let items = self.named_items(step);
        let other_items = other.named_items(step);
        Ok(Self {
            kind: self.kind.clone(),
            title: title.filter(|title| Some(title) == other_title.as_ref()).map(Cow::into_owned),
            items: items.intersection(&other_items).map(|(slot, item, name)| (*slot, (*item).to_owned(), name.to_string())).collect(),
            lore_items: self.lore_items.intersection(&other.lore_items).cloned().collect(),
        })
    }

    /// Fails when the menu is not the approved one.
    pub fn check(&self, snap: &Snapshot, step: Option<&Step>) -> Result<()> {
        ensure!(self.kind == snap.kind, "menu type is {}, approved was {}", snap.kind, self.kind);
        if let Some(t) = &self.title {
            ensure!(fingerprint_label(t, step) == fingerprint_label(&snap.title, step), "menu title is {:?}, approved was {t:?}", snap.title);
        }
        let seen_named: BTreeSet<_> = snap
            .slots
            .iter()
            .filter_map(|s| Some((s.slot, s.item.as_str(), fingerprint_label(s.name.as_deref()?, step))))
            .collect();
        let seen_lore: BTreeSet<(usize, String, String)> =
            snap.slots.iter().filter(|s| !s.lore.is_empty()).map(|s| (s.slot, s.item.clone(), s.lore.join("\n"))).collect();
        let mut missing: Vec<String> = self
            .named_items(step)
            .difference(&seen_named)
            .take(3)
            .map(|(slot, item, name)| format!("{item} {name:?} in slot {slot}"))
            .collect();
        if missing.len() < 3 {
            missing.extend(
                self.lore_items
                    .difference(&seen_lore)
                    .take(3 - missing.len())
                    .map(|(slot, item, lore)| format!("{item} (lore {lore:?}) in slot {slot}")),
            );
        }
        ensure!(missing.is_empty(), "menu {:?} differs from the approved one: missing {}", snap.title, missing.join(", "));
        Ok(())
    }
}

/// First number in the text: "$1,234.5" -> 1234.5, "1.2K" -> 1200.
pub fn parse_number(s: &str) -> Option<f64> {
    let s = s.trim_start_matches(|c: char| !c.is_ascii_digit());
    let end = s.find(|c: char| !(c.is_ascii_digit() || c == ',' || c == '.')).unwrap_or(s.len());
    let n: f64 = s[..end].replace(',', "").trim_end_matches('.').parse().ok()?;
    let scale = match s[end..].chars().next().map(|c| c.to_ascii_uppercase()) {
        Some('K') => 1e3,
        Some('M') => 1e6,
        Some('B') => 1e9,
        Some('T') => 1e12,
        _ => 1.0,
    };
    Some(n * scale)
}

/// The open container, or None when only the player inventory is open.
pub fn snapshot(bot: &Client) -> Result<Option<Snapshot>> {
    Ok(bot.query_self::<&Inventory, _>(|inv| {
        let menu = inv.container_menu.as_ref().filter(|_| inv.id != 0)?;
        let debug = format!("{menu:?}");
        Some(Snapshot {
            id: inv.id,
            state_id: inv.state_id,
            kind: debug.split(|c: char| !c.is_alphanumeric()).next().unwrap_or_default().to_string(),
            title: inv.container_menu_title.as_ref().map(|t| t.to_string()).unwrap_or_default(),
            slots: menu
                .contents()
                .iter()
                .enumerate()
                .filter_map(|(slot, stack)| {
                    let d = stack.as_present()?;
                    Some(Slot {
                        slot,
                        item: format!("{:?}", d.kind),
                        count: d.count,
                        name: d.get_component::<CustomName>().map(|n| n.name.to_string()),
                        lore: d.get_component::<Lore>().map(|l| l.lines.iter().map(|x| x.to_string()).collect()).unwrap_or_default(),
                    })
                })
                .collect(),
        })
    })?)
}

/// Everything the server sent for the open menu, for the fixture file.
pub fn fixture(bot: &Client) -> Result<Option<Value>> {
    let Some(snap) = snapshot(bot)? else { return Ok(None) };
    let raw = bot.query_self::<&Inventory, _>(|inv| {
        let slots: Vec<Value> = inv
            .container_menu
            .iter()
            .flat_map(|m| m.contents())
            .enumerate()
            .filter(|(_, stack)| stack.is_present())
            .map(|(slot, stack)| {
                let Some(d) = stack.as_present() else {
                    return json!({"slot": slot, "stack": Value::Null});
                };
                json!({
                    "slot": slot,
                    "stack": {
                        "item": format!("{:?}", d.kind),
                        "count": d.count,
                        "name": d.get_component::<CustomName>().map(|n| n.name.to_string()),
                        "lore": d.get_component::<Lore>().map(|l| l.lines.iter().map(|x| x.to_string()).collect::<Vec<_>>()).unwrap_or_default(),
                        "components": format!("{:?}", d.component_patch),
                    }
                })
            })
            .collect();
        json!({"title": serde_json::to_value(&inv.container_menu_title).unwrap_or(Value::Null), "slots": slots})
    })?;
    Ok(Some(json!({"menu": snap, "raw": raw})))
}

// Plugin menus often fill in or refresh their items over several ticks after opening.
// Wait until the snapshot stops changing for 300 ms (up to 1.5 s max).
async fn settled(bot: &Client) -> Result<Option<Snapshot>> {
    sleep(Duration::from_millis(200)).await;
    let mut prev = snapshot(bot)?;
    let mut stable = 0u32;
    for _ in 0..13 {
        let Some(p) = &prev else { return Ok(None) };
        sleep(Duration::from_millis(100)).await;
        let cur = snapshot(bot)?;
        match &cur {
            None => return Ok(None),
            Some(c) if (c.id, c.state_id, c.slots.len()) == (p.id, p.state_id, p.slots.len()) => {
                stable += 1;
                if stable >= 3 {
                    return Ok(cur);
                }
            }
            Some(_) => {
                prev = cur;
                stable = 0;
            }
        }
    }
    Ok(prev)
}

pub fn close(bot: &Client) {
    if let Ok(inv) = bot.get_inventory()
        && inv.id() != 0
    {
        inv.close();
    }
}

const BLOCK_REACH: f64 = 4.5;

fn visible_block_target(chunks: &ChunkStorage, eye: Vec3, pos: BlockPos) -> Option<Vec3> {
    // Keep the aim point inside each face so small look-angle rounding still hits the block.
    const FACE: f64 = 7.0 / 16.0;
    let center = pos.center();
    [
        Vec3::ZERO,
        Vec3::new(FACE, 0.0, 0.0),
        Vec3::new(-FACE, 0.0, 0.0),
        Vec3::new(0.0, FACE, 0.0),
        Vec3::new(0.0, -FACE, 0.0),
        Vec3::new(0.0, 0.0, FACE),
        Vec3::new(0.0, 0.0, -FACE),
    ]
    .into_iter()
    .map(|offset| center + offset)
    .find(|&target| {
        let hit = pick_block(direction_looking_at(eye, target), eye, chunks, BLOCK_REACH);
        !hit.miss && hit.block_pos == pos
    })
}

/// Right-click the block with an empty hand and return the menu it opens.
pub async fn open_root(bot: &Client, pos: BlockPos) -> Result<Snapshot> {
    let reach = bot.eye_position()?.distance_to(pos.center());
    ensure!(reach <= BLOCK_REACH, "block is {reach:.1} blocks from the worker, out of reach");
    // A held item can turn the right-click into placing or stacking.
    if !bot.get_held_item()?.is_empty() {
        let slots = bot.menu()?.slots();
        let free = (36..45).find(|&i| slots.get(i).is_some_and(|s| s.is_empty())).ok_or_else(|| anyhow!("no empty hotbar slot to hold"))?;
        crate::fleet::safe_set_selected_hotbar_slot(bot, (free - 36) as u8)?;
        sleep(Duration::from_millis(150)).await;
    }
    if snapshot(bot)?.is_some() {
        close(bot);
        sleep(Duration::from_millis(150)).await;
    }
    let looking = || matches!(bot.hit_result(), Ok(HitResult::Block(r)) if !r.miss && r.block_pos == pos);
    if !looking() {
        let eye = bot.eye_position()?;
        let world = bot.world()?;
        let target = visible_block_target(&world.read().chunks, eye, pos)
            .ok_or_else(|| anyhow!("block {pos:?} is obscured from the worker's position"))?;
        bot.look_at(target);
        sleep(Duration::from_millis(150)).await;
    }
    ensure!(looking(), "worker could not aim at block {pos:?}");
    bot.start_use_item();
    // Wait up to 5 s for an actual container menu (id != 0) with items loaded.
    // Azalea's open_container_at wakes prematurely on unrelated id == 0 player-inventory syncs.
    for _ in 0..100 {
        sleep(Duration::from_millis(50)).await;
        if let Some(s) = snapshot(bot)?
            && !s.slots.is_empty()
        {
            break;
        }
    }
    settled(bot).await?.ok_or_else(|| anyhow!("no menu opened"))
}

pub enum After {
    /// A different menu opened.
    Menu(Snapshot),
    /// Still the menu that was clicked.
    Same,
    Closed,
}

/// Left-click a slot of the menu in `prev` and wait for what the server does next.
pub async fn click(bot: &Client, prev: &Snapshot, slot: usize) -> Result<After> {
    let inv = bot.get_inventory()?;
    ensure!(inv.id() == prev.id, "menu changed before the click");
    inv.left_click(slot);
    for _ in 0..40 {
        sleep(Duration::from_millis(50)).await;
        match snapshot(bot)? {
            None => return Ok(After::Closed),
            Some(s) if s.id != prev.id && !s.slots.is_empty() => break,
            Some(_) => {}
        }
    }
    Ok(match settled(bot).await? {
        None => After::Closed,
        Some(s) if s.id == prev.id => After::Same,
        Some(s) => After::Menu(s),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aims_at_a_spawner_face_below_an_overhang() {
        use azalea::{core::position::ChunkPos, registry::builtin::BlockKind, world::Chunk};

        let pos = BlockPos::new(4, 0, 4);
        let eye = Vec3::new(4.30, 1.62, 5.47);
        let mut chunks = ChunkStorage::new(384, -64);
        let _chunk = chunks.upsert(ChunkPos::from(pos), Chunk::default());
        chunks.set_block_state(pos, BlockKind::Spawner.into()).unwrap();
        let water = BlockPos::new(4, 0, 5);
        chunks.set_block_state(water, BlockKind::Water.into()).unwrap();
        assert_eq!(visible_block_target(&chunks, eye, pos), Some(pos.center()));

        let overhang = BlockPos::new(4, 1, 4);
        chunks.set_block_state(overhang, BlockKind::Stone.into()).unwrap();
        let center_hit = pick_block(direction_looking_at(eye, pos.center()), eye, &chunks, BLOCK_REACH);
        assert_eq!(center_hit.block_pos, overhang);
        let target = visible_block_target(&chunks, eye, pos).unwrap();
        assert_eq!(pick_block(direction_looking_at(eye, target), eye, &chunks, BLOCK_REACH).block_pos, pos);

        chunks.set_block_state(water, BlockKind::Stone.into()).unwrap();
        assert_eq!(visible_block_target(&chunks, eye, pos), None);
    }

    fn slot(slot: usize, item: &str, name: &str, lore: &[&str]) -> Slot {
        Slot { slot, item: item.into(), count: 1, name: Some(name.into()), lore: lore.iter().map(|s| s.to_string()).collect() }
    }

    fn menu() -> Snapshot {
        Snapshot {
            id: 1,
            state_id: 1,
            kind: "Generic9x3".into(),
            title: "ᴢᴏᴍʙɪᴇ ꜱᴘᴀᴡɴᴇʀ".into(),
            slots: vec![
                slot(11, "Chest", "ᴏᴘᴇɴ ꜱᴛᴏʀᴀɢᴇ", &[]),
                slot(13, "ZombieHead", " ꜱᴘᴀᴡɴᴇʀ ɪɴꜰᴏʀᴍᴀᴛɪᴏɴ", &["", "   • Storage: 12%", "   • Sell value: $1,234.50"]),
                slot(15, "ExperienceBottle", "ᴄᴏʟʟᴇᴄᴛ ᴇxᴘ", &["  • Stored EXP: 0/1K"]),
            ],
        }
    }

    fn m(item: Option<&str>, name: Option<&str>) -> ItemMatch {
        ItemMatch { item: item.map(Into::into), name: name.map(Into::into), lore: None }
    }

    #[test]
    fn numbers() {
        assert_eq!(parse_number(" $0"), Some(0.0));
        assert_eq!(parse_number("$1,234.50"), Some(1234.5));
        assert_eq!(parse_number(" 1.2K coins"), Some(1200.0));
        assert_eq!(parse_number("3M"), Some(3e6));
        assert_eq!(parse_number(" 0/1K"), Some(0.0));
        assert_eq!(parse_number("17."), Some(17.0));
        assert_eq!(parse_number("none"), None);
    }

    #[test]
    fn step_finds_the_action_by_content_not_position() {
        let step = Step {
            title: Some("ꜱᴘᴀᴡɴᴇʀ".into()),
            kind: Some("generic_9x3".into()),
            click: m(Some("minecraft:chest"), Some("ꜱᴛᴏʀᴀɢᴇ")),
            max_clicks: 1,
            spawner_stack_size_varies: false,
        };
        assert_eq!(step.find(&menu()).unwrap(), 11);
        let mut moved = menu();
        moved.slots[0].slot = 20;
        assert_eq!(step.find(&moved).unwrap(), 20);
    }

    #[test]
    fn step_refuses_a_menu_that_differs() {
        let step = Step {
            title: Some("ꜱᴘᴀᴡɴᴇʀ".into()),
            kind: None,
            click: m(Some("chest"), None),
            max_clicks: 1,
            spawner_stack_size_varies: false,
        };
        let mut other = menu();
        other.title = "Auction House".into();
        assert!(step.find(&other).is_err());
        let mut gone = menu();
        gone.slots.remove(0);
        assert!(step.find(&gone).is_err());
        let mut twice = menu();
        twice.slots.push(slot(12, "Chest", "x", &[]));
        assert!(step.find(&twice).is_err());
        let wrong_kind = Step {
            title: None,
            kind: Some("generic_9x6".into()),
            click: m(Some("chest"), None),
            max_clicks: 1,
            spawner_stack_size_varies: false,
        };
        assert!(wrong_kind.find(&menu()).is_err());
    }

    #[test]
    fn fingerprint_learns_what_is_stable() {
        let first = Fingerprint::of(&menu());
        assert!(first.check(&menu(), None).is_ok());
        // an unnamed item (stored loot) is not part of it
        let mut loot = menu();
        loot.slots.push(Slot { slot: 0, item: "RottenFlesh".into(), count: 64, name: None, lore: vec![] });
        assert_eq!(Fingerprint::of(&loot), first);
        // a missing button is a different menu
        let mut gone = menu();
        gone.slots.remove(2);
        assert!(first.check(&gone, None).is_err());
        // a second approval with a changed title and one renamed item relaxes exactly those
        let mut second = menu();
        second.title = "ᴢᴏᴍʙɪᴇ ꜱᴘᴀᴡɴᴇʀ x2".into();
        second.slots[2].name = Some("other".into());
        let merged = first.merge(&Fingerprint::of(&second), None).unwrap();
        assert_eq!((merged.title.clone(), merged.items.len()), (None, 2));
        assert!(merged.check(&second, None).is_ok() && merged.check(&menu(), None).is_ok());
        let mut other_kind = menu();
        other_kind.kind = "Generic9x6".into();
        assert!(merged.check(&other_kind, None).is_err());
        assert!(first.merge(&Fingerprint::of(&other_kind), None).is_err());
    }

    #[test]
    fn gauge_reads_the_number_after_the_marker() {
        let g = Gauge { item: m(None, Some("ɪɴꜰᴏʀᴍᴀᴛɪᴏɴ")), lore: Some("Sell value:".into()), sum_lore: false, ignore_lore: None };
        assert_eq!(g.read(&menu()).unwrap(), 1234.5);
        let missing = Gauge { item: m(None, Some("ɪɴꜰᴏʀᴍᴀᴛɪᴏɴ")), lore: Some("Balance:".into()), sum_lore: false, ignore_lore: None };
        assert!(missing.read(&menu()).is_err());
    }

    #[test]
    fn smart_spawner_and_confirm_sell_match_and_fingerprint() {
        let spawner = |lore: &[&str], loot: bool| {
            let mut slots = vec![];
            if loot {
                slots.push(Slot { slot: 0, item: "Bone".into(), count: 21, name: None, lore: vec!["~$ 4.2K".into()] });
            }
            slots.push(slot(48, "GoldIngot", "Sell All", &["Click to sell all loot"]));
            slots.push(slot(49, "SkeletonSkull", "1 ѕᴋᴇʟᴇᴛᴏɴ Spawner", lore));
            slots.push(slot(50, "Dropper", "Drop Loot", &["Click to drop all loot on the page"]));
            Snapshot { id: 1, state_id: 2, kind: "Generic9x6".into(), title: "1 ѕᴋᴇʟᴇᴛᴏɴ ѕᴘᴀᴡɴᴇʀ".into(), slots }
        };
        let gauge = Gauge { item: m(None, Some("Spawner")), lore: None, sum_lore: true, ignore_lore: Some("filled".into()) };
        assert_eq!(gauge.read(&spawner(&["(0% filled)"], false)).unwrap(), 0.0);
        assert_eq!(gauge.read(&spawner(&["2 Bone", "(0% filled)"], true)).unwrap(), 2.0);
        assert_eq!(gauge.read(&spawner(&["11 Arrows", "22 Bones", "(1% filled)"], true)).unwrap(), 33.0);
        assert_eq!(gauge.read(&spawner(&["1.5K Arrows", "2K Bones", "(100% filled)"], true)).unwrap(), 3500.0);
        assert!(gauge.read(&spawner(&["no marker"], false)).is_err());

        let root = Step {
            title: Some("ѕᴘᴀᴡɴᴇʀ".into()),
            kind: Some("generic_9x6".into()),
            click: m(Some("gold_ingot"), Some("Sell All")),
            max_clicks: 1,
            spawner_stack_size_varies: true,
        };
        let single = spawner(&["2 Bone", "(0% filled)"], false);
        let mut full = single.clone();
        full.title = "128 ѕᴋᴇʟᴇᴛᴏɴ ѕᴘᴀᴡɴᴇʀѕ".into();
        full.slots[1].name = Some("128 ѕᴋᴇʟᴇᴛᴏɴ Spawnerѕ".into());
        let fingerprint = Fingerprint::of_step(&single, Some(&root));
        assert!(fingerprint.check(&full, Some(&root)).is_ok());
        assert!(fingerprint.check(&full, None).is_err());
        assert_eq!(Fingerprint::of_step(&full, Some(&root)), fingerprint);

        let legacy = Fingerprint::of(&full);
        assert!(legacy.check(&single, Some(&root)).is_ok());
        assert_eq!(legacy.merge(&fingerprint, Some(&root)).unwrap(), fingerprint);

        let mut wrong_mob = full.clone();
        wrong_mob.slots[1].name = Some("128 ᴢᴏᴍʙɪᴇ Spawnerѕ".into());
        assert!(fingerprint.check(&wrong_mob, Some(&root)).is_err());
        full.slots[0].name = Some("Drop All".into());
        assert!(fingerprint.check(&full, Some(&root)).is_err());

        let confirm = |price: &str, lore: &str| Snapshot {
            id: 2,
            state_id: 3,
            kind: "Generic9x3".into(),
            title: "Confirm Sell".into(),
            slots: vec![
                slot(11, "RedStainedGlassPane", "Cancel", &["Click to cancel"]),
                slot(13, "SkeletonSkull", "Loot", &["10 Arrows", "21 Bones"]),
                slot(15, "LimeStainedGlassPane", price, &[lore]),
            ],
        };
        let step = Step {
            title: Some("Confirm Sell".into()),
            kind: Some("generic_9x3".into()),
            click: ItemMatch { item: Some("lime_stained_glass_pane".into()), name: None, lore: Some("Click to sell items".into()) },
            max_clicks: 2,
            spawner_stack_size_varies: false,
        };
        let fp = Fingerprint::of_step(&confirm("~$ 175.9", "Click to sell items"), Some(&step));
        assert_eq!((fp.items.len(), fp.lore_items.len()), (2, 1));
        assert_eq!(step.find(&confirm("~$ 3.7k", "Click to sell items")).unwrap(), 15);
        assert!(fp.check(&confirm("~$ 3.7k", "Click to sell items"), Some(&step)).is_ok());
        assert!(fp.check(&confirm("~$ 3.7k", "Click to delete items"), Some(&step)).is_err());
    }
}
