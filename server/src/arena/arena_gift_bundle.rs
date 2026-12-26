//! Every pending arena gift of the alt playing now, as ONE claimable gift
//! (tracker #650/#658).
//!
//! THE BUG. The client shows at most one announcement banner per
//! `/announcements` refresh, drops it silently when a menu is open as its
//! timer fires, and never refetches the feed after a claim. The feed offered
//! the arena gifts one at a time, so a player owed N of them needed N refresh
//! cycles (relogs) to collect them — and most never did: after the 2026-11-28
//! Happy Hour 17 of 29 participation gifts and 41 of 93 weapon gifts sat
//! unclaimed.
//!
//! So the feed now offers ONE gift holding every pending row that has
//! something to hand over, and its claim grants them all at once.
//!
//! * Its id is a name-based uuid of the sorted row ids ([`bundle_id`]). A new
//!   set of rows is a new id, so it never collides with an id the client has
//!   already seen claimed. A set of ONE row keeps that row's own id
//!   ([`advertised_id`]), which is the banner every client already knows: a
//!   lone gift is offered and claimed exactly as before.
//! * What it holds is computed by [`walk`], which pays the rows one after the
//!   other into a character exactly as their single claims would — each event
//!   gift under its event's backpack rule, against the backpack the rows before
//!   it have already filled. The GET view runs it on a copy; the claim runs it
//!   on the locked row. The list the player is shown is therefore the list the
//!   claim pays.
//! * A row that would hand over nothing (an event weapon with no room in the
//!   backpack) is left out and stays pending until there is room, as the feed
//!   did with a lone gift (tracker #651).

use std::collections::HashMap;

use blades_lib::economy::{RewardGrant, apply_reward};
use blades_lib::features::{gift_capacity, gifts};
use blades_lib::game_data::GameDataItem;
use blades_lib::static_data::{GiftDef, GiftItem};
use blades_lib::user_data::InventoryChangeTracker;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::arena_fight_gift::FightGiftRow;
use crate::json_db::JsonDbWrapper;
use crate::models::CharacterDbEntryEconomy;

/// Domain-separates the bundle ids from every other name-based id.
const BUNDLE_NAMESPACE: &[u8] = b"newblades:arena-gift-bundle:v1:";

/// The id of the gift that bundles `row_ids`: the same for the same set in any
/// order, different for any other set. A version-8 (custom) uuid built from
/// SHA-256, i.e. a UUIDv5 with a modern hash.
pub fn bundle_id(row_ids: &[Uuid]) -> Uuid {
    let mut ids = row_ids.to_vec();
    ids.sort();
    ids.dedup();
    let mut hash = Sha256::new();
    hash.update(BUNDLE_NAMESPACE);
    for id in &ids {
        hash.update(id.as_bytes());
    }
    let digest = hash.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    Uuid::new_v8(bytes)
}

/// The id the feed advertises for these rows: none for no row, the row's own
/// id for one (the banner it always had), the bundle's for more.
pub fn advertised_id(row_ids: &[Uuid]) -> Option<Uuid> {
    match row_ids {
        [] => None,
        [only] => Some(*only),
        many => Some(bundle_id(many)),
    }
}

/// What paying a list of pending rows came to.
#[derive(Debug, Default)]
pub struct Walk {
    /// The rows that handed something over, in the order they were paid.
    pub rows: Vec<FightGiftRow>,
    /// The lines of all of them, as the client is shown them: identical lines
    /// merged, each gear line cut to the pieces that fit.
    pub lines: Vec<GiftItem>,
    /// Everything they paid together.
    pub reward: RewardGrant,
    /// Gear filed for later under the event's backpack rule.
    pub held_back: u64,
}

impl Walk {
    pub fn row_ids(&self) -> Vec<Uuid> {
        self.rows.iter().map(|r| r.id).collect()
    }

    /// The id the feed advertises for this walk.
    pub fn advertised_id(&self) -> Option<Uuid> {
        advertised_id(&self.row_ids())
    }

    /// The bundle as a `globalGiftOverride` under `id`: what its claim pays,
    /// claimable once, no window.
    pub fn gift_def(&self, id: Uuid) -> GiftDef {
        GiftDef {
            global_gift_id: id,
            items: self.lines.clone(),
            chests: Vec::new(),
            start_time: 0,
            end_time: 0,
            claim_count_limit: 1,
            description: Some(format!("Arena: {} gifts", self.rows.len())),
        }
    }
}

/// Pay every unclaimed row of `pending` into `entry`, in order, as one claim
/// of each would: the reward built from the row, an event gift's gear cut to
/// its backpack rule (the rest filed in `deferred_gift_gear`), the result
/// applied to the wallet and inventory. A row that would hand over nothing is
/// skipped and left out entirely — nothing of it is filed.
///
/// `new_id` names every gear instance, so pieces stay distinct in the backpack
/// the next row's room is measured against.
pub fn walk(
    pending: Vec<FightGiftRow>,
    entry: &mut CharacterDbEntryEconomy,
    items: &HashMap<Uuid, GameDataItem>,
    repair_data: &blades_lib::features::repair::RepairData,
    mut new_id: impl FnMut() -> Uuid,
    tracker: &mut InventoryChangeTracker,
    now: i64,
) -> Walk {
    let mut out = Walk::default();
    for row in pending {
        if row.granted_at.is_some() {
            continue;
        }
        let Some(def) = row.gift_def() else {
            continue;
        };
        let rule = row.event().map(|(event, _)| event.gear_rule());
        // The row's view against the backpack as the rows before it left it —
        // the same cut the claim below makes (`claimable_view` is built on
        // `cap_gift_gear`).
        let view = match rule {
            Some(rule) => gift_capacity::claimable_view(
                &def,
                rule,
                &entry.character.0,
                &entry.inventory.0,
                items,
                repair_data,
                now,
            ),
            None => def.clone(),
        };
        if !gift_capacity::lists_anything(&view) {
            continue;
        }
        let mut reward = gifts::build_gift_reward(&def, items, repair_data);
        for piece in &mut reward.items {
            piece.id = new_id();
        }
        if let Some(rule) = rule {
            out.held_back += gift_capacity::cap_gift_gear(
                &mut reward,
                rule,
                row.id,
                &entry.character.0,
                &entry.inventory.0,
                &mut entry.server_state.0.deferred_gift_gear,
                now,
            );
        }
        apply_reward(
            &reward,
            &mut entry.wallet.0,
            &mut entry.inventory.0,
            &mut entry.character.0,
            tracker,
        );
        for line in view.items {
            merge_line(&mut out.lines, line);
        }
        super::season_rewards::merge_reward(&mut out.reward, reward);
        out.rows.push(row);
    }
    out
}

/// [`walk`] on a copy of `entry`: what a claim would pay right now, changing
/// nothing.
pub fn preview(
    pending: Vec<FightGiftRow>,
    entry: &CharacterDbEntryEconomy,
    items: &HashMap<Uuid, GameDataItem>,
    repair_data: &blades_lib::features::repair::RepairData,
    now: i64,
) -> Walk {
    let mut copy = CharacterDbEntryEconomy {
        id: entry.id,
        user_id: entry.user_id,
        character: JsonDbWrapper(entry.character.0.clone()),
        wallet: JsonDbWrapper(entry.wallet.0.clone()),
        inventory: JsonDbWrapper(entry.inventory.0.clone()),
        server_state: JsonDbWrapper(entry.server_state.0.clone()),
    };
    walk(
        pending,
        &mut copy,
        items,
        repair_data,
        Uuid::new_v4,
        &mut InventoryChangeTracker::default(),
        now,
    )
}

/// The claimed bundle `gift_id` among `granted` (rows of claimed bundles, see
/// [`super::arena_fight_gift::granted_in_bundles`]): the rows a bundle claim
/// granted under one timestamp whose set is `gift_id`, shown whole as a
/// claimed gift is.
pub fn claimed_bundle(granted: &[FightGiftRow], gift_id: Uuid) -> Option<GiftDef> {
    let mut groups: Vec<(i64, Vec<&FightGiftRow>)> = Vec::new();
    for row in granted {
        let Some(at) = row.granted_at else { continue };
        match groups.iter_mut().find(|(t, _)| *t == at) {
            Some((_, rows)) => rows.push(row),
            None => groups.push((at, vec![row])),
        }
    }
    let (_, rows) = groups.into_iter().find(|(_, rows)| {
        rows.len() > 1 && bundle_id(&rows.iter().map(|r| r.id).collect::<Vec<_>>()) == gift_id
    })?;
    let mut lines = Vec::new();
    for row in &rows {
        for line in row.gift_def()?.items {
            merge_line(&mut lines, line);
        }
    }
    Some(GiftDef {
        global_gift_id: gift_id,
        items: lines,
        chests: Vec::new(),
        start_time: 0,
        end_time: 0,
        claim_count_limit: 1,
        description: Some(format!("Arena: {} gifts", rows.len())),
    })
}

/// Add `line` to `lines`, summing it into an identical line already there.
fn merge_line(lines: &mut Vec<GiftItem>, line: GiftItem) {
    match lines.iter_mut().find(|l| {
        l.item_template_id == line.item_template_id
            && l.arcane_tier == line.arcane_tier
            && l.enchanting == line.enchanting
    }) {
        Some(same) => same.quantity += line.quantity,
        None => lines.push(line),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_id_is_the_set_not_the_order() {
        let (a, b, c) = (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3));
        assert_eq!(bundle_id(&[a, b]), bundle_id(&[b, a]));
        assert_ne!(bundle_id(&[a, b]), bundle_id(&[a, b, c]));
        assert_ne!(bundle_id(&[a, b]), a);
        assert_ne!(bundle_id(&[a, b]), b);
        assert_eq!(bundle_id(&[a, b]).get_version_num(), 8);
    }

    #[test]
    fn one_row_keeps_its_own_id() {
        let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
        assert_eq!(advertised_id(&[]), None);
        assert_eq!(advertised_id(&[a]), Some(a));
        assert_eq!(advertised_id(&[a, b]), Some(bundle_id(&[a, b])));
    }
}
