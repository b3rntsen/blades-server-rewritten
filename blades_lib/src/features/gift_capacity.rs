//! Gifted gear and a full backpack: grant what fits, remember the rest, pay it
//! later (tracker #499, HauDrauf's rule, approved by the owner 2026-11-23).
//!
//! # Why the server has to do this
//!
//! The backpack limit is the client's, not ours: no handler checks space, and
//! retail has no "inventory full" error. A player at the limit who is handed
//! gear cannot see it or loses what they do next (tracker #256), and a backpack
//! far over the limit stops the character loading at all (387 items loaded,
//! 397 did not). A gift of twelve armour pieces to every player is exactly the
//! case that hurts, so for a gift that carries a [`GearCapRule`] the claim
//! grants only the gear that keeps the backpack within the rule's limit of
//! its capacity, and files the rest on the character as [`DeferredGiftGear`].
//!
//! Only gear is held back. Currencies and stackables (decorations, materials,
//! soul gems) take no backpack slot and are always paid in full.
//!
//! # What "capacity" is
//!
//! The client's own sum (`PlayerActor.GetPlayerInventoryCapacity`,
//! `InventoryData` in the `common` bundle):
//!
//! ```text
//! capacity = 40                              _initialPlayerInventorySize
//!          + 10 x inventoryLevel (0..=11)    _playerInventoryLevelList._capacity
//!          + Load Bearer perk bonus          10 at rank 1, +5 a rank, 50 at rank 9
//! ```
//!
//! Tiers 1-8 are retail's (40 + 80 = 120 at the top); tiers 9-11 are the three
//! +10 tiers of tracker #469, which the shipped asset pack adds. Level 12 is
//! the New Year row (`_capacity` 460, 500 in all), which every character is
//! served during the New Year window ([`crate::features::new_year_backpack`]). Checked against
//! a live character: inventory level 8 with Load Bearer rank 3 is 140, the
//! number that player's client shows.
//!
//! # What counts against it
//!
//! The instanced items in the backpack (`inventory.backpack.items`): weapons,
//! armour, shields, rings and jewellery that are not equipped. Equipped gear
//! lives in the loadout and stackables are counts, not slots; neither counts.
//!
//! Both numbers are deliberately the cautious reading. A bonus the server does
//! not know of can only make the real capacity larger, so the worst a wrong
//! guess does is hold a piece back until later, never push a backpack over.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use std::collections::HashMap;

use crate::economy::{RewardGrant, RewardItem};
use crate::features::gifts;
use crate::features::new_year_backpack;
use crate::features::repair::RepairData;
use crate::game_data::GameDataItem;
use crate::static_data::{GiftDef, GiftItem};
use crate::user_data::{CompleteCharacter, CompleteInventory, ItemSingleProperty};

/// Backpack slots every character starts with (`_initialPlayerInventorySize`).
pub const BASE_BACKPACK_SLOTS: u64 = 40;

/// Slots each bought backpack tier adds (`_capacity` is 10 x the tier).
pub const SLOTS_PER_BACKPACK_TIER: u64 = 10;

/// The Load Bearer perk ("Increases inventory size by {0}").
pub const LOAD_BEARER_PERK: Uuid = Uuid::from_u128(0x7f0c9202_2130_4376_aa17_890c25040e7b);

/// Highest Load Bearer rank the game data holds.
pub const LOAD_BEARER_MAX_RANK: u64 = 9;

/// Slots Load Bearer adds at `rank`: 10, 15, … 50 for ranks 1-9 (the perk's
/// `bonusValue` ladder), nothing unlearned.
pub fn load_bearer_slots(rank: u64) -> u64 {
    match rank.min(LOAD_BEARER_MAX_RANK) {
        0 => 0,
        rank => 5 + 5 * rank,
    }
}

/// The character's learned Load Bearer rank (`character.abilities` is
/// `{abilityId: rank}`), 0 when it is not learned or the map is missing.
fn load_bearer_rank(abilities: &Value) -> u64 {
    abilities
        .get(LOAD_BEARER_PERK.to_string())
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

/// How many gear items this character's backpack holds at `now`, as their
/// client counts it: from the inventory level the client is SERVED, which in
/// the New Year window is the New Year level
/// ([`crate::features::new_year_backpack`]), so a gift measures against the
/// same 500 the player sees.
pub fn backpack_capacity(character: &CompleteCharacter, now: i64) -> u64 {
    let served = new_year_backpack::served_inventory_level(character.inventory_level, now);
    BASE_BACKPACK_SLOTS
        + new_year_backpack::level_capacity(served)
        + load_bearer_slots(load_bearer_rank(&character.abilities))
}

/// The starter gear every character is created with (`server/src/character.rs`)
/// and the Initial Dagger of the same set. They carry the client's
/// `_initialItem` tag, so the client does not count them against the backpack.
pub const INITIAL_ITEMS: [Uuid; 3] = [
    Uuid::from_u128(0x42b6fad8_5ac9_4215_aeff_133715c4c22e), // Items.Name.InitialArmor
    Uuid::from_u128(0x2571f818_6ae4_4355_b89a_4a6253089e6c), // Items.Name.InitialBoots
    Uuid::from_u128(0xd0386ef9_9e0f_47a8_b091_976def4d63b2), // Items.Name.InitialDagger
];

/// Whether the client leaves an item of this template out of the backpack count.
pub fn is_initial_item(template: Uuid) -> bool {
    INITIAL_ITEMS.contains(&template)
}

/// How many slots the backpack uses now, as the client counts them: its
/// instanced items, less the starter (Initial) gear.
///
/// The client's `ItemContainer.GetItemsUsedSpace` (libil2cpp RVA `0x1E5CBA4`)
/// skips every item whose `Item.IsHiddenInInventory` or `Item.IsInitialItem`
/// is true before it adds the item's space. Counting the starter set put the
/// server two slots above the number the player sees (board item 47,
/// HauDrauf 2026-12-28: 169 shown, 171 counted, so "keep 3 free" let him take
/// one weapon at a time instead of three).
pub fn backpack_used(inventory: &CompleteInventory) -> u64 {
    inventory
        .backpack
        .items
        .0
        .values()
        .filter(|item| !is_initial_item(item.item_template_id))
        .count() as u64
}

/// How far gifted gear may fill the backpack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GearLimit {
    /// Gear fills at most this share of the capacity, in percent (rounded
    /// down): the arena events' 95 % rule (tracker #526).
    FillPercent(u64),
    /// Gear fills the backpack up to capacity minus this many slots: the
    /// December calendar's "until only 3 slots are free" (tracker #499,
    /// HauDrauf 2026-11-29: players did not understand 95 %).
    KeepFree(u64),
}

impl GearLimit {
    /// The backpack fill gifted gear may reach under this limit.
    pub fn slots(self, capacity: u64) -> u64 {
        match self {
            GearLimit::FillPercent(percent) => capacity * percent.min(100) / 100,
            GearLimit::KeepFree(free) => capacity.saturating_sub(free),
        }
    }
}

/// A gift whose gear must leave room in the backpack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GearCapRule {
    /// How far gifted gear may fill the backpack.
    pub limit: GearLimit,
    /// Unix seconds from which gear that did not fit is paid out.
    pub payable_from_secs: i64,
}

/// The rule a gift carries, if it carries one.
///
/// Only the two armour gifts of the December 2026 calendar do
/// ([`crate::features::december_2026`]). An authored, static or season gift
/// carries none and is paid exactly as before.
pub fn rule_for(gift_id: Uuid) -> Option<GearCapRule> {
    crate::features::december_2026::gear_cap_rule(gift_id)
}

/// How many more gear items fit while the backpack stays within `limit`.
/// 0 when it is already there or beyond.
pub fn gear_room(
    character: &CompleteCharacter,
    inventory: &CompleteInventory,
    limit: GearLimit,
    now: i64,
) -> u64 {
    limit
        .slots(backpack_capacity(character, now))
        .saturating_sub(backpack_used(inventory))
}

/// Gear a gift owed a character and could not hand over without overfilling
/// the backpack. One entry is `quantity` identical pieces.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DeferredGiftGear {
    /// The gift that owed it, for the audit trail.
    pub gift_id: Uuid,
    pub item_template_id: Uuid,
    pub quantity: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arcane_tier: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub enchanting: Vec<ItemSingleProperty>,
    /// Unix seconds from which this may be paid.
    pub payable_from_secs: i64,
}

/// Hold back the gear of `reward` that does not fit, and file it in `deferred`.
///
/// The first `room` items stay in the reward, in the gift's own order, so a
/// gift authored set by set hands over whole sets before a partial one.
/// Returns how many pieces were held back.
pub fn withhold_gear(
    reward: &mut RewardGrant,
    room: u64,
    gift_id: Uuid,
    payable_from_secs: i64,
    deferred: &mut Vec<DeferredGiftGear>,
) -> u64 {
    let keep = usize::try_from(room).unwrap_or(usize::MAX);
    if reward.items.len() <= keep {
        return 0;
    }
    let held: Vec<RewardItem> = reward.items.split_off(keep);
    let count = held.len() as u64;
    for piece in held {
        let same = deferred.iter_mut().find(|d| {
            d.gift_id == gift_id
                && d.item_template_id == piece.item.item_template_id
                && d.arcane_tier == piece.item.arcane_tier
                && d.enchanting == piece.item.properties.enchanting
                && d.payable_from_secs == payable_from_secs
        });
        match same {
            Some(entry) => entry.quantity += 1,
            None => deferred.push(DeferredGiftGear {
                gift_id,
                item_template_id: piece.item.item_template_id,
                quantity: 1,
                arcane_tier: piece.item.arcane_tier,
                enchanting: piece.item.properties.enchanting,
                payable_from_secs,
            }),
        }
    }
    count
}

/// Order gear set by set: the first copy of every template in the gift's own
/// order, then the second copies, and so on. A gift line of "3 x armour,
/// 3 x boots, …" is then handed over as whole sets, so a backpack with room
/// for five of twelve pieces gets one complete set and one piece, not three
/// armours and two pairs of boots.
fn order_set_by_set(items: &mut Vec<RewardItem>) {
    let mut copies: Vec<(Uuid, usize)> = Vec::new();
    let mut keyed: Vec<(usize, RewardItem)> = std::mem::take(items)
        .into_iter()
        .map(|piece| {
            let template = piece.item.item_template_id;
            let copy = match copies.iter_mut().find(|(t, _)| *t == template) {
                Some((_, n)) => {
                    *n += 1;
                    *n
                }
                None => {
                    copies.push((template, 0));
                    0
                }
            };
            (copy, piece)
        })
        .collect();
    // Stable: within one copy number the gift's own order is kept.
    keyed.sort_by_key(|(copy, _)| *copy);
    items.extend(keyed.into_iter().map(|(_, piece)| piece));
}

/// Apply a gift's [`GearCapRule`] to the reward a claim is about to grant:
/// whole sets first, then whatever still fits. Returns how many pieces were
/// held back.
pub fn cap_gift_gear(
    reward: &mut RewardGrant,
    rule: GearCapRule,
    gift_id: Uuid,
    character: &CompleteCharacter,
    inventory: &CompleteInventory,
    deferred: &mut Vec<DeferredGiftGear>,
    now: i64,
) -> u64 {
    order_set_by_set(&mut reward.items);
    let room = gear_room(character, inventory, rule.limit, now);
    withhold_gear(reward, room, gift_id, rule.payable_from_secs, deferred)
}

/// The gift as a claim under `rule` would hand it over right now: the same
/// lines, with each gear line cut to the pieces that fit.
///
/// THE BUG (tracker #526/#651). The client's reward screen does not read the
/// claim's response: it lists the items of the GET view (`globalGiftOverride`)
/// it fetched for that gift. The claim held gear back honestly, the view listed
/// every piece, and players were shown a "you received" screen for gear that
/// never reached their backpack.
///
/// So the view is computed BY THE CLAIM'S OWN CODE: the reward is built with
/// [`gifts::build_gift_reward`] and cut with [`cap_gift_gear`] — the same
/// set-by-set order and the same room — into a scratch file that is thrown
/// away. A change to either rule moves the claim and the view together.
///
/// Currencies, stackables (decorations, materials) and chests always arrive
/// and are listed in full. When the result lists nothing at all (a gift of
/// gear only, and no room), see [`lists_anything`]: the client refuses a gift
/// with no item and no chest, so the caller decides what to do instead.
pub fn claimable_view(
    def: &GiftDef,
    rule: GearCapRule,
    character: &CompleteCharacter,
    inventory: &CompleteInventory,
    items: &HashMap<Uuid, GameDataItem>,
    repair_data: &RepairData,
    now: i64,
) -> GiftDef {
    let mut reward = gifts::build_gift_reward(def, items, repair_data);
    let mut scratch = Vec::new();
    cap_gift_gear(
        &mut reward,
        rule,
        def.global_gift_id,
        character,
        inventory,
        &mut scratch,
        now,
    );
    // What the claim keeps, as a multiset of identical pieces.
    let mut kept: Vec<(GiftItem, u64)> = Vec::new();
    for piece in &reward.items {
        let line = GiftItem {
            item_template_id: piece.item.item_template_id,
            quantity: 1,
            arcane_tier: piece.item.arcane_tier,
            enchanting: piece.item.properties.enchanting.clone(),
            jewel_grade: None,
        };
        match kept.iter_mut().find(|(k, _)| same_piece(k, &line)) {
            Some((_, n)) => *n += 1,
            None => kept.push((line, 1)),
        }
    }
    let mut view = def.clone();
    view.items = def
        .items
        .iter()
        .filter_map(|line| {
            if !gifts::is_gear_line(line.item_template_id, items) {
                return Some(line.clone());
            }
            let left = kept
                .iter_mut()
                .find(|(k, _)| same_piece(k, line))
                .map(|(_, n)| n)?;
            let quantity = line.quantity.min(*left);
            *left -= quantity;
            (quantity > 0).then(|| GiftItem {
                quantity,
                ..line.clone()
            })
        })
        .collect();
    view
}

fn same_piece(a: &GiftItem, b: &GiftItem) -> bool {
    a.item_template_id == b.item_template_id
        && a.arcane_tier == b.arcane_tier
        && a.enchanting == b.enchanting
}

/// Whether the client would accept this gift view at all: it treats a gift
/// with no item and no chest as invalid and leaves its banner unclaimable.
pub fn lists_anything(def: &GiftDef) -> bool {
    !def.items.is_empty() || !def.chests.is_empty()
}

/// The fixed id of the gift that pays deferred gear out.
///
/// One id for every character: what it holds is computed per character from
/// their own [`DeferredGiftGear`], as retail computed a `globalGiftOverride`
/// per player.
pub const DEFERRED_GEAR_GIFT_ID: Uuid = Uuid::from_u128(0xdefe44ed_6ea4_4d12_9a95_499000000001);

/// The limit a deferred payout keeps to for gear whose gift no longer names a
/// rule ([`rule_for`] knows only the calendar doors; an arena event gift's id
/// is a database row): the same 95 % the arena events used.
pub const DEFERRED_PAYOUT_FALLBACK_LIMIT: GearLimit = GearLimit::FillPercent(95);

/// The limit a payout keeps to for one filed entry: the rule of the gift that
/// filed it, so December armour is paid only down to 3 free slots, as its
/// claim was.
fn payout_limit(entry: &DeferredGiftGear) -> GearLimit {
    rule_for(entry.gift_id).map_or(DEFERRED_PAYOUT_FALLBACK_LIMIT, |rule| rule.limit)
}

/// Which filed entries a payout would draw on right now, and how many pieces of
/// each: oldest entry first, each within its own gift's limit, counting the
/// pieces already drawn this payout.
fn payout_plan(
    deferred: &[DeferredGiftGear],
    now: i64,
    capacity: u64,
    used: u64,
) -> Vec<(usize, u64)> {
    let mut filled = used;
    let mut plan = Vec::new();
    for (index, entry) in deferred.iter().enumerate() {
        if entry.payable_from_secs > now || entry.quantity == 0 {
            continue;
        }
        let room = payout_limit(entry).slots(capacity).saturating_sub(filled);
        let quantity = entry.quantity.min(room);
        if quantity > 0 {
            filled += quantity;
            plan.push((index, quantity));
        }
    }
    plan
}

/// What a deferred payout would hand over right now: the pieces that are due
/// and fit, oldest entry first. Empty when nothing is due or nothing fits.
pub fn payable_now(
    deferred: &[DeferredGiftGear],
    now: i64,
    character: &CompleteCharacter,
    inventory: &CompleteInventory,
) -> Vec<GiftItem> {
    payout_plan(
        deferred,
        now,
        backpack_capacity(character, now),
        backpack_used(inventory),
    )
    .into_iter()
    .map(|(index, quantity)| {
        let entry = &deferred[index];
        GiftItem {
            item_template_id: entry.item_template_id,
            quantity,
            arcane_tier: entry.arcane_tier,
            enchanting: entry.enchanting.clone(),
            jewel_grade: None,
        }
    })
    .collect()
}

/// How many pieces are still owed, due or not.
pub fn owed(deferred: &[DeferredGiftGear]) -> u64 {
    deferred.iter().map(|d| d.quantity).sum()
}

/// The deferred-payout gift as this character would see it now, or `None`
/// when there is nothing to hand over.
pub fn payout_gift_def(
    deferred: &[DeferredGiftGear],
    character: &CompleteCharacter,
    inventory: &CompleteInventory,
    now: i64,
) -> Option<GiftDef> {
    let items = payable_now(deferred, now, character, inventory);
    if items.is_empty() {
        return None;
    }
    Some(GiftDef {
        global_gift_id: DEFERRED_GEAR_GIFT_ID,
        items,
        chests: Vec::new(),
        start_time: 0,
        end_time: 0,
        claim_count_limit: 1,
        description: Some("Gifted gear that did not fit in your backpack".to_string()),
    })
}

/// Pay out the deferred gear that is due and fits, removing it from `deferred`.
///
/// The reward's item ids are nil, as [`gifts::build_gift_reward`] leaves them:
/// the handler mints them. An empty reward means nothing was due or nothing fit,
/// and no piece was taken off `deferred`.
pub fn pay_deferred(
    deferred: &mut Vec<DeferredGiftGear>,
    character: &CompleteCharacter,
    inventory: &CompleteInventory,
    now: i64,
    repair_data: &RepairData,
) -> RewardGrant {
    // The same plan the payout gift lists ([`payout_gift_def`]), taken off the
    // very entries it drew on.
    let plan = payout_plan(
        deferred,
        now,
        backpack_capacity(character, now),
        backpack_used(inventory),
    );
    let mut reward = RewardGrant::default();
    for (index, quantity) in plan {
        let entry = &mut deferred[index];
        let line = GiftItem {
            item_template_id: entry.item_template_id,
            quantity,
            arcane_tier: entry.arcane_tier,
            enchanting: entry.enchanting.clone(),
            jewel_grade: None,
        };
        // Built by the same function a gift claim uses, so a piece paid late is
        // the piece the gift would have granted.
        for _ in 0..quantity {
            reward.items.push(gifts::gear_instance(&line, repair_data));
        }
        entry.quantity -= quantity;
    }
    deferred.retain(|entry| entry.quantity > 0);
    reward
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A clock outside the New Year backpack window: stock capacities.
    const NOT_NEW_YEAR: i64 = crate::features::new_year_backpack::WINDOW_FROM_SECS - 1;
    use crate::user_data::{Backpack, Item, ItemPropertiesAll, Loadout, Treasury};
    use serde_json::json;

    const ARMOR: Uuid = Uuid::from_u128(0x1063c3f9_1bbf_4962_b80d_fb9832075c1c);
    const BOOTS: Uuid = Uuid::from_u128(0x2c9ac3da_b5ff_40e9_8ced_3306c8036a93);
    const GIFT: Uuid = Uuid::from_u128(0xa);
    const DEC_25: i64 = 1_798_156_800;

    fn repair() -> RepairData {
        let ladder: Vec<f64> = vec![325.0; 11];
        let levels: serde_json::Map<String, Value> = ladder
            .iter()
            .enumerate()
            .map(|(i, v)| (i.to_string(), json!(v)))
            .collect();
        RepairData::from_json(
            &json!({ ARMOR.to_string(): levels.clone(), BOOTS.to_string(): levels }),
            &json!({}),
        )
    }

    fn character(inventory_level: u16, load_bearer: u64) -> CompleteCharacter {
        CompleteCharacter {
            inventory_level,
            abilities: if load_bearer == 0 {
                Value::Null
            } else {
                json!({ LOAD_BEARER_PERK.to_string(): load_bearer })
            },
            ..CompleteCharacter::default()
        }
    }

    fn inventory(gear: u64) -> CompleteInventory {
        let mut inv = CompleteInventory {
            backpack: Backpack::default(),
            loadout: Loadout::default(),
            treasury: Treasury::default(),
            overflow_treasury: Treasury::default(),
            backpack_version: 1,
            treasury_version: 0,
        };
        for n in 0..gear {
            inv.backpack.items.0.insert(
                Uuid::from_u128(0x1000 + u128::from(n)),
                Item {
                    item_template_id: BOOTS,
                    grade: None,
                    tempering_level: 0,
                    durability: 325.0,
                    properties: ItemPropertiesAll::default(),
                    arcane_tier: None,
                },
            );
        }
        // Stackables and equipped gear take no slot.
        inv.backpack.stackable_items.add(Uuid::from_u128(7), 5_000);
        inv
    }

    fn gear_reward(pieces: &[Uuid]) -> RewardGrant {
        let mut reward = RewardGrant::default();
        for (n, template) in pieces.iter().enumerate() {
            let mut piece = gifts::gear_instance(
                &GiftItem {
                    item_template_id: *template,
                    quantity: 1,
                    arcane_tier: None,
                    enchanting: vec![],
                    jewel_grade: None,
                },
                &repair(),
            );
            piece.id = Uuid::from_u128(0x9000 + n as u128);
            reward.items.push(piece);
        }
        reward
    }

    /// The client's own sum, tier by tier, and the live character that pins it:
    /// tier 8 with Load Bearer rank 3 shows 140 in game.
    #[test]
    fn capacity_is_base_plus_tiers_plus_load_bearer() {
        assert_eq!(backpack_capacity(&character(0, 0), NOT_NEW_YEAR), 40);
        assert_eq!(
            backpack_capacity(&character(8, 0), NOT_NEW_YEAR),
            120,
            "retail's top"
        );
        assert_eq!(
            backpack_capacity(&character(11, 0), NOT_NEW_YEAR),
            150,
            "tiers 9-11"
        );
        assert_eq!(backpack_capacity(&character(8, 3), NOT_NEW_YEAR), 140);
        assert_eq!(backpack_capacity(&character(11, 9), NOT_NEW_YEAR), 200);
        // A level or rank past the table clamps to the top row, as the client's
        // `GetInventoryCapacity` does — and the top row is now the New Year
        // one (level 12, 460), which the pack keeps installed after the window.
        // No character can buy past 11, so none is stored there.
        assert_eq!(backpack_capacity(&character(40, 0), NOT_NEW_YEAR), 500);
        assert_eq!(backpack_capacity(&character(0, 99), NOT_NEW_YEAR), 90);
        assert_eq!(
            (1..=9).map(load_bearer_slots).collect::<Vec<_>>(),
            vec![10, 15, 20, 25, 30, 35, 40, 45, 50]
        );
    }

    /// Only instanced backpack items count: not stackables, not equipped gear.
    #[test]
    fn only_backpack_gear_takes_a_slot() {
        assert_eq!(backpack_used(&inventory(0)), 0);
        assert_eq!(backpack_used(&inventory(17)), 17);
    }

    fn with_initial_items(mut inv: CompleteInventory) -> CompleteInventory {
        for (n, template) in INITIAL_ITEMS.iter().enumerate() {
            inv.backpack.items.0.insert(
                Uuid::from_u128(0x5000 + n as u128),
                Item {
                    item_template_id: *template,
                    grade: None,
                    tempering_level: 0,
                    durability: 75.0,
                    properties: ItemPropertiesAll::default(),
                    arcane_tier: None,
                },
            );
        }
        inv
    }

    /// Board item 47: the client does not count the starter (Initial) gear, so
    /// neither do we.
    #[test]
    fn initial_items_take_no_slot() {
        let inv = with_initial_items(inventory(169));
        assert_eq!(inv.backpack.items.0.len(), 172);
        assert_eq!(backpack_used(&inv), 169);
    }

    /// HauDrauf's live character on 2026-12-28: inventory level 11, Load Bearer
    /// rank 4 (175 slots, as his client shows), 169 counted pieces plus his
    /// Initial armour and boots. Under the Free for All's "keep 3 free" all
    /// three replacement weapons fit (169 + 3 = 172); counting the two starter
    /// pieces left room for one.
    #[test]
    fn board_47_three_weapons_fit_at_169_of_175() {
        let ch = character(11, 4);
        assert_eq!(backpack_capacity(&ch, NOT_NEW_YEAR), 175);
        let mut inv = inventory(169);
        for (n, template) in INITIAL_ITEMS[..2].iter().enumerate() {
            inv.backpack.items.0.insert(
                Uuid::from_u128(0x5000 + n as u128),
                Item {
                    item_template_id: *template,
                    grade: None,
                    tempering_level: 0,
                    durability: 75.0,
                    properties: ItemPropertiesAll::default(),
                    arcane_tier: None,
                },
            );
        }
        assert_eq!(
            gear_room(&ch, &inv, GearLimit::KeepFree(3), NOT_NEW_YEAR),
            3
        );
    }

    /// 95 % of 120 is 114: a backpack at 110 takes four pieces, at 111 three,
    /// at 114 or beyond none.
    #[test]
    fn room_is_what_keeps_the_backpack_at_95_percent() {
        let ch = character(8, 0);
        assert_eq!(
            gear_room(&ch, &inventory(0), GearLimit::FillPercent(95), NOT_NEW_YEAR),
            114
        );
        assert_eq!(
            gear_room(
                &ch,
                &inventory(110),
                GearLimit::FillPercent(95),
                NOT_NEW_YEAR
            ),
            4
        );
        assert_eq!(
            gear_room(
                &ch,
                &inventory(111),
                GearLimit::FillPercent(95),
                NOT_NEW_YEAR
            ),
            3
        );
        assert_eq!(
            gear_room(
                &ch,
                &inventory(114),
                GearLimit::FillPercent(95),
                NOT_NEW_YEAR
            ),
            0
        );
        assert_eq!(
            gear_room(
                &ch,
                &inventory(400),
                GearLimit::FillPercent(95),
                NOT_NEW_YEAR
            ),
            0,
            "never negative"
        );
        // The limit rounds DOWN: 95 % of 150 is 142.5, so 142.
        assert_eq!(
            gear_room(
                &character(11, 0),
                &inventory(0),
                GearLimit::FillPercent(95),
                NOT_NEW_YEAR
            ),
            142
        );
    }

    /// With room for everything the reward is untouched and nothing is filed.
    #[test]
    fn a_gift_that_fits_is_paid_whole() {
        let mut reward = gear_reward(&[ARMOR, BOOTS, ARMOR, BOOTS]);
        let before = reward.clone();
        let mut deferred = Vec::new();
        let held = cap_gift_gear(
            &mut reward,
            GearCapRule {
                limit: GearLimit::FillPercent(95),
                payable_from_secs: DEC_25,
            },
            GIFT,
            &character(8, 0),
            &inventory(110),
            &mut deferred,
            NOT_NEW_YEAR,
        );
        assert_eq!(held, 0);
        assert_eq!(reward, before);
        assert!(deferred.is_empty());
    }

    /// THE RULE. A backpack with room for three of four pieces is handed the
    /// first three and owed the fourth; the backpack ends at exactly 95 %.
    #[test]
    fn gear_beyond_95_percent_is_held_back_and_remembered() {
        let mut reward = gear_reward(&[ARMOR, BOOTS, ARMOR, BOOTS]);
        reward.currencies.insert(crate::economy::GEMS, 600);
        reward.stackable_items.insert(Uuid::from_u128(7), 3);
        let mut deferred = Vec::new();
        let held = cap_gift_gear(
            &mut reward,
            GearCapRule {
                limit: GearLimit::FillPercent(95),
                payable_from_secs: DEC_25,
            },
            GIFT,
            &character(8, 0),
            &inventory(111),
            &mut deferred,
            NOT_NEW_YEAR,
        );
        assert_eq!(held, 1);
        assert_eq!(
            reward
                .items
                .iter()
                .map(|p| p.item.item_template_id)
                .collect::<Vec<_>>(),
            vec![ARMOR, BOOTS, ARMOR],
            "the gift's own order"
        );
        assert_eq!(111 + reward.items.len() as u64, 114);
        // Gems and decorations are never held back.
        assert_eq!(reward.currencies[&crate::economy::GEMS], 600);
        assert_eq!(reward.stackable_items[&Uuid::from_u128(7)], 3);
        assert_eq!(
            deferred,
            vec![DeferredGiftGear {
                gift_id: GIFT,
                item_template_id: BOOTS,
                quantity: 1,
                arcane_tier: None,
                enchanting: vec![],
                payable_from_secs: DEC_25,
            }]
        );
    }

    /// Three sets authored as "3 x armour, 3 x boots" reach a backpack with room
    /// for three pieces as one whole set and one more piece — never three of
    /// the same.
    #[test]
    fn whole_sets_are_handed_over_before_a_partial_one() {
        let mut reward = gear_reward(&[ARMOR, ARMOR, ARMOR, BOOTS, BOOTS, BOOTS]);
        let mut deferred = Vec::new();
        let held = cap_gift_gear(
            &mut reward,
            GearCapRule {
                limit: GearLimit::FillPercent(95),
                payable_from_secs: DEC_25,
            },
            GIFT,
            &character(8, 0),
            &inventory(111),
            &mut deferred,
            NOT_NEW_YEAR,
        );
        assert_eq!(held, 3);
        assert_eq!(
            reward
                .items
                .iter()
                .map(|p| p.item.item_template_id)
                .collect::<Vec<_>>(),
            vec![ARMOR, BOOTS, ARMOR]
        );
        let ids: std::collections::BTreeSet<Uuid> = reward.items.iter().map(|p| p.id).collect();
        assert_eq!(ids.len(), 3, "every piece keeps its own id");
        assert_eq!(
            deferred
                .iter()
                .map(|d| (d.item_template_id, d.quantity))
                .collect::<Vec<_>>(),
            vec![(BOOTS, 2), (ARMOR, 1)]
        );
    }

    /// A full backpack is handed no gear at all and owed all of it; identical
    /// pieces share one entry.
    #[test]
    fn a_full_backpack_is_owed_everything() {
        let mut reward = gear_reward(&[ARMOR, BOOTS, ARMOR, BOOTS, ARMOR, BOOTS]);
        let mut deferred = Vec::new();
        let held = withhold_gear(&mut reward, 0, GIFT, DEC_25, &mut deferred);
        assert_eq!(held, 6);
        assert!(reward.items.is_empty());
        assert_eq!(owed(&deferred), 6);
        assert_eq!(deferred.len(), 2);
        assert!(deferred.iter().all(|d| d.quantity == 3));
    }

    fn owing(armor: u64, boots: u64) -> Vec<DeferredGiftGear> {
        [(ARMOR, armor), (BOOTS, boots)]
            .into_iter()
            .filter(|(_, n)| *n > 0)
            .map(|(item_template_id, quantity)| DeferredGiftGear {
                gift_id: GIFT,
                item_template_id,
                quantity,
                arcane_tier: None,
                enchanting: vec![],
                payable_from_secs: DEC_25,
            })
            .collect()
    }

    /// Nothing is paid before the day it becomes payable, however much room
    /// there is — and the first second of that day pays.
    #[test]
    fn nothing_is_paid_before_it_is_due() {
        let ch = character(8, 0);
        let inv = inventory(0);
        let mut deferred = owing(3, 3);
        let early = pay_deferred(&mut deferred, &ch, &inv, DEC_25 - 1, &repair());
        assert!(early.is_empty());
        assert_eq!(owed(&deferred), 6, "still owed");
        assert!(payout_gift_def(&deferred, &ch, &inv, DEC_25 - 1).is_none());

        let due = pay_deferred(&mut deferred, &ch, &inv, DEC_25, &repair());
        assert_eq!(due.items.len(), 6);
        assert!(deferred.is_empty(), "paid in full, nothing left on file");
    }

    /// A payout obeys the same 95 %: it pays what fits and keeps the rest for
    /// the next time there is room.
    #[test]
    fn a_payout_pays_what_fits_and_keeps_the_rest() {
        let ch = character(8, 0);
        let mut deferred = owing(3, 3);

        // Room for four: three armours and one pair of boots.
        let first = pay_deferred(&mut deferred, &ch, &inventory(110), DEC_25, &repair());
        assert_eq!(first.items.len(), 4);
        assert_eq!(owed(&deferred), 2);
        assert_eq!(deferred, owing(0, 2));

        // Still full: nothing to hand over, nothing lost.
        let none = pay_deferred(&mut deferred, &ch, &inventory(114), DEC_25 + 60, &repair());
        assert!(none.is_empty());
        assert_eq!(owed(&deferred), 2);

        // Room again: the rest, and the file is closed.
        let last = pay_deferred(&mut deferred, &ch, &inventory(50), DEC_25 + 120, &repair());
        assert_eq!(last.items.len(), 2);
        assert!(deferred.is_empty());
    }

    /// A piece paid late is a real instance: full durability, plain properties,
    /// and never a stackable.
    #[test]
    fn a_deferred_piece_is_minted_like_a_gifted_one() {
        let mut deferred = owing(1, 0);
        let reward = pay_deferred(
            &mut deferred,
            &character(8, 0),
            &inventory(0),
            DEC_25,
            &repair(),
        );
        assert!(reward.stackable_items.is_empty() && reward.currencies.is_empty());
        let piece = &reward.items[0];
        assert_eq!(piece.item.item_template_id, ARMOR);
        assert_eq!(piece.item.durability, 325.0);
        assert_eq!(piece.item.tempering_level, 0);
        assert_eq!(piece.item.properties, ItemPropertiesAll::default());
        assert_eq!(piece.id, Uuid::nil(), "the handler mints the id");
    }

    /// The wire shape of a piece paid late, against an armour instance a player
    /// already holds in production (the same template, tempered and enchanted):
    /// the same keys, nothing more and nothing missing.
    #[test]
    fn a_deferred_piece_has_the_shape_of_a_held_one() {
        let held: Value = serde_json::from_str(
            r#"{"id": "fec565d0-13d7-49c1-9bf6-6f412ad2cec6", "durability": 675.0,
                "properties": {"GRADING": [], "ENCHANTING": [
                    {"id": "b4de8d1b-d8a1-4575-8517-c1e5800a7525", "tier": 10},
                    {"id": "334f4ed9-5402-4a5a-981c-44772c799b88", "tier": 10}]},
                "itemTemplateId": "1063c3f9-1bbf-4962-b80d-fb9832075c1c",
                "temperingLevel": 10}"#,
        )
        .unwrap();
        let mut deferred = owing(1, 0);
        let reward = pay_deferred(
            &mut deferred,
            &character(8, 0),
            &inventory(0),
            DEC_25,
            &repair(),
        );
        let paid = serde_json::to_value(&reward.items[0]).unwrap();
        let keys = |v: &Value| {
            let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
            k.sort();
            k
        };
        assert_eq!(keys(&paid), keys(&held));
        assert_eq!(keys(&paid["properties"]), keys(&held["properties"]));
        assert_eq!(paid["itemTemplateId"], held["itemTemplateId"]);
        assert_eq!(paid["properties"]["ENCHANTING"], json!([]));
        assert_eq!(paid["temperingLevel"], json!(0));
        assert_eq!(paid["durability"], json!(325.0));
    }

    /// The payout gift shows exactly what a claim would hand over.
    #[test]
    fn the_payout_gift_lists_what_a_claim_would_pay() {
        let def = payout_gift_def(&owing(3, 3), &character(8, 0), &inventory(110), DEC_25)
            .expect("something is due and fits");
        assert_eq!(def.global_gift_id, DEFERRED_GEAR_GIFT_ID);
        assert_eq!(
            def.items
                .iter()
                .map(|i| (i.item_template_id, i.quantity))
                .collect::<Vec<_>>(),
            vec![(ARMOR, 3), (BOOTS, 1)]
        );
        assert!(payout_gift_def(&owing(3, 3), &character(8, 0), &inventory(114), DEC_25).is_none());
        assert!(payout_gift_def(&[], &character(8, 0), &inventory(0), DEC_25).is_none());
    }

    /// Rows written before the field existed load with nothing owed, and a row
    /// that owes nothing does not carry the key.
    #[test]
    fn server_state_round_trips_the_file() {
        use crate::server_state::ServerState;
        let old: ServerState = serde_json::from_str("{}").unwrap();
        assert!(old.deferred_gift_gear.is_empty());
        assert!(
            !serde_json::to_string(&old)
                .unwrap()
                .contains("deferredGiftGear")
        );
        let mut st = ServerState::default();
        st.deferred_gift_gear = owing(2, 0);
        let back: ServerState = serde_json::from_str(&serde_json::to_string(&st).unwrap()).unwrap();
        assert_eq!(back.deferred_gift_gear, owing(2, 0));
    }

    const DECOR: Uuid = Uuid::from_u128(0xdec0);
    const RULE: GearCapRule = GearCapRule {
        limit: GearLimit::FillPercent(95),
        payable_from_secs: DEC_25,
    };

    fn game_items() -> HashMap<Uuid, GameDataItem> {
        HashMap::from([
            (
                ARMOR,
                GameDataItem {
                    name: "Armor".into(),
                    r#type: 3,
                },
            ),
            (
                BOOTS,
                GameDataItem {
                    name: "Boots".into(),
                    r#type: 3,
                },
            ),
            (
                DECOR,
                GameDataItem {
                    name: "Decoration".into(),
                    r#type: 1,
                },
            ),
        ])
    }

    fn line(template: Uuid, quantity: u64) -> GiftItem {
        GiftItem {
            item_template_id: template,
            quantity,
            arcane_tier: None,
            enchanting: vec![],
            jewel_grade: None,
        }
    }

    /// Three armour sets, a decoration and gems: the shape of tonight's event
    /// gift and of the calendar's armour doors.
    fn sets_gift() -> GiftDef {
        GiftDef {
            global_gift_id: GIFT,
            items: vec![
                line(DECOR, 2),
                line(ARMOR, 3),
                line(BOOTS, 3),
                line(crate::economy::GEMS, 600),
            ],
            chests: Vec::new(),
            start_time: 0,
            end_time: 0,
            claim_count_limit: 1,
            description: None,
        }
    }

    /// What a claim would actually hand over, by template.
    fn claim_pays(
        def: &GiftDef,
        ch: &CompleteCharacter,
        inv: &CompleteInventory,
    ) -> Vec<(Uuid, u64)> {
        let mut reward = gifts::build_gift_reward(def, &game_items(), &repair());
        cap_gift_gear(
            &mut reward,
            RULE,
            GIFT,
            ch,
            inv,
            &mut Vec::new(),
            NOT_NEW_YEAR,
        );
        let mut paid: Vec<(Uuid, u64)> = Vec::new();
        for piece in &reward.items {
            match paid
                .iter_mut()
                .find(|(t, _)| *t == piece.item.item_template_id)
            {
                Some((_, n)) => *n += 1,
                None => paid.push((piece.item.item_template_id, 1)),
            }
        }
        paid.sort();
        paid
    }

    fn viewed_gear(view: &GiftDef) -> Vec<(Uuid, u64)> {
        let mut gear: Vec<(Uuid, u64)> = view
            .items
            .iter()
            .filter(|l| gifts::is_gear_line(l.item_template_id, &game_items()))
            .map(|l| (l.item_template_id, l.quantity))
            .collect();
        gear.sort();
        gear
    }

    /// THE BUG (#651): the view listed six pieces while the claim paid what
    /// fit. At every fill level the view's gear is exactly the claim's.
    #[test]
    fn the_view_lists_exactly_what_the_claim_pays() {
        let ch = character(8, 0);
        for used in [0, 100, 108, 109, 110, 111, 112, 113, 114, 130] {
            let inv = inventory(used);
            let view = claimable_view(
                &sets_gift(),
                RULE,
                &ch,
                &inv,
                &game_items(),
                &repair(),
                NOT_NEW_YEAR,
            );
            assert_eq!(
                viewed_gear(&view),
                claim_pays(&sets_gift(), &ch, &inv),
                "backpack at {used}"
            );
        }
        // Room for three of six: one whole set and one more armour.
        let view = claimable_view(
            &sets_gift(),
            RULE,
            &ch,
            &inventory(111),
            &game_items(),
            &repair(),
            NOT_NEW_YEAR,
        );
        assert_eq!(viewed_gear(&view), vec![(ARMOR, 2), (BOOTS, 1)]);
    }

    /// Decorations, currencies and chests always arrive, so they are always
    /// listed in full, and lines keep the gift's own order.
    #[test]
    fn stackables_and_currencies_are_always_listed() {
        let mut gift = sets_gift();
        gift.chests
            .push(crate::static_data::GiftChest { rarity: 2 });
        let view = claimable_view(
            &gift,
            RULE,
            &character(8, 0),
            &inventory(114),
            &game_items(),
            &repair(),
            NOT_NEW_YEAR,
        );
        assert_eq!(
            view.items
                .iter()
                .map(|l| (l.item_template_id, l.quantity))
                .collect::<Vec<_>>(),
            vec![(DECOR, 2), (crate::economy::GEMS, 600)]
        );
        assert_eq!(view.chests.len(), 1);
        assert!(lists_anything(&view));
        // With room for everything the view is the gift itself.
        let whole = claimable_view(
            &gift,
            RULE,
            &character(8, 0),
            &inventory(0),
            &game_items(),
            &repair(),
            NOT_NEW_YEAR,
        );
        let lines = |d: &GiftDef| -> Vec<(Uuid, u64)> {
            d.items
                .iter()
                .map(|l| (l.item_template_id, l.quantity))
                .collect()
        };
        assert_eq!(lines(&whole), lines(&gift));
    }

    /// A gift of gear only, and no room: the view lists nothing, which the
    /// client would refuse — the caller must not serve it as it is.
    #[test]
    fn a_gear_only_gift_with_no_room_lists_nothing() {
        let mut gift = sets_gift();
        gift.items
            .retain(|l| l.item_template_id == ARMOR || l.item_template_id == BOOTS);
        let view = claimable_view(
            &gift,
            RULE,
            &character(8, 0),
            &inventory(114),
            &game_items(),
            &repair(),
            NOT_NEW_YEAR,
        );
        assert!(view.items.is_empty());
        assert!(!lists_anything(&view));
        // CONTROL: one free slot is enough to list something again.
        let one = claimable_view(
            &gift,
            RULE,
            &character(8, 0),
            &inventory(113),
            &game_items(),
            &repair(),
            NOT_NEW_YEAR,
        );
        assert!(lists_anything(&one));
        assert_eq!(viewed_gear(&one), vec![(ARMOR, 1)]);
    }

    /// Enchanted copies of one template are different pieces: the view keeps
    /// them on their own lines, as the claim files them.
    #[test]
    fn identical_templates_with_different_enchants_stay_apart() {
        let ench = vec![ItemSingleProperty {
            id: Uuid::from_u128(0xe1),
            tier: 10,
        }];
        let gift = GiftDef {
            items: vec![
                line(ARMOR, 1),
                GiftItem {
                    enchanting: ench.clone(),
                    ..line(ARMOR, 1)
                },
            ],
            ..sets_gift()
        };
        let view = claimable_view(
            &gift,
            RULE,
            &character(8, 0),
            &inventory(113),
            &game_items(),
            &repair(),
            NOT_NEW_YEAR,
        );
        assert_eq!(view.items.len(), 1);
        assert!(
            view.items[0].enchanting.is_empty(),
            "the gift's first line is paid first"
        );
    }

    /// CONTROL: a gift that is not one of the calendar's armour gifts carries
    /// no rule — the payout gift itself, an authored gift, the Sunset Gift.
    #[test]
    fn an_ordinary_gift_carries_no_rule() {
        assert_eq!(rule_for(DEFERRED_GEAR_GIFT_ID), None);
        assert_eq!(rule_for(Uuid::nil()), None);
        assert_eq!(
            rule_for(Uuid::from_u128(0x32d4f977_5438_457d_9b48_69e5eaf70eb0)),
            None
        );
    }

    // --- the New Year backpack (owner 2026-12-26) --------------------------

    /// During the window every character's backpack is 500 (plus Load Bearer),
    /// whatever tier it bought; on either side it is its own.
    #[test]
    fn the_new_year_window_makes_every_backpack_five_hundred() {
        use crate::features::new_year_backpack::{WINDOW_FROM_SECS, WINDOW_UNTIL_SECS};
        for now in [
            WINDOW_FROM_SECS,
            WINDOW_FROM_SECS + 15 * 86_400,
            WINDOW_UNTIL_SECS - 1,
        ] {
            for tier in [0, 1, 8, 11] {
                assert_eq!(
                    backpack_capacity(&character(tier, 0), now),
                    500,
                    "tier {tier}"
                );
            }
            assert_eq!(
                backpack_capacity(&character(8, 3), now),
                520,
                "Load Bearer on top"
            );
            assert_eq!(backpack_capacity(&character(11, 9), now), 550);
        }
        for now in [WINDOW_FROM_SECS - 1, WINDOW_UNTIL_SECS] {
            assert_eq!(backpack_capacity(&character(8, 0), now), 120);
            assert_eq!(backpack_capacity(&character(11, 0), now), 150);
            assert_eq!(backpack_capacity(&character(8, 3), now), 140);
        }
    }

    /// A held-back gift is measured against the 500 the player sees: a backpack
    /// of 300 has room in the window ("keep 3 free" = 497) and none outside it.
    #[test]
    fn gift_gear_fits_the_new_year_backpack() {
        use crate::features::new_year_backpack::WINDOW_FROM_SECS;
        let ch = character(8, 0);
        let keep3 = GearLimit::KeepFree(3);
        assert_eq!(
            gear_room(&ch, &inventory(300), keep3, WINDOW_FROM_SECS),
            197
        );
        assert_eq!(gear_room(&ch, &inventory(300), keep3, NOT_NEW_YEAR), 0);
        let mut deferred = Vec::new();
        let mut reward = gear_reward(&[ARMOR, BOOTS, ARMOR, BOOTS]);
        let held = cap_gift_gear(
            &mut reward,
            december_rule().1,
            GIFT,
            &ch,
            &inventory(300),
            &mut deferred,
            WINDOW_FROM_SECS,
        );
        assert_eq!(
            (held, reward.items.len()),
            (0, 4),
            "paid whole in the window"
        );
        let mut reward = gear_reward(&[ARMOR, BOOTS, ARMOR, BOOTS]);
        let held = cap_gift_gear(
            &mut reward,
            december_rule().1,
            GIFT,
            &ch,
            &inventory(300),
            &mut deferred,
            NOT_NEW_YEAR,
        );
        assert_eq!((held, reward.items.len()), (4, 0), "all held outside it");
    }

    // --- "keep 3 slots free" (tracker #499, HauDrauf 2026-11-29) ----------

    /// The December armour door's own rule, as the claim looks it up.
    fn december_rule() -> (Uuid, GearCapRule) {
        let gift_id = crate::features::december_2026::door_gift_id(24);
        (
            gift_id,
            rule_for(gift_id).expect("the 24th is an armour door"),
        )
    }

    #[test]
    fn keep_free_room_is_capacity_minus_the_reserve() {
        let ch = character(8, 0); // capacity 120
        let keep3 = GearLimit::KeepFree(3);
        assert_eq!(gear_room(&ch, &inventory(0), keep3, NOT_NEW_YEAR), 117);
        assert_eq!(gear_room(&ch, &inventory(115), keep3, NOT_NEW_YEAR), 2);
        assert_eq!(gear_room(&ch, &inventory(117), keep3, NOT_NEW_YEAR), 0);
        assert_eq!(
            gear_room(&ch, &inventory(400), keep3, NOT_NEW_YEAR),
            0,
            "never negative"
        );
        assert_eq!(
            GearLimit::KeepFree(3).slots(2),
            0,
            "a tiny backpack saturates"
        );
        assert_eq!(december_rule().1.limit, GearLimit::KeepFree(3));
    }

    /// A claim under the December rule with 5 free slots and 4 pieces: two
    /// arrive, two are filed, and the Gems and stackables arrive in full.
    #[test]
    fn december_claim_with_5_free_pays_2_and_files_2() {
        let (gift_id, rule) = december_rule();
        let ch = character(8, 0);
        let mut reward = gear_reward(&[ARMOR, BOOTS, ARMOR, BOOTS]);
        reward.currencies.insert(crate::economy::GEMS, 600);
        reward.stackable_items.insert(Uuid::from_u128(7), 3);
        let mut deferred = Vec::new();
        let held = cap_gift_gear(
            &mut reward,
            rule,
            gift_id,
            &ch,
            &inventory(115),
            &mut deferred,
            NOT_NEW_YEAR,
        );
        assert_eq!(held, 2);
        assert_eq!(reward.items.len(), 2);
        assert_eq!(owed(&deferred), 2);
        assert!(deferred.iter().all(|d| d.gift_id == gift_id));
        assert_eq!(reward.currencies[&crate::economy::GEMS], 600);
        assert_eq!(reward.stackable_items.get(&Uuid::from_u128(7)), Some(&3));
    }

    /// With exactly 3 free slots no gear arrives; everything else does.
    #[test]
    fn december_claim_with_3_free_files_all_gear() {
        let (gift_id, rule) = december_rule();
        let ch = character(8, 0);
        let mut reward = gear_reward(&[ARMOR, BOOTS, ARMOR, BOOTS]);
        reward.currencies.insert(crate::economy::GEMS, 600);
        reward.stackable_items.insert(Uuid::from_u128(7), 3);
        let mut deferred = Vec::new();
        let held = cap_gift_gear(
            &mut reward,
            rule,
            gift_id,
            &ch,
            &inventory(117),
            &mut deferred,
            NOT_NEW_YEAR,
        );
        assert_eq!(held, 4);
        assert!(reward.items.is_empty());
        assert_eq!(owed(&deferred), 4);
        assert_eq!(reward.currencies[&crate::economy::GEMS], 600);
        assert_eq!(reward.stackable_items.get(&Uuid::from_u128(7)), Some(&3));
    }

    fn owing_from(gift_id: Uuid, template: Uuid, quantity: u64) -> DeferredGiftGear {
        DeferredGiftGear {
            gift_id,
            item_template_id: template,
            quantity,
            arcane_tier: None,
            enchanting: vec![],
            payable_from_secs: DEC_25,
        }
    }

    /// December armour is paid out only down to 3 free slots, as it was
    /// claimed; the payout gift lists exactly what the payout hands over.
    #[test]
    fn december_payout_stops_at_3_free() {
        let (gift_id, _) = december_rule();
        let ch = character(8, 0);
        let mut deferred = vec![owing_from(gift_id, ARMOR, 6)];

        let listed = payout_gift_def(&deferred, &ch, &inventory(113), DEC_25).unwrap();
        let paid = pay_deferred(&mut deferred, &ch, &inventory(113), DEC_25, &repair());
        assert_eq!(paid.items.len(), 4, "113 + 4 = 117: three free");
        assert_eq!(listed.items.iter().map(|l| l.quantity).sum::<u64>(), 4);
        assert_eq!(owed(&deferred), 2);

        assert!(payout_gift_def(&deferred, &ch, &inventory(117), DEC_25).is_none());
        let none = pay_deferred(&mut deferred, &ch, &inventory(117), DEC_25, &repair());
        assert!(none.is_empty());
        assert_eq!(owed(&deferred), 2);
    }

    /// Each filed entry keeps to the rule of the gift that filed it: gear from
    /// a gift with no rule left (an arena event) still stops at 95 %, December
    /// armour at 3 free — counted together, oldest first.
    #[test]
    fn a_payout_keeps_each_entry_to_its_own_gift_rule() {
        let (december, _) = december_rule();
        let ch = character(8, 0); // 95 % = 114, keep 3 = 117
        let mut deferred = vec![owing_from(GIFT, BOOTS, 5), owing_from(december, ARMOR, 5)];

        // At 110: four boots (to 114), then three armours (to 117).
        let listed = payout_gift_def(&deferred, &ch, &inventory(110), DEC_25).unwrap();
        assert_eq!(
            listed
                .items
                .iter()
                .map(|l| (l.item_template_id, l.quantity))
                .collect::<Vec<_>>(),
            vec![(BOOTS, 4), (ARMOR, 3)]
        );
        let paid = pay_deferred(&mut deferred, &ch, &inventory(110), DEC_25, &repair());
        assert_eq!(paid.items.len(), 7);
        assert_eq!(
            deferred,
            vec![owing_from(GIFT, BOOTS, 1), owing_from(december, ARMOR, 2)]
        );

        // At 115 the boots are past 95 %; the armour still has 2 slots.
        let listed = payout_gift_def(&deferred, &ch, &inventory(115), DEC_25).unwrap();
        assert_eq!(
            listed
                .items
                .iter()
                .map(|l| (l.item_template_id, l.quantity))
                .collect::<Vec<_>>(),
            vec![(ARMOR, 2)]
        );
        let paid = pay_deferred(&mut deferred, &ch, &inventory(115), DEC_25, &repair());
        assert_eq!(paid.items.len(), 2);
        assert_eq!(deferred, vec![owing_from(GIFT, BOOTS, 1)]);
    }

    /// The production case from 25 December: the Happy Hour (no rule left, so
    /// 95 %) and a December door filed the SAME armour. At 115 only the
    /// December entry has room, and the payout takes its pieces off that entry,
    /// not off the older arena entry of the same template.
    #[test]
    fn a_payout_takes_pieces_off_the_entry_it_listed() {
        let (december, _) = december_rule();
        let ch = character(8, 0);
        let mut deferred = vec![owing_from(GIFT, ARMOR, 1), owing_from(december, ARMOR, 2)];
        let listed = payout_gift_def(&deferred, &ch, &inventory(115), DEC_25).unwrap();
        assert_eq!(listed.items.iter().map(|l| l.quantity).sum::<u64>(), 2);
        let paid = pay_deferred(&mut deferred, &ch, &inventory(115), DEC_25, &repair());
        assert_eq!(paid.items.len(), 2);
        assert_eq!(deferred, vec![owing_from(GIFT, ARMOR, 1)]);
    }

    /// The door's view and its claim agree under the December rule at every
    /// fill level around the reserve.
    #[test]
    fn december_view_lists_exactly_what_the_claim_pays() {
        let (gift_id, rule) = december_rule();
        let ch = character(8, 0);
        let mut gift = sets_gift();
        gift.global_gift_id = gift_id;
        for used in [0, 100, 111, 112, 113, 114, 115, 116, 117, 118, 130] {
            let inv = inventory(used);
            let view = claimable_view(
                &gift,
                rule,
                &ch,
                &inv,
                &game_items(),
                &repair(),
                NOT_NEW_YEAR,
            );
            let mut reward = gifts::build_gift_reward(&gift, &game_items(), &repair());
            cap_gift_gear(
                &mut reward,
                rule,
                gift_id,
                &ch,
                &inv,
                &mut Vec::new(),
                NOT_NEW_YEAR,
            );
            let mut paid: Vec<(Uuid, u64)> = Vec::new();
            for piece in &reward.items {
                match paid
                    .iter_mut()
                    .find(|(t, _)| *t == piece.item.item_template_id)
                {
                    Some((_, n)) => *n += 1,
                    None => paid.push((piece.item.item_template_id, 1)),
                }
            }
            paid.sort();
            assert_eq!(viewed_gear(&view), paid, "backpack at {used}");
            assert_eq!(
                viewed_gear(&view).iter().map(|(_, n)| n).sum::<u64>(),
                117u64.saturating_sub(used).min(6),
                "backpack at {used}"
            );
        }
    }
}
