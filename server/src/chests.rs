//! Chests — `POST /chests/{id}/collect`.
//!
//! Open a treasury chest for loot. We draw a representative loot bundle from a
//! capture-derived pool (stable per granted chest — per-tier loot tables aren't
//! captured), re-mint the instanced item ids (capture ids would collide across
//! players), grant it, and remove the chest. See [`blades_lib::features::chests`].

use std::sync::Arc;

use actix_web::{
    http::StatusCode,
    post,
    web::{self, Json, Query},
};
use blades_lib::economy::{RewardGrant, apply_reward, remove_any_chest};
use blades_lib::features::chests;
use blades_lib::user_data::{CompleteInventoryUpdate, CompleteWallet, InventoryChangeTracker};
use diesel::{ExpressionMethods, QueryDsl, SelectableHelper};
use diesel_async::{AsyncConnection, RunQueryDsl, scoped_futures::ScopedFutureExt};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    BladeApiError, ServerGlobal, models::CharacterDbEntryEconomy, session::SessionLookedUpMaybe,
};

const CHEST_SERVICE_ID: u64 = 9007;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CollectResponse {
    reward: RewardGrant,
    wallet: CompleteWallet,
    inventory: CompleteInventoryUpdate,
}

#[post(
    "/blades.bgs.services/api/game/v1/public/characters/{character_id}/chests/{chest_id}/collect"
)]
pub async fn collect_chest(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<(Uuid, String)>,
) -> Result<Json<CollectResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let user_id = session.session.user_id;
    let (character_id, chest_id) = path.into_inner();
    let globals = app_state.get_ref().clone();
    // "Auto-sell gear from chests" (#882), read outside the transaction below.
    let autosell = crate::chest_autosell::enabled_for(&app_state.db_pool, user_id).await;
    let mut conn = app_state.db_pool.get().await.unwrap();

    conn.transaction(move |mut conn| {
        async move {
            let mut entry = {
                use crate::schema::characters;
                characters::table
                    .filter(characters::id.eq(character_id))
                    .filter(characters::user_id.eq(user_id))
                    .select(CharacterDbEntryEconomy::as_select())
                    .for_no_key_update()
                    .load(&mut conn)
                    .await?
                    .into_iter()
                    .next()
                    .ok_or_else(|| BladeApiError::new(StatusCode::NOT_FOUND, 20000, 2))?
            };

            // The chest must exist in the treasury or, for a chest found while the
            // treasury was full, in the overflow treasury — the client opens that
            // one at once with `fastTrack=True` (capture 37529, report #451). Copy
            // its small identity tuple before mutating inventory below.
            let inventory_ref = &entry.inventory.0;
            let (chest_tier, chest_level) = inventory_ref
                .treasury
                .get_chest(&chest_id)
                .or_else(|| inventory_ref.overflow_treasury.get_chest(&chest_id))
                .map(|chest| (chest.tier, chest.level))
                .ok_or_else(|| BladeApiError::new(StatusCode::NOT_FOUND, CHEST_SERVICE_ID, 1))?;

            let roll_alt = crate::alt_roll::for_character(&mut conn, character_id).await;
            let mut reward = roll_treasury_chest(
                &globals,
                TreasuryRoll {
                    character_id,
                    chest_id: &chest_id,
                    tier: chest_tier,
                    level: chest_level,
                    roll_alt,
                },
                &entry.inventory.0,
                &entry.server_state.0,
                i64::from(entry.character.0.level),
            );
            let seller = crate::chest_autosell::seller(&globals, autosell);
            let inventory = settle_opened_chest(
                &mut reward,
                seller.as_ref(),
                &format!("chest {chest_id} of {character_id}"),
                &mut entry.wallet.0,
                &mut entry.inventory.0,
                &mut entry.character.0,
                &chest_id,
            );
            let wallet = entry.wallet.0.clone();

            {
                use crate::schema::characters;
                diesel::update(characters::table)
                    .filter(characters::id.eq(entry.id))
                    .set(entry)
                    .execute(&mut conn)
                    .await?;
            }

            Ok::<_, BladeApiError>(Json(CollectResponse {
                reward,
                wallet,
                inventory,
            }))
        }
        .scope_boxed()
    })
    .await
}

/// Which treasury chest is being opened, and for whom.
pub(crate) struct TreasuryRoll<'a> {
    pub character_id: Uuid,
    pub chest_id: &'a str,
    pub tier: i64,
    pub level: u64,
    /// [`crate::alt_roll`]'s alt for this character, read after the row lock.
    pub roll_alt: Option<Uuid>,
}

/// Roll one treasury chest's loot for an opener at `opener_level`, exactly as
/// `POST /chests/{id}/collect` does — the route and the supporter chest agent
/// (board 45) share it, so an agent never rolls differently from the game.
/// Item ids are still the table's; [`settle_opened_chest`] re-mints them.
pub(crate) fn roll_treasury_chest(
    globals: &ServerGlobal,
    chest: TreasuryRoll<'_>,
    inventory: &blades_lib::user_data::CompleteInventory,
    server_state: &blades_lib::server_state::ServerState,
    opener_level: i64,
) -> RewardGrant {
    let TreasuryRoll {
        character_id,
        chest_id,
        tier: chest_tier,
        level: chest_level,
        roll_alt,
    } = chest;
    // Representative loot for this chest; re-mint instanced item ids.
    // Numeric chest ids are deliberately compact and get reused after the
    // only chest is opened. Keying solely on `chest_id` therefore made every
    // such dungeon chest yield exactly the same bundle (#120). Treasury
    // version is persistent and advances when chests are granted/opened;
    // character/tier/level keep equal generations from collapsing together.
    // A later alt shares the live row's id, so it is folded in as well
    // (#387); the original's key is unchanged.
    let loot_key = crate::alt_roll::fold_key(
        format!(
            "{character_id}:{chest_id}:{chest_tier}:{chest_level}:{}",
            inventory.treasury_version
        ),
        roll_alt,
    );
    // An artifact the character already holds is never handed out again;
    // retail re-rolled it as a Legendary piece instead (#310).
    // No tier 1-3 gear above the opener's level, whatever level the chest
    // was minted at (#675).
    let mut reward = chests::roll_loot_for_opener(
        &globals.static_data.chest_loots,
        chest_tier,
        chest_level,
        &loot_key,
        &blades_lib::economy::held_item_templates(inventory, server_state),
        opener_level,
    )
    .unwrap_or_default();
    // The three best soul gems for a level 45-48 opener, whatever level the
    // chest was minted at (owner-approved deviation from retail, #388).
    blades_lib::features::beginner_economy::top_soul_gems(
        &mut reward.stackable_items,
        opener_level,
        blades_lib::features::beginner_economy::key_seed(&loot_key),
    );
    // A Silver, Gold, Elder or Legendary chest's soul gems for a level
    // 45-100 opener (owner-approved deviation from retail, #421, #429).
    blades_lib::features::chest_soul_gems::pay_chest_soul_gems(
        &mut reward.stackable_items,
        chest_tier.max(0) as u64,
        opener_level,
        blades_lib::features::beginner_economy::key_seed(&loot_key),
    );
    // Levels 45-100: tempering 1-3, effect ingredients 30 (two in a Wooden
    // chest), dragon 1-7 (HauDrauf, #438).
    blades_lib::features::high_level_materials::pay_chest(
        &mut reward.stackable_items,
        chest_tier.max(0) as u64,
        opener_level,
        blades_lib::features::beginner_economy::key_seed(&loot_key) ^ 0x0438,
    );
    reward
}

/// Grant an opened chest's rolled `reward` and remove the chest; returns the
/// inventory diff for the response.
///
/// With the player's "Auto-sell gear from chests" switch on (`seller`, #882) the
/// chest's gear is sold for gold FIRST, so the `reward` the client is sent is
/// exactly what was applied: the reward screen lists the gold, never an item that
/// is not in the backpack. Nothing already in the inventory is touched.
pub(crate) fn settle_opened_chest(
    reward: &mut RewardGrant,
    seller: Option<&blades_lib::features::chest_autosell::ChestAutosell<'_>>,
    what: &str,
    wallet: &mut CompleteWallet,
    inventory: &mut blades_lib::user_data::CompleteInventory,
    character: &mut blades_lib::user_data::CompleteCharacter,
    chest_id: &str,
) -> CompleteInventoryUpdate {
    for item in &mut reward.items {
        item.id = Uuid::new_v4();
    }
    crate::chest_autosell::apply(seller, reward, what);

    let mut tracker = InventoryChangeTracker::default();
    apply_reward(reward, wallet, inventory, character, &mut tracker);
    if !reward.stackable_items.is_empty() || !reward.items.is_empty() {
        inventory.backpack_version += 1;
    }
    remove_any_chest(inventory, chest_id, &mut tracker);
    inventory.treasury_version += 1;
    inventory.generate_client_update(&tracker)
}

#[derive(Deserialize)]
struct ResolveQuery {
    #[serde(default)]
    action: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ResolveResponse {
    inventory: CompleteInventoryUpdate,
}

/// What `/treasuries/current/resolve` does to the overflow treasury.
#[derive(Debug, PartialEq, Eq)]
enum ResolveAction {
    /// Keep the overflow chests: move them into the treasury.
    Accept,
    /// Throw the overflow chests away.
    Discard,
}

impl ResolveAction {
    fn parse(raw: &str) -> Option<Self> {
        match raw.to_ascii_uppercase().as_str() {
            "ACCEPT" => Some(Self::Accept),
            "DISCARD" => Some(Self::Discard),
            _ => None,
        }
    }
}

/// Settle every overflow chest the way `action` says, recording the diff.
fn resolve_overflow(
    inventory: &mut blades_lib::user_data::CompleteInventory,
    action: &ResolveAction,
    tracker: &mut InventoryChangeTracker,
) {
    for chest in inventory.overflow_treasury.take_all() {
        tracker
            .modified_overflow_treasury
            .removed
            .push(chest.id.clone());
        if *action == ResolveAction::Accept {
            tracker.modified_treasury.added.push(chest.id.clone());
            inventory.treasury.push_chest(chest);
        }
    }
}

/// The resolve action, wherever the client put it.
///
/// `ResolveOverflowChestRequest` declares `action` as a request PARAMETER
/// (`ACTION_PARAMETER_NAME = "action"`, dump.cs:462835), and BGS request parameters
/// on a POST travel in the JSON body like every other `PARAMETER_*` (e.g.
/// `UpdateAbilitiesRequest`). Prod 11-21 (tracker #583): the client POSTed
/// `/treasuries/current/resolve` with NO query string, so a query-only read saw an
/// empty action, answered 400, and the app rebooted at every start while its
/// overflow chest stayed put — the player could not get into the game. Read the
/// body first, then fall back to the query.
fn resolve_action_from(query_action: &str, body: &[u8]) -> Option<ResolveAction> {
    if let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) {
        if let Some(a) = v.get("action").and_then(|a| a.as_str()) {
            if let Some(parsed) = ResolveAction::parse(a) {
                return Some(parsed);
            }
        }
    }
    if let Ok(text) = std::str::from_utf8(body) {
        for pair in text.split('&') {
            if let Some(("action", a)) = pair.split_once('=') {
                if let Some(parsed) = ResolveAction::parse(a.trim()) {
                    return Some(parsed);
                }
            }
        }
    }
    ResolveAction::parse(query_action)
}

/// `POST /characters/{id}/treasuries/current/resolve?action=ACCEPT|DISCARD`.
///
/// The client's main menu calls this (`ResolveOverflowChestRequest`) when it finds a
/// chest still sitting in `overflowTreasury` — one found with the treasury full and
/// never opened, e.g. because the app was closed first. The route did not exist, so
/// such a chest could never be cleared (report #451).
///
/// Not in the capture corpus: the ACCEPT/DISCARD names come from the client
/// (`ResolveOverflowChestRequest` in `dump.cs`). ACCEPT keeps the chest by moving
/// it into the treasury (the client also calls this after a treasury expansion,
/// `ResolveOverflowFromTreasuryExpansion`); DISCARD drops it. The response type is
/// the bare `Response`, so only the inventory diff is returned.
#[post(
    "/blades.bgs.services/api/game/v1/public/characters/{character_id}/treasuries/current/resolve"
)]
pub async fn resolve_overflow_chest(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
    query: Query<ResolveQuery>,
    body: web::Bytes,
) -> Result<Json<ResolveResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let user_id = session.session.user_id;
    let character_id = path.into_inner();
    let action = resolve_action_from(&query.action, &body)
        .ok_or_else(|| BladeApiError::new(StatusCode::BAD_REQUEST, CHEST_SERVICE_ID, 2))?;
    let mut conn = app_state.db_pool.get().await.unwrap();

    conn.transaction(move |mut conn| {
        async move {
            let mut entry = {
                use crate::schema::characters;
                characters::table
                    .filter(characters::id.eq(character_id))
                    .filter(characters::user_id.eq(user_id))
                    .select(CharacterDbEntryEconomy::as_select())
                    .for_no_key_update()
                    .load(&mut conn)
                    .await?
                    .into_iter()
                    .next()
                    .ok_or_else(|| BladeApiError::new(StatusCode::NOT_FOUND, 20000, 2))?
            };

            let mut tracker = InventoryChangeTracker::default();
            resolve_overflow(&mut entry.inventory.0, &action, &mut tracker);
            if !tracker.modified_overflow_treasury.removed.is_empty() {
                entry.inventory.0.treasury_version += 1;
            }
            let inventory = entry.inventory.0.generate_client_update(&tracker);

            {
                use crate::schema::characters;
                diesel::update(characters::table)
                    .filter(characters::id.eq(entry.id))
                    .set(entry)
                    .execute(&mut conn)
                    .await?;
            }
            Ok::<_, BladeApiError>(Json(ResolveResponse { inventory }))
        }
        .scope_boxed()
    })
    .await
}

#[cfg(test)]
mod overflow_tests {
    use super::*;
    use blades_lib::economy::remove_any_chest;
    use blades_lib::user_data::{CompleteInventory, TREASURY_CAPACITY};

    fn inventory_with_chests(n: usize) -> CompleteInventory {
        let mut inv = CompleteInventory {
            backpack: Default::default(),
            loadout: Default::default(),
            treasury: Default::default(),
            overflow_treasury: Default::default(),
            backpack_version: 1,
            treasury_version: 1,
        };
        for _ in 0..n {
            inv.add_treasury_chest(2, 40);
        }
        inv
    }

    /// Retail capture 37528: treasury at 100, a dungeon chest → overflowTreasury.
    #[test]
    fn a_chest_found_with_a_full_treasury_goes_to_overflow() {
        let mut inv = inventory_with_chests(TREASURY_CAPACITY);
        let mut tracker = InventoryChangeTracker::default();
        let id = inv.add_found_chest(3, 33, &mut tracker);

        assert_eq!(inv.treasury.chests().len(), TREASURY_CAPACITY);
        assert_eq!(inv.overflow_treasury.chests().len(), 1);
        let wire = serde_json::to_value(inv.generate_client_update(&tracker)).unwrap();
        assert_eq!(wire["overflowTreasury"]["chests"][0]["id"], id);
        assert_eq!(wire["treasury"]["chests"], serde_json::json!([]));
        assert_eq!(id, (TREASURY_CAPACITY + 1).to_string(), "one id sequence");
    }

    #[test]
    fn a_chest_found_below_capacity_still_goes_to_the_treasury() {
        let mut inv = inventory_with_chests(TREASURY_CAPACITY - 1);
        let mut tracker = InventoryChangeTracker::default();
        inv.add_found_chest(2, 33, &mut tracker);
        assert_eq!(inv.treasury.chests().len(), TREASURY_CAPACITY);
        assert!(inv.overflow_treasury.chests().is_empty());
    }

    /// Retail capture 37529: collecting the overflow chest answers
    /// `overflowTreasury: {removedChests: ["118"]}`.
    #[test]
    fn collecting_an_overflow_chest_removes_it_from_overflow() {
        let mut inv = inventory_with_chests(TREASURY_CAPACITY);
        let mut t = InventoryChangeTracker::default();
        let id = inv.add_found_chest(3, 33, &mut t);

        let mut tracker = InventoryChangeTracker::default();
        assert!(remove_any_chest(&mut inv, &id, &mut tracker));
        assert!(inv.overflow_treasury.chests().is_empty());
        let wire = serde_json::to_value(inv.generate_client_update(&tracker)).unwrap();
        assert_eq!(
            wire["overflowTreasury"]["removedChests"],
            serde_json::json!([id])
        );
        assert!(wire["treasury"].get("removedChests").is_none());
    }

    /// Tracker #583: the client sends `action` in the JSON body with no query
    /// string; a query-only read answered 400 and the app rebooted forever.
    #[test]
    fn report_583_the_action_is_read_from_the_body() {
        assert_eq!(
            resolve_action_from("", br#"{"action":"ACCEPT"}"#),
            Some(ResolveAction::Accept)
        );
        assert_eq!(
            resolve_action_from("", br#"{"action":"DISCARD"}"#),
            Some(ResolveAction::Discard)
        );
        assert_eq!(
            resolve_action_from("", b"action=ACCEPT"),
            Some(ResolveAction::Accept)
        );
        // The query still works, and nothing at all is still refused.
        assert_eq!(
            resolve_action_from("DISCARD", b""),
            Some(ResolveAction::Discard)
        );
        assert_eq!(resolve_action_from("", b""), None);
        assert_eq!(resolve_action_from("", b"{}"), None);
    }

    #[test]
    fn resolve_accept_moves_and_discard_drops() {
        for (action, kept) in [(ResolveAction::Accept, 1), (ResolveAction::Discard, 0)] {
            let mut inv = inventory_with_chests(TREASURY_CAPACITY);
            let mut t = InventoryChangeTracker::default();
            inv.add_found_chest(3, 33, &mut t);
            let mut tracker = InventoryChangeTracker::default();
            resolve_overflow(&mut inv, &action, &mut tracker);
            assert!(inv.overflow_treasury.chests().is_empty());
            assert_eq!(inv.treasury.chests().len(), TREASURY_CAPACITY + kept);
        }
        assert_eq!(ResolveAction::parse("ACCEPT"), Some(ResolveAction::Accept));
        assert_eq!(
            ResolveAction::parse("DISCARD"),
            Some(ResolveAction::Discard)
        );
        assert_eq!(ResolveAction::parse("x"), None);
    }
}

/// Tracker #882 (HauDrauf, 2026-12-17): "Auto-sell gear from chests".
#[cfg(test)]
mod autosell_tests {
    use super::*;
    use blades_lib::economy::{GOLD, RewardItem};
    use blades_lib::features::chest_autosell::ChestAutosell;
    use blades_lib::features::merchant::SellPrices;
    use blades_lib::game_data::GameDataItem;
    use blades_lib::user_data::{
        CompleteCharacter, CompleteInventory, Item, ItemPropertiesAll, WalletEntry,
    };
    use serde_json::json;
    use std::collections::HashMap;

    const SWORD: Uuid = Uuid::from_u128(0x2_0001);
    const NECKLACE: Uuid = Uuid::from_u128(0xB_0001);
    const OWNED_AXE: Uuid = Uuid::from_u128(0x2_0003);
    const IRON: Uuid = Uuid::from_u128(0x5_0001);
    const GEMS: Uuid = Uuid::from_u128(0x470c8f58_a8dd_4c07_8c92_843b785e1139);

    fn item(template: Uuid) -> Item {
        Item {
            item_template_id: template,
            grade: None,
            tempering_level: 0,
            durability: 100.0,
            properties: ItemPropertiesAll::default(),
            arcane_tier: None,
        }
    }

    fn tables() -> (SellPrices, HashMap<Uuid, GameDataItem>) {
        let prices = SellPrices::from_json(
            &json!({
                SWORD.to_string(): { "sellValue": 635 },
                NECKLACE.to_string(): { "sellValue": 900 },
                OWNED_AXE.to_string(): { "sellValue": 400 },
                IRON.to_string(): { "sellValue": 3 },
            }),
            &json!({}),
        );
        let items = [(SWORD, 2), (NECKLACE, 11), (OWNED_AXE, 2), (IRON, 5)]
            .into_iter()
            .map(|(id, t)| {
                (
                    id,
                    GameDataItem {
                        name: id.to_string(),
                        r#type: t,
                    },
                )
            })
            .collect();
        (prices, items)
    }

    /// A character holding one axe, 500 gold and a chest; the chest rolled a
    /// sword, a necklace, 1,000 gold, 2 gems and 7 iron.
    fn opening() -> (CompleteInventory, CompleteWallet, RewardGrant, Uuid, String) {
        let mut inv = CompleteInventory {
            backpack: Default::default(),
            loadout: Default::default(),
            treasury: Default::default(),
            overflow_treasury: Default::default(),
            backpack_version: 1,
            treasury_version: 1,
        };
        let owned = Uuid::from_u128(0xA1E);
        inv.backpack.items.0.insert(owned, item(OWNED_AXE));
        inv.add_treasury_chest(3, 40);
        let chest_id = inv.treasury.chests()[0].id.clone();
        let wallet = CompleteWallet(HashMap::from([(GOLD, WalletEntry { balance: 500 })]));
        let reward = RewardGrant {
            currencies: HashMap::from([(GOLD, 1000), (GEMS, 2)]),
            stackable_items: HashMap::from([(IRON, 7)]),
            items: vec![
                RewardItem {
                    id: Uuid::nil(),
                    item: item(SWORD),
                },
                RewardItem {
                    id: Uuid::nil(),
                    item: item(NECKLACE),
                },
            ],
            ..Default::default()
        };
        (inv, wallet, reward, owned, chest_id)
    }

    fn open(
        seller: Option<&ChestAutosell<'_>>,
    ) -> (
        CompleteInventory,
        CompleteWallet,
        RewardGrant,
        serde_json::Value,
        Uuid,
    ) {
        let (mut inv, mut wallet, mut reward, owned, chest_id) = opening();
        let mut character = CompleteCharacter::default();
        let update = settle_opened_chest(
            &mut reward,
            seller,
            "test",
            &mut wallet,
            &mut inv,
            &mut character,
            &chest_id,
        );
        assert!(
            inv.treasury.chests().is_empty(),
            "the chest is opened either way"
        );
        (
            inv,
            wallet,
            reward,
            serde_json::to_value(update).unwrap(),
            owned,
        )
    }

    fn backpack_templates(inv: &CompleteInventory) -> Vec<Uuid> {
        let mut t: Vec<Uuid> = inv
            .backpack
            .items
            .0
            .values()
            .map(|i| i.item_template_id)
            .collect();
        t.sort();
        t
    }

    #[test]
    fn switch_off_delivers_the_gear_exactly_as_before() {
        let (inv, wallet, reward, wire, _) = open(None);
        let mut expected = vec![SWORD, NECKLACE, OWNED_AXE];
        expected.sort();
        assert_eq!(backpack_templates(&inv), expected);
        assert_eq!(wallet.0[&GOLD].balance, 1500);
        assert_eq!(reward.items.len(), 2, "the reward screen lists both items");
        assert_eq!(reward.currencies[&GOLD], 1000);
        // The response diff names the two new items.
        let added = wire["backpack"].to_string();
        for ri in &reward.items {
            assert!(added.contains(&ri.id.to_string()));
        }
    }

    #[test]
    fn switch_on_sells_the_gear_and_keeps_everything_else() {
        let (prices, items) = tables();
        let seller = ChestAutosell {
            prices: &prices,
            items: &items,
        };
        let (inv, wallet, reward, wire, owned) = open(Some(&seller));
        let price = prices.item_price(&item(SWORD)) + prices.item_price(&item(NECKLACE));
        assert_eq!(price, 635 + 900, "the merchant's own sell price");

        // Inventory: only the axe the player already owned, untouched.
        assert_eq!(backpack_templates(&inv), vec![OWNED_AXE]);
        assert_eq!(inv.backpack.items.0[&owned], item(OWNED_AXE));
        // Everything else in the chest arrived.
        assert_eq!(
            inv.backpack
                .stackable_items
                .counts()
                .collect::<HashMap<_, _>>()[&IRON],
            7
        );
        assert_eq!(wallet.0[&GOLD].balance, 500 + 1000 + price);
        assert_eq!(wallet.0[&GEMS].balance, 2);

        // The response is the reward that was applied: gold, no items.
        assert!(reward.items.is_empty());
        assert_eq!(reward.currencies[&GOLD], 1000 + price);
        let reward_wire = serde_json::to_value(&reward).unwrap();
        assert!(
            reward_wire.get("items").is_none(),
            "no item for the reward screen to look up"
        );
        assert_eq!(reward_wire["currencies"][GOLD.to_string()], 1000 + price);
        assert_eq!(reward_wire["stackableItems"][IRON.to_string()], 7);
        // ...and the inventory diff adds no instanced item.
        let items_diff = &wire["backpack"]["items"];
        assert!(
            items_diff.is_null()
                || items_diff.as_array().is_some_and(|a| a.is_empty())
                || items_diff.as_object().is_some_and(|o| o.is_empty()),
            "backpack diff adds no item: {items_diff}"
        );
        assert!(!wire.to_string().contains(&SWORD.to_string()));
        assert!(!wire.to_string().contains(&NECKLACE.to_string()));
    }
}
