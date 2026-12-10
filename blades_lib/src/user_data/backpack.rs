use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use uuid::Uuid;

use crate::generate_map_to_vec_serialization;

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
struct StackableItemStorageEntry {
    count: u64,
}

generate_map_to_vec_serialization!(
    stackable_item_serde,
    StackableItemStorageEntry,
    item_template_id
);

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct StackableItems(
    #[serde(
        serialize_with = "stackable_item_serde::serialize",
        deserialize_with = "stackable_item_serde::deserialize"
    )]
    HashMap<Uuid, StackableItemStorageEntry>,
);

impl StackableItems {
    /// Current count of a stackable template (0 if absent).
    pub fn count(&self, template: Uuid) -> u64 {
        self.0.get(&template).map(|e| e.count).unwrap_or(0)
    }

    /// Grant `count` of a template, returning the new total.
    pub fn add(&mut self, template: Uuid, count: u64) -> u64 {
        let entry = self
            .0
            .entry(template)
            .or_insert(StackableItemStorageEntry { count: 0 });
        entry.count += count;
        entry.count
    }

    /// Consume `count` of a template. Returns the remaining count on success, or
    /// `Err(available)` if there isn't enough. A template consumed to zero is
    /// removed from the map (so the inventory diff reports it as removed).
    pub fn remove(&mut self, template: Uuid, count: u64) -> Result<u64, u64> {
        let have = self.count(template);
        if have < count {
            return Err(have);
        }
        let entry = self.0.get_mut(&template).expect("checked above");
        entry.count -= count;
        let remaining = entry.count;
        if remaining == 0 {
            self.0.remove(&template);
        }
        Ok(remaining)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Snapshot the current counts for callers that must construct a compact
    /// response diff later (notably the Arena match-end card). The private storage
    /// entry stays encapsulated; callers only receive stable value pairs.
    pub fn counts(&self) -> impl Iterator<Item = (Uuid, u64)> + '_ {
        self.0
            .iter()
            .map(|(template, entry)| (*template, entry.count))
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ItemSingleProperty {
    pub id: Uuid,
    pub tier: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq)]
#[serde(rename_all = "UPPERCASE")]
pub struct ItemPropertiesAll {
    // Defaulted so an item carrying only one of the two property kinds (common in
    // capture-derived rewards) still deserializes.
    #[serde(default)]
    pub enchanting: Vec<ItemSingleProperty>,
    #[serde(default)]
    pub grading: Vec<ItemSingleProperty>,
}

// `PartialEq` so a buyback slot (which stores the sold item verbatim) can be
// compared in tests and round-tripped; `f64` durability means PartialEq, not Eq.
#[derive(Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Item {
    pub item_template_id: Uuid,
    /// Jewelry's quality axis, retail's `grade`. Declared here because that is where
    /// retail put it: the captured field order is `id, itemTemplateId, grade,
    /// temperingLevel, durability, properties, arcaneTier, slot`.
    ///
    /// `Option` + `skip_serializing_if` is the FAITHFUL shape, not a convenience. Across
    /// the 131 instanced items in the capture repo's `reference/capture-599.jsonl`,
    /// `grade` and `temperingLevel`/`durability` never once co-occur: 32 items carry a
    /// grade and no tempering/durability, 86 carry tempering/durability and no grade.
    /// Retail omits the key entirely rather than sending `null` (not one explicit null in
    /// the captures), so a plain `u64` would invent `"grade": 0` on every weapon and every
    /// piece of armour — a shape retail never sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grade: Option<u64>,
    // Defaulted so capture-derived reward items that omit them (special/consumable
    // items carrying only a grade) still deserialize; normal gear always sends them.
    #[serde(default)]
    pub tempering_level: u64,
    #[serde(default)]
    pub durability: f64,
    //TODO: do not serialize if there is no property
    #[serde(default)]
    pub properties: ItemPropertiesAll,
    /// Retail's `arcaneTier` — the enchant tier an item ends at. Orthogonal to `grade`:
    /// unlike grade it rides on BOTH item kinds (in the captures 11 arcane items also
    /// carry tempering/durability and 8 do not).
    ///
    /// Omitted-when-absent for the same reason as `grade`, and it matters more here: this
    /// struct is serialized into the arena op54 round-start PROFILE
    /// (`arena::matchmaker`'s `profile_equipped_json`), so an always-emitted key would
    /// change the ENet wire for every item that has no arcane tier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arcane_tier: Option<u64>,
}

/// Hand-written so that a graded item never also carries `temperingLevel` and
/// `durability`.
///
/// Retail NEVER sends both. Measured over 272,240 instanced items in captured
/// retail bodies: 82,349 carry a grade and neither tempering nor durability,
/// 187,787 carry tempering/durability and no grade, 2,104 carry neither, and
/// **zero** carry both. The struct's own doc has said as much since it was
/// written, but only `grade` and `arcaneTier` were given
/// `skip_serializing_if` — `temperingLevel` and `durability` are plain
/// non-optional fields, so they went out on every item including jewelry.
///
/// The result on production was 2,568 items across 49 characters carrying a
/// shape the client has never seen. It is not fatal — 16 of those characters
/// have played arena matches since — but it is wrong, and "the client tolerates
/// it" is not the standard here.
///
/// `serialize_map` rather than `serialize_struct` because `Items` flattens this
/// into an entry that also carries the instance `id`, and serde's `flatten`
/// requires the inner value to serialize as a map.
///
/// Field order follows the captures: `itemTemplateId, grade, temperingLevel,
/// durability, properties, arcaneTier`.
impl Serialize for Item {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;

        // A graded item is jewelry: retail gives it a grade and no wear.
        let graded = self.grade.is_some();

        let mut len = 2; // itemTemplateId + properties
        if graded {
            len += 1; // grade
        } else {
            len += 2; // temperingLevel + durability
        }
        if self.arcane_tier.is_some() {
            len += 1;
        }

        let mut map = serializer.serialize_map(Some(len))?;
        map.serialize_entry("itemTemplateId", &self.item_template_id)?;
        if let Some(grade) = &self.grade {
            map.serialize_entry("grade", grade)?;
        } else {
            map.serialize_entry("temperingLevel", &self.tempering_level)?;
            map.serialize_entry("durability", &self.durability)?;
        }
        map.serialize_entry("properties", &self.properties)?;
        if let Some(arcane) = &self.arcane_tier {
            map.serialize_entry("arcaneTier", arcane)?;
        }
        map.end()
    }
}

generate_map_to_vec_serialization!(items_serde, Item, id);

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct Items(
    #[serde(
        serialize_with = "items_serde::serialize",
        deserialize_with = "items_serde::deserialize"
    )]
    pub HashMap<Uuid, Item>,
);
impl Items {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct Backpack {
    pub stackable_items: StackableItems,
    pub items: Items,
}

// camelCase is REQUIRED: the client reads `removedItems`/`stackableItems`/
// `removedStackableItems` from the inventory diff. Serializing snake_case meant the
// client never saw removed items → backpack desync → the screen hung on any inventory
// mutation (temper/craft/buy/sell/repair/salvage). Matches the captured wire shape.
#[derive(Serialize, Debug, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct BackpackUpdate {
    pub stackable_items: StackableItems,
    pub items: Items,
    pub removed_items: HashSet<Uuid>,
    pub removed_stackable_items: HashSet<Uuid>,
}

impl Backpack {
    pub fn generate_client_update(&self, tracker: &BackpackChangeTracker) -> BackpackUpdate {
        let mut update = BackpackUpdate::default();

        for changed_stackable_id in &tracker.stackable_items {
            if let Some(item) = self.stackable_items.0.get(changed_stackable_id) {
                update
                    .stackable_items
                    .0
                    .insert(*changed_stackable_id, item.clone());
            } else {
                update.removed_stackable_items.insert(*changed_stackable_id);
            }
        }

        for changed_item_id in &tracker.items {
            if let Some(item) = self.items.0.get(changed_item_id) {
                update.items.0.insert(*changed_item_id, item.clone());
            } else {
                update.removed_items.insert(*changed_item_id);
            }
        }
        update
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SingleEquippedItem {
    pub id: Uuid,
    /// This should be kept up to date with what slot it is in the parent EquippedItems
    pub slot: Uuid,
    #[serde(flatten)]
    pub item: Item,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct EquippedItems(
    /// the UUID is the slot, and NOT the item id
    pub HashMap<Uuid, SingleEquippedItem>,
);

impl EquippedItems {
    /// This equipment as ANOTHER player's client is sent it: clones flagged
    /// `showToOthersAsBase` shown as their retail base (see
    /// [`crate::game_data::newblades_content::template_seen_by_others`]). The
    /// owner's own views keep the stored items.
    pub fn as_seen_by_others(&self) -> EquippedItems {
        self.map_templates(crate::game_data::newblades_content::template_seen_by_others)
    }

    /// [`Self::as_seen_by_others`] against an explicit clone -> base map.
    pub fn as_seen_by_others_with(
        &self,
        shown_as_base: &std::collections::HashMap<String, String>,
    ) -> EquippedItems {
        self.map_templates(|t| {
            crate::game_data::newblades_content::template_seen_by_others_with(t, shown_as_base)
        })
    }

    fn map_templates(&self, f: impl Fn(Uuid) -> Uuid) -> EquippedItems {
        let mut out = self.clone();
        for e in out.0.values_mut() {
            e.item.item_template_id = f(e.item.item_template_id);
        }
        out
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct Loadout {
    pub equipped_items: EquippedItems,
    /// Equipped consumables (potions), by their stackable TEMPLATE id. Consumables are
    /// stackable — they live in `backpack.stackableItems` (template id + count), not in
    /// the instanced `backpack.items`, so an equipped consumable is a template id, not
    /// an instanced `SingleEquippedItem`. The client's REST loadout carries these in a
    /// separate `equippedConsumables` list (il2cpp `PlayerLoadoutPreset`
    /// DATA_MEMBER_EQUIPPED_CONSUMABLES / `ItemLoadoutUpdateRequest`+consumables), so we
    /// model them as their own list rather than shoehorning them into `equippedItems`.
    /// `skip_serializing_if` empty keeps the wire byte-identical for characters with no
    /// equipped consumable (the common case, and every pre-existing stored character).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub equipped_consumables: Vec<Uuid>,
}

#[derive(Serialize, Debug, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct LoadoutUpdate {
    pub equipped_items: EquippedItems,
    /// Omitted when empty, as retail did (#356): of 3,669 `loadout` objects in the
    /// capture snapshot's responses, 49 carried a non-empty `unequippedItemSlots` and
    /// none an empty one.
    #[serde(skip_serializing_if = "HashSet::is_empty")]
    pub unequipped_item_slots: HashSet<Uuid>,
    /// The full equipped-consumable list AFTER this update (echoed only when it changed
    /// this request), so the client's loadout diff sees the potion equip land. Omitted
    /// when unchanged to keep the diff minimal / wire-identical to the gear-only path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub equipped_consumables: Option<Vec<Uuid>>,
}

impl Loadout {
    pub fn generate_client_update(&self, tracker: &LoadoutChangeTracker) -> LoadoutUpdate {
        let mut update = LoadoutUpdate::default();

        for updated_loadout in &tracker.modified_equipped_items {
            if let Some(item) = self.equipped_items.0.get(&updated_loadout) {
                update
                    .equipped_items
                    .0
                    .insert(*updated_loadout, item.clone());
            } else {
                update.unequipped_item_slots.insert(*updated_loadout);
            }
        }
        // Echo the current equipped-consumable list only when it changed this request
        // (the tracker flag) — so a potion equip/unequip is reflected in the diff and
        // the client stops surfacing "Unable to connect".
        if tracker.consumables_changed {
            update.equipped_consumables = Some(self.equipped_consumables.clone());
        }
        update
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Chest {
    /// A treasury chest id is a number stored as a string ("1", "2", …).
    pub id: String,
    /// SIGNED: the tutorial's first chest is `TierSpecial_TutorialFirstChest` (-1)
    /// in the treasury too, as retail listed it (report #307).
    pub tier: i64,
    pub level: u64,
}

impl Chest {
    pub fn new(id: String, tier: i64, level: u64) -> Self {
        Chest { id, tier, level }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct Treasury {
    chests: Vec<Chest>,
}

impl Treasury {
    pub fn chests(&self) -> &[Chest] {
        &self.chests
    }

    /// Next free numeric chest id (max existing + 1), as a string.
    fn next_id(&self) -> String {
        let max = self
            .chests
            .iter()
            .filter_map(|c| c.id.parse::<u64>().ok())
            .max()
            .unwrap_or(0);
        (max + 1).to_string()
    }

    /// Numeric id the next granted chest will receive. Arena match-end results are
    /// sent before their asynchronous PostgreSQL write completes, so the card needs
    /// this value to advertise the same chest ids that `add_chest` will persist.
    pub fn next_chest_id(&self) -> u64 {
        self.chests
            .iter()
            .filter_map(|c| c.id.parse::<u64>().ok())
            .max()
            .unwrap_or(0)
            + 1
    }

    /// Add a chest of the given tier/level, returning its new id.
    pub fn add_chest(&mut self, tier: i64, level: u64) -> String {
        let id = self.next_id();
        self.chests.push(Chest::new(id.clone(), tier, level));
        id
    }

    pub fn get_chest(&self, id: &str) -> Option<&Chest> {
        self.chests.iter().find(|c| c.id == id)
    }

    /// Remove a chest by id, returning it if present.
    pub fn remove_chest(&mut self, id: &str) -> Option<Chest> {
        let pos = self.chests.iter().position(|c| c.id == id)?;
        Some(self.chests.remove(pos))
    }

    /// Append an already-identified chest (ids are allocated across the treasury
    /// AND the overflow treasury by [`CompleteInventory::next_chest_id`]).
    pub fn push_chest(&mut self, chest: Chest) {
        self.chests.push(chest);
    }

    /// Drain every chest out of this treasury.
    pub fn take_all(&mut self) -> Vec<Chest> {
        std::mem::take(&mut self.chests)
    }
}

/// How many chests the treasury holds before a found chest goes to the overflow
/// treasury instead.
///
/// `ChestData._maxChestCount` in the shipped `gameplaymetadata` bundle is 100, and
/// every `_extraTreasuryLevelList` row has `_count: 0`, so the cap is flat — a
/// treasury upgrade level adds nothing. Retail agrees: capture 37528 took a
/// treasury from 98 to 100 with two dungeon chests and put the third straight into
/// `overflowTreasury` (report #451).
pub const TREASURY_CAPACITY: usize = 100;

/// The treasury diff returned to the client: chests added this request (full) and the
/// ids removed (`removedChests`). Default is `{chests:[]}` — wire-identical to the
/// previous always-empty `Treasury::default()` the inventory update used to send.
#[derive(Serialize, Debug, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct TreasuryUpdate {
    pub chests: Vec<Chest>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub removed_chests: Vec<String>,
}

#[derive(Default, Debug, Clone)]
pub struct TreasuryChangeTracker {
    /// Ids of chests added this request.
    pub added: Vec<String>,
    /// Ids of chests removed this request.
    pub removed: Vec<String>,
}

impl Treasury {
    pub fn generate_client_update(&self, tracker: &TreasuryChangeTracker) -> TreasuryUpdate {
        TreasuryUpdate {
            chests: tracker
                .added
                .iter()
                .filter_map(|id| self.get_chest(id).cloned())
                .collect(),
            removed_chests: tracker.removed.clone(),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct CompleteInventory {
    pub backpack: Backpack,
    pub loadout: Loadout,
    pub treasury: Treasury,
    // what is this overflow treasury responsible for?
    pub overflow_treasury: Treasury,
    pub backpack_version: u64,
    pub treasury_version: u64,
}

#[derive(Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct CompleteInventoryUpdate {
    pub backpack: BackpackUpdate,
    pub loadout: LoadoutUpdate,
    pub treasury: TreasuryUpdate,
    pub overflow_treasury: TreasuryUpdate,
    pub backpack_version: u64,
    pub treasury_version: u64,
}

impl CompleteInventory {
    /// Every item template the character holds as an instanced item, carried or
    /// equipped. What a "do you already own this artifact" check reads (#310).
    pub fn item_templates(&self) -> HashSet<Uuid> {
        self.backpack
            .items
            .0
            .values()
            .map(|item| item.item_template_id)
            .chain(
                self.loadout
                    .equipped_items
                    .0
                    .values()
                    .map(|equipped| equipped.item.item_template_id),
            )
            .collect()
    }

    pub fn generate_client_update(
        &self,
        tracker: &InventoryChangeTracker,
    ) -> CompleteInventoryUpdate {
        CompleteInventoryUpdate {
            backpack_version: self.backpack_version,
            treasury_version: self.treasury_version,
            backpack: self
                .backpack
                .generate_client_update(&tracker.modified_backpack),
            loadout: self
                .loadout
                .generate_client_update(&tracker.modified_loadout),
            treasury: self
                .treasury
                .generate_client_update(&tracker.modified_treasury),
            overflow_treasury: self
                .overflow_treasury
                .generate_client_update(&tracker.modified_overflow_treasury),
        }
    }

    /// The id the next chest receives, unique across the treasury and the overflow
    /// treasury (retail numbered them from one sequence: overflow chest 118 sat
    /// beside treasury chests 1..117 in capture 37528).
    pub fn next_chest_id(&self) -> u64 {
        self.treasury
            .next_chest_id()
            .max(self.overflow_treasury.next_chest_id())
    }

    /// Add a chest to the treasury regardless of capacity. Store, gift, arena and
    /// quest-reward chests take this path: retail overflow is only observed for
    /// chests found in a dungeon, and those callers advertise ids up front.
    pub fn add_treasury_chest(&mut self, tier: i64, level: u64) -> String {
        let id = self.next_chest_id().to_string();
        self.treasury
            .push_chest(Chest::new(id.clone(), tier, level));
        id
    }

    /// Add a chest found in a dungeon. With the treasury at
    /// [`TREASURY_CAPACITY`] it goes to `overflowTreasury`, which is what the
    /// client waits for: it then opens it on the spot with
    /// `POST /chests/{id}/collect?fastTrack=True`. Granting it into a full treasury
    /// instead left the client trying to open an overflow chest that did not exist,
    /// and the game had to be restarted (report #451).
    pub fn add_found_chest(
        &mut self,
        tier: i64,
        level: u64,
        tracker: &mut InventoryChangeTracker,
    ) -> String {
        let id = self.next_chest_id().to_string();
        let chest = Chest::new(id.clone(), tier, level);
        if self.treasury.chests().len() >= TREASURY_CAPACITY {
            self.overflow_treasury.push_chest(chest);
            tracker.modified_overflow_treasury.added.push(id.clone());
        } else {
            self.treasury.push_chest(chest);
            tracker.modified_treasury.added.push(id.clone());
        }
        id
    }
}

#[derive(Default, Debug, Clone)]
pub struct BackpackChangeTracker {
    pub stackable_items: HashSet<Uuid>,
    pub items: HashSet<Uuid>,
}

#[derive(Default, Debug, Clone)]
pub struct LoadoutChangeTracker {
    pub modified_equipped_items: HashSet<Uuid>,
    /// Set when the equipped-consumable list changed this request, so the loadout diff
    /// echoes `equippedConsumables`.
    pub consumables_changed: bool,
}

#[derive(Default, Debug, Clone)]
pub struct InventoryChangeTracker {
    pub modified_loadout: LoadoutChangeTracker,
    pub modified_backpack: BackpackChangeTracker,
    pub modified_treasury: TreasuryChangeTracker,
    pub modified_overflow_treasury: TreasuryChangeTracker,
}

#[cfg(test)]
mod wire_camelcase_tests {
    use super::*;
    #[test]
    fn inventory_diff_is_camelcase() {
        let mut bp = BackpackUpdate::default();
        bp.removed_items.insert(uuid::Uuid::nil());
        let j = serde_json::to_string(&bp).unwrap();
        assert!(
            j.contains("removedItems"),
            "BackpackUpdate not camelCase: {j}"
        );
        assert!(
            !j.contains("removed_items"),
            "BackpackUpdate still snake: {j}"
        );
        let mut lo = LoadoutUpdate::default();
        lo.unequipped_item_slots.insert(uuid::Uuid::nil());
        let lj = serde_json::to_string(&lo).unwrap();
        assert!(
            lj.contains("equippedItems") && lj.contains("unequippedItemSlots"),
            "LoadoutUpdate not camelCase: {lj}"
        );
    }

    /// #356: retail never served an empty `unequippedItemSlots` (0 of 3,669 loadout
    /// objects); it left the key out.
    #[test]
    fn an_empty_unequipped_slot_list_is_left_out_like_retail() {
        let lj = serde_json::to_string(&LoadoutUpdate::default()).unwrap();
        assert_eq!(lj, r#"{"equippedItems":{}}"#);
    }

    /// A `Loadout` with NO equipped consumables must serialize WITHOUT the
    /// `equippedConsumables` key — wire-identical to every pre-existing stored
    /// character (and the arena op54 profile's `equippedItems` serialization), so the
    /// new field can't break stored data or the client's deserializer. When present,
    /// the key is camelCase.
    #[test]
    fn loadout_omits_empty_equipped_consumables() {
        let empty = Loadout::default();
        let j = serde_json::to_string(&empty).unwrap();
        assert!(
            !j.contains("equippedConsumables"),
            "empty consumables must be omitted: {j}"
        );

        let mut with = Loadout::default();
        with.equipped_consumables.push(uuid::Uuid::nil());
        let jw = serde_json::to_string(&with).unwrap();
        assert!(
            jw.contains("equippedConsumables"),
            "non-empty consumables serialized: {jw}"
        );
        assert!(
            !jw.contains("equipped_consumables"),
            "must be camelCase: {jw}"
        );

        // Round-trips: a stored character JSON WITHOUT the field still deserializes
        // (the `#[serde(default)]`), so no migration is needed for existing rows.
        let legacy: Loadout = serde_json::from_str(r#"{"equippedItems":{}}"#).unwrap();
        assert!(legacy.equipped_consumables.is_empty());
    }

    /// The loadout DIFF echoes `equippedConsumables` only when it changed this request
    /// (so a gear-only equip's diff stays wire-identical to before), and drops it when
    /// unchanged.
    #[test]
    fn loadout_update_echoes_consumables_only_when_changed() {
        let mut lo = Loadout::default();
        lo.equipped_consumables.push(uuid::Uuid::nil());

        // Unchanged consumables → diff omits the key.
        let unchanged = lo.generate_client_update(&LoadoutChangeTracker::default());
        let j = serde_json::to_string(&unchanged).unwrap();
        assert!(
            !j.contains("equippedConsumables"),
            "unchanged diff omits consumables: {j}"
        );

        // Changed → diff carries the full current list.
        let tracker = LoadoutChangeTracker {
            consumables_changed: true,
            ..Default::default()
        };
        let changed = lo.generate_client_update(&tracker);
        assert_eq!(changed.equipped_consumables, Some(vec![uuid::Uuid::nil()]));
    }
}

/// `grade` and `arcaneTier` — the two item keys retail always sent and we stored
/// nowhere. 0 of 64 captured characters had either field anywhere in our data before
/// this, so the client was handed items stripped of the axis that decides what they are:
/// a grade-6 ring arrived indistinguishable from a grade-1 one.
///
/// Every fixture below is a VERBATIM item object from real pre-shutdown retail traffic
/// (`reference/capture-599.jsonl` in the capture repo), not a hand-written guess.
#[cfg(test)]
mod item_grade_arcane_tier_tests {
    use super::*;

    /// One real equipped item, copied byte-for-byte out of the captures: a graded ring
    /// that is ALSO enchanted, so it carries `grade`, `arcaneTier` and `ENCHANTING` at
    /// once — and carries neither `temperingLevel` nor `durability`.
    const RETAIL_GRADED_RING: &str = r#"{
        "id": "3ad24023-f66f-4ef4-8f96-63166533bce5",
        "slot": "58b6d121-2e23-4fa4-b892-c92ae2e2c4c5",
        "itemTemplateId": "9e0714d7-2a10-406d-a3eb-9b8ca95e14ad",
        "grade": 4,
        "properties": { "ENCHANTING": [ { "id": "2fc55741-1c89-46cd-85e2-a8a27f6cea38", "tier": 1 } ] },
        "arcaneTier": 2
    }"#;

    /// THE test that has to exist. It fails the moment either field stops being modelled
    /// on `Item`: serde has no `deny_unknown_fields` here (it cannot have — `Item` is
    /// `flatten`ed by `SingleEquippedItem`, `RewardItem` and the `items_serde` macro), so
    /// a dropped field is not a parse ERROR, it is a SILENT discard. Reading the value
    /// back out is the only thing that notices.
    #[test]
    fn retail_grade_and_arcane_tier_survive_the_flattened_round_trip() {
        let eq: SingleEquippedItem = serde_json::from_str(RETAIL_GRADED_RING).unwrap();
        assert_eq!(
            eq.item.grade,
            Some(4),
            "retail sent grade 4; we must keep it"
        );
        assert_eq!(
            eq.item.arcane_tier,
            Some(2),
            "retail sent arcaneTier 2; we must keep it"
        );

        // ...and hand them back on the wire under retail's exact camelCase keys.
        let j = serde_json::to_string(&eq).unwrap();
        assert!(
            j.contains(r#""grade":4"#),
            "grade must round-trip to the wire: {j}"
        );
        assert!(
            j.contains(r#""arcaneTier":2"#),
            "arcaneTier must round-trip: {j}"
        );
        assert!(
            !j.contains("arcane_tier"),
            "must be camelCase, not snake: {j}"
        );
    }

    /// The same round-trip through `Items`, which serializes a map as an ARRAY via
    /// `generate_map_to_vec_serialization!` — a different code path from the flatten
    /// above, and the one `/inventories/current` actually uses for the backpack.
    #[test]
    fn grade_and_arcane_tier_survive_the_map_to_vec_backpack_path() {
        let id = Uuid::from_u128(0x1234);
        let mut items = Items::default();
        items.0.insert(
            id,
            Item {
                item_template_id: Uuid::from_u128(9),
                grade: Some(6),
                tempering_level: 0,
                durability: 0.0,
                properties: ItemPropertiesAll::default(),
                arcane_tier: Some(1),
            },
        );
        let j = serde_json::to_string(&items).unwrap();
        assert!(
            j.contains(r#""grade":6"#),
            "backpack item lost its grade: {j}"
        );
        assert!(
            j.contains(r#""arcaneTier":1"#),
            "backpack item lost its arcaneTier: {j}"
        );

        let back: Items = serde_json::from_str(&j).unwrap();
        assert_eq!(back.0[&id].grade, Some(6));
        assert_eq!(back.0[&id].arcane_tier, Some(1));
    }

    /// Absent must stay ABSENT, never `"grade":0`. Retail omits the key — there is not a
    /// single explicit null or zero-valued grade in the captures — and this struct feeds
    /// the arena op54 round-start profile, so an always-emitted key would change the ENet
    /// wire for every weapon and every piece of armour in the game.
    ///
    /// This is the assertion that fails if someone "simplifies" the fields to plain
    /// `u64` + `#[serde(default)]`.
    #[test]
    fn ungraded_gear_stays_wire_identical_to_before() {
        let gear = Item {
            item_template_id: Uuid::from_u128(9),
            grade: None,
            tempering_level: 3,
            durability: 75.0,
            properties: ItemPropertiesAll::default(),
            arcane_tier: None,
        };
        let j = serde_json::to_string(&gear).unwrap();
        assert!(
            !j.contains("grade"),
            "absent grade must be omitted, not 0: {j}"
        );
        assert!(
            !j.contains("arcaneTier"),
            "absent arcaneTier must be omitted: {j}"
        );
        // The pre-existing keys are untouched.
        assert!(j.contains(r#""temperingLevel":3"#), "{j}");
        assert!(j.contains(r#""durability":75.0"#), "{j}");
    }

    /// Retail's item model has two mutually exclusive quality axes: `grade` (jewelry,
    /// which cannot be tempered or broken) and `temperingLevel` + `durability` (gear).
    /// Across the 131 instanced items in `capture-599.jsonl` they never co-occur once —
    /// 32 carry a grade and neither of the other two, 86 the reverse. `arcaneTier` is
    /// orthogonal and rides on both (11 with tempering, 8 without).
    ///
    /// Encoded here so the invariant is written down where the model lives: a future
    /// change that starts stamping a grade onto tempered gear is inventing a shape retail
    /// never sent.
    #[test]
    fn a_graded_retail_item_carries_no_tempering_or_durability() {
        let eq: SingleEquippedItem = serde_json::from_str(RETAIL_GRADED_RING).unwrap();
        assert_eq!(eq.item.grade, Some(4));
        // The capture omits both, so they land on their serde defaults.
        assert_eq!(
            eq.item.tempering_level, 0,
            "retail sent no temperingLevel for a graded item"
        );
        assert_eq!(
            eq.item.durability, 0.0,
            "retail sent no durability for a graded item"
        );
    }

    /// Stored Postgres rows written before this change have no `grade`/`arcaneTier` keys.
    /// They must still deserialize, or every existing character 500s on load — which is
    /// why both fields are `#[serde(default)]` and not merely `skip_serializing_if`.
    #[test]
    fn a_stored_item_predating_the_fields_still_deserializes() {
        let legacy: Item = serde_json::from_str(
            r#"{"itemTemplateId":"00000000-0000-0000-0000-000000000009","temperingLevel":2,"durability":50.0}"#,
        )
        .unwrap();
        assert_eq!(legacy.grade, None);
        assert_eq!(legacy.arcane_tier, None);
        assert_eq!(legacy.tempering_level, 2);
    }
}

#[cfg(test)]
mod item_wire_shape_tests {
    use super::*;

    fn graded() -> Item {
        Item {
            item_template_id: Uuid::from_u128(1),
            grade: Some(4),
            tempering_level: 7, // set, and must NOT reach the wire
            durability: 123.5,  // likewise
            properties: ItemPropertiesAll::default(),
            arcane_tier: Some(2),
        }
    }

    fn gear() -> Item {
        Item {
            item_template_id: Uuid::from_u128(2),
            grade: None,
            tempering_level: 10,
            durability: 675.0,
            properties: ItemPropertiesAll::default(),
            arcane_tier: None,
        }
    }

    /// THE BUG. Retail never sends both: 0 of 272,240 captured instanced items
    /// carry a grade alongside tempering/durability. Production had 2,568 that
    /// did, across 49 characters.
    #[test]
    fn a_graded_item_never_carries_tempering_or_durability() {
        let v = serde_json::to_value(graded()).unwrap();
        assert_eq!(v["grade"], 4);
        assert!(
            v.get("temperingLevel").is_none(),
            "graded item leaked temperingLevel: {v}"
        );
        assert!(
            v.get("durability").is_none(),
            "graded item leaked durability: {v}"
        );
    }

    /// The other half of the same rule, and the control: ordinary gear must
    /// still carry its wear, or this "fix" would simply delete the fields.
    #[test]
    fn ordinary_gear_still_carries_tempering_and_durability() {
        let v = serde_json::to_value(gear()).unwrap();
        assert_eq!(v["temperingLevel"], 10);
        assert_eq!(v["durability"], 675.0);
        assert!(
            v.get("grade").is_none(),
            "ungraded gear invented a grade: {v}"
        );
    }

    /// `arcaneTier` is omitted when absent and kept when present — it rides on
    /// both item kinds and is orthogonal to the split above.
    #[test]
    fn arcane_tier_is_omitted_only_when_absent() {
        assert_eq!(serde_json::to_value(graded()).unwrap()["arcaneTier"], 2);
        assert!(
            serde_json::to_value(gear())
                .unwrap()
                .get("arcaneTier")
                .is_none()
        );
    }

    /// A round trip must not lose anything the wire still carries. The dropped
    /// fields come back as their defaults, which is what `#[serde(default)]`
    /// has always done for an item retail sent without them.
    #[test]
    fn gear_round_trips_unchanged() {
        let before = gear();
        let after: Item = serde_json::from_value(serde_json::to_value(&before).unwrap()).unwrap();
        assert_eq!(before, after);
    }

    /// The instance id is injected by `Items`, and `flatten` needs this to
    /// serialize as a MAP — a `serialize_struct` impl would break the wrapper.
    #[test]
    fn items_still_serialize_as_a_list_with_the_instance_id() {
        let mut map = HashMap::new();
        let id = Uuid::from_u128(0xABC);
        map.insert(id, graded());
        let v = serde_json::to_value(Items(map)).unwrap();
        let arr = v.as_array().expect("Items serializes as a list");
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["id"], serde_json::json!(id));
        assert_eq!(arr[0]["grade"], 4);
        assert!(
            arr[0].get("durability").is_none(),
            "flattened graded item leaked durability"
        );
    }
}
