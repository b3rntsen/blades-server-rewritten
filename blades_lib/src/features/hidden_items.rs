//! Hidden items: a supporter's server-side storage chest (decision td-board19,
//! HauDrauf's proposal, tracker #721/#725). The pure half; the routes are
//! `server/src/hidden_items.rs`.
//!
//! # What it does
//!
//! A player ticks gear on the website. Ticked gear stops being sent to the game
//! client but stays on the character, kept by the server. Unticking brings it
//! back. The client never sees the item, so it takes no backpack slot (the
//! backpack limit is the client's own count of `backpack.items`, see
//! [`crate::features::gift_capacity`]), and no client request can name it.
//!
//! # How: the item MOVES, it is not filtered
//!
//! A hidden item is taken out of `inventory.backpack.items` and kept in
//! `server_state.hiddenItems.stored`. Filtering it out of each response instead
//! would leave every handler that changes the inventory (enchant, temper,
//! salvage, sell, repair, gifts, the supporter agents, and whatever is written
//! next) one forgotten check away from touching an item the player cannot see.
//! Moved, it is simply not there: a request naming it finds no item, exactly as
//! for an item the character never had, and the backpack count drops by one.
//!
//! `server_state` because it travels with the character. A user has ONE live
//! `characters` row that every alt takes turns occupying; `server_state` is
//! copied verbatim into the alt's `character_versions` snapshot and restored on
//! a switch or another alt's import (`admin::restore_incoming_alt_state`), and
//! the new-app world copies it with the row. A table keyed by the row id would
//! have shown one alt's hidden items to the next alt to play on that row.
//!
//! # When it moves
//!
//! [`HiddenItems::wanted`] is the player's choice; [`HiddenItems::stored`] is
//! what has actually moved. [`reconcile`] brings the second in line with the
//! first. It runs where the client cannot be holding a stale copy: on the
//! website's request when the game is closed (or the alt is parked), and on the
//! game's own full inventory fetch, whose response replaces the client's
//! inventory wholesale. A choice made while the game is open therefore takes
//! effect at the next login/full inventory fetch.
//!
//! # Safeguards
//!
//! * Equipped gear, and gear named in any saved loadout profile, cannot be
//!   hidden ([`check_hideable`]); [`reconcile`] checks again at move time and
//!   drops the choice if the item has been equipped or put in a profile since.
//! * Reversible: with the feature off, [`reconcile`] moves everything back and
//!   keeps the choices, so turning it on again hides the same items.
//! * An item whose id is already back in the inventory (a re-import of the same
//!   capture) is not returned a second time.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::user_data::{CompleteInventory, Item};

/// Most items one request may name, hide and show together.
pub const MAX_REQUEST_ITEMS: usize = 500;

/// A character's hidden items: the choice and what has moved.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HiddenItems {
    /// Item instance ids the player wants hidden.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub wanted: BTreeSet<Uuid>,
    /// Items taken out of the backpack, by instance id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub stored: BTreeMap<Uuid, Item>,
}

impl HiddenItems {
    pub fn is_empty(&self) -> bool {
        self.wanted.is_empty() && self.stored.is_empty()
    }

    /// The templates of the stored items: still HELD by the character, for the
    /// unique-artifact rules (#705), even though the client cannot see them.
    pub fn templates(&self) -> impl Iterator<Item = Uuid> + '_ {
        self.stored.values().map(|i| i.item_template_id)
    }

    /// `true` when the item is hidden or about to be.
    pub fn is_hidden_or_pending(&self, id: &Uuid) -> bool {
        self.wanted.contains(id) || self.stored.contains_key(id)
    }
}

/// Every item instance id named in the character's saved loadout profiles
/// (`character.loadoutProfiles[*].equippedItems[*].itemId`).
pub fn profile_item_ids(loadout_profiles: &Value) -> HashSet<Uuid> {
    let mut out = HashSet::new();
    let Some(profiles) = loadout_profiles.as_array() else {
        return out;
    };
    for p in profiles {
        let Some(items) = p.get("equippedItems").and_then(Value::as_array) else {
            continue;
        };
        for e in items {
            if let Some(id) = e
                .get("itemId")
                .and_then(Value::as_str)
                .and_then(|s| Uuid::parse_str(s.trim()).ok())
            {
                out.insert(id);
            }
        }
    }
    out
}

/// Why an item cannot be hidden.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum HideRefusal {
    /// It is worn.
    Equipped,
    /// A saved loadout profile names it.
    InLoadout,
    /// The character has no such item.
    NotOwned,
}

fn is_equipped(inv: &CompleteInventory, id: &Uuid) -> bool {
    inv.loadout.equipped_items.0.values().any(|e| e.id == *id)
}

/// Can `id` be hidden?
pub fn check_hideable(
    inv: &CompleteInventory,
    hidden: &HiddenItems,
    profile_ids: &HashSet<Uuid>,
    id: &Uuid,
) -> Result<(), HideRefusal> {
    if is_equipped(inv, id) {
        return Err(HideRefusal::Equipped);
    }
    if profile_ids.contains(id) {
        return Err(HideRefusal::InLoadout);
    }
    if inv.backpack.items.0.contains_key(id) || hidden.stored.contains_key(id) {
        Ok(())
    } else {
        Err(HideRefusal::NotOwned)
    }
}

/// Record a choice: `hide` joins [`HiddenItems::wanted`], `show` leaves it.
/// All or nothing: one refused item changes nothing, and every refusal is
/// returned. Showing never fails (an unknown id is a no-op).
pub fn choose(
    inv: &CompleteInventory,
    hidden: &mut HiddenItems,
    profile_ids: &HashSet<Uuid>,
    hide: &[Uuid],
    show: &[Uuid],
) -> Result<(), Vec<(Uuid, HideRefusal)>> {
    let refused: Vec<(Uuid, HideRefusal)> = hide
        .iter()
        .filter_map(|id| {
            check_hideable(inv, hidden, profile_ids, id)
                .err()
                .map(|r| (*id, r))
        })
        .collect();
    if !refused.is_empty() {
        return Err(refused);
    }
    for id in show {
        hidden.wanted.remove(id);
    }
    for id in hide {
        hidden.wanted.insert(*id);
    }
    Ok(())
}

/// What one [`reconcile`] moved.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Reconciled {
    /// Taken out of the backpack.
    pub hidden: Vec<Uuid>,
    /// Put back into the backpack.
    pub shown: Vec<Uuid>,
    /// Choices dropped: the item was gone, equipped, or in a loadout profile.
    pub dropped: Vec<Uuid>,
    /// Stored copies not returned because the id was already in the inventory.
    pub duplicates: Vec<Uuid>,
}

impl Reconciled {
    pub fn changed_inventory(&self) -> bool {
        !self.hidden.is_empty() || !self.shown.is_empty()
    }
    pub fn changed_state(&self) -> bool {
        self.changed_inventory() || !self.dropped.is_empty() || !self.duplicates.is_empty()
    }
}

/// Move items so that [`HiddenItems::stored`] matches [`HiddenItems::wanted`]
/// (everything returned when `enabled` is false). Bumps `backpack_version`
/// when the backpack changed, so the client takes the new inventory.
pub fn reconcile(
    inv: &mut CompleteInventory,
    hidden: &mut HiddenItems,
    profile_ids: &HashSet<Uuid>,
    enabled: bool,
) -> Reconciled {
    let mut out = Reconciled::default();

    // Return what is no longer wanted (everything, with the feature off).
    let to_show: Vec<Uuid> = hidden
        .stored
        .keys()
        .filter(|id| !enabled || !hidden.wanted.contains(id))
        .copied()
        .collect();
    for id in to_show {
        let item = hidden.stored.remove(&id).expect("key just listed");
        if inv.backpack.items.0.contains_key(&id) || is_equipped(inv, &id) {
            out.duplicates.push(id);
        } else {
            inv.backpack.items.0.insert(id, item);
            out.shown.push(id);
        }
    }

    if enabled {
        let wanted: Vec<Uuid> = hidden.wanted.iter().copied().collect();
        for id in wanted {
            if hidden.stored.contains_key(&id) {
                continue;
            }
            let movable = !is_equipped(inv, &id)
                && !profile_ids.contains(&id)
                && inv.backpack.items.0.contains_key(&id);
            if movable {
                let item = inv.backpack.items.0.remove(&id).expect("checked");
                hidden.stored.insert(id, item);
                out.hidden.push(id);
            } else {
                hidden.wanted.remove(&id);
                out.dropped.push(id);
            }
        }
    }

    if out.changed_inventory() {
        inv.backpack_version += 1;
    }
    out
}

/// `inv` as a web-side agent may act on it: without the items the player wants
/// hidden (moved or not yet). The supporter agents plan against this, so a
/// slow-sell line cannot sell an item ticked while the game was open.
pub fn visible_inventory(inv: &CompleteInventory, hidden: &HiddenItems) -> CompleteInventory {
    let mut view = inv.clone();
    view.backpack
        .items
        .0
        .retain(|id, _| !hidden.is_hidden_or_pending(id));
    view
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::user_data::{Backpack, ItemPropertiesAll, Loadout, SingleEquippedItem, Treasury};
    use serde_json::json;

    fn item(t: u128) -> Item {
        Item {
            item_template_id: Uuid::from_u128(t),
            grade: None,
            tempering_level: 3,
            durability: 80.0,
            properties: ItemPropertiesAll::default(),
            arcane_tier: None,
        }
    }

    const BAG_A: Uuid = Uuid::from_u128(0xa);
    const BAG_B: Uuid = Uuid::from_u128(0xb);
    const WORN: Uuid = Uuid::from_u128(0xc);
    const IN_PROFILE: Uuid = Uuid::from_u128(0xd);

    fn inv() -> CompleteInventory {
        let mut inv = CompleteInventory {
            backpack: Backpack::default(),
            loadout: Loadout::default(),
            treasury: Treasury::default(),
            overflow_treasury: Treasury::default(),
            backpack_version: 10,
            treasury_version: 1,
        };
        inv.backpack.items.0.insert(BAG_A, item(1));
        inv.backpack.items.0.insert(BAG_B, item(2));
        inv.backpack.items.0.insert(IN_PROFILE, item(4));
        let slot = Uuid::from_u128(0x5107);
        inv.loadout.equipped_items.0.insert(
            slot,
            SingleEquippedItem {
                id: WORN,
                slot,
                item: item(3),
            },
        );
        inv
    }

    fn profiles() -> HashSet<Uuid> {
        profile_item_ids(&json!([
            null,
            {"name": "pvp", "equippedItems": [
                {"slot": "417e79de-c810-42f8-8273-f9759df6ae25", "itemId": IN_PROFILE.to_string()},
                {"slot": "862605de-c67f-4bce-b527-4e5fb6f25162"}
            ]}
        ]))
    }

    #[test]
    fn profile_ids_read_every_saved_profile_and_skip_empty_slots() {
        assert_eq!(profiles(), HashSet::from([IN_PROFILE]));
        assert!(profile_item_ids(&json!(null)).is_empty());
    }

    #[test]
    fn equipped_and_loadout_items_cannot_be_hidden() {
        let inv = inv();
        let mut h = HiddenItems::default();
        let err = choose(&inv, &mut h, &profiles(), &[BAG_A, WORN, IN_PROFILE], &[]).unwrap_err();
        assert_eq!(
            err,
            vec![
                (WORN, HideRefusal::Equipped),
                (IN_PROFILE, HideRefusal::InLoadout)
            ]
        );
        assert!(h.wanted.is_empty(), "all or nothing: BAG_A was not chosen");
        let err = choose(&inv, &mut h, &profiles(), &[Uuid::from_u128(99)], &[]).unwrap_err();
        assert_eq!(err[0].1, HideRefusal::NotOwned);
    }

    #[test]
    fn hidden_items_leave_the_payload_and_come_back_after_unhide() {
        let mut inv = inv();
        let mut h = HiddenItems::default();
        choose(&inv, &mut h, &profiles(), &[BAG_A], &[]).unwrap();
        let r = reconcile(&mut inv, &mut h, &profiles(), true);
        assert_eq!(r.hidden, vec![BAG_A]);
        assert!(!inv.backpack.items.0.contains_key(&BAG_A));
        assert_eq!(inv.backpack_version, 11);
        let wire = serde_json::to_string(&inv).unwrap();
        assert!(
            !wire.contains(&BAG_A.to_string()),
            "absent from the client payload"
        );
        assert_eq!(h.stored[&BAG_A], item(1), "kept whole on the server");

        // Reconcile again: nothing moves.
        assert_eq!(
            reconcile(&mut inv, &mut h, &profiles(), true),
            Reconciled::default()
        );

        choose(&inv, &mut h, &profiles(), &[], &[BAG_A]).unwrap();
        let r = reconcile(&mut inv, &mut h, &profiles(), true);
        assert_eq!(r.shown, vec![BAG_A]);
        assert_eq!(inv.backpack.items.0[&BAG_A], item(1));
        assert!(h.is_empty());
        assert_eq!(inv.backpack_version, 12);
    }

    #[test]
    fn hiding_frees_backpack_slots() {
        let mut inv = inv();
        let before = crate::features::gift_capacity::backpack_used(&inv);
        let mut h = HiddenItems::default();
        choose(&inv, &mut h, &profiles(), &[BAG_A, BAG_B], &[]).unwrap();
        reconcile(&mut inv, &mut h, &profiles(), true);
        assert_eq!(
            crate::features::gift_capacity::backpack_used(&inv),
            before - 2
        );
    }

    #[test]
    fn a_choice_overtaken_by_an_equip_or_a_profile_is_dropped_at_move_time() {
        let mut inv = inv();
        let mut h = HiddenItems::default();
        choose(&inv, &mut h, &HashSet::new(), &[BAG_A, BAG_B], &[]).unwrap();
        // Since the tick: BAG_A was put into a profile, BAG_B equipped.
        let slot = Uuid::from_u128(0x5108);
        let b = inv.backpack.items.0.remove(&BAG_B).unwrap();
        inv.loadout.equipped_items.0.insert(
            slot,
            SingleEquippedItem {
                id: BAG_B,
                slot,
                item: b,
            },
        );
        let r = reconcile(&mut inv, &mut h, &HashSet::from([BAG_A]), true);
        assert!(r.hidden.is_empty());
        assert_eq!(r.dropped.len(), 2);
        assert!(inv.backpack.items.0.contains_key(&BAG_A));
        assert!(h.is_empty());
        assert_eq!(inv.backpack_version, 10, "nothing moved");
    }

    #[test]
    fn a_choice_whose_item_was_sold_meanwhile_is_dropped() {
        let mut inv = inv();
        let mut h = HiddenItems::default();
        choose(&inv, &mut h, &profiles(), &[BAG_A], &[]).unwrap();
        inv.backpack.items.0.remove(&BAG_A);
        let r = reconcile(&mut inv, &mut h, &profiles(), true);
        assert_eq!(r.dropped, vec![BAG_A]);
        assert!(h.is_empty());
    }

    #[test]
    fn flag_off_shows_everything_and_keeps_the_choice() {
        let mut inv = inv();
        let mut h = HiddenItems::default();
        choose(&inv, &mut h, &profiles(), &[BAG_A, BAG_B], &[]).unwrap();
        reconcile(&mut inv, &mut h, &profiles(), true);
        assert_eq!(inv.backpack.items.0.len(), 1);

        let r = reconcile(&mut inv, &mut h, &profiles(), false);
        assert_eq!(r.shown.len(), 2);
        assert_eq!(inv.backpack.items.0.len(), 3, "everything is shown again");
        assert!(h.stored.is_empty());
        assert_eq!(h.wanted.len(), 2, "the choice survives");

        // Back on: the same items hide again.
        reconcile(&mut inv, &mut h, &profiles(), true);
        assert_eq!(inv.backpack.items.0.len(), 1);
    }

    #[test]
    fn a_stored_item_already_back_in_the_inventory_is_not_returned_twice() {
        let mut inv = inv();
        let mut h = HiddenItems::default();
        choose(&inv, &mut h, &profiles(), &[BAG_A], &[]).unwrap();
        reconcile(&mut inv, &mut h, &profiles(), true);
        // A re-import of the same capture brings BAG_A back.
        inv.backpack.items.0.insert(BAG_A, item(1));
        h.wanted.clear();
        let r = reconcile(&mut inv, &mut h, &profiles(), true);
        assert_eq!(r.duplicates, vec![BAG_A]);
        assert_eq!(inv.backpack.items.0.len(), 3);
    }

    #[test]
    fn requests_naming_a_hidden_item_find_nothing() {
        let mut inv = inv();
        let mut h = HiddenItems::default();
        choose(&inv, &mut h, &profiles(), &[BAG_A], &[]).unwrap();
        reconcile(&mut inv, &mut h, &profiles(), true);
        // Every inventory handler looks the item up here or via owned_gear_item.
        assert!(crate::features::character_ops::owned_gear_item(&inv, &BAG_A).is_none());
    }

    #[test]
    fn agents_never_see_a_pending_item() {
        let inv = inv();
        let mut h = HiddenItems::default();
        choose(&inv, &mut h, &profiles(), &[BAG_A], &[]).unwrap();
        let view = visible_inventory(&inv, &h);
        assert!(!view.backpack.items.0.contains_key(&BAG_A));
        assert!(view.backpack.items.0.contains_key(&BAG_B));
    }

    #[test]
    fn a_hidden_item_is_still_held_for_the_unique_artifact_rule() {
        let mut inv = inv();
        let mut st = crate::server_state::ServerState::default();
        choose(&inv, &mut st.hidden_items, &profiles(), &[BAG_A], &[]).unwrap();
        reconcile(&mut inv, &mut st.hidden_items, &profiles(), true);
        let held = crate::economy::held_item_templates(&inv, &st);
        assert!(held.contains(&Uuid::from_u128(1)));
    }

    #[test]
    fn old_state_without_the_key_reads_empty_and_writes_nothing() {
        let h: HiddenItems = serde_json::from_value(json!({})).unwrap();
        assert!(h.is_empty());
        let st: crate::server_state::ServerState = serde_json::from_str("{}").unwrap();
        assert!(st.hidden_items.is_empty());
        assert!(
            serde_json::to_value(&st)
                .unwrap()
                .get("hiddenItems")
                .is_none()
        );
    }

    #[test]
    fn stored_items_round_trip_through_server_state() {
        let mut st = crate::server_state::ServerState::default();
        st.hidden_items.wanted.insert(BAG_A);
        st.hidden_items.stored.insert(BAG_A, item(1));
        let v = serde_json::to_value(&st).unwrap();
        assert!(v["hiddenItems"]["stored"].is_array() || v["hiddenItems"]["stored"].is_object());
        let back: crate::server_state::ServerState = serde_json::from_value(v).unwrap();
        assert_eq!(back.hidden_items, st.hidden_items);
    }
}
