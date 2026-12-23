//! Town read + building lifecycle.
//!
//! `GET  /…/characters/{id}/towns/current`                                   — read
//! `POST /…/characters/{id}/towns/current/buildings`                         — place
//! `POST /…/characters/{id}/towns/current/buildings/{bid}/upgrade`           — upgrade
//! `POST /…/characters/{id}/towns/current/buildings/{bid}/complete`          — finish
//! `POST /…/characters/{id}/towns/current/buildings/{bid}/destroy`           — remove
//!
//! In Elder Scrolls: Blades the player rebuilds the town by placing and then
//! upgrading buildings (Smithy/Forge, Alchemy, etc.). Each upgrade costs GOLD +
//! town-resource MATERIALS (Lumber/Limestone/Clay/…) and takes real time; when the
//! timer expires (or the player pays gems to speed it up) the building "completes"
//! to its new level. The faithful cost/time tables were extracted from the APK
//! bundles + prod captures into `building_upgrades.json` and loaded into
//! `app_state.building_upgrades`.
//!
//! The town is stored verbatim as the `town` JSONB column (see [`CharacterDbEntryTown`]).
//! Buildings live under `town.districts[].segments{<segId>}.buildings{<bid>}` as
//! `{id, typeId, styleId, segmentGroupId, level, startIndex, constructionEnd,
//! customized, state}`. We mutate that JSON in place (read-modify-write, mirroring
//! `repair.rs`) and debit the wallet (gold/gems) + backpack stackables (materials).
//!
//! Every failure path is a clean [`BladeApiError`] (400/404/409) — a panic would drop
//! the connection and surface to the player as the reported "network error upgrading
//! smithy".

use std::collections::HashMap;
use std::sync::Arc;

use actix_web::{
    get,
    http::StatusCode,
    post,
    web::{self, Json},
};
// GEMS is only named by the tests since #847 (gem payment goes through
// `missing_resources`).
#[cfg_attr(not(test), allow(unused_imports))]
use blades_lib::economy::{GEMS, GOLD};
use blades_lib::user_data::{
    CompleteCharacter, CompleteCharacterWithIdWithoutData, CompleteInventory,
    CompleteInventoryUpdate, CompleteWallet, InventoryChangeTracker,
};
use diesel::{ExpressionMethods, QueryDsl, SelectableHelper};
use diesel_async::{AsyncConnection, RunQueryDsl, scoped_futures::ScopedFutureExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::{fs::File, io::AsyncReadExt};
use uuid::Uuid;

use crate::{
    BladeApiError, ServerGlobal,
    json_db::JsonDbWrapper,
    models::{CharacterDbEntryTown, CharacterDbEntryTownEconomy},
    session::SessionLookedUpMaybe,
    util::get_only_single_character_and_check_permission,
};

/// Out-of-band service id for town-lifecycle error envelopes (not a real Blades
/// service id; the client pre-checks affordability/level so these rarely fire).
const TOWN_SERVICE_ID: u64 = 9005;
/// Service id reported on prop place/remove errors.
const PROPS_SERVICE_ID: u64 = 9006;

/// Wall-clock milliseconds since the unix epoch. This is a real server — no
/// determinism requirement — so `SystemTime` is fine (a pre-1970 clock, which can't
/// happen, would saturate to 0 rather than panic).
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Serialize)]
struct GetTownResponse {
    town: Value,
}

#[get("/blades.bgs.services/api/game/v1/public/characters/{character_id}/towns/current")]
pub async fn get_town(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
) -> Result<Json<GetTownResponse>, BladeApiError> {
    let character_id = path.into_inner();

    backfill_on_load(&session, app_state.get_ref(), character_id).await;

    // Best-effort personalization: serve the requesting character's OWN captured
    // town when we have one. Any miss (no session, character not found, not owned,
    // or no stored town) falls through to the static default — serving the town
    // must never regress the menu/town load into an error.
    if let Some(mut town) = load_personal_town(&session, &app_state, character_id).await {
        // `backfill_on_load` already persisted this; repeat it on the copy we
        // serve so a failed write cannot hand the client the #320 lock-out.
        mark_named_town_validated(&mut town);
        assign_generic_shop_npcs(&mut town);
        return Ok(Json(GetTownResponse { town }));
    }

    // Fallback: the static default town (previously the ONLY behaviour). This used
    // to unwrap() every step, so a missing/invalid default_town.json PANICKED the
    // actix worker and the client saw a dropped connection ("Communication/Network
    // error"). Handle each failure as a 500 so the worker survives and logs why.
    let path = app_state.static_data_path.join("default_town.json");

    let mut file = File::open(&path)
        .await
        .map_err(|_e| BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, 3, 0))?;

    let mut content = String::new();

    file.read_to_string(&mut content)
        .await
        .map_err(|_e| BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, 3, 0))?;

    let town = serde_json::from_str(&content)
        .map_err(|_e| BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, 3, 0))?;

    Ok(Json(GetTownResponse { town }))
}

/// Look up the character's stored, ownership-checked town. Returns `None` on any
/// miss (no session / not found / not owned / null town / db error) so the caller
/// falls back to the default town.
async fn load_personal_town(
    session: &SessionLookedUpMaybe,
    app_state: &ServerGlobal,
    character_id: Uuid,
) -> Option<Value> {
    let session = session.get_session_or_error().ok()?;
    let mut conn = app_state.db_pool.get().await.ok()?;
    let rows = {
        use crate::schema::characters::dsl::*;
        characters
            .filter(id.eq(character_id))
            .select(CharacterDbEntryTown::as_select())
            .load(&mut conn)
            .await
            .ok()?
    };
    let entry = get_only_single_character_and_check_permission(rows, &session.session).ok()?;
    match entry.town {
        Some(JsonDbWrapper(v)) if !v.is_null() => Some(v),
        _ => None,
    }
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct TownNameRequest {
    name: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TownNameResponse {
    town: Value,
}

#[post("/blades.bgs.services/api/game/v1/public/characters/{character_id}/towns/current/name")]
pub async fn set_town_name(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
    body: Json<TownNameRequest>,
) -> Result<Json<TownNameResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let user_id = session.session.user_id;
    let character_id = path.into_inner();
    let req = body.into_inner();
    // Retail's rules (crate::town_name): refused before anything is loaded or
    // written, with retail's TOWN 108_50x error rows.
    let name = crate::town_name::validate_town_name(&req.name)
        .map_err(crate::town_name::TownNameRefusal::to_api_error)?
        .to_string();
    let globals: Arc<ServerGlobal> = app_state.get_ref().clone();
    let mut conn = app_state.db_pool.get().await?;

    conn.transaction(move |mut conn| {
        async move {
            let mut entry = load_town_economy(&mut conn, character_id, user_id).await?;
            let mut town = take_town(&mut entry.town, &mut entry.server_state.0, &globals)?;

            name_town(&mut town, &name);

            // Persist the changes
            use crate::schema::characters;
            let town_col = town.clone();
            let mut changeset = entry;
            changeset.town = Some(JsonDbWrapper(town_col.clone()));
            diesel::update(characters::table)
                .filter(characters::id.eq(character_id))
                .set(changeset)
                .execute(&mut conn)
                .await?;

            Ok(Json(TownNameResponse { town: town_col }))
        }
        .scope_boxed()
    })
    .await
}

/// `ProfanityValidator.PROFANITY_BITMASK` in the APK: bit 0 of a town's (or a
/// character's) `validationFlags` says the server accepted the name.
const NAME_VALIDATED: u64 = 1;

/// Give the town its name, as `POST …/towns/current/name` does on retail: the
/// returned town carries the name AND `validationFlags` 1 (both captured
/// responses, 6207 and 62998).
///
/// Report #320: we stored the name and left the flag at the default town's 0.
/// The client's `ProfanityValidator.TownNameNeedsRevalidating` is
/// `HasNamedTown && (validationFlags & 1) == 0`, and the main menu runs that
/// validator before it opens the Arena or the Guilds menu, so a fresh character
/// that named its town was locked out of both with no request ever sent.
pub(crate) fn name_town(town: &mut Value, name: &str) {
    if let Some(obj) = town.as_object_mut() {
        obj.insert("name".to_string(), json!(name));
    }
    mark_named_town_validated(town);
}

/// Set the name-validated bit on a town that has a name, keeping any other
/// bits. Returns whether anything changed.
///
/// An unnamed town is left at 0: that is the state retail served before the
/// player named it (6 of 6 unnamed `GET towns/current` responses in the capture
/// snapshot), while every named one carried 1 (150 of 150). Named-but-0 is a
/// state only our server produced, so healing it on load is the one-time repair
/// for the towns #320 already stranded.
fn mark_named_town_validated(town: &mut Value) -> bool {
    let named = town
        .get("name")
        .and_then(Value::as_str)
        .is_some_and(|name| !name.is_empty());
    if !named {
        return false;
    }
    let flags = town
        .get("validationFlags")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if flags & NAME_VALIDATED != 0 {
        return false;
    }
    match town.as_object_mut() {
        Some(obj) => {
            obj.insert("validationFlags".to_string(), json!(flags | NAME_VALIDATED));
            true
        }
        None => false,
    }
}

/// `npcIndex` 0: the building type's own named keeper (Lond at the Forge).
/// The client's `BuildingNPCsManager.DEFAULT_BUILDING_NPC_INDEX`.
const DEFAULT_SHOP_NPC: u64 = 0;

/// The generic shopkeepers' `npcIndex` range. Retail's 37 second shops (14
/// towns, 2026-06-07 snapshot) used 1 through 20. A town holds at most four
/// (two of each of four shop types, `buildingLimit` 2), so the pool never runs
/// dry.
const GENERIC_SHOP_NPCS: std::ops::RangeInclusive<u64> = 1..=20;

/// The building types with a shopkeeper: Forge (Lond), Enchanter, Alchemist and
/// Workshop. Houses and the Town Hall also carry `npcIndex` on retail, but every
/// one of them holds 0, so only these four have a keeper to duplicate.
const SHOP_TYPES: [&str; 4] = [
    "26fdb92f-a4df-4928-a97b-dee8699af605", // Forge
    "82108d94-ebf7-434f-8623-ca66d7504f27", // EnchantersShop
    "e1dd10fc-8b14-4288-9b23-99b0d58388de", // AlchemistShop
    "b6c023e6-3b81-497f-9c2c-f532ecff3bb2", // WorkShop
];

/// Report #330: give every shop type exactly one named keeper. Returns whether
/// the town changed.
///
/// Until #330 `place_building` dropped the client's `npcIndex`, so every shop
/// built here loaded as index 0 — the type's named NPC — and a second Forge was
/// a second Lond. For each shop type this keeps the named keeper on one shop
/// (one already stored with an explicit 0, else the highest level, else the
/// lowest id) and gives the others a generic keeper the town does not use yet,
/// picked by building id so the choice is stable. Shops missing the key get it
/// written, as retail always sends it. Idempotent: a town in retail's shape is
/// left untouched.
fn assign_generic_shop_npcs(town: &mut Value) -> bool {
    struct Shop {
        id: Uuid,
        ty: &'static str,
        level: u64,
        npc: Option<u64>,
    }
    let shops: Vec<Shop> = town
        .get("districts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|d| d.get("segments").and_then(Value::as_object))
        .flat_map(|segs| segs.values())
        .filter_map(|s| s.get("buildings").and_then(Value::as_object))
        .flat_map(|b| b.values())
        .filter_map(|b| {
            let ty = b.get("typeId").and_then(Value::as_str)?;
            let ty = *SHOP_TYPES.iter().find(|t| **t == ty)?;
            Some(Shop {
                id: b
                    .get("id")
                    .and_then(Value::as_str)
                    .and_then(|s| Uuid::parse_str(s).ok())?,
                ty,
                level: b.get("level").and_then(Value::as_u64).unwrap_or(0),
                npc: b.get("npcIndex").and_then(Value::as_u64),
            })
        })
        .collect();

    let mut free: Vec<u64> = GENERIC_SHOP_NPCS
        .filter(|g| !shops.iter().any(|s| s.npc == Some(*g)))
        .collect();
    let mut assign: Vec<(Uuid, u64)> = vec![];
    for ty in SHOP_TYPES {
        // The client reads a missing index as 0, so keyless shops are named too.
        let mut named: Vec<&Shop> = shops
            .iter()
            .filter(|s| s.ty == ty && s.npc.unwrap_or(DEFAULT_SHOP_NPC) == DEFAULT_SHOP_NPC)
            .collect();
        named.sort_by_key(|s| (s.npc.is_none(), std::cmp::Reverse(s.level), s.id));
        for (i, shop) in named.into_iter().enumerate() {
            if i == 0 {
                if shop.npc.is_none() {
                    assign.push((shop.id, DEFAULT_SHOP_NPC));
                }
            } else if !free.is_empty() {
                let pick = (shop.id.as_u128() % free.len() as u128) as usize;
                assign.push((shop.id, free.remove(pick)));
            }
        }
    }
    for (id, npc) in &assign {
        if let Some(obj) = find_building_mut(town, *id).and_then(Value::as_object_mut) {
            obj.insert("npcIndex".to_string(), json!(npc));
        }
    }
    !assign.is_empty()
}

// ─────────────────────────────────────────────────────────────────────────────
// Cost model (parsed out of the raw `building_upgrades.json` `Value`).
// ─────────────────────────────────────────────────────────────────────────────

/// The faithful cost to build/upgrade one building to a specific level, resolved
/// from `app_state.building_upgrades`.
#[derive(Debug, Clone, PartialEq)]
struct LevelCost {
    gold: u64,
    construction_time_ms: u64,
    /// `(materialTemplateId, quantity)` — base build inputs plus the chosen style's
    /// extra inputs, already merged.
    materials: Vec<(Uuid, u64)>,
    require_town_level: u64,
    max_level: u64,
    prestige: u64,
}

/// Errors from resolving/validating a building operation against the cost table.
#[derive(Debug, Clone, PartialEq)]
enum CostError {
    /// No entry for this building `typeId` in the cost table.
    UnknownBuilding,
    /// No cost row for the requested level (e.g. already at maxLevel, or a level the
    /// APK data doesn't cover).
    NoSuchLevel,
    /// Requested level exceeds the building's `maxLevel`.
    AtMaxLevel,
    /// The town isn't high enough level for this building level yet.
    TownLevelTooLow { need: u64, have: u64 },
    /// The town already holds `_buildingLimit` of this building's family.
    LimitReached,
    /// The placement's sites are taken, or it runs past the group's last site.
    SiteNotFree,
    /// The site group does not offer this building type.
    TypeNotAllowed,
    /// These quests must be completed first (`_requiredQuestIds` /
    /// `_requiredToClearQuestIds`).
    QuestRequired { quests: Vec<Uuid> },
}

impl CostError {
    fn to_api(&self) -> BladeApiError {
        match self {
            // 404: we simply don't know this building — treat as not-found rather
            // than a client error the player could "fix".
            CostError::UnknownBuilding | CostError::NoSuchLevel => {
                BladeApiError::new(StatusCode::NOT_FOUND, TOWN_SERVICE_ID, 1)
            }
            // 409: the request conflicts with the building's current state.
            CostError::AtMaxLevel => BladeApiError::new(StatusCode::CONFLICT, TOWN_SERVICE_ID, 2),
            CostError::TownLevelTooLow { .. } => {
                BladeApiError::new(StatusCode::CONFLICT, TOWN_SERVICE_ID, 3)
            }
            CostError::LimitReached => BladeApiError::new(StatusCode::CONFLICT, TOWN_SERVICE_ID, 7),
            // 400: a request the retail client never sends (town spec S5).
            CostError::SiteNotFree => {
                BladeApiError::new(StatusCode::BAD_REQUEST, TOWN_SERVICE_ID, 8)
            }
            CostError::TypeNotAllowed => {
                BladeApiError::new(StatusCode::BAD_REQUEST, TOWN_SERVICE_ID, 9)
            }
            // 409, like the town-level gate it sits beside (town spec S6).
            CostError::QuestRequired { .. } => {
                BladeApiError::new(StatusCode::CONFLICT, TOWN_SERVICE_ID, 10)
            }
        }
    }
}

/// Look up the cost to bring `type_id` to `target_level` (the "level built toward":
/// `0` = initial placement on an empty lot, `N` = upgrade result). `style_id` picks
/// the per-style extra `styleInputs`; a style not present in the table contributes
/// no extra materials (the building's stored style is often the plain default that
/// carries no style inputs — charge base only rather than fail).
/// Whether this operation CHOOSES the style, and so pays for its materials.
///
/// True when placing a building (you pick the style as you build it) and
/// when changing one. FALSE on a level upgrade: a building already wearing a
/// style does not buy it again, and retail agrees — across 168 captured
/// upgrades, **168 consume a build material and NOT ONE consumes a
/// style-only material**. Style changes are their own action in the corpus
/// (128 captured `…/styles/<id>` posts), which is where that cost lives.
///
/// Charging it per level is what blocked report #160: a level-6 Workshop
/// upgrade wanted 111 of a trim material the upgrade screen never lists,
/// while all three materials it DOES list were covered several times over.
/// The player sees "insufficient materials" and everything they can see is
/// fine.
///
/// The style's GOLD, `requireTownLevel` and `prestigeForLevel` are NOT
/// affected: prestige in particular is a town-capacity number whose removal
/// is documented below to drop a town under its own level threshold.
fn lookup_level_cost(
    building_upgrades: &Value,
    type_id: Uuid,
    target_level: u64,
    style_id: Option<Uuid>,
    charge_style_materials: bool,
) -> Result<LevelCost, CostError> {
    let building = building_upgrades
        .get("buildings")
        .and_then(|b| b.get(type_id.to_string()))
        .ok_or(CostError::UnknownBuilding)?;

    let max_level = building
        .get("maxLevel")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if target_level > max_level {
        return Err(CostError::AtMaxLevel);
    }

    let level = building
        .get("levels")
        .and_then(|l| l.get(target_level.to_string()))
        .ok_or(CostError::NoSuchLevel)?;

    let mut gold = level.get("goldCost").and_then(Value::as_u64).unwrap_or(0);
    let construction_time_ms = level
        .get("constructionTimeMs")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mut require_town_level = level
        .get("requireTownLevel")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mut prestige = level
        .get("prestigeForLevel")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let mut materials: std::collections::HashMap<Uuid, u64> = std::collections::HashMap::new();
    if let Some(inputs) = level.get("buildInputs").and_then(Value::as_object) {
        for (k, v) in inputs {
            if let (Ok(id), Some(q)) = (Uuid::parse_str(k), v.as_u64()) {
                *materials.entry(id).or_insert(0) += q;
            }
        }
    }

    // Per-style extra inputs. Only the chosen style's row is charged; an unknown /
    // absent style just adds nothing.
    if let (Some(style), Some(style_inputs)) = (
        style_id,
        level.get("styleInputs").and_then(Value::as_object),
    ) {
        // Get the style data
        if let Some(style_data) = style_inputs.get(&style.to_string()) {
            // A style row is a *surcharge* on top of the level, not a replacement for
            // it: the level carries the build's own price and the style adds the cost
            // of finishing it in Timber / Stone / Castle. Taking the style value
            // instead would price an EnchantersShop level 9 at the 100 gold of its
            // timber trim rather than 412,290, and would lower a town's total
            // available prestige below the level 6 threshold.
            if let Some(style_gold) = style_data.get("goldCost").and_then(Value::as_u64) {
                gold = gold.saturating_add(style_gold);
            }

            // FALLBACK ONLY. Placement and upgrade replace this with the APK's
            // per-style per-level value (`required_town_level`, report #287);
            // it survives for a building/style/level the APK table lacks. Of
            // the three ways to read this table, the max agrees with the APK
            // most often (173 of 218 rows; the style row alone 90, the level
            // row alone 132) and never gates lower than either row.
            if let Some(style_require) = style_data.get("requireTownLevel").and_then(Value::as_u64)
            {
                require_town_level = std::cmp::max(require_town_level, style_require);
            }

            if let Some(style_prestige) = style_data.get("prestigeForLevel").and_then(Value::as_u64)
            {
                prestige = prestige.saturating_add(style_prestige);
            }

            // Add style materials (skip special fields) — only when this
            // operation is the one that chooses the style. See the parameter doc.
            if let Some(row) = style_data.as_object().filter(|_| charge_style_materials) {
                for (k, v) in row {
                    // Skip special fields that we already processed
                    if k == "goldCost" || k == "requireTownLevel" || k == "prestigeForLevel" {
                        continue;
                    }
                    if let (Ok(id), Some(q)) = (Uuid::parse_str(k), v.as_u64()) {
                        *materials.entry(id).or_insert(0) += q;
                    }
                }
            }
        }
    }

    Ok(LevelCost {
        gold,
        construction_time_ms,
        materials: materials.into_iter().collect(),
        require_town_level,
        max_level,
        prestige,
    })
}

/// One numeric field of a style's row at a level in `building_upgrades.json`
/// (`goldCost`, `prestigeForLevel`), `0` when any step is missing.
fn style_field(
    building_upgrades: &Value,
    type_id: Uuid,
    level: u64,
    style_id: Option<Uuid>,
    key: &str,
) -> u64 {
    let Some(style_id) = style_id else { return 0 };
    building_upgrades
        .get("buildings")
        .and_then(|b| b.get(type_id.to_string()))
        .and_then(|b| b.get("levels"))
        .and_then(|l| l.get(level.to_string()))
        .and_then(|l| l.get("styleInputs"))
        .and_then(|s| s.get(style_id.to_string()))
        .and_then(|s| s.get(key))
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

/// The town level needed to bring `type_id` in `style_id` to `level`: the
/// APK's `_styles[style]._levels[level]._requireTownLevel` (report #287), or
/// `fallback` (the old `building_upgrades.json` value, level row maxed with the
/// style row) when the APK table has no row for that building, style or level —
/// or no style is known. The APK value is used as-is, never maxed with the
/// table: the table's level row is just the first style's number (Castle's,
/// for a Workshop), which is what asked 5 of a Timber Workshop.
fn required_town_level(type_id: Uuid, style_id: Option<Uuid>, level: u64, fallback: u64) -> u64 {
    style_id
        .and_then(|style| {
            crate::town_construction::data()
                .building(type_id)?
                .require_town_level(style, level)
        })
        .unwrap_or(fallback)
}

/// Refuse with `TownLevelTooLow` (409, code 3) when `town` is below the gate.
fn check_town_level(cost: &LevelCost, town: &Value) -> Result<(), CostError> {
    let have = town_level(town);
    if have < cost.require_town_level {
        return Err(CostError::TownLevelTooLow {
            need: cost.require_town_level,
            have,
        });
    }
    Ok(())
}

/// The price of PLACING `type_id` in `style_id` in this town (tracker #287).
///
/// The town-level gate is the APK's for the chosen style at level 0 (see
/// [`required_town_level`]). Materials and the style's gold still come from
/// `building_upgrades.json`; the base gold and the timer come from the APK's
/// `constructionGold[n]` / `constructionMs[n]`, n being how many of the
/// building's family the town already holds. The table's level-0 row was one
/// flat price per type, measured off whichever placement a capture happened to
/// catch — a first house priced like a tenth, a first Forge at 15,000 instead
/// of 600.
// The routes go through `quote_place`, which needs the price even when the
// limit is reached; this pairing is what the tests pin.
#[cfg_attr(not(test), allow(dead_code))]
fn placement_cost(
    building_upgrades: &Value,
    town: &Value,
    type_id: Uuid,
    style_id: Uuid,
) -> Result<LevelCost, CostError> {
    check_building_limit(town, type_id)?;
    placement_price(building_upgrades, town, type_id, style_id)
}

/// `LimitReached` when the town already holds `_buildingLimit` of the family.
fn check_building_limit(town: &Value, type_id: Uuid) -> Result<(), CostError> {
    match crate::town_construction::data().building(type_id) {
        Some(spec)
            if crate::town_construction::family_count(town, type_id) >= spec.building_limit =>
        {
            Err(CostError::LimitReached)
        }
        _ => Ok(()),
    }
}

/// [`placement_cost`] without the building-limit refusal: the price the page
/// shows beside a "limit reached" lock.
fn placement_price(
    building_upgrades: &Value,
    town: &Value,
    type_id: Uuid,
    style_id: Uuid,
) -> Result<LevelCost, CostError> {
    let mut cost = lookup_level_cost(building_upgrades, type_id, 0, Some(style_id), true)?;
    cost.require_town_level =
        required_town_level(type_id, Some(style_id), 0, cost.require_town_level);
    if let Some(spec) = crate::town_construction::data().building(type_id) {
        let n = crate::town_construction::family_count(town, type_id);
        if let Some((gold, ms)) = spec.placement(n) {
            cost.gold =
                gold + style_field(building_upgrades, type_id, 0, Some(style_id), "goldCost");
            cost.construction_time_ms = ms;
        }
    }
    Ok(cost)
}

/// The price of upgrading `type_id` (wearing `style_id`) to `target_level`:
/// the APK's `upgradeGold[L]` plus the worn style's gold, over `upgradeMs[L]`.
/// The gate is the APK's for the style the building already wears at
/// `target_level` (see [`required_town_level`]). Materials / max level stay
/// with `building_upgrades.json`, and so does the price of any level the APK
/// has no row for.
fn upgrade_cost(
    building_upgrades: &Value,
    type_id: Uuid,
    target_level: u64,
    style_id: Option<Uuid>,
) -> Result<LevelCost, CostError> {
    // An upgrade does not re-buy the style it is already wearing.
    let mut cost = lookup_level_cost(building_upgrades, type_id, target_level, style_id, false)?;
    cost.require_town_level =
        required_town_level(type_id, style_id, target_level, cost.require_town_level);
    if let Some((gold, ms)) = crate::town_construction::data()
        .building(type_id)
        .and_then(|b| b.upgrade(target_level))
    {
        cost.gold = gold
            + style_field(
                building_upgrades,
                type_id,
                target_level,
                style_id,
                "goldCost",
            );
        cost.construction_time_ms = ms;
    }
    Ok(cost)
}

/// Gold to tear down `type_id` while the town holds `n` of its family, the
/// doomed building included — `destructionGold[n]`. Retail charged exactly this
/// on all 20 captured destroys whose gold delta was not muddied by another
/// payout in the same window (0 for the first house of a family, 25 for one of
/// one, 89 for one of two…). An unknown type costs nothing.
fn destruction_cost(town: &Value, type_id: Uuid) -> u64 {
    crate::town_construction::data()
        .building(type_id)
        .and_then(|b| b.destruction(crate::town_construction::family_count(town, type_id)))
        .unwrap_or(0)
}

/// The price of restyling a level-`level` `type_id` to `style_id`: that
/// style's gold and its `styleInputs` at that level — the style row of
/// `building_upgrades.json`, without the level's own gold or `buildInputs`
/// (the building is already built). Gated like a placement, on the APK's
/// town level for that style at that level; no prestige here (a restyle's
/// town XP is [`prestige_on_style_change`]).
///
/// Retail, town spec S2: every one of the 124 restyles in `town_ops.json`
/// moved gold by exactly this, and every one of the 124 clean restyles in
/// `town_materials.json` (all players) consumed exactly these materials.
/// A style or level the table has no row for costs nothing.
fn restyle_cost(building_upgrades: &Value, type_id: Uuid, level: u64, style_id: Uuid) -> LevelCost {
    let row = building_upgrades
        .get("buildings")
        .and_then(|b| b.get(type_id.to_string()))
        .and_then(|b| b.get("levels"))
        .and_then(|l| l.get(level.to_string()))
        .and_then(|l| l.get("styleInputs"))
        .and_then(|s| s.get(style_id.to_string()))
        .and_then(Value::as_object);
    let num = |k: &str| {
        row.and_then(|r| r.get(k))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    let materials = row
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| Some((Uuid::parse_str(k).ok()?, v.as_u64()?)))
        .filter(|(_, q)| *q > 0)
        .collect();
    LevelCost {
        gold: num("goldCost"),
        construction_time_ms: 0,
        materials,
        require_town_level: required_town_level(
            type_id,
            Some(style_id),
            level,
            num("requireTownLevel"),
        ),
        max_level: 0,
        prestige: 0,
    }
}

/// Refuse a placement the client would never offer (town spec S5): a type the
/// site group does not allow (`_allowedBuildingTypes`), or sites
/// `[start, start + lotSize)` that run past the group's last site or overlap a
/// building standing in that segment, in any state.
///
/// A segment the rules table does not know is checked against its own
/// `lotsCleared` length and its buildings only; a segment the town does not
/// hold is left to [`insert_building`]'s 404. Retail never sent a placement
/// this refuses: 35 of 35 captured placements with the town in view were on
/// free sites, of an allowed type, inside the group.
fn check_placement_site(
    town: &Value,
    segment_group_id: Uuid,
    type_id: Uuid,
    start_index: u64,
) -> Result<(), CostError> {
    let construction = crate::town_construction::data();
    let lot = |t: Uuid| {
        construction
            .building(t)
            .map(|b| b.lot_size)
            .unwrap_or(1)
            .max(1)
    };
    let Some(seg) = town
        .get("districts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find_map(|d| d.get("segments")?.get(segment_group_id.to_string()))
    else {
        return Ok(());
    };
    let capacity = match crate::town_rules::data().site_group(segment_group_id) {
        Some(group) => {
            if !group.allowed_building_types.contains(&type_id) {
                return Err(CostError::TypeNotAllowed);
            }
            Some(group.number_of_sites)
        }
        None => seg
            .get("lotsCleared")
            .and_then(Value::as_array)
            .map(|a| a.len() as u64),
    };
    let end = start_index + lot(type_id);
    if capacity.is_some_and(|c| end > c) {
        return Err(CostError::SiteNotFree);
    }
    let taken = seg
        .get("buildings")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|m| m.values())
        .any(|b| {
            let s = b.get("startIndex").and_then(Value::as_u64).unwrap_or(0);
            let t = b
                .get("typeId")
                .and_then(Value::as_str)
                .and_then(|x| Uuid::parse_str(x).ok());
            let e = s + t.map(lot).unwrap_or(1);
            s < end && start_index < e
        });
    if taken {
        return Err(CostError::SiteNotFree);
    }
    Ok(())
}

/// Refuse with `QuestRequired` (409, code 10) unless every quest in `required`
/// is on the character's `completedQuests` (keyed by the quest's template id
/// for story quests — `quest::completed_quests_key` — the same set the abyss
/// gate reads). Town spec S6: the client locks these rows itself
/// (`GetBuildingLockedStatus` flag `QuestRequired`, `IsBuildingClearable`),
/// and the server took any request. Retail never sent one it would refuse:
/// all 47 captured HalfTimber placements and restyles (the only gated rows)
/// came from a character whose last served `completedQuests` held MQ06.
fn check_quests(required: &[Uuid], completed_quests: &Value) -> Result<(), CostError> {
    let missing: Vec<Uuid> = required
        .iter()
        .copied()
        .filter(|q| completed_quests.get(q.to_string()).is_none())
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(CostError::QuestRequired { quests: missing })
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Quotes: one function per action prices it and lists what stands in its way.
// The POST routes charge `quote.into_cost()`; GET …/prices reports the same
// quote. One source of truth for the client's original-mode price page.
// ─────────────────────────────────────────────────────────────────────────────

/// An action's price and the locks standing in its way, in the order the POST
/// route refuses them (the first lock is the error it returns).
#[derive(Debug, Clone, PartialEq)]
struct Quote {
    cost: LevelCost,
    locks: Vec<CostError>,
}

impl Quote {
    fn new(cost: LevelCost) -> Self {
        Quote {
            cost,
            locks: vec![],
        }
    }

    fn lock(&mut self, check: Result<(), CostError>) {
        if let Err(e) = check {
            self.locks.push(e);
        }
    }

    /// The POST routes' view: the cost, or the first lock as its error.
    fn into_cost(self) -> Result<LevelCost, BladeApiError> {
        match self.locks.into_iter().next() {
            Some(lock) => Err(lock.to_api()),
            None => Ok(self.cost),
        }
    }
}

/// Placing `type_id` in `style_id` on `[start_index, …)` of `segment_group_id`.
fn quote_place(
    building_upgrades: &Value,
    town: &Value,
    completed_quests: &Value,
    type_id: Uuid,
    style_id: Uuid,
    segment_group_id: Uuid,
    start_index: u64,
) -> Result<Quote, CostError> {
    let mut q = Quote::new(placement_price(building_upgrades, town, type_id, style_id)?);
    q.lock(check_building_limit(town, type_id));
    q.lock(check_town_level(&q.cost, town));
    q.lock(check_quests(
        crate::town_rules::data().required_quests(type_id, style_id, 0),
        completed_quests,
    ));
    q.lock(check_placement_site(
        town,
        segment_group_id,
        type_id,
        start_index,
    ));
    Ok(q)
}

/// Upgrading `building_id` one level, in the style it wears.
fn quote_upgrade(
    building_upgrades: &Value,
    town: &Value,
    completed_quests: &Value,
    building_id: Uuid,
) -> Result<Quote, CostError> {
    let (type_id, style_id, level) =
        read_building_facts(town, building_id).ok_or(CostError::UnknownBuilding)?;
    let mut q = Quote::new(upgrade_cost(
        building_upgrades,
        type_id,
        level + 1,
        style_id,
    )?);
    q.lock(check_town_level(&q.cost, town));
    if let Some(style) = style_id {
        q.lock(check_quests(
            crate::town_rules::data().required_quests(type_id, style, level + 1),
            completed_quests,
        ));
    }
    Ok(q)
}

/// Restyling `building_id` to `style_id` at its current level.
fn quote_restyle(
    building_upgrades: &Value,
    town: &Value,
    completed_quests: &Value,
    building_id: Uuid,
    style_id: Uuid,
) -> Result<Quote, CostError> {
    let (type_id, _, level) =
        read_building_facts(town, building_id).ok_or(CostError::UnknownBuilding)?;
    let mut q = Quote::new(restyle_cost(building_upgrades, type_id, level, style_id));
    q.lock(check_town_level(&q.cost, town));
    q.lock(check_quests(
        crate::town_rules::data().required_quests(type_id, style_id, level),
        completed_quests,
    ));
    Ok(q)
}

/// Tearing `building_id` down: [`destruction_cost`] in gold (what
/// [`charge_destruction`] bills), gated on `_requiredToClearQuestIds`.
fn quote_destroy(
    town: &Value,
    completed_quests: &Value,
    building_id: Uuid,
) -> Result<Quote, CostError> {
    let (type_id, _, _) =
        read_building_facts(town, building_id).ok_or(CostError::UnknownBuilding)?;
    let mut q = Quote::new(LevelCost {
        gold: destruction_cost(town, type_id),
        construction_time_ms: 0,
        materials: vec![],
        require_town_level: 0,
        max_level: 0,
        prestige: 0,
    });
    q.lock(check_quests(
        crate::town_rules::data().required_to_clear(type_id),
        completed_quests,
    ));
    Ok(q)
}

// ─────────────────────────────────────────────────────────────────────────────
// Town JSON navigation (buildings live in nested districts/segments).
// ─────────────────────────────────────────────────────────────────────────────

/// The town's current level, from `town.levelInfo.level` (0 if absent).
fn town_level(town: &Value) -> u64 {
    town.get("levelInfo")
        .and_then(|l| l.get("level"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

/// Mutably borrow a building object by its `id`, searching every district/segment.
fn find_building_mut<'a>(town: &'a mut Value, building_id: Uuid) -> Option<&'a mut Value> {
    let bid = building_id.to_string();
    let districts = town.get_mut("districts")?.as_array_mut()?;
    for district in districts {
        let segments = match district.get_mut("segments").and_then(Value::as_object_mut) {
            Some(s) => s,
            None => continue,
        };
        for (_seg_id, seg) in segments.iter_mut() {
            if let Some(buildings) = seg.get_mut("buildings").and_then(Value::as_object_mut) {
                if buildings.contains_key(&bid) {
                    return buildings.get_mut(&bid);
                }
            }
        }
    }
    None
}

/// Immutably borrow a building object by its `id` — the read-only twin of
/// [`find_building_mut`], for pre-scans that must not tangle with the `&mut`.
fn find_building<'a>(town: &'a Value, building_id: Uuid) -> Option<&'a Value> {
    let bid = building_id.to_string();
    let districts = town.get("districts")?.as_array()?;
    for district in districts {
        let segments = match district.get("segments").and_then(Value::as_object) {
            Some(s) => s,
            None => continue,
        };
        for seg in segments.values() {
            if let Some(b) = seg
                .get("buildings")
                .and_then(Value::as_object)
                .and_then(|m| m.get(&bid))
            {
                return Some(b);
            }
        }
    }
    None
}

/// The `typeId`/`styleId`/`level` of a building (read-only pre-scan before the
/// mutable borrow, so cost lookup doesn't tangle with the `&mut` on the town).
fn read_building_facts(town: &Value, building_id: Uuid) -> Option<(Uuid, Option<Uuid>, u64)> {
    let b = find_building(town, building_id)?;
    let type_id = b
        .get("typeId")
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok())?;
    let style_id = b
        .get("styleId")
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok());
    let level = b.get("level").and_then(Value::as_u64).unwrap_or(0);
    Some((type_id, style_id, level))
}

/// How much of a building's construction timer is still to run, in milliseconds, as
/// of `now`. `constructionEnd` is stored as epoch MILLISECONDS (see
/// [`apply_upgrade_transition`]); an absent, zero or already-past value gives `0`.
///
/// This is the ONLY input to the speed-up price. The client sends `speedUp: true`
/// and nothing else — never a cost — so the price is derived server-side from stored
/// state and a client cannot name its own.
fn remaining_construction_ms(town: &Value, building_id: Uuid, now: u64) -> i64 {
    let end = find_building(town, building_id)
        .and_then(|b| b.get("constructionEnd"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    (end as i64) - (now as i64)
}

// ─────────────────────────────────────────────────────────────────────────────
// Shared debit: charge a `LevelCost` against the wallet + backpack.
// ─────────────────────────────────────────────────────────────────────────────

/// Charge one building operation's cost. Two-phase (verify-then-debit) so a
/// partially-affordable cost never leaves the wallet/backpack half-charged.
///
/// `gems_payment` is retail's "spend gems on the missing resources" (tracker
/// #847): the player's own gold and materials are used first and ONLY the
/// shortfall is bought with gems, priced per unit by the client's
/// `IngredientValueTable` — the same rule crafting uses
/// ([`blades_lib::economy::missing_resources`]). Retail's gem-paid upgrades
/// prove it, e.g. capture 81496 (Alchemist level 2 = 5 780 + 100 style gold,
/// 93/78/59 materials, 31 of the first held): gold −5 880, the 31 used up, the
/// other two taken in full, gems −62 = the 62 missing units at 1 gem each.
/// We used to bill the whole GOLD price in gems and still demand every
/// material, so a player short of materials could never upgrade with gems.
fn charge_cost(
    cost: &LevelCost,
    gems_payment: bool,
    wallet: &mut CompleteWallet,
    inventory: &mut blades_lib::user_data::CompleteInventory,
    tracker: &mut InventoryChangeTracker,
) -> Result<(), BladeApiError> {
    if gems_payment {
        let mut inputs = Vec::with_capacity(cost.materials.len() + 1);
        inputs.push((GOLD, cost.gold));
        inputs.extend(cost.materials.iter().copied());
        blades_lib::economy::missing_resources::pay_inputs_with_gems(
            &inputs, wallet, inventory, tracker,
        )
        .map_err(|e| match e {
            // Same envelopes as the gold path: 4 = currency, 5 = material.
            blades_lib::economy::EconomyError::InsufficientStackable { .. } => {
                BladeApiError::new(StatusCode::BAD_REQUEST, TOWN_SERVICE_ID, 5)
            }
            _ => BladeApiError::new(StatusCode::BAD_REQUEST, TOWN_SERVICE_ID, 4),
        })?;
        if !cost.materials.is_empty() {
            inventory.backpack_version += 1;
        }
        return Ok(());
    }

    let currency = GOLD;

    // Phase 1: verify affordability (no mutation) so we fail cleanly.
    if wallet.balance(currency) < cost.gold {
        return Err(BladeApiError::new(
            StatusCode::BAD_REQUEST,
            TOWN_SERVICE_ID,
            4,
        ));
    }
    for (mat, qty) in &cost.materials {
        if inventory.backpack.stackable_items.count(*mat) < *qty {
            return Err(BladeApiError::new(
                StatusCode::BAD_REQUEST,
                TOWN_SERVICE_ID,
                5,
            ));
        }
    }

    // Phase 2: commit. Every step was checked above, so these cannot fail.
    wallet
        .debit(currency, cost.gold)
        .map_err(BladeApiError::from_economy)?;
    for (mat, qty) in &cost.materials {
        inventory
            .backpack
            .stackable_items
            .remove(*mat, *qty)
            .map_err(|_have| BladeApiError::new(StatusCode::BAD_REQUEST, TOWN_SERVICE_ID, 5))?;
        tracker.modified_backpack.stackable_items.insert(*mat);
    }
    if !cost.materials.is_empty() {
        inventory.backpack_version += 1;
    }
    Ok(())
}

/// The common `{wallet, inventory, town, validationFlags}` response the client
/// consumes after a build/upgrade/destroy.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TownMutationResponse {
    wallet: CompleteWallet,
    inventory: CompleteInventoryUpdate,
    town: Value,
    validation_flags: u64,
}

// ─────────────────────────────────────────────────────────────────────────────
// 1. UPGRADE — the reported "network error upgrading smithy".
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Deserialize, Debug, Default)]
#[serde(rename_all = "camelCase")]
struct UpgradeRequest {
    #[serde(default)]
    gems_payment: bool,
}

#[post(
    "/blades.bgs.services/api/game/v1/public/characters/{character_id}/towns/current/buildings/{building_id}/upgrade"
)]
pub async fn upgrade_building(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<(Uuid, Uuid)>,
    body: Json<UpgradeRequest>,
) -> Result<Json<TownMutationResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let user_id = session.session.user_id;
    let (character_id, building_id) = path.into_inner();
    let gems_payment = body.into_inner().gems_payment;
    let globals: Arc<ServerGlobal> = app_state.get_ref().clone();
    let mut conn = app_state.db_pool.get().await?;

    conn.transaction(move |mut conn| {
        async move {
            let mut entry = load_town_economy(&mut conn, character_id, user_id).await?;
            let mut town = take_town(&mut entry.town, &mut entry.server_state.0, &globals)?;

            // The cost of the NEXT level, refused on the first lock (town
            // level, quests) — see `quote_upgrade`.
            let cost = quote_upgrade(
                &globals.building_upgrades,
                &town,
                &entry.character.0.completed_quests,
                building_id,
            )
            .map_err(|e| e.to_api())?
            .into_cost()?;
            let target_level = read_building_facts(&town, building_id)
                .map(|(_, _, level)| level + 1)
                .unwrap_or(1);

            // Charge (gold/gems + materials); fails cleanly on insufficient funds.
            let mut tracker = InventoryChangeTracker::default();
            charge_cost(
                &cost,
                gems_payment,
                &mut entry.wallet.0,
                &mut entry.inventory.0,
                &mut tracker,
            )?;

            // Apply the pending upgrade: the building enters UPGRADING with the timer
            // running and the target level set (retail shows the new level while under
            // construction; `complete` just clears the timer/state).
            let building = find_building_mut(&mut town, building_id)
                .ok_or_else(|| BladeApiError::new(StatusCode::NOT_FOUND, TOWN_SERVICE_ID, 1))?;
            apply_upgrade_transition(building, target_level, cost.construction_time_ms, now_ms());

            // No prestige here: retail pays it when the build FINISHES, not when it
            // is ordered. See `prestige_on_complete`.
            finish_town_mutation(&mut conn, entry, town, &tracker).await
        }
        .scope_boxed()
    })
    .await
}

/// Mutate a building object into the "UPGRADING to `target_level`" state with the
/// construction timer set. Pure JSON edit so it's unit-testable without a db.
fn apply_upgrade_transition(
    building: &mut Value,
    target_level: u64,
    construction_time_ms: u64,
    now: u64,
) {
    if let Some(obj) = building.as_object_mut() {
        obj.insert("state".to_string(), json!("UPGRADING"));
        obj.insert("level".to_string(), json!(target_level));
        // Tracker #436: the timer runs at `TIMER_SCALE_PERCENT` of retail's.
        obj.insert(
            "constructionEnd".to_string(),
            json!(now + blades_lib::economy::timer_scale::scale_ms_u64(construction_time_ms)),
        );
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 2. COMPLETE — finalize an in-progress upgrade/construction.
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Deserialize, Debug, Default)]
#[serde(rename_all = "camelCase")]
struct CompleteRequest {
    /// `true` when the player paid gems to finish instantly (the timer hadn't
    /// elapsed). This is BILLED — see [`blades_lib::economy::skip_time`] for the
    /// curve and its provenance. The flag is the only thing the client sends; the
    /// price comes from the stored `constructionEnd`, never from the request.
    #[serde(default)]
    speed_up: bool,
}

/// `complete`'s response.
///
/// Retail's shape depends on the flag. The exact `speedUp:true` transaction from
/// tracker #128 (`capture-599`, id 146126) is the important discriminator:
///
/// ```text
/// speedUp=false → { "town" }
/// speedUp=true  → { "inventory", "town", "wallet" }   // post-deduction
/// ```
///
/// The wallet on the speed-up path is REQUIRED: it is how the client learns the gems
/// left it. The other keys are `Option` so the no-speed-up response is the bare
/// `{town}` retail sends.
///
/// A VENDOR building (Forge, Enchanter, Workshop, Alchemist) adds one key, with or
/// without the flag: `shop: {id, sales: [], revenue: []}` — its merchant restocked
/// (report #287, see [`crate::shop::restock_on_build_complete`]). Retail sent it on
/// 208 of 208 vendor completions and on 0 of 96 completions of anything else.
///
/// We used to send six keys unconditionally, including a `shop` of `{"items": []}`
/// for every building — a shape retail never sends, and one that hands the client
/// an EMPTY stock list. It is dropped, along with the `validationFlags` retail also
/// does not send here (the town object carries its own `validationFlags` field, so
/// nothing is lost).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CompleteResponse {
    /// Always sent — the completed building's new state.
    town: Value,
    /// Post-deduction balance. Speed-up only; the client reads the gem debit here.
    #[serde(skip_serializing_if = "Option::is_none")]
    wallet: Option<CompleteWallet>,
    /// Inventory diff. Speed-up only (empty in practice — gems live in the wallet —
    /// but retail sends the key and the client's parser expects it).
    #[serde(skip_serializing_if = "Option::is_none")]
    inventory: Option<CompleteInventoryUpdate>,
    /// The restocked merchant. Vendor buildings only.
    #[serde(skip_serializing_if = "Option::is_none")]
    shop: Option<crate::shop::BuildCompleteShop>,
    /// The character, only when the town reached a level that stamped a town
    /// level-up offer on it — retail's 10 of 10 such completes, and no other.
    #[serde(skip_serializing_if = "Option::is_none")]
    character: Option<CompleteCharacterWithIdWithoutData>,
}

#[post(
    "/blades.bgs.services/api/game/v1/public/characters/{character_id}/towns/current/buildings/{building_id}/complete"
)]
pub async fn complete_building(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<(Uuid, Uuid)>,
    body: Json<CompleteRequest>,
) -> Result<Json<CompleteResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let user_id = session.session.user_id;
    let (character_id, building_id) = path.into_inner();
    let speed_up = body.into_inner().speed_up;
    let globals: Arc<ServerGlobal> = app_state.get_ref().clone();
    let app_state_clone = globals.clone();
    let mut conn = app_state.db_pool.get().await?;

    conn.transaction(move |mut conn| {
        async move {
            let mut entry = load_town_economy(&mut conn, character_id, user_id).await?;
            let mut town = take_town(&mut entry.town, &mut entry.server_state.0, &app_state_clone)?;

            // A 404 before anything is charged: an unknown building must never cost
            // gems. (`find_building` is the read-only pre-scan; the mutation borrows
            // separately below.)
            if find_building(&town, building_id).is_none() {
                return Err(BladeApiError::new(
                    StatusCode::NOT_FOUND,
                    TOWN_SERVICE_ID,
                    1,
                ));
            }

            // Bill the speed-up BEFORE clearing the timer — the price is a function
            // of the time that is still to run, so the order matters. Insufficient
            // gems fails the whole request (the transaction rolls back and the
            // building stays under construction) rather than completing for free.
            charge_construction_speed_up(
                speed_up,
                globals.skip_time_costs.as_ref(),
                &town,
                building_id,
                now_ms(),
                &mut entry.wallet.0,
            )?;

            // The build is finished, so this is where retail pays its prestige and
            // the town can level. Priced BEFORE the transition: whether this is a
            // placement finishing (which also clears its site) is read off the
            // `BUILDING` state the transition wipes.
            // The town's level lives in `town.levelInfo`, which is the only place
            // retail's wire carries it — a captured character JSON has no
            // `townLevel` key at all.
            let prestige = prestige_on_complete(&globals.building_upgrades, &mut town, building_id);

            let building = find_building_mut(&mut town, building_id)
                .ok_or_else(|| BladeApiError::new(StatusCode::NOT_FOUND, TOWN_SERVICE_ID, 1))?;
            apply_complete_transition(building);

            // A level reached stamps its town level-up offer (d49), and retail
            // then answered with the character beside the town.
            let stamped = prestige > 0
                && level_town_and_stamp_offer(
                    &mut town,
                    prestige,
                    &mut entry.character.0,
                    now_secs(),
                );
            let character = stamped.then(|| CompleteCharacterWithIdWithoutData {
                id: character_id,
                character: entry.character.0.clone(),
            });

            let shop = restock_finished_vendor(
                &town,
                &mut entry.server_state.0.shops,
                building_id,
                now_ms() as i64,
            );

            // No inventory mutation on complete → empty diff, no version bump.
            let tracker = InventoryChangeTracker::default();
            let inventory = entry.inventory.0.generate_client_update(&tracker);
            let wallet = entry.wallet.0.clone();
            {
                use crate::schema::characters;
                let town_col = town.clone();
                let mut changeset = entry;
                changeset.town = Some(JsonDbWrapper(town_col.clone()));
                diesel::update(characters::table)
                    .filter(characters::id.eq(character_id))
                    .set(changeset)
                    .execute(&mut conn)
                    .await?;

                Ok::<_, BladeApiError>(Json(complete_response(
                    speed_up, town_col, wallet, inventory, shop, character,
                )))
            }
        }
        .scope_boxed()
    })
    .await
}

/// A finished VENDOR building restocks its merchant, so the next open rolls the
/// new level's stock and gold (report #287); any other building has no merchant
/// and returns `None`. See [`crate::shop::restock_on_build_complete`].
fn restock_finished_vendor(
    town: &Value,
    shops: &mut HashMap<Uuid, blades_lib::features::merchant::MerchantWindow>,
    building_id: Uuid,
    now: i64,
) -> Option<crate::shop::BuildCompleteShop> {
    let (type_id, _, _) = read_building_facts(town, building_id)?;
    crate::shop::is_vendor_building(type_id)
        .then(|| crate::shop::restock_on_build_complete(shops, building_id, now))
}

/// Bill a `/complete` speed-up against the wallet. The whole billed path minus the
/// database, so tests exercise exactly what the handler runs.
///
/// * `speed_up == false` → nothing is charged, full stop.
/// * no table (static data not pushed yet) → nothing is charged; see
///   [`blades_lib::economy::skip_time::SkipTimeCostTable::from_static`].
/// * timer already elapsed → nothing is charged; the player is not paying to skip
///   time that has already passed.
/// * not enough gems → `400` (the same envelope [`charge_cost`] uses for "you cannot
///   afford this") and the wallet is untouched. It must FAIL: silently skipping the
///   charge would hand out free speed-ups, which is the bug being fixed.
fn charge_construction_speed_up(
    speed_up: bool,
    table: Option<&blades_lib::economy::skip_time::SkipTimeCostTable>,
    town: &Value,
    building_id: Uuid,
    now: u64,
    wallet: &mut CompleteWallet,
) -> Result<Vec<blades_lib::economy::Price>, BladeApiError> {
    if !speed_up {
        return Ok(Vec::new());
    }
    let remaining_ms = remaining_construction_ms(town, building_id, now);
    blades_lib::economy::skip_time::charge_skip_time(table, remaining_ms, wallet)
        .map_err(|_| BladeApiError::new(StatusCode::BAD_REQUEST, TOWN_SERVICE_ID, 4))
}

/// Assemble `/complete`'s response for the retail shape (see [`CompleteResponse`]):
/// `{town}` on a plain completion, `{inventory, town, wallet}` when gems
/// were spent, plus `shop` for a vendor building either way. Split out so the
/// shape is unit-testable without a database.
fn complete_response(
    speed_up: bool,
    town: Value,
    wallet: CompleteWallet,
    inventory: CompleteInventoryUpdate,
    shop: Option<crate::shop::BuildCompleteShop>,
    character: Option<CompleteCharacterWithIdWithoutData>,
) -> CompleteResponse {
    if speed_up {
        CompleteResponse {
            town,
            wallet: Some(wallet),
            inventory: Some(inventory),
            shop,
            character,
        }
    } else {
        CompleteResponse {
            town,
            wallet: None,
            inventory: None,
            shop,
            character,
        }
    }
}

/// The town XP finishing this building pays, from the building's own facts.
///
/// MEASURED across Yumeko's 354 captured town mutations: **only `complete` moves
/// `town.levelInfo.experiencePoints`.** 29 places, 67 upgrades and 23 destroys all
/// moved it by exactly zero; all 67 cleanly-attributable completions moved it by a
/// positive amount, and 70 of the 103 total match
/// `building_upgrades[typeId].levels[level].prestigeForLevel` for the completed
/// building exactly. (The remaining 33 sit inside a build-complete-destroy burst
/// where the partial town payloads cannot say which building a delta belonged to —
/// the fixture flags those and the test skips them rather than this pretending to
/// explain them.)
///
/// We paid at `place`/`upgrade` instead. A player who ordered an upgrade and never
/// finished it still banked its prestige, and could bank it again by destroying and
/// re-placing — the town level ran ahead of the town.
///
/// The level was already bumped when the upgrade was ordered (retail carries the
/// target level through the UPGRADING state), so the level read here is the one
/// being finished, which is the one to charge.
///
/// A PLACEMENT finishing (level 0, or still `BUILDING`) pays more (tracker #287):
/// its level-0 `prestigeForLevel`, PLUS the chosen style's level-0 prestige,
/// PLUS the town-points for every building site it clears for the first time —
/// see [`crate::town_construction::clear_sites_for`], which also marks those
/// sites cleared in `town`. Measured on every retail placement completion:
/// the Town Hall's 525 = 400 + 100 + site 25, a first Forge's 376 = 138 + 88 +
/// 150, houses 324, 386, 449…, and 111 for a house on a site already cleared.
/// We paid the 400 / 125 / 100 alone, so every town was short and its level
/// gates came late. (Retail's Town Hall comes back from this completion at
/// level 1, which is why the fixture test below sees its 525 against a
/// level-1 row; ours is priced here at level 0, then the level-up this
/// completion pays raises it to 1 — see [`sync_town_hall_level`].)
fn prestige_on_complete(building_upgrades: &Value, town: &mut Value, building_id: Uuid) -> u64 {
    let Some((type_id, style_id, level)) = read_building_facts(town, building_id) else {
        return 0;
    };
    let building = find_building(town, building_id);
    let placing = level == 0
        || building
            .and_then(|b| b.get("state"))
            .and_then(Value::as_str)
            == Some("BUILDING");
    if placing {
        let own = lookup_level_cost(building_upgrades, type_id, 0, None, false)
            .map(|c| c.prestige)
            .unwrap_or(0);
        let style = style_field(building_upgrades, type_id, 0, style_id, "prestigeForLevel");
        return own + style + crate::town_construction::clear_sites_for(town, building_id);
    }
    // `style_id: None` on purpose. `lookup_level_cost` ADDS the chosen style's
    // `prestigeForLevel` on top of the level's, and retail does not on an
    // UPGRADE: adding it turns every one of the 70 matching completions into a
    // 10 % overpayment. The style is paid for separately, when it is chosen —
    // see [`prestige_on_style_change`].
    lookup_level_cost(building_upgrades, type_id, level, None, false)
        .map(|c| c.prestige)
        .unwrap_or(0)
}

/// The town XP applying `style_id` to a building grants.
///
/// MEASURED: all 124 captured restyles moved `town.levelInfo.experiencePoints`,
/// and we granted nothing — so a town built the way retail towns were built came
/// out short, and `requireTownLevel` gates upgrades, so the shortfall compounds
/// into buildings the player cannot reach.
///
/// The amount depends only on `(buildingType, level, newStyle)`. It is **not** a
/// difference from the style being replaced: aa133662→1d6696b3 pays 82 and the
/// reverse pays 72, every time, in both directions, and the TownHall's restyles
/// pay the full table value with nothing subtracted. (Retail therefore pays again
/// every time a player flips a style back and forth, which is exactly what the
/// captured player was doing for four minutes straight. We reproduce it: this is
/// a fidelity target, not a design.)
///
/// Where the amount comes from, in order:
///
/// 1. `deploy/static/style_prestige.json` — the measured values (10 combinations).
/// 2. The APK's `_prestigeForStyle` for that style at that level
///    ([`crate::town_construction`]). It equals the measurement on 9 of those 10
///    (the tenth is a TownHall at level 10, measured at its level-9 value), and it
///    is what the client shows the player before they choose.
/// 3. `building_upgrades.json`'s `styleInputs[].prestigeForLevel`, for a building
///    the APK table lacks.
///
/// Step 2 is report #371. Without it every wall and main-gate restyle no capture
/// covered fell through to step 3, and for those types that row is NOT the
/// restyle value: it is the level's prestige PLUS the style's (65 + style on a
/// wall, 115 + style on the main gate) — what *placing* one pays. So a Stone or
/// HalfTimber restyle of the W01 wall paid 147 / 137 while its measured Castle
/// restyle paid 104, and the main gate paid 259 / 242 against Castle's 184:
/// Castle, the dearest style, paid the least — "exactly inverted", as the
/// reporter put it. The APK pays Castle 104 > Stone 82 > HalfTimber 72 on every
/// wall and 184 > 144 > 127 on the gate.
fn prestige_on_style_change(
    building_upgrades: &Value,
    measured: &Value,
    town: &Value,
    building_id: Uuid,
    style_id: Uuid,
) -> u64 {
    let Some((type_id, _, level)) = read_building_facts(town, building_id) else {
        return 0;
    };
    let key = format!("{type_id}/{level}/{style_id}");
    if let Some(v) = measured
        .get("grants")
        .and_then(|g| g.get(&key))
        .and_then(Value::as_u64)
    {
        return v;
    }
    if let Some(v) = crate::town_construction::data()
        .building(type_id)
        .and_then(|b| b.prestige_for_style(style_id, level))
    {
        return v;
    }
    building_upgrades
        .get("buildings")
        .and_then(|b| b.get(type_id.to_string()))
        .and_then(|b| b.get("levels"))
        .and_then(|l| l.get(level.to_string()))
        .and_then(|l| l.get("styleInputs"))
        .and_then(|s| s.get(style_id.to_string()))
        .and_then(|s| s.get("prestigeForLevel"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

/// Finalize a building: clear the timer, back to NORMAL. The `level` was already
/// bumped at `upgrade`/`place` time (retail carries the target level through the
/// UPGRADING state), so completion is purely a state/timer clear.
fn apply_complete_transition(building: &mut Value) {
    if let Some(obj) = building.as_object_mut() {
        obj.insert("state".to_string(), json!("NORMAL"));
        obj.insert("constructionEnd".to_string(), json!(0));
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 3. PLACE — build a new (level-0) building on a segment lot.
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct PlaceRequest {
    building_type: Uuid,
    style_id: Uuid,
    segment_group_id: Uuid,
    #[serde(default)]
    start_index: u64,
    /// The shopkeeper the client chose for this building (report #330). Retail
    /// stores and returns it unchanged; see [`insert_building`].
    #[serde(default)]
    npc_index: Option<u64>,
    #[serde(default)]
    gems_payment: bool,
}

#[post("/blades.bgs.services/api/game/v1/public/characters/{character_id}/towns/current/buildings")]
pub async fn place_building(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
    body: Json<PlaceRequest>,
) -> Result<Json<TownMutationResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let user_id = session.session.user_id;
    let character_id = path.into_inner();
    let req = body.into_inner();
    let globals: Arc<ServerGlobal> = app_state.get_ref().clone();
    let mut conn = app_state.db_pool.get().await?;

    conn.transaction(move |mut conn| {
        async move {
            let mut entry = load_town_economy(&mut conn, character_id, user_id).await?;
            let mut town = take_town(&mut entry.town, &mut entry.server_state.0, &globals)?;

            // Placement is the level-0 build (initial construction on an empty lot).
            // Placement PICKS the style, so it pays for it. The price and timer
            // climb with how many of the family the town already holds.
            // Refused on the first lock: limit, town level, quests, site.
            let cost = quote_place(
                &globals.building_upgrades,
                &town,
                &entry.character.0.completed_quests,
                req.building_type,
                req.style_id,
                req.segment_group_id,
                req.start_index,
            )
            .map_err(|e| e.to_api())?
            .into_cost()?;

            let mut tracker = InventoryChangeTracker::default();
            charge_cost(
                &cost,
                req.gems_payment,
                &mut entry.wallet.0,
                &mut entry.inventory.0,
                &mut tracker,
            )?;

            let new_building_id = Uuid::new_v4();
            insert_building(
                &mut town,
                req.segment_group_id,
                new_building_id,
                req.building_type,
                req.style_id,
                req.start_index,
                req.npc_index.unwrap_or(DEFAULT_SHOP_NPC),
                cost.construction_time_ms,
                now_ms(),
            )
            .ok_or_else(|| BladeApiError::new(StatusCode::NOT_FOUND, TOWN_SERVICE_ID, 6))?;

            // No prestige here: retail pays it when the build FINISHES, not when it
            // is ordered. See `prestige_on_complete`.
            finish_town_mutation(&mut conn, entry, town, &tracker).await
        }
        .scope_boxed()
    })
    .await
}

/// Insert a freshly-placed level-0 building into the segment identified by
/// `segment_group_id`. Returns `None` if that segment isn't in the town (unknown lot).
#[allow(clippy::too_many_arguments)]
fn insert_building(
    town: &mut Value,
    segment_group_id: Uuid,
    building_id: Uuid,
    type_id: Uuid,
    style_id: Uuid,
    start_index: u64,
    npc_index: u64,
    construction_time_ms: u64,
    now: u64,
) -> Option<()> {
    let seg_key = segment_group_id.to_string();
    let districts = town.get_mut("districts")?.as_array_mut()?;
    for district in districts {
        let segments = match district.get_mut("segments").and_then(Value::as_object_mut) {
            Some(s) => s,
            None => continue,
        };
        if let Some(seg) = segments.get_mut(&seg_key) {
            let obj = seg.as_object_mut()?;
            let buildings = obj
                .entry("buildings".to_string())
                .or_insert_with(|| json!({}))
                .as_object_mut()?;
            buildings.insert(
                building_id.to_string(),
                json!({
                    "id": building_id.to_string(),
                    "typeId": type_id.to_string(),
                    "styleId": style_id.to_string(),
                    "segmentGroupId": segment_group_id.to_string(),
                    "level": 0,
                    "startIndex": start_index,
                    // The keeper the client chose, stored as sent: retail echoed
                    // it on 50 of 50 placements (report #330). Dropping it made
                    // every second shop load with the first one's named NPC.
                    "npcIndex": npc_index,
                    // Tracker #436: scaled like an upgrade's timer.
                    "constructionEnd":
                        now + blades_lib::economy::timer_scale::scale_ms_u64(construction_time_ms),
                    "customized": false,
                    // BUILDING, not UPGRADING. Retail distinguishes the two and the
                    // client picks its construction UI from them: all 33 captured
                    // placements are `BUILDING` and all 72 captured upgrades are
                    // `UPGRADING`. We said UPGRADING for both — a brand-new building
                    // claiming to be an upgrade of something.
                    "state": "BUILDING",
                }),
            );
            return Some(());
        }
    }
    None
}

// ─────────────────────────────────────────────────────────────────────────────
// 4. DESTROY — remove a building, charge the APK's destruction gold and give
//    back a share of its construction materials (see `charge_destruction`).
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Deserialize, Debug, Default)]
#[serde(rename_all = "camelCase")]
struct DestroyRequest {
    #[serde(default)]
    gems_payment: bool,
}

#[post(
    "/blades.bgs.services/api/game/v1/public/characters/{character_id}/towns/current/buildings/{building_id}/destroy"
)]
pub async fn destroy_building(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<(Uuid, Uuid)>,
    body: Json<DestroyRequest>,
) -> Result<Json<Value>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let user_id = session.session.user_id;
    let (character_id, building_id) = path.into_inner();
    let gems_payment = body.into_inner().gems_payment;
    let app_state_clone = app_state.clone();
    let mut conn = app_state.db_pool.get().await?;

    conn.transaction(move |mut conn| {
        async move {
            let mut entry = load_town_economy(&mut conn, character_id, user_id).await?;
            let mut town = take_town(&mut entry.town, &mut entry.server_state.0, &app_state_clone)?;

            // 404 for an unknown building; the quest gate before anything moves.
            quote_destroy(&town, &entry.character.0.completed_quests, building_id)
                .map_err(|e| e.to_api())?
                .into_cost()?;
            let mut tracker = InventoryChangeTracker::default();
            charge_destruction(
                &mut town,
                building_id,
                &app_state_clone.building_upgrades,
                draw_refund_fraction(),
                gems_payment,
                &mut entry.wallet.0,
                &mut entry.inventory.0,
                &mut tracker,
            )?;

            let inventory = entry.inventory.0.generate_client_update(&tracker);
            let wallet = entry.wallet.0.clone();

            {
                use crate::schema::characters;
                let town_col = town.clone();
                let mut changeset = entry;
                changeset.town = Some(JsonDbWrapper(town_col.clone()));
                diesel::update(characters::table)
                    .filter(characters::id.eq(character_id))
                    .set(changeset)
                    .execute(&mut conn)
                    .await?;

                // `town` echoes the updated town with a `removedBuilding` marker so
                // the client drops the building from its view.
                let mut town_resp = town_col;
                if let Some(obj) = town_resp.as_object_mut() {
                    obj.insert(
                        "removedBuilding".to_string(),
                        json!(building_id.to_string()),
                    );
                }
                Ok::<_, BladeApiError>(Json(json!({
                    "wallet": wallet,
                    "inventory": inventory,
                    "town": town_resp,
                    "validationFlags": 1,
                })))
            }
        }
        .scope_boxed()
    })
    .await
}

// ─────────────────────────────────────────────────────────────────────────────
// 5. PRICES — a FORK ADDITION, not a retail route.
// ─────────────────────────────────────────────────────────────────────────────

/// `GET …/towns/current/prices` query. `action` is one of `place` (needs
/// `typeId`, `styleId`, `segmentGroupId`, `startIndex`), `upgrade` (needs
/// `buildingId`), `restyle` (`buildingId`, `styleId`) or `destroy`
/// (`buildingId`).
#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct PricesQuery {
    action: String,
    type_id: Option<Uuid>,
    style_id: Option<Uuid>,
    segment_group_id: Option<Uuid>,
    #[serde(default)]
    start_index: u64,
    building_id: Option<Uuid>,
}

/// What one town action costs this character right now, and why it is locked
/// if it is — computed by the same `quote_*` functions the POST routes charge
/// with, so the page cannot show a price the server would not take.
///
/// **Not a retail route.** Retail's client priced every action from its own
/// copy of `BuildingConstructionData` (town spec 4.2). client6's original
/// mode ships no retail price table and shows "price set by the server"; this
/// is where that price comes from. Read-only: nothing is written.
///
/// Response (camelCase): `action`, `gold`, `materials` [{`itemTemplateId`,
/// `quantity`}], `timeMs` (the timer the action would start, scaled as the
/// POST scales it), `prestige` (town XP paid when it completes — a restyle
/// pays at once), `refund` (destroy only: [{`itemTemplateId`, `min`, `max`}]),
/// `affordable` (the POST with `gemsPayment:false` would succeed),
/// `gemsForShortfall` (gems the POST with `gemsPayment:true` would take, or
/// null if it would be refused), `locked` [{`reason`, …}] in the order the POST
/// refuses (`buildingLimitReached`, `townLevelTooLow` {need, have},
/// `questRequired` {questIds}, `siteNotFree`, `typeNotAllowed`).
/// 400 code 11 for a malformed query; 404 for an unknown building / type.
#[get("/blades.bgs.services/api/game/v1/public/characters/{character_id}/towns/current/prices")]
pub async fn get_town_prices(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
    query: web::Query<PricesQuery>,
) -> Result<Json<Value>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let user_id = session.session.user_id;
    let character_id = path.into_inner();
    let globals: Arc<ServerGlobal> = app_state.get_ref().clone();
    let mut conn = app_state.db_pool.get().await?;
    let mut entry = load_town_economy(&mut conn, character_id, user_id).await?;
    let town = take_town(&mut entry.town, &mut entry.server_state.0, &globals)?;
    price_report(
        &globals.building_upgrades,
        &globals.style_prestige,
        &town,
        &entry.character.0.completed_quests,
        &entry.wallet.0,
        &entry.inventory.0,
        &query.into_inner(),
    )
    .map(Json)
}

/// The body of [`get_town_prices`], without the database.
fn price_report(
    building_upgrades: &Value,
    style_prestige: &Value,
    town: &Value,
    completed_quests: &Value,
    wallet: &CompleteWallet,
    inventory: &CompleteInventory,
    q: &PricesQuery,
) -> Result<Value, BladeApiError> {
    let bad = || BladeApiError::new(StatusCode::BAD_REQUEST, TOWN_SERVICE_ID, 11);
    let api = |e: CostError| e.to_api();
    let scaled = |ms: u64| blades_lib::economy::timer_scale::scale_ms_u64(ms);
    let (quote, time_ms, prestige, refund) = match q.action.as_str() {
        "place" => {
            let (ty, style, seg) = (
                q.type_id.ok_or_else(bad)?,
                q.style_id.ok_or_else(bad)?,
                q.segment_group_id.ok_or_else(bad)?,
            );
            let quote = quote_place(
                building_upgrades,
                town,
                completed_quests,
                ty,
                style,
                seg,
                q.start_index,
            )
            .map_err(api)?;
            // What completing it pays: run the completion on a copy.
            let mut sim = town.clone();
            let id = Uuid::nil();
            insert_building(&mut sim, seg, id, ty, style, q.start_index, 0, 0, 0)
                .ok_or_else(|| BladeApiError::new(StatusCode::NOT_FOUND, TOWN_SERVICE_ID, 6))?;
            let prestige = prestige_on_complete(building_upgrades, &mut sim, id);
            let ms = scaled(quote.cost.construction_time_ms);
            (quote, ms, prestige, vec![])
        }
        "upgrade" => {
            let id = q.building_id.ok_or_else(bad)?;
            let quote =
                quote_upgrade(building_upgrades, town, completed_quests, id).map_err(api)?;
            let mut sim = town.clone();
            let level = read_building_facts(&sim, id).map(|f| f.2).unwrap_or(0);
            if let Some(b) = find_building_mut(&mut sim, id) {
                apply_upgrade_transition(b, level + 1, 0, 0);
            }
            let prestige = prestige_on_complete(building_upgrades, &mut sim, id);
            let ms = scaled(quote.cost.construction_time_ms);
            (quote, ms, prestige, vec![])
        }
        "restyle" => {
            let (id, style) = (q.building_id.ok_or_else(bad)?, q.style_id.ok_or_else(bad)?);
            let quote =
                quote_restyle(building_upgrades, town, completed_quests, id, style).map_err(api)?;
            let prestige =
                prestige_on_style_change(building_upgrades, style_prestige, town, id, style);
            (quote, 0, prestige, vec![])
        }
        "destroy" => {
            let id = q.building_id.ok_or_else(bad)?;
            let quote = quote_destroy(town, completed_quests, id).map_err(api)?;
            let ty = read_building_facts(town, id).map(|f| f.0).ok_or_else(bad)?;
            let lo = destruction_refund(building_upgrades, ty, DESTRUCTION_REFUND_MIN);
            let hi = destruction_refund(building_upgrades, ty, DESTRUCTION_REFUND_MAX - 1e-9);
            let refund = hi
                .iter()
                .map(|(item, max)| {
                    let min = lo.iter().find(|(i, _)| i == item).map(|x| x.1).unwrap_or(0);
                    json!({"itemTemplateId": item, "min": min, "max": max})
                })
                .collect();
            (quote, 0, 0, refund)
        }
        _ => return Err(bad()),
    };

    // Affordability: the POST's own charge, on copies.
    let try_charge = |gems: bool| {
        let (mut w, mut i) = (wallet.clone(), inventory.clone());
        charge_cost(
            &quote.cost,
            gems,
            &mut w,
            &mut i,
            &mut InventoryChangeTracker::default(),
        )
        .ok()
        .map(|_| wallet.balance(GEMS).saturating_sub(w.balance(GEMS)))
    };
    let mut materials: Vec<&(Uuid, u64)> = quote.cost.materials.iter().collect();
    materials.sort();
    Ok(json!({
        "action": q.action,
        "gold": quote.cost.gold,
        "materials": materials
            .iter()
            .map(|(item, n)| json!({"itemTemplateId": item, "quantity": n}))
            .collect::<Vec<_>>(),
        "timeMs": time_ms,
        "prestige": prestige,
        "refund": refund,
        "affordable": try_charge(false).is_some(),
        "gemsForShortfall": try_charge(true),
        "locked": quote.locks.iter().map(lock_json).collect::<Vec<_>>(),
    }))
}

fn lock_json(lock: &CostError) -> Value {
    match lock {
        CostError::LimitReached => json!({"reason": "buildingLimitReached"}),
        CostError::TownLevelTooLow { need, have } => {
            json!({"reason": "townLevelTooLow", "need": need, "have": have})
        }
        CostError::QuestRequired { quests } => {
            json!({"reason": "questRequired", "questIds": quests})
        }
        CostError::SiteNotFree => json!({"reason": "siteNotFree"}),
        CostError::TypeNotAllowed => json!({"reason": "typeNotAllowed"}),
        other => json!({"reason": format!("{other:?}")}),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Style endpoints
// ─────────────────────────────────────────────────────────────────────────────

/// The body retail sends with a restyle: `{gemsPayment}` (124 of 124 captured).
#[derive(Deserialize, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct GemsPaymentRequest {
    #[serde(default)]
    gems_payment: bool,
}

/// Apply a cosmetic STYLE to a town building.
///
/// Reported as: upgrading the city wall or crafting armour hangs on the loading
/// screen with no way out but restarting the game (tracker #75). The client was
/// POSTing here and getting a 404 — we served every neighbouring town route
/// (`buildings`, `/upgrade`, `/complete`, `/destroy`) but never this one, so the
/// client sat waiting for a response that never came. It bites on the cosmetic
/// step of a build/upgrade, which is why it looked like an upgrade bug.
///
/// Shape is capture-derived: 128 retail 200s exist for this route (922-5800 B).
/// A retail response echoes the post-transaction `{wallet, inventory, town}` with
/// the building's `styleId` set and `customized: true` — e.g. building
/// `af0a05c7…` coming back with `"styleId":"aa133662…","customized":true`.
///
/// It is charged [`restyle_cost`]: the new style's gold and its `styleInputs`
/// at the building's level, nothing for the level itself. Retail took exactly
/// that on every captured restyle (town spec S2: 124 of 124 gold deltas in
/// `town_ops.json`, 124 of 124 material sets in `town_materials.json`). This
/// handler used to charge nothing, on the belief that retail's wallet was
/// unchanged across the call — it was not, and flipping styles farmed town XP
/// for free. `gemsPayment` bills only the shortfall in gems, as place/upgrade do.
#[post(
    "/blades.bgs.services/api/game/v1/public/characters/{character_id}/towns/current/buildings/{building_id}/styles/{style_id}"
)]
pub async fn set_building_style(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<(Uuid, Uuid, Uuid)>,
    body: Option<Json<GemsPaymentRequest>>,
) -> Result<Json<Value>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let user_id = session.session.user_id;
    let (character_id, building_id, style_id) = path.into_inner();
    let gems_payment = body.map(|b| b.gems_payment).unwrap_or(false);
    let app_state_clone = app_state.clone();
    let mut conn = app_state.db_pool.get().await?;

    conn.transaction(move |mut conn| {
        async move {
            let mut entry = load_town_economy(&mut conn, character_id, user_id).await?;
            let mut town = take_town(&mut entry.town, &mut entry.server_state.0, &app_state_clone)?;

            // 404 on an unknown building — same as `destroy`. Silently succeeding
            // would tell the client a style was applied that the town does not
            // carry, and it would snap back on the next load.
            let cost = quote_restyle(
                &app_state_clone.building_upgrades,
                &town,
                &entry.character.0.completed_quests,
                building_id,
                style_id,
            )
            .map_err(|e| e.to_api())?
            .into_cost()?;
            let mut tracker = InventoryChangeTracker::default();
            charge_cost(
                &cost,
                gems_payment,
                &mut entry.wallet.0,
                &mut entry.inventory.0,
                &mut tracker,
            )?;
            if !apply_building_style(&mut town, building_id, style_id) {
                return Err(BladeApiError::new(
                    StatusCode::NOT_FOUND,
                    TOWN_SERVICE_ID,
                    1,
                ));
            }

            // Retail pays for a restyle. See `prestige_on_style_change`.
            let prestige = prestige_on_style_change(
                &app_state_clone.building_upgrades,
                &app_state_clone.style_prestige,
                &town,
                building_id,
                style_id,
            );
            if prestige > 0 {
                level_town_and_stamp_offer(&mut town, prestige, &mut entry.character.0, now_secs());
            }

            let inventory = entry.inventory.0.generate_client_update(&tracker);
            let wallet = entry.wallet.0.clone();

            {
                use crate::schema::characters;
                let town_col = town.clone();
                let mut changeset = entry;
                changeset.town = Some(JsonDbWrapper(town_col.clone()));
                diesel::update(characters::table)
                    .filter(characters::id.eq(character_id))
                    .set(changeset)
                    .execute(&mut conn)
                    .await?;

                Ok::<_, BladeApiError>(Json(json!({
                    "wallet": wallet,
                    "inventory": inventory,
                    "town": town_col,
                    "validationFlags": 1,
                })))
            }
        }
        .scope_boxed()
    })
    .await
}

/// Set a building's cosmetic `styleId` (and mark it `customized`). `true` if the
/// building was found.
///
/// Split out of the handler for the same reason `remove_building` is: the town
/// JSON walk is where the bugs live, and it is the only part reachable from a test
/// without a database.
fn apply_building_style(town: &mut Value, building_id: Uuid, style_id: Uuid) -> bool {
    let Some(building) = find_building_mut(town, building_id) else {
        return false;
    };
    let Some(obj) = building.as_object_mut() else {
        return false;
    };
    obj.insert("styleId".to_string(), json!(style_id.to_string()));
    // Retail sets this alongside the style; the client reads it to know the
    // building is no longer showing its default appearance.
    obj.insert("customized".to_string(), json!(true));
    true
}

/// `_destructionIngredientsRefundMin` / `…Max` of the client's
/// `BuildingConstructionDataList` (town spec 4.1): a destroy gives back this
/// share of the building's construction materials.
const DESTRUCTION_REFUND_MIN: f64 = 0.05;
const DESTRUCTION_REFUND_MAX: f64 = 0.15;

/// One destroy's refund share, uniform in `[MIN, MAX)`. One draw per destroy,
/// shared by every material (see [`destruction_refund`]).
fn draw_refund_fraction() -> f64 {
    DESTRUCTION_REFUND_MIN
        + (DESTRUCTION_REFUND_MAX - DESTRUCTION_REFUND_MIN) * rand::random::<f64>()
}

/// What destroying a `type_id` gives back at refund share `fraction`:
/// `ceil(q × fraction)` of each of its LEVEL-0 `buildInputs` — whatever level
/// it reached and whatever style it wears.
///
/// Measured, town spec S3 (`town_refunds.json`, 26 clean retail destroys, all
/// players — 23 level-0 House B, 2 level-2 House C, 1 level-2 House A): every
/// destroy is reproduced by one shared fraction in [0.05, 0.15] over the
/// level-0 build inputs, rounded up. The alternatives fail: the level's own
/// inputs (672 lumber at a level-2 house) would give back tens, retail gave
/// 2-4; adding the style inputs with ceil refunds a Castle house's bronze and
/// iron, which retail never listed; rounding to nearest or down cannot make
/// 4 / 3 / 3 out of 24 / 20 / 15. One other rule also fits all 26 —
/// build + style inputs, rounded to nearest, an independent draw per
/// material — but it is ~27 nats less likely on the same data (a shared
/// draw explains why the three amounts always rise and fall together).
/// Which of the two retail used is not provable from the corpus.
fn destruction_refund(building_upgrades: &Value, type_id: Uuid, fraction: f64) -> Vec<(Uuid, u64)> {
    let mut out: Vec<(Uuid, u64)> = building_upgrades
        .get("buildings")
        .and_then(|b| b.get(type_id.to_string()))
        .and_then(|b| b.get("levels"))
        .and_then(|l| l.get("0"))
        .and_then(|l| l.get("buildInputs"))
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| {
            let q = v.as_u64()? as f64;
            // The epsilon keeps 20 × 0.15 from rounding up to 4 on float noise.
            let n = (q * fraction - 1e-9).ceil().max(0.0) as u64;
            Some((Uuid::parse_str(k).ok()?, n))
        })
        .filter(|(_, n)| *n > 0)
        .collect();
    out.sort();
    out
}

/// Tear a building down and bill it: [`destruction_cost`] in gold, priced before
/// the building leaves the count, and give back [`destruction_refund`] at
/// `refund_fraction`. 404 for a building the town does not hold, 400 (nothing
/// removed, nothing debited, nothing refunded) when the wallet cannot cover it.
///
/// `gems_payment` is honoured the way place / upgrade / restyle honour it
/// ([`charge_cost`]): the gold held is used and only the shortfall is billed in
/// gems (town spec S4). No gem-paid destroy was ever captured, so this is the
/// client's one resource check applied to the destruction gold, not a
/// measurement; before, BUY on the missing-gold dialog got a 400.
///
/// Town XP is left alone and so are the site's `lotsCleared` flags: retail's 23
/// captured destroys moved the town's experience by exactly zero, and a site
/// once cleared pays nothing when it is built on again.
fn charge_destruction(
    town: &mut Value,
    building_id: Uuid,
    building_upgrades: &Value,
    refund_fraction: f64,
    gems_payment: bool,
    wallet: &mut CompleteWallet,
    inventory: &mut CompleteInventory,
    tracker: &mut InventoryChangeTracker,
) -> Result<u64, BladeApiError> {
    let Some((type_id, _, _)) = read_building_facts(town, building_id) else {
        return Err(BladeApiError::new(
            StatusCode::NOT_FOUND,
            TOWN_SERVICE_ID,
            1,
        ));
    };
    let gold = destruction_cost(town, type_id);
    let cost = LevelCost {
        gold,
        construction_time_ms: 0,
        materials: vec![],
        require_town_level: 0,
        max_level: 0,
        prestige: 0,
    };
    charge_cost(&cost, gems_payment, wallet, inventory, tracker)?;
    remove_building(town, building_id);
    let refund = destruction_refund(building_upgrades, type_id, refund_fraction);
    credit_materials(inventory, &refund, tracker);
    Ok(gold)
}

/// Add `items` to the backpack and report them as changed.
fn credit_materials(
    inventory: &mut CompleteInventory,
    items: &[(Uuid, u64)],
    tracker: &mut InventoryChangeTracker,
) {
    for (item, n) in items {
        inventory.backpack.stackable_items.add(*item, *n);
        tracker.modified_backpack.stackable_items.insert(*item);
    }
    if !items.is_empty() {
        inventory.backpack_version += 1;
    }
}

/// Remove a building by id from whichever segment holds it. `true` if removed.
fn remove_building(town: &mut Value, building_id: Uuid) -> bool {
    let bid = building_id.to_string();
    let districts = match town.get_mut("districts").and_then(Value::as_array_mut) {
        Some(d) => d,
        None => return false,
    };
    for district in districts {
        let segments = match district.get_mut("segments").and_then(Value::as_object_mut) {
            Some(s) => s,
            None => continue,
        };
        for seg in segments.values_mut() {
            if let Some(buildings) = seg.get_mut("buildings").and_then(Value::as_object_mut) {
                if buildings.remove(&bid).is_some() {
                    return true;
                }
            }
        }
    }
    false
}

// ─────────────────────────────────────────────────────────────────────────────
// Prop related Endpoints.
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Deserialize, Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeletedProp {
    pub prop_id: Uuid,
    pub district_id: Uuid,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct RemovePropsRequest {
    pub deleted_props: Vec<DeletedProp>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemovePropsResponse {
    pub wallet: CompleteWallet,
    pub inventory: CompleteInventoryUpdate,
    pub town: Value,
    pub validation_flags: u64,
    pub removed_count: usize,
    pub failed_props: Vec<String>,
    pub removed_props: Vec<String>,
    pub placed_props: Vec<String>,
    pub success: bool,
}

#[derive(Deserialize, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlacedProp {
    pub anchor_id: Uuid,
    pub decoration_id: Uuid,
    pub district_id: Uuid,
}

#[derive(Deserialize, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlacePropsRequest {
    pub placed_props: Vec<PlacedProp>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlacePropsResponse {
    pub wallet: CompleteWallet,
    pub inventory: CompleteInventoryUpdate,
    pub town: Value,
    pub validation_flags: u64,
    pub placed_count: usize,
    pub failed_props: Vec<String>,
    pub placed_props: Vec<String>,
}

/// POST /api/game/v1/public/characters/{character_id}/towns/current/props/remove
///
/// Remove one or more props from the character's current town.
/// Props are located in districts under `town.districts[].props`.
///
/// The client sends a list of {propId, districtId} pairs to remove.
/// Returns updated wallet, inventory, and town state.
#[post(
    "/blades.bgs.services/api/game/v1/public/characters/{character_id}/towns/current/props/remove"
)]
pub async fn remove_town_props(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
    body: Json<RemovePropsRequest>,
) -> Result<Json<RemovePropsResponse>, BladeApiError> {
    use crate::schema::characters;
    use diesel::update;

    let session = session.get_session_or_error()?;
    let user_id = session.session.user_id;
    let character_id = path.into_inner();
    let req = body.into_inner();
    let app_state_clone = app_state.clone();
    let mut conn = app_state.db_pool.get().await?;

    if req.deleted_props.is_empty() {
        return Err(BladeApiError::new(
            StatusCode::BAD_REQUEST,
            PROPS_SERVICE_ID,
            1,
        ));
    }

    conn.transaction(move |mut conn| {
        async move {
            let mut entry = load_town_economy(&mut conn, character_id, user_id).await?;
            let mut town = take_town(&mut entry.town, &mut entry.server_state.0, &app_state_clone)?;

            // Process prop removals and get decoration IDs removed
            let (removed_count, failed_props, removed_decoration_ids, removed_prop_ids) =
                remove_props_from_town(&mut town, &req.deleted_props);

            // A prop the town doesn't hold refunds nothing, so don't half-apply the
            // batch either: reject the whole request and let the transaction roll
            // back. Crediting a "best effort" for a prop we never found is exactly
            // how a remove endpoint turns into an item printer.
            if !failed_props.is_empty() {
                log::warn!(
                    "character {character_id} asked to remove props not in its town: {failed_props:?}"
                );
                return Err(BladeApiError::new(
                    StatusCode::CONFLICT,
                    PROPS_SERVICE_ID,
                    5,
                ));
            }

            // CREDIT decorations back to inventory. `removed_decoration_ids` is
            // read off the stored props, not off the request body.
            let mut tracker = InventoryChangeTracker::default();
            credit_removed_decorations(
                &mut entry.inventory.0,
                &removed_decoration_ids,
                &mut tracker,
            );

            let inventory = entry.inventory.0.generate_client_update(&tracker);
            let wallet = entry.wallet.0.clone();

            // Add a removedProps marker to the town response (like removedBuilding for buildings)
            let mut town_col = town.clone();
            if let Some(obj) = town_col.as_object_mut() {
                // The client expects the prop IDs that were removed
                obj.insert("removedProps".to_string(), json!(removed_prop_ids));
            }

            let mut changeset = entry;
            changeset.town = Some(JsonDbWrapper(town.clone()));
            update(characters::table)
                .filter(characters::id.eq(character_id))
                .set(changeset)
                .execute(&mut conn)
                .await?;

            Ok(Json(RemovePropsResponse {
                wallet,
                inventory,
                town: town_col,
                validation_flags: 1,
                removed_count,
                failed_props,
                // The ids we actually removed, read off the stored props — not
                // echoed back from the request.
                removed_props: removed_prop_ids,
                placed_props: vec![],
                success: removed_count > 0,
            }))
        }
        .scope_boxed()
    })
    .await
}

/// Remove props from the town JSON structure and track what was removed.
///
/// Returns (removed_count, failed_prop_ids, removed_decoration_ids, removed_prop_ids)
///
/// SECURITY: `removed_decoration_ids` is read off the *stored* prop's `propId`,
/// never off the request. A caller names a prop by its `id` (the placement's own
/// uuid, which the server minted and handed back in the town) and gets back
/// whatever decoration that placement actually consumed. This is what retail
/// does: the captured remove request carries only `{propId, districtId}` and the
/// credited `itemTemplateId` is a different uuid entirely, so the refund cannot
/// be steered by naming a template you'd like to be paid in.
fn remove_props_from_town(
    town: &mut Value,
    props_to_remove: &[DeletedProp],
) -> (usize, Vec<String>, Vec<Uuid>, Vec<String>) {
    let mut removed_count = 0;
    let mut failed_props = Vec::new();
    let mut removed_decoration_ids = Vec::new();
    let mut removed_prop_ids = Vec::new(); // Track the actual prop IDs (id field) that were removed

    let districts = match town.get_mut("districts").and_then(Value::as_array_mut) {
        Some(d) => d,
        None => {
            return (
                0,
                props_to_remove
                    .iter()
                    .map(|p| p.prop_id.to_string())
                    .collect(),
                vec![],
                vec![],
            );
        }
    };

    for deleted_prop in props_to_remove {
        let target_prop_id = deleted_prop.prop_id.to_string();
        let target_district_id = deleted_prop.district_id.to_string();
        let mut found = false;

        for district in districts.iter_mut() {
            let district_id = match district.get("id").and_then(Value::as_str) {
                Some(id) => id,
                None => continue,
            };

            if district_id != target_district_id {
                continue;
            }

            let props = match district.get_mut("props").and_then(Value::as_object_mut) {
                Some(p) => p,
                None => continue,
            };

            // Match on the placement's own `id` ONLY. Matching `propId` as well
            // would let a caller address a placement by the decoration template
            // it holds, which is not how retail addresses one and which makes
            // "which prop did you mean" caller-controlled.
            let prop_key_to_remove = props.iter().find_map(|(key, prop_obj)| {
                prop_obj
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|&id| id == target_prop_id)
                    .map(|_| key.clone())
            });

            if let Some(key) = prop_key_to_remove {
                // Read the refund off the stored prop BEFORE removing it.
                if let Some(prop_obj) = props.get(&key) {
                    // Track the decoration_id (propId field)
                    match prop_obj.get("propId").and_then(Value::as_str) {
                        Some(decoration_id) => match Uuid::parse_str(decoration_id) {
                            Ok(uuid) => removed_decoration_ids.push(uuid),
                            // A stored prop whose propId isn't a uuid is data we
                            // can't refund against. Drop the refund rather than
                            // guess one; losing an item beats minting one.
                            Err(_) => log::warn!(
                                "prop {target_prop_id} stores a non-uuid propId; refunding nothing"
                            ),
                        },
                        None => {
                            log::warn!("prop {target_prop_id} stores no propId; refunding nothing")
                        }
                    }
                    // Track the actual prop ID (id field) - this is what the client sent
                    if let Some(prop_id) = prop_obj.get("id").and_then(Value::as_str) {
                        removed_prop_ids.push(prop_id.to_string());
                    }
                }

                props.remove(&key);
                removed_count += 1;
                found = true;
                break;
            }
        }

        if !found {
            failed_props.push(target_prop_id);
        }
    }

    (
        removed_count,
        failed_props,
        removed_decoration_ids,
        removed_prop_ids,
    )
}

/// Debit one of every decoration the client just placed.
///
/// Decorations are ordinary stackable backpack items and placing one CONSUMES it:
/// the captured retail place response answers with the placed `decorationId` in
/// `inventory.backpack.removedStackableItems`, i.e. the stack it came from went to
/// zero. So a placement by a player who owns none of that decoration is not a
/// warning to log past — it is a request to reject.
///
/// Two-phase like `charge_cost`: verify the whole batch (counting duplicates, so
/// placing three of a decoration you own two of fails) before touching anything,
/// so a rejected request leaves the inventory exactly as it found it.
fn debit_placed_decorations(
    inventory: &mut CompleteInventory,
    decoration_ids: &[Uuid],
    tracker: &mut InventoryChangeTracker,
) -> Result<(), BladeApiError> {
    if decoration_ids.is_empty() {
        return Ok(());
    }

    let mut needed: HashMap<Uuid, u64> = HashMap::new();
    for id in decoration_ids {
        *needed.entry(*id).or_insert(0) += 1;
    }

    // Phase 1: verify ownership (no mutation) so we fail cleanly.
    for (decoration_id, want) in &needed {
        if inventory.backpack.stackable_items.count(*decoration_id) < *want {
            log::warn!(
                "decoration {decoration_id} not owned in sufficient quantity; refusing placement"
            );
            return Err(BladeApiError::new(
                StatusCode::BAD_REQUEST,
                PROPS_SERVICE_ID,
                4,
            ));
        }
    }

    // Phase 2: commit. Every step was checked above, so these cannot fail.
    for (decoration_id, want) in &needed {
        inventory
            .backpack
            .stackable_items
            .remove(*decoration_id, *want)
            .map_err(|_have| BladeApiError::new(StatusCode::BAD_REQUEST, PROPS_SERVICE_ID, 4))?;
        tracker
            .modified_backpack
            .stackable_items
            .insert(*decoration_id);
    }
    inventory.backpack_version += 1;
    Ok(())
}

/// Credit back the decorations the removed props were actually holding.
///
/// `decoration_ids` must come from the stored props (see `remove_props_from_town`),
/// never from the request body.
fn credit_removed_decorations(
    inventory: &mut CompleteInventory,
    decoration_ids: &[Uuid],
    tracker: &mut InventoryChangeTracker,
) {
    if decoration_ids.is_empty() {
        return;
    }
    for decoration_id in decoration_ids {
        inventory.backpack.stackable_items.add(*decoration_id, 1);
        tracker
            .modified_backpack
            .stackable_items
            .insert(*decoration_id);
    }
    inventory.backpack_version += 1;
}

#[post("/blades.bgs.services/api/game/v1/public/characters/{character_id}/towns/current/props")]
pub async fn place_town_props(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
    body: Json<PlacePropsRequest>,
) -> Result<Json<PlacePropsResponse>, BladeApiError> {
    use crate::schema::characters;
    use diesel::update;

    let session = session.get_session_or_error()?;
    let user_id = session.session.user_id;
    let character_id = path.into_inner();
    let req = body.into_inner();
    let app_state_clone = app_state.clone();
    let mut conn = app_state.db_pool.get().await?;

    if req.placed_props.is_empty() {
        return Err(BladeApiError::new(
            StatusCode::BAD_REQUEST,
            PROPS_SERVICE_ID,
            2,
        ));
    }

    conn.transaction(move |mut conn| {
        async move {
            let mut entry = load_town_economy(&mut conn, character_id, user_id).await?;
            let mut town = take_town(&mut entry.town, &mut entry.server_state.0, &app_state_clone)?;

            // Process prop placements and get decoration IDs placed
            let (placed_count, failed_props, placed_decoration_ids) =
                place_props_in_town(&mut town, &req.placed_props);

            // DEBIT the decorations from inventory (placing one consumes it).
            // Fails closed: if the player doesn't own them, the `?` aborts the
            // transaction and neither the town nor the inventory is written.
            let mut tracker = InventoryChangeTracker::default();
            debit_placed_decorations(&mut entry.inventory.0, &placed_decoration_ids, &mut tracker)?;

            let inventory = entry.inventory.0.generate_client_update(&tracker);
            let wallet = entry.wallet.0.clone();

            let town_col = town.clone();
            let mut changeset = entry;
            changeset.town = Some(JsonDbWrapper(town_col.clone()));
            update(characters::table)
                .filter(characters::id.eq(character_id))
                .set(changeset)
                .execute(&mut conn)
                .await?;

            Ok(Json(PlacePropsResponse {
                wallet,
                inventory,
                town: town_col,
                validation_flags: 1,
                placed_count,
                failed_props,
                // Send back what was placed
                placed_props: placed_decoration_ids.iter().map(Uuid::to_string).collect(),
            }))
        }
        .scope_boxed()
    })
    .await
}

/// Place props into the town JSON structure.
///
/// Returns (placed_count, failed_prop_anchor_ids_as_strings, placed_decoration_ids)
///
/// Props are stored in `town.districts[].props` as an object/dictionary.
fn place_props_in_town(
    town: &mut Value,
    props_to_place: &[PlacedProp],
) -> (usize, Vec<String>, Vec<Uuid>) {
    let mut placed_count = 0;
    let mut failed_props = Vec::new();
    let mut placed_decoration_ids = Vec::new(); // Track decoration IDs placed

    let districts = match town.get_mut("districts").and_then(Value::as_array_mut) {
        Some(d) => d,
        None => {
            return (
                0,
                props_to_place
                    .iter()
                    .map(|p| p.anchor_id.to_string())
                    .collect(),
                vec![],
            );
        }
    };

    for placed_prop in props_to_place {
        let anchor_id = placed_prop.anchor_id;
        let decoration_id = placed_prop.decoration_id;
        let district_id = placed_prop.district_id;
        let anchor_id_str = anchor_id.to_string();
        let decoration_id_str = decoration_id.to_string();
        let mut found_district = false;

        for district in districts.iter_mut() {
            let district_id_field = match district.get("id").and_then(Value::as_str) {
                Some(id) => id,
                None => continue,
            };

            if district_id_field != district_id.to_string() {
                continue;
            }

            found_district = true;

            let props = match district.get_mut("props") {
                Some(Value::Object(obj)) => obj,
                _ => {
                    let new_props = serde_json::Map::new();
                    district
                        .as_object_mut()
                        .expect("district must be an object")
                        .insert("props".to_string(), Value::Object(new_props));

                    district
                        .get_mut("props")
                        .and_then(Value::as_object_mut)
                        .expect("props should exist now")
                }
            };

            if props.contains_key(&anchor_id_str) {
                log::warn!(
                    "Prop with anchor_id {} already exists, overwriting",
                    anchor_id_str
                );
            }

            let prop_id = Uuid::new_v4();
            let prop_type = "2a529107-9561-4d23-91a8-becfd7fe76fa";

            let prop_obj = json!({
                "anchorId": anchor_id_str,
                "id": prop_id.to_string(),
                "propId": decoration_id_str,
                "type": prop_type,
            });

            props.insert(anchor_id_str.clone(), prop_obj);
            placed_count += 1;

            // Track the decoration ID that was placed
            placed_decoration_ids.push(decoration_id);
            break;
        }

        if !found_district {
            failed_props.push(anchor_id_str);
        }
    }

    (placed_count, failed_props, placed_decoration_ids)
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod prop_tests {
    use super::*;

    /// A placement's own `id` and the decoration template it holds (`propId`) are
    /// DIFFERENT uuids — that is how `deploy/static/default_town.json` stores them
    /// and how the captured retail remove pair reads: the request names
    /// `propId: 56ae4e9f-…` (the placement) and the response credits
    /// `itemTemplateId: 3fc190cd-…` (the decoration). A fixture that sets the two
    /// equal cannot tell a stored-state refund from a request-echo refund.
    const DECORATION_A: &str = "fa792ef4-4ef2-4f7b-80a9-8e6b6e205374";
    const DECORATION_B: &str = "3fc190cd-c244-43b9-9a78-fcecb0d6860c";
    const DECORATION_C: &str = "7666963f-5769-4c41-aa2d-474c05bd717e";

    fn sample_town_with_props() -> Value {
        json!({
            "levelInfo": { "level": 6 },
            "districts": [
                {
                    "id": "9a12c0d3-218c-4ef2-b78c-b6e3bca60719",
                    "props": {
                        "key1": {
                            "id": "e915e0f4-3f86-41cb-b9e2-1ead10025c06",
                            "propId": DECORATION_A,
                            "districtId": "9a12c0d3-218c-4ef2-b78c-b6e3bca60719",
                            "typeId": "some-prop-type",
                            "x": 10.0,
                            "y": 20.0,
                            "rotation": 45.0
                        },
                        "key2": {
                            "id": "f1234567-89ab-cdef-0123-456789abcdef",
                            "propId": DECORATION_B,
                            "districtId": "9a12c0d3-218c-4ef2-b78c-b6e3bca60719",
                            "typeId": "another-prop",
                            "x": 30.0,
                            "y": 40.0,
                            "rotation": 90.0
                        }
                    }
                },
                {
                    "id": "b2c3d4e5-6789-4abc-8def-0123456789ab",
                    "props": {
                        "key3": {
                            "id": "a9876543-21ab-4def-8123-456789abcdef",
                            "propId": DECORATION_C,
                            "districtId": "b2c3d4e5-6789-4abc-8def-0123456789ab",
                            "typeId": "prop-in-other-district",
                            "x": 50.0,
                            "y": 60.0,
                            "rotation": 0.0
                        }
                    }
                }
            ]
        })
    }

    fn inventory_with(stack: &[(&str, u64)]) -> CompleteInventory {
        use blades_lib::user_data::*;
        let mut inventory = CompleteInventory {
            backpack: Backpack::default(),
            loadout: Loadout::default(),
            treasury: Treasury::default(),
            overflow_treasury: Treasury::default(),
            backpack_version: 41,
            treasury_version: 4,
        };
        for (template, count) in stack {
            inventory
                .backpack
                .stackable_items
                .add(Uuid::parse_str(template).unwrap(), *count);
        }
        inventory
    }

    fn uuid(s: &str) -> Uuid {
        Uuid::parse_str(s).unwrap()
    }

    #[test]
    fn remove_props_removes_specified_props() {
        let mut town = sample_town_with_props();
        let prop_id = Uuid::parse_str("e915e0f4-3f86-41cb-b9e2-1ead10025c06").unwrap();
        let district_id = Uuid::parse_str("9a12c0d3-218c-4ef2-b78c-b6e3bca60719").unwrap();

        let props_to_remove = vec![DeletedProp {
            prop_id,
            district_id,
        }];

        let (removed_count, failed, ..) = remove_props_from_town(&mut town, &props_to_remove);

        assert_eq!(removed_count, 1);
        assert!(failed.is_empty());

        // Verify the prop was removed
        let district = &town["districts"][0];
        let props = district["props"].as_object().unwrap();
        assert_eq!(props.len(), 1);
        assert_eq!(props["key2"]["id"], "f1234567-89ab-cdef-0123-456789abcdef");
    }

    #[test]
    fn remove_props_handles_multiple_props() {
        let mut town = sample_town_with_props();
        let prop1 = Uuid::parse_str("e915e0f4-3f86-41cb-b9e2-1ead10025c06").unwrap();
        let prop2 = Uuid::parse_str("f1234567-89ab-cdef-0123-456789abcdef").unwrap();
        let district_id = Uuid::parse_str("9a12c0d3-218c-4ef2-b78c-b6e3bca60719").unwrap();

        let props_to_remove = vec![
            DeletedProp {
                prop_id: prop1,
                district_id,
            },
            DeletedProp {
                prop_id: prop2,
                district_id,
            },
        ];

        let (removed_count, failed, ..) = remove_props_from_town(&mut town, &props_to_remove);

        assert_eq!(removed_count, 2);
        assert!(failed.is_empty());

        // Verify all props were removed from the district
        let district = &town["districts"][0];
        let props = district["props"].as_object().unwrap();
        assert_eq!(props.len(), 0);
    }

    #[test]
    fn remove_props_reports_failed_removals() {
        let mut town = sample_town_with_props();
        let existing_prop = Uuid::parse_str("e915e0f4-3f86-41cb-b9e2-1ead10025c06").unwrap();
        let non_existing_prop = Uuid::parse_str("00000000-0000-0000-0000-000000000000").unwrap();
        let district_id = Uuid::parse_str("9a12c0d3-218c-4ef2-b78c-b6e3bca60719").unwrap();

        let props_to_remove = vec![
            DeletedProp {
                prop_id: existing_prop,
                district_id,
            },
            DeletedProp {
                prop_id: non_existing_prop,
                district_id,
            },
        ];

        let (removed_count, failed, ..) = remove_props_from_town(&mut town, &props_to_remove);

        assert_eq!(removed_count, 1);
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0], "00000000-0000-0000-0000-000000000000");

        // Verify the existing prop was removed
        let district = &town["districts"][0];
        let props = district["props"].as_object().unwrap();
        assert_eq!(props.len(), 1);
    }

    #[test]
    fn remove_props_handles_district_without_props() {
        let mut town = json!({
            "levelInfo": { "level": 6 },
            "districts": [
                {
                    "id": "9a12c0d3-218c-4ef2-b78c-b6e3bca60719",
                    // No props array
                }
            ]
        });

        let prop_id = Uuid::parse_str("e915e0f4-3f86-41cb-b9e2-1ead10025c06").unwrap();
        let district_id = Uuid::parse_str("9a12c0d3-218c-4ef2-b78c-b6e3bca60719").unwrap();

        let props_to_remove = vec![DeletedProp {
            prop_id,
            district_id,
        }];

        let (removed_count, failed, ..) = remove_props_from_town(&mut town, &props_to_remove);

        assert_eq!(removed_count, 0);
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0], "e915e0f4-3f86-41cb-b9e2-1ead10025c06");
    }

    #[test]
    fn remove_props_handles_wrong_district() {
        let mut town = sample_town_with_props();
        let prop_id = Uuid::parse_str("e915e0f4-3f86-41cb-b9e2-1ead10025c06").unwrap();
        let wrong_district_id = Uuid::parse_str("ffffffff-ffff-ffff-ffff-ffffffffffff").unwrap();

        let props_to_remove = vec![DeletedProp {
            prop_id,
            district_id: wrong_district_id,
        }];

        let (removed_count, failed, ..) = remove_props_from_town(&mut town, &props_to_remove);

        assert_eq!(removed_count, 0);
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0], "e915e0f4-3f86-41cb-b9e2-1ead10025c06");

        // Verify the prop is still there (unchanged)
        let district = &town["districts"][0];
        let props = district["props"].as_object().unwrap();
        assert_eq!(props.len(), 2);
    }

    #[test]
    fn remove_props_handles_empty_request() {
        let mut town = sample_town_with_props();
        let props_to_remove: Vec<DeletedProp> = vec![];

        let (removed_count, failed, ..) = remove_props_from_town(&mut town, &props_to_remove);

        assert_eq!(removed_count, 0);
        assert!(failed.is_empty());

        // Town should be unchanged
        let district = &town["districts"][0];
        let props = district["props"].as_object().unwrap();
        assert_eq!(props.len(), 2);
    }

    #[test]
    fn remove_props_handles_props_in_multiple_districts() {
        let mut town = sample_town_with_props();
        let prop1 = Uuid::parse_str("e915e0f4-3f86-41cb-b9e2-1ead10025c06").unwrap();
        let district1 = Uuid::parse_str("9a12c0d3-218c-4ef2-b78c-b6e3bca60719").unwrap();
        let prop2 = Uuid::parse_str("a9876543-21ab-4def-8123-456789abcdef").unwrap();
        let district2 = Uuid::parse_str("b2c3d4e5-6789-4abc-8def-0123456789ab").unwrap();

        let props_to_remove = vec![
            DeletedProp {
                prop_id: prop1,
                district_id: district1,
            },
            DeletedProp {
                prop_id: prop2,
                district_id: district2,
            },
        ];

        let (removed_count, failed, ..) = remove_props_from_town(&mut town, &props_to_remove);

        assert_eq!(removed_count, 2);
        assert!(failed.is_empty());

        // Verify first district props
        let district = &town["districts"][0];
        let props = district["props"].as_object().unwrap();
        assert_eq!(props.len(), 1); // Only prop2 remains
        assert_eq!(props["key2"]["id"], "f1234567-89ab-cdef-0123-456789abcdef");

        // Verify second district props
        let district2 = &town["districts"][1];
        let props2 = district2["props"].as_object().unwrap();
        assert_eq!(props2.len(), 0);
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Placing DEBITS the decoration, and it fails closed.
    //
    // Captured retail place request/response:
    //   REQ  {"placedProps":[{"anchorId":…,"decorationId":"fa792ef4-…","districtId":…}]}
    //   RESP {"inventory":{"backpack":{"removedStackableItems":["fa792ef4-…"]}}, …}
    // The placed decorationId comes back as a REMOVED stackable, i.e. the stack it
    // was taken from hit zero. Decorations are stackable inventory and placing one
    // spends it.
    // ─────────────────────────────────────────────────────────────────────────

    #[test]
    fn placing_a_decoration_you_own_debits_exactly_one() {
        let mut inventory = inventory_with(&[(DECORATION_A, 3)]);
        let mut tracker = InventoryChangeTracker::default();

        debit_placed_decorations(&mut inventory, &[uuid(DECORATION_A)], &mut tracker).unwrap();

        assert_eq!(
            inventory.backpack.stackable_items.count(uuid(DECORATION_A)),
            2
        );
        assert_eq!(inventory.backpack_version, 42);
    }

    #[test]
    fn placing_a_decoration_you_do_not_own_fails_and_debits_nothing() {
        // Owns B, tries to place A. Before the fix this logged a warning and
        // returned Ok, so the placement stuck and the later remove credited a
        // decoration that had never been paid for.
        let mut inventory = inventory_with(&[(DECORATION_B, 5)]);
        let mut tracker = InventoryChangeTracker::default();

        use actix_web::ResponseError;
        let err = debit_placed_decorations(&mut inventory, &[uuid(DECORATION_A)], &mut tracker)
            .expect_err("placing an unowned decoration must fail");
        assert_eq!(err.status_code(), StatusCode::BAD_REQUEST);

        assert_eq!(
            inventory.backpack.stackable_items.count(uuid(DECORATION_A)),
            0
        );
        assert_eq!(
            inventory.backpack.stackable_items.count(uuid(DECORATION_B)),
            5,
            "a rejected placement must not touch the rest of the backpack"
        );
        assert_eq!(inventory.backpack_version, 41, "version must not move");
        assert!(tracker.modified_backpack.stackable_items.is_empty());
    }

    #[test]
    fn placing_more_copies_than_you_own_fails_and_debits_nothing() {
        // Two of A owned, three placed in one batch. Verifying per-item as we go
        // would debit the first two before failing on the third.
        let mut inventory = inventory_with(&[(DECORATION_A, 2)]);
        let mut tracker = InventoryChangeTracker::default();

        debit_placed_decorations(
            &mut inventory,
            &[uuid(DECORATION_A), uuid(DECORATION_A), uuid(DECORATION_A)],
            &mut tracker,
        )
        .expect_err("placing three of a decoration you own two of must fail");

        assert_eq!(
            inventory.backpack.stackable_items.count(uuid(DECORATION_A)),
            2,
            "the whole batch must roll back, not just the unaffordable tail"
        );
        assert_eq!(inventory.backpack_version, 41);
    }

    #[test]
    fn a_placed_decoration_spent_to_zero_is_reported_as_a_removed_stackable() {
        // Retail response shape: inventory.backpack.removedStackableItems carries
        // the placed decorationId.
        let mut inventory = inventory_with(&[(DECORATION_A, 1)]);
        let mut tracker = InventoryChangeTracker::default();
        debit_placed_decorations(&mut inventory, &[uuid(DECORATION_A)], &mut tracker).unwrap();

        let update = serde_json::to_value(inventory.generate_client_update(&tracker)).unwrap();
        assert_eq!(
            update["backpack"]["removedStackableItems"],
            json!([DECORATION_A])
        );
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Removing REFUNDS from stored state — the anti-mint property.
    //
    // Captured retail remove request/response:
    //   REQ  {"deletedProps":[{"propId":"56ae4e9f-…","districtId":…}]}
    //   RESP {"inventory":{"backpack":{"stackableItems":[
    //           {"itemTemplateId":"3fc190cd-…","count":1}]}},
    //         "town":{"removedProps":["56ae4e9f-…"], …}}
    // The request names a PLACEMENT; the credited itemTemplateId is a different
    // uuid. Retail therefore resolves what to refund from the stored prop. The
    // request body carries no refundable id at all, so it cannot name one.
    // ─────────────────────────────────────────────────────────────────────────

    #[test]
    fn the_refund_is_read_off_the_stored_prop_not_the_request() {
        let mut town = sample_town_with_props();
        // The caller names the placement's own id. It is not a decoration id, and
        // it is not what gets credited.
        let placement_id = uuid("e915e0f4-3f86-41cb-b9e2-1ead10025c06");
        let district_id = uuid("9a12c0d3-218c-4ef2-b78c-b6e3bca60719");

        let (removed_count, failed, refunds, removed_prop_ids) = remove_props_from_town(
            &mut town,
            &[DeletedProp {
                prop_id: placement_id,
                district_id,
            }],
        );

        assert_eq!(removed_count, 1);
        assert!(failed.is_empty());
        assert_eq!(
            refunds,
            vec![uuid(DECORATION_A)],
            "the refund must be the stored propId, not the id the caller sent"
        );
        assert_ne!(
            refunds[0], placement_id,
            "fixture is degenerate if these are equal"
        );
        assert_eq!(removed_prop_ids, vec![placement_id.to_string()]);
    }

    #[test]
    fn naming_a_decoration_template_removes_nothing_and_refunds_nothing() {
        // The mint: ask to remove a "prop" by naming the stackable template you
        // want to be paid in. DECORATION_B really is stored on a prop in this
        // district — as its propId, never as its id — so a lookup that also
        // matched propId would remove that prop and hand back a template the
        // caller chose.
        let mut town = sample_town_with_props();
        let district_id = uuid("9a12c0d3-218c-4ef2-b78c-b6e3bca60719");

        let (removed_count, failed, refunds, removed_prop_ids) = remove_props_from_town(
            &mut town,
            &[DeletedProp {
                prop_id: uuid(DECORATION_B),
                district_id,
            }],
        );

        assert_eq!(removed_count, 0);
        assert_eq!(failed, vec![DECORATION_B.to_string()]);
        assert!(
            refunds.is_empty(),
            "a template id must not name a placement"
        );
        assert!(removed_prop_ids.is_empty());
        // And nothing left the town.
        assert_eq!(town["districts"][0]["props"].as_object().unwrap().len(), 2);
    }

    #[test]
    fn removing_a_prop_the_town_does_not_hold_credits_nothing() {
        let mut town = sample_town_with_props();
        let district_id = uuid("9a12c0d3-218c-4ef2-b78c-b6e3bca60719");

        let (removed_count, failed, refunds, _) = remove_props_from_town(
            &mut town,
            &[DeletedProp {
                prop_id: uuid("00000000-0000-0000-0000-0000000000ff"),
                district_id,
            }],
        );

        assert_eq!(removed_count, 0);
        assert_eq!(failed.len(), 1);
        assert!(refunds.is_empty());

        // And with nothing to refund, the credit path is a no-op on the wallet-side
        // inventory: no item, no version bump.
        let mut inventory = inventory_with(&[(DECORATION_A, 1)]);
        let mut tracker = InventoryChangeTracker::default();
        credit_removed_decorations(&mut inventory, &refunds, &mut tracker);
        assert_eq!(
            inventory.backpack.stackable_items.count(uuid(DECORATION_A)),
            1
        );
        assert_eq!(inventory.backpack_version, 41);
        assert!(tracker.modified_backpack.stackable_items.is_empty());
    }

    #[test]
    fn a_refund_is_reported_with_item_template_id_and_count() {
        // Retail response shape: inventory.backpack.stackableItems carries
        // [{itemTemplateId, count}].
        let mut inventory = inventory_with(&[]);
        let mut tracker = InventoryChangeTracker::default();
        credit_removed_decorations(&mut inventory, &[uuid(DECORATION_B)], &mut tracker);

        assert_eq!(
            inventory.backpack.stackable_items.count(uuid(DECORATION_B)),
            1
        );
        assert_eq!(inventory.backpack_version, 42);

        let update = serde_json::to_value(inventory.generate_client_update(&tracker)).unwrap();
        assert_eq!(
            update["backpack"]["stackableItems"],
            json!([{ "itemTemplateId": DECORATION_B, "count": 1 }])
        );
    }

    #[test]
    fn place_then_remove_is_a_round_trip_not_a_profit() {
        // The end-to-end property: whatever a place/remove cycle names, the player
        // ends with what they started with — never a template they picked.
        let district_id = uuid("9a12c0d3-218c-4ef2-b78c-b6e3bca60719");
        let anchor_id = uuid("5facb057-1c1e-4ae0-9d2a-6f0d3c4b8a11");
        let mut town = sample_town_with_props();
        let mut inventory = inventory_with(&[(DECORATION_A, 1)]);
        let mut tracker = InventoryChangeTracker::default();

        let (_, _, placed) = place_props_in_town(
            &mut town,
            &[PlacedProp {
                anchor_id,
                decoration_id: uuid(DECORATION_A),
                district_id,
            }],
        );
        debit_placed_decorations(&mut inventory, &placed, &mut tracker).unwrap();
        assert_eq!(
            inventory.backpack.stackable_items.count(uuid(DECORATION_A)),
            0
        );

        // Read the server-minted placement id back out of the town, as the client
        // would, and remove it.
        let placement_id = town["districts"][0]["props"][&anchor_id.to_string()]["id"]
            .as_str()
            .unwrap()
            .to_string();
        let (removed_count, failed, refunds, _) = remove_props_from_town(
            &mut town,
            &[DeletedProp {
                prop_id: uuid(&placement_id),
                district_id,
            }],
        );
        assert_eq!(removed_count, 1);
        assert!(failed.is_empty());
        credit_removed_decorations(&mut inventory, &refunds, &mut tracker);

        assert_eq!(
            inventory.backpack.stackable_items.count(uuid(DECORATION_A)),
            1,
            "back to where we started"
        );
        assert_eq!(
            inventory.backpack.stackable_items.count(uuid(DECORATION_B)),
            0,
            "and nothing else was minted along the way"
        );
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Shared db plumbing.
// ─────────────────────────────────────────────────────────────────────────────

/// Load the character's town+wallet+inventory+character row, locked for the
/// read-modify-write and ownership-checked by the `user_id` filter.
pub(crate) async fn load_town_economy(
    conn: &mut diesel_async::AsyncPgConnection,
    character_id: Uuid,
    user_id: Uuid,
) -> Result<CharacterDbEntryTownEconomy, BladeApiError> {
    use crate::schema::characters;
    characters::table
        .filter(characters::id.eq(character_id))
        .filter(characters::user_id.eq(user_id))
        .select(CharacterDbEntryTownEconomy::as_select())
        .for_no_key_update()
        .load(conn)
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| BladeApiError::new(StatusCode::NOT_FOUND, 20000, 2))
}

/// Read `default_town.json`, the town every character without a captured one
/// sees. A missing or invalid file is a 500, never a panic.
pub(crate) fn load_default_town(app_state: &ServerGlobal) -> Result<Value, BladeApiError> {
    default_town_in(&app_state.static_data_path)
}

fn default_town_in(static_data_path: &std::path::Path) -> Result<Value, BladeApiError> {
    let path = static_data_path.join("default_town.json");
    let content = std::fs::read_to_string(&path)
        .map_err(|_e| BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, 3, 0))?;
    serde_json::from_str(&content)
        .map_err(|_e| BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, 3, 0))
}

/// Take the character's town JSON out of the loaded row for in-place mutation.
/// If the character has no captured town (or a null town), create one from the default.
///
/// Takes the row's `town` column and `server_state` rather than a whole row type,
/// so every handler that loads both — the town lifecycle, the global store, the
/// merchants, crafting — heals and backfills the town the same way before it
/// touches it.
pub(crate) fn take_town(
    town_column: &mut Option<JsonDbWrapper<Value>>,
    server_state: &mut blades_lib::server_state::ServerState,
    app_state: &ServerGlobal,
) -> Result<Value, BladeApiError> {
    take_town_with(town_column, server_state, app_state.town_statics())
}

/// The parts of [`ServerGlobal`] that taking and paying a town reads. A handler
/// body that runs on a bare connection — `/complete`, `/objectives`, and their
/// database tests — has these without a whole `ServerGlobal`.
#[derive(Clone, Copy)]
pub(crate) struct TownStatics<'a> {
    pub static_data_path: &'a std::path::Path,
    pub building_upgrades: &'a Value,
    pub static_data: &'a blades_lib::static_data::StaticData,
}

impl ServerGlobal {
    pub(crate) fn town_statics(&self) -> TownStatics<'_> {
        TownStatics {
            static_data_path: &self.static_data_path,
            building_upgrades: &self.building_upgrades,
            static_data: &self.static_data,
        }
    }
}

fn take_town_with(
    town_column: &mut Option<JsonDbWrapper<Value>>,
    server_state: &mut blades_lib::server_state::ServerState,
    statics: TownStatics<'_>,
) -> Result<Value, BladeApiError> {
    let mut town = match town_column.take() {
        Some(JsonDbWrapper(v)) if !v.is_null() => v,
        _ => {
            // No town exists - load from default template
            let town = default_town_in(statics.static_data_path)?;

            // Store it back in the entry so it gets saved
            *town_column = Some(JsonDbWrapper(town.clone()));
            town
        }
    };
    // A town named before #320 was fixed is persisted validated by whichever
    // write comes next, so no response hands the client the stale 0 again.
    mark_named_town_validated(&mut town);
    // A town built before #330 has a second Lond; heal it before the response.
    assign_generic_shop_npcs(&mut town);
    // Before any mutation is priced: a town built under the old rules must have
    // its sites cleared first, or the next completion would number its site
    // points from zero.
    backfill_town_sites_once(server_state, &mut town, statics.building_upgrades);
    // Before this request's own store purchase is counted, so the backfill
    // cannot pay it a second time (#353).
    backfill_store_town_xp_once(server_state, &mut town, |product| {
        crate::global_shop::product_town_xp(statics.static_data, product)
    });
    Ok(town)
}

/// The one-time site backfill (tracker #287), gated on
/// `ServerState::town_sites_backfilled` so it runs once per character. Returns
/// the town XP granted (0 when it already ran or nothing was owed).
///
/// What it pays: for each standing building whose placement has finished and
/// whose site(s) are still uncleared — i.e. built here before sites were
/// tracked — the style's level-0 prestige plus the site points for those sites
/// (numbered after any the district already had cleared), and it clears them.
/// The level is then recomputed from the same thresholds a completion uses; it
/// never goes down. Buildings that were destroyed are gone and cannot be
/// counted, so a town that churned buildings is under-credited by their sites.
fn backfill_town_sites_once(
    state: &mut blades_lib::server_state::ServerState,
    town: &mut Value,
    building_upgrades: &Value,
) -> u64 {
    if state.town_sites_backfilled {
        return 0;
    }
    let grant = crate::town_construction::backfill_sites(town, |type_id, style_id| {
        style_field(building_upgrades, type_id, 0, style_id, "prestigeForLevel")
    });
    if grant > 0 {
        apply_prestige_and_level_up(town, grant);
    }
    state.town_sites_backfilled = true;
    grant
}

/// The one-time store-prestige backfill (tracker #353), gated on
/// `ServerState::store_town_xp_backfilled`. Returns the town XP granted.
///
/// Until #353 a global-store purchase paid no town prestige although retail paid
/// its offer's `townXp` on the spot (11 of 11 measurable retail purchases moved
/// `town.levelInfo.experiencePoints` by exactly that). `globalShopPurchases` is a
/// lifetime count per product written only by our own store, so the prestige
/// those purchases owed is `count x townXp`, summed. `town_xp_of` is the
/// per-purchase value the store pays today ([`crate::global_shop::product_town_xp`]).
fn backfill_store_town_xp_once(
    state: &mut blades_lib::server_state::ServerState,
    town: &mut Value,
    town_xp_of: impl Fn(Uuid) -> u64,
) -> u64 {
    if state.store_town_xp_backfilled {
        return 0;
    }
    let grant = state
        .global_shop_purchases
        .iter()
        .map(|(product, count)| town_xp_of(*product).saturating_mul(*count))
        .fold(0u64, u64::saturating_add);
    if grant > 0 {
        apply_prestige_and_level_up(town, grant);
    }
    state.store_town_xp_backfilled = true;
    grant
}

/// Pay `town_xp` of prestige into the row's town and return the `town` block a
/// response carries — `None`, with nothing touched, when there is nothing to pay.
///
/// Retail answered every reward that paid town XP with the town's new
/// `{levelInfo, name, validationFlags}` beside the usual keys: 14 of 14 store
/// purchases and 14 of 14 quest completions that paid `townXp`, and the one
/// decoration craft collected. Nothing else carried it.
///
/// A level the town reaches stamps its retail town level-up offer on `character`
/// (see [`stamp_town_level_up_offer`]); the caller writes the character back.
pub(crate) fn credit_town_xp(
    town_column: &mut Option<JsonDbWrapper<Value>>,
    server_state: &mut blades_lib::server_state::ServerState,
    character: &mut CompleteCharacter,
    app_state: &ServerGlobal,
    town_xp: u64,
) -> Result<Option<Value>, BladeApiError> {
    credit_town_xp_with(
        town_column,
        server_state,
        character,
        app_state.town_statics(),
        town_xp,
    )
}

/// [`credit_town_xp`] for a handler whose economy row does not carry the town:
/// quest `/complete` and `/objectives`, which pay town XP far less often than
/// they run. The town column is read and written only when there is something
/// to pay, inside the caller's transaction, which already holds the row lock.
/// `server_state` is the caller's own copy — it carries the backfill markers
/// [`take_town`] may set — and the caller writes it back with the rest of its row.
pub(crate) async fn credit_town_xp_in_tx(
    conn: &mut diesel_async::AsyncPgConnection,
    character_id: Uuid,
    server_state: &mut blades_lib::server_state::ServerState,
    character: &mut CompleteCharacter,
    statics: TownStatics<'_>,
    town_xp: u64,
) -> Result<Option<Value>, BladeApiError> {
    if town_xp == 0 {
        return Ok(None);
    }
    use crate::schema::characters;
    let mut town_column: Option<JsonDbWrapper<Value>> = characters::table
        .filter(characters::id.eq(character_id))
        .select(characters::town)
        .first(conn)
        .await?;
    let wire = credit_town_xp_with(&mut town_column, server_state, character, statics, town_xp)?;
    diesel::update(characters::table)
        .filter(characters::id.eq(character_id))
        .set(characters::town.eq(town_column))
        .execute(conn)
        .await?;
    Ok(wire)
}

fn credit_town_xp_with(
    town_column: &mut Option<JsonDbWrapper<Value>>,
    server_state: &mut blades_lib::server_state::ServerState,
    character: &mut CompleteCharacter,
    statics: TownStatics<'_>,
    town_xp: u64,
) -> Result<Option<Value>, BladeApiError> {
    if town_xp == 0 {
        return Ok(None);
    }
    let mut town = take_town_with(town_column, server_state, statics)?;
    level_town_and_stamp_offer(&mut town, town_xp, character, now_secs());
    let wire = town_xp_wire(&town);
    *town_column = Some(JsonDbWrapper(town));
    Ok(Some(wire))
}

/// The `town` block retail returned with a town-XP reward: the level, the name
/// when the town has one, and the validation flags — never the districts.
fn town_xp_wire(town: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for key in ["levelInfo", "name", "validationFlags"] {
        if let Some(v) = town.get(key) {
            out.insert(key.to_string(), v.clone());
        }
    }
    Value::Object(out)
}

/// Run the backfill when the owner loads their town, so the town XP it owes
/// shows up on the first look rather than on the first build, and heal a town
/// named while #320 stood (see [`repair_town_on_load`]). Best-effort: any
/// failure leaves the town as it was, and the next load (or the next mutation,
/// via [`take_town`]) tries again.
async fn backfill_on_load(
    session: &SessionLookedUpMaybe,
    app_state: &Arc<ServerGlobal>,
    character_id: Uuid,
) {
    let Ok(session) = session.get_session_or_error() else {
        return;
    };
    let user_id = session.session.user_id;
    let Ok(mut conn) = app_state.db_pool.get().await else {
        return;
    };
    let globals = app_state.clone();
    let _ = conn
        .transaction(move |conn| {
            async move {
                // Owner-only: `load_town_economy` filters on the session's user,
                // so a visitor's load 404s here and changes nothing.
                let mut entry = load_town_economy(conn, character_id, user_id).await?;
                let Some(JsonDbWrapper(mut town)) = entry.town.take().filter(|t| !t.0.is_null())
                else {
                    // No stored town yet: the default one owes nothing, and
                    // `take_town` will record the marker when it materialises.
                    return Ok(());
                };
                if !repair_town_on_load(
                    &mut entry.server_state.0,
                    &mut town,
                    &globals.building_upgrades,
                    |product| crate::global_shop::product_town_xp(&globals.static_data, product),
                ) {
                    return Ok(());
                }
                use crate::schema::characters;
                entry.town = Some(JsonDbWrapper(town));
                diesel::update(characters::table)
                    .filter(characters::id.eq(character_id))
                    .set(entry)
                    .execute(conn)
                    .await?;
                Ok::<_, BladeApiError>(())
            }
            .scope_boxed()
        })
        .await;
}

/// The repairs the owner's town load applies, in order. Returns whether the
/// town or the marker changed and so must be written back.
///
/// The site backfill runs once per character (its marker); the #320 name
/// repair and the #330 shopkeeper repair are idempotent on their own, so they
/// run on every load and cost nothing once the town is healed. It must not hide behind the backfill marker: every
/// character that already loaded a town has that marker, newmunk included.
fn repair_town_on_load(
    state: &mut blades_lib::server_state::ServerState,
    town: &mut Value,
    building_upgrades: &Value,
    store_town_xp_of: impl Fn(Uuid) -> u64,
) -> bool {
    let mut changed = mark_named_town_validated(town);
    changed |= assign_generic_shop_npcs(town);
    if !state.town_sites_backfilled {
        backfill_town_sites_once(state, town, building_upgrades);
        changed = true;
    }
    if !state.store_town_xp_backfilled {
        backfill_store_town_xp_once(state, town, store_town_xp_of);
        changed = true;
    }
    // Towns levelled here before #522 kept a level-0 hall; idempotent once healed.
    changed |= sync_town_hall_level(town);
    changed
}

/// Wall-clock seconds since the unix epoch, the unit of an offer's `startTime`.
fn now_secs() -> u64 {
    now_ms() / 1000
}

/// [`apply_prestige_and_level_up`], then stamp the town level-up offer of a level
/// the town reached on `character`. `true` when an offer was stamped, which is
/// when retail answered with the `character` beside the town.
fn level_town_and_stamp_offer(
    town: &mut Value,
    prestige: u64,
    character: &mut CompleteCharacter,
    now: u64,
) -> bool {
    let before = town_level(town);
    let after = apply_prestige_and_level_up(town, prestige).max(before);
    stamp_town_level_up_offer(character, before, after, now)
}

/// Stamp retail's town level-up offer on `character.globalShopOffers` when the
/// town went from `old_level` to a higher `new_level` (d49, tracker #473).
///
/// Retail's shape, measured on 10 of 10 captured level-raising `/complete`s:
/// `{globalShopProductId, startTime}` appended, the previous town offer removed,
/// any player level-up offer left in place. Several levels at once stamp only the
/// highest one that has an offer, as one town offer is all retail ever held.
/// `true` when an offer was stamped.
pub(crate) fn stamp_town_level_up_offer(
    character: &mut CompleteCharacter,
    old_level: u64,
    new_level: u64,
    now: u64,
) -> bool {
    let Some(product) = (old_level.saturating_add(1)..=new_level)
        .rev()
        .find_map(crate::global_shop::town_level_up_offer)
    else {
        return false;
    };
    let mut offers: Vec<Value> = character
        .global_shop_offers
        .as_array()
        .cloned()
        .unwrap_or_default();
    offers.retain(|offer| !is_town_offer_entry(offer));
    offers.push(json!({ "globalShopProductId": product, "startTime": now }));
    character.global_shop_offers = Value::Array(offers);
    true
}

/// Whether a `globalShopOffers` entry is a town level-up offer.
pub(crate) fn is_town_offer_entry(offer: &Value) -> bool {
    offer
        .get("globalShopProductId")
        .and_then(Value::as_str)
        .and_then(|id| Uuid::parse_str(id).ok())
        .is_some_and(crate::global_shop::is_town_level_up_offer)
}

/// The Town Hall's building type (`BuildingCategory.CategoryType.TownHall`).
const TOWN_HALL_TYPE_ID: &str = "a6a2de53-d65c-445a-8b55-d2a73c15b635";
/// The Town Hall's `maxLevel` in `building_upgrades.json`; at 10 the APK says
/// "The Town Hall is fully upgraded!".
const TOWN_HALL_MAX_LEVEL: u64 = 10;

/// Raise every standing Town Hall to the town's level, capped at
/// [`TOWN_HALL_MAX_LEVEL`]. `true` when a hall changed.
///
/// Report #522. The client picks the hall's model from this `level` (its
/// description reads "The Town Hall will automatically upgrade as the town
/// itself grows in prestige") and never asks for the upgrade itself: retail's
/// server wrote it. Measured: on every captured retail level-raising
/// `/complete` that carried the hall, the hall's level equalled the town's new
/// level, and all 113 retail towns imported at level 10 hold a level-10 hall.
/// Only raises, and only a hall that has finished being placed (`NORMAL`): a
/// hall still `BUILDING` gets its level when it completes, through the same
/// level-up that completion pays.
fn sync_town_hall_level(town: &mut Value) -> bool {
    let target = town_level(town).min(TOWN_HALL_MAX_LEVEL);
    let Some(districts) = town.get_mut("districts").and_then(Value::as_array_mut) else {
        return false;
    };
    let mut changed = false;
    for segment in districts
        .iter_mut()
        .filter_map(|d| d.get_mut("segments").and_then(Value::as_object_mut))
        .flat_map(|segments| segments.values_mut())
    {
        let Some(buildings) = segment.get_mut("buildings").and_then(Value::as_object_mut) else {
            continue;
        };
        for building in buildings.values_mut() {
            let is_standing_hall = building.get("typeId").and_then(Value::as_str)
                == Some(TOWN_HALL_TYPE_ID)
                && building.get("state").and_then(Value::as_str) == Some("NORMAL");
            let level = building.get("level").and_then(Value::as_u64).unwrap_or(0);
            if is_standing_hall && level < target {
                building["level"] = json!(target);
                changed = true;
            }
        }
    }
    changed
}

/// Apply prestige and check for town level up
fn apply_prestige_and_level_up(town: &mut Value, prestige_to_add: u64) -> u64 {
    // Get or initialize levelInfo
    let level_info_exists = town.get("levelInfo").and_then(Value::as_object).is_some();

    if !level_info_exists {
        // Create levelInfo if it doesn't exist
        if let Some(obj) = town.as_object_mut() {
            obj.insert(
                "levelInfo".to_string(),
                json!({
                    "level": 0,
                    "experiencePoints": 0
                }),
            );
        }
    }

    // Now get mutable access to levelInfo
    let level_info = town
        .get_mut("levelInfo")
        .and_then(Value::as_object_mut)
        .unwrap();

    let current_xp = level_info
        .get("experiencePoints")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let new_xp = current_xp + prestige_to_add;
    level_info.insert("experiencePoints".to_string(), json!(new_xp));

    // Get current level and calculate new level
    let current_level = level_info.get("level").and_then(Value::as_u64).unwrap_or(0);
    let new_level = calculate_town_level(new_xp);

    // Update level if it changed
    if new_level > current_level {
        level_info.insert("level".to_string(), json!(new_level));
    }

    // The hall's stage follows the town (report #522).
    sync_town_hall_level(town);

    new_level
}

/// Prestige thresholds for town levels
const PRESTIGE_THRESHOLDS: &[u64] = &[
    0,     // Level 0
    500,   // Level 1
    2500,  // Level 2
    5000,  // Level 3
    8500,  // Level 4
    13000, // Level 5
    19000, // Level 6
    26500, // Level 7
    35500, // Level 8
    46000, // Level 9
    69500, // Level 10
];

/// Get the maximum town level based on current prestige
fn calculate_town_level(prestige: u64) -> u64 {
    let mut level = 0;
    for (i, &threshold) in PRESTIGE_THRESHOLDS.iter().enumerate() {
        if prestige >= threshold {
            level = i as u64;
        } else {
            break;
        }
    }
    level
}

/// Persist the mutated town + charged wallet/inventory back to the row and build the
/// standard `{wallet, inventory, town, validationFlags}` response. Takes the
/// `tracker` `charge_cost` populated so the inventory diff carries the consumed
/// materials. Consumes the entry (moved into the diesel changeset).
async fn finish_town_mutation(
    conn: &mut diesel_async::AsyncPgConnection,
    entry: CharacterDbEntryTownEconomy,
    town: Value,
    tracker: &InventoryChangeTracker,
) -> Result<Json<TownMutationResponse>, BladeApiError> {
    let inventory = entry.inventory.0.generate_client_update(tracker);
    let wallet = entry.wallet.0.clone();
    let character_id = entry.id;

    use crate::schema::characters;
    let mut changeset = entry;
    changeset.town = Some(JsonDbWrapper(town.clone()));
    diesel::update(characters::table)
        .filter(characters::id.eq(character_id))
        .set(changeset)
        .execute(conn)
        .await?;

    Ok(Json(TownMutationResponse {
        wallet,
        inventory,
        town,
        validation_flags: 1,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_upgrades() -> Value {
        json!({
            "buildings": {
                "26fdb92f-a4df-4928-a97b-dee8699af605": {
                    "editorName": "Forge",
                    "maxLevel": 9,
                    "styleIds": ["c462a43a-0547-4cd0-a755-5c0aff0f74f8"],
                    "levels": {
                        "0": {
                            "goldCost": 15000,
                            "constructionTimeMs": 3604904,
                            "buildInputs": {"e7193116-d761-479b-8a20-5633737977f5": 43},
                            "styleInputs": {},
                            "requireTownLevel": 0
                        },
                        "1": {
                            "goldCost": 1140,
                            "constructionTimeMs": 1199911,
                            "buildInputs": {"e7193116-d761-479b-8a20-5633737977f5": 43},
                            "styleInputs": {
                                "c462a43a-0547-4cd0-a755-5c0aff0f74f8": {
                                    "38d32048-ce01-4390-a4f0-cdb94ef3ce72": 5
                                }
                            },
                            "requireTownLevel": 5
                        }
                    }
                }
            }
        })
    }

    const FORGE: &str = "26fdb92f-a4df-4928-a97b-dee8699af605";
    const LUMBER: &str = "e7193116-d761-479b-8a20-5633737977f5";
    const BRONZE: &str = "38d32048-ce01-4390-a4f0-cdb94ef3ce72";
    const STYLE: &str = "c462a43a-0547-4cd0-a755-5c0aff0f74f8";

    #[test]
    fn cost_lookup_reads_gold_time_materials_and_gate() {
        let up = sample_upgrades();
        let cost = lookup_level_cost(
            &up,
            Uuid::parse_str(FORGE).unwrap(),
            1,
            Some(Uuid::parse_str(STYLE).unwrap()),
            true,
        )
        .unwrap();
        assert_eq!(cost.gold, 1140);
        assert_eq!(cost.construction_time_ms, 1199911);
        assert_eq!(cost.require_town_level, 5);
        assert_eq!(cost.max_level, 9);
        // base 43 lumber + style 5 bronze
        let lumber = Uuid::parse_str(LUMBER).unwrap();
        let bronze = Uuid::parse_str(BRONZE).unwrap();
        assert_eq!(
            cost.materials.iter().find(|(m, _)| *m == lumber).unwrap().1,
            43
        );
        assert_eq!(
            cost.materials.iter().find(|(m, _)| *m == bronze).unwrap().1,
            5
        );
    }

    /// A style row is a surcharge on top of the level, not a replacement for it.
    ///
    /// The shipped table is authored that way: `building_upgrades.json` carries the
    /// build's own price on the level and a flat per-style trim beside it (Timber
    /// 100 / Stone 1500 / Castle 5000), and for 40 of the 41 levels that have both,
    /// `level + timber` reproduces the gold cost observed in the retail captures
    /// exactly. Taking the style value instead would charge 100 gold for an
    /// EnchantersShop level 9 that really costs 412,290.
    fn styled_upgrades() -> Value {
        json!({
            "buildings": {
                (FORGE): {
                    "editorName": "EnchantersShop",
                    "maxLevel": 9,
                    "styleIds": [STYLE],
                    "levels": {
                        "9": {
                            "goldCost": 412_190,
                            "constructionTimeMs": 1_200_000,
                            "prestigeForLevel": 300,
                            "buildInputs": {(LUMBER): 43},
                            "styleInputs": {
                                (STYLE): {
                                    "goldCost": 100,
                                    "prestigeForLevel": 68,
                                    (BRONZE): 5
                                }
                            },
                            "requireTownLevel": 8
                        }
                    }
                }
            }
        })
    }

    #[test]
    fn style_gold_and_prestige_add_to_the_level_rather_than_replacing_it() {
        let cost = lookup_level_cost(
            &styled_upgrades(),
            Uuid::parse_str(FORGE).unwrap(),
            9,
            Some(Uuid::parse_str(STYLE).unwrap()),
            true,
        )
        .unwrap();

        // 412,190 + 100 == the 412,290 the captures show, not the bare 100.
        assert_eq!(
            cost.gold, 412_290,
            "style gold must add to the level's gold"
        );
        assert_eq!(
            cost.prestige, 368,
            "style prestige must add to the level's prestige"
        );
    }

    #[test]
    fn a_level_with_no_style_chosen_charges_neither_surcharge() {
        let cost = lookup_level_cost(
            &styled_upgrades(),
            Uuid::parse_str(FORGE).unwrap(),
            9,
            None,
            true,
        )
        .unwrap();
        assert_eq!(cost.gold, 412_190);
        assert_eq!(cost.prestige, 300);
    }

    /// A town with one building, in the nested districts/segments shape the real
    /// payload uses.
    fn sample_town(bid: &str) -> Value {
        serde_json::json!({
            "levelInfo": { "level": 6 },
            "districts": [{
                "id": "9a12c0d3-218c-4ef2-b78c-b6e3bca60719",
                "segments": {
                    "71c4b321-825a-4fde-bdcc-c584f1d2db83": {
                        "id": "71c4b321-825a-4fde-bdcc-c584f1d2db83",
                        "buildings": {
                            bid: {
                                "id": bid,
                                "typeId": "52291bce-3585-49e5-85e4-afbdfa5ba422",
                                "level": 0,
                                "state": "NORMAL"
                            }
                        }
                    }
                }
            }]
        })
    }

    /// tracker #75: the client POSTed `…/buildings/{id}/styles/{id}` and got a 404,
    /// then hung on the loading screen with no way out but restarting. The style has
    /// to land on the building, and `customized` has to flip — retail's captured
    /// response carries both.
    #[test]
    fn applying_a_style_sets_style_id_and_customized() {
        let bid = "af0a05c7-9765-4c59-8799-6fc00f8a16c8";
        let style = "aa133662-053d-434e-8779-3f2a41d1271e";
        let mut town = sample_town(bid);

        assert!(super::apply_building_style(
            &mut town,
            bid.parse().unwrap(),
            style.parse().unwrap()
        ));

        let b = &town["districts"][0]["segments"]["71c4b321-825a-4fde-bdcc-c584f1d2db83"]["buildings"]
            [bid];
        assert_eq!(
            b["styleId"],
            serde_json::json!(style),
            "the style must be applied"
        );
        assert_eq!(
            b["customized"],
            serde_json::json!(true),
            "retail also sets customized"
        );
        // Untouched fields survive — this rewrites two keys, not the building.
        assert_eq!(b["level"], serde_json::json!(0));
        assert_eq!(b["state"], serde_json::json!("NORMAL"));
    }

    /// An unknown building must REPORT failure so the handler can 404, rather than
    /// silently succeeding — a style the town does not carry would snap back on the
    /// next load and look like the bug we are fixing.
    #[test]
    fn applying_a_style_to_an_unknown_building_fails() {
        let mut town = sample_town("af0a05c7-9765-4c59-8799-6fc00f8a16c8");
        let before = town.clone();
        assert!(!super::apply_building_style(
            &mut town,
            "00000000-0000-0000-0000-000000000000".parse().unwrap(),
            "aa133662-053d-434e-8779-3f2a41d1271e".parse().unwrap()
        ));
        assert_eq!(town, before, "a failed lookup must not modify the town");
    }

    /// THE regression (report #160). An UPGRADE must not re-buy the style the
    /// building already wears.
    ///
    /// Measured, with the control: across 168 captured retail upgrades, **168
    /// consume a build material and NOT ONE consumes a style-only material**.
    /// So the probe could see materials and simply never saw a style one. Style
    /// changes are their own action in the corpus (128 captured `…/styles/<id>`
    /// posts), which is where that cost belongs.
    ///
    /// The visible failure: a level-6 Workshop upgrade demanded 111 of a trim
    /// material the upgrade screen never lists, while all three materials it DOES
    /// list were covered many times over. The player reads "insufficient
    /// materials" and everything they can see is fine.
    #[test]
    fn an_upgrade_does_not_charge_the_style_materials_again() {
        let up = sample_upgrades();
        let styled = lookup_level_cost(
            &up,
            Uuid::parse_str(FORGE).unwrap(),
            1,
            Some(Uuid::parse_str(STYLE).unwrap()),
            false,
        )
        .unwrap();
        let bare = lookup_level_cost(&up, Uuid::parse_str(FORGE).unwrap(), 1, None, false).unwrap();
        assert_eq!(
            styled.materials, bare.materials,
            "an upgrade's materials must not depend on the style worn"
        );
        assert!(
            !styled
                .materials
                .iter()
                .any(|(id, _)| *id == Uuid::parse_str(BRONZE).unwrap()),
            "the style-only material must not be charged on an upgrade"
        );
    }

    /// The control, and the reason this is a gate rather than a deletion:
    /// PLACING a building is the operation that chooses the style, so it still
    /// pays for it. Removing the surcharge outright would have made every
    /// building free of its trim.
    #[test]
    fn placing_a_building_still_pays_for_its_style() {
        let up = sample_upgrades();
        let placed = lookup_level_cost(
            &up,
            Uuid::parse_str(FORGE).unwrap(),
            1,
            Some(Uuid::parse_str(STYLE).unwrap()),
            true,
        )
        .unwrap();
        assert!(
            placed
                .materials
                .iter()
                .any(|(id, _)| *id == Uuid::parse_str(BRONZE).unwrap()),
            "choosing a style must still charge its materials"
        );
    }

    /// The style's GOLD, town-level gate and PRESTIGE are deliberately untouched
    /// by the gate — only its materials are. Prestige in particular is a town
    /// capacity number, and dropping it is documented to push a town under its
    /// own level threshold.
    #[test]
    fn the_gate_changes_materials_only_not_gold_or_prestige() {
        let up = sample_upgrades();
        let on = lookup_level_cost(
            &up,
            Uuid::parse_str(FORGE).unwrap(),
            1,
            Some(Uuid::parse_str(STYLE).unwrap()),
            true,
        )
        .unwrap();
        let off = lookup_level_cost(
            &up,
            Uuid::parse_str(FORGE).unwrap(),
            1,
            Some(Uuid::parse_str(STYLE).unwrap()),
            false,
        )
        .unwrap();
        assert_eq!(on.gold, off.gold, "style gold is unchanged by the gate");
        assert_eq!(
            on.prestige, off.prestige,
            "style prestige is unchanged by the gate"
        );
        assert_eq!(
            on.require_town_level, off.require_town_level,
            "the town-level gate is unchanged"
        );
        assert_ne!(on.materials, off.materials, "…but the materials do differ");
    }

    #[test]
    fn cost_lookup_without_matching_style_charges_base_only() {
        let up = sample_upgrades();
        // A style id not present in styleInputs → no extra materials, no error.
        let cost = lookup_level_cost(
            &up,
            Uuid::parse_str(FORGE).unwrap(),
            1,
            Some(Uuid::new_v4()),
            true,
        )
        .unwrap();
        assert_eq!(cost.materials.len(), 1); // only base lumber
    }

    #[test]
    fn cost_lookup_rejects_beyond_max_level() {
        let up = sample_upgrades();
        let err =
            lookup_level_cost(&up, Uuid::parse_str(FORGE).unwrap(), 10, None, true).unwrap_err();
        assert_eq!(err, CostError::AtMaxLevel);
    }

    #[test]
    fn cost_lookup_unknown_building() {
        let up = sample_upgrades();
        let err = lookup_level_cost(&up, Uuid::new_v4(), 1, None, true).unwrap_err();
        assert_eq!(err, CostError::UnknownBuilding);
    }

    #[test]
    fn upgrade_transition_sets_state_level_and_construction_end() {
        let mut building = json!({
            "id": "718e3d02-07a3-432d-a808-65a9d25e0540",
            "typeId": FORGE,
            "level": 0,
            "state": "NORMAL",
            "constructionEnd": 0
        });
        apply_upgrade_transition(&mut building, 1, 1199911, 1_000_000);
        assert_eq!(building["state"], json!("UPGRADING"));
        assert_eq!(building["level"], json!(1));
        // #436: the timer runs at half of the 1,199,911 ms it was given.
        assert_eq!(building["constructionEnd"], json!(1_000_000u64 + 599_955));
    }

    #[test]
    fn complete_transition_clears_timer_and_state() {
        let mut building = json!({
            "level": 3,
            "state": "UPGRADING",
            "constructionEnd": 999_999
        });
        apply_complete_transition(&mut building);
        assert_eq!(building["state"], json!("NORMAL"));
        assert_eq!(building["constructionEnd"], json!(0));
        // level is left as-is (already the target level).
        assert_eq!(building["level"], json!(3));
    }

    fn empty_inventory() -> blades_lib::user_data::CompleteInventory {
        use blades_lib::user_data::*;
        CompleteInventory {
            backpack: Backpack::default(),
            loadout: Loadout::default(),
            treasury: Treasury::default(),
            overflow_treasury: Treasury::default(),
            backpack_version: 1,
            treasury_version: 0,
        }
    }

    #[test]
    fn charge_cost_debits_gold_and_materials_and_bumps_version() {
        let lumber = Uuid::parse_str(LUMBER).unwrap();
        let cost = LevelCost {
            gold: 1000,
            construction_time_ms: 100,
            materials: vec![(lumber, 10)],
            require_town_level: 0,
            prestige: 0,
            max_level: 9,
        };
        let mut wallet = CompleteWallet::default();
        wallet.credit(GOLD, 5000);
        let mut inv = empty_inventory();
        inv.backpack.stackable_items.add(lumber, 30);
        let mut tracker = InventoryChangeTracker::default();

        charge_cost(&cost, false, &mut wallet, &mut inv, &mut tracker).unwrap();

        assert_eq!(wallet.balance(GOLD), 4000);
        assert_eq!(inv.backpack.stackable_items.count(lumber), 20);
        assert_eq!(inv.backpack_version, 2);
        assert!(tracker.modified_backpack.stackable_items.contains(&lumber));
    }

    #[test]
    fn charge_cost_insufficient_gold_errors_without_mutating() {
        let cost = LevelCost {
            gold: 1000,
            construction_time_ms: 0,
            materials: vec![],
            require_town_level: 0,
            prestige: 0,
            max_level: 9,
        };
        let mut wallet = CompleteWallet::default();
        wallet.credit(GOLD, 500);
        let mut inv = empty_inventory();
        let mut tracker = InventoryChangeTracker::default();
        let err = charge_cost(&cost, false, &mut wallet, &mut inv, &mut tracker);
        assert!(err.is_err());
        // Wallet untouched.
        assert_eq!(wallet.balance(GOLD), 500);
    }

    #[test]
    fn charge_cost_insufficient_materials_errors_before_debiting_gold() {
        let lumber = Uuid::parse_str(LUMBER).unwrap();
        let cost = LevelCost {
            gold: 100,
            construction_time_ms: 0,
            materials: vec![(lumber, 50)],
            require_town_level: 0,
            prestige: 0,
            max_level: 9,
        };
        let mut wallet = CompleteWallet::default();
        wallet.credit(GOLD, 10_000);
        let mut inv = empty_inventory();
        inv.backpack.stackable_items.add(lumber, 5); // not enough
        let mut tracker = InventoryChangeTracker::default();
        let err = charge_cost(&cost, false, &mut wallet, &mut inv, &mut tracker);
        assert!(err.is_err());
        // Neither gold nor materials consumed (phase-1 check failed first).
        assert_eq!(wallet.balance(GOLD), 10_000);
        assert_eq!(inv.backpack.stackable_items.count(lumber), 5);
    }

    // ── gemsPayment: buy only the shortfall (tracker #847) ──────────────────
    // Real ids and numbers from retail capture 81496 / 81499 (AlchemistShop,
    // style aa133662, levels 2 and 3). Gems 1/unit for the first two materials,
    // 2/unit for the third, 0.015/gold (`ingredient_values.json`).
    const MAT_A: &str = "e7193116-d761-479b-8a20-5633737977f5";
    const MAT_B: &str = "fd67bbc6-20f4-44a3-9614-28265ebb8c67";
    const MAT_C: &str = "42d91529-c88b-4c5b-815b-b55508b4e7ef";

    fn alchemist_cost(gold: u64, a: u64, b: u64, c: u64) -> LevelCost {
        LevelCost {
            gold,
            construction_time_ms: 0,
            materials: vec![
                (Uuid::parse_str(MAT_A).unwrap(), a),
                (Uuid::parse_str(MAT_B).unwrap(), b),
                (Uuid::parse_str(MAT_C).unwrap(), c),
            ],
            require_town_level: 0,
            prestige: 0,
            max_level: 9,
        }
    }

    #[test]
    fn gems_payment_matches_retail_capture_81496() {
        let (a, b, c) = (
            Uuid::parse_str(MAT_A).unwrap(),
            Uuid::parse_str(MAT_B).unwrap(),
            Uuid::parse_str(MAT_C).unwrap(),
        );
        let cost = alchemist_cost(5_880, 93, 78, 59);
        let mut wallet = CompleteWallet::default();
        wallet.credit(GOLD, 314_568);
        wallet.credit(GEMS, 48_415);
        let mut inv = empty_inventory();
        inv.backpack.stackable_items.add(a, 31);
        inv.backpack.stackable_items.add(b, 389);
        inv.backpack.stackable_items.add(c, 675);
        let mut tracker = InventoryChangeTracker::default();

        charge_cost(&cost, true, &mut wallet, &mut inv, &mut tracker).unwrap();

        // Retail's response: gold 308 688, gems 48 353, A used up, B 311, C 616.
        assert_eq!(wallet.balance(GOLD), 308_688);
        assert_eq!(wallet.balance(GEMS), 48_353);
        assert_eq!(inv.backpack.stackable_items.count(a), 0);
        assert_eq!(inv.backpack.stackable_items.count(b), 311);
        assert_eq!(inv.backpack.stackable_items.count(c), 616);
        assert_eq!(inv.backpack_version, 2);
    }

    #[test]
    fn gems_payment_matches_retail_capture_81499_none_held() {
        let (b, c) = (
            Uuid::parse_str(MAT_B).unwrap(),
            Uuid::parse_str(MAT_C).unwrap(),
        );
        let cost = alchemist_cost(9_925, 126, 105, 80);
        let mut wallet = CompleteWallet::default();
        wallet.credit(GOLD, 308_688);
        wallet.credit(GEMS, 48_343);
        let mut inv = empty_inventory();
        inv.backpack.stackable_items.add(b, 311);
        inv.backpack.stackable_items.add(c, 616);
        let mut tracker = InventoryChangeTracker::default();

        charge_cost(&cost, true, &mut wallet, &mut inv, &mut tracker).unwrap();

        // Retail: gold 298 763, gems 48 217 (126 missing A at 1 gem), B 206, C 536.
        assert_eq!(wallet.balance(GOLD), 298_763);
        assert_eq!(wallet.balance(GEMS), 48_217);
        assert_eq!(inv.backpack.stackable_items.count(b), 206);
        assert_eq!(inv.backpack.stackable_items.count(c), 536);
    }

    /// The #847 shape: millions of gold, a few hundred gems, a material short.
    /// The old code billed the 15 360 GOLD price in gems and refused.
    #[test]
    fn gems_payment_with_plenty_of_gold_buys_only_the_missing_material() {
        let (a, b, c) = (
            Uuid::parse_str(MAT_A).unwrap(),
            Uuid::parse_str(MAT_B).unwrap(),
            Uuid::parse_str(MAT_C).unwrap(),
        );
        let cost = alchemist_cost(15_360, 118, 98, 73);
        let mut wallet = CompleteWallet::default();
        wallet.credit(GOLD, 3_382_093);
        wallet.credit(GEMS, 306);
        let mut inv = empty_inventory();
        inv.backpack.stackable_items.add(a, 100); // 18 short
        inv.backpack.stackable_items.add(b, 98);
        inv.backpack.stackable_items.add(c, 73);
        let mut tracker = InventoryChangeTracker::default();

        charge_cost(&cost, true, &mut wallet, &mut inv, &mut tracker).unwrap();

        assert_eq!(wallet.balance(GOLD), 3_382_093 - 15_360);
        assert_eq!(wallet.balance(GEMS), 306 - 18);
        assert_eq!(inv.backpack.stackable_items.count(a), 0);
    }

    #[test]
    fn gems_payment_short_of_gems_refuses_and_moves_nothing() {
        let a = Uuid::parse_str(MAT_A).unwrap();
        let cost = alchemist_cost(100, 500, 0, 0);
        let mut wallet = CompleteWallet::default();
        wallet.credit(GOLD, 1_000);
        wallet.credit(GEMS, 10);
        let mut inv = empty_inventory();
        inv.backpack.stackable_items.add(a, 5); // 495 missing = 495 gems
        let mut tracker = InventoryChangeTracker::default();

        let err = charge_cost(&cost, true, &mut wallet, &mut inv, &mut tracker);

        assert!(err.is_err());
        assert_eq!(wallet.balance(GOLD), 1_000);
        assert_eq!(wallet.balance(GEMS), 10);
        assert_eq!(inv.backpack.stackable_items.count(a), 5);
        assert_eq!(inv.backpack_version, 1);
    }

    #[test]
    fn find_and_remove_building_navigate_nested_town() {
        let real = Uuid::new_v4();
        let mut town = json!({
            "levelInfo": {"level": 7},
            "districts": [
                {"segments": {
                    "seg-a": {"buildings": {
                        real.to_string(): {"id": real.to_string(), "typeId": FORGE, "styleId": STYLE, "level": 2, "state": "NORMAL"}
                    }},
                    "seg-b": {"buildings": {}}
                }}
            ]
        });

        // town_level reads levelInfo.level.
        assert_eq!(town_level(&town), 7);

        let facts = read_building_facts(&town, real).unwrap();
        assert_eq!(facts.0, Uuid::parse_str(FORGE).unwrap());
        assert_eq!(facts.1, Some(Uuid::parse_str(STYLE).unwrap()));
        assert_eq!(facts.2, 2);
        assert!(find_building_mut(&mut town, real).is_some());
        assert!(remove_building(&mut town, real));
        assert!(find_building_mut(&mut town, real).is_none());
    }

    #[test]
    fn insert_building_adds_a_level0_building_under_construction() {
        let mut town = json!({
            "levelInfo": {"level": 5},
            "districts": [{"segments": {"seg-a": {"id": "seg-a"}}}]
        });
        let seg = Uuid::new_v4();
        // rename the segment key to a real uuid we can address
        town["districts"][0]["segments"] = json!({ seg.to_string(): {"id": seg.to_string()} });
        let bid = Uuid::new_v4();
        let ty = Uuid::parse_str(FORGE).unwrap();
        let st = Uuid::parse_str(STYLE).unwrap();
        insert_building(&mut town, seg, bid, ty, st, 0, 0, 5000, 1_000).unwrap();
        let b = &town["districts"][0]["segments"][seg.to_string()]["buildings"][bid.to_string()];
        assert_eq!(b["level"], json!(0));
        // BUILDING, not UPGRADING — see `placing_says_building_and_upgrading_says_upgrading`.
        // This asserted UPGRADING, which is how the wire stayed wrong.
        assert_eq!(b["state"], json!("BUILDING"));
        // #436: placed at 1,000 with a 5,000 ms timer that now runs at half.
        assert_eq!(b["constructionEnd"], json!(3500));
        assert_eq!(b["typeId"], json!(ty.to_string()));
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Speed-up (tracker #88): paying gems to finish a building instantly.
    //
    // The curve itself is unit-tested in `blades_lib::economy::skip_time`. What
    // is pinned HERE is the wiring: that the table we SHIP parses and prices the
    // captured numbers, that `/complete` actually debits it, that a player who
    // cannot pay is refused, and that the response carries the new balance.
    // ─────────────────────────────────────────────────────────────────────────

    use blades_lib::economy::Price;
    use blades_lib::economy::skip_time::SkipTimeCostTable;

    /// The building id `sample_town` puts in the one addressable segment.
    const TIMED_BID: &str = "af0a05c7-9765-4c59-8799-6fc00f8a16c8";
    const TIMED_SEG: &str = "71c4b321-825a-4fde-bdcc-c584f1d2db83";

    /// The static file the SERVER reads in production (the `deploy/static` bind
    /// mount), not a fixture — so a regeneration that drops the table fails here.
    fn shipped_prod_static() -> Value {
        serde_json::from_str(include_str!("../../deploy/static/building_upgrades.json"))
            .expect("deploy/static/building_upgrades.json is valid JSON")
    }

    /// The local-dev copy (`--static-data server/data/static`).
    fn shipped_dev_static() -> Value {
        serde_json::from_str(include_str!("../data/static/building_upgrades.json"))
            .expect("server/data/static/building_upgrades.json is valid JSON")
    }

    fn shipped_table() -> SkipTimeCostTable {
        SkipTimeCostTable::from_static(&shipped_prod_static())
            .expect("the shipped static carries _meta.skipTimeCostTable")
    }

    fn town_with_timer(construction_end: u64) -> Value {
        let mut town = sample_town(TIMED_BID);
        let b = &mut town["districts"][0]["segments"][TIMED_SEG]["buildings"][TIMED_BID];
        b["state"] = json!("UPGRADING");
        b["level"] = json!(1);
        b["constructionEnd"] = json!(construction_end);
        town
    }

    fn wallet_with(gems: u64) -> CompleteWallet {
        let mut w = CompleteWallet::default();
        w.credit(GEMS, gems);
        w
    }

    /// The DATA, not just the code: the table we ship has to be the measured one.
    /// If `extract_town_static.py` is re-run and drops `_meta.skipTimeCostTable`,
    /// or someone edits the rates, this is the test that goes red.
    #[test]
    fn the_shipped_static_carries_the_measured_skip_time_table() {
        let t = shipped_table();
        assert_eq!(t.rate_list.len(), 2, "two bands: 12/hr to 12 h, then 6/hr");
        assert!(
            t.rate_list.iter().all(|b| b.currency == GEMS),
            "the skip-time table prices in Gem"
        );

        // The two captured points that straddle the 12 h join.
        assert_eq!(t.cost_for_time(38_394.0), vec![Price::new(GEMS, 128)]);
        assert_eq!(t.cost_for_time(47_994.0), vec![Price::new(GEMS, 152)]);
        // And the f32 boundary case (an f64 walk would say 200 here).
        assert_eq!(t.cost_for_time(76_800.0), vec![Price::new(GEMS, 201)]);
    }

    /// The prod bind-mount copy and the local-dev copy must agree, or a developer
    /// tests against a price players are not charged.
    #[test]
    fn both_shipped_static_copies_carry_the_same_table() {
        assert_eq!(
            shipped_prod_static()["_meta"]["skipTimeCostTable"],
            shipped_dev_static()["_meta"]["skipTimeCostTable"],
            "deploy/static and server/data/static disagree on the skip-time price"
        );
    }

    /// A building may not advertise a level its cost table cannot price.
    ///
    /// `maxLevel` and the `levels` map are edited independently, and they have
    /// already drifted apart once: #130 lowered TownHall's `maxLevel` to 9 and
    /// deleted its level-10 entry (coherent), then #139 restored the `maxLevel`
    /// without the entry (not). That advertises level 10 while `lookup_level_cost`
    /// returns `NoSuchLevel` for it, so the last upgrade fails with an error rather
    /// than a price — and nothing in the suite noticed.
    #[test]
    fn every_building_can_price_every_level_it_advertises() {
        for (label, doc) in [
            ("deploy/static", shipped_prod_static()),
            ("server/data/static", shipped_dev_static()),
        ] {
            let buildings = doc["buildings"]
                .as_object()
                .expect("static carries a buildings map");
            for (type_id, entry) in buildings {
                let Some(max_level) = entry["maxLevel"].as_u64() else {
                    continue;
                };
                let levels = entry["levels"]
                    .as_object()
                    .unwrap_or_else(|| panic!("{label}: {type_id} has no levels map"));
                let name = entry["editorName"].as_str().unwrap_or(type_id);
                for lv in 0..=max_level {
                    assert!(
                        levels.contains_key(&lv.to_string()),
                        "{label}: {name} advertises maxLevel {max_level} but has no \
                         entry for level {lv} — that upgrade cannot be priced"
                    );
                }
            }
        }
    }

    /// The billed path: a timer with 47 994 s left costs 152 gems, exactly the
    /// captured retail debit, and the wallet ends 152 lighter.
    #[test]
    fn speed_up_debits_the_measured_gem_price() {
        let now = 1_800_000_000_000u64;
        let town = town_with_timer(now + 47_994_000);
        let mut wallet = wallet_with(1_000);

        let charged = charge_construction_speed_up(
            true,
            Some(&shipped_table()),
            &town,
            TIMED_BID.parse().unwrap(),
            now,
            &mut wallet,
        )
        .expect("affordable");

        assert_eq!(charged, vec![Price::new(GEMS, 152)]);
        assert_eq!(wallet.balance(GEMS), 848);
    }

    /// Without the flag, nothing is charged — a normal completion of an elapsed
    /// timer is free, and always was.
    #[test]
    fn completing_without_speed_up_charges_nothing() {
        let now = 1_800_000_000_000u64;
        let town = town_with_timer(now + 47_994_000);
        let mut wallet = wallet_with(1_000);

        let charged = charge_construction_speed_up(
            false,
            Some(&shipped_table()),
            &town,
            TIMED_BID.parse().unwrap(),
            now,
            &mut wallet,
        )
        .unwrap();

        assert!(charged.is_empty());
        assert_eq!(wallet.balance(GEMS), 1_000, "speedUp:false must not debit");
    }

    /// An already-elapsed timer costs nothing even with `speedUp: true` — the
    /// player is not buying anything, and a faithful walk over a negative
    /// remainder would CREDIT gems.
    #[test]
    fn speed_up_on_an_elapsed_timer_is_free() {
        let now = 1_800_000_000_000u64;
        for end in [now, now - 1, now - 86_400_000, 0] {
            let town = town_with_timer(end);
            let mut wallet = wallet_with(1_000);
            let charged = charge_construction_speed_up(
                true,
                Some(&shipped_table()),
                &town,
                TIMED_BID.parse().unwrap(),
                now,
                &mut wallet,
            )
            .unwrap();
            assert!(charged.is_empty(), "constructionEnd {end} should be free");
            assert_eq!(wallet.balance(GEMS), 1_000);
        }
    }

    /// Not enough gems must FAIL with a 400 and leave the balance untouched. If
    /// this ever "passes" by skipping the charge, players get free speed-ups —
    /// which is precisely the bug this fixes.
    #[test]
    fn speed_up_without_enough_gems_fails_and_debits_nothing() {
        use actix_web::ResponseError;

        let now = 1_800_000_000_000u64;
        let town = town_with_timer(now + 47_994_000);
        let mut wallet = wallet_with(151); // one gem short of 152

        let err = charge_construction_speed_up(
            true,
            Some(&shipped_table()),
            &town,
            TIMED_BID.parse().unwrap(),
            now,
            &mut wallet,
        )
        .expect_err("151 gems cannot buy a 152-gem skip");

        assert_eq!(err.status_code(), StatusCode::BAD_REQUEST);
        assert_eq!(wallet.balance(GEMS), 151, "a refused charge must not debit");
    }

    /// `deploy/static/` is a bind mount: merging this ships the CODE but not the
    /// JSON. Between the merge and `deploy/arena.sh static` the table is absent,
    /// and the server must charge NOTHING rather than crash or invent a price.
    #[test]
    fn without_the_static_table_speed_up_is_free_not_broken() {
        let now = 1_800_000_000_000u64;
        let town = town_with_timer(now + 47_994_000);
        let mut wallet = wallet_with(1_000);

        let charged = charge_construction_speed_up(
            true,
            None,
            &town,
            TIMED_BID.parse().unwrap(),
            now,
            &mut wallet,
        )
        .expect("a missing table must not error");

        assert!(charged.is_empty());
        assert_eq!(wallet.balance(GEMS), 1_000);
    }

    /// The price comes from stored state only. A building the town does not carry
    /// has no timer, so it has no price — and the handler 404s before this runs.
    #[test]
    fn remaining_time_of_an_unknown_building_is_not_positive() {
        let now = 1_800_000_000_000u64;
        let town = town_with_timer(now + 47_994_000);
        assert_eq!(
            remaining_construction_ms(&town, Uuid::new_v4(), now),
            -(now as i64)
        );
        assert_eq!(
            remaining_construction_ms(&town, TIMED_BID.parse().unwrap(), now),
            47_994_000
        );
    }

    /// Retail's `/complete` sends `{town}` alone without the flag, and
    /// `{inventory, town, wallet}` with it — pinned to the exact #128 retail
    /// capture. In particular it NEVER sends `shop`, which we used to send on
    /// every completion and which tells the client the finished building's vendor
    /// has nothing to sell.
    #[test]
    fn complete_response_matches_the_captured_retail_shape() {
        use blades_lib::user_data::{Backpack, CompleteInventory, Loadout, Treasury};
        let inv = CompleteInventory {
            backpack: Backpack::default(),
            loadout: Loadout::default(),
            treasury: Treasury::default(),
            overflow_treasury: Treasury::default(),
            backpack_version: 1,
            treasury_version: 0,
        }
        .generate_client_update(&InventoryChangeTracker::default());
        let plain = serde_json::to_value(complete_response(
            false,
            json!({"levelInfo": {"level": 6}}),
            wallet_with(848),
            inv.clone(),
            None,
            None,
        ))
        .unwrap();
        let keys: Vec<&str> = plain
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, vec!["town"], "speedUp:false sends the town alone");

        let sped = serde_json::to_value(complete_response(
            true,
            json!({"levelInfo": {"level": 6}}),
            wallet_with(848),
            inv,
            None,
            None,
        ))
        .unwrap();
        let obj = sped.as_object().unwrap();
        let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, vec!["inventory", "town", "wallet"]);
        assert!(
            !obj.contains_key("character"),
            "retail sends no character here"
        );
        assert!(
            !obj.contains_key("shop"),
            "retail sends no shop for a building without a merchant"
        );
        // The post-deduction balance is the point of returning the wallet at all.
        // The wire wallet is an array of `{currencyId, balance}`.
        let gem_line = sped["wallet"]
            .as_array()
            .expect("wallet serializes as an array")
            .iter()
            .find(|e| e["currencyId"] == json!(GEMS.to_string()))
            .expect("the gem line is present");
        assert_eq!(
            gem_line["balance"],
            json!(848),
            "the client learns the gem debit from this field"
        );
    }

    // ── report #287: a finished vendor restocks ──────────────────────────────

    fn town_with_building(bid: Uuid, type_id: &str, level: u64) -> Value {
        json!({
            "levelInfo": { "level": 6 },
            "districts": [{ "segments": { "seg": { "buildings": {
                bid.to_string(): {
                    "id": bid.to_string(), "typeId": type_id, "level": level,
                    "state": "NORMAL", "constructionEnd": 0
                }
            }}}}]
        })
    }

    /// The level-0 window a player drained before ordering the upgrade: 685 gold,
    /// all of it spent, an hour still to run — retail Forge `f7dc114d`'s shape.
    fn drained_live_window(now: i64) -> blades_lib::features::merchant::MerchantWindow {
        let mut w = blades_lib::features::merchant::MerchantWindow {
            catalog_id: Uuid::from_u128(0xca7),
            template_id: Uuid::parse_str("6cda3555-6466-4b76-a3ba-d72ffd2bb2f5").unwrap(),
            start_ms: now - 9 * 3_600_000,
            expiration_ms: now + 3_600_000,
            bundles: vec![(Uuid::from_u128(0xb1), 4)],
            wallet_gold: 685,
            revenue_gold: -685,
            ..Default::default()
        };
        w.sales.insert(Uuid::from_u128(0xb1), 1);
        w
    }

    /// Retail: every vendor `/complete` reset the shop, and the next open was a new
    /// catalog for the new level with full gold — even with the old window still
    /// live (report #287). Before the fix the drained level-0 window survived the
    /// upgrade, so the player met the old stock and a merchant with 0 gold.
    #[test]
    fn completing_a_vendor_build_restocks_its_merchant() {
        let now = 1_778_634_852_438i64;
        let bid = Uuid::new_v4();
        let town = town_with_building(bid, FORGE, 1);
        let mut shops = HashMap::new();
        shops.insert(bid, drained_live_window(now));
        assert_eq!(shops[&bid].remaining_budget(), 0, "control: drained before");

        let shop =
            restock_finished_vendor(&town, &mut shops, bid, now).expect("a Forge is a vendor");
        assert!(
            !shops.get(&bid).is_some_and(|w| w.is_live(now)),
            "the old level's window must not be served again"
        );
        assert_eq!(
            serde_json::to_value(shop).unwrap(),
            json!({ "id": bid.to_string(), "sales": [], "revenue": [] }),
            "retail's shape on 208/208 vendor completions"
        );
    }

    /// Negative control: a house has no merchant, so its completion leaves every
    /// window alone — including a live one belonging to a real shop next door.
    #[test]
    fn completing_a_house_leaves_merchants_alone() {
        let now = 1_778_634_852_438i64;
        let house = Uuid::new_v4();
        let forge = Uuid::new_v4();
        let town = town_with_building(house, "597f678f-b49e-4559-96a8-266aafeca6ad", 2);
        let mut shops = HashMap::new();
        shops.insert(forge, drained_live_window(now));

        assert!(restock_finished_vendor(&town, &mut shops, house, now).is_none());
        assert!(
            shops[&forge].is_live(now),
            "another shop's window is untouched"
        );
    }

    /// Restocking one vendor touches that vendor only.
    #[test]
    fn completing_one_vendor_leaves_the_other_vendors_alone() {
        let now = 1_778_634_852_438i64;
        let forge = Uuid::new_v4();
        let alchemist = Uuid::new_v4();
        let town = town_with_building(forge, FORGE, 3);
        let mut shops = HashMap::new();
        shops.insert(forge, drained_live_window(now));
        shops.insert(alchemist, drained_live_window(now));

        restock_finished_vendor(&town, &mut shops, forge, now).expect("vendor");
        assert!(!shops.get(&forge).is_some_and(|w| w.is_live(now)));
        assert!(shops[&alchemist].is_live(now));
    }

    /// The response carries `shop` for a vendor on both completion paths.
    #[test]
    fn a_vendor_completion_sends_the_reset_shop_with_or_without_speed_up() {
        use blades_lib::user_data::{Backpack, CompleteInventory, Loadout, Treasury};
        let inv = CompleteInventory {
            backpack: Backpack::default(),
            loadout: Loadout::default(),
            treasury: Treasury::default(),
            overflow_treasury: Treasury::default(),
            backpack_version: 1,
            treasury_version: 0,
        }
        .generate_client_update(&InventoryChangeTracker::default());
        let bid = Uuid::new_v4();
        let town = town_with_building(bid, FORGE, 1);
        for (speed_up, want) in [
            (false, vec!["shop", "town"]),
            (true, vec!["inventory", "shop", "town", "wallet"]),
        ] {
            let shop = restock_finished_vendor(&town, &mut HashMap::new(), bid, 0);
            let v = serde_json::to_value(complete_response(
                speed_up,
                town.clone(),
                wallet_with(848),
                inv.clone(),
                shop,
                None,
            ))
            .unwrap();
            let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
            keys.sort_unstable();
            assert_eq!(keys, want, "speedUp: {speed_up}");
            assert_eq!(v["shop"]["id"], json!(bid.to_string()));
            assert!(
                v["shop"].get("catalogId").is_none(),
                "retail sends no catalogId"
            );
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// When the town is paid — replayed against Yumeko's captured town mutations.
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod when_the_town_is_paid {
    use super::*;
    use serde_json::json;

    const BID: &str = "c10d3c81-4de0-4b33-b2e9-05026845570f";

    fn upgrades() -> Value {
        serde_json::from_str(include_str!("../../deploy/static/building_upgrades.json"))
            .expect("deploy/static/building_upgrades.json is valid JSON")
    }

    fn measured_styles() -> Value {
        serde_json::from_str(include_str!("../../deploy/static/style_prestige.json"))
            .expect("deploy/static/style_prestige.json is valid JSON")
    }

    /// Captured town mutations. See `script/extract_journey_fixtures.py`.
    fn retail_town_ops() -> Vec<Value> {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../deploy/retail-journey/town_ops.json");
        let raw = std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{p:?}: {e}"));
        let json: Value = serde_json::from_str(&raw).expect("valid town_ops.json");
        let obs = json["observations"].as_array().cloned().unwrap_or_default();
        assert!(
            obs.len() > 300,
            "only {} town ops in the fixture",
            obs.len()
        );
        obs
    }

    /// An observation whose town-XP delta is attributable to this one call.
    ///
    /// Quest rewards also pay town XP, so a delta measured across a window that
    /// contains a quest completion says nothing — the extractor records how much
    /// reward XP was banked in between and anything non-zero is dropped here
    /// rather than averaged into the answer.
    fn clean(o: &Value) -> Option<i64> {
        if o["pendingQuestTownXp"].as_u64().unwrap_or(0) != 0 {
            return None;
        }
        o["townXpDelta"].as_i64()
    }

    fn town_with(type_id: &str, style_id: Option<&str>, level: u64) -> Value {
        let mut b = json!({ "id": BID, "typeId": type_id, "level": level, "state": "NORMAL" });
        if let Some(sid) = style_id {
            b["styleId"] = json!(sid);
        }
        json!({
            "levelInfo": { "level": 10, "experiencePoints": 0 },
            "districts": [{
                "id": "9a12c0d3-218c-4ef2-b78c-b6e3bca60719",
                "segments": { "s": { "id": "s", "buildings": { BID: b } } }
            }]
        })
    }

    /// THE measurement. Ordering a build or an upgrade, and tearing one down, move
    /// the town's experience by exactly zero; finishing one moves it up.
    ///
    /// We used to pay at `place`/`upgrade` instead, so an ordered-but-never-finished
    /// upgrade still banked its prestige and destroying and re-placing banked it
    /// again — the town level ran ahead of the town. This is why that cannot come
    /// back quietly.
    #[test]
    fn a_build_pays_the_town_when_it_finishes_and_not_when_it_is_ordered() {
        let mut paid = 0;
        let mut free = 0;
        for o in retail_town_ops() {
            let Some(delta) = clean(&o) else { continue };
            match o["op"].as_str().unwrap() {
                "complete" => {
                    assert!(
                        delta > 0,
                        "capture {} completed and paid {delta}",
                        o["captureId"]
                    );
                    paid += 1;
                }
                // Restyling pays too — see the restyle tests below.
                "style" => {}
                other => {
                    assert_eq!(
                        delta, 0,
                        "capture {} is a `{other}` and moved the town experience by {delta}",
                        o["captureId"]
                    );
                    free += 1;
                }
            }
        }
        assert!(
            paid > 50 && free > 100,
            "the fixture must hold plenty of both to prove a rule rather than an \
             absence ({paid} paying, {free} free)"
        );
    }

    /// …and what a completion pays is the level's own `prestigeForLevel`, with the
    /// style's NOT added on top.
    ///
    /// Only level ≥ 1 is checked. Every captured level-0 completion (32 of them)
    /// falls inside a four-minute build-complete-destroy burst whose partial town
    /// payloads cannot say which building a delta belonged to; they are skipped
    /// rather than explained away. On the rest the agreement is 70 of 71 — the one
    /// exception is the corpus's very first completion, a TownHall that retail
    /// returns at level 1 having paid 525. That is not an upgrade at all but the
    /// Town Hall's PLACEMENT finishing (400 + style 100 + first site 25); this
    /// test replays it as a finished level-1 building, so it cannot match. The
    /// placement rule is pinned in `construction_rules::the_town_hall_pays_525`.
    /// The test pins the exception so it cannot grow.
    #[test]
    fn a_completion_pays_the_levels_prestige_and_not_the_styles() {
        let table = upgrades();
        let mut agreed = 0;
        let mut disagreed = Vec::new();
        for o in retail_town_ops() {
            if o["op"] != "complete" || !o["buildingKnown"].as_bool().unwrap_or(false) {
                continue;
            }
            let Some(delta) = clean(&o) else { continue };
            let b = &o["building"];
            let (Some(type_id), Some(level)) = (b["typeId"].as_str(), b["level"].as_u64()) else {
                continue;
            };
            if level == 0 {
                continue;
            }
            let mut town = town_with(type_id, b["styleId"].as_str(), level);
            let ours = prestige_on_complete(&table, &mut town, Uuid::parse_str(BID).unwrap());
            if ours as i64 == delta {
                agreed += 1;
            } else {
                disagreed.push((
                    o["captureId"].clone(),
                    type_id.to_string(),
                    level,
                    delta,
                    ours,
                ));
            }
        }
        assert!(
            agreed >= 70 && disagreed.len() == 1,
            "the measurement was 72 agreements and exactly one disagreement (the \
             TownHall table gap); now {agreed} and {}: {disagreed:?}",
            disagreed.len()
        );
        assert_eq!(
            disagreed[0].1, "a6a2de53-d65c-445a-8b55-d2a73c15b635",
            "the only permitted disagreement is the TownHall's level-1 table row"
        );
    }

    /// Retail charges the town for a restyle, on every one of the 124 captures.
    /// We granted nothing, and town level gates building upgrades, so the
    /// shortfall compounds into buildings the player can never reach.
    #[test]
    fn every_captured_restyle_paid_the_town_something() {
        let ops: Vec<_> = retail_town_ops()
            .into_iter()
            .filter(|o| o["op"] == "style")
            .collect();
        assert!(ops.len() >= 120, "only {} restyles captured", ops.len());
        for o in &ops {
            let Some(delta) = clean(o) else { continue };
            assert!(
                delta > 0,
                "capture {} restyled and paid {delta}",
                o["captureId"]
            );
        }
    }

    /// …and we now pay exactly what retail paid, for every captured combination.
    ///
    /// The grant depends only on `(type, level, newStyle)`: the fixture holds the
    /// same change in both directions and the amount does not vary with what the
    /// building was wearing before.
    #[test]
    fn a_restyle_pays_what_retail_paid_for_that_style() {
        let table = upgrades();
        let measured = measured_styles();
        let id = Uuid::parse_str(BID).unwrap();
        let mut checked = 0;
        for o in retail_town_ops() {
            if o["op"] != "style" || !o["buildingKnown"].as_bool().unwrap_or(false) {
                continue;
            }
            let Some(delta) = clean(&o) else { continue };
            let b = &o["building"];
            let (Some(type_id), Some(style), Some(level)) = (
                b["typeId"].as_str(),
                b["styleId"].as_str(),
                b["level"].as_u64(),
            ) else {
                continue;
            };
            let town = town_with(type_id, o["previousStyleId"].as_str(), level);
            let ours = prestige_on_style_change(
                &table,
                &measured,
                &town,
                id,
                Uuid::parse_str(style).unwrap(),
            );
            assert_eq!(
                ours as i64, delta,
                "capture {}: restyling a {type_id} (level {level}) to {style} paid \
                 {delta} at retail, {ours} here",
                o["captureId"]
            );
            checked += 1;
        }
        assert!(checked >= 120, "only {checked} restyles checked");
    }

    /// The fallback path, for the style/level combinations no capture covers: the
    /// `building_upgrades.json` row. Checked on the TownHall, which is where the
    /// measurement and the table agree exactly, so the fallback is known-good
    /// there rather than merely unexercised.
    #[test]
    fn an_unmeasured_restyle_falls_back_to_the_building_table() {
        let table = upgrades();
        let id = Uuid::parse_str(BID).unwrap();
        let town = town_with("a6a2de53-d65c-445a-8b55-d2a73c15b635", None, 9);
        let style = Uuid::parse_str("c462a43a-0547-4cd0-a755-5c0aff0f74f8").unwrap();

        // Retail paid 546 for this exact restyle, and the table says 546.
        assert_eq!(
            prestige_on_style_change(&table, &json!({}), &town, id, style),
            546,
            "the table must carry the TownHall's measured value"
        );
        // An unknown style pays nothing rather than defaulting to something.
        assert_eq!(
            prestige_on_style_change(&table, &json!({}), &town, id, Uuid::from_u128(7)),
            0
        );
        // …as does a restyle of a building that is not in the town.
        assert_eq!(
            prestige_on_style_change(&table, &json!({}), &town, Uuid::from_u128(9), style),
            0
        );
    }

    /// Report #371: renovating the town wall paid Castle the LEAST. Every wall
    /// segment and the main gate must pay Castle > Stone > HalfTimber, at the
    /// APK's `_prestigeForStyle` (104 / 82 / 72 on a wall, 184 / 144 / 127 on the
    /// gate) — whether or not a capture measured that combination. The W00 wall
    /// was measured for all three styles and was right; W01-W03 and the gate fell
    /// through to `building_upgrades.json`, whose row for them is the PLACEMENT
    /// prestige (level 65/115 + style), so Stone paid 147 and Castle 104.
    #[test]
    fn every_wall_and_the_main_gate_pay_castle_most_and_halftimber_least() {
        const CASTLE: &str = "c462a43a-0547-4cd0-a755-5c0aff0f74f8";
        const STONE: &str = "1d6696b3-963b-48d4-8924-d43505cb2807";
        const HALF_TIMBER: &str = "aa133662-053d-434e-8779-3f2a41d1271e";
        let walls = [
            (
                "Wall_D00_W00",
                "52291bce-3585-49e5-85e4-afbdfa5ba422",
                [104, 82, 72],
            ),
            (
                "Wall_D00_W01",
                "488f91a9-7a3b-421e-82a9-e2571915beff",
                [104, 82, 72],
            ),
            (
                "Wall_D00_W02",
                "8c6f4962-6522-42fb-bfcb-f653da832d04",
                [104, 82, 72],
            ),
            (
                "Wall_D00_W03",
                "84bd568d-4009-4aa7-8984-22327a383277",
                [104, 82, 72],
            ),
            (
                "MainGate",
                "ce2b1c43-3391-499a-80cf-fc4fa6b92718",
                [184, 144, 127],
            ),
        ];
        let table = upgrades();
        let measured = measured_styles();
        let id = Uuid::parse_str(BID).unwrap();
        for (name, type_id, want) in walls {
            // Default (e3470241) is what an un-renovated wall wears.
            let town = town_with(type_id, Some("e3470241-04e6-4962-bc69-6a57f731b876"), 0);
            let paid = [CASTLE, STONE, HALF_TIMBER].map(|style| {
                prestige_on_style_change(
                    &table,
                    &measured,
                    &town,
                    id,
                    Uuid::parse_str(style).unwrap(),
                )
            });
            assert_eq!(
                paid, want,
                "{name}: Castle/Stone/HalfTimber restyle paid {paid:?}"
            );
        }
    }

    /// The general form: for every building, style and level the APK lists, a
    /// restyle pays the APK's `_prestigeForStyle` — except where a retail capture
    /// measured something else, which wins (one combination: a level-10 TownHall
    /// to Castle, measured at 546, the level-9 value).
    #[test]
    fn a_restyle_pays_the_apk_style_prestige_unless_retail_measured_otherwise() {
        let table = upgrades();
        let measured = measured_styles();
        let id = Uuid::parse_str(BID).unwrap();
        let mut checked = 0;
        let mut overridden = Vec::new();
        for (type_id, b) in &crate::town_construction::data().buildings {
            for (style, levels) in &b.styles {
                for (level, &apk) in levels.prestige_for_style.iter().enumerate() {
                    let town = town_with(&type_id.to_string(), None, level as u64);
                    let ours = prestige_on_style_change(&table, &measured, &town, id, *style);
                    if ours != apk {
                        overridden.push(format!("{type_id}/{level}/{style}"));
                        assert_eq!(
                            measured["grants"][format!("{type_id}/{level}/{style}")].as_u64(),
                            Some(ours),
                            "{type_id} level {level} -> {style}: paid {ours}, APK says {apk}, \
                             and no capture measured it"
                        );
                    }
                    checked += 1;
                }
            }
        }
        assert!(checked > 200, "only {checked} style rows checked");
        assert_eq!(
            overridden,
            ["a6a2de53-d65c-445a-8b55-d2a73c15b635/10/c462a43a-0547-4cd0-a755-5c0aff0f74f8"],
            "only the measured TownHall/10/Castle restyle may differ from the APK"
        );
    }

    /// The shape of the completion fix without a database, plus its two failure
    /// modes: an unknown building type and an absent building both pay zero rather
    /// than panicking or falling through to whatever is first in the table.
    #[test]
    fn completing_an_unknown_building_pays_nothing() {
        let table = upgrades();
        let id = Uuid::parse_str(BID).unwrap();

        // Forge level 1 — 180, measured on capture 11405.
        let mut forge = town_with(
            "26fdb92f-a4df-4928-a97b-dee8699af605",
            Some("aa133662-053d-434e-8779-3f2a41d1271e"),
            1,
        );
        assert_eq!(prestige_on_complete(&table, &mut forge, id), 180);

        let mut unknown = town_with("00000000-0000-0000-0000-000000000001", None, 1);
        assert_eq!(prestige_on_complete(&table, &mut unknown, id), 0);
        assert_eq!(
            prestige_on_complete(&table, &mut forge, Uuid::from_u128(999)),
            0
        );
    }

    /// The structural half of the rule: only the two handlers that retail pays
    /// from may pay.
    ///
    /// The fixture tests above prove what retail did; nothing in them re-reads our
    /// handlers, because those need a database. So the invariant is checked the
    /// way `route_registration.rs` checks its own — by reading the source. Adding
    /// `apply_prestige_and_level_up` back into `place` or `upgrade` compiles, ships
    /// and silently re-inflates every town; this fails instead.
    #[test]
    fn only_completing_and_restyling_may_pay_the_town() {
        // Only the non-test source: this test quotes the name it is looking for,
        // both in its prose and in `needle`, and would otherwise find itself.
        let whole = include_str!("town.rs");
        let src = match whole.find("\n#[cfg(test)]") {
            Some(i) => &whole[..i],
            None => whole,
        };

        // Find each call site and walk backwards to the enclosing `pub async fn`.
        let mut callers = Vec::new();
        // `level_town_and_stamp_offer` is the prestige plus the d49 offer stamp.
        for needle in [
            "apply_prestige_and_level_up(",
            "level_town_and_stamp_offer(",
        ] {
            let mut from = 0;
            while let Some(i) = src[from..].find(needle) {
                let at = from + i;
                from = at + needle.len();
                // Skip the definition itself.
                if src[..at].ends_with("fn ") {
                    continue;
                }
                let owner = src[..at]
                    .rmatch_indices("pub async fn ")
                    .next()
                    .map(|(j, _)| {
                        let rest = &src[j + "pub async fn ".len()..];
                        rest[..rest.find('(').unwrap_or(0)].to_string()
                    })
                    .unwrap_or_default();
                if !owner.is_empty() && !callers.contains(&owner) {
                    callers.push(owner);
                }
            }
        }
        callers.sort();
        assert_eq!(
            callers,
            vec![
                "complete_building".to_string(),
                "set_building_style".to_string()
            ],
            "town experience may only be granted where retail granted it — \
             `complete` and `styles/<id>`, never `place`, `upgrade` or `destroy`"
        );
    }

    /// Placing is not upgrading, and retail's wire says so.
    ///
    /// MEASURED: all 33 captured placements leave the building `BUILDING` and all
    /// 72 captured upgrades leave it `UPGRADING`. We used `UPGRADING` for both, so
    /// a brand-new building announced itself as an upgrade of something that was
    /// never there. Found by placing one against a running server and reading the
    /// state back, which no unit test was doing.
    #[test]
    fn placing_says_building_and_upgrading_says_upgrading() {
        let mut place = 0;
        let mut upgrade = 0;
        for o in retail_town_ops() {
            let Some(state) = o["building"]["state"].as_str() else {
                continue;
            };
            match o["op"].as_str().unwrap() {
                "place" => {
                    assert_eq!(state, "BUILDING", "capture {}", o["captureId"]);
                    place += 1;
                }
                "upgrade" => {
                    assert_eq!(state, "UPGRADING", "capture {}", o["captureId"]);
                    upgrade += 1;
                }
                _ => {}
            }
        }
        assert!(
            place >= 30 && upgrade >= 70,
            "{place} places, {upgrade} upgrades"
        );

        // And our two writers agree with that.
        let mut b = json!({ "id": "x", "level": 2, "state": "NORMAL" });
        apply_upgrade_transition(&mut b, 3, 1000, 0);
        assert_eq!(b["state"], "UPGRADING", "an upgrade is an upgrade");

        let seg = Uuid::from_u128(5);
        let mut town = json!({
            "levelInfo": {"level": 1},
            "districts": [{ "segments": { seg.to_string(): {"id": seg.to_string()} } }]
        });
        let placed = Uuid::from_u128(6);
        insert_building(
            &mut town,
            seg,
            placed,
            Uuid::from_u128(7),
            Uuid::from_u128(8),
            0,
            0,
            900,
            0,
        )
        .expect("the segment exists");
        assert_eq!(
            town["districts"][0]["segments"][seg.to_string()]["buildings"][placed.to_string()]["state"],
            "BUILDING",
            "a placement is a build, not an upgrade"
        );
    }
}

/// Tracker #287: what placing, upgrading, finishing and destroying a building
/// costs and pays, against retail's own numbers.
///
/// Each payout test also runs the PREVIOUS rule (`old_*`, the code as it was)
/// and asserts it gets the retail number wrong — so these fail on the old
/// behaviour rather than merely agreeing with the new one.
#[cfg(test)]
mod construction_rules {
    use super::*;
    use serde_json::json;

    const DISTRICT: &str = "9a12c0d3-218c-4ef2-b78c-b6e3bca60719";
    const TIMBER: &str = "aa133662-053d-434e-8779-3f2a41d1271e";
    const CASTLE: &str = "c462a43a-0547-4cd0-a755-5c0aff0f74f8";
    const TOWN_HALL: &str = "a6a2de53-d65c-445a-8b55-d2a73c15b635";
    const FORGE: &str = "26fdb92f-a4df-4928-a97b-dee8699af605";
    const ALCHEMIST: &str = "e1dd10fc-8b14-4288-9b23-99b0d58388de";
    const HOUSE_A: &str = "597f678f-b49e-4559-96a8-266aafeca6ad";
    const HOUSE_B: &str = "bfd7213e-b988-4237-8847-5e65e898f011";
    const HOUSE_C: &str = "c2edca96-f1d6-4867-b212-e7ff81517436";

    fn upgrades() -> Value {
        serde_json::from_str(include_str!("../../deploy/static/building_upgrades.json"))
            .expect("deploy/static/building_upgrades.json is valid JSON")
    }

    fn u(s: &str) -> Uuid {
        Uuid::parse_str(s).unwrap()
    }

    /// The completion payout as it was before #287: the level's own prestige.
    fn old_prestige_on_complete(table: &Value, town: &Value, id: Uuid) -> u64 {
        let (t, _, level) = read_building_facts(town, id).unwrap();
        lookup_level_cost(table, t, level, None, false)
            .unwrap()
            .prestige
    }

    /// A town of one district: `sites` is `(segment lots, lots already cleared,
    /// buildings as (typeId, startIndex, level, state))`. Building ids are
    /// `Uuid::from_u128(segment * 10 + k)`.
    fn town(sites: &[(usize, usize, &[(&str, u64, u64, &str)])]) -> Value {
        let mut segments = serde_json::Map::new();
        for (i, (lots, cleared, buildings)) in sites.iter().enumerate() {
            let sid = Uuid::from_u128(1_000 + i as u128).to_string();
            let mut lc = vec![false; *lots];
            lc.iter_mut().take(*cleared).for_each(|l| *l = true);
            let mut bs = serde_json::Map::new();
            for (k, (ty, start, level, state)) in buildings.iter().enumerate() {
                let bid = Uuid::from_u128((i * 10 + k) as u128).to_string();
                bs.insert(
                    bid.clone(),
                    json!({ "id": bid, "typeId": ty, "styleId": TIMBER, "segmentGroupId": sid,
                            "level": level, "startIndex": start, "state": state }),
                );
            }
            segments.insert(
                sid.clone(),
                json!({ "id": sid, "lotsCleared": lc, "buildings": bs }),
            );
        }
        json!({
            "levelInfo": { "level": 0, "experiencePoints": 0 },
            "districts": [{ "id": DISTRICT, "segments": segments }]
        })
    }

    fn id(segment: usize, k: usize) -> Uuid {
        Uuid::from_u128((segment * 10 + k) as u128)
    }

    fn cleared(town: &Value) -> usize {
        town["districts"][0]["segments"]
            .as_object()
            .unwrap()
            .values()
            .flat_map(|s| s["lotsCleared"].as_array().unwrap().clone())
            .filter(|v| v == &json!(true))
            .count()
    }

    // ── Completion prestige ────────────────────────────────────────────────

    /// Retail's first completion in the corpus: the Town Hall, 525 = its
    /// level-0 400 + Timber 100 + the first site's 25 — which also takes the
    /// town to level 1 (500).
    #[test]
    fn the_town_hall_pays_525() {
        let table = upgrades();
        let mut t = town(&[(1, 0, &[(TOWN_HALL, 0, 0, "BUILDING")])]);
        assert_eq!(
            old_prestige_on_complete(&table, &t, id(0, 0)),
            400,
            "the old rule"
        );
        assert_eq!(prestige_on_complete(&table, &mut t, id(0, 0)), 525);
        assert_eq!(cleared(&t), 1, "its site is now cleared");
        assert_eq!(apply_prestige_and_level_up(&mut t, 525), 1);
    }

    /// The first Forge after the Town Hall: 138 (125 + Timber 13) + sites 2 and 3.
    #[test]
    fn the_first_forge_pays_376() {
        let table = upgrades();
        let mut t = town(&[
            (1, 1, &[(TOWN_HALL, 0, 0, "NORMAL")]),
            (2, 0, &[(FORGE, 0, 0, "BUILDING")]),
        ]);
        assert_eq!(
            old_prestige_on_complete(&table, &t, id(1, 0)),
            125,
            "the old rule"
        );
        assert_eq!(
            prestige_on_complete(&table, &mut t, id(1, 0)),
            376,
            "138 + 88 + 150"
        );
        assert_eq!(cleared(&t), 3);
    }

    /// Consecutive houses on fresh sites after Town Hall + Forge: 111 + site 4, 5, 6…
    #[test]
    fn each_house_on_a_new_site_pays_the_next_site() {
        let table = upgrades();
        let mut sites: Vec<(usize, usize, &[(&str, u64, u64, &str)])> = vec![
            (1, 1, &[(TOWN_HALL, 0, 0, "NORMAL")]),
            (2, 2, &[(FORGE, 0, 1, "NORMAL")]),
        ];
        let houses: [&[(&str, u64, u64, &str)]; 6] = [
            &[(HOUSE_A, 0, 0, "BUILDING")],
            &[(HOUSE_B, 0, 0, "BUILDING")],
            &[(HOUSE_C, 0, 0, "BUILDING")],
            &[(HOUSE_A, 0, 0, "BUILDING")],
            &[(HOUSE_B, 0, 0, "BUILDING")],
            &[(HOUSE_A, 0, 0, "BUILDING")],
        ];
        sites.extend(houses.iter().map(|h| (1usize, 0usize, *h)));
        let mut t = town(&sites);
        let paid: Vec<u64> = (2..8)
            .map(|s| prestige_on_complete(&table, &mut t, id(s, 0)))
            .collect();
        assert_eq!(paid, vec![324, 386, 449, 511, 574, 636]);
        let old: Vec<u64> = (2..8)
            .map(|s| old_prestige_on_complete(&table, &town(&sites), id(s, 0)))
            .collect();
        assert_eq!(
            old,
            vec![100; 6],
            "the old rule paid every house the same 100"
        );
    }

    /// A rebuild on a site already cleared pays only the building: 138 for a
    /// Forge, 111 for a house. A second Forge on two NEW sites, with three
    /// cleared before it, pays 138 + 213 + 275 = 626.
    #[test]
    fn cleared_sites_pay_once_and_new_ones_continue_the_count() {
        let table = upgrades();
        let mut t = town(&[
            (1, 1, &[(TOWN_HALL, 0, 0, "NORMAL")]),
            (2, 2, &[(FORGE, 0, 0, "BUILDING")]),
            (1, 1, &[(HOUSE_B, 0, 0, "BUILDING")]),
        ]);
        assert_eq!(prestige_on_complete(&table, &mut t, id(1, 0)), 138);
        assert_eq!(prestige_on_complete(&table, &mut t, id(2, 0)), 111);

        let mut t = town(&[
            (1, 1, &[(TOWN_HALL, 0, 0, "NORMAL")]),
            (2, 2, &[(FORGE, 0, 3, "NORMAL")]),
            (2, 0, &[(FORGE, 0, 0, "BUILDING")]),
        ]);
        assert_eq!(
            old_prestige_on_complete(&table, &t, id(2, 0)),
            125,
            "the old rule"
        );
        assert_eq!(prestige_on_complete(&table, &mut t, id(2, 0)), 626);
    }

    /// An UPGRADE finishing still pays its level's prestige alone, sites untouched.
    #[test]
    fn an_upgrade_completion_pays_the_level_only() {
        let table = upgrades();
        let mut t = town(&[(2, 0, &[(FORGE, 0, 1, "UPGRADING")])]);
        assert_eq!(prestige_on_complete(&table, &mut t, id(0, 0)), 180);
        assert_eq!(cleared(&t), 0);
    }

    // ── Placement / upgrade prices ─────────────────────────────────────────

    /// Retail placements (gold debited, timer set): the first Forge 600 / 5 s,
    /// the second 10,100 / 3,605 s; the first House B 350 / 360 s.
    #[test]
    fn placement_prices_climb_with_the_family_count() {
        let table = upgrades();
        let place =
            |t: &Value, ty: &str, style: &str| placement_cost(&table, t, u(ty), u(style)).unwrap();

        let empty = town(&[(1, 0, &[])]);
        let first = place(&empty, FORGE, TIMBER);
        assert_eq!((first.gold, first.construction_time_ms), (600, 5_000));
        let old = lookup_level_cost(&table, u(FORGE), 0, Some(u(TIMBER)), true).unwrap();
        assert_eq!(
            (old.gold, old.construction_time_ms),
            (15_000, 3_600_000),
            "the old rule"
        );
        assert_eq!(
            first.materials.len(),
            old.materials.len(),
            "materials are unchanged"
        );

        let one = town(&[(2, 2, &[(FORGE, 0, 0, "BUILDING")])]);
        let second = place(&one, FORGE, TIMBER);
        assert_eq!(
            (second.gold, second.construction_time_ms),
            (10_100, 3_605_000)
        );

        let house = place(&empty, HOUSE_B, TIMBER);
        assert_eq!((house.gold, house.construction_time_ms), (350, 360_000));
    }

    /// The three house types share one count: a Castle House A placed with ten
    /// mixed houses standing (some still building) costs constructionGold[10]
    /// 21,425 + Castle 3,000 = 24,425 over 18,300 s — measured on retail.
    #[test]
    fn houses_are_priced_as_one_family() {
        let table = upgrades();
        let ten: Vec<(usize, usize, &[(&str, u64, u64, &str)])> = vec![
            (1, 1, &[(HOUSE_B, 0, 0, "NORMAL")]),
            (1, 1, &[(HOUSE_C, 0, 2, "NORMAL")]),
            (1, 0, &[(HOUSE_B, 0, 0, "BUILDING")]),
            (1, 1, &[(HOUSE_A, 0, 1, "UPGRADING")]),
            (1, 1, &[(HOUSE_B, 0, 0, "NORMAL")]),
            (1, 1, &[(HOUSE_C, 0, 0, "NORMAL")]),
            (1, 1, &[(HOUSE_B, 0, 0, "NORMAL")]),
            (1, 1, &[(HOUSE_A, 0, 0, "NORMAL")]),
            (
                2,
                2,
                &[(HOUSE_B, 0, 0, "NORMAL"), (HOUSE_C, 1, 0, "NORMAL")],
            ),
            (2, 2, &[(FORGE, 0, 0, "NORMAL")]),
        ];
        let t = town(&ten);
        assert_eq!(crate::town_construction::family_count(&t, u(HOUSE_A)), 10);
        let c = placement_cost(&table, &t, u(HOUSE_A), u(CASTLE)).unwrap();
        assert_eq!((c.gold, c.construction_time_ms), (24_425, 18_300_000));
    }

    #[test]
    fn the_building_limit_is_enforced() {
        let table = upgrades();
        let two = town(&[
            (2, 2, &[(FORGE, 0, 1, "NORMAL")]),
            (2, 0, &[(FORGE, 0, 0, "BUILDING")]),
        ]);
        assert_eq!(
            placement_cost(&table, &two, u(FORGE), u(TIMBER)).unwrap_err(),
            CostError::LimitReached
        );
        assert!(
            placement_cost(&table, &two, u(ALCHEMIST), u(TIMBER)).is_ok(),
            "per type"
        );

        let houses: Vec<(usize, usize, &[(&str, u64, u64, &str)])> = (0..32)
            .map(|_| (1usize, 1usize, &[(HOUSE_B, 0, 0, "NORMAL")][..]))
            .collect();
        let full = town(&houses);
        assert_eq!(
            placement_cost(&table, &full, u(HOUSE_A), u(TIMBER)).unwrap_err(),
            CostError::LimitReached,
            "32 houses of any type"
        );
        use actix_web::ResponseError;
        assert_eq!(
            CostError::LimitReached.to_api().status_code(),
            StatusCode::CONFLICT
        );
    }

    /// Tracker #436: a building upgrade or placement started now ends at half of
    /// retail's `upgradeMs[L]` / `constructionMs[n]`, and the gem skip price is
    /// the price of that halved remaining time.
    #[test]
    fn report_436_a_building_started_now_ends_at_half_and_skips_at_its_price() {
        use blades_lib::economy::skip_time::SkipTimeCostTable;
        let table = upgrades();
        let skip = SkipTimeCostTable::from_static(&table).expect("shipped skip table");
        let now = 1_800_000_000_000u64;

        // Upgrade: Alchemist to level 1 is 1,500 s on retail.
        let cost = upgrade_cost(&table, u(ALCHEMIST), 1, Some(u(TIMBER))).unwrap();
        assert_eq!(
            cost.construction_time_ms, 1_500_000,
            "retail data unchanged"
        );
        let mut t = town(&[(2, 2, &[(ALCHEMIST, 0, 0, "NORMAL")])]);
        let bid = Uuid::from_u128(0);
        apply_upgrade_transition(
            find_building_mut(&mut t, bid).unwrap(),
            1,
            cost.construction_time_ms,
            now,
        );
        let remaining = remaining_construction_ms(&t, bid, now);
        assert_eq!(remaining, 750_000, "half of 1,500 s");

        // The skip price is the price of the halved time, and lower than retail's.
        let mut w = CompleteWallet::default();
        w.credit(GEMS, 1_000);
        let charged = charge_construction_speed_up(true, Some(&skip), &t, bid, now, &mut w)
            .expect("affordable");
        assert_eq!(charged, skip.cost_for_remaining_ms(750_000));

        // Placement: a second Forge is 3,605 s on retail.
        let mut t = town(&[(2, 2, &[(FORGE, 0, 1, "NORMAL")]), (2, 0, &[])]);
        let place = placement_cost(&table, &t, u(FORGE), u(TIMBER)).unwrap();
        assert_eq!(
            place.construction_time_ms, 3_605_000,
            "retail data unchanged"
        );
        let seg = Uuid::from_u128(1_001);
        let new_bid = Uuid::new_v4();
        insert_building(
            &mut t,
            seg,
            new_bid,
            u(FORGE),
            u(TIMBER),
            0,
            0,
            place.construction_time_ms,
            now,
        )
        .unwrap();
        assert_eq!(
            remaining_construction_ms(&t, new_bid, now),
            1_802_500,
            "half of 3,605 s"
        );
        // A 12-hour retail timer skipped at once cost 144 gems; started now it
        // has 6 hours on it, which the same table prices at 72.
        let mut t = town(&[(2, 2, &[(ALCHEMIST, 0, 0, "NORMAL")])]);
        apply_upgrade_transition(find_building_mut(&mut t, bid).unwrap(), 1, 43_200_000, now);
        assert_eq!(
            skip.cost_for_remaining_ms(43_200_000),
            vec![blades_lib::economy::Price::new(GEMS, 144)]
        );
        assert_eq!(
            skip.cost_for_remaining_ms(remaining_construction_ms(&t, bid, now)),
            vec![blades_lib::economy::Price::new(GEMS, 72)]
        );
    }

    /// Upgrade price = upgradeGold[L] + the worn style's gold, over upgradeMs[L].
    #[test]
    fn upgrades_use_the_apk_arrays() {
        let table = upgrades();
        let up =
            |ty: &str, level: u64| upgrade_cost(&table, u(ty), level, Some(u(TIMBER))).unwrap();
        let old = |ty: &str, level: u64| {
            lookup_level_cost(&table, u(ty), level, Some(u(TIMBER)), false).unwrap()
        };

        assert_eq!(up(HOUSE_B, 1).construction_time_ms, 1_200_000);
        assert_eq!(
            old(HOUSE_B, 1).construction_time_ms,
            900_000,
            "the old rule"
        );
        assert_eq!(up(HOUSE_B, 2).gold, 15_000 + 100);
        assert_eq!(old(HOUSE_B, 2).gold, 15_900 + 100, "the old rule");
        assert_eq!(up(HOUSE_C, 2).construction_time_ms, 2_280_000);
        assert_eq!(up(ALCHEMIST, 1).construction_time_ms, 1_500_000);
        assert_eq!(
            old(ALCHEMIST, 1).construction_time_ms,
            750_000,
            "the old rule"
        );
        assert_eq!(up(FORGE, 8).gold, 175_395 + 100);
        // Unchanged where the table already agreed, and the gate still applies.
        assert_eq!(up(FORGE, 1).gold, old(FORGE, 1).gold);
        assert_eq!(
            up(FORGE, 1).require_town_level,
            old(FORGE, 1).require_town_level
        );
        assert_eq!(
            upgrade_cost(&table, u(FORGE), 10, None).unwrap_err(),
            CostError::AtMaxLevel
        );
    }

    // ── Destroy ────────────────────────────────────────────────────────────

    /// destructionGold[n], n counting the family with the doomed building in
    /// it: 89 with two houses standing, 25 for the last one (retail, 20 of 20).
    /// Town XP and cleared sites are left exactly as they were.
    #[test]
    fn destroying_charges_the_apk_price_and_keeps_xp_and_sites() {
        let mut t = town(&[
            (1, 1, &[(HOUSE_B, 0, 0, "NORMAL")]),
            (1, 1, &[(HOUSE_A, 0, 0, "NORMAL")]),
        ]);
        t["levelInfo"] = json!({ "level": 1, "experiencePoints": 900 });
        let mut wallet = CompleteWallet::default();
        wallet.credit(GOLD, 100);
        let table = upgrades();
        let mut inv = blades_lib::user_data::CompleteInventory {
            backpack: Default::default(),
            loadout: Default::default(),
            treasury: Default::default(),
            overflow_treasury: Default::default(),
            backpack_version: 1,
            treasury_version: 0,
        };
        let mut tracker = InventoryChangeTracker::default();

        assert_eq!(
            charge_destruction(
                &mut t,
                id(0, 0),
                &table,
                0.1,
                false,
                &mut wallet,
                &mut inv,
                &mut tracker
            )
            .unwrap(),
            89
        );
        assert_eq!(wallet.balance(GOLD), 11);
        // 25 for the last house, and 11 gold cannot cover it: refused, untouched.
        assert!(
            charge_destruction(
                &mut t,
                id(1, 0),
                &table,
                0.1,
                false,
                &mut wallet,
                &mut inv,
                &mut tracker
            )
            .is_err()
        );
        assert!(
            find_building(&t, id(1, 0)).is_some(),
            "an unpaid destroy removes nothing"
        );
        assert_eq!(wallet.balance(GOLD), 11);
        wallet.credit(GOLD, 14);
        assert_eq!(
            charge_destruction(
                &mut t,
                id(1, 0),
                &table,
                0.1,
                false,
                &mut wallet,
                &mut inv,
                &mut tracker
            )
            .unwrap(),
            25
        );
        assert_eq!(wallet.balance(GOLD), 0);

        assert_eq!(
            t["levelInfo"],
            json!({ "level": 1, "experiencePoints": 900 })
        );
        assert_eq!(cleared(&t), 2, "cleared sites stay cleared");
        assert!(
            charge_destruction(
                &mut t,
                id(1, 0),
                &table,
                0.1,
                false,
                &mut wallet,
                &mut inv,
                &mut tracker
            )
            .is_err(),
            "404 once gone"
        );
    }

    // ── One-time backfill ──────────────────────────────────────────────────

    /// Town Hall + 2 Forges + 2 houses built under the old rules: 7 sites, so
    /// 25+88+150+213+275+338+400 = 1489, plus the level-0 Timber prestige each
    /// was never paid (TH 100, Forge 13 ×2, house 11 ×2 = 148). Runs once.
    #[test]
    fn the_backfill_credits_old_towns_once() {
        let table = upgrades();
        let mut t = town(&[
            (1, 0, &[(TOWN_HALL, 0, 0, "NORMAL")]),
            (2, 0, &[(FORGE, 0, 2, "NORMAL")]),
            (2, 0, &[(FORGE, 0, 1, "UPGRADING")]),
            (
                2,
                0,
                &[(HOUSE_A, 0, 0, "NORMAL"), (HOUSE_B, 1, 1, "NORMAL")],
            ),
            // Still being placed: its own completion pays it.
            (1, 0, &[(HOUSE_C, 0, 0, "BUILDING")]),
        ]);
        // Whatever the old rules already banked stays and is added to.
        t["levelInfo"] = json!({ "level": 1, "experiencePoints": 1150 });
        let mut state = blades_lib::server_state::ServerState::default();

        let grant = backfill_town_sites_once(&mut state, &mut t, &table);
        assert_eq!(grant, 1489 + 148);
        assert!(state.town_sites_backfilled);
        assert_eq!(t["levelInfo"]["experiencePoints"], json!(1150 + 1637));
        assert_eq!(t["levelInfo"]["level"], json!(2), "2787 ≥ 2500 → level 2");
        assert_eq!(cleared(&t), 7);

        // The marker stops a second run…
        assert_eq!(backfill_town_sites_once(&mut state, &mut t, &table), 0);
        // …and so do the cleared sites, even if the marker were lost.
        state.town_sites_backfilled = false;
        assert_eq!(backfill_town_sites_once(&mut state, &mut t, &table), 0);
        assert_eq!(t["levelInfo"]["experiencePoints"], json!(2787));

        // The unfinished house is paid when it finishes, numbered after the 7.
        assert_eq!(prestige_on_complete(&table, &mut t, id(4, 0)), 111 + 463);
    }

    /// A town that already had its sites cleared (transferred from retail)
    /// owes nothing, and a fresh default town owes nothing either.
    #[test]
    fn the_backfill_leaves_paid_towns_alone() {
        let table = upgrades();
        let mut t = town(&[
            (2, 2, &[(FORGE, 0, 5, "NORMAL")]),
            (1, 1, &[(TOWN_HALL, 0, 0, "NORMAL")]),
        ]);
        let before = t.clone();
        let mut state = blades_lib::server_state::ServerState::default();
        assert_eq!(backfill_town_sites_once(&mut state, &mut t, &table), 0);
        assert_eq!(t, before);
        assert!(state.town_sites_backfilled, "it still records that it ran");

        let mut fresh: Value =
            serde_json::from_str(include_str!("../../deploy/static/default_town.json")).unwrap();
        let mut state = blades_lib::server_state::ServerState::default();
        assert_eq!(
            backfill_town_sites_once(&mut state, &mut fresh, &table),
            0,
            "the walls and gate of the default town are not building sites"
        );
    }

    /// The marker round-trips through the stored JSON and old rows read as unset.
    #[test]
    fn the_backfill_marker_persists_in_server_state() {
        use blades_lib::server_state::ServerState;
        let old: ServerState = serde_json::from_str("{}").unwrap();
        assert!(!old.town_sites_backfilled);
        assert!(
            serde_json::to_value(&old)
                .unwrap()
                .get("townSitesBackfilled")
                .is_none()
        );
        let mut s = ServerState::default();
        s.town_sites_backfilled = true;
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["townSitesBackfilled"], json!(true));
        assert!(
            serde_json::from_value::<ServerState>(v)
                .unwrap()
                .town_sites_backfilled
        );
    }
}

/// Report #287: the town-level gate is the APK's, per style per level.
#[cfg(test)]
mod style_town_level {
    use super::*;
    use actix_web::ResponseError;

    const WORKSHOP: &str = "b6c023e6-3b81-497f-9c2c-f532ecff3bb2";
    const CASTLE: &str = "c462a43a-0547-4cd0-a755-5c0aff0f74f8";
    const TIMBER: &str = "aa133662-053d-434e-8779-3f2a41d1271e";
    const STONE: &str = "1d6696b3-963b-48d4-8924-d43505cb2807";

    fn u(s: &str) -> Uuid {
        Uuid::parse_str(s).unwrap()
    }

    fn shipped() -> Value {
        serde_json::from_str(include_str!("../../deploy/static/building_upgrades.json"))
            .expect("deploy/static/building_upgrades.json is valid JSON")
    }

    fn town_at(level: u64) -> Value {
        json!({ "levelInfo": { "level": level, "experiencePoints": 0 }, "districts": [] })
    }

    /// What the server now asks: placement at level 0, an upgrade above it.
    fn current_gate(bu: &Value) -> impl Fn(Uuid, Uuid, u64) -> u64 + '_ {
        move |t, s, l| {
            let cost = if l == 0 {
                placement_cost(bu, &town_at(0), t, s)
            } else {
                upgrade_cost(bu, t, l, Some(s))
            };
            cost.unwrap_or_else(|e| panic!("{t}/{s}/{l}: {e:?}"))
                .require_town_level
        }
    }

    /// The rule before #287: the level row's requirement, raised to the chosen
    /// style row's when that is higher.
    fn old_max_gate(bu: &Value) -> impl Fn(Uuid, Uuid, u64) -> u64 + '_ {
        move |t, s, l| {
            let row = &bu["buildings"][t.to_string()]["levels"][l.to_string()];
            let base = row["requireTownLevel"].as_u64().unwrap_or(0);
            let style = row["styleInputs"][s.to_string()]["requireTownLevel"].as_u64();
            style.map_or(base, |v| base.max(v))
        }
    }

    /// The tracker #287 situation, as a predicate over a gate rule: a level-3
    /// town may place a Workshop in Timber and in Stone, and may not in Castle.
    fn workshop_menu_holds(gate: &dyn Fn(Uuid, Uuid, u64) -> u64) -> bool {
        let at3 = |s: &str| gate(u(WORKSHOP), u(s), 0) <= 3;
        at3(TIMBER) && at3(STONE) && !at3(CASTLE)
    }

    #[test]
    fn a_level_3_town_places_a_timber_workshop_and_is_refused_a_castle_one() {
        let bu = shipped();
        let town = town_at(3);
        for style in [TIMBER, STONE] {
            let cost = placement_cost(&bu, &town, u(WORKSHOP), u(style)).unwrap();
            assert_eq!(cost.require_town_level, 3, "style {style}");
            assert_eq!(check_town_level(&cost, &town), Ok(()), "style {style}");
        }

        let castle = placement_cost(&bu, &town, u(WORKSHOP), u(CASTLE)).unwrap();
        let refused = check_town_level(&castle, &town).unwrap_err();
        assert_eq!(refused, CostError::TownLevelTooLow { need: 5, have: 3 });
        let api = refused.to_api();
        assert_eq!(api.status_code(), StatusCode::CONFLICT);
        assert_eq!(api.error_code(), 3);
        // ...and a level-5 town gets the Castle one.
        assert_eq!(check_town_level(&castle, &town_at(5)), Ok(()));
    }

    /// An upgrade is gated by the style the building already wears: a Timber
    /// Workshop goes to level 1 and 2 at town level 3, a Castle one waits for 5.
    #[test]
    fn an_upgrade_is_gated_by_the_buildings_current_style() {
        let bu = shipped();
        let town = town_at(3);
        for level in [1, 2] {
            let timber = upgrade_cost(&bu, u(WORKSHOP), level, Some(u(TIMBER))).unwrap();
            assert_eq!(timber.require_town_level, 3, "Timber L{level}");
            assert_eq!(check_town_level(&timber, &town), Ok(()));
            let castle = upgrade_cost(&bu, u(WORKSHOP), level, Some(u(CASTLE))).unwrap();
            assert_eq!(castle.require_town_level, 5, "Castle L{level}");
            assert!(check_town_level(&castle, &town).is_err());
        }
        // Level 3 is town level 4 in Timber/Stone, 5 in Castle.
        assert_eq!(
            upgrade_cost(&bu, u(WORKSHOP), 3, Some(u(STONE)))
                .unwrap()
                .require_town_level,
            4
        );
        // A building with no style on record keeps the table's level value.
        assert_eq!(
            upgrade_cost(&bu, u(WORKSHOP), 1, None)
                .unwrap()
                .require_town_level,
            bu["buildings"][WORKSHOP]["levels"]["1"]["requireTownLevel"]
                .as_u64()
                .unwrap()
        );
    }

    /// Identity: for EVERY building, style and level the APK lists, the gate
    /// the server applies is the APK's `_requireTownLevel` — nothing from
    /// `building_upgrades.json` leaks through. The embedded table is the APK
    /// extraction (regenerate with `script/extract_building_construction.py`);
    /// the Workshop's first three levels are pinned as literals from the dump.
    #[test]
    fn every_building_style_level_gate_is_the_apks() {
        let bu = shipped();
        let gate = current_gate(&bu);
        let apk = crate::town_construction::data();
        let mut checked = 0;
        for (type_id, building) in &apk.buildings {
            for (style_id, levels) in &building.styles {
                for (level, want) in levels.require_town_level.iter().enumerate() {
                    assert_eq!(
                        gate(*type_id, *style_id, level as u64),
                        *want,
                        "{type_id} style {style_id} level {level}"
                    );
                    checked += 1;
                }
            }
        }
        assert_eq!(checked, 218, "every (building, style, level) the APK lists");

        let w = apk.building(u(WORKSHOP)).unwrap();
        for (style, want) in [(CASTLE, [5, 5, 5]), (TIMBER, [3, 3, 3]), (STONE, [3, 3, 3])] {
            let got: Vec<u64> = (0..3)
                .map(|l| w.require_town_level(u(style), l).unwrap())
                .collect();
            assert_eq!(got, want, "Workshop {style}");
        }
    }

    /// Negative control: the same Workshop predicate under the old
    /// level-vs-style `max()` rule fails — it asks 5 of a Timber Workshop —
    /// so the tests above discriminate the fix rather than passing either way.
    #[test]
    fn the_old_max_rule_fails_the_workshop_test() {
        let bu = shipped();
        let old = old_max_gate(&bu);
        assert_eq!(old(u(WORKSHOP), u(TIMBER), 0), 5);
        assert!(!workshop_menu_holds(&old));
        assert!(workshop_menu_holds(&current_gate(&bu)));
    }
}

/// Can a FRESH level-1 character build? Reports #285 / #273 / #298.
///
/// A new character has no town of its own, so it is served `default_town.json`
/// — town level 0 — and the Forge the blacksmith asks for needs town level 1
/// ("Construction Level 1 required", #285). Retail got there through the Town
/// Hall: the first completion in the captured journey is the Town Hall, paying
/// 525 town XP and taking the town to level 1, and the very next placement is
/// the Forge at 600 gold (`deploy/retail-journey/town_ops.json`, captures
/// 6200-6405). These tests replay that path through the handlers' own pricing
/// and completion functions, starting from the default town every fresh
/// character is served.
#[cfg(test)]
mod fresh_level1_town {
    use super::*;

    const TOWN_HALL: &str = "a6a2de53-d65c-445a-8b55-d2a73c15b635";
    const FORGE: &str = "26fdb92f-a4df-4928-a97b-dee8699af605";
    const TIMBER: &str = "aa133662-053d-434e-8779-3f2a41d1271e";
    /// The segments retail placed them on (captures 6200 and 6405).
    const TOWN_HALL_SEGMENT: &str = "2a967439-6476-4974-940a-d6b1b7469eeb";
    const FORGE_SEGMENT: &str = "2eda57b7-3595-45b1-b1d2-cf8bec2edd7c";

    fn u(s: &str) -> Uuid {
        Uuid::parse_str(s).unwrap()
    }

    fn shipped_upgrades() -> Value {
        serde_json::from_str(include_str!("../../deploy/static/building_upgrades.json")).unwrap()
    }

    fn default_town() -> Value {
        serde_json::from_str(include_str!("../../deploy/static/default_town.json")).unwrap()
    }

    /// Place, then finish, exactly as `place_building` + `complete_building` do.
    fn place_and_complete(bu: &Value, town: &mut Value, ty: &str, segment: &str) -> u64 {
        let cost = placement_cost(bu, town, u(ty), u(TIMBER)).unwrap();
        check_town_level(&cost, town).expect("placement allowed at this town level");
        let id = Uuid::new_v4();
        insert_building(
            town,
            u(segment),
            id,
            u(ty),
            u(TIMBER),
            0,
            0,
            cost.construction_time_ms,
            0,
        )
        .expect("the segment exists in the default town");
        let prestige = prestige_on_complete(bu, town, id);
        apply_complete_transition(find_building_mut(town, id).unwrap());
        apply_prestige_and_level_up(town, prestige);
        prestige
    }

    #[test]
    fn a_fresh_town_reaches_the_forge_through_the_town_hall() {
        let bu = shipped_upgrades();
        let mut town = default_town();
        assert_eq!(
            town_level(&town),
            0,
            "a fresh character's town starts at level 0"
        );

        // #285 as reported: the Forge is refused at level 0.
        let forge = placement_cost(&bu, &town, u(FORGE), u(TIMBER)).unwrap();
        assert!(
            matches!(
                check_town_level(&forge, &town),
                Err(CostError::TownLevelTooLow { need: 1, have: 0 })
            ),
            "the Forge needs town level 1"
        );

        // The Town Hall is open at level 0, at retail's price (capture 6200: -200 gold).
        let hall = placement_cost(&bu, &town, u(TOWN_HALL), u(TIMBER)).unwrap();
        assert_eq!(hall.require_town_level, 0);
        assert_eq!(hall.gold, 200);

        let paid = place_and_complete(&bu, &mut town, TOWN_HALL, TOWN_HALL_SEGMENT);
        assert_eq!(paid, 525, "retail's first completion (capture 6202)");
        assert_eq!(town_level(&town), 1, "525 >= 500: town level 1");

        // Now the Forge goes up, at retail's price (capture 6405: -600 gold).
        let forge = placement_cost(&bu, &town, u(FORGE), u(TIMBER)).unwrap();
        check_town_level(&forge, &town).expect("the Forge is buildable at town level 1");
        assert_eq!(forge.gold, 600);
        place_and_complete(&bu, &mut town, FORGE, FORGE_SEGMENT);
    }

    /// The towns production already holds in exactly #285's state: a Town Hall
    /// finished under the old rule, which paid it 400 rather than 525 and left
    /// the town at level 0 (seven server-provisioned level-2..5 characters, all
    /// `{"level": 0, "experiencePoints": 400}`). The one-time backfill pays the
    /// style and site points they were missed, which crosses level 1.
    #[test]
    fn a_town_stuck_at_400_is_lifted_to_level_one_by_the_backfill() {
        let bu = shipped_upgrades();
        let mut town = default_town();
        town["levelInfo"] = json!({ "level": 0, "experiencePoints": 400 });
        let seg = &mut town["districts"][0]["segments"][TOWN_HALL_SEGMENT];
        assert_eq!(seg["lotsCleared"], json!([false]));
        // Verbatim shape of the stuck production rows.
        seg["buildings"] = json!({ "81b97ccf-7424-4626-9fa4-f431bd291936": {
            "id": "81b97ccf-7424-4626-9fa4-f431bd291936", "level": 0, "state": "NORMAL",
            "typeId": TOWN_HALL, "styleId": TIMBER, "customized": false, "startIndex": 0,
            "segmentGroupId": TOWN_HALL_SEGMENT, "constructionEnd": 0 } });

        let mut state = blades_lib::server_state::ServerState::default();
        assert_eq!(backfill_town_sites_once(&mut state, &mut town, &bu), 125);
        assert_eq!(
            town["levelInfo"],
            json!({ "level": 1, "experiencePoints": 525 })
        );
        let forge = placement_cost(&bu, &town, u(FORGE), u(TIMBER)).unwrap();
        check_town_level(&forge, &town).expect("the Forge is unlocked");
    }
}

/// Report #307: a fresh level-1 character could not place the Town Hall —
/// every attempt was 400 / code 5, insufficient materials.
///
/// The charging RULE was right and the TABLE was wrong. Retail charges a
/// placement the level's `buildInputs` plus the chosen style's `styleInputs`
/// (47 of 47 clean non-Town-Hall placements in `town_materials.json`), and the
/// APK agrees for every building type. But `building_upgrades.json` held the
/// Town Hall's level-0 `buildInputs` as 104 / 50 / 48 — the Timber TOTAL
/// retail charged in capture 6200 — where the APK's
/// `BuildingConstructionDataList` has 87 / 42 / 40 for every style. Adding the
/// Timber row (17 / 8 / 8) on top asked for 121 / 58 / 56; the tester held 52
/// of the 58 limestone.
///
/// These read the shipped table and the retail fixture, so they fail on the
/// old table rather than merely agreeing with the new one.
#[cfg(test)]
mod placement_materials {
    use super::*;
    use std::collections::HashMap;

    const TOWN_HALL: &str = "a6a2de53-d65c-445a-8b55-d2a73c15b635";
    const TIMBER: &str = "aa133662-053d-434e-8779-3f2a41d1271e";
    const LUMBER: &str = "e7193116-d761-479b-8a20-5633737977f5";
    const LIMESTONE: &str = "fd67bbc6-20f4-44a3-9614-28265ebb8c67";
    const COPPER: &str = "42d91529-c88b-4c5b-815b-b55508b4e7ef";

    fn u(s: &str) -> Uuid {
        Uuid::parse_str(s).unwrap()
    }

    fn shipped_upgrades() -> Value {
        serde_json::from_str(include_str!("../../deploy/static/building_upgrades.json")).unwrap()
    }

    fn default_town() -> Value {
        serde_json::from_str(include_str!("../../deploy/static/default_town.json")).unwrap()
    }

    /// Retail's consumption per place / upgrade / restyle, every captured
    /// player. See `extract_town_materials` in `script/extract_journey_fixtures.py`.
    fn retail(op: &str) -> Vec<Value> {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../deploy/retail-journey/town_materials.json");
        let raw = std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{p:?}: {e}"));
        let json: Value = serde_json::from_str(&raw).expect("valid town_materials.json");
        json["observations"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|o| o["op"] == op && o["clean"] == true)
            .cloned()
            .collect()
    }

    fn materials(cost: &LevelCost) -> HashMap<Uuid, u64> {
        cost.materials
            .iter()
            .copied()
            .filter(|(_, q)| *q > 0)
            .collect()
    }

    /// Every item retail's response listed was consumed in exactly the amount we
    /// charge. An item that dropped to zero can be missing from the response, so
    /// this checks retail's items, not the length of our list.
    fn disagreements(ours: &HashMap<Uuid, u64>, o: &Value) -> Option<String> {
        let theirs = o["materials"].as_object().unwrap();
        let off: Vec<String> = theirs
            .iter()
            .filter(|(k, v)| ours.get(&u(k)).copied().unwrap_or(0) != v.as_u64().unwrap())
            .map(|(k, v)| format!("{}: retail {v}, ours {:?}", &k[..8], ours.get(&u(k))))
            .collect();
        (!off.is_empty()).then(|| format!("capture {}: {}", o["captureId"], off.join(", ")))
    }

    #[test]
    fn the_town_hall_costs_what_retail_charged_for_it() {
        // Captures 6200 and 62991, two players: 104 / 50 / 48 and 200 gold.
        let cost = placement_cost(
            &shipped_upgrades(),
            &default_town(),
            u(TOWN_HALL),
            u(TIMBER),
        )
        .unwrap();
        assert_eq!(
            materials(&cost),
            HashMap::from([(u(LUMBER), 104), (u(LIMESTONE), 50), (u(COPPER), 48)]),
        );
        assert_eq!(
            cost.gold, 200,
            "construction gold 0 + the Timber style's 200"
        );
    }

    #[test]
    fn a_player_holding_exactly_retails_price_can_place_the_town_hall() {
        let cost = placement_cost(
            &shipped_upgrades(),
            &default_town(),
            u(TOWN_HALL),
            u(TIMBER),
        )
        .unwrap();
        let mut wallet = CompleteWallet::default();
        wallet.credit(GOLD, 200);
        let mut inv = blades_lib::user_data::CompleteInventory {
            backpack: Default::default(),
            loadout: Default::default(),
            treasury: Default::default(),
            overflow_treasury: Default::default(),
            backpack_version: 1,
            treasury_version: 0,
        };
        inv.backpack.stackable_items.add(u(LUMBER), 104);
        inv.backpack.stackable_items.add(u(LIMESTONE), 50);
        inv.backpack.stackable_items.add(u(COPPER), 48);
        let mut tracker = InventoryChangeTracker::default();

        charge_cost(&cost, false, &mut wallet, &mut inv, &mut tracker)
            .expect("104 / 50 / 48 and 200 gold is exactly retail's price");
        assert_eq!(wallet.balance(GOLD), 0);
        for m in [LUMBER, LIMESTONE, COPPER] {
            assert_eq!(inv.backpack.stackable_items.count(u(m)), 0, "{m}");
        }
    }

    #[test]
    fn every_clean_retail_placement_paid_the_level_plus_the_chosen_style() {
        let bu = shipped_upgrades();
        let obs = retail("place");
        assert!(
            obs.len() >= 49,
            "only {} clean placements in the fixture",
            obs.len()
        );
        let wrong: Vec<String> = obs
            .iter()
            .filter_map(|o| {
                let ty = u(o["typeId"].as_str().unwrap());
                let style = u(o["styleId"].as_str().unwrap());
                let cost = placement_cost(&bu, &json!({}), ty, style).unwrap();
                disagreements(&materials(&cost), o)
            })
            .collect();
        assert!(
            wrong.is_empty(),
            "{} of {} placements disagree:\n{}",
            wrong.len(),
            obs.len(),
            wrong.join("\n")
        );
    }

    /// The control for #160's rule: an upgrade pays the level and never the
    /// style it already wears.
    #[test]
    fn every_clean_retail_upgrade_paid_the_level_only() {
        let bu = shipped_upgrades();
        let obs = retail("upgrade");
        assert!(
            obs.len() >= 70,
            "only {} clean upgrades in the fixture",
            obs.len()
        );
        let wrong: Vec<String> = obs
            .iter()
            .filter_map(|o| {
                let ty = u(o["typeId"].as_str().unwrap());
                let style = o["styleId"].as_str().map(u);
                let level = o["level"].as_u64().unwrap();
                let cost = upgrade_cost(&bu, ty, level, style).unwrap();
                disagreements(&materials(&cost), o)
            })
            .collect();
        assert!(
            wrong.is_empty(),
            "{} of {} upgrades disagree:\n{}",
            wrong.len(),
            obs.len(),
            wrong.join("\n")
        );
    }
}

/// Report #320: a fresh level-1 character that named its town could not open
/// the Arena or the Guilds menu.
#[cfg(test)]
mod town_name_validation {
    use super::*;

    fn default_town() -> Value {
        serde_json::from_str(include_str!("../../deploy/static/default_town.json")).unwrap()
    }

    fn shipped_upgrades() -> Value {
        serde_json::from_str(include_str!("../../deploy/static/building_upgrades.json")).unwrap()
    }

    fn flags(town: &Value) -> u64 {
        town["validationFlags"].as_u64().unwrap()
    }

    /// The client's `TownNameNeedsRevalidating`, as disassembled at RVA
    /// 0x1A315F8: a named town whose bit 0 is clear. While it is true the main
    /// menu's Arena and Guilds buttons stop at the validator.
    fn client_blocks_arena_and_guilds(town: &Value) -> bool {
        let named = town["name"].as_str().is_some_and(|n| !n.is_empty());
        named && flags(town) & 1 == 0
    }

    #[test]
    fn the_default_town_is_unnamed_and_unvalidated_as_on_retail() {
        // Retail served 0 on all 6 unnamed-town responses in the snapshot; this
        // is the state a fresh character starts in, and it does not block.
        let town = default_town();
        assert!(
            town["name"].as_str().is_none_or(str::is_empty),
            "the default town is unnamed"
        );
        assert_eq!(flags(&town), 0);
        assert!(!client_blocks_arena_and_guilds(&town));
    }

    #[test]
    fn naming_a_fresh_town_validates_it_as_retail_did() {
        // Captures 6207 ("Gensokyo") and 62998 ("Prkiland"): the response town
        // carries the new name and validationFlags 1.
        let mut town = default_town();
        name_town(&mut town, "moonbase");
        assert_eq!(town["name"], json!("moonbase"));
        assert_eq!(flags(&town), 1);
        assert!(
            !client_blocks_arena_and_guilds(&town),
            "naming the town must not lock the Arena and Guilds menus"
        );
    }

    #[test]
    fn a_town_stranded_by_320_heals_on_load_even_after_the_site_backfill() {
        // newmunk on prod: "moonbase", validationFlags 0, and — like every
        // character that has loaded a town since #287 — the backfill marker set.
        let mut town = default_town();
        town["name"] = json!("moonbase");
        let mut state = blades_lib::server_state::ServerState::default();
        state.town_sites_backfilled = true;
        assert!(
            client_blocks_arena_and_guilds(&town),
            "precondition: the #320 shape"
        );

        assert!(
            repair_town_on_load(&mut state, &mut town, &shipped_upgrades(), |_| 0),
            "the healed town must be written back"
        );
        assert_eq!(flags(&town), 1);
        assert!(!client_blocks_arena_and_guilds(&town));

        // Idempotent: the next load writes nothing.
        assert!(!repair_town_on_load(
            &mut state,
            &mut town,
            &shipped_upgrades(),
            |_| 0
        ));
    }

    #[test]
    fn the_repair_leaves_unnamed_and_already_validated_towns_alone() {
        let mut unnamed = default_town();
        assert!(!mark_named_town_validated(&mut unnamed));
        assert_eq!(flags(&unnamed), 0, "an unnamed retail town is 0, not 1");

        let mut validated = default_town();
        validated["name"] = json!("Mbase");
        validated["validationFlags"] = json!(3);
        assert!(!mark_named_town_validated(&mut validated));
        assert_eq!(flags(&validated), 3, "other bits are kept");
    }

    #[test]
    fn a_mutation_persists_the_healed_flag() {
        // A building response returns the stored town; if `take_town` did not
        // heal it, the next build would push the stale 0 back to the client.
        let src = include_str!("town.rs");
        // `take_town` delegates to `take_town_with`, which holds the repairs.
        let start = src
            .find("fn take_town_with(")
            .expect("take_town_with exists");
        let body = &src[start..start + src[start..].find("\n}\n").unwrap()];
        assert!(body.contains("mark_named_town_validated(&mut town)"));
    }
}

/// Report #330: a town built from scratch on our server had two Londs — every
/// second Forge, Enchanter, Alchemist and Workshop wore the first one's named
/// keeper instead of a generic shopkeeper.
///
/// Retail's rule, measured on the 2026-06-07 snapshot: the CLIENT picks the
/// keeper (`BuildingNPCsManager.GetNPCIndexForBuildingType`: the type's named NPC
/// while it is free, else an unused generic one) and sends it as `npcIndex`;
/// the server stores and returns it unchanged — 50 of 50 placements, six of them
/// non-zero (5, 10, 19, 1, 14, 18). Across 14 retail towns every shop type held
/// exactly one `npcIndex` 0, and all 37 second shops held a generic index in
/// 1..=20, never repeated within a town, even across types. We dropped the
/// field, so every shop loaded as index 0.
#[cfg(test)]
mod shop_npcs {
    use super::*;

    const FORGE: &str = "26fdb92f-a4df-4928-a97b-dee8699af605";
    const ENCHANTER: &str = "82108d94-ebf7-434f-8623-ca66d7504f27";
    const ALCHEMIST: &str = "e1dd10fc-8b14-4288-9b23-99b0d58388de";
    const WORKSHOP: &str = "b6c023e6-3b81-497f-9c2c-f532ecff3bb2";
    const HOUSE_A: &str = "597f678f-b49e-4559-96a8-266aafeca6ad";
    const TIMBER: &str = "aa133662-053d-434e-8779-3f2a41d1271e";

    fn u(s: &str) -> Uuid {
        Uuid::parse_str(s).unwrap()
    }

    fn building(id: u128, ty: &str, level: u64, npc: Option<u64>) -> (String, Value) {
        let id = Uuid::from_u128(id).to_string();
        let mut b = json!({
            "id": id, "typeId": ty, "styleId": TIMBER, "level": level,
            "startIndex": 0, "constructionEnd": 0, "customized": false, "state": "NORMAL",
        });
        if let Some(n) = npc {
            b["npcIndex"] = json!(n);
        }
        (id, b)
    }

    fn town_of(buildings: Vec<(String, Value)>) -> Value {
        let mut segs = serde_json::Map::new();
        for (i, (id, b)) in buildings.into_iter().enumerate() {
            let seg = Uuid::from_u128(10_000 + i as u128).to_string();
            segs.insert(seg.clone(), json!({ "id": seg, "buildings": { id: b } }));
        }
        json!({ "levelInfo": {"level": 9}, "districts": [{ "segments": segs }], "validationFlags": 0 })
    }

    fn npc_of(town: &Value, id: u128) -> Value {
        find_building_mut(&mut town.clone(), Uuid::from_u128(id)).unwrap()["npcIndex"].clone()
    }

    /// `(typeId, npcIndex)` of every shop, with an absent index as `None`.
    fn shop_npcs(town: &Value) -> Vec<(String, Option<u64>)> {
        let mut out = vec![];
        for d in town["districts"].as_array().unwrap() {
            for s in d["segments"].as_object().unwrap().values() {
                for b in s["buildings"]
                    .as_object()
                    .into_iter()
                    .flat_map(|b| b.values())
                {
                    let ty = b["typeId"].as_str().unwrap().to_string();
                    if [FORGE, ENCHANTER, ALCHEMIST, WORKSHOP].contains(&ty.as_str()) {
                        out.push((ty, b.get("npcIndex").and_then(Value::as_u64)));
                    }
                }
            }
        }
        out
    }

    /// What the player sees: a type's named keeper on more than one shop, or a
    /// generic keeper on two shops. An absent index loads as 0 on the client.
    fn duplicate_keepers(town: &Value) -> Vec<String> {
        let mut named: HashMap<String, u32> = HashMap::new();
        let mut generic: HashMap<u64, u32> = HashMap::new();
        for (ty, npc) in shop_npcs(town) {
            match npc.unwrap_or(0) {
                0 => *named.entry(ty).or_default() += 1,
                g => *generic.entry(g).or_default() += 1,
            }
        }
        let mut dups: Vec<String> = named
            .into_iter()
            .filter(|(_, n)| *n > 1)
            .map(|(ty, n)| format!("{n} named keepers of {ty}"))
            .collect();
        dups.extend(
            generic
                .into_iter()
                .filter(|(_, n)| *n > 1)
                .map(|(g, n)| format!("{n} shops share generic {g}")),
        );
        dups
    }

    /// newmunk on prod (character_versions 7a1588a4, built here from scratch):
    /// two of each shop, all eight without an `npcIndex`.
    fn newmunk_town() -> Value {
        town_of(vec![
            building(1, FORGE, 1, None),
            building(2, FORGE, 0, None),
            building(3, ENCHANTER, 0, None),
            building(4, ENCHANTER, 0, None),
            building(5, ALCHEMIST, 0, None),
            building(6, ALCHEMIST, 0, None),
            building(7, WORKSHOP, 0, None),
            building(8, WORKSHOP, 1, None),
            building(9, HOUSE_A, 0, None),
        ])
    }

    #[test]
    fn a_placed_building_keeps_the_npc_the_client_chose() {
        // Capture 10280: a second Forge, `npcIndex` 10 in the request, and the
        // building in retail's response carries `"npcIndex": 10`.
        let req: PlaceRequest = serde_json::from_value(json!({
            "buildingType": FORGE, "styleId": TIMBER,
            "segmentGroupId": "2a967439-6476-4974-940a-d6b1b7469eeb",
            "startIndex": 0, "npcIndex": 10, "gemsPayment": false,
        }))
        .unwrap();
        let seg = req.segment_group_id;
        let mut town =
            json!({ "districts": [{ "segments": { seg.to_string(): {"id": seg.to_string()} } }] });
        let id = Uuid::from_u128(42);
        insert_building(
            &mut town,
            seg,
            id,
            req.building_type,
            req.style_id,
            req.start_index,
            req.npc_index.unwrap_or(DEFAULT_SHOP_NPC),
            900,
            0,
        )
        .unwrap();
        let b = &town["districts"][0]["segments"][seg.to_string()]["buildings"][id.to_string()];
        assert_eq!(
            b["npcIndex"],
            json!(10),
            "retail echoes the client's npcIndex"
        );
    }

    #[test]
    fn a_first_shop_is_stored_with_its_named_keeper() {
        // 44 of the 50 retail placements sent 0 and got 0 back: the key is
        // present, not left for the client to default.
        let seg = Uuid::from_u128(5);
        let mut town =
            json!({ "districts": [{ "segments": { seg.to_string(): {"id": seg.to_string()} } }] });
        insert_building(
            &mut town,
            seg,
            Uuid::from_u128(6),
            u(FORGE),
            u(TIMBER),
            0,
            0,
            900,
            0,
        )
        .unwrap();
        assert_eq!(shop_npcs(&town), vec![(FORGE.to_string(), Some(0))]);
    }

    #[test]
    fn newmunks_town_gets_one_named_keeper_per_shop_type_on_load() {
        let mut town = newmunk_town();
        assert_eq!(
            duplicate_keepers(&town).len(),
            4,
            "precondition: two Londs and three more pairs"
        );

        assert!(
            assign_generic_shop_npcs(&mut town),
            "the repaired town must be written back"
        );
        assert!(
            duplicate_keepers(&town).is_empty(),
            "{:?}",
            duplicate_keepers(&town)
        );

        let npcs = shop_npcs(&town);
        assert!(
            npcs.iter().all(|(_, n)| n.is_some()),
            "every shop carries the key, as on retail"
        );
        for ty in [FORGE, ENCHANTER, ALCHEMIST, WORKSHOP] {
            let mine: Vec<u64> = npcs
                .iter()
                .filter(|(t, _)| t == ty)
                .map(|(_, n)| n.unwrap())
                .collect();
            assert_eq!(
                mine.iter().filter(|n| **n == 0).count(),
                1,
                "{ty}: one named keeper"
            );
            assert!(
                mine.iter()
                    .filter(|n| **n != 0)
                    .all(|n| GENERIC_SHOP_NPCS.contains(n)),
                "{ty}: the second keeper is from retail's generic range: {mine:?}"
            );
        }

        // Idempotent: the next load writes nothing.
        let before = town.clone();
        assert!(!assign_generic_shop_npcs(&mut town));
        assert_eq!(town, before);
    }

    #[test]
    fn the_shop_that_keeps_the_named_keeper_is_the_most_built_up_one() {
        // newmunk's Forge 183ef6a8 is level 1, its twin level 0: the upgraded one
        // is the shop the player has been using, so it keeps Lond.
        let mut town = newmunk_town();
        assign_generic_shop_npcs(&mut town);
        assert_eq!(npc_of(&town, 1), json!(0));
        assert_ne!(npc_of(&town, 2), json!(0));
        // A shop already stored with an explicit 0 keeps it over a keyless twin.
        let mut mixed = town_of(vec![
            building(1, FORGE, 9, None),
            building(2, FORGE, 0, Some(0)),
        ]);
        assign_generic_shop_npcs(&mut mixed);
        assert_eq!(npc_of(&mixed, 2), json!(0));
        assert_ne!(npc_of(&mixed, 1), json!(0));
    }

    #[test]
    fn a_retail_town_is_left_exactly_as_it_is() {
        // spacemunk's live town (imported from retail): each type one 0 and one
        // generic. Houses are not shops — retail houses all hold 0.
        let mut town = town_of(vec![
            building(1, FORGE, 9, Some(0)),
            building(2, FORGE, 9, Some(11)),
            building(3, ENCHANTER, 9, Some(4)),
            building(4, ENCHANTER, 9, Some(0)),
            building(5, ALCHEMIST, 9, Some(1)),
            building(6, ALCHEMIST, 9, Some(0)),
            building(7, WORKSHOP, 9, Some(8)),
            building(8, WORKSHOP, 9, Some(0)),
            building(9, HOUSE_A, 2, Some(0)),
            building(10, HOUSE_A, 2, Some(0)),
        ]);
        let before = town.clone();
        assert!(!assign_generic_shop_npcs(&mut town));
        assert_eq!(town, before);
    }

    #[test]
    fn a_generic_keeper_already_in_the_town_is_not_handed_out_again() {
        // The client draws generics from one pool for every type (no retail
        // town repeats one, even across types), so a repair must skip any the
        // town already uses. Occupy all but one of retail's 1..=20 and the
        // second Forge can only get the one left.
        let mut shops = vec![building(1, FORGE, 1, None), building(2, FORGE, 0, None)];
        for g in 1..=19u64 {
            shops.push(building(100 + g as u128, WORKSHOP, 1, Some(g)));
        }
        let mut town = town_of(shops);
        assert!(assign_generic_shop_npcs(&mut town));
        assert_eq!(npc_of(&town, 2), json!(20));
        assert!(
            duplicate_keepers(&town).is_empty(),
            "{:?}",
            duplicate_keepers(&town)
        );
    }

    #[test]
    fn every_load_and_every_mutation_runs_the_repair() {
        let src = include_str!("town.rs");
        for f in ["fn take_town_with(", "fn repair_town_on_load("] {
            let start = src.find(f).expect("exists");
            let body = &src[start..start + src[start..].find("\n}\n").unwrap()];
            assert!(
                body.contains("assign_generic_shop_npcs("),
                "{f} must run the #330 repair"
            );
        }
        let start = src.find("pub async fn get_town(").unwrap();
        let body = &src[start..start + src[start..].find("\n}\n").unwrap()];
        assert!(
            body.contains("assign_generic_shop_npcs(&mut town)"),
            "the served copy is repaired too"
        );
    }
}

/// Tracker #353 ("Sieger-Trophäe", Sephoris): a decoration paid no town
/// prestige. Retail paid it when the decoration was ACQUIRED — bought in the
/// store or from a merchant, or collected from a Workshop craft — never on
/// placement (the client's per-prop-type prestige table is declared but unused,
/// and 7 retail placements moved the town's XP by 0).
#[cfg(test)]
mod report353_decoration_prestige {
    use super::*;

    const TROPHY: u128 = 0x0db1411b;
    const LAMP: u128 = 2;
    const UNPAID: u128 = 3;

    fn xp_of(product: Uuid) -> u64 {
        match product.as_u128() {
            TROPHY => 80,
            LAMP => 12,
            _ => 0,
        }
    }

    fn town_at(xp: u64, level: u64) -> Value {
        json!({ "levelInfo": { "level": level, "experiencePoints": xp }, "name": "Seyda Neen",
                "validationFlags": 1, "districts": [] })
    }

    fn experience(town: &Value) -> u64 {
        town["levelInfo"]["experiencePoints"].as_u64().unwrap()
    }

    /// Sephoris on prod: three Fighters' Trophies bought, 0 prestige paid. The
    /// first town load after the fix pays the 240 owed, once.
    #[test]
    fn past_store_purchases_are_paid_once_on_load() {
        let mut state = blades_lib::server_state::ServerState::default();
        state
            .global_shop_purchases
            .insert(Uuid::from_u128(TROPHY), 3);
        state.global_shop_purchases.insert(Uuid::from_u128(LAMP), 2);
        state
            .global_shop_purchases
            .insert(Uuid::from_u128(UNPAID), 9);
        state.town_sites_backfilled = true;
        let mut town = town_at(72_667, 10);

        assert!(repair_town_on_load(
            &mut state,
            &mut town,
            &json!({}),
            xp_of
        ));
        assert_eq!(experience(&town), 72_667 + 3 * 80 + 2 * 12);
        assert!(state.store_town_xp_backfilled);

        // Idempotent: the next load pays nothing and writes nothing.
        assert!(!repair_town_on_load(
            &mut state,
            &mut town,
            &json!({}),
            xp_of
        ));
        assert_eq!(experience(&town), 72_667 + 264);
    }

    /// A town with no store purchases owes nothing; it only records the marker.
    #[test]
    fn a_town_without_store_purchases_is_left_alone() {
        let mut state = blades_lib::server_state::ServerState::default();
        let mut town = town_at(500, 1);
        assert_eq!(backfill_store_town_xp_once(&mut state, &mut town, xp_of), 0);
        assert_eq!(experience(&town), 500);
        assert!(state.store_town_xp_backfilled);
    }

    /// The backfill can level the town up, from the same thresholds a building
    /// completion uses.
    #[test]
    fn the_backfill_levels_the_town_up() {
        let mut state = blades_lib::server_state::ServerState::default();
        state
            .global_shop_purchases
            .insert(Uuid::from_u128(TROPHY), 1);
        let mut town = town_at(450, 0);
        assert_eq!(
            backfill_store_town_xp_once(&mut state, &mut town, xp_of),
            80
        );
        assert_eq!(
            town["levelInfo"]["level"], 1,
            "530 crosses the 500 threshold"
        );
    }

    /// The purchase sequence: take the town (backfilling history), pay this
    /// purchase, THEN count it. Paying 80 for the 4th trophy must leave the town
    /// exactly 4 x 80 up — never 5 x 80 — and a later load must pay nothing more.
    #[test]
    fn a_new_purchase_is_paid_exactly_once_alongside_the_backfill() {
        let mut state = blades_lib::server_state::ServerState::default();
        state
            .global_shop_purchases
            .insert(Uuid::from_u128(TROPHY), 3);
        state.town_sites_backfilled = true;
        let mut town = town_at(1_000, 1);

        // `take_town` → backfill; `credit_town_xp` → this purchase; then the count.
        backfill_store_town_xp_once(&mut state, &mut town, xp_of);
        apply_prestige_and_level_up(&mut town, 80);
        *state
            .global_shop_purchases
            .get_mut(&Uuid::from_u128(TROPHY))
            .unwrap() += 1;
        assert_eq!(experience(&town), 1_000 + 4 * 80);

        assert!(!repair_town_on_load(
            &mut state,
            &mut town,
            &json!({}),
            xp_of
        ));
        assert_eq!(experience(&town), 1_000 + 4 * 80);
    }

    /// The `town` block a prestige-paying response carries is retail's: level,
    /// name, validation flags — no districts.
    #[test]
    fn the_wire_block_is_retails_three_keys() {
        let wire = town_xp_wire(&town_at(77_352, 10));
        let mut keys: Vec<_> = wire.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, ["levelInfo", "name", "validationFlags"]);
        // An unnamed retail town (capture 16408) carried no `name`.
        let unnamed = town_xp_wire(&json!({"levelInfo": {"level": 0, "experiencePoints": 12},
                                           "validationFlags": 0, "districts": []}));
        assert!(unnamed.get("name").is_none());
    }

    fn body_of<'a>(src: &'a str, signature: &str) -> &'a str {
        let start = src
            .find(signature)
            .unwrap_or_else(|| panic!("{signature} exists"));
        &src[start..start + src[start..].find("\n}\n").unwrap()]
    }

    /// Both ways into a town — the owner's load and any mutation — run the store
    /// backfill, so the owed prestige lands whichever comes first.
    #[test]
    fn every_load_and_every_mutation_runs_the_store_backfill() {
        let src = include_str!("town.rs");
        for f in ["fn take_town_with(", "fn repair_town_on_load("] {
            assert!(
                body_of(src, f).contains("backfill_store_town_xp_once("),
                "{f}"
            );
        }
    }

    /// Every way to acquire a prestige-paying decoration pays the town.
    #[test]
    fn every_acquisition_path_pays_the_town() {
        for (src, f) in [
            (
                include_str!("global_shop.rs"),
                "pub async fn purchase_global_shop(",
            ),
            (include_str!("shop.rs"), "pub async fn buy_from_shop("),
            (
                include_str!("shop.rs"),
                "pub async fn buy_from_social_shop(",
            ),
            (include_str!("craft.rs"), "pub async fn finish_craft("),
        ] {
            assert!(
                body_of(src, f).contains("crate::town::credit_town_xp("),
                "{f} must pay the town"
            );
        }
    }

    /// Placing or removing a decoration pays nothing — retail never did.
    #[test]
    fn placing_a_decoration_pays_no_prestige() {
        let src = include_str!("town.rs");
        for f in ["fn place_props_in_town(", "fn remove_props_from_town("] {
            let body = body_of(src, f);
            assert!(!body.contains("apply_prestige_and_level_up("), "{f}");
        }
    }
}

#[cfg(test)]
mod town_level_up_offer_tests {
    use super::*;

    const L3: &str = "67b7a1eb-05fb-417d-b013-1e5fc037acc0";
    const L4: &str = "fd022c2e-a06c-4271-aa66-4424b1a8a7ab";
    const L7: &str = "c820b311-5b84-4bd6-be6c-a76cf0a5c57b";
    /// A player level-up offer (`level_up_offers.json`, level 6).
    const PLAYER_L6: &str = "16d100ba-e553-496f-b938-9e75e2a39a7c";

    fn town_at(level: u64, xp: u64) -> Value {
        json!({ "levelInfo": { "level": level, "experiencePoints": xp } })
    }

    fn offers(c: &CompleteCharacter) -> Vec<(String, u64)> {
        c.global_shop_offers
            .as_array()
            .unwrap()
            .iter()
            .map(|o| {
                (
                    o["globalShopProductId"].as_str().unwrap().to_string(),
                    o["startTime"].as_u64().unwrap(),
                )
            })
            .collect()
    }

    /// d49 (#473), retail capture 11412: the town reaching level 7 appends the
    /// level-7 offer beside the player's level-6 offer, which stays untouched.
    #[test]
    fn reaching_a_level_stamps_its_offer_beside_the_player_offer() {
        let mut c = CompleteCharacter {
            global_shop_offers: json!([{
                "globalShopProductId": PLAYER_L6,
                "startTime": 1_778_602_163u64,
                "expiryTime": 1_778_688_563u64,
            }]),
            ..CompleteCharacter::default()
        };
        let mut t = town_at(6, 26_000);
        assert!(level_town_and_stamp_offer(
            &mut t,
            600,
            &mut c,
            1_778_634_888
        ));
        assert_eq!(town_level(&t), 7);
        assert_eq!(
            c.global_shop_offers,
            json!([
                {
                    "globalShopProductId": PLAYER_L6,
                    "startTime": 1_778_602_163u64,
                    "expiryTime": 1_778_688_563u64,
                },
                { "globalShopProductId": L7, "startTime": 1_778_634_888u64 },
            ])
        );
    }

    /// Captures 10205 then 10221: level 4 replaces the level-3 offer, even one
    /// already bought; XP that does not cross a level stamps nothing.
    #[test]
    fn the_next_level_replaces_the_previous_town_offer() {
        let mut c = CompleteCharacter {
            global_shop_offers: json!([]),
            ..CompleteCharacter::default()
        };
        let mut t = town_at(2, 4_900);
        assert!(level_town_and_stamp_offer(&mut t, 200, &mut c, 100));
        assert_eq!(offers(&c), vec![(L3.to_string(), 100)]);

        assert!(!level_town_and_stamp_offer(&mut t, 100, &mut c, 150));
        assert_eq!(offers(&c), vec![(L3.to_string(), 100)], "still level 3");

        assert!(level_town_and_stamp_offer(&mut t, 4_000, &mut c, 200));
        assert_eq!(town_level(&t), 4);
        assert_eq!(offers(&c), vec![(L4.to_string(), 200)]);
    }

    /// Levels 1 and 2 have no offer, nor does anything past 10; a jump across
    /// several levels stamps only the highest one that has an offer.
    #[test]
    fn levels_without_an_offer_stamp_nothing_and_jumps_stamp_the_highest() {
        let mut c = CompleteCharacter::default();
        assert!(!stamp_town_level_up_offer(&mut c, 0, 2, 1));
        assert!(!stamp_town_level_up_offer(&mut c, 10, 11, 1));
        assert!(!stamp_town_level_up_offer(&mut c, 5, 5, 1));
        assert!(stamp_town_level_up_offer(&mut c, 4, 7, 9));
        assert_eq!(offers(&c), vec![(L7.to_string(), 9)]);
        assert!(is_town_offer_entry(&c.global_shop_offers[0]));
        assert!(!is_town_offer_entry(
            &json!({ "globalShopProductId": PLAYER_L6 })
        ));
    }

    /// Retail sent `character` on a `/complete` exactly when it stamped an offer.
    #[test]
    fn a_stamping_complete_answers_with_the_character() {
        use blades_lib::user_data::{Backpack, CompleteInventory, Loadout, Treasury};
        let inv = CompleteInventory {
            backpack: Backpack::default(),
            loadout: Loadout::default(),
            treasury: Treasury::default(),
            overflow_treasury: Treasury::default(),
            backpack_version: 1,
            treasury_version: 0,
        }
        .generate_client_update(&InventoryChangeTracker::default());
        let character = CompleteCharacterWithIdWithoutData {
            id: Uuid::nil(),
            character: CompleteCharacter {
                global_shop_offers: json!([{ "globalShopProductId": L3, "startTime": 1 }]),
                ..CompleteCharacter::default()
            },
        };
        let v = serde_json::to_value(complete_response(
            false,
            town_at(3, 5_541),
            CompleteWallet::default(),
            inv,
            None,
            Some(character),
        ))
        .unwrap();
        let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, vec!["character", "town"]);
        assert_eq!(
            v["character"]["globalShopOffers"][0]["globalShopProductId"],
            L3
        );
    }

    /// Store, merchant, craft and quest town XP stamp the offer too: they all
    /// pay through `credit_town_xp_with`.
    #[test]
    fn town_xp_rewards_stamp_the_offer() {
        let src = include_str!("town.rs");
        let body = &src[src.find("fn credit_town_xp_with(").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        assert!(body.contains("level_town_and_stamp_offer("));
    }
}

/// Report #522: the Town Hall's look follows the town's level.
///
/// The client draws the Town Hall from its own building `level` — the APK's
/// `UI.Building.TownHall.Level1` reads "The Town Hall will automatically upgrade
/// as the town itself grows in prestige", and the three models per style
/// (`town_townhall_townhall_<style>_00/_01/_02`) are picked from it. There is no
/// upgrade request for it: retail's SERVER raised it. Measured on every captured
/// retail town (local snapshot of 2026-06-07): on 14 of 14 level-raising
/// `/complete`s that carried the hall, its `level` equalled the town's new
/// `levelInfo.level` (1…9), and all 113 retail towns imported at town level 10
/// hold a level-10 hall. Every town levelled on our server kept a level-0 hall.
#[cfg(test)]
mod report522_town_hall_follows_town_level {
    use super::*;

    const HALL: &str = "a6a2de53-d65c-445a-8b55-d2a73c15b635";
    const FORGE: &str = "bfd7213e-b988-4237-8847-5e65e898f011";
    const HALL_ID: &str = "f106c544-009a-4f6c-bc55-7fcf78f07c06";

    fn town(level: u64, xp: u64, hall_level: u64, hall_state: &str) -> Value {
        json!({
            "levelInfo": {"level": level, "experiencePoints": xp},
            "districts": [{
                "id": "9a12c0d3-218c-4ef2-b78c-b6e3bca60719",
                "segments": {
                    "2a967439-6476-4974-940a-d6b1b7469eeb": {
                        "id": "2a967439-6476-4974-940a-d6b1b7469eeb",
                        "buildings": {
                            "f106c544-009a-4f6c-bc55-7fcf78f07c06": {
                                "id": "f106c544-009a-4f6c-bc55-7fcf78f07c06",
                                "typeId": HALL,
                                "level": hall_level,
                                "state": hall_state
                            },
                            "abc03e45-e24f-4ec5-9a85-24d35d9b76ec": {
                                "id": "abc03e45-e24f-4ec5-9a85-24d35d9b76ec",
                                "typeId": FORGE,
                                "level": 0,
                                "state": "NORMAL"
                            }
                        }
                    }
                }
            }]
        })
    }

    fn level_of(town: &Value, id: &str) -> u64 {
        find_building(town, Uuid::parse_str(id).unwrap()).unwrap()["level"]
            .as_u64()
            .unwrap()
    }

    /// Prkiland, 2026-06-05T19:55:58: a Forge completion took the town 1 → 2
    /// (2918 XP) and the same response carried the hall at level 2.
    #[test]
    fn a_town_level_up_raises_the_hall_to_the_new_level() {
        let mut t = town(1, 2500 - 10, 1, "NORMAL");
        assert_eq!(apply_prestige_and_level_up(&mut t, 428), 2);
        assert_eq!(level_of(&t, HALL_ID), 2);
        assert_eq!(
            level_of(&t, "abc03e45-e24f-4ec5-9a85-24d35d9b76ec"),
            0,
            "only the hall follows the town"
        );
    }

    /// A town that already levelled here with the hall stuck at 0 is healed on
    /// load, which is how every existing town gets its stages back.
    #[test]
    fn the_load_repair_heals_a_hall_left_behind() {
        let mut t = town(10, 70000, 0, "NORMAL");
        let mut state = blades_lib::server_state::ServerState {
            town_sites_backfilled: true,
            store_town_xp_backfilled: true,
            ..Default::default()
        };
        assert!(repair_town_on_load(&mut state, &mut t, &json!({}), |_| 0));
        assert_eq!(level_of(&t, HALL_ID), 10);
    }

    /// Never lowered, never above its max of 10, never while it is still
    /// being placed.
    #[test]
    fn the_sync_only_raises_a_standing_hall_up_to_ten() {
        let mut built_ahead = town(3, 5000, 5, "NORMAL");
        assert!(!sync_town_hall_level(&mut built_ahead));
        assert_eq!(level_of(&built_ahead, HALL_ID), 5);

        let mut placing = town(4, 9000, 0, "BUILDING");
        assert!(!sync_town_hall_level(&mut placing));
        assert_eq!(level_of(&placing, HALL_ID), 0);

        let mut past_ten = town(12, 200000, 9, "NORMAL");
        assert!(sync_town_hall_level(&mut past_ten));
        assert_eq!(level_of(&past_ten, HALL_ID), 10);
    }
}

/// Town spec S2: a restyle is charged the new style's gold and `styleInputs`
/// at the building's level. Read against retail, with a control each that
/// shows the comparison can fail.
#[cfg(test)]
mod restyle_charge {
    use super::*;
    use std::collections::HashMap;

    pub(super) fn u(s: &str) -> Uuid {
        Uuid::parse_str(s).unwrap()
    }

    pub(super) fn shipped_upgrades() -> Value {
        serde_json::from_str(include_str!("../../deploy/static/building_upgrades.json")).unwrap()
    }

    pub(super) fn fixture(name: &str) -> Vec<Value> {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../deploy/retail-journey")
            .join(name);
        let raw = std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{p:?}: {e}"));
        let json: Value = serde_json::from_str(&raw).unwrap();
        json["observations"].as_array().unwrap().clone()
    }

    /// The level the building had when it was restyled. A Town Hall restyle
    /// can raise the town and come back a level up, so the level going IN.
    fn level_in(o: &Value) -> u64 {
        o["previousLevel"]
            .as_u64()
            .or_else(|| o["building"]["level"].as_u64())
            .or_else(|| o["level"].as_u64())
            .unwrap()
    }

    #[test]
    fn every_retail_restyle_paid_the_new_styles_gold() {
        let bu = shipped_upgrades();
        let (mut n, mut ours, mut worn) = (0, 0, 0);
        for o in fixture("town_ops.json") {
            let Some(delta) = o["goldDelta"].as_i64().filter(|_| o["op"] == "style") else {
                continue;
            };
            let b = &o["building"];
            let ty = u(b["typeId"].as_str().unwrap());
            n += 1;
            let new = restyle_cost(&bu, ty, level_in(&o), u(b["styleId"].as_str().unwrap()));
            ours += (-delta == new.gold as i64) as u32;
            // Control: the style the building wore going in.
            if let Some(prev) = o["previousStyleId"].as_str() {
                let old = restyle_cost(&bu, ty, level_in(&o), u(prev));
                worn += (-delta == old.gold as i64) as u32;
            }
        }
        assert_eq!(n, 124, "the fixture's restyles");
        assert_eq!(ours, 124, "retail charged the new style's gold");
        assert_eq!(worn, 0, "control: the worn style's gold never matches");
    }

    #[test]
    fn every_clean_retail_restyle_consumed_the_styles_materials_and_no_build_inputs() {
        let bu = shipped_upgrades();
        let (mut n, mut ours, mut with_build, mut has_build) = (0, 0, 0, 0);
        for o in fixture("town_materials.json") {
            if o["op"] != "style" || o["clean"] != true {
                continue;
            }
            n += 1;
            let ty = u(o["typeId"].as_str().unwrap());
            let style = u(o["styleId"].as_str().unwrap());
            let level = level_in(&o);
            let theirs: HashMap<Uuid, u64> = o["materials"]
                .as_object()
                .unwrap()
                .iter()
                .map(|(k, v)| (u(k), v.as_u64().unwrap()))
                .collect();
            let agrees = |cost: &LevelCost| {
                let m: HashMap<Uuid, u64> = cost.materials.iter().copied().collect();
                theirs
                    .iter()
                    .all(|(k, v)| m.get(k).copied().unwrap_or(0) == *v)
            };
            ours += agrees(&restyle_cost(&bu, ty, level, style)) as u32;
            // Control: the placement rule (build inputs + style inputs).
            let place_rule = lookup_level_cost(&bu, ty, level, Some(style), true).unwrap();
            let base = lookup_level_cost(&bu, ty, level, None, false).unwrap();
            if !base.materials.iter().all(|(_, q)| *q == 0) {
                has_build += 1;
                with_build += agrees(&place_rule) as u32;
            }
        }
        assert_eq!(n, 124);
        assert_eq!(ours, 124, "retail took exactly the style's materials");
        assert!(has_build > 0, "the control needs levels with build inputs");
        assert_eq!(
            with_build, 0,
            "control: no restyle also took the build inputs"
        );
    }

    /// No captured restyle was below the gate we now apply, and the gate does
    /// refuse: a Castle wall wants town level 5.
    #[test]
    fn the_restyle_gate_never_refused_retail_and_refuses_a_castle_wall_at_3() {
        let bu = shipped_upgrades();
        let mut n = 0;
        for o in fixture("town_ops.json") {
            if o["op"] != "style" {
                continue;
            }
            let (Some(have), b) = (o["townLevelBefore"].as_u64(), &o["building"]) else {
                continue;
            };
            n += 1;
            let cost = restyle_cost(
                &bu,
                u(b["typeId"].as_str().unwrap()),
                level_in(&o),
                u(b["styleId"].as_str().unwrap()),
            );
            assert!(
                have >= cost.require_town_level,
                "capture {} at town {have}",
                o["captureId"]
            );
        }
        assert!(n > 100);
        const WALL: &str = "52291bce-3585-49e5-85e4-afbdfa5ba422";
        const CASTLE: &str = "c462a43a-0547-4cd0-a755-5c0aff0f74f8";
        let cost = restyle_cost(&bu, u(WALL), 0, u(CASTLE));
        let town = json!({"levelInfo": {"level": 3}});
        assert_eq!(
            check_town_level(&cost, &town),
            Err(CostError::TownLevelTooLow { need: 5, have: 3 })
        );
    }

    /// `gemsPayment` on a restyle goes through the same shortfall rule as
    /// place/upgrade: what is held is used, only the rest is billed in gems.
    #[test]
    fn a_gem_paid_restyle_buys_only_the_shortfall() {
        const WALL: &str = "52291bce-3585-49e5-85e4-afbdfa5ba422";
        const TIMBER: &str = "aa133662-053d-434e-8779-3f2a41d1271e";
        const LUMBER: &str = "e7193116-d761-479b-8a20-5633737977f5";
        const LIMESTONE: &str = "fd67bbc6-20f4-44a3-9614-28265ebb8c67";
        let cost = restyle_cost(&shipped_upgrades(), u(WALL), 0, u(TIMBER));
        assert_eq!(cost.gold, 650);
        let mut wallet = CompleteWallet::default();
        wallet.credit(GOLD, 650);
        wallet.credit(GEMS, 100);
        let mut inv = blades_lib::user_data::CompleteInventory {
            backpack: Default::default(),
            loadout: Default::default(),
            treasury: Default::default(),
            overflow_treasury: Default::default(),
            backpack_version: 1,
            treasury_version: 0,
        };
        inv.backpack.stackable_items.add(u(LUMBER), 40); // 9 of 49 short
        inv.backpack.stackable_items.add(u(LIMESTONE), 42);
        let mut tracker = InventoryChangeTracker::default();
        // Without gems: refused, nothing moves (control).
        assert!(charge_cost(&cost, false, &mut wallet, &mut inv, &mut tracker).is_err());
        assert_eq!(wallet.balance(GOLD), 650);
        charge_cost(&cost, true, &mut wallet, &mut inv, &mut tracker).unwrap();
        assert_eq!(wallet.balance(GOLD), 0);
        assert_eq!(wallet.balance(GEMS), 100 - 9, "9 lumber at 1 gem");
        assert_eq!(inv.backpack.stackable_items.count(u(LUMBER)), 0);
        assert_eq!(inv.backpack.stackable_items.count(u(LIMESTONE)), 0);
    }
}

/// Town spec S3: a destroy gives back a share of the building's level-0
/// build inputs. Read against every clean retail destroy in
/// `town_refunds.json`, with controls that show the comparison can fail.
#[cfg(test)]
mod destroy_refund {
    use super::restyle_charge::{fixture, shipped_upgrades, u};
    use super::*;
    use std::collections::BTreeMap;

    fn retail() -> Vec<(Uuid, u64, BTreeMap<Uuid, u64>)> {
        fixture("town_refunds.json")
            .into_iter()
            .filter(|o| o["clean"] == true)
            .map(|o| {
                let refund = o["refund"]
                    .as_object()
                    .unwrap()
                    .iter()
                    .map(|(k, v)| (u(k), v.as_u64().unwrap()))
                    .collect();
                (
                    u(o["typeId"].as_str().unwrap()),
                    o["level"].as_u64().unwrap(),
                    refund,
                )
            })
            .collect()
    }

    /// Whether some share in [MIN, MAX) makes `rule` give exactly `want`.
    fn some_share_fits(rule: impl Fn(f64) -> Vec<(Uuid, u64)>, want: &BTreeMap<Uuid, u64>) -> bool {
        (0..1000).any(|i| {
            let f = DESTRUCTION_REFUND_MIN
                + (DESTRUCTION_REFUND_MAX - DESTRUCTION_REFUND_MIN) * (i as f64 / 1000.0);
            rule(f).into_iter().collect::<BTreeMap<_, _>>() == *want
        })
    }

    /// `ceil` or `round` of `fraction` × an input list.
    fn scaled(inputs: &[(Uuid, u64)], f: f64, round: bool) -> Vec<(Uuid, u64)> {
        inputs
            .iter()
            .map(|(k, q)| {
                let x = *q as f64 * f - 1e-9;
                (*k, if round { x.round() } else { x.ceil() } as u64)
            })
            .filter(|(_, n)| *n > 0)
            .collect()
    }

    #[test]
    fn every_clean_retail_destroy_is_a_share_of_the_level_0_build_inputs() {
        let bu = shipped_upgrades();
        let obs = retail();
        assert_eq!(obs.len(), 26, "clean destroys in the fixture");
        assert!(
            obs.iter().any(|(_, level, _)| *level > 0),
            "upgraded ones too"
        );
        let fits = obs
            .iter()
            .filter(|(ty, _, want)| some_share_fits(|f| destruction_refund(&bu, *ty, f), want))
            .count();
        assert_eq!(fits, 26);
    }

    /// Controls: the same comparison refuses the rules retail did not use.
    #[test]
    fn the_other_rules_do_not_reproduce_retail() {
        let bu = shipped_upgrades();
        let obs = retail();
        let level_inputs = |ty: Uuid, level: u64| {
            lookup_level_cost(&bu, ty, level, None, false)
                .unwrap()
                .materials
        };
        // The level's own inputs (a level-2 house: hundreds of each).
        let by_level = obs
            .iter()
            .filter(|(ty, lv, want)| {
                some_share_fits(|f| scaled(&level_inputs(*ty, *lv), f, false), want)
            })
            .count();
        assert_eq!(
            by_level, 23,
            "only the level-0 houses, where it is the same list"
        );
        // Rounded to nearest instead of up.
        let rounded = obs
            .iter()
            .filter(|(ty, _, want)| {
                some_share_fits(|f| scaled(&level_inputs(*ty, 0), f, true), want)
            })
            .count();
        assert!(rounded < 26, "rounding to nearest misses {}", 26 - rounded);
        // Outside the shipped range: a flat 20 %.
        let flat = obs
            .iter()
            .filter(|(ty, _, want)| {
                destruction_refund(&bu, *ty, 0.2)
                    .into_iter()
                    .collect::<BTreeMap<_, _>>()
                    == *want
            })
            .count();
        assert_eq!(flat, 0);
    }

    /// The refund lands in the backpack, is reported, and an unpaid destroy
    /// gives nothing back.
    #[test]
    fn a_destroy_credits_the_refund_and_an_unpaid_one_does_not() {
        const HOUSE_B: &str = "bfd7213e-b988-4237-8847-5e65e898f011";
        const TIMBER: &str = "aa133662-053d-434e-8779-3f2a41d1271e";
        const LUMBER: &str = "e7193116-d761-479b-8a20-5633737977f5";
        let bu = shipped_upgrades();
        let seg = Uuid::from_u128(1);
        let mk = || {
            let mut t = json!({"districts": [{"id": Uuid::from_u128(9).to_string(),
                "segments": {seg.to_string(): {"id": seg.to_string(), "lotsCleared": [true, true]}}}]});
            insert_building(
                &mut t,
                seg,
                Uuid::from_u128(2),
                u(HOUSE_B),
                u(TIMBER),
                0,
                0,
                0,
                0,
            )
            .unwrap();
            insert_building(
                &mut t,
                seg,
                Uuid::from_u128(3),
                u(HOUSE_B),
                u(TIMBER),
                1,
                0,
                0,
                0,
            )
            .unwrap();
            t
        };
        let mut inv = blades_lib::user_data::CompleteInventory {
            backpack: Default::default(),
            loadout: Default::default(),
            treasury: Default::default(),
            overflow_treasury: Default::default(),
            backpack_version: 1,
            treasury_version: 0,
        };
        let mut tracker = InventoryChangeTracker::default();
        let mut wallet = CompleteWallet::default();

        // Unpaid (two houses: 89 gold): refused, nothing given back.
        let mut t = mk();
        assert!(
            charge_destruction(
                &mut t,
                Uuid::from_u128(2),
                &bu,
                0.15,
                false,
                &mut wallet,
                &mut inv,
                &mut tracker
            )
            .is_err()
        );
        assert_eq!(inv.backpack.stackable_items.count(u(LUMBER)), 0);
        assert_eq!(inv.backpack_version, 1);

        wallet.credit(GOLD, 89);
        assert_eq!(
            charge_destruction(
                &mut t,
                Uuid::from_u128(2),
                &bu,
                0.149,
                false,
                &mut wallet,
                &mut inv,
                &mut tracker
            )
            .unwrap(),
            89
        );
        // 24 / 20 / 15 at 14.9 %: 4 / 3 / 3, the most retail ever gave.
        assert_eq!(inv.backpack.stackable_items.count(u(LUMBER)), 4);
        assert_eq!(
            destruction_refund(&bu, u(HOUSE_B), 0.149)
                .iter()
                .map(|x| x.1)
                .sum::<u64>(),
            10
        );
        assert!(
            tracker
                .modified_backpack
                .stackable_items
                .contains(&u(LUMBER))
        );
        assert_eq!(inv.backpack_version, 2);
        // At the floor, 5 %: 2 / 1 / 1.
        assert_eq!(
            destruction_refund(&bu, u(HOUSE_B), DESTRUCTION_REFUND_MIN)
                .iter()
                .map(|x| x.1)
                .sum::<u64>(),
            4
        );
    }

    #[test]
    fn the_drawn_share_stays_in_the_shipped_range() {
        for _ in 0..1000 {
            let f = draw_refund_fraction();
            assert!((DESTRUCTION_REFUND_MIN..DESTRUCTION_REFUND_MAX).contains(&f));
        }
    }
}

/// Town spec S4: a destroy honours `gemsPayment` with the same shortfall rule
/// as place / upgrade / restyle.
#[cfg(test)]
mod destroy_gems {
    use super::restyle_charge::{shipped_upgrades, u};
    use super::*;

    const HOUSE_B: &str = "bfd7213e-b988-4237-8847-5e65e898f011";
    const TIMBER: &str = "aa133662-053d-434e-8779-3f2a41d1271e";

    fn two_houses() -> Value {
        let seg = Uuid::from_u128(1);
        let mut t = json!({"districts": [{"id": Uuid::from_u128(9).to_string(),
            "segments": {seg.to_string(): {"id": seg.to_string(), "lotsCleared": [true, true]}}}]});
        for (i, start) in [(2u128, 0u64), (3, 1)] {
            insert_building(
                &mut t,
                seg,
                Uuid::from_u128(i),
                u(HOUSE_B),
                u(TIMBER),
                start,
                0,
                0,
                0,
            )
            .unwrap();
        }
        t
    }

    fn inventory() -> CompleteInventory {
        CompleteInventory {
            backpack: Default::default(),
            loadout: Default::default(),
            treasury: Default::default(),
            overflow_treasury: Default::default(),
            backpack_version: 1,
            treasury_version: 0,
        }
    }

    /// 89 gold to tear down one of two houses, 50 held: with gems the 50 are
    /// spent and the 39 missing are bought (ceil(39 × 0.015) = 1 gem); without
    /// gems the same destroy is refused and nothing moves (the control).
    #[test]
    fn a_gem_paid_destroy_buys_only_the_missing_gold() {
        let bu = shipped_upgrades();
        let mut inv = inventory();
        let mut tracker = InventoryChangeTracker::default();
        let mut wallet = CompleteWallet::default();
        wallet.credit(GOLD, 50);
        wallet.credit(GEMS, 10);

        let mut t = two_houses();
        assert!(
            charge_destruction(
                &mut t,
                Uuid::from_u128(2),
                &bu,
                0.1,
                false,
                &mut wallet,
                &mut inv,
                &mut tracker
            )
            .is_err(),
            "control: without gems, 50 gold cannot pay 89"
        );
        assert!(find_building(&t, Uuid::from_u128(2)).is_some());
        assert_eq!((wallet.balance(GOLD), wallet.balance(GEMS)), (50, 10));

        assert_eq!(
            charge_destruction(
                &mut t,
                Uuid::from_u128(2),
                &bu,
                0.1,
                true,
                &mut wallet,
                &mut inv,
                &mut tracker
            )
            .unwrap(),
            89
        );
        assert!(find_building(&t, Uuid::from_u128(2)).is_none());
        assert_eq!(wallet.balance(GOLD), 0);
        assert_eq!(wallet.balance(GEMS), 9);
        // The refund still lands.
        assert!(!destruction_refund(&bu, u(HOUSE_B), 0.1).is_empty());
        assert!(
            inv.backpack
                .stackable_items
                .count(destruction_refund(&bu, u(HOUSE_B), 0.1)[0].0)
                > 0
        );
    }

    /// Plenty of gold: gemsPayment changes nothing, no gem is spent.
    #[test]
    fn a_gem_paid_destroy_with_the_gold_held_spends_no_gems() {
        let bu = shipped_upgrades();
        let mut inv = inventory();
        let mut tracker = InventoryChangeTracker::default();
        let mut wallet = CompleteWallet::default();
        wallet.credit(GOLD, 1000);
        wallet.credit(GEMS, 10);
        let mut t = two_houses();
        charge_destruction(
            &mut t,
            Uuid::from_u128(3),
            &bu,
            0.1,
            true,
            &mut wallet,
            &mut inv,
            &mut tracker,
        )
        .unwrap();
        assert_eq!((wallet.balance(GOLD), wallet.balance(GEMS)), (911, 10));
    }

    /// Short of gems too: refused, nothing removed, debited or refunded.
    #[test]
    fn a_gem_paid_destroy_short_of_gems_moves_nothing() {
        let bu = shipped_upgrades();
        let mut inv = inventory();
        let mut tracker = InventoryChangeTracker::default();
        let mut wallet = CompleteWallet::default();
        let mut t = two_houses();
        assert!(
            charge_destruction(
                &mut t,
                Uuid::from_u128(2),
                &bu,
                0.1,
                true,
                &mut wallet,
                &mut inv,
                &mut tracker
            )
            .is_err()
        );
        assert!(find_building(&t, Uuid::from_u128(2)).is_some());
        assert_eq!(inv.backpack_version, 1);
    }
}

/// Town spec S5: a placement must be of a type its site group allows, and
/// its sites must be inside the group and free.
#[cfg(test)]
mod placement_site {
    use super::restyle_charge::{fixture, u};
    use super::*;

    const LOTS: &str = "d014c7af-0759-4927-9fb3-b48ecdc33695"; // 2 sites, shops + houses
    const HALL_LOT: &str = "2a967439-6476-4974-940a-d6b1b7469eeb"; // 1 site, Town Hall only
    const HOUSE_B: &str = "bfd7213e-b988-4237-8847-5e65e898f011"; // lot size 1
    const FORGE: &str = "26fdb92f-a4df-4928-a97b-dee8699af605"; // lot size 2
    const TOWN_HALL: &str = "a6a2de53-d65c-445a-8b55-d2a73c15b635";
    const TIMBER: &str = "aa133662-053d-434e-8779-3f2a41d1271e";

    fn town() -> Value {
        serde_json::from_str(include_str!("../../deploy/static/default_town.json")).unwrap()
    }

    #[test]
    fn free_sites_of_an_allowed_type_are_accepted() {
        let t = town();
        assert_eq!(check_placement_site(&t, u(LOTS), u(HOUSE_B), 0), Ok(()));
        assert_eq!(check_placement_site(&t, u(LOTS), u(HOUSE_B), 1), Ok(()));
        assert_eq!(check_placement_site(&t, u(LOTS), u(FORGE), 0), Ok(()));
        assert_eq!(
            check_placement_site(&t, u(HALL_LOT), u(TOWN_HALL), 0),
            Ok(())
        );
    }

    #[test]
    fn a_type_the_group_does_not_offer_is_refused() {
        let t = town();
        assert_eq!(
            check_placement_site(&t, u(HALL_LOT), u(HOUSE_B), 0),
            Err(CostError::TypeNotAllowed)
        );
        assert_eq!(
            check_placement_site(&t, u(LOTS), u(TOWN_HALL), 0),
            Err(CostError::TypeNotAllowed)
        );
    }

    #[test]
    fn taken_sites_and_sites_past_the_end_are_refused() {
        let mut t = town();
        // A two-site Forge from site 1 runs past a two-site group.
        assert_eq!(
            check_placement_site(&t, u(LOTS), u(FORGE), 1),
            Err(CostError::SiteNotFree)
        );
        insert_building(
            &mut t,
            u(LOTS),
            Uuid::from_u128(7),
            u(HOUSE_B),
            u(TIMBER),
            1,
            0,
            0,
            0,
        )
        .unwrap();
        assert_eq!(
            check_placement_site(&t, u(LOTS), u(HOUSE_B), 1),
            Err(CostError::SiteNotFree),
            "the house's own site"
        );
        assert_eq!(
            check_placement_site(&t, u(LOTS), u(FORGE), 0),
            Err(CostError::SiteNotFree),
            "a Forge over sites 0-1 overlaps the house on 1"
        );
        assert_eq!(check_placement_site(&t, u(LOTS), u(HOUSE_B), 0), Ok(()));
        // Errors map to the fork's 400 envelope.
        assert_eq!(
            actix_web::ResponseError::status_code(&CostError::SiteNotFree.to_api()),
            StatusCode::BAD_REQUEST
        );
    }

    /// Every captured retail placement passes the type and fit checks (the
    /// free-sites half needs the town as it stood, measured outside: 35 of
    /// 35 with the town in view). Control: the same requests sent to the Town
    /// Hall's group are refused unless they are the Town Hall.
    #[test]
    fn every_retail_placement_was_allowed_and_fits() {
        let t = town();
        let (mut n, mut refused_elsewhere) = (0, 0);
        for o in fixture("town_ops.json") {
            if o["op"] != "place" {
                continue;
            }
            let r = &o["request"];
            let ty = u(r["buildingType"].as_str().unwrap());
            let seg = u(r["segmentGroupId"].as_str().unwrap());
            let start = r["startIndex"].as_u64().unwrap();
            // The default town has no buildings, so this checks type and fit.
            assert_eq!(
                check_placement_site(&t, seg, ty, start),
                Ok(()),
                "capture {}",
                o["captureId"]
            );
            n += 1;
            if ty != u(TOWN_HALL) {
                refused_elsewhere += (check_placement_site(&t, u(HALL_LOT), ty, 0)
                    == Err(CostError::TypeNotAllowed)) as u32;
            }
        }
        assert_eq!(n, 33);
        assert_eq!(refused_elsewhere, 32);
    }
}

/// Town spec S6: the client's quest gates, enforced from the character's
/// `completedQuests`.
#[cfg(test)]
mod quest_gates {
    use super::restyle_charge::u;
    use super::*;

    const MQ06: &str = "1709a8bc-79dd-4a7f-b7f8-3a6022646dda";
    const HOUSE_B: &str = "bfd7213e-b988-4237-8847-5e65e898f011";
    const FORGE: &str = "26fdb92f-a4df-4928-a97b-dee8699af605";
    const WALL: &str = "52291bce-3585-49e5-85e4-afbdfa5ba422";
    const TIMBER: &str = "aa133662-053d-434e-8779-3f2a41d1271e";
    const STONE: &str = "1d6696b3-963b-48d4-8924-d43505cb2807";

    fn done() -> Value {
        // The shape retail and the fork store: template id -> tier counter.
        json!({ MQ06: 1, "06ee08f3-ebda-421d-9530-6cb0ed43a330": 1 })
    }

    fn not_done() -> Value {
        json!({ "06ee08f3-ebda-421d-9530-6cb0ed43a330": 1 })
    }

    #[test]
    fn a_halftimber_house_needs_mq06_to_be_placed_or_upgraded() {
        let rules = crate::town_rules::data();
        for level in 0..=2 {
            let req = rules.required_quests(u(HOUSE_B), u(TIMBER), level);
            assert_eq!(check_quests(req, &done()), Ok(()));
            assert_eq!(
                check_quests(req, &not_done()),
                Err(CostError::QuestRequired {
                    quests: vec![u(MQ06)]
                }),
                "level {level}"
            );
            assert_eq!(
                check_quests(req, &Value::Null),
                Err(CostError::QuestRequired {
                    quests: vec![u(MQ06)]
                }),
                "a fresh character"
            );
        }
        // Control: an ungated style passes with nothing completed.
        assert_eq!(
            check_quests(rules.required_quests(u(HOUSE_B), u(STONE), 0), &Value::Null),
            Ok(())
        );
    }

    #[test]
    fn a_halftimber_wall_restyle_needs_mq06() {
        let req = crate::town_rules::data().required_quests(u(WALL), u(TIMBER), 0);
        assert!(check_quests(req, &not_done()).is_err());
        assert_eq!(check_quests(req, &done()), Ok(()));
    }

    #[test]
    fn the_forge_cannot_be_cleared_before_mq06_and_a_house_always_can() {
        let rules = crate::town_rules::data();
        assert!(check_quests(rules.required_to_clear(u(FORGE)), &not_done()).is_err());
        assert_eq!(
            check_quests(rules.required_to_clear(u(FORGE)), &done()),
            Ok(())
        );
        assert_eq!(
            check_quests(rules.required_to_clear(u(HOUSE_B)), &Value::Null),
            Ok(())
        );
    }

    #[test]
    fn a_missing_quest_is_a_409_code_10() {
        let e = CostError::QuestRequired {
            quests: vec![u(MQ06)],
        }
        .to_api();
        assert_eq!(
            actix_web::ResponseError::status_code(&e),
            StatusCode::CONFLICT
        );
    }
}

/// The fork-only `GET …/towns/current/prices`: it must report exactly what
/// the POST routes would charge and refuse, because both come from the same
/// `quote_*` functions.
#[cfg(test)]
mod prices {
    use super::restyle_charge::{shipped_upgrades, u};
    use super::*;

    const LOTS: &str = "d014c7af-0759-4927-9fb3-b48ecdc33695";
    const LOTS2: &str = "2eda57b7-3595-45b1-b1d2-cf8bec2edd7c";
    const HOUSE_B: &str = "bfd7213e-b988-4237-8847-5e65e898f011";
    const FORGE: &str = "26fdb92f-a4df-4928-a97b-dee8699af605";
    const TIMBER: &str = "aa133662-053d-434e-8779-3f2a41d1271e";
    const STONE: &str = "1d6696b3-963b-48d4-8924-d43505cb2807";
    const MQ06: &str = "1709a8bc-79dd-4a7f-b7f8-3a6022646dda";
    const HOUSE: u128 = 7;
    const FORGE_ID: u128 = 8;

    fn town() -> Value {
        let mut t: Value =
            serde_json::from_str(include_str!("../../deploy/static/default_town.json")).unwrap();
        t["levelInfo"] = json!({"level": 3, "experiencePoints": 5000});
        insert_building(
            &mut t,
            u(LOTS),
            Uuid::from_u128(HOUSE),
            u(HOUSE_B),
            u(TIMBER),
            0,
            0,
            0,
            0,
        )
        .unwrap();
        insert_building(
            &mut t,
            u(LOTS2),
            Uuid::from_u128(FORGE_ID),
            u(FORGE),
            u(TIMBER),
            0,
            0,
            0,
            0,
        )
        .unwrap();
        for id in [HOUSE, FORGE_ID] {
            apply_complete_transition(find_building_mut(&mut t, Uuid::from_u128(id)).unwrap());
        }
        t
    }

    fn inventory() -> CompleteInventory {
        CompleteInventory {
            backpack: Default::default(),
            loadout: Default::default(),
            treasury: Default::default(),
            overflow_treasury: Default::default(),
            backpack_version: 1,
            treasury_version: 0,
        }
    }

    fn query(
        action: &str,
        ty: Option<&str>,
        style: Option<&str>,
        seg: Option<&str>,
        start: u64,
        bid: Option<u128>,
    ) -> PricesQuery {
        PricesQuery {
            action: action.to_string(),
            type_id: ty.map(u),
            style_id: style.map(u),
            segment_group_id: seg.map(u),
            start_index: start,
            building_id: bid.map(Uuid::from_u128),
        }
    }

    fn report(
        q: &PricesQuery,
        quests: &Value,
        wallet: &CompleteWallet,
        inv: &CompleteInventory,
    ) -> Value {
        price_report(
            &shipped_upgrades(),
            &json!({}),
            &town(),
            quests,
            wallet,
            inv,
            q,
        )
        .unwrap()
    }

    fn mats(cost: &LevelCost) -> Value {
        let mut m = cost.materials.clone();
        m.sort();
        json!(
            m.iter()
                .map(|(i, n)| json!({"itemTemplateId": i, "quantity": n}))
                .collect::<Vec<_>>()
        )
    }

    /// Each action's gold and materials are the charging functions' own.
    #[test]
    fn the_report_is_what_the_post_routes_charge() {
        let bu = shipped_upgrades();
        let t = town();
        let done = json!({ MQ06: 1 });
        let (w, inv) = (CompleteWallet::default(), inventory());

        let r = report(
            &query("place", Some(HOUSE_B), Some(TIMBER), Some(LOTS), 1, None),
            &done,
            &w,
            &inv,
        );
        let c = placement_cost(&bu, &t, u(HOUSE_B), u(TIMBER)).unwrap();
        assert_eq!(
            (r["gold"].as_u64().unwrap(), &r["materials"]),
            (c.gold, &mats(&c))
        );
        assert_eq!(
            r["timeMs"],
            json!(blades_lib::economy::timer_scale::scale_ms_u64(
                c.construction_time_ms
            ))
        );
        assert!(
            r["prestige"].as_u64().unwrap() > 0,
            "level-0 + style + a fresh site"
        );

        let r = report(
            &query("upgrade", None, None, None, 0, Some(HOUSE)),
            &done,
            &w,
            &inv,
        );
        let c = upgrade_cost(&bu, u(HOUSE_B), 1, Some(u(TIMBER))).unwrap();
        assert_eq!(
            (r["gold"].as_u64().unwrap(), &r["materials"]),
            (c.gold, &mats(&c))
        );

        let r = report(
            &query("restyle", None, Some(STONE), None, 0, Some(HOUSE)),
            &done,
            &w,
            &inv,
        );
        let c = restyle_cost(&bu, u(HOUSE_B), 0, u(STONE));
        assert_eq!(
            (r["gold"].as_u64().unwrap(), &r["materials"]),
            (c.gold, &mats(&c))
        );

        // Destroy: the gold charge_destruction bills, and a refund it can give.
        let r = report(
            &query("destroy", None, None, None, 0, Some(HOUSE)),
            &done,
            &w,
            &inv,
        );
        let (mut t2, mut w2, mut inv2) = (town(), CompleteWallet::default(), inventory());
        w2.credit(GOLD, 1_000_000);
        let billed = charge_destruction(
            &mut t2,
            Uuid::from_u128(HOUSE),
            &bu,
            0.1,
            false,
            &mut w2,
            &mut inv2,
            &mut InventoryChangeTracker::default(),
        )
        .unwrap();
        assert_eq!(r["gold"].as_u64().unwrap(), billed);
        for line in r["refund"].as_array().unwrap() {
            let got = inv2
                .backpack
                .stackable_items
                .count(u(line["itemTemplateId"].as_str().unwrap()));
            assert!(line["min"].as_u64().unwrap() <= got && got <= line["max"].as_u64().unwrap());
        }
        assert_eq!(r["refund"].as_array().unwrap().len(), 3);
    }

    /// Locks come out in the POST's refusal order, and the POST's error is
    /// the first of them; an unlocked quote is charged.
    #[test]
    fn locks_are_the_posts_refusals_in_order() {
        let bu = shipped_upgrades();
        let t = town();
        let (w, inv) = (CompleteWallet::default(), inventory());
        // A HalfTimber house before MQ06, onto the house's own site.
        let q = quote_place(&bu, &t, &Value::Null, u(HOUSE_B), u(TIMBER), u(LOTS), 0).unwrap();
        assert_eq!(
            q.locks,
            vec![
                CostError::QuestRequired {
                    quests: vec![u(MQ06)]
                },
                CostError::SiteNotFree
            ]
        );
        let r = report(
            &query("place", Some(HOUSE_B), Some(TIMBER), Some(LOTS), 0, None),
            &Value::Null,
            &w,
            &inv,
        );
        assert_eq!(
            r["locked"],
            json!([{"reason": "questRequired", "questIds": [MQ06]}, {"reason": "siteNotFree"}])
        );
        let err = q.into_cost().unwrap_err();
        assert_eq!(
            actix_web::ResponseError::status_code(&err),
            StatusCode::CONFLICT
        );
        // Control: the free site with the quest done is not locked and is charged.
        let ok = quote_place(
            &bu,
            &t,
            &json!({ MQ06: 1 }),
            u(HOUSE_B),
            u(TIMBER),
            u(LOTS),
            1,
        )
        .unwrap();
        assert!(ok.locks.is_empty());
        assert!(ok.into_cost().is_ok());
        // A Castle house at town level 3 wants 5.
        let castle = "c462a43a-0547-4cd0-a755-5c0aff0f74f8";
        let q = quote_place(&bu, &t, &Value::Null, u(HOUSE_B), u(castle), u(LOTS), 1).unwrap();
        assert_eq!(
            q.locks,
            vec![CostError::TownLevelTooLow { need: 5, have: 3 }]
        );
        // The Forge cannot be cleared before MQ06.
        let r = report(
            &query("destroy", None, None, None, 0, Some(FORGE_ID)),
            &Value::Null,
            &w,
            &inv,
        );
        assert_eq!(r["locked"][0]["reason"], "questRequired");
    }

    /// `affordable` / `gemsForShortfall` are the POST's own charge on copies.
    #[test]
    fn affordability_is_the_charge_itself() {
        let bu = shipped_upgrades();
        let c = restyle_cost(&bu, u(HOUSE_B), 0, u(STONE));
        let q = query("restyle", None, Some(STONE), None, 0, Some(HOUSE));
        let done = json!({ MQ06: 1 });
        let mut w = CompleteWallet::default();
        let mut inv = inventory();
        let poor = report(&q, &done, &w, &inv);
        assert_eq!(poor["affordable"], json!(false));
        assert_eq!(poor["gemsForShortfall"], Value::Null, "no gems either");
        w.credit(GOLD, c.gold);
        for (m, n) in &c.materials {
            inv.backpack.stackable_items.add(*m, *n);
        }
        let rich = report(&q, &done, &w, &inv);
        assert_eq!(rich["affordable"], json!(true));
        assert_eq!(rich["gemsForShortfall"], json!(0));
        // Gold short by 100: 2 gems (100 × 0.015, rounded up).
        let mut w2 = CompleteWallet::default();
        w2.credit(GOLD, c.gold - 100);
        w2.credit(GEMS, 50);
        let short = report(&q, &done, &w2, &inv);
        assert_eq!(short["affordable"], json!(false));
        assert_eq!(short["gemsForShortfall"], json!(2));
    }

    /// The query string the client sends parses into the query struct.
    #[test]
    fn the_query_string_parses() {
        let q = web::Query::<PricesQuery>::from_query(&format!(
            "action=place&typeId={HOUSE_B}&styleId={TIMBER}&segmentGroupId={LOTS}&startIndex=1"
        ))
        .unwrap()
        .into_inner();
        assert_eq!((q.action.as_str(), q.start_index), ("place", 1));
        assert_eq!(q.type_id, Some(u(HOUSE_B)));
        let q = web::Query::<PricesQuery>::from_query(
            "action=destroy&buildingId=00000000-0000-0000-0000-000000000007",
        )
        .unwrap()
        .into_inner();
        assert_eq!(q.building_id, Some(Uuid::from_u128(HOUSE)));
        assert!(web::Query::<PricesQuery>::from_query("typeId=x").is_err());
    }

    #[test]
    fn a_malformed_query_is_a_400_and_an_unknown_building_a_404() {
        let (w, inv) = (CompleteWallet::default(), inventory());
        let run = |q: PricesQuery| {
            price_report(
                &shipped_upgrades(),
                &json!({}),
                &town(),
                &Value::Null,
                &w,
                &inv,
                &q,
            )
            .map_err(|e| actix_web::ResponseError::status_code(&e))
        };
        assert_eq!(
            run(query("teleport", None, None, None, 0, None)).unwrap_err(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            run(query("place", Some(HOUSE_B), None, None, 0, None)).unwrap_err(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            run(query("upgrade", None, None, None, 0, Some(99))).unwrap_err(),
            StatusCode::NOT_FOUND
        );
    }
}
