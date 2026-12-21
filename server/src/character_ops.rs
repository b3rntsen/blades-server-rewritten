//! Character & inventory management endpoints — all previously unhandled (404):
//! `POST /levelup`, `/abilities`, `/respec`, `/inventories/current/upgrade`,
//! `/inventories/current/destroy`, `/loadouts/profiles/{n}`, `/loadouts/current`.
//!
//! Thin IO over the pure [`blades_lib::features::character_ops`] mutations. See that
//! module for the (documented) leniency on level-up/respec/upgrade currency costs,
//! which captures don't reveal.

use std::{collections::HashMap, sync::Arc};

use actix_web::{
    http::StatusCode,
    post,
    web::{self, Json},
};
use blades_lib::economy::GEMS;
use blades_lib::features::character_ops::{self, Attribute};
use blades_lib::features::level_up;
use blades_lib::user_data::{
    CompleteCharacter, CompleteCharacterWithIdWithoutData, CompleteInventoryUpdate, CompleteWallet,
    InventoryChangeTracker, WalletEntry,
};
use diesel::{ExpressionMethods, QueryDsl, SelectableHelper};
use diesel_async::{
    AsyncConnection, AsyncPgConnection, RunQueryDsl, scoped_futures::ScopedFutureExt,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::{
    BladeApiError, ServerGlobal, models::CharacterDbEntryEconomy, session::SessionLookedUpMaybe,
};

const CHAR_OPS_SERVICE_ID: u64 = 9006;

async fn load_owned(
    conn: &mut AsyncPgConnection,
    character_id: Uuid,
    user_id: Uuid,
) -> Result<CharacterDbEntryEconomy, BladeApiError> {
    use crate::schema::characters;
    characters::table
        .filter(characters::id.eq(character_id))
        .filter(characters::user_id.eq(user_id))
        .select(CharacterDbEntryEconomy::as_select())
        .for_no_key_update()
        .load(conn)
        .await?
        .into_iter()
        .next()
        .map(|mut entry| {
            character_ops::normalize_loadout_profiles_for_retail(&mut entry.character.0);
            entry
        })
        .ok_or_else(|| BladeApiError::new(StatusCode::NOT_FOUND, 20000, 2))
}

async fn write_back(
    conn: &mut AsyncPgConnection,
    entry: CharacterDbEntryEconomy,
) -> Result<(), BladeApiError> {
    use crate::schema::characters;
    diesel::update(characters::table)
        .filter(characters::id.eq(entry.id))
        .set(entry)
        .execute(conn)
        .await?;
    Ok(())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CharacterWalletInventory {
    character: CompleteCharacterWithIdWithoutData,
    wallet: CompleteWallet,
    inventory: CompleteInventoryUpdate,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CharacterWallet {
    character: CompleteCharacterWithIdWithoutData,
    wallet: CompleteWallet,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CharacterOnly {
    character: CompleteCharacterWithIdWithoutData,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RespecResponse {
    character: CompleteCharacterWithIdWithoutData,
    wallet: CompleteWallet,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InventoryOnly {
    inventory: CompleteInventoryUpdate,
}

#[derive(Deserialize)]
struct LevelupRequest {
    #[serde(default)]
    attribute: Option<String>,
}

fn requested_levelup_attribute(req: &LevelupRequest, current_level: u16) -> Option<Attribute> {
    match req.attribute.as_deref().and_then(Attribute::parse) {
        Some(attribute) => Some(attribute),
        // Retail stops granting attribute points after level 50. At that point the
        // client may send `null` or omit the field entirely; accept a harmless
        // placeholder rather than refusing a level whose attribute choice is ignored.
        None if current_level >= character_ops::MAX_ATTRIBUTE_POINT_LEVEL => {
            Some(Attribute::Stamina)
        }
        None => None,
    }
}

/// Replace the player level-up offer with this level's, if it has one. A town
/// level-up offer stays: retail's `/levelup` kept it (captures 13003, 14639,
/// 20364; d49, tracker #473).
fn set_level_up_offer(character: &mut CompleteCharacter, offers: &HashMap<u16, Uuid>, now: u64) {
    // Do not carry a previous level's expired offer into the new level.
    let mut kept: Vec<Value> = character
        .global_shop_offers
        .as_array()
        .map(|all| {
            all.iter()
                .filter(|o| crate::town::is_town_offer_entry(o))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    if let Some(product_id) = offers.get(&character.level) {
        kept.push(serde_json::json!({
            "globalShopProductId": product_id,
            "startTime": now,
        }));
    }
    character.global_shop_offers = Value::Array(kept);
}

/// `POST /levelup` — spend banked experience on a level, into STAMINA or MAGICKA.
///
/// The decision — is it affordable, what does it cost, what does it pay — lives in
/// [`blades_lib::features::level_up::apply_level_up`], measured against 30 captured
/// retail level-ups. This handler is the IO around it: load, apply, persist, and
/// answer in retail's shape.
///
/// Retail's shape is `{character, inventory}` plus a `wallet` **only when the level
/// credited a currency**, and then carrying only that currency (18 of the 30
/// captured level-ups send no wallet at all). We used to send the whole purse on
/// every call, which told the client a balance had changed when it had not.
#[post("/blades.bgs.services/api/game/v1/public/characters/{character_id}/levelup")]
pub async fn levelup(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
    body: Json<LevelupRequest>,
) -> Result<Json<LevelupResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let user_id = session.session.user_id;
    let character_id = path.into_inner();
    let body = body.into_inner();
    let app_state_clone = app_state.into_inner().clone();
    let db_pool = app_state_clone.db_pool.clone();
    let mut conn = db_pool.get().await.unwrap();

    conn.transaction(move |mut conn| {
        async move {
            let mut entry = load_owned(&mut conn, character_id, user_id).await?;
            let attribute = requested_levelup_attribute(&body, entry.character.0.level)
                .ok_or_else(|| {
                    BladeApiError::new(StatusCode::BAD_REQUEST, CHAR_OPS_SERVICE_ID, 1)
                })?;

            // Refuse before anything is written: an unearned level must leave the
            // character exactly as it was, not half-applied.
            let outcome = level_up::apply_level_up(
                &mut entry.character.0,
                attribute,
                &app_state_clone.level_up_data,
            )
            .map_err(levelup_refusal)?;

            // The client renders a level-up offer from `character.globalShopOffers`.
            // Returning the old/null value still opens the card, but leaves its
            // price loading forever. Retail stores the product id plus the offer's
            // start time on the character; stamp the latest captured, grantable
            // product for this exact level. Levels with no fully-known grant are
            // deliberately left without an offer rather than advertising something
            // the purchase endpoint cannot fulfil.
            let start_time = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            set_level_up_offer(
                &mut entry.character.0,
                &app_state_clone.static_data.level_up_offers,
                start_time,
            );

            let mut tracker = InventoryChangeTracker::default();
            blades_lib::economy::apply_reward(
                &outcome.reward,
                &mut entry.wallet.0,
                &mut entry.inventory.0,
                &mut entry.character.0,
                &mut tracker,
            );
            if !outcome.reward.stackable_items.is_empty() || !outcome.reward.items.is_empty() {
                entry.inventory.0.backpack_version += 1;
            }

            let resp = LevelupResponse {
                character: CompleteCharacterWithIdWithoutData {
                    id: character_id,
                    character: entry.character.0.clone(),
                },
                wallet: credited_wallet(&entry.wallet.0, &outcome.credited_currencies),
                inventory: entry.inventory.0.generate_client_update(&tracker),
            };
            write_back(&mut conn, entry).await?;
            Ok::<_, BladeApiError>(Json(resp))
        }
        .scope_boxed()
    })
    .await
}

/// `/levelup`'s response. `wallet` is absent unless the level paid something —
/// see the handler doc for the captured shape.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LevelupResponse {
    character: CompleteCharacterWithIdWithoutData,
    #[serde(skip_serializing_if = "Option::is_none")]
    wallet: Option<CompleteWallet>,
    inventory: CompleteInventoryUpdate,
}

/// The post-credit balances of just the currencies this level paid out, or `None`
/// when it paid none — which is what makes the `wallet` key disappear.
fn credited_wallet(wallet: &CompleteWallet, credited: &[Uuid]) -> Option<CompleteWallet> {
    if credited.is_empty() {
        return None;
    }
    let mut out = HashMap::new();
    for currency in credited {
        if let Some(entry) = wallet.0.get(currency) {
            out.insert(*currency, entry.clone());
        }
    }
    Some(CompleteWallet(out))
}

/// Map a refusal onto the wire. All three are the client asking for a level it
/// cannot have, so all three are 400s rather than 500s.
fn levelup_refusal(err: level_up::LevelUpRefusal) -> BladeApiError {
    use level_up::LevelUpRefusal::*;
    let code = match err {
        NotEnoughExperience { .. } => 2,
        AlreadyMaxLevel { .. } => 3,
        UnknownLevel { .. } => 4,
    };
    log::info!("levelup refused: {err:?}");
    BladeApiError::new(StatusCode::BAD_REQUEST, CHAR_OPS_SERVICE_ID, code)
}

#[derive(Deserialize)]
struct AbilitiesRequest {
    #[serde(default)]
    abilities: Value,
}

/// `POST /abilities` — learn/upgrade abilities (`{abilities:{id:level}}`).
#[post("/blades.bgs.services/api/game/v1/public/characters/{character_id}/abilities")]
pub async fn learn_abilities(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
    body: Json<AbilitiesRequest>,
) -> Result<Json<CharacterOnly>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let user_id = session.session.user_id;
    let character_id = path.into_inner();
    let updates = body.into_inner().abilities;
    let mut conn = app_state.db_pool.get().await.unwrap();

    conn.transaction(move |mut conn| {
        async move {
            let mut entry = load_owned(&mut conn, character_id, user_id).await?;
            character_ops::replace_abilities(&mut entry.character.0, &updates);
            let character = CompleteCharacterWithIdWithoutData {
                id: character_id,
                character: entry.character.0.clone(),
            };
            write_back(&mut conn, entry).await?;
            Ok::<_, BladeApiError>(Json(CharacterOnly { character }))
        }
        .scope_boxed()
    })
    .await
}

#[derive(Deserialize)]
struct RespecRequest {
    #[serde(default)]
    stamina: u32,
    #[serde(default)]
    magicka: u32,
    #[serde(default)]
    #[allow(dead_code)]
    gems_payment: bool,
}

/// `POST /respec` — reallocate attribute points.
#[post("/blades.bgs.services/api/game/v1/public/characters/{character_id}/respec")]
pub async fn respec(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
    body: Json<RespecRequest>,
) -> Result<Json<RespecResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let user_id = session.session.user_id;
    let character_id = path.into_inner();
    let body = body.into_inner();
    let app_state_clone = app_state.into_inner().clone();
    let db_pool = app_state_clone.db_pool.clone();
    let mut conn = db_pool.get().await.unwrap();

    conn.transaction(move |mut conn| {
        async move {
            let mut entry = load_owned(&mut conn, character_id, user_id).await?;
            apply_respec_transaction(
                &mut entry.character.0,
                &mut entry.wallet.0,
                &app_state_clone.level_up_data,
                body.stamina,
                body.magicka,
            )?;
            let resp = RespecResponse {
                character: CompleteCharacterWithIdWithoutData {
                    id: character_id,
                    character: entry.character.0.clone(),
                },
                wallet: wallet_one_currency(&entry.wallet.0, GEMS),
            };
            write_back(&mut conn, entry).await?;
            Ok::<_, BladeApiError>(Json(resp))
        }
        .scope_boxed()
    })
    .await
}

/// Flat respec price in Gems at EVERY level. An owner-approved deviation from
/// retail (decision d39, tracker #480, HauDrauf, 2026-11-13; replaces d35's
/// "free below 45"): players should be able to try builds without paying the
/// retail per-level price for every attempt. The appearance change keeps its
/// retail 50 Gems.
///
/// REVERT SWITCH: set to `None` for the retail per-level `reset_cost` from
/// `level_rewards.json`.
pub const RESPEC_GEM_PRICE: Option<u64> = Some(1);

/// Retail's per-level respec price (`reset_cost`, in Gems).
fn retail_respec_cost_for_level(data: &level_up::LevelUpData, level: u16) -> u64 {
    data.get_reward(u32::from(level))
        .map(|r| u64::from(r.reset_cost))
        .unwrap_or(0)
}

fn respec_cost(data: &level_up::LevelUpData, level: u16, price: Option<u64>) -> u64 {
    price.unwrap_or_else(|| retail_respec_cost_for_level(data, level))
}

fn apply_respec_transaction(
    character: &mut CompleteCharacter,
    wallet: &mut CompleteWallet,
    data: &level_up::LevelUpData,
    stamina: u32,
    magicka: u32,
) -> Result<u64, BladeApiError> {
    apply_respec_transaction_at(character, wallet, data, stamina, magicka, RESPEC_GEM_PRICE)
}

fn apply_respec_transaction_at(
    character: &mut CompleteCharacter,
    wallet: &mut CompleteWallet,
    data: &level_up::LevelUpData,
    stamina: u32,
    magicka: u32,
    price: Option<u64>,
) -> Result<u64, BladeApiError> {
    let cost = respec_cost(data, character.level, price);
    if cost > 0 {
        wallet
            .debit(GEMS, cost)
            .map_err(|_| BladeApiError::new(StatusCode::BAD_REQUEST, CHAR_OPS_SERVICE_ID, 5))?;
    }
    character_ops::apply_respec(character, stamina, magicka);
    Ok(cost)
}

fn wallet_one_currency(wallet: &CompleteWallet, currency: Uuid) -> CompleteWallet {
    let mut out = HashMap::new();
    out.insert(
        currency,
        wallet
            .0
            .get(&currency)
            .cloned()
            .unwrap_or(WalletEntry { balance: 0 }),
    );
    CompleteWallet(out)
}

#[derive(Deserialize)]
struct UpgradeRequest {
    #[serde(default)]
    #[allow(dead_code)]
    gems_payment: bool,
}

/// `POST /inventories/current/upgrade` — raise backpack capacity tier.
#[post(
    "/blades.bgs.services/api/game/v1/public/characters/{character_id}/inventories/current/upgrade"
)]
pub async fn upgrade_inventory(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
    _body: Json<UpgradeRequest>,
) -> Result<Json<CharacterWallet>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let user_id = session.session.user_id;
    let character_id = path.into_inner();
    let mut conn = app_state.db_pool.get().await.unwrap();

    conn.transaction(move |mut conn| {
        async move {
            let mut entry = load_owned(&mut conn, character_id, user_id).await?;
            apply_inventory_upgrade(&mut entry.character.0, &mut entry.wallet.0)?;
            // Retail answers with the gem wallet line only (captures 8747, 117929).
            let resp = CharacterWallet {
                character: CompleteCharacterWithIdWithoutData {
                    id: character_id,
                    character: entry.character.0.clone(),
                },
                wallet: wallet_one_currency(&entry.wallet.0, GEMS),
            };
            write_back(&mut conn, entry).await?;
            Ok::<_, BladeApiError>(Json(resp))
        }
        .scope_boxed()
    })
    .await
}

/// Charge the next backpack tier in gems and raise it (tracker #450/#469).
/// Until 2026-11 this endpoint raised the tier for free; retail always billed
/// gems (see `INVENTORY_UPGRADE_GEM_COST`). Refuses, without mutating, when the
/// tier is already the highest one sold or the gems are short.
fn apply_inventory_upgrade(
    character: &mut CompleteCharacter,
    wallet: &mut CompleteWallet,
) -> Result<u64, BladeApiError> {
    let cost = character_ops::inventory_upgrade_cost(character.inventory_level)
        .ok_or_else(|| BladeApiError::new(StatusCode::BAD_REQUEST, CHAR_OPS_SERVICE_ID, 6))?;
    wallet
        .debit(GEMS, cost)
        .map_err(|_| BladeApiError::new(StatusCode::BAD_REQUEST, CHAR_OPS_SERVICE_ID, 5))?;
    character_ops::upgrade_inventory(character);
    Ok(cost)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DestroyRequest {
    #[serde(default)]
    items: Vec<Uuid>,
    /// Stackables (potions, materials): `{templateId: count}`. The client's
    /// `DestroyItemRequest` sends them apart from instanced `items` (report #906).
    #[serde(default)]
    stackable_items: serde_json::Value,
}

/// Read `stackableItems` in the wire's usual `{templateId: count}` shape, and
/// defensively also as a list of `{templateId|id, count|quantity}` objects.
/// Anything unreadable is skipped, never an error: a discard must not fail.
fn parse_destroy_stackables(v: &serde_json::Value) -> Vec<(Uuid, u64)> {
    let count_of = |x: &serde_json::Value| x.as_u64().or_else(|| x.as_f64().map(|f| f.max(0.0) as u64));
    match v {
        serde_json::Value::Object(map) => map
            .iter()
            .filter_map(|(k, n)| Some((Uuid::parse_str(k).ok()?, count_of(n)?)))
            .collect(),
        serde_json::Value::Array(list) => list
            .iter()
            .filter_map(|e| {
                let id = e.get("templateId").or_else(|| e.get("id"))?.as_str()?;
                let n = e.get("count").or_else(|| e.get("quantity"))?;
                Some((Uuid::parse_str(id).ok()?, count_of(n)?))
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// `POST /inventories/current/destroy` — destroy instanced backpack items.
#[post(
    "/blades.bgs.services/api/game/v1/public/characters/{character_id}/inventories/current/destroy"
)]
pub async fn destroy_items(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
    body: Json<DestroyRequest>,
) -> Result<Json<InventoryOnly>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let user_id = session.session.user_id;
    let character_id = path.into_inner();
    let body = body.into_inner();
    let items = body.items;
    let stackables = parse_destroy_stackables(&body.stackable_items);
    let mut conn = app_state.db_pool.get().await.unwrap();

    conn.transaction(move |mut conn| {
        async move {
            let mut entry = load_owned(&mut conn, character_id, user_id).await?;
            let mut tracker = InventoryChangeTracker::default();
            character_ops::destroy_items(&mut entry.inventory.0, &items, &mut tracker);
            character_ops::destroy_stackables(&mut entry.inventory.0, &stackables, &mut tracker);
            entry.inventory.0.backpack_version += 1;
            let inventory = entry.inventory.0.generate_client_update(&tracker);
            write_back(&mut conn, entry).await?;
            Ok::<_, BladeApiError>(Json(InventoryOnly { inventory }))
        }
        .scope_boxed()
    })
    .await
}

/// `POST /loadouts/profiles/{n}` — save a named loadout profile (returns `null`).
#[post(
    "/blades.bgs.services/api/game/v1/public/characters/{character_id}/loadouts/profiles/{index}"
)]
pub async fn save_loadout_profile(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<(Uuid, u32)>,
    body: Json<Value>,
) -> Result<Json<Value>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let user_id = session.session.user_id;
    let (character_id, index) = path.into_inner();
    let profile = body.into_inner();
    let mut conn = app_state.db_pool.get().await.unwrap();

    conn.transaction(move |mut conn| {
        async move {
            let mut entry = load_owned(&mut conn, character_id, user_id).await?;
            character_ops::set_loadout_profile(&mut entry.character.0, index as usize, profile);
            write_back(&mut conn, entry).await?;
            Ok::<_, BladeApiError>(Json(Value::Null))
        }
        .scope_boxed()
    })
    .await
}

/// The client writes an EMPTY SLOT two different ways in `equipmentUpdates`:
/// `null`, and the empty string `""`. Both mean "nothing is in this slot".
///
/// `Option<Uuid>` accepts the first and rejects the second, so a single `""`
/// failed the whole request with
/// `Json deserialize error: UUID parsing failed: invalid length: expected
/// length 32 for simple format, found 0`, HTTP 400 — and because the client
/// retries a failed loadout switch, the player got a loading loop they had to
/// force-quit out of (tracker #22).
///
/// Reported by Swanne, whose saved "Vs Warrior" profile has 3 of 9 slots
/// filled. The request carried the 6 empty ones as four `""` and two `null` —
/// the same emptiness spelled two ways, one of which we refused.
///
/// Mapping `""` to `None` is safe rather than merely convenient: `None`
/// already means unequip in `apply_equipment_updates`, which returns whatever
/// occupies the slot to the backpack and puts nothing in it. So both spellings
/// now do the one thing the client means by them.
///
/// A non-empty value that is not a uuid is still an error. The bug was that we
/// rejected a legitimate encoding of "empty", not that we were too strict.
fn deserialize_equipment_updates<'de, D>(de: D) -> Result<HashMap<Uuid, Option<Uuid>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;

    let raw: HashMap<Uuid, Option<String>> = HashMap::deserialize(de)?;
    raw.into_iter()
        .map(|(slot, target)| {
            let item = match target.as_deref().map(str::trim) {
                None | Some("") => None,
                Some(s) => Some(Uuid::parse_str(s).map_err(D::Error::custom)?),
            };
            Ok((slot, item))
        })
        .collect()
}

/// The client `ItemEquipmentSlot` each ARMOUR slot takes: helmet 1, body 3, gauntlets 4,
/// boots 7.
///
/// The shared slot check (`character_ops::item_allowed_in_slot`) only knows item TYPES,
/// and all four armour slots take type 3 — so it let a cuirass into the helmet slot.
/// Report #229 is what that looks like: "when worn it appears in the helmet slot but is
/// applied visually as a second cuirass on the character". The template's own
/// `equipmentSlot` (the APK's armour table, [`gamedata::armor`], 254/254 templates)
/// says which of the four it belongs in.
///
/// Measured, not guessed: across the 1,018 armour pieces equipped on production on
/// 2026-09-26, every one sat in the slot this table names — helmet 80/80, body 434/434,
/// gauntlets 71/71, boots 433/433.
///
/// [`gamedata::armor`]: crate::arena::combat::gamedata::armor
fn armour_equipment_slot_for(slot: Uuid) -> Option<u8> {
    const MAP: [(&str, u8); 4] = [
        ("48021ab1-a1a6-487b-80a4-ca472a4d0c77", 1),
        ("897a600c-91d6-4449-af09-173da88a907e", 3),
        ("58b6d121-2e23-4fa4-b892-c92ae2e2c4c5", 4),
        ("e273a4d7-fb87-4f7e-8f1e-398be59afbcb", 7),
    ];
    let s = slot.as_hyphenated().to_string();
    MAP.iter().find(|(k, _)| *k == s).map(|(_, e)| *e)
}

/// Drop every equip that would put an armour piece into another piece's slot, before
/// anything is unequipped — the same "refuse, don't strip the slot" rule the type check
/// follows. Unknown slots, non-armour items, unequips and ids not in the backpack pass
/// through untouched: this refuses what it KNOWS is wrong, it is not a whitelist.
fn without_armour_in_the_wrong_slot(
    updates: &HashMap<Uuid, Option<Uuid>>,
    inventory: &blades_lib::user_data::CompleteInventory,
) -> HashMap<Uuid, Option<Uuid>> {
    updates
        .iter()
        .filter(|(slot, target)| {
            let (Some(want), Some(item_id)) = (armour_equipment_slot_for(**slot), target) else {
                return true;
            };
            // Backpack OR another slot: a build switch can move a worn piece (#395).
            let Some(item) = character_ops::owned_gear_item(inventory, item_id) else {
                return true;
            };
            match crate::arena::combat::gamedata::armor(
                &item.item_template_id.as_hyphenated().to_string(),
            ) {
                Some(armour) if armour.equipment_slot != want => {
                    log::warn!(
                        "[loadout] refusing {} ({}) in slot {slot}: it is equipment slot {}, \
                         the slot takes {want}",
                        item_id,
                        armour.name,
                        armour.equipment_slot
                    );
                    false
                }
                _ => true,
            }
        })
        .map(|(k, v)| (*k, *v))
        .collect()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoadoutCurrentRequest {
    #[serde(default, deserialize_with = "deserialize_equipment_updates")]
    equipment_updates: HashMap<Uuid, Option<Uuid>>,
    #[serde(default)]
    ability_updates: Value,
    /// Equipped consumables (potions), by stackable TEMPLATE id — the client's separate
    /// `equippedConsumables` field on this endpoint (il2cpp `PARAMETER_EQUIPPED_CONSUMABLES`).
    /// Absent for a gear/ability-only update; when present it is the FULL equipped-
    /// consumable list. Consumables are stackable (not instanced gear), so equipping a
    /// potion arrives here — the old handler ignored the field and the equip silently
    /// vanished, which the client surfaced as "Unable to connect".
    #[serde(default)]
    equipped_consumables: Option<Vec<Uuid>>,
}

fn should_stage_live_match_loadout(body: &LoadoutCurrentRequest) -> bool {
    !body.equipment_updates.is_empty() || body.ability_updates.is_object()
}

/// `POST /loadouts/current` — equip/unequip gear and/or set equipped-ability slots.
#[post("/blades.bgs.services/api/game/v1/public/characters/{character_id}/loadouts/current")]
pub async fn update_loadout(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
    body: Json<LoadoutCurrentRequest>,
) -> Result<Json<CharacterWalletInventory>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let user_id = session.session.user_id;
    let character_id = path.into_inner();
    let body = body.into_inner();
    let stage_live_match_loadout = should_stage_live_match_loadout(&body);
    // Cloned before the closure so the slot check can read game data inside it
    // without borrowing `app_state` across the `conn` borrow (E0505).
    let globals = app_state.get_ref().clone();
    let mut conn = app_state.db_pool.get().await.unwrap();

    let result = conn
        .transaction(move |mut conn| {
            async move {
                let mut entry = load_owned(&mut conn, character_id, user_id).await?;
                let mut tracker = InventoryChangeTracker::default();
                let mut inventory_changed = false;
                if !body.equipment_updates.is_empty() {
                    let updates = without_armour_in_the_wrong_slot(
                        &body.equipment_updates,
                        &entry.inventory.0,
                    );
                    character_ops::apply_equipment_updates(
                        &mut entry.inventory.0,
                        &updates,
                        &mut tracker,
                        Some(&globals.game_data),
                    );
                    inventory_changed = true;
                }
                // A potion equip arrives as the separate `equippedConsumables` list (a full
                // replacement). Apply it faithfully so the equipped consumable lands + is
                // echoed in the loadout diff — the old handler ignored this, so the equip
                // never took and the client showed "Unable to connect".
                if let Some(consumables) = &body.equipped_consumables {
                    let changed = character_ops::set_equipped_consumables(
                        &mut entry.inventory.0,
                        consumables,
                        &mut tracker,
                    );
                    inventory_changed |= changed;
                }
                if inventory_changed {
                    entry.inventory.0.backpack_version += 1;
                }
                if body.ability_updates.is_object() {
                    character_ops::set_equipped_abilities(
                        &mut entry.character.0,
                        &body.ability_updates,
                    );
                }
                let resp = CharacterWalletInventory {
                    character: CompleteCharacterWithIdWithoutData {
                        id: character_id,
                        character: entry.character.0.clone(),
                    },
                    wallet: entry.wallet.0.clone(),
                    inventory: entry.inventory.0.generate_client_update(&tracker),
                };
                write_back(&mut conn, entry).await?;
                Ok::<_, BladeApiError>(Json(resp))
            }
            .scope_boxed()
        })
        .await;
    // Report #232: this is also how the between-rounds ChooseLoadout screen saves a
    // loadout switch. After the commit, hand the rebuilt loadout to a live match.
    // A pure potion swap is not a combat loadout/profile change: retail declares the
    // equipped consumable to the arena host with op56 `EquipAbilitiesAndConsumables`.
    if result.is_ok() && stage_live_match_loadout {
        crate::arena::matchmaker::stage_live_match_loadout(
            &app_state.db_pool,
            &app_state.arena.registry,
            user_id,
            character_id,
        )
        .await;
    }
    result
}

///////////////////////////////////////////////////////////////////////////////////////////////////////
/// Tests
///////////////////////////////////////////////////////////////////////////////////////////////////////

#[cfg(test)]
mod tests {
    use super::*;
    use blades_lib::economy::{GEMS, GOLD};

    #[test]
    fn a_consumable_only_loadout_save_does_not_stage_arena_gear() {
        let body = LoadoutCurrentRequest {
            equipment_updates: HashMap::new(),
            ability_updates: Value::Null,
            equipped_consumables: Some(vec![Uuid::nil()]),
        };

        assert!(
            !should_stage_live_match_loadout(&body),
            "potion swaps are carried to the arena by op56, not by a full profile relay"
        );
    }

    #[test]
    fn gear_or_ability_saves_still_stage_arena_loadouts() {
        let slot = Uuid::nil();
        let item = Uuid::parse_str("11111111-1111-4111-8111-111111111111").unwrap();
        let mut equipment_updates = HashMap::new();
        equipment_updates.insert(slot, Some(item));

        let gear = LoadoutCurrentRequest {
            equipment_updates,
            ability_updates: Value::Null,
            equipped_consumables: None,
        };
        assert!(
            should_stage_live_match_loadout(&gear),
            "gear changes rebuild the combat loadout"
        );

        let abilities = LoadoutCurrentRequest {
            equipment_updates: HashMap::new(),
            ability_updates: serde_json::json!({ "0": item }),
            equipped_consumables: Some(vec![item]),
        };
        assert!(
            should_stage_live_match_loadout(&abilities),
            "ability changes still stage even when a potion also changes"
        );
    }

    /// Report #229: "when worn it appears in the helmet slot but is applied visually as
    /// a second cuirass". The type-only slot check let a cuirass (type 3) into the
    /// helmet slot (type 3); the template's own equipmentSlot refuses it.
    #[test]
    fn a_cuirass_is_refused_in_the_helmet_slot_and_a_helmet_is_not() {
        use blades_lib::user_data::{
            Backpack, CompleteInventory, Item, ItemPropertiesAll, Loadout, Treasury,
        };
        let u = |s: &str| Uuid::parse_str(s).unwrap();
        let (helmet_slot, body_slot, weapon_slot) = (
            u("48021ab1-a1a6-487b-80a4-ca472a4d0c77"),
            u("897a600c-91d6-4449-af09-173da88a907e"),
            u("417e79de-c810-42f8-8273-f9759df6ae25"),
        );
        let piece = |template: &str| Item {
            item_template_id: u(template),
            grade: None,
            tempering_level: 0,
            durability: 325.0,
            properties: ItemPropertiesAll::default(),
            arcane_tier: None,
        };
        let (helmet, cuirass) = (Uuid::new_v4(), Uuid::new_v4());
        let mut inv = CompleteInventory {
            backpack: Backpack::default(),
            loadout: Loadout::default(),
            treasury: Treasury::default(),
            overflow_treasury: Treasury::default(),
            backpack_version: 1,
            treasury_version: 0,
        };
        inv.backpack
            .items
            .0
            .insert(helmet, piece("d00c04af-562d-48d8-b38d-10621e55dadd")); // Dragonscale Helmet
        inv.backpack
            .items
            .0
            .insert(cuirass, piece("659dd496-f71e-4cf8-aaee-8f0c4723410e")); // Dragonscale Armor

        let keep = |slot: Uuid, item: Option<Uuid>| {
            without_armour_in_the_wrong_slot(&HashMap::from([(slot, item)]), &inv)
                .contains_key(&slot)
        };
        assert!(
            !keep(helmet_slot, Some(cuirass)),
            "the cuirass is refused in the helmet slot"
        );
        assert!(
            !keep(body_slot, Some(helmet)),
            "and the helmet in the body slot"
        );
        // CONTROLS: the right piece in the right slot, an unequip, a slot that is not an
        // armour slot, and an id the backpack does not hold all pass through untouched.
        assert!(keep(helmet_slot, Some(helmet)));
        assert!(keep(body_slot, Some(cuirass)));
        assert!(keep(helmet_slot, None));
        assert!(
            keep(weapon_slot, Some(cuirass)),
            "the type check owns non-armour slots"
        );
        assert!(keep(helmet_slot, Some(Uuid::new_v4())));
    }

    #[test]
    fn level_up_offer_gets_a_current_start_time() {
        let product = Uuid::from_u128(7);
        let offers = HashMap::from([(14, product)]);
        let mut character = CompleteCharacter {
            level: 14,
            global_shop_offers: serde_json::json!([{
                "globalShopProductId": "expired",
                "startTime": 1,
            }]),
            ..CompleteCharacter::default()
        };

        set_level_up_offer(&mut character, &offers, 1_789_261_777);
        assert_eq!(
            character.global_shop_offers,
            serde_json::json!([{
                "globalShopProductId": product,
                "startTime": 1_789_261_777u64,
            }])
        );

        character.level = 15;
        set_level_up_offer(&mut character, &offers, 1_789_261_778);
        assert_eq!(character.global_shop_offers, serde_json::json!([]));
    }

    /// d49 (#473), retail capture 13003: a player level-up keeps the town
    /// level-up offer and appends its own after it.
    #[test]
    fn level_up_keeps_the_town_level_up_offer() {
        let town_l7 = serde_json::json!({
            "globalShopProductId": "c820b311-5b84-4bd6-be6c-a76cf0a5c57b",
            "startTime": 1_778_634_888u64,
            "expiryTime": 1_779_239_688u64,
        });
        let product = Uuid::from_u128(7);
        let offers = HashMap::from([(10, product)]);
        let mut character = CompleteCharacter {
            level: 10,
            global_shop_offers: serde_json::json!([
                { "globalShopProductId": "16d100ba-e553-496f-b938-9e75e2a39a7c", "startTime": 1 },
                town_l7.clone(),
            ]),
            ..CompleteCharacter::default()
        };
        set_level_up_offer(&mut character, &offers, 1_778_639_813);
        assert_eq!(
            character.global_shop_offers,
            serde_json::json!([
                town_l7.clone(),
                { "globalShopProductId": product, "startTime": 1_778_639_813u64 },
            ])
        );
        character.level = 11;
        set_level_up_offer(&mut character, &offers, 1_778_639_900);
        assert_eq!(character.global_shop_offers, serde_json::json!([town_l7]));
    }

    /// Swanne's actual request body, tracker #22 (capture 261220). Nine slots:
    /// three real items, four `""` and two `null`. Before the custom
    /// deserializer this whole body failed with HTTP 400 on the first `""`,
    /// and the client's retry turned that into a loading loop.
    const SWANNE_VS_WARRIOR: &str = r#"{
      "equipmentUpdates": {
        "897a600c-91d6-4449-af09-173da88a907e": "933a1308-96c7-408d-a7e0-e6e0286f50a3",
        "e273a4d7-fb87-4f7e-8f1e-398be59afbcb": "94d056cb-8462-47d1-8574-58956141cce6",
        "58b6d121-2e23-4fa4-b892-c92ae2e2c4c5": "",
        "48021ab1-a1a6-487b-80a4-ca472a4d0c77": "573dbf5f-ecd3-434c-bdf6-0e47dcff8c69",
        "417e79de-c810-42f8-8273-f9759df6ae25": null,
        "862605de-c67f-4bce-b527-4e5fb6f25162": null,
        "36d141e4-7783-466c-9565-6f90f09de428": "",
        "0d8f2023-4701-41e8-8bd5-92381d787456": "",
        "959c1931-bf85-4587-92ec-8ecaa58b06d5": ""
      }
    }"#;

    #[test]
    fn a_loadout_with_empty_slots_is_accepted() {
        let req: LoadoutCurrentRequest = serde_json::from_str(SWANNE_VS_WARRIOR)
            .expect("the real request body must deserialize");
        assert_eq!(req.equipment_updates.len(), 9, "all nine slots survive");
        let filled = req
            .equipment_updates
            .values()
            .filter(|v| v.is_some())
            .count();
        assert_eq!(filled, 3, "exactly the three equipped items are Some");
        assert_eq!(
            req.equipment_updates
                .values()
                .filter(|v| v.is_none())
                .count(),
            6,
            "the six empty slots are None, however they were spelled"
        );
    }

    #[test]
    fn empty_string_and_null_mean_the_same_thing() {
        let slot_a = "58b6d121-2e23-4fa4-b892-c92ae2e2c4c5"
            .parse::<Uuid>()
            .unwrap();
        let slot_b = "417e79de-c810-42f8-8273-f9759df6ae25"
            .parse::<Uuid>()
            .unwrap();
        let req: LoadoutCurrentRequest = serde_json::from_str(SWANNE_VS_WARRIOR).unwrap();
        assert_eq!(
            req.equipment_updates[&slot_a], None,
            "\"\" is an empty slot"
        );
        assert_eq!(
            req.equipment_updates[&slot_b], None,
            "null is an empty slot"
        );
    }

    #[test]
    fn whitespace_only_is_also_empty() {
        let body = r#"{"equipmentUpdates":{"897a600c-91d6-4449-af09-173da88a907e":"   "}}"#;
        let req: LoadoutCurrentRequest = serde_json::from_str(body).unwrap();
        assert!(req.equipment_updates.values().all(Option::is_none));
    }

    /// The fix must not turn the endpoint into one that accepts anything. A
    /// non-empty value that is not a uuid is still a client bug and still an
    /// error — otherwise this test could not tell a working deserializer from
    /// one that simply dropped every value on the floor.
    #[test]
    fn a_malformed_uuid_is_still_rejected() {
        let body = r#"{"equipmentUpdates":{"897a600c-91d6-4449-af09-173da88a907e":"not-a-uuid"}}"#;
        assert!(serde_json::from_str::<LoadoutCurrentRequest>(body).is_err());
    }

    #[test]
    fn an_absent_field_is_still_an_empty_map() {
        let req: LoadoutCurrentRequest = serde_json::from_str(r#"{}"#).unwrap();
        assert!(req.equipment_updates.is_empty());
    }

    // ── /levelup request attribute after the retail cap ─────────────────────

    fn levelup_req(json: &str) -> LevelupRequest {
        serde_json::from_str(json).expect("levelup request parses")
    }

    #[test]
    fn levelup_still_honors_an_explicit_attribute_before_the_cap() {
        let req = levelup_req(r#"{"attribute":"MAGICKA"}"#);
        assert_eq!(
            requested_levelup_attribute(&req, 49),
            Some(Attribute::Magicka)
        );
    }

    #[test]
    fn levelup_accepts_missing_or_null_attribute_once_it_no_longer_matters() {
        let missing = levelup_req(r#"{}"#);
        let null = levelup_req(r#"{"attribute":null}"#);

        assert_eq!(
            requested_levelup_attribute(&missing, 58),
            Some(Attribute::Stamina),
            "level 58 -> 59 grants no attribute point, so an omitted field is harmless"
        );
        assert_eq!(
            requested_levelup_attribute(&null, 50),
            Some(Attribute::Stamina),
            "level 50 -> 51 is the first post-cap level"
        );
    }

    #[test]
    fn levelup_still_rejects_missing_attribute_while_it_changes_state() {
        let req = levelup_req(r#"{}"#);
        assert_eq!(
            requested_levelup_attribute(&req, 49),
            None,
            "level 49 -> 50 still awards an attribute point"
        );
    }

    // ── /levelup's response shape ────────────────────────────────────────────
    //
    // The serialized body is what the client parses, so these assert on the JSON
    // rather than on the struct: a `skip_serializing_if` that stops working is
    // invisible at the type level.

    /// Tracker #505 (HauDrauf): tiers 1-8 sell at half the retail price.
    /// Ruukoto's captured 1 -> 2 upgrade cost 40 (50,006 -> 49,966); ours is 20.
    #[test]
    fn inventory_upgrade_charges_half_the_retail_gem_price() {
        let mut character = CompleteCharacter {
            inventory_level: 1,
            ..CompleteCharacter::default()
        };
        let mut wallet = wallet_of(&[(GEMS, 50_006), (GOLD, 900)]);

        let cost = apply_inventory_upgrade(&mut character, &mut wallet).expect("affordable");

        assert_eq!(cost, 20);
        assert_eq!(character.inventory_level, 2);
        assert_eq!(wallet.balance(GEMS), 49_986);
        assert_eq!(wallet.balance(GOLD), 900, "gold is untouched");
    }

    /// The retail ladder stays on record: every captured step (Crazybob2k,
    /// Ruukoto, Deathbell) is exactly twice what #505 charges. Reverting #505
    /// means setting tiers 1-8 back to these retail deltas.
    #[test]
    fn inventory_upgrade_is_half_of_every_captured_retail_step() {
        // (from, retail gems before, retail gems after)
        for (from, before, after) in [
            (0u16, 50_074u64, 50_064u64),
            (2, 49_966, 49_886),
            (5, 49_406, 48_766),
            (6, 50_413, 49_133),
            (7, 49_133, 46_573),
        ] {
            let retail = before - after;
            let mut character = CompleteCharacter {
                inventory_level: from,
                ..CompleteCharacter::default()
            };
            let mut wallet = wallet_of(&[(GEMS, before)]);
            let cost = apply_inventory_upgrade(&mut character, &mut wallet).expect("affordable");
            assert_eq!(cost * 2, retail, "step {from} -> {}", from + 1);
            assert_eq!(wallet.balance(GEMS), before - retail / 2);
        }
    }

    #[test]
    fn inventory_upgrade_short_of_gems_refuses_without_mutating() {
        let mut character = CompleteCharacter {
            inventory_level: 7,
            version: 7,
            ..CompleteCharacter::default()
        };
        // Fumo Geist's balance on 2026-11-10: 955 gems; tier 7 -> 8 costs 1,280.
        let mut wallet = wallet_of(&[(GEMS, 955)]);

        assert!(apply_inventory_upgrade(&mut character, &mut wallet).is_err());
        assert_eq!((character.inventory_level, character.version), (7, 7));
        assert_eq!(wallet.balance(GEMS), 955);
    }

    #[test]
    fn inventory_upgrade_stops_at_the_highest_tier_sold() {
        // #469 adds tiers 9-11 at 2,560 gems each (HauDrauf, msg 3077); #505
        // halves tiers 1-8 but keeps these at 2,560.
        let mut character = CompleteCharacter {
            inventory_level: 8,
            ..CompleteCharacter::default()
        };
        let mut wallet = wallet_of(&[(GEMS, 100_000)]);
        for expected in [2_560u64, 2_560, 2_560] {
            assert_eq!(
                apply_inventory_upgrade(&mut character, &mut wallet).unwrap(),
                expected
            );
        }
        assert_eq!(character.inventory_level, 11);
        assert!(apply_inventory_upgrade(&mut character, &mut wallet).is_err());
        assert_eq!(wallet.balance(GEMS), 100_000 - 7_680);
    }

    #[test]
    fn inventory_upgrade_full_ladder_after_505() {
        let mut character = CompleteCharacter::default();
        let mut wallet = wallet_of(&[(GEMS, 100_000)]);
        let mut paid = Vec::new();
        while let Ok(cost) = apply_inventory_upgrade(&mut character, &mut wallet) {
            paid.push(cost);
        }
        assert_eq!(
            paid,
            [5, 20, 40, 80, 160, 320, 640, 1280, 2560, 2560, 2560],
            "tiers 1-8 at half retail, 9-11 unchanged"
        );
    }

    fn wallet_of(pairs: &[(uuid::Uuid, u64)]) -> CompleteWallet {
        CompleteWallet(
            pairs
                .iter()
                .map(|(c, b)| (*c, blades_lib::user_data::WalletEntry { balance: *b }))
                .collect(),
        )
    }

    fn body(wallet: Option<CompleteWallet>) -> serde_json::Value {
        let resp = LevelupResponse {
            character: CompleteCharacterWithIdWithoutData {
                id: uuid::Uuid::nil(),
                character: Default::default(),
            },
            wallet,
            inventory: CompleteInventoryUpdate {
                backpack: Default::default(),
                loadout: Default::default(),
                treasury: Default::default(),
                overflow_treasury: Default::default(),
                backpack_version: 1,
                treasury_version: 1,
            },
        };
        serde_json::to_value(resp).unwrap()
    }

    /// 18 of the 30 captured retail level-ups pay nothing and send no `wallet`
    /// key. Sending an empty array instead is not the same thing: it reads as
    /// "your balances are now these", which for an empty array means zero.
    #[test]
    fn a_level_that_pays_nothing_sends_no_wallet_key() {
        let json = body(credited_wallet(&wallet_of(&[(GOLD, 900), (GEMS, 12)]), &[]));
        assert!(
            json.get("wallet").is_none(),
            "expected no wallet key, got {json}"
        );
        assert!(json.get("character").is_some() && json.get("inventory").is_some());
    }

    /// …and a level that pays sends only what it paid, at its post-credit balance.
    #[test]
    fn a_paying_level_sends_only_the_currency_it_credited() {
        let purse = wallet_of(&[(GOLD, 900), (GEMS, 12)]);
        let json = body(credited_wallet(&purse, &[GEMS]));
        let entries = json["wallet"].as_array().expect("wallet array");
        assert_eq!(
            entries.len(),
            1,
            "one currency, not the whole purse: {json}"
        );
        assert_eq!(entries[0]["currencyId"], GEMS.to_string());
        assert_eq!(entries[0]["balance"], 12);
    }

    fn level_table() -> level_up::LevelUpData {
        let p = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../deploy/static/level_rewards.json");
        let raw = std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{p:?}: {e}"));
        let json: serde_json::Value = serde_json::from_str(&raw).expect("valid level rewards");
        level_up::LevelUpData::from_json(&json)
    }

    fn skill_points_through(data: &level_up::LevelUpData, level: u16) -> u32 {
        (1..=u32::from(level))
            .filter_map(|l| data.get_reward(l).map(|r| r.skill_points))
            .sum()
    }

    #[test]
    fn retail_respec_table_explains_lagorping_and_the_captured_price() {
        let data = level_table();
        assert_eq!(
            skill_points_through(&data, 68),
            179,
            "tracker #281: LagorPing L68 has 179 refundable skill points"
        );
        assert_eq!(
            retail_respec_cost_for_level(&data, 86),
            456,
            "captures 23184->23192 and 31880->31891 each dropped gems by 456"
        );
    }

    #[test]
    fn respec_then_abilities_replays_retails_full_map_sequence() {
        let data = level_table();
        let stale = Uuid::from_u128(1).to_string();
        let kept = Uuid::from_u128(2).to_string();
        let upgraded = Uuid::from_u128(3).to_string();
        let learned_after_reset = serde_json::json!({
            &kept: 1,
            &upgraded: 5,
        });
        let mut character = CompleteCharacter {
            level: 86,
            stamina_attribute_points: 49,
            magicka_attribute_points: 0,
            abilities: serde_json::json!({ &stale: 6, &kept: 1 }),
            equipped_abilities: serde_json::json!({ "0": &stale }),
            version: 500590,
            ..CompleteCharacter::default()
        };
        let mut wallet = wallet_of(&[(GEMS, 59_028), (GOLD, 900)]);

        apply_respec_transaction_at(&mut character, &mut wallet, &data, 25, 24, None)
            .expect("captured respec is affordable");

        assert_eq!(
            (
                character.stamina_attribute_points,
                character.magicka_attribute_points
            ),
            (25, 24)
        );
        assert!(
            character.abilities.is_null(),
            "retail /respec omits the learned map"
        );
        assert!(
            character.equipped_abilities.is_null(),
            "retail /respec omits equipped ability slots"
        );
        assert_eq!(
            wallet.balance(GEMS),
            58_572,
            "post-respec gem balance from capture 23192"
        );

        let response = serde_json::to_value(RespecResponse {
            character: CompleteCharacterWithIdWithoutData {
                id: Uuid::nil(),
                character: character.clone(),
            },
            wallet: wallet_one_currency(&wallet, GEMS),
        })
        .unwrap();
        assert!(
            response["character"].get("abilities").is_none(),
            "{response}"
        );
        assert!(
            response["character"].get("equippedAbilities").is_none(),
            "{response}"
        );
        assert_eq!(response["wallet"].as_array().unwrap().len(), 1);
        assert_eq!(response["wallet"][0]["currencyId"], GEMS.to_string());
        assert_eq!(response["wallet"][0]["balance"], 58_572);

        character_ops::replace_abilities(&mut character, &learned_after_reset);
        assert_eq!(
            character.abilities, learned_after_reset,
            "retail /abilities echoes exactly the full client map after reset"
        );
        assert!(
            character.abilities.get(&stale).is_none(),
            "a full-map save must not re-merge a pre-reset stale ability"
        );
    }

    /// d39 (#480): respec costs exactly 1 Gem at every level, including levels
    /// where retail charged hundreds; 0 Gems is refused untouched.
    #[test]
    fn respec_costs_one_gem_at_every_level() {
        let data = level_table();
        assert_eq!(RESPEC_GEM_PRICE, Some(1));
        for level in [1u16, 10, 44, 45, 86, 100] {
            let mut character = CompleteCharacter {
                level,
                stamina_attribute_points: 43,
                magicka_attribute_points: 0,
                ..CompleteCharacter::default()
            };
            let mut wallet = wallet_of(&[(GEMS, 1)]);
            let paid = apply_respec_transaction(&mut character, &mut wallet, &data, 22, 21)
                .unwrap_or_else(|_| panic!("L{level} respec affordable with 1 Gem"));
            assert_eq!(paid, 1, "L{level} pays 1 Gem");
            assert_eq!(wallet.balance(GEMS), 0, "L{level}");
            assert_eq!(character.stamina_attribute_points, 22);
            assert_eq!(character.magicka_attribute_points, 21);
        }

        let mut character = CompleteCharacter {
            level: 10,
            stamina_attribute_points: 9,
            ..CompleteCharacter::default()
        };
        let before = serde_json::to_value(&character).unwrap();
        let mut wallet = wallet_of(&[(GEMS, 0)]);
        assert!(
            apply_respec_transaction(&mut character, &mut wallet, &data, 5, 4).is_err(),
            "0 Gems cannot pay the 1-Gem respec"
        );
        assert_eq!(serde_json::to_value(&character).unwrap(), before);
    }

    /// Revert switch: `None` restores retail's per-level price.
    #[test]
    fn respec_price_none_is_retail_per_level() {
        let data = level_table();
        assert_eq!(respec_cost(&data, 86, None), 456);
        assert_eq!(respec_cost(&data, 86, Some(1)), 1);
    }

    #[test]
    fn unaffordable_respec_leaves_character_and_wallet_untouched() {
        let data = level_table();
        let learned = Uuid::from_u128(7).to_string();
        let mut character = CompleteCharacter {
            level: 86,
            stamina_attribute_points: 49,
            magicka_attribute_points: 0,
            abilities: serde_json::json!({ &learned: 4 }),
            version: 99,
            ..CompleteCharacter::default()
        };
        let mut wallet = wallet_of(&[(GEMS, 455)]);
        let before_character = character.clone();
        let before_wallet = wallet.clone();

        let err = apply_respec_transaction_at(&mut character, &mut wallet, &data, 25, 24, None)
            .expect_err("one gem short must be refused");

        assert_eq!(
            actix_web::ResponseError::status_code(&err),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            serde_json::to_value(&character).unwrap(),
            serde_json::to_value(&before_character).unwrap()
        );
        assert_eq!(wallet.balance(GEMS), before_wallet.balance(GEMS));
    }

    /// Every refusal is a 400 — the client asked for a level it cannot have, which
    /// is a bad request, not a server fault. A 500 here would make the client
    /// retry forever.
    #[test]
    fn every_levelup_refusal_is_a_client_error() {
        use blades_lib::features::level_up::LevelUpRefusal::*;
        for err in [
            NotEnoughExperience { have: 1, need: 50 },
            AlreadyMaxLevel { level: 100 },
            UnknownLevel { level: 101 },
        ] {
            let api = levelup_refusal(err);
            assert_eq!(
                actix_web::ResponseError::status_code(&api),
                StatusCode::BAD_REQUEST,
                "refusals must not look like server faults"
            );
        }
    }
}

#[cfg(test)]
mod destroy_request_tests_906 {
    use super::*;

    #[test]
    fn the_stackable_half_of_a_discard_is_read() {
        let potion = Uuid::parse_str("42d91529-c88b-4c5b-815b-b55508b4e7ef").unwrap();
        let r: DestroyRequest = serde_json::from_value(serde_json::json!({
            "items": [],
            "stackableItems": { potion.to_string(): 2 }
        }))
        .unwrap();
        assert_eq!(parse_destroy_stackables(&r.stackable_items), vec![(potion, 2)]);
        let r: DestroyRequest = serde_json::from_value(serde_json::json!({
            "stackableItems": [{ "templateId": potion.to_string(), "count": 1 }]
        }))
        .unwrap();
        assert_eq!(parse_destroy_stackables(&r.stackable_items), vec![(potion, 1)]);
        // The old body (instanced items only) still parses and destroys no stackable.
        let r: DestroyRequest = serde_json::from_value(serde_json::json!({ "items": [] })).unwrap();
        assert!(parse_destroy_stackables(&r.stackable_items).is_empty());
    }
}
