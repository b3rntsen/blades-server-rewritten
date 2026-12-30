//! Shared economy primitives — currencies, wallet debit/credit, reward grants and
//! inventory mutation — used by every town/RPG endpoint (shops, crafting, chests,
//! quests, events, challenges, abyss, gifts, the global store, town building).
//!
//! The three global currencies and the uniform `reward` shape are taken verbatim
//! from captured retail traffic (`api_captures`):
//!
//! ```jsonc
//! "reward": {
//!   "currencies":     { "<currencyId>": <n> },   // object, NOT the wallet array
//!   "stackableItems": { "<templateId>": <n> },
//!   "items":          [ { "id", "itemTemplateId", "temperingLevel", "durability", "properties" } ],
//!   "characterXp":    <n>,
//!   "townXp":         <n>
//! }
//! ```
//!
//! Wallets debit/credit for real and fail on insufficient funds; XP is added to the
//! character's running `experience` (the client levels up explicitly via `/levelup`,
//! so this never auto-levels). `townXp` is echoed in the reward but the town object
//! itself is opaque JSON mutated by the town handlers, not here.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

/// Gem pricing for skipping a running timer (`speedUp: true`) — shared by town
/// building construction and crafting, which retail priced from ONE asset.
pub mod skip_time;

/// Gem pricing for the MISSING part of a recipe's inputs (`gemsPayment: true`).
pub mod missing_resources;

/// How long timed actions (crafts, building) take relative to retail (#436).
pub mod timer_scale;

use crate::user_data::{
    CompleteCharacter, CompleteInventory, CompleteWallet, InventoryChangeTracker, Item, WalletEntry,
};

/// **Gold** — the primary soft currency (quest/loot rewards, town vendors, building
/// upgrades, crafting/repair costs).
pub const GOLD: Uuid = Uuid::from_u128(0xf8d27767_a85e_4fd6_a5bb_bf8a13d0daa2);
/// **Sigil** — the event currency (event-quest rewards; spent in the global event shop).
pub const SIGIL: Uuid = Uuid::from_u128(0xc64bcb53_41f4_41ba_892a_fe2cca423caa);
/// **Gems** — the green / premium currency (craft & chest speed-ups, gem-priced
/// offers, inventory-level upgrades). Earned in-game (gifts, some rewards); buying
/// gems with real money is out of scope (IAP is a priced placeholder only).
pub const GEMS: Uuid = Uuid::from_u128(0x470c8f58_a8dd_4c07_8c92_843b785e1139);

/// The three global currencies.
pub const ALL_CURRENCIES: [Uuid; 3] = [GOLD, SIGIL, GEMS];

/// Whether a template UUID is actually a currency (and so should credit the wallet
/// rather than the backpack — gifts/rewards encode currencies as `itemTemplateId`s).
pub fn is_currency(id: Uuid) -> bool {
    ALL_CURRENCIES.contains(&id)
}

/// Errors from spending/granting. Mapped to a `BladeApiError` envelope at the
/// handler boundary (the server crate owns the HTTP status / service-id mapping).
#[derive(Debug, Error, PartialEq, Eq)]
pub enum EconomyError {
    #[error("insufficient funds: need {needed} of currency {currency}, have {have}")]
    InsufficientFunds {
        currency: Uuid,
        needed: u64,
        have: u64,
    },
    /// The client's `expectedPrices` did not match what the server would charge —
    /// the catalog moved under the player (reject rather than silently overcharge).
    #[error("price mismatch between client expectation and server catalog")]
    PriceMismatch,
    /// A referenced instanced item (by id) is not in the backpack/loadout.
    #[error("item {0} not found in inventory")]
    ItemNotFound(Uuid),
    /// Not enough of a stackable material to consume.
    #[error("not enough of stackable {template}: need {needed}, have {have}")]
    InsufficientStackable {
        template: Uuid,
        needed: u64,
        have: u64,
    },
}

/// A single currency price — the captured `{currencyId, quantity}` shape used in
/// shop `expectedPrices`, `catalogoverrides` `prices`, and recipe costs.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Price {
    pub currency_id: Uuid,
    pub quantity: u64,
}

impl Price {
    pub fn new(currency_id: Uuid, quantity: u64) -> Self {
        Price {
            currency_id,
            quantity,
        }
    }
}

/// A chest included directly in a reward (tier + level; the server assigns a new id
/// when granting it into the treasury). Matches the `"chests":[{id,tier,level}]`
/// captured inside quest/dungeon completion rewards.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RewardChest {
    /// The chest id stored in the capture (ignored when granting — the treasury
    /// assigns a fresh numeric id to avoid collisions across players).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub tier: u64,
    pub level: u64,
}

impl CompleteWallet {
    /// Balance of a currency (0 if the player has never held it).
    pub fn balance(&self, currency: Uuid) -> u64 {
        self.0.get(&currency).map(|e| e.balance).unwrap_or(0)
    }

    /// Add `amount` of a currency, creating the entry if needed.
    pub fn credit(&mut self, currency: Uuid, amount: u64) {
        self.0
            .entry(currency)
            .or_insert(WalletEntry { balance: 0 })
            .balance += amount;
    }

    /// Subtract `amount` of a currency, erroring (without mutating) if the balance
    /// is too low.
    pub fn debit(&mut self, currency: Uuid, amount: u64) -> Result<(), EconomyError> {
        let have = self.balance(currency);
        if have < amount {
            return Err(EconomyError::InsufficientFunds {
                currency,
                needed: amount,
                have,
            });
        }
        self.0
            .entry(currency)
            .or_insert(WalletEntry { balance: 0 })
            .balance -= amount;
        Ok(())
    }

    /// Pay a set of prices atomically: verify every line is affordable first, then
    /// debit them all (so a partially-affordable multi-currency price never leaves
    /// the wallet half-charged).
    pub fn try_pay(&mut self, prices: &[Price]) -> Result<(), EconomyError> {
        for p in prices {
            let have = self.balance(p.currency_id);
            if have < p.quantity {
                return Err(EconomyError::InsufficientFunds {
                    currency: p.currency_id,
                    needed: p.quantity,
                    have,
                });
            }
        }
        for p in prices {
            self.debit(p.currency_id, p.quantity)
                .expect("affordability checked above");
        }
        Ok(())
    }
}

fn is_zero(v: &u64) -> bool {
    *v == 0
}

/// An instanced (non-stackable) item granted by a reward — `{id, itemTemplateId,
/// temperingLevel, durability, properties}`. The `id` is the new item instance id;
/// the rest flattens [`Item`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RewardItem {
    pub id: Uuid,
    #[serde(flatten)]
    pub item: Item,
}

/// Where a template belongs in an inventory: its own instance, a counted stack,
/// or the wallet.
///
/// MEASURED across 606 captured retail inventories, and the split is total — no
/// template ever appears on both sides:
///
/// | type | as instance | as stackable |
/// | --- | --- | --- |
/// | weapon (2) | 13,695 | 0 |
/// | armor (3) | 25,592 | 0 |
/// | shield (9) | 12,502 | 0 |
/// | ring (10) | 23,927 | 0 |
/// | jewelry (11) | 10,940 | 0 |
/// | consumable, material, decoration, emote, quest_item, special | 0 | 72,883 |
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemBucket {
    /// `backpack.items` — its own id, durability and properties.
    Instance,
    /// `backpack.stackableItems` — a template and a count.
    Stackable,
    /// The wallet.
    Currency,
}

/// The five types retail keeps as instances.
const INSTANCED_ITEM_TYPES: [u64; 5] = [2, 3, 9, 10, 11];

/// Ring (10) and jewelry (11) NEVER carry a durability value: absent on all
/// 34,867 captured instances, and absent from `item_durability.json`. They do
/// not wear out, so a missing durability entry for one is not a data gap and
/// must not be read as a reason to refuse the grant.
const ITEM_TYPES_WITHOUT_DURABILITY: [u64; 2] = [10, 11];

/// Which bucket this template belongs in, or `None` when the game data cannot
/// name the template at all.
///
/// `None` means refuse, never guess: putting gold in the backpack or a sword in
/// the wallet is worse than declining to grant.
pub fn bucket_for_template(
    template: Uuid,
    items: &std::collections::HashMap<Uuid, crate::game_data::GameDataItem>,
) -> Option<ItemBucket> {
    if is_currency(template) {
        return Some(ItemBucket::Currency);
    }
    let kind = items.get(&template)?.r#type;
    Some(if INSTANCED_ITEM_TYPES.contains(&kind) {
        ItemBucket::Instance
    } else {
        ItemBucket::Stackable
    })
}

/// Is this a template whose type is KNOWN to carry no durability?
///
/// True only for a template the game data names as a ring or a jewel. A template
/// the data cannot name is false — deliberately: the caller then falls through
/// to the durability table, which refuses when it has no entry. Answering "skips
/// durability" for an unknown id would hand out gear at zero durability instead,
/// which reads in game as broken and unrepairable.
pub fn template_skips_durability(
    template: Uuid,
    items: &std::collections::HashMap<Uuid, crate::game_data::GameDataItem>,
) -> bool {
    items
        .get(&template)
        .is_some_and(|i| ITEM_TYPES_WITHOUT_DURABILITY.contains(&i.r#type))
}

/// The uniform `reward` block returned by quest/event/challenge completion, chest
/// collection, shop/global-shop purchase, gift claim, salvage, etc. Empty
/// collections and zero XP are omitted so each endpoint's wire matches its captures.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RewardGrant {
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub currencies: HashMap<Uuid, u64>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub stackable_items: HashMap<Uuid, u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<RewardItem>,
    /// Treasury chests granted by this reward (quest/dungeon completions). Carried
    /// verbatim from capture-derived `quest_rewards.json`; the handler calls
    /// `grant_chest` for each entry and bumps `treasury_version`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chests: Vec<RewardChest>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub character_xp: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub town_xp: u64,
}

impl RewardGrant {
    pub fn is_empty(&self) -> bool {
        self.currencies.is_empty()
            && self.stackable_items.is_empty()
            && self.items.is_empty()
            && self.chests.is_empty()
            && self.character_xp == 0
            && self.town_xp == 0
    }

    /// Convenience: a reward of only currencies.
    pub fn currencies(currencies: HashMap<Uuid, u64>) -> Self {
        RewardGrant {
            currencies,
            ..Default::default()
        }
    }
}

/// Every item template a character holds for the artifact rule (#705): its backpack
/// and loadout, plus anything in a craft job. A tempered or enchanted item leaves
/// the backpack while it is in the smithy and comes back on collect; a fresh copy
/// granted in between would otherwise make the collect drop the player's own item.
pub fn held_item_templates(
    inventory: &CompleteInventory,
    state: &crate::server_state::ServerState,
) -> std::collections::HashSet<Uuid> {
    let mut held = inventory.item_templates();
    held.extend(state.crafting_item_templates());
    // Hidden gear is still the character's (td-board19): a hidden artifact
    // must not be granted a second time.
    held.extend(state.hidden_items.templates());
    held
}

/// Remove an artifact the character already holds from a gift's listing (#705), and
/// cut a second copy within the gift to one, so the GET view shows what a claim
/// would hand over. Returns the templates removed (once per removed copy).
pub fn strip_duplicate_artifacts_from_gift(
    def: &mut crate::static_data::GiftDef,
    held: &std::collections::HashSet<Uuid>,
) -> Vec<Uuid> {
    use crate::features::store_bundles::is_artifact;
    let mut seen = held.clone();
    let mut removed = Vec::new();
    def.items.retain_mut(|gi| {
        if !is_artifact(&gi.item_template_id) {
            return true;
        }
        let keep = u64::from(seen.insert(gi.item_template_id));
        for _ in keep..gi.quantity {
            removed.push(gi.item_template_id);
        }
        gi.quantity = gi.quantity.min(keep);
        gi.quantity > 0
    });
    removed
}

/// Remove from `reward` every artifact the character already holds (`held`: its
/// backpack and loadout templates, [`CompleteInventory::item_templates`]) and every
/// second copy the grant itself names, returning the templates removed (#705).
///
/// An artifact is unique (the APK's `Item.Tag.Artifact`, 24 templates). Retail never
/// let a character own two: its loot swaps a held artifact for a fallback piece
/// (`LootEnhancementData._artifactFallbackRarityLevel`) and its store refuses an
/// offer that would duplicate one (`IInAppPurchaseStoreItem.ContainsDuplicateArtifact`).
/// The chest and store-chest rolls already apply the fallback ([`crate::features::store_bundles`]);
/// this is the rule for every other grant. Call it before the reward is echoed to
/// the client so the response lists only what lands; [`apply_reward`] applies the
/// same rule regardless, as the last line of defence.
pub fn strip_duplicate_artifacts(
    reward: &mut RewardGrant,
    held: &std::collections::HashSet<Uuid>,
) -> Vec<Uuid> {
    use crate::features::store_bundles::is_artifact;
    let mut seen = held.clone();
    let mut removed = Vec::new();
    reward.items.retain(|ri| {
        let template = ri.item.item_template_id;
        if !is_artifact(&template) || seen.insert(template) {
            return true;
        }
        removed.push(template);
        false
    });
    removed
}

/// Apply a reward to a player: credit currencies, grant stackables and instanced
/// items into the backpack, and add character XP. Records every touched item in
/// `tracker` so the caller's `generate_client_update` emits the diff. Does **not**
/// bump `backpackVersion`/`treasuryVersion` — the handler bumps once per request
/// (matching the captured single-increment-per-mutation behaviour).
pub fn apply_reward(
    reward: &RewardGrant,
    wallet: &mut CompleteWallet,
    inventory: &mut CompleteInventory,
    character: &mut CompleteCharacter,
    tracker: &mut InventoryChangeTracker,
) {
    apply_reward_inner(reward, wallet, inventory, character, tracker, true);
}

/// [`apply_reward`] for the player's OWN items coming back (a collected temper or
/// enchant): the artifact rule does not apply, because the item was theirs before
/// it went into the smithy. Refusing it would delete it (#705 review).
pub fn apply_own_items_reward(
    reward: &RewardGrant,
    wallet: &mut CompleteWallet,
    inventory: &mut CompleteInventory,
    character: &mut CompleteCharacter,
    tracker: &mut InventoryChangeTracker,
) {
    apply_reward_inner(reward, wallet, inventory, character, tracker, false);
}

fn apply_reward_inner(
    reward: &RewardGrant,
    wallet: &mut CompleteWallet,
    inventory: &mut CompleteInventory,
    character: &mut CompleteCharacter,
    tracker: &mut InventoryChangeTracker,
    unique_artifacts: bool,
) {
    for (currency, amount) in &reward.currencies {
        wallet.credit(*currency, *amount);
    }
    for (template, count) in &reward.stackable_items {
        inventory.backpack.stackable_items.add(*template, *count);
        tracker.modified_backpack.stackable_items.insert(*template);
    }
    // An artifact is unique (#705): a copy of one the character already holds,
    // or a second copy in this same grant, is never added.
    let mut held_artifacts: std::collections::HashSet<Uuid> = inventory
        .item_templates()
        .into_iter()
        .filter(crate::features::store_bundles::is_artifact)
        .collect();
    for ri in &reward.items {
        let template = ri.item.item_template_id;
        if unique_artifacts
            && crate::features::store_bundles::is_artifact(&template)
            && !held_artifacts.insert(template)
        {
            continue;
        }
        inventory.backpack.items.0.insert(ri.id, ri.item.clone());
        tracker.modified_backpack.items.insert(ri.id);
    }
    character.experience += reward.character_xp;
}

/// Consume `count` of a stackable material from the backpack, erroring if there is
/// not enough. Marks the change in `tracker`.
pub fn consume_stackable(
    inventory: &mut CompleteInventory,
    template: Uuid,
    count: u64,
    tracker: &mut InventoryChangeTracker,
) -> Result<(), EconomyError> {
    match inventory.backpack.stackable_items.remove(template, count) {
        Ok(_) => {
            tracker.modified_backpack.stackable_items.insert(template);
            Ok(())
        }
        Err(have) => Err(EconomyError::InsufficientStackable {
            template,
            needed: count,
            have,
        }),
    }
}

/// Pay a recipe's inputs — `(templateId, quantity)` pairs where a currency template
/// comes out of the wallet and anything else is a stackable material out of the
/// backpack — ALL OR NOTHING.
///
/// Every line is checked before anything moves, so an unaffordable cost leaves the
/// wallet and the backpack exactly as they were: materials are verified first, then
/// [`CompleteWallet::try_pay`] (itself verify-then-debit) takes the currencies, and
/// only then are the materials consumed. A template listed twice is summed, so it
/// cannot pass the check once per line and be over-consumed. Touched stacks are
/// recorded in `tracker`; a stack consumed to zero shows up in the diff as removed.
/// Does not bump `backpackVersion` — the handler bumps once per request.
pub fn pay_inputs(
    inputs: &[(Uuid, u64)],
    wallet: &mut CompleteWallet,
    inventory: &mut CompleteInventory,
    tracker: &mut InventoryChangeTracker,
) -> Result<(), EconomyError> {
    let mut prices: Vec<Price> = Vec::new();
    let mut materials: Vec<(Uuid, u64)> = Vec::new();
    for &(template, quantity) in inputs {
        if quantity == 0 {
            continue;
        }
        if is_currency(template) {
            match prices.iter_mut().find(|p| p.currency_id == template) {
                Some(p) => p.quantity += quantity,
                None => prices.push(Price::new(template, quantity)),
            }
        } else {
            match materials.iter_mut().find(|m| m.0 == template) {
                Some(m) => m.1 += quantity,
                None => materials.push((template, quantity)),
            }
        }
    }
    for &(template, needed) in &materials {
        let have = inventory.backpack.stackable_items.count(template);
        if have < needed {
            return Err(EconomyError::InsufficientStackable {
                template,
                needed,
                have,
            });
        }
    }
    wallet.try_pay(&prices)?;
    for &(template, needed) in &materials {
        consume_stackable(inventory, template, needed, tracker)?;
    }
    Ok(())
}

/// Grant a chest of the given tier/level into the treasury, returning its new id and
/// marking it in `tracker` so the inventory diff carries it.
pub fn grant_chest(
    inventory: &mut CompleteInventory,
    tier: u64,
    level: u64,
    tracker: &mut InventoryChangeTracker,
) -> String {
    let id = inventory.add_treasury_chest(tier as i64, level);
    tracker.modified_treasury.added.push(id.clone());
    id
}

/// Remove a treasury chest by id (marking it removed in `tracker`), returning whether
/// it was present.
pub fn remove_chest(
    inventory: &mut CompleteInventory,
    chest_id: &str,
    tracker: &mut InventoryChangeTracker,
) -> bool {
    let removed = inventory.treasury.remove_chest(chest_id).is_some();
    if removed {
        tracker.modified_treasury.removed.push(chest_id.to_string());
    }
    removed
}

/// Remove a chest by id from the treasury OR the overflow treasury, recording it in
/// the matching diff (`treasury.removedChests` / `overflowTreasury.removedChests`).
/// Retail answered an overflow chest's `/collect` with exactly
/// `overflowTreasury: {removedChests: ["118"]}` (capture 37529, report #451).
pub fn remove_any_chest(
    inventory: &mut CompleteInventory,
    chest_id: &str,
    tracker: &mut InventoryChangeTracker,
) -> bool {
    if remove_chest(inventory, chest_id, tracker) {
        return true;
    }
    let removed = inventory.overflow_treasury.remove_chest(chest_id).is_some();
    if removed {
        tracker
            .modified_overflow_treasury
            .removed
            .push(chest_id.to_string());
    }
    removed
}

/// Remove an instanced item by id from the backpack (not the loadout), erroring if
/// absent. Marks it removed in `tracker`.
pub fn remove_backpack_item(
    inventory: &mut CompleteInventory,
    item_id: Uuid,
    tracker: &mut InventoryChangeTracker,
) -> Result<Item, EconomyError> {
    match inventory.backpack.items.0.remove(&item_id) {
        Some(item) => {
            tracker.modified_backpack.items.insert(item_id);
            Ok(item)
        }
        None => Err(EconomyError::ItemNotFound(item_id)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::user_data::{Backpack, ItemPropertiesAll, Loadout, Treasury};

    fn empty_inventory() -> CompleteInventory {
        CompleteInventory {
            backpack: Backpack::default(),
            loadout: Loadout::default(),
            treasury: Treasury::default(),
            overflow_treasury: Treasury::default(),
            backpack_version: 1,
            treasury_version: 0,
        }
    }

    fn item(template: Uuid) -> Item {
        Item {
            item_template_id: template,
            tempering_level: 0,
            durability: 75.0,
            grade: None,
            arcane_tier: None,
            properties: ItemPropertiesAll::default(),
        }
    }

    #[test]
    fn credit_and_debit_track_balance() {
        let mut w = CompleteWallet::default();
        assert_eq!(w.balance(GOLD), 0);
        w.credit(GOLD, 100);
        assert_eq!(w.balance(GOLD), 100);
        w.debit(GOLD, 30).unwrap();
        assert_eq!(w.balance(GOLD), 70);
    }

    #[test]
    fn debit_below_zero_errors_without_mutating() {
        let mut w = CompleteWallet::default();
        w.credit(GOLD, 10);
        let err = w.debit(GOLD, 50).unwrap_err();
        assert_eq!(
            err,
            EconomyError::InsufficientFunds {
                currency: GOLD,
                needed: 50,
                have: 10
            }
        );
        assert_eq!(w.balance(GOLD), 10, "balance unchanged on failed debit");
    }

    #[test]
    fn try_pay_is_atomic_across_currencies() {
        let mut w = CompleteWallet::default();
        w.credit(GOLD, 100);
        w.credit(GEMS, 1);
        // Affordable gold but unaffordable gems → nothing is charged.
        let err = w
            .try_pay(&[Price::new(GOLD, 50), Price::new(GEMS, 5)])
            .unwrap_err();
        assert!(matches!(err, EconomyError::InsufficientFunds { .. }));
        assert_eq!(w.balance(GOLD), 100);
        assert_eq!(w.balance(GEMS), 1);
        // Affordable → both charged.
        w.try_pay(&[Price::new(GOLD, 50), Price::new(GEMS, 1)])
            .unwrap();
        assert_eq!(w.balance(GOLD), 50);
        assert_eq!(w.balance(GEMS), 0);
    }

    #[test]
    fn stackables_add_and_remove_to_zero_clears_entry() {
        let mut inv = empty_inventory();
        inv.backpack.stackable_items.add(GOLD, 3); // any uuid works as a template key
        assert_eq!(inv.backpack.stackable_items.count(GOLD), 3);
        assert_eq!(inv.backpack.stackable_items.remove(GOLD, 1).unwrap(), 2);
        assert_eq!(inv.backpack.stackable_items.remove(GOLD, 2).unwrap(), 0);
        assert!(
            inv.backpack.stackable_items.is_empty(),
            "zeroed stack removed"
        );
        assert_eq!(inv.backpack.stackable_items.remove(GOLD, 1), Err(0));
    }

    #[test]
    fn apply_reward_credits_grants_and_adds_xp() {
        let mut w = CompleteWallet::default();
        let mut inv = empty_inventory();
        let mut ch = CompleteCharacter::default();
        ch.experience = 100;
        let mut tracker = InventoryChangeTracker::default();

        let material = Uuid::from_u128(0x1111_1111_1111_1111_1111_1111_1111_1111);
        let instanced = Uuid::from_u128(0x2222_2222_2222_2222_2222_2222_2222_2222);
        let template = Uuid::from_u128(0x3333_3333_3333_3333_3333_3333_3333_3333);
        let reward = RewardGrant {
            currencies: HashMap::from([(GOLD, 250), (SIGIL, 12)]),
            stackable_items: HashMap::from([(material, 5)]),
            items: vec![RewardItem {
                id: instanced,
                item: item(template),
            }],
            chests: vec![],
            character_xp: 700,
            town_xp: 10,
        };
        apply_reward(&reward, &mut w, &mut inv, &mut ch, &mut tracker);

        assert_eq!(w.balance(GOLD), 250);
        assert_eq!(w.balance(SIGIL), 12);
        assert_eq!(inv.backpack.stackable_items.count(material), 5);
        assert!(inv.backpack.items.0.contains_key(&instanced));
        assert_eq!(ch.experience, 800);
        assert!(
            tracker
                .modified_backpack
                .stackable_items
                .contains(&material)
        );
        assert!(tracker.modified_backpack.items.contains(&instanced));
    }

    /// #705 (Wuuthrad): an artifact is unique. Every grant funnels through
    /// `apply_reward`, so a second copy is refused there whatever path produced it
    /// (a gift naming an artifact the character holds, a merchant bundle, ...).
    const EBONY_MAIL: Uuid = Uuid::from_u128(0xdef810af_e9f5_4e23_9247_1edf391d82e1);

    #[test]
    fn apply_reward_never_grants_a_second_copy_of_an_artifact() {
        let mut w = CompleteWallet::default();
        let mut ch = CompleteCharacter::default();
        let held = Uuid::from_u128(0xA);
        let (dup, fresh) = (Uuid::from_u128(0xB), Uuid::from_u128(0xC));
        let mut inv = empty_inventory();
        inv.backpack.items.0.insert(held, item(EBONY_MAIL));
        let mut tracker = InventoryChangeTracker::default();
        let reward = RewardGrant {
            items: vec![RewardItem {
                id: dup,
                item: item(EBONY_MAIL),
            }],
            ..Default::default()
        };
        apply_reward(&reward, &mut w, &mut inv, &mut ch, &mut tracker);
        assert!(
            !inv.backpack.items.0.contains_key(&dup),
            "a held artifact is not granted again"
        );
        assert!(!tracker.modified_backpack.items.contains(&dup));

        // Worn counts as held, and two copies in one grant land once.
        let mut inv = empty_inventory();
        inv.loadout.equipped_items.0.insert(
            Uuid::from_u128(0x5107),
            crate::user_data::SingleEquippedItem {
                id: held,
                slot: Uuid::from_u128(0x5107),
                item: item(EBONY_MAIL),
            },
        );
        apply_reward(&reward, &mut w, &mut inv, &mut ch, &mut tracker);
        assert!(
            inv.backpack.items.0.is_empty(),
            "a worn artifact is not granted again"
        );

        let mut inv = empty_inventory();
        let twice = RewardGrant {
            items: vec![
                RewardItem {
                    id: dup,
                    item: item(EBONY_MAIL),
                },
                RewardItem {
                    id: fresh,
                    item: item(EBONY_MAIL),
                },
            ],
            ..Default::default()
        };
        apply_reward(&twice, &mut w, &mut inv, &mut ch, &mut tracker);
        assert_eq!(
            inv.backpack.items.0.len(),
            1,
            "one copy from a grant naming two"
        );
    }

    /// #705 review, scenario A: a character already holding two copies (prod has
    /// five) tempers one; collecting must hand it back, not drop it.
    #[test]
    fn own_items_reward_returns_a_tempered_artifact_even_when_a_copy_is_held() {
        let mut w = CompleteWallet::default();
        let mut ch = CompleteCharacter::default();
        let (other_copy, tempered) = (Uuid::from_u128(0xA), Uuid::from_u128(0xB));
        let mut inv = empty_inventory();
        inv.backpack.items.0.insert(other_copy, item(EBONY_MAIL));
        let mut tracker = InventoryChangeTracker::default();
        let back = RewardGrant {
            items: vec![RewardItem {
                id: tempered,
                item: item(EBONY_MAIL),
            }],
            ..Default::default()
        };
        apply_own_items_reward(&back, &mut w, &mut inv, &mut ch, &mut tracker);
        assert!(
            inv.backpack.items.0.contains_key(&tempered),
            "the player's own artifact comes back from the smithy"
        );
        assert!(tracker.modified_backpack.items.contains(&tempered));
    }

    #[test]
    fn held_item_templates_counts_an_item_in_the_smithy() {
        let inv = empty_inventory();
        let mut state = crate::server_state::ServerState::default();
        state.craft_jobs.push(crate::server_state::CraftJob {
            id: Uuid::from_u128(1),
            recipe_id: Uuid::from_u128(2),
            building_id: Uuid::from_u128(3),
            crafting_type_id: Uuid::from_u128(4),
            completed_at_ms: 0,
            results: serde_json::json!({"items": [{
                "id": Uuid::from_u128(5).to_string(),
                "itemTemplateId": EBONY_MAIL.to_string(),
                "temperingLevel": 3,
            }]}),
            batch_size: None,
        });
        let held = held_item_templates(&inv, &state);
        assert!(held.contains(&EBONY_MAIL));
        // ...so a gift naming it is stripped while the temper runs (scenario B).
        let mut reward = RewardGrant {
            items: vec![RewardItem {
                id: Uuid::from_u128(9),
                item: item(EBONY_MAIL),
            }],
            ..Default::default()
        };
        assert_eq!(strip_duplicate_artifacts(&mut reward, &held), vec![EBONY_MAIL]);
    }

    #[test]
    fn gift_listing_drops_a_held_artifact_and_cuts_a_pair_to_one() {
        use crate::static_data::{GiftDef, GiftItem};
        let gi = |t: Uuid, q: u64| GiftItem {
            item_template_id: t,
            quantity: q,
            arcane_tier: None,
            enchanting: vec![],
            jewel_grade: None,
        };
        let gems = Uuid::from_u128(0x6e);
        let def = GiftDef {
            global_gift_id: Uuid::from_u128(1),
            items: vec![gi(gems, 500), gi(EBONY_MAIL, 2)],
            chests: vec![],
            start_time: 0,
            end_time: i64::MAX,
            claim_count_limit: 1,
            description: None,
        };
        let mut fresh = def.clone();
        assert_eq!(
            strip_duplicate_artifacts_from_gift(&mut fresh, &Default::default()),
            vec![EBONY_MAIL]
        );
        assert_eq!(fresh.items[1].quantity, 1, "a pair is cut to one");

        let mut held = def.clone();
        let removed = strip_duplicate_artifacts_from_gift(
            &mut held,
            &std::collections::HashSet::from([EBONY_MAIL]),
        );
        assert_eq!(removed, vec![EBONY_MAIL, EBONY_MAIL]);
        assert_eq!(held.items.len(), 1, "only the gems are listed");
        assert_eq!(held.items[0].item_template_id, gems);
    }

    #[test]
    fn strip_duplicate_artifacts_keeps_ordinary_gear() {
        let ordinary = Uuid::from_u128(0x3333);
        let mut reward = RewardGrant {
            items: vec![
                RewardItem {
                    id: Uuid::from_u128(1),
                    item: item(ordinary),
                },
                RewardItem {
                    id: Uuid::from_u128(2),
                    item: item(ordinary),
                },
                RewardItem {
                    id: Uuid::from_u128(3),
                    item: item(EBONY_MAIL),
                },
                RewardItem {
                    id: Uuid::from_u128(4),
                    item: item(EBONY_MAIL),
                },
            ],
            ..Default::default()
        };
        let removed = strip_duplicate_artifacts(&mut reward, &std::collections::HashSet::new());
        assert_eq!(removed, vec![EBONY_MAIL]);
        assert_eq!(
            reward.items.len(),
            3,
            "two ordinary pieces and one Ebony Mail"
        );

        let mut reward = RewardGrant {
            items: vec![RewardItem {
                id: Uuid::from_u128(3),
                item: item(EBONY_MAIL),
            }],
            ..Default::default()
        };
        let held = std::collections::HashSet::from([EBONY_MAIL]);
        assert_eq!(
            strip_duplicate_artifacts(&mut reward, &held),
            vec![EBONY_MAIL]
        );
        assert!(reward.items.is_empty());
    }

    #[test]
    fn reward_grant_omits_empty_fields_on_the_wire() {
        let reward = RewardGrant {
            currencies: HashMap::from([(GOLD, 59)]),
            ..Default::default()
        };
        let json = serde_json::to_value(&reward).unwrap();
        assert!(json.get("currencies").is_some());
        assert!(json.get("stackableItems").is_none(), "empty omitted");
        assert!(json.get("items").is_none(), "empty omitted");
        assert!(json.get("characterXp").is_none(), "zero omitted");
    }

    #[test]
    fn reward_grant_deserializes_from_captured_quest_complete() {
        // Verbatim shape from a captured /quests/{id}/complete reward.
        let body = serde_json::json!({
            "currencies": {
                "c64bcb53-41f4-41ba-892a-fe2cca423caa": 12,
                "f8d27767-a85e-4fd6-a5bb-bf8a13d0daa2": 14000
            },
            "characterXp": 700,
            "townXp": 0
        });
        let reward: RewardGrant = serde_json::from_value(body).unwrap();
        assert_eq!(reward.currencies.get(&SIGIL), Some(&12));
        assert_eq!(reward.currencies.get(&GOLD), Some(&14000));
        assert_eq!(reward.character_xp, 700);
    }

    /// A template listed twice is summed before the check: 5 in the stack cannot pay
    /// `3 + 3`, and nothing (gold included) moves. Control: `3 + 2` pays, draining it.
    #[test]
    fn pay_inputs_sums_repeated_lines_and_is_all_or_nothing() {
        let mat = Uuid::from_u128(0x3A7);
        let setup = || {
            let mut inv = empty_inventory();
            inv.backpack.stackable_items.add(mat, 5);
            let mut w = CompleteWallet::default();
            w.credit(GOLD, 100);
            (inv, w)
        };

        let (mut inv, mut w) = setup();
        let mut tracker = InventoryChangeTracker::default();
        let err = pay_inputs(
            &[(GOLD, 10), (mat, 3), (mat, 3)],
            &mut w,
            &mut inv,
            &mut tracker,
        );
        assert_eq!(
            err,
            Err(EconomyError::InsufficientStackable {
                template: mat,
                needed: 6,
                have: 5
            })
        );
        assert_eq!(
            (w.balance(GOLD), inv.backpack.stackable_items.count(mat)),
            (100, 5)
        );
        assert!(tracker.modified_backpack.stackable_items.is_empty());

        let (mut inv, mut w) = setup();
        let mut tracker = InventoryChangeTracker::default();
        pay_inputs(
            &[(GOLD, 10), (mat, 3), (mat, 2)],
            &mut w,
            &mut inv,
            &mut tracker,
        )
        .unwrap();
        assert_eq!(
            (w.balance(GOLD), inv.backpack.stackable_items.count(mat)),
            (90, 0)
        );
        assert!(tracker.modified_backpack.stackable_items.contains(&mat));
    }
}
