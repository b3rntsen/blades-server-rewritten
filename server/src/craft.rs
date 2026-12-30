//! Blacksmith / alchemy crafting — `GET /crafts` (active jobs), `POST /crafts`
//! (start a craft), `POST /crafts/{id}/finish` (collect results).
//!
//! ## Cost
//! * **Enchant**: the recipe's `_inputs` from `enchanting.json` (gold, soul gem,
//!   materials) are charged when the enchant STARTS, all or nothing; an unaffordable
//!   enchant is refused with the economy 400 and nothing changes. See
//!   [`charge_enchant_inputs`].
//! * **Speed-up** (`speedUp` on finish): billed in gems from the shared skip-time curve.
//! * **Forge (Smithing) craft**: the APK recipe's `_inputs` (materials + gold, × batch
//!   size), charged when the craft STARTS, all or nothing — see
//!   [`blades_lib::features::smithing_inputs`].
//! * **Temper**: the TemperingRecipe's inputs for the target level (materials + gold),
//!   charged when the temper STARTS, all or nothing — see
//!   [`blades_lib::features::tempering_inputs`].
//! * **Alchemy / decoration craft**: the retail recipe's `_inputs` (materials + gold,
//!   × batch size), charged when the craft STARTS, all or nothing — see
//!   [`blades_lib::features::craft_inputs`].
//!
//! ## Temper / enchant
//! A `POST /crafts` request that carries an `itemId` MODIFIES an existing backpack item
//! rather than minting a new one: the item is pulled from the backpack into a timed job
//! and re-added (mutated) by `/finish`. `temperingLevel > 0` tempers (sets the level,
//! keeping existing enchants); otherwise it enchants — rolling retail's enchant from the
//! APK tables in `enchanting.json` (see [`roll_enchant`]). The roll happens ONCE, when the
//! job starts, and is stored in the job; `/finish` only collects it. The item keeps its
//! own `arcaneTier` — that is a property of the item, not something enchanting sets.

use std::{
    borrow::Cow,
    collections::HashMap,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use actix_web::{
    get,
    http::StatusCode,
    post,
    web::{self, Json},
};
use blades_lib::economy::{RewardGrant, RewardItem, apply_reward, remove_backpack_item};
use blades_lib::features::repair::RepairData;
use blades_lib::server_state::CraftJob;
use blades_lib::static_data::{
    CraftResultShape, EnchantRecipe, EnchantingData, ItemModRecipe, SecondaryEnchantTable,
};
use blades_lib::user_data::{
    CompleteCharacterWithIdWithoutData, CompleteInventoryUpdate, CompleteWallet,
    InventoryChangeTracker, Item, ItemPropertiesAll, ItemSingleProperty,
};
use diesel::{ExpressionMethods, QueryDsl, SelectableHelper};
use diesel_async::{AsyncConnection, RunQueryDsl, scoped_futures::ScopedFutureExt};
use rand::{Rng, RngExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::{
    BladeApiError, ServerGlobal, models::CharacterDbEntryEconomy, session::SessionLookedUpMaybe,
};
use blades_lib::game_data::GameDataItem;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// ── Wire types ────────────────────────────────────────────────────────────────

/// A craft job as sent to the client (`GET /crafts` list or `POST /crafts` response).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CraftJobWire<'a> {
    id: Uuid,
    user_id: Uuid,
    character_id: Uuid,
    building_id: Uuid,
    recipe_id: Uuid,
    crafting_type_id: Uuid,
    completed_at: i64,
    batch_size: u32,
    results: Cow<'a, Value>,
    version: u32,
}

impl<'a> CraftJobWire<'a> {
    /// Build the wire record for a stored job, running it through
    /// [`repaired_craft_fields`] first. Every craft record the client ever sees goes
    /// through here, so this is the single choke point for the
    /// `craftingTypeId != recipeId` + non-empty-`results` invariants.
    fn from_job(
        job: &'a CraftJob,
        user_id: Uuid,
        character_id: Uuid,
        static_data: &blades_lib::static_data::StaticData,
        repair_data: &RepairData,
    ) -> Self {
        let (crafting_type_id, results) = repaired_craft_fields(job, static_data, repair_data);
        let batch_size = job
            .batch_size
            .unwrap_or_else(|| batch_size_from_results(results.as_ref()));
        CraftJobWire {
            id: job.id,
            user_id,
            character_id,
            building_id: job.building_id,
            recipe_id: job.recipe_id,
            crafting_type_id,
            completed_at: job.completed_at_ms,
            batch_size,
            results,
            version: 1,
        }
    }
}

/// Build the wire records for a character's craft jobs, then enforce the one invariant
/// that only the whole list can see: **retail never showed two craft jobs on the same
/// station.**
///
/// Across the 135 captured retail `GET /crafts` snapshots, every single
/// `(buildingId, craftingTypeId)` group holds exactly one job — 238 groups, 238
/// singletons, no exceptions. Our own snapshots reach EIGHT on one group, because the
/// owner's Forge holds a pile of forge crafts that older builds all stored as Alchemy.
///
/// While they say "Alchemy" that pile is inert: their building is the Forge, whose
/// stations are Smithing / Tempering / Repair / Salvaging, so there is no Alchemy station
/// for the client to bind them to and it never looks at them. Correcting each one
/// individually — which [`repaired_craft_fields`] now can, since the results can be
/// rebuilt as `items` — would bind all eight to the Forge's one real Smithing station at
/// once. That is a second shape retail never emitted, on top of the pair mismatch that
/// PR #40 was about, and it would be reached on exactly the character that got stuck on
/// the startup screen. Making the `(craftingTypeId, results)` pair legal is not licence
/// to invent a station occupancy instead.
///
/// So the correction is rationed rather than abandoned. The guarantee is precisely: **a
/// job we corrected is always alone on the station we moved it to.**
///
///   * A job whose type we did NOT change always wins — it is the one the client stored,
///     and a repair may not shoulder a real job off its own bench.
///   * Among corrected jobs, the deterministic winner is the earliest `completedAt`,
///     tie-broken by job id, so the same list renders the same way on every poll instead
///     of following whatever order the rows came back from Postgres in.
///   * Every other corrected job reverts to its stored `craftingTypeId` AND its stored
///     `results` together — back to the inert pile that loads today. Both fields revert,
///     never one: reverting the name alone would emit Alchemy + `items`, the original
///     defect wearing the other shoe.
///
/// What this deliberately does NOT do is thin out the inert pile itself. After one row is
/// promoted the others are still five jobs nominally on "Alchemy" at the Forge — exactly
/// the state production serves today, and it loads, because that station does not exist
/// there for them to bind to. The only way to reduce that group further would be to drop
/// craft jobs from the response, which would delete a player's crafts to tidy a number.
/// So the bar here is "never make a bindable station hold more than retail did, and never
/// make any group worse than it already is", not "force every group to one".
///
/// The player therefore gets one honestly-named forge bench where they had none, and no
/// station the client can actually bind ends up holding a crowd.
/// True when a job's STORED `craftingTypeId` cannot be served to the client at all: an
/// item uuid (the recipe's own id) or nil in the `CraftingStation` slot. Never a
/// legitimate value — a CraftingType and a Recipe are different game-data objects and
/// never share an id — and emitting one is report #34's hang, because the client's
/// `GetCraftingStation(<uuid>)` returns null and the town-build coroutine never completes.
fn stored_crafting_type_is_unserveable(job: &CraftJob) -> bool {
    job.crafting_type_id == job.recipe_id || job.crafting_type_id.is_nil()
}

fn craft_wires<'a>(
    jobs: &'a [CraftJob],
    user_id: Uuid,
    character_id: Uuid,
    static_data: &blades_lib::static_data::StaticData,
    repair_data: &RepairData,
) -> Vec<CraftJobWire<'a>> {
    let mut wires: Vec<CraftJobWire<'a>> = jobs
        .iter()
        .map(|job| CraftJobWire::from_job(job, user_id, character_id, static_data, repair_data))
        .collect();

    // Demoting a job puts it back on its STORED station, and that station may be one
    // another job was corrected onto — so this runs to a fixed point rather than in a
    // single pass. Each round demotes at least one job and a demoted job is never
    // re-promoted, so it settles within `jobs.len()` rounds.
    for _ in 0..=jobs.len() {
        // (buildingId, emitted craftingTypeId) -> indices, in a stable order.
        let mut groups: std::collections::BTreeMap<(Uuid, Uuid), Vec<usize>> = Default::default();
        for (i, w) in wires.iter().enumerate() {
            groups
                .entry((w.building_id, w.crafting_type_id))
                .or_default()
                .push(i);
        }

        let mut demote: Vec<usize> = Vec::new();
        for (_, members) in groups {
            if members.len() < 2 {
                continue;
            }
            // Anything we did not relabel holds its station unconditionally: it is what
            // the client stored, and a repair may not shoulder a real job aside.
            let untouched_present = members
                .iter()
                .any(|&i| wires[i].crafting_type_id == jobs[i].crafting_type_id);
            let mut corrected: Vec<usize> = members
                .iter()
                .copied()
                .filter(|&i| wires[i].crafting_type_id != jobs[i].crafting_type_id)
                .collect();
            corrected.sort_by_key(|&i| (jobs[i].completed_at_ms, jobs[i].id));

            // A job whose STORED type cannot be served at all has nowhere safe to go
            // back to: reverting it would put the unmappable `craftingTypeId` back on the
            // wire, which is report #34's hang — `GetCraftingStation` returns null and the
            // town-build coroutine never finishes. A crowded station is an unproven risk;
            // an unmappable type is a measured one. So these keep their correction and
            // only the genuinely demotable rows yield.
            let (pinned, demotable): (Vec<usize>, Vec<usize>) = corrected
                .into_iter()
                .partition(|&i| stored_crafting_type_is_unserveable(&jobs[i]));

            // `.iter().copied().next()` rather than `.first()`: diesel's prelude puts its
            // own `first` in scope and it shadows the slice method.
            let keep = if untouched_present || !pinned.is_empty() {
                None
            } else {
                demotable.iter().copied().next()
            };
            demote.extend(demotable.into_iter().filter(|&i| Some(i) != keep));
        }
        if demote.is_empty() {
            break;
        }
        for i in demote {
            wires[i].crafting_type_id = jobs[i].crafting_type_id;
            wires[i].results = Cow::Borrowed(&jobs[i].results);
        }
    }
    wires
}

// ── GET /crafts ───────────────────────────────────────────────────────────────

#[derive(Serialize)]
struct GetCraftsResponse {
    crafts: Vec<Value>,
}

/// Does every item a craft's `results` would put on a station resolve in the client?
///
/// This is the whole of the "town-build hang" (docs/craft-town-hang.md). Read from the
/// client binary, not inferred:
///
/// * `FindCraftingStationParser.Parse` (0x24E10E0) writes each `/crafts` entry into the
///   town's persistent tree under its `buildingId`'s crafting station.
/// * While the town builds, that building's `CraftingStation.RetrievePersistent`
///   (0x1E53F3C) wraps every element of `results` in `new StackedItem(node)`, whose
///   `Item.RetrievePersistent` (0x1F2C02C) calls
///   `ItemTemplateManager.GetTemplateByID` (0x1F2BA78) — a bare `Dictionary` indexer.
///   An id that is not an item template throws `KeyNotFoundException` and the
///   town-build never finishes. (`RecipeManager.GetRecipeByID`, by contrast, checks
///   `ContainsKey` first and returns null, so an unknown `recipeId` is harmless.)
/// * A job whose `buildingId` names no building is parsed nowhere and retrieved by no
///   station — which is why moving `buildingId` off a real building "fixed" it.
///
/// The jobs that stalled carried `stackableItems: { <recipe id>: 1 }`, the fake result
/// the unknown-recipe path minted between 2026-07-04 and 2026-09-17 (132e20ba). So the
/// check is on the result templates, not on the building: anything retail could have
/// sent resolves, and only a result naming a non-template is held back.
///
/// Empty or missing `results` puts nothing on the station and is fine.
fn results_resolve_in_client(results: &Value, items: &HashMap<Uuid, GameDataItem>) -> bool {
    let known = |s: &str| Uuid::parse_str(s).is_ok_and(|id| items.contains_key(&id));
    if let Some(list) = results.get("items") {
        let Some(list) = list.as_array() else {
            return false;
        };
        if !list.iter().all(|it| {
            it.get("itemTemplateId")
                .and_then(Value::as_str)
                .is_some_and(known)
        }) {
            return false;
        }
    }
    if let Some(stacks) = results.get("stackableItems") {
        let Some(stacks) = stacks.as_object() else {
            return false;
        };
        if !stacks.keys().all(|k| known(k)) {
            return false;
        }
    }
    true
}

/// A stable stand-in id that cannot name a real building.
///
/// Same trick `arena_season` uses for its archive key: flip high bits of the
/// real id, so the result is deterministic across reads (the client sees a
/// stable job) yet cannot collide with anything in the town.
fn detached_building_id(real: Uuid) -> Uuid {
    Uuid::from_u128(real.as_u128() ^ (0xC << 124))
}

/// The `GET /crafts` list exactly as the client should receive it.
///
/// Every job is served on its REAL building, finished or not, the way retail did: the
/// same job appears on its building in every captured retail `GET /crafts` for weeks
/// (a finished Prime Elixir sat on its Alchemist from March to June, 27 reads), and the
/// client collects it itself with `POST /crafts/{id}/finish`. Nothing is paid out here.
///
/// The one exception is a job whose results still name something that is not an item
/// template after repair (see [`results_resolve_in_client`]). Serving that on a real
/// building is the town-build hang, so it is detached instead — its row, results and
/// timer stay untouched in the database.
fn crafts_for_client(
    character_id: Uuid,
    user_id: Uuid,
    jobs: &[CraftJob],
    static_data: &blades_lib::static_data::StaticData,
    repair_data: &RepairData,
    items: &HashMap<Uuid, GameDataItem>,
) -> Vec<Value> {
    let mut wires = craft_wires(jobs, user_id, character_id, static_data, repair_data);
    let mut detached = 0usize;
    for w in wires.iter_mut() {
        if !results_resolve_in_client(&w.results, items) {
            w.building_id = detached_building_id(w.building_id);
            detached += 1;
        }
    }
    if detached > 0 {
        log::warn!(
            "character {character_id}: detached {detached} craft job(s) whose results name \
             no item template (the client cannot load them onto a station)"
        );
    }
    wires
        .into_iter()
        .map(|w| serde_json::to_value(w).unwrap_or(Value::Null))
        .collect()
}

/// `GET /crafts` — returns the character's active craft jobs.
/// The repair gate reads this list; an empty list unblocks repair.
#[get("/blades.bgs.services/api/game/v1/public/characters/{character_id}/crafts")]
pub async fn get_crafts(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
) -> Result<Json<GetCraftsResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let user_id = session.session.user_id;
    let character_id = path.into_inner();
    let globals = app_state.get_ref().clone();
    let mut conn = app_state.db_pool.get().await.unwrap();

    let entry = load_owned(&mut conn, character_id, user_id).await?;
    let crafts = crafts_for_client(
        character_id,
        user_id,
        &entry.server_state.0.craft_jobs,
        &globals.static_data,
        &globals.repair_data,
        &globals.game_data.items_template,
    );
    Ok(Json(GetCraftsResponse { crafts }))
}

// ── POST /crafts ──────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateCraftRequest {
    recipe_id: Uuid,
    building_id: Uuid,
    #[serde(default)]
    tempering_level: u64,
    /// Present for temper/enchant — the existing backpack item to modify. Absent for a
    /// plain craft (which mints a new item).
    #[serde(default)]
    item_id: Option<Uuid>,
    /// `true` when the player chose to spend gems on the inputs they are short of.
    /// Honoured for an enchant (see [`charge_enchant_inputs`]); refusing it is what
    /// restarted the client (#226).
    #[serde(default)]
    gems_payment: bool,
    #[serde(default)]
    #[allow(dead_code)]
    batch_size: u32,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CreateCraftResponse {
    craft: Value,
    inventory: CompleteInventoryUpdate,
    wallet: CompleteWallet,
}

/// `POST /crafts` — start a craft job. Two captured shapes:
///
/// - **plain craft** (no `itemId`): look up the recipe in `static_data.recipes`, mint a
///   new `CraftJob` whose `results` is the recipe output (with the requested
///   `temperingLevel` applied to produced items).
/// - **temper / enchant** (`itemId` present): pull that item out of the backpack and
///   store the MUTATED item as the job's `results` — temper sets `temperingLevel`
///   (keeping enchants), enchant rolls retail's enchant from `enchanting.json` (see
///   [`roll_enchant`]), once, here, after charging the recipe's inputs (see
///   [`charge_enchant_inputs`]). `/finish` re-adds the stored item.
///
/// Every plain craft and temper is charged its retail inputs when it starts (see the
/// module docs); an unaffordable one is refused with the economy 400.
#[post("/blades.bgs.services/api/game/v1/public/characters/{character_id}/crafts")]
pub async fn create_craft(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
    body: Json<CreateCraftRequest>,
) -> Result<Json<CreateCraftResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let user_id = session.session.user_id;
    let character_id = path.into_inner();
    let req = body.into_inner();
    let globals = app_state.get_ref().clone();

    let mut conn = app_state.db_pool.get().await.unwrap();

    conn.transaction(move |conn| {
        async move {
            start_craft(
                conn,
                &globals.static_data,
                &globals.repair_data,
                &globals.game_data.items_template,
                user_id,
                character_id,
                req,
            )
            .await
            .map(Json)
        }
        .scope_boxed()
    })
    .await
}

/// The whole of `POST /crafts` minus the session and the transaction, so tests can
/// drive it against a real database. Returns before [`write_back`] on every refusal,
/// so a refused start persists nothing (and the handler's transaction rolls back).
async fn start_craft(
    conn: &mut diesel_async::AsyncPgConnection,
    static_data: &blades_lib::static_data::StaticData,
    repair_data: &RepairData,
    game_items: &HashMap<Uuid, GameDataItem>,
    user_id: Uuid,
    character_id: Uuid,
    req: CreateCraftRequest,
) -> Result<CreateCraftResponse, BladeApiError> {
    // A plain craft (no itemId) looks up `recipes.json`; a temper/enchant (itemId
    // present) modifies an existing item and uses `item_mod_recipes.json`. The captured
    // recipe set is PARTIAL, so an unknown plain-craft recipe must NOT 404 — that crashed
    // the client mid-craft (user repro: "craft a potion → error + game restarted").
    // Unknown recipe → lenient empty job (handled below).
    let plain_recipe = if req.item_id.is_none() {
        static_data.recipes.get(&req.recipe_id).cloned()
    } else {
        None
    };
    let mod_recipe = static_data.item_mod_recipes.get(&req.recipe_id).cloned();

    let recipe_id = req.recipe_id;
    let building_id = req.building_id;
    let tempering_level: u64 = req.tempering_level;
    let item_id = req.item_id;
    let batch_size = req.batch_size.max(1);

    let mut entry = load_owned(conn, character_id, user_id).await?;
    let mut tracker = InventoryChangeTracker::default();

    // The job's id exists BEFORE its results are minted, because the APK-output mint
    // below derives the new item's id from it. It used to be minted from a placeholder
    // job whose id was `Uuid::nil()`, so every such craft handed out the SAME item id
    // (`00000000-0000-8000-8000-000000000000`); the backpack is keyed by id, so each
    // craft silently REPLACED the previous one, and an enchant of "the helmet" rolled
    // onto whatever the last craft had put there (report #229).
    let job_id = Uuid::new_v4();

    // The enchant roll's log line (tracker #415), emitted once the job is written.
    let mut enchant_roll_log: Option<String> = None;

    // The recipe a temper is priced and timed by. Normally the one the client named;
    // for an item clone (report #942) the client names the clone's own Tempering row,
    // which only the asset pack knows, so the temper is priced and timed by its base's.
    let mut timed_recipe_id = recipe_id;

    let (results, crafting_type_id, duration_ms) = if let Some(item_id) = item_id {
        // ── temper / enchant: modify an existing backpack item ──
        let mut existing = remove_backpack_item(&mut entry.inventory.0, item_id, &mut tracker)
            .map_err(BladeApiError::from_economy)?;
        // A Hero's item is Arcane II by authoring; one that lost the tier (a pre-#890
        // promotion, tracker #728) gets it back BEFORE the roll, so the roll, the
        // pity class, the log and the stored item all see the tier that guarantees
        // two bonus enchantments.
        if blades_lib::game_data::newblades_content::happy_hour_trophies::ensure_arcane_tier(
            &mut existing,
        ) {
            log::info!(
                "[craft] {character_id}: Hero's item {item_id} had no arcane tier; \
                 restored Arcane II before the roll (#728)"
            );
        }
        if tempering_level > 0 {
            timed_recipe_id = blades_lib::features::tempering_inputs::resolve_for_item(
                &recipe_id,
                &existing.item_template_id,
            );
        }
        // A temper is PAID here, as retail charged it when the temper started: the
        // TemperingRecipe's inputs for the target level (gold + materials), all or
        // nothing. An unaffordable temper is refused with the economy 400 and nothing
        // changes (the handler's transaction rolls back the item's removal above).
        // Level 0 is an enchant and has no tempering row.
        if let Some(inputs) =
            blades_lib::features::tempering_inputs::inputs_for(&timed_recipe_id, tempering_level)
        {
            pay_craft_inputs(
                &inputs,
                &mut entry.wallet.0,
                &mut entry.inventory.0,
                &mut tracker,
                req.gems_payment,
            )?;
        }
        // An enchant is PAID here, before the roll: an unaffordable one is refused
        // with nothing rolled, stored or debited.
        charge_enchant_inputs(
            tempering_level,
            recipe_id,
            &static_data.enchanting,
            &mut entry.wallet.0,
            &mut entry.inventory.0,
            &mut tracker,
            req.gems_payment,
        )?;
        // The enchant is rolled HERE, once, and stored in the job's results;
        // `/finish` only collects what is stored, so re-requesting it cannot
        // re-roll (and a second `/finish` 404s — the job is gone).
        let mut mutated = apply_item_mod(
            &existing,
            tempering_level,
            recipe_id,
            mod_recipe.as_ref(),
            &static_data.enchanting,
            game_items,
            &mut rand::rng(),
        );
        if tempering_level > 0 {
            restore_tempered_condition(&mut mutated, repair_data);
        } else {
            // The double-Ravage pity timer (tracker #415, owner decision d17) runs on
            // the roll's result; the counter persists with the job in `write_back`.
            // A drawn class (#645) keeps its drawn point there too.
            let state = &mut entry.server_state.0;
            let pity = crate::enchant_pity::apply(
                &static_data.enchanting,
                character_id,
                &existing,
                recipe_id,
                &mut mutated,
                &mut state.enchant_pity_misses,
                &mut state.enchant_pity_draws,
            );
            // A forced pair gets its own line and NOT an `enchant rolled:` one: the
            // odds tally reads those, and a forced pair is not a draw from the tables.
            // Otherwise read off the item the roll produced; the RNG is not touched again.
            enchant_roll_log = crate::enchant_pity::forced_log_line(
                character_id,
                existing.item_template_id,
                recipe_id,
                &pity,
                &mutated.properties.enchanting,
            )
            .or_else(|| {
                enchant_roll_log_line(
                    character_id,
                    existing.item_template_id,
                    recipe_id,
                    existing.arcane_tier,
                    &mutated.properties.enchanting,
                    &static_data.enchanting,
                )
            });
        }
        entry.inventory.0.backpack_version += 1;
        let reward_item = RewardItem {
            id: item_id,
            item: mutated,
        };
        let results = serde_json::json!({ "items": [reward_item] });
        // crafting_type_id MUST be the universal temper/enchant CraftingType, never the
        // recipe id. item_mod_recipes.json is a tiny subset of the real recipes
        // (retail has one recipe per item per level); for an unknown recipe we
        // previously fell back to recipe_id, which the client cannot map to a
        // CraftingStation → the temper UI spun forever. EVERY real on-device
        // temper recipe is outside our captured 23 (verified against the
        // arena-mitm transcript). Derive the type from temperingLevel; keep the
        // captured duration when the recipe is known, else 0.
        //
        // Both branches fixed this independently and identically (e5659c9 on
        // main, f73f425 here) — same two UUIDs, same rule. Keeping this side
        // because the logic lives in a named helper with its own test rather
        // than inline, so there is one place for it to be wrong.
        let crafting_type_id = item_mod_crafting_type(tempering_level);
        let duration_ms = mod_recipe
            .as_ref()
            .map(|m| m.duration_ms)
            .or_else(|| {
                (tempering_level == 0)
                    .then(|| static_data.enchanting.recipes.get(&recipe_id))
                    .flatten()
                    .map(|r| r.duration_ms)
            })
            .unwrap_or(0);
        (results, crafting_type_id, duration_ms)
    } else {
        // An enchant or temper names the item it modifies. Without `itemId` there
        // is no item, and the plain path below would mint `recipes.json`'s entry
        // for the recipe — a CAPTURED retail job, i.e. one particular player's
        // enchanted item (Fortify Health T10 is an Iron Helmet, Frost Damage T10 a
        // Dragonbone Dagger with two secondaries) — for free, again on every try.
        // That is tracker #940: the client sends no `itemId` for gear it holds as
        // a stackable (a Hero's item paid before the clone registry was loaded).
        // Refuse with the shape the client is known to handle; nothing is charged.
        // #966: the three Abyss decorations are kept back as future trophies, so
        // the Workshop does not make them. Same refusal shape as above; nothing
        // is charged, and one a character already owns stays where it is.
        if crate::removed_from_shop::is_removed_craft_recipe(&recipe_id) {
            log::info!(
                "[craft] refusing recipe {recipe_id} for character {character_id}: \
                 its decoration is taken off sale (#966)"
            );
            return Err(BladeApiError::new(StatusCode::BAD_REQUEST, 20001, 3));
        }
        if is_item_mod_recipe(
            recipe_id,
            plain_recipe.as_ref(),
            mod_recipe.as_ref(),
            static_data,
        ) {
            log::warn!(
                "[craft] refusing item-mod recipe {recipe_id} with no itemId for character \
                 {character_id}: an enchant/temper needs the item it modifies (#940)"
            );
            return Err(BladeApiError::new(StatusCode::BAD_REQUEST, 20001, 3));
        }
        // ── plain craft: mint from the recipe; unknown recipe → derive a valid
        //    crafting_type_id + a well-formed result (never 404, never echo
        //    recipe_id — both crash/freeze the client mid-craft) ──
        //
        // A forge (Smithing) craft is PAID first, from the APK's `Recipe._inputs`
        // (materials + gold, × batch size), exactly as retail charged it. Unaffordable
        // → the economy 400 with nothing minted or stored. An alchemy brew or a
        // Workshop decoration is paid the same way from its own retail recipe list
        // (`craft_inputs`); a recipe is in at most one of the two tables.
        if let Some(inputs) =
            blades_lib::features::smithing_inputs::inputs_for(&recipe_id, batch_size)
                .or_else(|| blades_lib::features::craft_inputs::inputs_for(&recipe_id, batch_size))
        {
            pay_craft_inputs(
                &inputs,
                &mut entry.wallet.0,
                &mut entry.inventory.0,
                &mut tracker,
                req.gems_payment,
            )?;
        }
        match &plain_recipe {
            Some(recipe) => {
                // Mint fresh, unique item ids now (the recipe's are shared
                // placeholders); finish preserves whatever id is stored.
                let results = apply_batch_size_to_results(
                    remint_result_item_ids(apply_tempering_to_results(
                        &recipe.results,
                        tempering_level,
                    )),
                    batch_size,
                );
                let results = grade_bare_jewelry_results(results, game_items, &mut rand::rng());
                (results, recipe.crafting_type_id, recipe.duration_ms)
            }
            None => {
                // A smith (Forge) craft resolves to a REAL craftable: the client's
                // RecipeManager gates the list by forge level and sends its own
                // recipeId; recipes.json captured only ~4 smithing recipes, so most
                // forge crafts land here. Mint the REAL item at its gradeIndex (a
                // proper instanced backpack item, like a known recipe) and ALWAYS
                // report the Smithing craftingTypeId — never the recipe id (echoing
                // recipe_id hangs the client, fix e5659c9).
                if let Some(craftable) = static_data.smith_craftables.resolve(&recipe_id) {
                    // Prefer the APK's per-recipe answer; the Smithing constant
                    // stays as the fallback for a craftable resolved by template
                    // id (which is not a recipe id and so is not in the table).
                    let crafting_type_id = apk_crafting_type(&recipe_id, static_data)
                        .unwrap_or_else(|| smithing_crafting_type(static_data));
                    let results = apply_batch_size_to_results(
                        mint_smith_craftable(craftable, tempering_level),
                        batch_size,
                    );
                    let results = grade_bare_jewelry_results(results, game_items, &mut rand::rng());
                    (results, crafting_type_id, craftable.duration_ms)
                } else {
                    // The APK says what this recipe makes. 898 recipes
                    // declare an output template — 617 Smithing, 141
                    // DecorationCrafting, 140 Alchemy — and every one of
                    // those templates is a real item. That covers the
                    // crafts that were falling through to the refusal
                    // below, including the Steel Longsword and the
                    // decoration that broke two players' saves.
                    if let Some(out) = blades_lib::features::recipe_outputs::output_for(&recipe_id)
                    {
                        let crafting_type_id = out
                            .crafting_type_id
                            .or_else(|| apk_crafting_type(&recipe_id, static_data))
                            .unwrap_or_else(|| derive_plain_craft_type(building_id, static_data));
                        let results = apply_batch_size_to_results(
                            mint_recipe_output(
                                &CraftJob {
                                    id: job_id,
                                    recipe_id,
                                    building_id,
                                    crafting_type_id,
                                    completed_at_ms: 0,
                                    results: serde_json::json!({}),
                                    batch_size: None,
                                },
                                out.output_item_template_id,
                                crafting_type_id,
                                static_data,
                                repair_data,
                            ),
                            batch_size,
                        );
                        let results =
                            grade_bare_jewelry_results(results, game_items, &mut rand::rng());
                        let duration_ms = recipe_output_duration_ms(out, static_data);
                        (results, crafting_type_id, duration_ms)
                    } else {
                        // Not a smith craftable, and not in the APK recipe table.
                        // REFUSE. There is no honest output for a recipe we never
                        // captured, and every alternative has now been tried:
                        //
                        //   * the recipe id as a stackable -- what this used to do.
                        //     A recipe id is not an item template; five characters
                        //     on production were carrying one and two could not
                        //     load the game at all (#176, #179, #180).
                        //   * nothing (`{}`) -- breaks the codebase's own invariant
                        //     that a completed craft yields a real grant, asserted
                        //     by three separate tests, and `{}` is exactly the shape
                        //     the repair path treats as broken.
                        //   * the name-seed mapped to a real template -- only 239 of
                        //     2,590 `Items.Name.*` seeds resolve to exactly one item,
                        //     and three of the four ids seen on production resolve to
                        //     none. It would guess wrong more often than right.
                        //
                        // So the craft does not start. 400 with the price-mismatch
                        // shape is a path the client is known to handle -- it is what
                        // an undeliverable shop product returns, shipped for #170 and
                        // live since, replacing a 404 that bricked the client.
                        //
                        // The player loses nothing: a recipe outside the APK tables has
                        // no inputs to charge, the refusal rolls the transaction back
                        // either way, and a craft that
                        // never starts is recoverable in a way an unloadable save is
                        // not.
                        log::warn!(
                            "[craft] refusing recipe {recipe_id}: not in recipes.json, \
                         smith_craftables or the APK table, and there is no honest \
                         output for it. Capture the recipe to enable it."
                        );
                        return Err(BladeApiError::new(StatusCode::BAD_REQUEST, 20001, 3));
                    }
                }
            }
        }
    };

    // Tracker #436: every craft runs at `TIMER_SCALE_PERCENT` of retail's duration.
    let completed_at_ms = now_ms()
        + blades_lib::economy::timer_scale::scale_ms(craft_duration_ms(
            timed_recipe_id,
            tempering_level,
            batch_size,
            duration_ms,
        ));
    // Tracker #645: a brew yields POTION_BREW_YIELD_645 per full batch. The timer
    // above keeps retail's `seconds x batchSize`; only the count changes.
    let (results, advertised_batch) = if item_id.is_none() {
        apply_potion_yield_645(results, crafting_type_id, batch_size)
    } else {
        (results, None)
    };
    let job = CraftJob {
        id: job_id,
        recipe_id,
        building_id,
        crafting_type_id,
        completed_at_ms,
        results,
        batch_size: advertised_batch,
    };
    entry.server_state.0.craft_jobs.push(job.clone());

    let craft_wire = serde_json::to_value(CraftJobWire::from_job(
        &job,
        user_id,
        character_id,
        static_data,
        repair_data,
    ))
    .unwrap_or(Value::Null);
    let inventory = entry.inventory.0.generate_client_update(&tracker);
    let wallet = entry.wallet.0.clone();
    write_back(conn, entry).await?;
    if let Some(line) = enchant_roll_log {
        log::info!("{line}");
    }

    Ok(CreateCraftResponse {
        craft: craft_wire,
        inventory,
        wallet,
    })
}

// ── POST /crafts/{id}/finish ──────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FinishCraftRequest {
    /// `true` when the player paid gems to collect before the timer elapsed. This is
    /// BILLED, from the SAME global curve as town construction: retail's
    /// `RecipeData._skipTimeData` and `BuildingConstructionDataList._skipTimeData`
    /// point at one `SkipTimeCostTable` asset. See [`blades_lib::economy::skip_time`].
    #[serde(default)]
    speed_up: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FinishCraftResponse {
    character: CompleteCharacterWithIdWithoutData,
    reward: RewardGrant,
    wallet: CompleteWallet,
    inventory: CompleteInventoryUpdate,
    /// The town after a crafted decoration's prestige was paid into it (#353).
    /// Retail answered capture 17253 (an Ancient Tree, +91) with it; absent when
    /// the craft paid none.
    #[serde(skip_serializing_if = "Option::is_none")]
    town: Option<Value>,
    /// What the collected craft owes the town — paid by [`finish_craft`], which
    /// holds the server globals the town needs. Never on the wire: retail's
    /// craft reward carried no `townXp` (capture 17253).
    #[serde(skip)]
    town_xp: u64,
}

/// The town prestige collecting `job` pays: the decoration's own prestige (the
/// APK's `PropData._txpReward`, #597) per unit actually collected, 0 for
/// anything that is not a decoration craft (#353).
fn craft_town_xp(job: &CraftJob, reward: &RewardGrant) -> u64 {
    let Some((decoration, per_unit)) =
        blades_lib::features::decoration_prestige::craft_prestige(&job.recipe_id)
    else {
        return 0;
    };
    let units = reward
        .stackable_items
        .get(&decoration)
        .copied()
        .unwrap_or(0)
        + reward
            .items
            .iter()
            .filter(|i| i.item.item_template_id == decoration)
            .count() as u64;
    per_unit.saturating_mul(units)
}

/// `POST /crafts/{id}/finish` — collect the results of a completed craft job.
///
/// Finds the job by id in `server_state.craft_jobs`, builds a `RewardGrant` from
/// its stored `results` (re-minting instanced item ids with `Uuid::new_v4()`),
/// calls `apply_reward`, removes the job, and returns the character + reward.
///
/// `speedUp: true` charges gems for the time still on the clock — the same
/// [`blades_lib::economy::skip_time`] curve town construction uses. A player who
/// cannot afford it gets an error and keeps the job; the alternative (collect early
/// for free) is what this endpoint used to do.
#[post(
    "/blades.bgs.services/api/game/v1/public/characters/{character_id}/crafts/{craft_id}/finish"
)]
pub async fn finish_craft(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<(Uuid, Uuid)>,
    body: Json<FinishCraftRequest>,
) -> Result<Json<FinishCraftResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let user_id = session.session.user_id;
    let (character_id, craft_id) = path.into_inner();
    let speed_up = body.into_inner().speed_up;
    let globals = app_state.get_ref().clone();
    let mut conn = app_state.db_pool.get().await.unwrap();

    conn.transaction(move |conn| {
        async move {
            let mut response = collect_craft(
                conn,
                &globals.static_data,
                &globals.repair_data,
                globals.skip_time_costs.as_ref(),
                user_id,
                character_id,
                craft_id,
                speed_up,
            )
            .await?;
            if response.town_xp > 0 {
                // Same transaction and row lock as the collect above, re-read after
                // its write, so nothing it changed is written back stale.
                let mut entry = crate::town::load_town_economy(conn, character_id, user_id).await?;
                response.town = crate::town::credit_town_xp(
                    &mut entry.town,
                    &mut entry.server_state.0,
                    &mut entry.character.0,
                    &globals,
                    response.town_xp,
                )?;
                use crate::schema::characters;
                diesel::update(characters::table)
                    .filter(characters::id.eq(entry.id))
                    .set(entry)
                    .execute(conn)
                    .await?;
            }
            Ok(Json(response))
        }
        .scope_boxed()
    })
    .await
}

/// The whole of `POST /crafts/{id}/finish` minus the session and the transaction, so
/// tests can drive it against a real database. It never charges an enchant's inputs —
/// those were paid at start — only an optional speed-up.
#[allow(clippy::too_many_arguments)]
async fn collect_craft(
    conn: &mut diesel_async::AsyncPgConnection,
    static_data: &blades_lib::static_data::StaticData,
    repair_data: &RepairData,
    skip_time_costs: Option<&blades_lib::economy::skip_time::SkipTimeCostTable>,
    user_id: Uuid,
    character_id: Uuid,
    craft_id: Uuid,
    speed_up: bool,
) -> Result<FinishCraftResponse, BladeApiError> {
    let mut entry = load_owned(conn, character_id, user_id).await?;

    let job = take_craft_job(&mut entry.server_state.0.craft_jobs, craft_id)?;

    // Bill the speed-up from the job's own stored `completedAt` — never from
    // anything the client sent. A job whose timer already elapsed is free
    // (the player is just collecting), so a client that sets `speedUp` on a
    // finished craft is not overcharged.
    charge_craft_speed_up(
        speed_up,
        skip_time_costs,
        job.completed_at_ms,
        now_ms(),
        &mut entry.wallet.0,
    )?;

    // Build a RewardGrant from the job's results, re-minting item ids. Repair
    // first, for the same reason `GET /crafts` does: a pre-fix job stored
    // `results: {}`, so collecting it granted nothing and left the player with a
    // permanently uncollectable craft.
    let (_, repaired_results) = repaired_craft_fields(&job, static_data, repair_data);
    let mut reward = reward_from_results(&repaired_results);
    // A temper started before #419 was fixed stored the item at its OLD condition;
    // collecting it must still hand it back whole.
    if job.crafting_type_id == item_mod_crafting_type(1) {
        for r in &mut reward.items {
            restore_tempered_condition(&mut r.item, repair_data);
        }
    }
    remint_colliding_reward_ids(&mut reward, &entry.inventory.0);
    let town_xp = craft_town_xp(&job, &reward);

    let mut tracker = InventoryChangeTracker::default();
    // A temper or enchant hands back the player's OWN item, which left the backpack
    // when the job started: the artifact rule (#705) must not refuse it, or a
    // character holding another copy would lose the one in the smithy.
    let apply = if is_item_mod_job(&job) {
        blades_lib::economy::apply_own_items_reward
    } else {
        apply_reward
    };
    apply(
        &reward,
        &mut entry.wallet.0,
        &mut entry.inventory.0,
        &mut entry.character.0,
        &mut tracker,
    );
    if !reward.stackable_items.is_empty() || !reward.items.is_empty() {
        entry.inventory.0.backpack_version += 1;
    }

    let character = entry.character.0.clone();
    let inventory = entry.inventory.0.generate_client_update(&tracker);
    let wallet = entry.wallet.0.clone();
    write_back(conn, entry).await?;

    Ok(FinishCraftResponse {
        character: CompleteCharacterWithIdWithoutData {
            id: character_id,
            character,
        },
        reward,
        wallet,
        inventory,
        town: None,
        town_xp,
    })
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Give a collected item a fresh id when the one it carries is already held — in the
/// backpack or equipped — so collecting a craft can never OVERWRITE an item.
///
/// The backpack is a map keyed by item id and [`apply_reward`] inserts, so a colliding
/// id silently replaced whatever the player already had (report #229: every APK-output
/// craft shared one id, and each new craft destroyed the last). The mint is fixed at the
/// source in [`start_craft`]; this makes the whole class harmless for any job already
/// stored, or any future minting mistake.
///
/// A temper / enchant never trips it: its item is taken OUT of the backpack when the job
/// starts, so its own id is free again when it comes back, and it keeps that id (the
/// client tracks the item in the smithy by it).
fn remint_colliding_reward_ids(
    reward: &mut RewardGrant,
    inventory: &blades_lib::user_data::CompleteInventory,
) {
    for ri in &mut reward.items {
        let held = inventory.backpack.items.0.contains_key(&ri.id)
            || inventory
                .loadout
                .equipped_items
                .0
                .values()
                .any(|e| e.id == ri.id);
        if held {
            let fresh = Uuid::new_v4();
            log::warn!(
                "[craft] collected item id {} is already held; minting {fresh} so it \
                 does not overwrite the existing item",
                ri.id
            );
            ri.id = fresh;
        }
    }
}

/// Remove and return the job `/finish` is collecting; 404 when there is none. Removing
/// it is what makes a collected craft (and its rolled enchant) impossible to collect or
/// re-roll a second time.
fn take_craft_job(jobs: &mut Vec<CraftJob>, craft_id: Uuid) -> Result<CraftJob, BladeApiError> {
    let pos = jobs
        .iter()
        .position(|j| j.id == craft_id)
        .ok_or_else(|| BladeApiError::new(StatusCode::NOT_FOUND, 20000, 5))?;
    Ok(jobs.remove(pos))
}

/// Bill a craft speed-up against the wallet — the whole billed path minus the
/// database, so tests exercise exactly what the handler runs.
///
/// The price comes from the job's STORED `completedAt`, never from the request: the
/// client sends only the `speedUp` flag, and a client-supplied cost is not a cost.
/// The curve is the shared [`blades_lib::economy::skip_time`] one (retail's
/// `RecipeData._skipTimeData` is the same asset as the town's).
///
/// * `speed_up == false`, no table, or an already-elapsed job → charge nothing.
/// * not enough gems → the economy 400, wallet untouched; the job stays uncollected
///   rather than being handed over for free.
fn charge_craft_speed_up(
    speed_up: bool,
    table: Option<&blades_lib::economy::skip_time::SkipTimeCostTable>,
    completed_at_ms: i64,
    now: i64,
    wallet: &mut CompleteWallet,
) -> Result<Vec<blades_lib::economy::Price>, BladeApiError> {
    if !speed_up {
        return Ok(Vec::new());
    }
    blades_lib::economy::skip_time::charge_skip_time(table, completed_at_ms - now, wallet)
        .map_err(BladeApiError::from_economy)
}

/// Charge an enchant's recipe `_inputs` (gold + soul gem + materials, from
/// `enchanting.json`) when it STARTS — the point retail took them: every captured
/// retail enchant-start response already carries the reduced gold balance and material
/// stacks. Returns what was charged.
///
/// * `tempering_level > 0` (a temper) → charges nothing; tempering is unchanged.
/// * an enchant recipe that `enchanting.json` lacks (the captured-outcome fallback, or
///   a box whose static set predates the file) → charges nothing and logs it: there is
///   no cost to charge, and refusing would break an enchant that works today.
/// * short of any input → the shared economy 400 (`9001`/1 for gold, `9001`/4 for a
///   material — the same mapping the craft speed-up uses) and NOTHING is debited
///   ([`blades_lib::economy::pay_inputs`] is all-or-nothing).
///
/// * `gems_payment` (retail's "spend gems on the missing resources") → what the player
///   holds is used and only the shortfall is billed in gems, at the client's own
///   price ([`blades_lib::economy::missing_resources`]); short of gems → `9001`/1 and
///   nothing is debited. Refusing it outright — what this did before — sent the
///   client a 400 for a purchase it had already priced and confirmed, and the client
///   restarts on that (#226).
fn charge_enchant_inputs(
    tempering_level: u64,
    recipe_id: Uuid,
    enchanting: &EnchantingData,
    wallet: &mut CompleteWallet,
    inventory: &mut blades_lib::user_data::CompleteInventory,
    tracker: &mut InventoryChangeTracker,
    gems_payment: bool,
) -> Result<Vec<(Uuid, u64)>, BladeApiError> {
    if tempering_level > 0 {
        return Ok(Vec::new());
    }
    let Some(recipe) = enchanting.recipes.get(&recipe_id) else {
        log::warn!(
            "[craft] enchant recipe {recipe_id} is not in enchanting.json: starting it \
             WITHOUT charging gold or materials (captured-outcome fallback)"
        );
        return Ok(Vec::new());
    };
    if recipe.inputs.is_empty() {
        // Every shipped recipe has inputs; an empty list means an enchanting.json
        // older than the `inputs` field. Say so rather than enchant for free silently.
        log::warn!(
            "[craft] enchant recipe {recipe_id} has no inputs in enchanting.json: \
             starting it WITHOUT charging (re-run script/extract_enchanting_data.py)"
        );
    }
    let inputs: Vec<(Uuid, u64)> = recipe
        .inputs
        .iter()
        .map(|i| (i.template_id, i.quantity))
        .collect();
    pay_craft_inputs(&inputs, wallet, inventory, tracker, gems_payment)?;
    Ok(inputs)
}

/// Take a craft's inputs, all or nothing: from stock, or — when the player chose to
/// (`gemsPayment`) — buying what they are short of with gems. Refused with the economy
/// 400 when unaffordable, before anything is minted or stored.
fn pay_craft_inputs(
    inputs: &[(Uuid, u64)],
    wallet: &mut CompleteWallet,
    inventory: &mut blades_lib::user_data::CompleteInventory,
    tracker: &mut InventoryChangeTracker,
    gems_payment: bool,
) -> Result<(), BladeApiError> {
    if gems_payment {
        blades_lib::economy::missing_resources::pay_inputs_with_gems(
            inputs, wallet, inventory, tracker,
        )
        .map_err(BladeApiError::from_economy)?;
    } else {
        blades_lib::economy::pay_inputs(inputs, wallet, inventory, tracker)
            .map_err(BladeApiError::from_economy)?;
    }
    Ok(())
}

/// Repair a STORED craft job on the way out to the client.
///
/// The create path has been hardened three times (temper e5659c9/985cc31, alchemy
/// b874c26, forge 462c279) so it no longer emits a bad record — but nothing ever
/// repaired the jobs already sitting in `server_state.craft_jobs`. `GET /crafts`
/// echoed them verbatim, so a row written by a pre-fix build is re-served forever:
///
///   * `craftingTypeId == recipeId` — an *item* uuid in the CraftingStation slot.
///     `GetCraftingStation(<item uuid>)` returns null, the town-build coroutine
///     never completes, and the player is stuck on the loading screen with no
///     client-side way out (report #34).
///   * `results: {}` on a job whose `completedAt` is in the past — the client shows
///     a collectable craft with nothing to collect, and `finish` grants nothing.
///
///   * a MAPPABLE but WRONG `craftingTypeId` — the third defect, only visible now that
///     the APK table exists. Every craft written before this table fell back to
///     Alchemy when its recipe was not one of the ~34 captured ones, so the live DB
///     holds forge crafts (Iron Hand Axe, Iron Greatsword, Dragonbone Longsword, …)
///     stored as ALCHEMY jobs. They load fine and name the wrong bench forever.
///     **Correcting one of these is only safe when the corrected record is still a
///     record retail could have emitted** — see [`reconcile_type_with_results`]. It
///     was not, and shipping the correction hung the loading screen for every player
///     holding such a row.
///
/// All three are repaired here with the SAME resolution order the create path uses,
/// and only from mappings that already exist in the extracted game data: the APK's
/// `recipe_crafting_types.json` first (per-recipe, authoritative, covers every recipe
/// the client ships), else a known recipe's own `craftingTypeId`, else the Smithing
/// type for a resolvable forge craftable, else [`derive_plain_craft_type`]. No mapping
/// is invented — a recipe absent from the APK data keeps the old fallback chain.
///
/// One deliberate exception: a stored **Tempering / Enchanting** type is never
/// second-guessed. Those two come from the request's `temperingLevel`
/// ([`item_mod_crafting_type`]), which the recipe table cannot see, so the stored
/// value carries information the table does not have.
///
/// A well-formed job is returned borrowed and untouched.
fn repaired_craft_fields<'a>(
    job: &'a CraftJob,
    static_data: &blades_lib::static_data::StaticData,
    repair_data: &RepairData,
) -> (Uuid, Cow<'a, Value>) {
    // An item uuid (or nil) in the CraftingStation slot — never a legitimate value:
    // a CraftingType and a Recipe are different game-data objects and never share an id.
    let crafting_type_is_unmappable = stored_crafting_type_is_unserveable(job);
    let from_apk = apk_crafting_type(&job.recipe_id, static_data);
    // A stored type the APK contradicts is a MISLABEL — written by a build that had no
    // recipe→station table and guessed. Correct it, except for the two mod-craft types,
    // which encode the request's `temperingLevel` rather than the recipe.
    let crafting_type_is_mislabelled = match from_apk {
        Some(right) => {
            right != job.crafting_type_id
                && job.crafting_type_id != item_mod_crafting_type(1)
                && job.crafting_type_id != item_mod_crafting_type(0)
        }
        None => false,
    };
    let results_are_empty = match &job.results {
        Value::Object(map) => map.is_empty(),
        Value::Null => true,
        _ => false,
    };
    // Our own fake result (a recipe id in an item-template slot) is broken on its own,
    // whatever the bench says: served on a real station it is the town-build hang (see
    // `results_resolve_in_client`). When the APK knows what the recipe really makes,
    // it is rebuilt below even if the bench name is already right.
    let fake_result_is_rebuildable = results_are_our_own_approximation(job)
        && static_data
            .recipe_crafting_types
            .output_template_of(&job.recipe_id)
            .is_some();
    if !crafting_type_is_unmappable
        && !crafting_type_is_mislabelled
        && !results_are_empty
        && !fake_result_is_rebuildable
    {
        return (job.crafting_type_id, Cow::Borrowed(&job.results));
    }

    let known_recipe = static_data.recipes.get(&job.recipe_id);
    let smith_craftable = static_data.smith_craftables.resolve(&job.recipe_id);

    let candidate_crafting_type = if crafting_type_is_mislabelled {
        from_apk.expect("mislabelled implies the APK has an answer")
    } else if !crafting_type_is_unmappable {
        job.crafting_type_id
    } else if let Some(right) = from_apk {
        // The APK's own recipe -> CraftingType table: the RIGHT bench, not merely a
        // mappable one. Ahead of the captured recipe and the smith guess because it is
        // per-recipe data rather than a capture subset or a template-id coincidence
        // (the loader test pins that it agrees with all 34 captured rows).
        right
    } else if let Some(recipe) = known_recipe {
        recipe.crafting_type_id
    } else if smith_craftable.is_some() {
        smithing_crafting_type(static_data)
    } else {
        derive_plain_craft_type(job.building_id, static_data)
    };

    // The recipe's real output, from the APK. Lets a forge row whose results are only
    // our own approximation be rebuilt into the shape its bench can actually restore,
    // which is the one thing that makes correcting the bench name safe.
    let output_template = static_data
        .recipe_crafting_types
        .output_template_of(&job.recipe_id);
    // Either shape: `mint_recipe_output` emits the one the candidate bench restores, so
    // an Alchemy job keyed by its own recipe id becomes `{<real potion template>: 1}`.
    let rebuildable = results_are_our_own_approximation(job)
        && output_template.is_some()
        && static_data
            .recipe_crafting_types
            .result_shape_of_type(&candidate_crafting_type)
            .is_some();

    let results = if !results_are_empty && !rebuildable {
        Cow::Borrowed(&job.results)
    } else if let Some(recipe) = known_recipe {
        // Fresh instanced ids, exactly as a newly-created job would get.
        Cow::Owned(remint_result_item_ids(recipe.results.clone()))
    } else if let Some(craftable) = smith_craftable {
        // Tempering level is not stored on the job, so a repaired forge result mints at
        // the base level; the item itself is real and finish-able.
        Cow::Owned(mint_smith_craftable(craftable, 0))
    } else if let Some(template) = output_template {
        // Reached only when the results are empty or rebuildable, both of which mean we
        // are free to mint: the recipe's REAL output, in the shape its bench restores.
        Cow::Owned(mint_recipe_output(
            job,
            template,
            candidate_crafting_type,
            static_data,
            repair_data,
        ))
    } else {
        // UNCHANGED, deliberately, and it is the same bad shape as before: one
        // stackable of the recipe's own id.
        //
        // This is the REPAIR path for jobs already stored in a player's town. It
        // cannot refuse — refusing is only available when a craft is being
        // started — and three tests require a repaired job to yield a real grant,
        // because a job that repairs to nothing is one the player can never clear.
        //
        // The create path no longer makes these, so the population is finite and
        // shrinking, and the five characters that held one have been cleaned. But
        // an old stored job still repairs to something the client cannot resolve,
        // and fixing THAT needs the recipe captured or the job dropped — a
        // separate change with its own risk, not a line in this one.
        Cow::Owned(serde_json::json!({ "stackableItems": { job.recipe_id.to_string(): 1 } }))
    };

    reconcile_type_with_results(
        job,
        candidate_crafting_type,
        results,
        static_data,
        crafting_type_is_unmappable,
    )
}

/// True when a job's `results` are OUR OWN unknown-recipe approximation rather than
/// anything retail sent — i.e. a single `stackableItems` entry keyed by the job's own
/// `recipeId`.
///
/// This is the discriminator that makes rebuilding safe, and it is exact rather than
/// heuristic. A recipe id in a `stackableItems` key is a category error — that slot holds
/// an `itemTemplateId`, and the two are disjoint namespaces — so it can only have been
/// written by our own fallback. Measured over every captured craft record:
///
/// | source                              | stackable entries | keyed by the recipe id |
/// |-------------------------------------|-------------------|------------------------|
/// | retail (`blades.bgs.services`)      | 108               | **0**                  |
/// | ours (`127.0.0.1:8087`)             | 328               | **328**                |
///
/// So a self-keyed stackable is never data we must preserve, and a stackable keyed by
/// anything else is never ours to overwrite. Rebuilding is gated on this and nothing
/// else: a genuine retail Alchemy result keyed by a real template is left untouched even
/// though it is also "a stackable on a job we are relabelling".
fn results_are_our_own_approximation(job: &CraftJob) -> bool {
    job.results
        .get("stackableItems")
        .and_then(Value::as_object)
        .is_some_and(|m| m.len() == 1 && m.contains_key(&job.recipe_id.to_string()))
}

/// Mint a recipe's REAL output into the `results` shape its bench restores.
///
/// The APK's `Recipe._outputs[]._itemTemplate` gives the item template a recipe produces
/// (`recipe_crafting_types.json`, 617/617 Smithing recipes). With it we can finally do
/// what [`reconcile_type_with_results`] had to refuse: correct a forge craft's bench name
/// AND give it results the Smithing station can actually restore, instead of choosing
/// between a wrong name and a shape retail never sent.
///
/// Which shape depends on the station, exactly as retail paired them (482/482 captured
/// craft records, no exceptions):
///
///   * Instanced (Smithing / Tempering / Enchanting) → `{"items":[{id, itemTemplateId,
///     temperingLevel, durability}]}`, matching both the captured smithing records and
///     `recipes.json`.
///   * Stackable (Alchemy / DecorationCrafting) → `{"stackableItems":{"<template>": 1}}`
///     — the template id, which is what retail keyed it by, not the recipe id.
///
/// The instanced item's `id` is derived deterministically from the craft job id, NOT
/// randomly. We are reconstructing a record whose real item id was never stored, and this
/// function runs on every read: a fresh `v4` would hand the client a different item id on
/// every `GET /crafts` poll for the same job. A v8 uuid over the job id is stable, unique
/// per job, and self-evidently synthesized.
///
/// `temperingLevel` is 0 because a job does not store the level it was crafted at, and
/// `durability` is that template's real level-0 maximum from the APK's own
/// `item_durability.json` ladder rather than a constant — a flat 150.0 on an Iron Dagger
/// (max 50.0) would hand the client an item at 300% condition. An unknown template falls
/// back to [`SMITH_MINT_DURABILITY`], the value the existing forge mint already ships.
fn mint_recipe_output(
    job: &CraftJob,
    template: Uuid,
    crafting_type_id: Uuid,
    static_data: &blades_lib::static_data::StaticData,
    repair_data: &RepairData,
) -> Value {
    if static_data
        .recipe_crafting_types
        .result_shape_of_type(&crafting_type_id)
        == Some(CraftResultShape::Stackable)
    {
        return serde_json::json!({ "stackableItems": { template.to_string(): 1 } });
    }
    serde_json::json!({
        "items": [{
            "id": Uuid::new_v8(job.id.into_bytes()).to_string(),
            "itemTemplateId": template.to_string(),
            "temperingLevel": 0,
            "durability": repair_data
                .max_durability(template, 0)
                .unwrap_or(SMITH_MINT_DURABILITY),
        }]
    })
}

/// The shape of a `results` object as it will go on the wire, or `None` when it is
/// empty / neither shape (the caller then has nothing to check against).
fn observed_result_shape(results: &Value) -> Option<CraftResultShape> {
    let obj = results.as_object()?;
    if obj
        .get("items")
        .and_then(Value::as_array)
        .map_or(false, |a| !a.is_empty())
    {
        return Some(CraftResultShape::Instanced);
    }
    if obj
        .get("stackableItems")
        .and_then(Value::as_object)
        .map_or(false, |m| !m.is_empty())
    {
        return Some(CraftResultShape::Stackable);
    }
    None
}

/// Refuse to emit a `(craftingTypeId, results)` pair that retail never emitted.
///
/// ## Why this exists
///
/// `craftingTypeId` does not merely *name a bench for the UI*. The client binds the
/// job to the `CraftingStation` of that type and then restores the station's
/// in-progress craft FROM `results` — and each station knows only one result shape.
/// The captures are unambiguous (482/482 retail craft records, see
/// [`blades_lib::static_data::RecipeCraftingTypes::result_shape_of_type`]): Smithing,
/// Tempering and Enchanting always carry `results.items`; Alchemy and
/// DecorationCrafting always carry `results.stackableItems`.
///
/// Report #35 relabelled a "mappable but wrong" stored type from the APK table and
/// deliberately left `results` alone ("only the bench changes"). For the eleven live
/// forge crafts stored as Alchemy that meant emitting **Smithing + `stackableItems`**,
/// a pair that appears nowhere in retail. The affected characters stalled in loading
/// pass 2 with `town_level == -1`: the same stall site as report #34, reached a
/// different way. As Alchemy those rows were inert — the Forge (building type
/// `26fdb92f-…`, whose stations are Smithing / Tempering / Repair / Salvaging) has no
/// Alchemy station for them to bind to — so relabelling them is what *activated* a
/// malformed record that had been harmlessly ignored for weeks.
///
/// ## The rule
///
/// If the type we are about to emit expects a different result shape than the results
/// we actually have, the type loses, not the results — we can always fabricate a
/// plausible bench NAME, but we cannot fabricate the item a Smithing station wants
/// (`smith_craftables.json` resolves none of the live forge recipes, and the recipe id
/// is not an `itemTemplateId`: `items.json` has no entry for `b949b05f-…`). So:
///
///   * stored type still **mappable** → keep it. Wrong bench name, working game. This
///     is exactly what production has been serving, and it loads.
///   * stored type **unmappable** (report #34 — it cannot be served at all) → pick a
///     mappable type whose shape matches the results we have, which is what the
///     pre-table build did and what unblocked #34 in the first place.
///
/// The cost is cosmetic and bounded: some forge crafts keep saying "Alchemy". Naming
/// them correctly needs a recipe→`itemTemplateId` mapping so the results can be
/// rebuilt into `items` alongside the relabel; that is a data-extraction change, not
/// something to guess at here.
///
/// With no table loaded `result_shape_of_type` returns `None` and this is a no-op, so
/// the gate can never make an un-tabled deployment worse.
fn reconcile_type_with_results<'a>(
    job: &'a CraftJob,
    candidate: Uuid,
    results: Cow<'a, Value>,
    static_data: &blades_lib::static_data::StaticData,
    stored_type_is_unmappable: bool,
) -> (Uuid, Cow<'a, Value>) {
    let (Some(wanted), Some(have)) = (
        static_data
            .recipe_crafting_types
            .result_shape_of_type(&candidate),
        observed_result_shape(&results),
    ) else {
        return (candidate, results);
    };
    if wanted == have {
        return (candidate, results);
    }

    if !stored_type_is_unmappable {
        // A real CraftingType is already stored; the only thing wrong with it is the
        // name. Leave it — the player loads.
        return (job.crafting_type_id, results);
    }

    // The stored type cannot be served at all, so something must be chosen. Choose one
    // that matches the results, rather than one that matches the recipe.
    let fallback = match have {
        CraftResultShape::Stackable => derive_plain_craft_type(job.building_id, static_data),
        // Not observed in production (an instanced result under a stackable-producing
        // type), but the same rule applies in the mirror direction.
        CraftResultShape::Instanced => smithing_crafting_type(static_data),
    };
    (fallback, results)
}

/// The bench a recipe belongs to, from the APK-extracted `recipe_crafting_types.json`
/// (`RecipeData._recipeMap` — every recipe the client ships, 2,978 across the 7
/// `CraftingType`s). `None` only when the recipe is not in the shipped client data at
/// all, in which case the caller keeps its fallback.
///
/// This is what closes the hole the create-path and read-path fixes left open. Before
/// the table existed the only recipe→bench data on the server was the ~34 captured rows
/// in `recipes.json`, so an un-captured craft could be given a *valid* CraftingType (any
/// real station unblocks `GetCraftingStation`) but not the *right* one — report #34's
/// second job is a forge craft that fell through to the Alchemy fallback, which unblocks
/// the loading screen while naming the wrong bench to the player. With the table it
/// resolves to Smithing, from data, with nothing guessed.
fn apk_crafting_type(
    recipe_id: &Uuid,
    static_data: &blades_lib::static_data::StaticData,
) -> Option<Uuid> {
    static_data
        .recipe_crafting_types
        .crafting_type_of(recipe_id)
}

/// The universal ALCHEMY crafting type id (capture-confirmed: the craftingTypeId shared
/// by the captured alchemy recipes in recipes.json). Used as the derived type for an
/// un-captured plain craft — the reported freeze is the Alchemist, and alchemy is the
/// plain-craft station most likely to hit an un-captured recipe.
const ALCHEMY_CRAFTING_TYPE_ID: &str = "c9d3b3aa-6f27-4869-9523-c10861f3e292";

/// Derive a VALID `craftingTypeId` for an unknown plain-craft recipe, so the client can
/// map it to a `CraftingStation` (echoing the recipe_id can't be mapped → the Alchemist
/// screen freezes and the app restarts — the temper-hang class of bug, fix e5659c9).
///
/// recipes.json carries no `buildingId`, so we can't build a `building_id → craftingType`
/// lookup from static data today; if the passed `building_id` ever matches a KNOWN
/// recipe's building we'd prefer that, but absent that data we default to the alchemy
/// crafting type (the reported symptom + the common un-captured plain craft). `building_id`
/// and `static_data` are threaded through so a future building→type map can refine this
/// without changing the call site. NEVER returns the recipe id.
fn derive_plain_craft_type(
    _building_id: Uuid,
    static_data: &blades_lib::static_data::StaticData,
) -> Uuid {
    let alchemy = Uuid::parse_str(ALCHEMY_CRAFTING_TYPE_ID).expect("valid alchemy craft type uuid");
    // Prefer the alchemy type only if it actually appears in the loaded recipes (so a
    // future data set that renames it still yields a client-mappable type); else fall
    // back to ANY known recipe's craftingTypeId (still a real CraftingStation), and only
    // as a last resort the hardcoded alchemy id.
    if static_data
        .recipes
        .values()
        .any(|r| r.crafting_type_id == alchemy)
    {
        return alchemy;
    }
    static_data
        .recipes
        .values()
        .map(|r| r.crafting_type_id)
        .next()
        .unwrap_or(alchemy)
}

/// The Smithing station's `craftingTypeId`, ALWAYS echoed for a forge craft (never the
/// recipe id — echoing recipe_id hangs the client, fix e5659c9). Prefer the value loaded
/// from `smith_craftables.json`; fall back to the known Smithing station UUID so the
/// client can still map the CraftingStation if the file is missing.
const SMITHING_CRAFTING_TYPE_ID: &str = "a47707e6-59e9-43b0-a29f-6d703acd8171";

fn smithing_crafting_type(static_data: &blades_lib::static_data::StaticData) -> Uuid {
    static_data
        .smith_craftables
        .smithing_crafting_type_id
        .unwrap_or_else(|| {
            Uuid::parse_str(SMITHING_CRAFTING_TYPE_ID).expect("valid smithing craft type uuid")
        })
}

/// Full durability stamped on a freshly-forged item. The captured smithing recipe result
/// carried a per-tier durability that `smith_craftables.json` does not model per item;
/// 150.0 matches the captured Fine-tier smithing result and is a sane full-durability
/// value (the repair endpoint restores from `item_durability.json` at use time anyway).
const SMITH_MINT_DURABILITY: f64 = 150.0;

/// Mint a smith craftable into a well-formed `{"items":[...]}` results object: a fresh
/// instanced item at the craftable's `itemTemplateId`, with the requested `temperingLevel`
/// and full durability — mirroring how a known smithing recipe's result is shaped
/// (`{id, itemTemplateId, temperingLevel, durability}`). Grade-specific `GRADING` affix
/// property UUIDs are not in this config, so no (malformed) synthetic grading is attached.
/// A unique id is minted now so repeated crafts of the same template never collide when
/// `finish` preserves the id.
///
/// DELIBERATELY still emits no `grade`, and the older claim that grade "is not a separate
/// wire field" was wrong: retail plainly sends a per-item `grade` (32 of the 131 instanced
/// items in `reference/capture-599.jsonl` carry one), and `Item` now models it. What is
/// still missing is the MAPPING. `smith_craftables.json`'s `gradeIndex` runs 0..=8 across
/// its 137 entries while every observed wire `grade` is 1..=6, so they are on different
/// scales and equating them would stamp values retail never emitted onto forge output —
/// worse than omitting the key, which at least matches the pre-existing shape. Resolving
/// this needs either a captured forge result carrying both, or the client's grade table.
fn mint_smith_craftable(
    craftable: &blades_lib::static_data::SmithCraftable,
    tempering_level: u64,
) -> Value {
    serde_json::json!({
        "items": [{
            "id": Uuid::new_v4().to_string(),
            "itemTemplateId": craftable.item_template_id.to_string(),
            "temperingLevel": tempering_level,
            "durability": SMITH_MINT_DURABILITY,
        }]
    })
}

/// The universal temper / enchant `craftingTypeId`s — the ONLY two that appear across
/// `item_mod_recipes.json`. A mod-craft (`itemId` present) MUST report one of these, never
/// the recipe id: `item_mod_recipes.json` is a tiny captured subset (retail has one recipe
/// per item per level), so an unknown recipe reporting `recipe_id` leaves the client unable
/// to map the `CraftingStation` → the temper UI spins forever (fix e5659c9). Every real
/// on-device temper recipe is outside our captured 23, so this path is the common one.
fn item_mod_crafting_type(tempering_level: u64) -> Uuid {
    if tempering_level > 0 {
        // temper
        Uuid::parse_str("06c8087b-ede4-4ce7-8103-6c2067d18498").expect("valid temper craft type")
    } else {
        // enchant
        Uuid::parse_str("aaef180b-8ee7-474a-a7eb-0156aa5529ba").expect("valid enchant craft type")
    }
}

/// Whether `recipe_id` is an enchant or a temper — a recipe that modifies an item
/// rather than making one — by any table that knows it: the APK's enchant recipes,
/// the captured mod recipes, the APK's recipe → CraftingType map, or a captured
/// `recipes.json` job filed under the enchant/temper CraftingType.
fn is_item_mod_recipe(
    recipe_id: Uuid,
    plain_recipe: Option<&blades_lib::static_data::Recipe>,
    mod_recipe: Option<&ItemModRecipe>,
    static_data: &blades_lib::static_data::StaticData,
) -> bool {
    let mod_types = [item_mod_crafting_type(0), item_mod_crafting_type(1)];
    static_data.enchanting.recipes.contains_key(&recipe_id)
        || mod_recipe.is_some()
        || apk_crafting_type(&recipe_id, static_data).is_some_and(|t| mod_types.contains(&t))
        || plain_recipe.is_some_and(|r| mod_types.contains(&r.crafting_type_id))
}

/// A temper or enchant job: it holds an item the player already owned.
fn is_item_mod_job(job: &CraftJob) -> bool {
    job.crafting_type_id == item_mod_crafting_type(1)
        || job.crafting_type_id == item_mod_crafting_type(0)
}

fn batch_size_from_results(results: &Value) -> u32 {
    let from_stackables = results
        .get("stackableItems")
        .and_then(Value::as_object)
        .and_then(|items| items.values().filter_map(Value::as_u64).max())
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| *n > 0);
    if let Some(batch_size) = from_stackables {
        return batch_size;
    }
    results
        .get("items")
        .and_then(Value::as_array)
        .and_then(|items| u32::try_from(items.len()).ok())
        .filter(|n| *n > 0)
        .unwrap_or(1)
}

fn apply_batch_size_to_results(mut results: Value, batch_size: u32) -> Value {
    let multiplier = u64::from(batch_size.max(1));
    if multiplier <= 1 {
        return results;
    }
    if let Some(stackables) = results
        .get_mut("stackableItems")
        .and_then(Value::as_object_mut)
    {
        for count in stackables.values_mut() {
            if let Some(n) = count.as_u64() {
                *count = Value::from(n.saturating_mul(multiplier));
            }
        }
    }
    results
}

/// Tracker #645 (HauDrauf, 2026-11-28, a pre-approved common-good rule, NOT retail):
/// a FULL alchemy brew yields this many potions or poisons instead of retail's 5, with
/// the same brew time and the same cost. Every one of the APK's 140 Alchemy recipes is
/// a potion or a poison. Revert: set it back to [`RETAIL_FULL_BREW`] (5).
pub const POTION_BREW_YIELD_645: u32 = 20;
/// Retail's full alchemy brew: `Recipe._maxBatchSize` 5, one potion per batch unit
/// (`RecipeOutput.Quantity`), and the brew time is `seconds x batchSize`
/// ([`blades_lib::features::recipe_durations`]; every captured brew was a batch of 4-5).
const RETAIL_FULL_BREW: u32 = 5;

/// How many potions a brew of `batch_size` yields: [`POTION_BREW_YIELD_645`] per full
/// brew of 5, pro rata (rounded up) for a smaller batch. Retail: `batch_size`.
fn potion_brew_yield(batch_size: u32) -> u32 {
    (batch_size.max(1).saturating_mul(POTION_BREW_YIELD_645)).div_ceil(RETAIL_FULL_BREW)
}

/// For an ALCHEMY craft, set every stackable in `results` to [`potion_brew_yield`]
/// (SET, not multiply: two captured `recipes.json` brews carry their batch of 5 baked
/// into `results`). Returns the batch the client asked for when the count no longer
/// says it, so [`CraftJobWire`] keeps telling the client the batch it started rather
/// than 20 (retail's wire always had `batchSize` == the stackable count). Any other
/// crafting type is returned untouched.
fn apply_potion_yield_645(
    mut results: Value,
    crafting_type_id: Uuid,
    batch_size: u32,
) -> (Value, Option<u32>) {
    let alchemy = Uuid::parse_str(ALCHEMY_CRAFTING_TYPE_ID).expect("valid alchemy craft type uuid");
    if crafting_type_id != alchemy {
        return (results, None);
    }
    let Some(stackables) = results
        .get_mut("stackableItems")
        .and_then(Value::as_object_mut)
    else {
        return (results, None);
    };
    let batch_size = batch_size.max(1);
    let count = potion_brew_yield(batch_size);
    for v in stackables.values_mut() {
        *v = Value::from(count);
    }
    let advertised = (count != batch_size).then_some(batch_size);
    (results, advertised)
}

fn grade_bare_jewelry_results<R: Rng + ?Sized>(
    mut results: Value,
    game_items: &HashMap<Uuid, GameDataItem>,
    rng: &mut R,
) -> Value {
    let Some(items) = results.get_mut("items").and_then(Value::as_array_mut) else {
        return results;
    };
    for raw in items.iter_mut() {
        let Ok(mut reward_item) = serde_json::from_value::<RewardItem>(raw.clone()) else {
            continue;
        };
        // A crafted ring or necklace: HauDrauf's crafted grade split (#560), also
        // over a grade the recipe's captured result carries.
        crate::jewelry_grade::regrade_crafted(&mut reward_item.item, game_items, rng);
        if let Ok(graded) = serde_json::to_value(reward_item) {
            *raw = graded;
        }
    }
    results
}

/// How long a started job runs: retail's own number for this recipe when the APK ships
/// one (`recipe_durations.json` — the same field the client's recipe screen shows),
/// else `fallback_ms`, the branch's captured / authored / zero duration.
///
/// The APK wins over everything local because everything local is worse: the
/// `smith_craftables.json` durations are authored (132 of 134 items carry 17,999,872 ms,
/// so a 10-minute forge craft ran 5 hours — report #423), captured recipes ignore the
/// batch size and captured tempers ignore the target level.
fn craft_duration_ms(
    recipe_id: Uuid,
    tempering_level: u64,
    batch_size: u32,
    fallback_ms: i64,
) -> i64 {
    blades_lib::features::recipe_durations::duration_ms(&recipe_id, tempering_level, batch_size)
        .unwrap_or(fallback_ms)
}

fn recipe_output_duration_ms(
    out: &blades_lib::features::recipe_outputs::RecipeOutput,
    static_data: &blades_lib::static_data::StaticData,
) -> i64 {
    static_data
        .smith_craftables
        .resolve(&out.output_item_template_id)
        .map(|craftable| craftable.duration_ms)
        .unwrap_or(0)
}

/// Apply the requested `tempering_level` to every item in an `{"items":[...]}` results
/// object. Stackable results are returned unchanged.
fn apply_tempering_to_results(results: &Value, tempering_level: u64) -> Value {
    if tempering_level == 0 {
        return results.clone();
    }
    let mut out = results.clone();
    if let Some(items) = out.get_mut("items").and_then(|v| v.as_array_mut()) {
        for item in items.iter_mut() {
            if let Some(obj) = item.as_object_mut() {
                obj.insert("temperingLevel".to_string(), Value::from(tempering_level));
            }
        }
    }
    out
}

/// Give each instanced item in a `{"items":[...]}` results object a fresh unique `id`.
/// Plain-craft recipe ids are shared placeholders (from `recipes.json`), so two crafts
/// of the same recipe would collide once `finish` preserves the stored id — minting
/// here keeps them unique. Temper/enchant do NOT go through this (they intentionally
/// keep the original backpack item id).
fn remint_result_item_ids(mut results: Value) -> Value {
    if let Some(items) = results.get_mut("items").and_then(|v| v.as_array_mut()) {
        for item in items.iter_mut() {
            if let Some(obj) = item.as_object_mut() {
                obj.insert("id".to_string(), Value::from(Uuid::new_v4().to_string()));
            }
        }
    }
    results
}

/// A tempered item comes back at FULL condition for its NEW level (tracker #419).
///
/// Max durability climbs with the temper level (`item_durability.json`, from the APK's
/// `ItemTemperProperties._maxDurability`), so keeping the old durability left every
/// tempered item below its new maximum — "needs repair" straight off the bench. All 13
/// captured retail temper results (levels +1 to +10) carry exactly the table's maximum
/// at the new level; the three this server answered before the fix carried the old value.
///
/// A template the table does not know keeps its durability: there is no maximum to
/// restore to, and inventing one could lower it.
fn restore_tempered_condition(item: &mut Item, repair_data: &RepairData) {
    if item.tempering_level == 0 {
        return;
    }
    if let Some(max) = repair_data.max_durability(item.item_template_id, item.tempering_level) {
        item.durability = max;
    }
}

/// Apply a temper or enchant to an existing item, returning the mutated copy.
///
/// - `tempering_level > 0` → **temper**: set `temperingLevel`, keeping everything else
///   (including existing enchants — matches the captured temper response).
/// - otherwise → **enchant**: replace `properties.enchanting` with a fresh roll
///   ([`roll_enchant`]) when the APK knows the recipe; else with a uniformly random one
///   of the recipe's captured outcomes; else leave the item unchanged (lenient).
///
/// The item's `arcaneTier` is never changed. It is a property of the item that the
/// enchant READS (it fixes the secondary count), not one it writes: three captured
/// shields went in without an arcane tier and came out without one, including the one
/// that rolled two secondaries, and unenchanted items in retail inventories already
/// carry `arcaneTier: 2`. Stamping a captured outcome's tier (what this used to do)
/// turned a plain item arcane whenever the outcome it drew came from an arcane one.
fn apply_item_mod<R: Rng + ?Sized>(
    existing: &Item,
    tempering_level: u64,
    recipe_id: Uuid,
    captured: Option<&ItemModRecipe>,
    enchanting: &EnchantingData,
    game_items: &HashMap<Uuid, GameDataItem>,
    rng: &mut R,
) -> Item {
    let mut item = existing.clone();
    if tempering_level > 0 {
        item.tempering_level = tempering_level;
        return item;
    }
    if let Some(recipe) = enchanting.recipes.get(&recipe_id) {
        item.properties.enchanting = roll_enchant(
            rng,
            recipe,
            enchanting.table_for(&item.item_template_id),
            Some(&item.item_template_id),
            item.arcane_tier,
            enchanting,
        );
    } else if let Some(rec) = captured.filter(|r| !r.outcomes.is_empty()) {
        let idx = rng.random_range(0..rec.outcomes.len());
        item.properties.enchanting = rec.outcomes[idx].enchanting.clone();
    }
    crate::jewelry_grade::grade_if_bare(&mut item, game_items, rng);
    item
}

/// Retail's enchant roll, from the client's own tables (`enchanting.json`):
///
/// 1. the recipe's primary property at the recipe's tier (83/83 captured outcomes);
/// 2. a secondary COUNT drawn from the item's `ArcaneTier` odds when it has one
///    (tier 1 → exactly 1, tier 2 → exactly 2; 34/34 captured arcane-2 enchants had 2,
///    which the non-arcane odds would produce with probability 0.15^34), else from the
///    item type's `SecondaryEnchantmentEffectData` odds (weapons: 0.60 / 0.25 / 0.15),
///    unless `enchant_tuning.json`'s `secondaryCountOdds` overrides that type, or
///    `topTierJewellery` covers the item's template (#581: top-tier rings and
///    necklaces, 20% one / 80% two);
/// 3. that many secondaries, each a weighted draw WITHOUT replacement from the table's
///    pool (no captured item ever repeats one: 0 of 34, where drawing with replacement
///    repeats one about 15% of the time), each at the primary's tier (every captured
///    secondary matches it).
///
/// An item whose template has no table gets the primary alone.
fn roll_enchant<R: Rng + ?Sized>(
    rng: &mut R,
    recipe: &EnchantRecipe,
    table: Option<&SecondaryEnchantTable>,
    item_template_id: Option<&Uuid>,
    arcane_tier: Option<u64>,
    enchanting: &EnchantingData,
) -> Vec<ItemSingleProperty> {
    let mut out = vec![ItemSingleProperty {
        id: recipe.property,
        tier: recipe.tier,
    }];
    let Some(table) = table else { return out };
    let count = weighted_index(
        rng,
        enchanting.item_count_odds(table, item_template_id, arcane_tier),
    )
    .unwrap_or(0);
    let mut pool: Vec<(Uuid, f64)> = table
        .properties
        .iter()
        .filter(|p| p.weight > 0.0 && p.id != recipe.property)
        .map(|p| (p.id, enchanting.secondary_weight(table, p.weight)))
        .collect();
    for _ in 0..count {
        let weights: Vec<f64> = pool.iter().map(|p| p.1).collect();
        let Some(i) = weighted_index(rng, &weights) else {
            break;
        };
        let (id, _) = pool.remove(i);
        out.push(ItemSingleProperty {
            id,
            tier: recipe.tier,
        });
    }
    out
}

/// One `info` line per [`roll_enchant`] roll, so the odds can be checked against
/// `enchanting.json` from journald (tracker #415). Pure: it reads the roll's RESULT
/// (`rolled` = primary, then the secondaries in draw order) and never re-rolls.
///
/// `table` is the index into `secondaryTables`, and `item_type` / `weapon_type` /
/// `slot` are that table's own keys (a table with `slot=0` serves every slot), so a
/// tally keys on `table=`. `count` is the number of secondaries rolled, which is the
/// drawn count unless the table's pool ran dry first.
///
/// `None` when [`roll_enchant`] did not produce the result: the recipe is not in the
/// APK tables, so the enchant came from a captured outcome instead.
fn enchant_roll_log_line(
    character_id: Uuid,
    item_template_id: Uuid,
    recipe_id: Uuid,
    arcane_tier: Option<u64>,
    rolled: &[ItemSingleProperty],
    enchanting: &EnchantingData,
) -> Option<String> {
    fn opt<T: std::fmt::Display>(v: Option<T>) -> String {
        v.map_or_else(|| "none".to_string(), |v| v.to_string())
    }
    let recipe = enchanting.recipes.get(&recipe_id)?;
    let table_index = enchanting
        .templates
        .get(&blades_lib::game_data::newblades_content::base_template(
            item_template_id,
        ))
        .copied();
    let table = table_index.and_then(|i| enchanting.secondary_tables.get(i));
    let secondaries: Vec<String> = rolled.iter().skip(1).map(|p| p.id.to_string()).collect();
    Some(format!(
        "enchant rolled: character={character_id} template={item_template_id} \
         recipe={recipe_id} table={} item_type={} weapon_type={} slot={} primary={} \
         tier={} arcane_tier={} count={} secondaries=[{}]",
        opt(table.and(table_index)),
        opt(table.and_then(|t| t.item_type)),
        opt(table.and_then(|t| t.weapon_type)),
        opt(table.and_then(|t| t.equipment_slot)),
        recipe.property,
        recipe.tier,
        opt(arcane_tier),
        secondaries.len(),
        secondaries.join(","),
    ))
}

/// One enchant roll as `POST /crafts` rolls it, for the pity timer's tests.
#[cfg(test)]
pub(crate) fn roll_item_for_test<R: Rng + ?Sized>(
    item: &Item,
    recipe_id: Uuid,
    enchanting: &EnchantingData,
    rng: &mut R,
) -> Item {
    apply_item_mod(item, 0, recipe_id, None, enchanting, &HashMap::new(), rng)
}

/// Index drawn in proportion to `weights` (non-positive weights never win); `None` when
/// nothing has positive weight.
fn weighted_index<R: Rng + ?Sized>(rng: &mut R, weights: &[f64]) -> Option<usize> {
    let total: f64 = weights.iter().filter(|w| **w > 0.0).sum();
    if total <= 0.0 {
        return None;
    }
    let mut x = rng.random::<f64>() * total;
    let mut last = None;
    for (i, &w) in weights.iter().enumerate() {
        if w <= 0.0 {
            continue;
        }
        if x < w {
            return Some(i);
        }
        x -= w;
        last = Some(i);
    }
    // Only reachable through float rounding at the very top of the range.
    last
}

/// Build a `RewardGrant` from a craft job's stored `results` value. Instanced items
/// keep the `id` stored in the job — for temper/enchant that is the ORIGINAL backpack
/// item id (retail preserves it through the craft, and the client tracks the item in
/// the smithy by that id; re-minting it here desynced the client → the temper "hung"
/// after the gem speed-up). Plain-craft ids are made unique at create time (see
/// `remint_result_item_ids`), so preserving them here never collides. Stackable items
/// are carried over verbatim.
fn reward_from_results(results: &Value) -> RewardGrant {
    let mut reward = RewardGrant::default();

    // Instanced items branch: `{"items": [{id, itemTemplateId, temperingLevel, durability, properties?}]}`
    if let Some(items_val) = results.get("items").and_then(|v| v.as_array()) {
        for item_val in items_val {
            let template_id = item_val
                .get("itemTemplateId")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse::<Uuid>().ok())
                .unwrap_or_else(Uuid::nil);
            let tempering_level = item_val
                .get("temperingLevel")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let durability = item_val
                .get("durability")
                .and_then(|v| v.as_f64())
                .unwrap_or(100.0);
            // Carry properties verbatim if present, else default (empty).
            let properties: ItemPropertiesAll = item_val
                .get("properties")
                .and_then(|p| serde_json::from_value(p.clone()).ok())
                .unwrap_or_default();
            let id = item_val
                .get("id")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse::<Uuid>().ok())
                .unwrap_or_else(Uuid::new_v4);
            // `grade` / `arcaneTier` ride through VERBATIM, absent staying absent. Both
            // are real captured keys in `recipes.json`'s results (5 grades, 6 arcane
            // tiers) and were silently dropped here for as long as `Item` had no field
            // to put them in — the craft handed the client back a rarer item than the
            // capture said it was.
            let grade = item_val.get("grade").and_then(|v| v.as_u64());
            let arcane_tier = item_val.get("arcaneTier").and_then(|v| v.as_u64());
            reward.items.push(RewardItem {
                id, // preserve the stored id (temper/enchant keep the item's own id)
                item: Item {
                    item_template_id: template_id,
                    grade,
                    tempering_level,
                    durability,
                    properties,
                    arcane_tier,
                },
            });
        }
    }

    // Stackable items branch: `{"stackableItems": {"<templateId>": <count>}}`
    if let Some(stacks) = results.get("stackableItems").and_then(|v| v.as_object()) {
        for (tmpl_str, count_val) in stacks {
            if let (Ok(tmpl), Some(count)) = (tmpl_str.parse::<Uuid>(), count_val.as_u64()) {
                reward.stackable_items.insert(tmpl, count);
            }
        }
    }

    reward
}

// ── DB helpers (identical pattern to shop.rs / challenge.rs) ─────────────────

async fn load_owned(
    conn: &mut diesel_async::AsyncPgConnection,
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
        .ok_or_else(|| BladeApiError::new(StatusCode::NOT_FOUND, 20000, 2))
}

async fn write_back(
    conn: &mut diesel_async::AsyncPgConnection,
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

#[cfg(test)]
mod tests {
    use super::*;
    use blades_lib::static_data::EnchantOutcome;
    use blades_lib::user_data::{ItemPropertiesAll, ItemSingleProperty};

    fn prop(n: u128) -> ItemSingleProperty {
        ItemSingleProperty {
            id: Uuid::from_u128(n),
            tier: 10,
        }
    }

    fn item_with(tempering: u64, enchants: Vec<ItemSingleProperty>) -> Item {
        Item {
            item_template_id: Uuid::from_u128(0xABCD),
            tempering_level: tempering,
            durability: 300.0,
            grade: None,
            arcane_tier: None,
            properties: ItemPropertiesAll {
                enchanting: enchants,
                grading: vec![],
            },
        }
    }

    fn enchant_recipe(outcomes: Vec<EnchantOutcome>) -> ItemModRecipe {
        ItemModRecipe {
            crafting_type_id: Uuid::from_u128(0x1),
            duration_ms: 0,
            kind: "enchant".into(),
            outcomes,
        }
    }

    use rand::{SeedableRng, rngs::StdRng};
    use std::collections::HashMap;

    const ANY_RECIPE: Uuid = Uuid::from_u128(0x5EC1);

    fn seeded(seed: u64) -> StdRng {
        StdRng::seed_from_u64(seed)
    }

    /// Only the APK tables, read once (not the whole deploy dir).
    fn deploy_enchanting() -> &'static EnchantingData {
        static E: std::sync::OnceLock<EnchantingData> = std::sync::OnceLock::new();
        E.get_or_init(|| {
            let p = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../deploy/static/enchanting.json");
            serde_json::from_slice(&std::fs::read(p).expect("enchanting.json")).expect("parses")
        })
    }

    fn no_game_items() -> &'static HashMap<Uuid, GameDataItem> {
        static I: std::sync::OnceLock<HashMap<Uuid, GameDataItem>> = std::sync::OnceLock::new();
        I.get_or_init(HashMap::new)
    }

    fn deploy_items() -> &'static HashMap<Uuid, GameDataItem> {
        static I: std::sync::OnceLock<HashMap<Uuid, GameDataItem>> = std::sync::OnceLock::new();
        I.get_or_init(|| {
            let p = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../deploy/static/parsed.json");
            let gd: blades_lib::game_data::GameData =
                serde_json::from_slice(&std::fs::read(p).expect("parsed.json")).expect("parses");
            gd.items_template
        })
    }

    fn uuid(s: &str) -> Uuid {
        Uuid::parse_str(s).unwrap()
    }

    const MADNESS_BATTLEAXE: &str = "80344fa2-2c4a-4ef3-a5e3-7533b712a740";
    // Report #229. The APK's items.json: the helmet is equipmentSlot 1, the armor 3.
    const DRAGONSCALE_HELMET: &str = "d00c04af-562d-48d8-b38d-10621e55dadd";
    const DRAGONSCALE_ARMOR: &str = "659dd496-f71e-4cf8-aaee-8f0c4723410e";
    const DRAGONSCALE_HELMET_RECIPE: &str = "c71163af-2dad-45ce-b5d8-c64591c8c397";
    const DRAGONSCALE_ARMOR_RECIPE: &str = "877b0423-0508-4ae8-b317-56ea8b77ff83";
    const GOLD_EMERALD_RING: &str = "d408a912-3a4f-4b2a-bf4d-a55b78910f08";
    /// `Enchant.Recipe.DamageMagickaT10`, the recipe of all 34 captured arcane-2 jobs.
    const MAGICKA_DAMAGE_T10: &str = "e0d48d1a-8d8e-4c76-bfeb-970d80f9b838";

    fn madness_battleaxe(arcane_tier: Option<u64>) -> Item {
        Item {
            item_template_id: uuid(MADNESS_BATTLEAXE),
            tempering_level: 10,
            durability: 325.0,
            grade: None,
            arcane_tier,
            properties: ItemPropertiesAll::default(),
        }
    }

    /// Tracker #415: logging the roll must not change it. Pinned against the output
    /// of `roll_enchant` BEFORE the log line existed — same seed, same properties,
    /// same next RNG draw (so nothing after the roll is shifted either).
    #[test]
    fn roll_enchant_sequence_is_unchanged_by_the_roll_log() {
        let e = deploy_enchanting();
        let recipe = &e.recipes[&uuid(MAGICKA_DAMAGE_T10)];
        let table = e.table_for(&uuid(MADNESS_BATTLEAXE));
        let primary = "5a145cf8-3a20-4b8a-bf6d-8ee1607d3417";
        let s1 = "8f372d6d-2620-42ab-809b-edb4d5d1e528";
        let s2 = "a869f868-c23f-45bb-9159-d62b42236a4a";
        let cases: [(Option<u64>, u64, &[&str], u64); 4] = [
            (None, 1, &[primary, s1, s2], 3238990930839348691),
            (None, 2, &[primary], 323696506357721662),
            (Some(2), 1, &[primary, s1, s2], 3238990930839348691),
            (Some(1), 1, &[primary, s1], 7894741264938617306),
        ];
        for (arcane, seed, want, want_next) in cases {
            let mut rng = seeded(seed);
            let out = roll_enchant(&mut rng, recipe, table, None, arcane, e);
            let ids: Vec<String> = out.iter().map(|p| p.id.to_string()).collect();
            assert_eq!(ids, want, "arcane {arcane:?} seed {seed}");
            assert!(out.iter().all(|p| p.tier == 10));
            assert_eq!(
                rng.random::<u64>(),
                want_next,
                "arcane {arcane:?} seed {seed}"
            );
        }

        // 1000 seeds: the secondary-count histogram and a digest of every result and
        // of the draw after it, as recorded before the change.
        let mut hist = [0u32; 3];
        let mut digest = 0u64;
        for seed in 0..1000u64 {
            let mut rng = seeded(seed);
            let out = roll_enchant(&mut rng, recipe, table, None, None, e);
            hist[out.len() - 1] += 1;
            let next: u64 = rng.random();
            digest ^= next.rotate_left((seed % 64) as u32);
            for p in &out {
                digest ^= p.id.as_u128() as u64;
                digest = digest.rotate_left(7);
            }
        }
        assert_eq!(hist, [612, 232, 156]);
        assert_eq!(digest, 15790792842087231457);
    }

    #[test]
    fn enchant_roll_log_line_names_the_roll() {
        let e = deploy_enchanting();
        let character = Uuid::from_u128(0xC0FFEE);
        let rolled = roll_enchant(
            &mut seeded(1),
            &e.recipes[&uuid(MAGICKA_DAMAGE_T10)],
            e.table_for(&uuid(MADNESS_BATTLEAXE)),
            None,
            None,
            e,
        );
        let line = enchant_roll_log_line(
            character,
            uuid(MADNESS_BATTLEAXE),
            uuid(MAGICKA_DAMAGE_T10),
            None,
            &rolled,
            e,
        )
        .expect("an APK recipe is rolled by roll_enchant");
        let table = e.templates[&uuid(MADNESS_BATTLEAXE)];
        let t = &e.secondary_tables[table];
        assert_eq!(
            line,
            format!(
                "enchant rolled: character=00000000-0000-0000-0000-000000c0ffee \
                 template={MADNESS_BATTLEAXE} recipe={MAGICKA_DAMAGE_T10} table={table} \
                 item_type={} weapon_type={} slot={} \
                 primary=5a145cf8-3a20-4b8a-bf6d-8ee1607d3417 tier=10 arcane_tier=none \
                 count=2 secondaries=[8f372d6d-2620-42ab-809b-edb4d5d1e528,\
                 a869f868-c23f-45bb-9159-d62b42236a4a]",
                t.item_type.unwrap(),
                t.weapon_type.unwrap(),
                t.equipment_slot.unwrap(),
            )
        );
    }

    #[test]
    fn enchant_roll_log_line_handles_arcane_no_secondaries_and_no_table() {
        let e = deploy_enchanting();
        let recipe = &e.recipes[&uuid(MAGICKA_DAMAGE_T10)];
        let primary = ItemSingleProperty {
            id: recipe.property,
            tier: recipe.tier,
        };
        // Arcane tier is printed; no secondaries is an empty list.
        let line = enchant_roll_log_line(
            Uuid::nil(),
            uuid(MADNESS_BATTLEAXE),
            uuid(MAGICKA_DAMAGE_T10),
            Some(2),
            std::slice::from_ref(&primary),
            e,
        )
        .unwrap();
        assert!(
            line.contains(" arcane_tier=2 count=0 secondaries=[]"),
            "{line}"
        );
        // A template with no table: every table field is `none`.
        let line = enchant_roll_log_line(
            Uuid::nil(),
            Uuid::from_u128(0xABCD),
            uuid(MAGICKA_DAMAGE_T10),
            None,
            std::slice::from_ref(&primary),
            e,
        )
        .unwrap();
        assert!(
            line.contains(" table=none item_type=none weapon_type=none slot=none "),
            "{line}"
        );
        // Not an APK recipe: the result came from a captured outcome, not a roll.
        assert_eq!(
            enchant_roll_log_line(
                Uuid::nil(),
                uuid(MADNESS_BATTLEAXE),
                ANY_RECIPE,
                None,
                &[primary],
                e,
            ),
            None
        );
    }

    /// Tracker #728 (Arwald, 2026-12-27: "the helmet was not dual assured"). Dagmar's
    /// Hero's Helm reached the enchant as an instance WITHOUT `arcaneTier` (a pre-#890
    /// promotion), so Fortify Health T10 rolled the plain helmet odds and drew no
    /// secondary. The start path now restores Arcane II first: every roll then has
    /// exactly two secondaries. CONTROL: the same tierless helm without the step
    /// rolls fewer than two in some seeds, so the 200 rolls can tell the two apart.
    #[test]
    fn report_728_a_tierless_heros_helm_still_rolls_two_secondaries() {
        use blades_lib::game_data::newblades_content::happy_hour_trophies::{
            ARCANE_TIER, HEROS_HELM, ensure_arcane_tier,
        };
        crate::arena::combat::clone_registry_fixture::install();
        const FORTIFY_HEALTH_T10: &str = "5d89180f-b4fc-4e57-b440-c9d018a4f55f";
        let e = deploy_enchanting();
        // The helm resolves its base's (Dragonplate Helmet) secondary table.
        assert!(e.table_for(&uuid(HEROS_HELM)).is_some());
        let tierless = Item {
            item_template_id: uuid(HEROS_HELM),
            tempering_level: 0,
            durability: 325.0,
            grade: None,
            arcane_tier: None,
            properties: ItemPropertiesAll::default(),
        };
        let roll = |item: &Item, seed: u64| {
            apply_item_mod(
                item,
                0,
                uuid(FORTIFY_HEALTH_T10),
                None,
                e,
                no_game_items(),
                &mut seeded(seed),
            )
        };
        let mut healed = tierless.clone();
        assert!(ensure_arcane_tier(&mut healed));
        let mut short_without = 0;
        for seed in 0..200 {
            let out = roll(&healed, seed);
            assert_eq!(out.arcane_tier, Some(ARCANE_TIER), "seed {seed}");
            let ench = &out.properties.enchanting;
            assert_eq!(ench.len(), 3, "seed {seed}: primary + two secondaries");
            assert_eq!(ench[0].id, uuid("b4de8d1b-d8a1-4575-8517-c1e5800a7525"));
            assert!(ench.iter().all(|p| p.tier == 10));
            assert_ne!(
                ench[1].id, ench[2].id,
                "seed {seed}: two different secondaries"
            );
            if roll(&tierless, seed).properties.enchanting.len() < 3 {
                short_without += 1;
            }
        }
        assert!(
            short_without > 0,
            "control: a tierless helm must sometimes roll < 2 secondaries"
        );
    }

    #[test]
    fn temper_sets_level_and_keeps_enchants() {
        let existing = item_with(0, vec![prop(1), prop(2)]);
        let out = apply_item_mod(
            &existing,
            10,
            ANY_RECIPE,
            None,
            deploy_enchanting(),
            no_game_items(),
            &mut seeded(1),
        );
        assert_eq!(out.tempering_level, 10);
        assert_eq!(
            out.properties.enchanting.len(),
            2,
            "existing enchants preserved"
        );
        assert_eq!(out.durability, 300.0);
        assert_eq!(out.item_template_id, existing.item_template_id);
    }

    /// Tracker #419, against retail's own numbers: capture 129863 tempered template
    /// `01d19d80-…` to +5 and got 416.875 back; capture 225292 tempered `cdbabba6-…` to +1
    /// and got 51.76 (the table's 51.7599983…). Worn or unworn going in, the item
    /// leaves the bench at the new level's maximum.
    #[test]
    fn a_tempered_item_leaves_the_bench_at_full_condition() {
        let rd = repair_data_from_deploy();
        for (template, level, retail) in [
            ("01d19d80-cd29-4afc-80d1-0d8ff4a0219f", 5, 416.875),
            ("cdbabba6-a6a2-46ed-a086-93d77acc274a", 1, 51.76),
        ] {
            let Some(max) = rd.max_durability(uuid(template), level) else {
                panic!("{template} missing from item_durability.json");
            };
            assert!(
                (max - retail).abs() < 1e-3,
                "{template}: table {max} vs retail {retail}"
            );
            for before in [rd.max_durability(uuid(template), level - 1).unwrap(), 1.0] {
                let mut item = Item {
                    item_template_id: uuid(template),
                    tempering_level: level,
                    durability: before,
                    grade: None,
                    arcane_tier: None,
                    properties: ItemPropertiesAll::default(),
                };
                restore_tempered_condition(&mut item, rd);
                assert_eq!(item.durability, max, "{template} +{level} from {before}");
                assert!(!rd.needs_repair(&item));
            }
        }

        // No row in the table: nothing to restore to, so leave it alone.
        let mut unknown = item_with(3, vec![]);
        restore_tempered_condition(&mut unknown, rd);
        assert_eq!(unknown.durability, 300.0);
    }

    /// The captured-outcome fallback (a recipe the APK tables lack) still applies an
    /// outcome and keeps tempering — and never copies the outcome's arcane tier onto
    /// the item: arcane is the item's own, and a plain item stays plain.
    #[test]
    fn enchant_fallback_applies_outcome_and_keeps_the_items_own_arcane_tier() {
        let recipe = enchant_recipe(vec![EnchantOutcome {
            enchanting: vec![prop(0xAA), prop(0xBB), prop(0xCC)],
            arcane_tier: Some(2),
        }]);
        let none = EnchantingData::default();
        let plain = item_with(5, vec![]);
        let out = apply_item_mod(
            &plain,
            0,
            ANY_RECIPE,
            Some(&recipe),
            &none,
            no_game_items(),
            &mut seeded(1),
        );
        assert_eq!(
            out.properties.enchanting.len(),
            3,
            "enchants applied from outcome"
        );
        assert_eq!(out.tempering_level, 5, "tempering preserved on enchant");
        assert_eq!(out.arcane_tier, None, "a plain item must not turn arcane");
        let j = serde_json::to_string(&out).unwrap();
        assert!(
            !j.contains("arcaneTier"),
            "absent arcane tier must be omitted: {j}"
        );

        let arcane = Item {
            arcane_tier: Some(1),
            ..item_with(5, vec![])
        };
        let out = apply_item_mod(
            &arcane,
            0,
            ANY_RECIPE,
            Some(&recipe),
            &none,
            no_game_items(),
            &mut seeded(1),
        );
        assert_eq!(out.arcane_tier, Some(1), "the item's own tier survives");
    }

    /// Rings and necklaces are always graded in retail (see `jewelry_grade`'s
    /// 1,121-item audit). If a legacy bare jewelry item reaches enchanting, the result
    /// still has to carry the ability affixes the UI displays beside the enchant.
    #[test]
    fn enchanting_bare_jewelry_adds_grade_and_grading() {
        // An ordinary ring. This used to be the Ring of Searing, a fixed
        // (mandatory-property) template that is never graded (#8): see
        // `enchanting_a_fixed_ring_keeps_it_ungraded`.
        const BRASS_PEARL_RING: &str = "869bf6f4-f7fb-43cf-b264-02b84f9a5425";
        let mut ring = item_with(0, vec![]);
        ring.item_template_id = uuid(BRASS_PEARL_RING);

        let out = apply_item_mod(
            &ring,
            0,
            uuid(MAGICKA_DAMAGE_T10),
            None,
            deploy_enchanting(),
            deploy_items(),
            &mut seeded(264),
        );

        assert!(
            !out.properties.enchanting.is_empty(),
            "the enchant itself is present"
        );
        let grade = out.grade.expect("enchanted ring must carry a grade");
        assert!(
            !out.properties.grading.is_empty(),
            "enchanted ring must carry ability GRADING"
        );
        assert_eq!(
            grade,
            out.properties.grading.iter().map(|p| p.tier).sum::<u64>()
        );
        assert_eq!(
            out.tempering_level, 0,
            "graded jewelry has no wear fields on the wire"
        );
        assert_eq!(out.durability, 0.0, "graded jewelry has no durability");
    }

    /// #8: a fixed ring (template-authored properties) takes the player's enchant
    /// but is never graded — retail's enchanted Rings of Dremora carry ENCHANTING
    /// and no grade.
    #[test]
    fn enchanting_a_fixed_ring_keeps_it_ungraded() {
        const RING_OF_SEARING: &str = "3833ad47-86c6-427a-b30e-8d3e1f27b1d7";
        let mut ring = item_with(0, vec![]);
        ring.item_template_id = uuid(RING_OF_SEARING);
        let out = apply_item_mod(
            &ring,
            0,
            uuid(MAGICKA_DAMAGE_T10),
            None,
            deploy_enchanting(),
            deploy_items(),
            &mut seeded(264),
        );
        assert!(
            !out.properties.enchanting.is_empty(),
            "the enchant itself is present"
        );
        assert_eq!(out.grade, None);
        assert!(out.properties.grading.is_empty());
    }

    /// Negative control: the same enchant on ordinary gear must not invent jewelry-only
    /// ability affixes or a grade.
    #[test]
    fn enchanting_gear_does_not_add_jewelry_grading() {
        let out = apply_item_mod(
            &madness_battleaxe(None),
            0,
            uuid(MAGICKA_DAMAGE_T10),
            None,
            deploy_enchanting(),
            deploy_items(),
            &mut seeded(264),
        );
        assert!(
            !out.properties.enchanting.is_empty(),
            "control enchant should still apply"
        );
        assert_eq!(out.grade, None);
        assert!(out.properties.grading.is_empty());
        assert!(out.durability > 0.0, "gear keeps durability");
    }

    /// `reward_from_results` hand-rolls an `Item` out of the stored results `Value`, so it
    /// is its own drop risk independent of the struct: a captured result carrying a grade
    /// and an arcane tier must arrive with both. `recipes.json` really does carry these (5
    /// grades, 6 arcane tiers), and every one of them was lost here.
    #[test]
    fn reward_from_results_carries_grade_and_arcane_tier() {
        let results = serde_json::json!({
            "items": [{
                "id": "3ad24023-f66f-4ef4-8f96-63166533bce5",
                "itemTemplateId": "9e0714d7-2a10-406d-a3eb-9b8ca95e14ad",
                "grade": 4,
                "arcaneTier": 2
            }]
        });
        let reward = reward_from_results(&results);
        assert_eq!(reward.items.len(), 1);
        assert_eq!(
            reward.items[0].item.grade,
            Some(4),
            "grade lost in reward_from_results"
        );
        assert_eq!(
            reward.items[0].item.arcane_tier,
            Some(2),
            "arcaneTier lost in reward_from_results"
        );

        // A gear result with neither key stays bare (no invented zeros).
        let plain = serde_json::json!({
            "items": [{
                "id": "3ad24023-f66f-4ef4-8f96-63166533bce5",
                "itemTemplateId": "9e0714d7-2a10-406d-a3eb-9b8ca95e14ad",
                "temperingLevel": 3,
                "durability": 90.0
            }]
        });
        let bare = reward_from_results(&plain);
        assert_eq!(bare.items[0].item.grade, None);
        assert_eq!(bare.items[0].item.arcane_tier, None);
    }

    /// The old pick was `item_id % outcomes.len()`: one item, one enchant, forever. The
    /// same item must now reach every outcome, and the seed alone must decide which.
    #[test]
    fn enchant_fallback_pick_is_random_not_a_function_of_the_item() {
        let recipe = enchant_recipe(vec![
            EnchantOutcome {
                enchanting: vec![prop(1)],
                arcane_tier: None,
            },
            EnchantOutcome {
                enchanting: vec![prop(2), prop(3)],
                arcane_tier: None,
            },
        ]);
        let none = EnchantingData::default();
        let existing = item_with(0, vec![]);
        let mut rng = seeded(7);
        let lens: std::collections::HashSet<usize> = (0..64)
            .map(|_| {
                apply_item_mod(
                    &existing,
                    0,
                    ANY_RECIPE,
                    Some(&recipe),
                    &none,
                    no_game_items(),
                    &mut rng,
                )
                .properties
                .enchanting
                .len()
            })
            .collect();
        assert_eq!(lens.len(), 2, "one item must reach both outcomes: {lens:?}");
        // Control: the same seed reproduces the same roll.
        let a = apply_item_mod(
            &existing,
            0,
            ANY_RECIPE,
            Some(&recipe),
            &none,
            no_game_items(),
            &mut seeded(3),
        );
        let b = apply_item_mod(
            &existing,
            0,
            ANY_RECIPE,
            Some(&recipe),
            &none,
            no_game_items(),
            &mut seeded(3),
        );
        assert_eq!(a.properties.enchanting, b.properties.enchanting);
    }

    #[test]
    fn enchant_without_recipe_is_lenient_noop() {
        let existing = item_with(3, vec![prop(1)]);
        let out = apply_item_mod(
            &existing,
            0,
            ANY_RECIPE,
            None,
            deploy_enchanting(),
            no_game_items(),
            &mut seeded(1),
        );
        assert_eq!(out.tempering_level, 3);
        assert_eq!(
            out.properties.enchanting.len(),
            1,
            "unchanged when no recipe"
        );
    }

    /// Roll `n` enchants of a Madness Battleaxe with the Magicka Damage T10 recipe.
    fn roll_battleaxe(
        n: usize,
        arcane_tier: Option<u64>,
        seed: u64,
    ) -> Vec<Vec<ItemSingleProperty>> {
        let e = deploy_enchanting();
        let item = madness_battleaxe(arcane_tier);
        let mut rng = seeded(seed);
        (0..n)
            .map(|_| {
                apply_item_mod(
                    &item,
                    0,
                    uuid(MAGICKA_DAMAGE_T10),
                    None,
                    e,
                    no_game_items(),
                    &mut rng,
                )
                .properties
                .enchanting
            })
            .collect()
    }

    /// The owner's question, answered by the code: a non-arcane Madness Battleaxe gets
    /// 0 / 1 / 2 secondaries at 60% / 25% / 15% (`SecondaryEnchantmentEffectData` for
    /// Weapon/Battleaxe). 20,000 seeded rolls; the tolerance is ~5 standard errors, so
    /// a correct roll does not flake and a wrong table (any other weapon-agnostic odds
    /// in the file: 0.5/0.3/0.2, 0.3/0.4/0.3, …) fails.
    #[test]
    fn madness_battleaxe_secondary_count_matches_retail_odds() {
        let n = 20_000;
        let rolls = roll_battleaxe(n, None, 42);
        let mut counts = [0usize; 3];
        for r in &rolls {
            counts[r.len() - 1] += 1;
        }
        for (k, want) in [(0, 0.60), (1, 0.25), (2, 0.15)] {
            let got = counts[k] as f64 / n as f64;
            let se = (want * (1.0 - want) / n as f64).sqrt();
            assert!(
                (got - want).abs() < 5.0 * se,
                "P({k} secondaries) = {got:.4}, retail {want} (counts {counts:?})"
            );
        }
    }

    /// Every roll: primary first at the recipe's property and tier, secondaries from the
    /// battleaxe pool, all distinct, all at the primary's tier; the 0.18-weight
    /// "Fortify <status>" group lands as often as weighted-without-replacement says
    /// (P(in a 2-draw) = 0.353 each vs 0.147 for the 0.07 group). Control: a uniform
    /// pick would put each at 0.25, which the tolerance rejects.
    #[test]
    fn madness_battleaxe_secondaries_are_weighted_distinct_and_at_the_primary_tier() {
        let e = deploy_enchanting();
        let recipe = &e.recipes[&uuid(MAGICKA_DAMAGE_T10)];
        let table = e
            .table_for(&uuid(MADNESS_BATTLEAXE))
            .expect("battleaxe table");
        let weight: HashMap<Uuid, f64> = table
            .properties
            .iter()
            .filter(|p| p.weight > 0.0)
            .map(|p| (p.id, p.weight))
            .collect();
        let rolls = roll_battleaxe(20_000, Some(2), 9);
        let mut hits: HashMap<Uuid, usize> = HashMap::new();
        for r in &rolls {
            assert_eq!(
                r[0],
                ItemSingleProperty {
                    id: recipe.property,
                    tier: 10
                }
            );
            assert_eq!(r.len(), 3, "arcane tier 2 guarantees two secondaries");
            let secs: std::collections::HashSet<Uuid> = r[1..].iter().map(|p| p.id).collect();
            assert_eq!(secs.len(), 2, "secondaries never repeat: {r:?}");
            for p in &r[1..] {
                assert!(
                    weight.contains_key(&p.id),
                    "{} is not in the battleaxe pool",
                    p.id
                );
                assert_eq!(p.tier, recipe.tier, "a secondary takes the primary's tier");
                *hits.entry(p.id).or_default() += 1;
            }
        }
        for (id, w) in &weight {
            let want = if *w > 0.1 { 0.353 } else { 0.147 };
            let got = hits.get(id).copied().unwrap_or(0) as f64 / rolls.len() as f64;
            assert!(
                (got - want).abs() < 0.02,
                "{id}: in {got:.3} of 2-draws, want {want}"
            );
        }
    }

    /// #560 (HauDrauf, 2026-11-19): with the shipped tuning every armour slot draws
    /// its secondaries with equal weights, so every pair of two is equally likely;
    /// without it (the code default) the APK's 0.13 / 0.07 weights hold, and weapons
    /// keep the APK weights either way.
    #[test]
    fn armour_secondary_pairs_are_equally_likely() {
        let shipped = static_data_from_deploy().enchanting;
        let code_default = deploy_enchanting();
        let mut armour = 0;
        for t in shipped
            .secondary_tables
            .iter()
            .filter(|t| t.item_type == Some(3))
        {
            armour += 1;
            let rollable: Vec<f64> = t
                .properties
                .iter()
                .filter(|p| p.weight > 0.0)
                .map(|p| shipped.secondary_weight(t, p.weight))
                .collect();
            assert!(
                rollable.iter().all(|w| *w == 1.0),
                "slot {:?}",
                t.equipment_slot
            );
            for p in t.properties.iter().filter(|p| p.weight == 0.0) {
                assert_eq!(
                    shipped.secondary_weight(t, p.weight),
                    0.0,
                    "never-rolled stays 0"
                );
            }
            assert!(
                t.properties
                    .iter()
                    .any(|p| code_default.secondary_weight(t, p.weight) != 1.0 && p.weight > 0.0),
                "control: retail weights are not uniform"
            );
        }
        assert_eq!(armour, 4, "head, body, hands, feet");
        let weapon = shipped.table_for(&uuid(MADNESS_BATTLEAXE)).unwrap();
        for p in &weapon.properties {
            assert_eq!(
                shipped.secondary_weight(weapon, p.weight),
                p.weight,
                "weapons keep APK weights"
            );
        }

        // Statistically: on a body armour table, two-secondary rolls hit every pair of
        // the rollable pool about equally often.
        let body = shipped
            .secondary_tables
            .iter()
            .find(|t| t.item_type == Some(3) && t.equipment_slot == Some(3))
            .unwrap();
        let recipe = shipped
            .recipes
            .values()
            .find(|r| !body.properties.iter().any(|p| p.id == r.property))
            .expect("a recipe whose primary is outside the body pool")
            .clone();
        let pool = body.properties.iter().filter(|p| p.weight > 0.0).count();
        let pairs = pool * (pool - 1) / 2;
        let mut forced = shipped.clone();
        for rule in forced.tuning.secondary_count_odds.iter_mut() {
            rule.odds = vec![0.0, 0.0, 1.0];
        }
        let mut rng = seeded(560);
        let n = 20_000;
        let mut seen: HashMap<(Uuid, Uuid), u32> = HashMap::new();
        for _ in 0..n {
            let out = roll_enchant(&mut rng, &recipe, Some(body), None, None, &forced);
            assert_eq!(out.len(), 3);
            let (a, b) = (out[1].id.min(out[2].id), out[1].id.max(out[2].id));
            *seen.entry((a, b)).or_default() += 1;
        }
        assert_eq!(seen.len(), pairs, "every pair occurs");
        let want = n as f64 / pairs as f64;
        for (pair, got) in &seen {
            assert!(
                (f64::from(*got) - want).abs() < want * 0.2,
                "{pair:?}: {got} vs {want:.0}"
            );
        }
    }

    /// `Ebony Faerite Ring` / `Ebony Faerite Necklace`: the tier-10 Smithing recipes'
    /// outputs, the top jewellery tier (#581/#646).
    const EBONY_FAERITE_RING: &str = "240eb001-fe3e-4899-b0cc-dd87cb8a72b6";
    const EBONY_FAERITE_NECKLACE: &str = "54a7fc91-93e7-4908-a29a-0667d0b07179";
    /// `Enchant.Recipe` for a ring: any jewellery recipe the APK offers works.
    fn a_ring_recipe(e: &EnchantingData, template: &str) -> EnchantRecipe {
        let table = e.table_for(&uuid(template)).unwrap();
        let mut ids: Vec<&Uuid> = e
            .recipes
            .iter()
            .filter(|(_, r)| table.properties.iter().any(|p| p.id == r.property))
            .map(|(id, _)| id)
            .collect();
        if ids.is_empty() {
            ids = e.recipes.keys().collect();
        }
        ids.sort();
        e.recipes[ids[0]].clone()
    }

    /// Secondary-count histogram of `n` enchants of `template` at `arcane`.
    fn secondary_hist(
        e: &EnchantingData,
        template: &str,
        arcane: Option<u64>,
        seed: u64,
        n: u32,
    ) -> [u32; 3] {
        let recipe = a_ring_recipe(e, template);
        let table = e.table_for(&uuid(template));
        let id = uuid(template);
        let mut rng = seeded(seed);
        let mut hist = [0u32; 3];
        for _ in 0..n {
            hist[roll_enchant(&mut rng, &recipe, table, Some(&id), arcane, e).len() - 1] += 1;
        }
        hist
    }

    /// #581/#646 (HauDrauf, 2026-11-28): enchanting a top-tier ring or necklace rolls
    /// one secondary 20% and two 80% of the time, never none, plain or Arcane I;
    /// Arcane II keeps its fixed two.
    #[test]
    fn top_tier_jewellery_enchants_with_one_or_two_secondaries_80_20() {
        let shipped = static_data_from_deploy().enchanting;
        let top = &shipped.tuning.top_tier_jewellery;
        assert!(top.enabled, "the shipped file turns the rule on");
        assert_eq!(top.count_odds, [0.0, 0.2, 0.8]);
        for template in [EBONY_FAERITE_RING, EBONY_FAERITE_NECKLACE] {
            for arcane in [None, Some(1)] {
                let n = 20_000;
                let h = secondary_hist(&shipped, template, arcane, 581, n);
                assert_eq!(h[0], 0, "{template} {arcane:?}: never zero secondaries");
                let two = f64::from(h[2]) * 100.0 / f64::from(n);
                assert!(
                    (two - 80.0).abs() < 1.5,
                    "{template} {arcane:?}: {two:.1}% two"
                );
            }
            let h = secondary_hist(&shipped, template, Some(2), 581, 2_000);
            assert_eq!(h, [0, 0, 2_000], "{template}: Arcane II stays two");
        }
    }

    /// #581: every other ring and necklace rolls exactly as before, draw for draw,
    /// and turning the rule off restores the top tier's old odds (15/35/50, #560).
    #[test]
    fn top_tier_jewellery_rule_leaves_other_jewellery_and_reverts() {
        let shipped = static_data_from_deploy().enchanting;
        let mut off = shipped.clone();
        off.tuning.top_tier_jewellery.enabled = false;
        for arcane in [None, Some(1), Some(2)] {
            assert_eq!(
                secondary_hist(&shipped, GOLD_EMERALD_RING, arcane, 7, 5_000),
                secondary_hist(&off, GOLD_EMERALD_RING, arcane, 7, 5_000),
                "Gold Emerald Ring {arcane:?}"
            );
        }
        let ring = uuid(GOLD_EMERALD_RING);
        let table = shipped.table_for(&ring).unwrap();
        assert_eq!(
            shipped.item_count_odds(table, Some(&ring), None),
            [0.15, 0.35, 0.5]
        );
        let faerite = uuid(EBONY_FAERITE_RING);
        let table = off.table_for(&faerite).unwrap();
        assert_eq!(
            off.item_count_odds(table, Some(&faerite), None),
            [0.15, 0.35, 0.5]
        );
        assert_eq!(
            off.item_count_odds(table, Some(&faerite), Some(1)),
            [0.0, 0.75, 0.25]
        );
        // And the code default (no tuning file) never applies it.
        let code_default = deploy_enchanting();
        let h = secondary_hist(code_default, EBONY_FAERITE_RING, None, 3, 2_000);
        assert!(h[0] > 0, "retail rings can roll zero secondaries: {h:?}");
    }

    /// Owner decision d22 (tracker #415): the secondary-count odds are one config
    /// value, and its default is retail. Both defaults: no file (the code's own) and
    /// the shipped `enchant_tuning.json`, whose explicit numbers must equal the APK's.
    #[test]
    fn count_odds_config_defaults_to_retail() {
        let code_default = deploy_enchanting();
        assert_eq!(code_default.tuning, Default::default());
        let shipped = static_data_from_deploy().enchanting;
        assert!(
            !shipped.tuning.secondary_count_odds.is_empty(),
            "the shipped file spells the odds out"
        );
        // The code default is retail for every table.
        for (i, t) in code_default.secondary_tables.iter().enumerate() {
            assert_eq!(
                code_default.count_odds_for(t),
                t.count_odds.as_slice(),
                "table {i}"
            );
        }
        let odds = |e: &EnchantingData, template: &str| {
            e.count_odds_for(e.table_for(&uuid(template)).unwrap())
                .to_vec()
        };
        assert_eq!(
            odds(code_default, MADNESS_BATTLEAXE),
            [0.6, 0.25, 0.15],
            "retail weapons"
        );
        assert_eq!(
            odds(code_default, GOLD_EMERALD_RING),
            [0.3, 0.6, 0.1],
            "retail rings"
        );
        // The shipped file: HauDrauf's rules. Weapons and shields 25/50/25 (#415,
        // 2026-10-25; shields #493, 2026-11-11); every armour slot 25/40/35 (#493,
        // 2026-11-11); rings and necklaces 15/35/50 (#560, 2026-11-19). Every table is
        // covered, so none is retail.
        for (i, t) in shipped.secondary_tables.iter().enumerate() {
            let want: &[f64] = match t.item_type {
                Some(2) | Some(9) => &[0.25, 0.5, 0.25],
                Some(3) => &[0.25, 0.4, 0.35],
                Some(10) | Some(11) => &[0.15, 0.35, 0.5],
                other => panic!("table {i}: unexpected item type {other:?}"),
            };
            assert_eq!(
                shipped.count_odds_for(t),
                want,
                "table {i} ({:?}/{:?})",
                t.item_type,
                t.equipment_slot
            );
        }
        // Arcane I (#493, 2026-11-12): weapons and shields roll two half the time;
        // every other type keeps #485's 0.75/0.25. Arcane II stays the APK's two.
        let shield = shipped
            .secondary_tables
            .iter()
            .find(|t| t.item_type == Some(9))
            .unwrap();
        for (i, t) in shipped.secondary_tables.iter().enumerate() {
            let want: &[f64] = match t.item_type {
                Some(2) | Some(9) => &[0.0, 0.5, 0.5],
                _ => &[0.0, 0.75, 0.25],
            };
            assert_eq!(
                shipped.roll_count_odds(t, Some(1)),
                want,
                "arcane I table {i}"
            );
            assert_eq!(shipped.roll_count_odds(t, Some(2)), [0.0, 0.0, 1.0]);
        }
        // The pre-#513 fixed thresholds stay as the fallback (`tries`), still following
        // their P(2): 1 / (P2 x 2 x 0.07^2 / 0.93).
        let weapon_table = shipped.table_for(&uuid(MADNESS_BATTLEAXE)).unwrap();
        let pair = 2.0 * 0.07 * 0.07 / 0.93;
        let expected = 1.0 / (shipped.roll_count_odds(weapon_table, Some(1))[2] * pair);
        let tries = shipped.tuning.double_ravage_pity.tries["arcane1"] as f64;
        assert!(
            (tries - expected).abs() < 1.0,
            "arcane1 tries {tries} vs expected {expected:.1}"
        );
        let p2 = odds(&shipped, MADNESS_BATTLEAXE)[2];
        let expected = 1.0 / (p2 * pair);
        let normal = shipped.tuning.double_ravage_pity.tries["normal"] as f64;
        assert!(
            (normal - expected).abs() < 1.0,
            "normal tries {normal} vs expected {expected:.1}"
        );
        assert!(shipped.tuning.double_ravage_pity.enabled);
        assert_eq!(shipped.tuning.double_ravage_pity.tries["arcane2"], 49);
        // HauDrauf's rule (#513, 2026-12-10): rotating counters for every weapon class;
        // shields on fixed counters, Arcane I 58 and Arcane II 49, plain shields none.
        assert_eq!(
            shipped.tuning.double_ravage_pity.pity_at_range,
            [
                ("arcane1".to_string(), [170, 175]),
                ("arcane2".to_string(), [50, 55]),
                ("normal".to_string(), [350, 355]),
            ]
            .into()
        );
        let tries = &shipped.tuning.double_ravage_pity.tries;
        assert_eq!(
            tries
                .iter()
                .filter(|(k, _)| k.starts_with("shield:"))
                .map(|(k, v)| (k.as_str(), *v))
                .collect::<Vec<_>>(),
            [("shield:arcane1", 58), ("shield:arcane2", 49)],
            "fixed shield counters; plain shields have none"
        );
        assert!(
            !shipped
                .tuning
                .double_ravage_pity
                .pity_at_range
                .keys()
                .any(|k| k.starts_with("shield:")),
            "shield counters are fixed, not rotating"
        );
        // Arcane I shields roll two secondaries half the time, like Arcane I weapons,
        // against Arcane II's fixed two (a worse chance of the pair, as on weapons).
        assert_eq!(shipped.roll_count_odds(shield, Some(1))[2], 0.5);
        assert_eq!(shipped.roll_count_odds(shield, Some(2))[2], 1.0);
        // Every table is covered by a rule, so editing the file reaches every type.
        for (i, t) in shipped.secondary_tables.iter().enumerate() {
            assert!(
                shipped
                    .tuning
                    .secondary_count_odds
                    .iter()
                    .any(|r| r.matches(t)),
                "table {i} ({:?}/{:?}/{:?}) has no rule",
                t.item_type,
                t.weapon_type,
                t.equipment_slot
            );
        }
    }

    /// HauDrauf's rule (tracker #485): an Arcane I item keeps its guaranteed
    /// secondary and rolls a second one with a plain weapon's chance of two (0.25).
    /// Red before: the APK's tier-1 odds are exactly one, so `two` stayed 0. The code
    /// default (no file) is still the APK's exactly-one, and Arcane II stays two.
    #[test]
    fn shipped_arcane_one_can_roll_a_second_secondary() {
        let shipped = static_data_from_deploy().enchanting;
        let weapon_p2 =
            shipped.count_odds_for(shipped.table_for(&uuid(MADNESS_BATTLEAXE)).unwrap())[2];
        assert_eq!(
            shipped.tuning.arcane_tier_count_odds[&1],
            vec![0.0, 1.0 - weapon_p2, weapon_p2]
        );
        let mut rng = seeded(485);
        let n = 4_000;
        let count = |e: &EnchantingData, item: &Item, rng: &mut rand::rngs::StdRng| {
            roll_item_for_test(item, uuid(MAGICKA_DAMAGE_T10), e, rng)
                .properties
                .enchanting
                .len()
                - 1
        };
        let arcane1 = madness_battleaxe(Some(1));
        let counts: Vec<usize> = (0..n)
            .map(|_| count(&shipped, &arcane1, &mut rng))
            .collect();
        assert!(counts.iter().all(|c| *c == 1 || *c == 2), "never 0");
        let two = counts.iter().filter(|c| **c == 2).count() as f64 / n as f64;
        // #493 (2026-11-12): Arcane I weapons roll two half the time (arcaneCountOdds).
        assert!((two - 0.5).abs() < 0.03, "arcane I weapon with two: {two}");
        // Other types keep #485's 0.25, e.g. a ring.
        let ring = Item {
            item_template_id: uuid(GOLD_EMERALD_RING),
            ..madness_battleaxe(Some(1))
        };
        let ring_counts: Vec<usize> = (0..n).map(|_| count(&shipped, &ring, &mut rng)).collect();
        assert!(
            ring_counts.iter().all(|c| *c == 1 || *c == 2),
            "ring never 0"
        );
        let two = ring_counts.iter().filter(|c| **c == 2).count() as f64 / n as f64;
        assert!((two - 0.25).abs() < 0.03, "arcane I ring with two: {two}");
        // Code default: the APK's exactly one; Arcane II is always two either way.
        let code_default = deploy_enchanting();
        assert!((0..500).all(|_| count(code_default, &arcane1, &mut rng) == 1));
        let arcane2 = madness_battleaxe(Some(2));
        assert!((0..500).all(|_| count(&shipped, &arcane2, &mut rng) == 2));
    }

    /// The config is what the roll reads: weapons set to "always two" roll two, and
    /// arcane tiers keep their fixed counts.
    #[test]
    fn count_odds_config_drives_the_roll() {
        let mut e = deploy_enchanting().clone();
        e.tuning.secondary_count_odds = vec![blades_lib::static_data::CountOddsRule {
            label: "weapons".into(),
            item_type: 2,
            weapon_type: None,
            equipment_slot: None,
            odds: vec![0.0, 0.0, 1.0],
        }];
        let mut rng = seeded(22);
        for arcane in [None, Some(1)] {
            let item = madness_battleaxe(arcane);
            for _ in 0..500 {
                let rolled = roll_item_for_test(&item, uuid(MAGICKA_DAMAGE_T10), &e, &mut rng);
                let want = if arcane.is_some() { 1 } else { 2 };
                assert_eq!(rolled.properties.enchanting.len() - 1, want, "{arcane:?}");
            }
        }
        // A ring is not a weapon: its retail odds still give it 0, 1 and 2.
        let ring = Item {
            item_template_id: uuid(GOLD_EMERALD_RING),
            ..madness_battleaxe(None)
        };
        let lens: std::collections::HashSet<usize> = (0..500)
            .map(|_| {
                roll_item_for_test(&ring, uuid(MAGICKA_DAMAGE_T10), &e, &mut rng)
                    .properties
                    .enchanting
                    .len()
            })
            .collect();
        assert_eq!(lens.len(), 3, "ring counts untouched: {lens:?}");
    }

    #[test]
    fn arcane_tier_fixes_the_secondary_count() {
        for (tier, want) in [(1, 1), (2, 2)] {
            for r in roll_battleaxe(2_000, Some(tier), tier) {
                assert_eq!(r.len() - 1, want, "arcane tier {tier}: {r:?}");
            }
        }
        // An arcane tier the catalog does not know falls back to the item's table.
        let lens: std::collections::HashSet<usize> = roll_battleaxe(500, Some(7), 5)
            .iter()
            .map(|r| r.len())
            .collect();
        assert_eq!(
            lens.len(),
            3,
            "unknown arcane tier uses the table odds: {lens:?}"
        );
    }

    /// Identity check against every captured retail enchant in `item_mod_recipes.json`
    /// (83 outcomes, 19 recipes): each is an outcome this roll can produce.
    #[test]
    fn every_captured_enchant_outcome_is_producible_by_the_roll() {
        let e = deploy_enchanting();
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../deploy/static");
        let captured: HashMap<Uuid, ItemModRecipe> =
            serde_json::from_slice(&std::fs::read(dir.join("item_mod_recipes.json")).unwrap())
                .unwrap();
        let any_pool: std::collections::HashSet<Uuid> = e
            .secondary_tables
            .iter()
            .flat_map(|t| t.properties.iter().filter(|p| p.weight > 0.0).map(|p| p.id))
            .collect();
        let mut checked = 0;
        for (id, rec) in captured.iter().filter(|(_, r)| r.kind == "enchant") {
            let apk = e
                .recipes
                .get(id)
                .unwrap_or_else(|| panic!("captured recipe {id} not in the APK"));
            for o in &rec.outcomes {
                let (primary, secs) = o.enchanting.split_first().expect("non-empty");
                assert_eq!((primary.id, primary.tier), (apk.property, apk.tier), "{id}");
                assert!(secs.len() <= 2, "{id}: {} secondaries", secs.len());
                let distinct: std::collections::HashSet<Uuid> = secs.iter().map(|p| p.id).collect();
                assert_eq!(distinct.len(), secs.len(), "{id}: repeated secondary");
                for s in secs {
                    assert!(
                        any_pool.contains(&s.id),
                        "{id}: secondary {} in no pool",
                        s.id
                    );
                    assert_eq!(s.tier, apk.tier, "{id}: secondary tier");
                }
                if let Some(t) = o.arcane_tier {
                    assert!(
                        e.arcane_tier_count_odds[&t][secs.len()] > 0.0,
                        "{id}: arcane {t}"
                    );
                }
                checked += 1;
            }
        }
        assert_eq!(checked, 83);
    }

    /// Start → store → finish, through the same functions the handlers call: the roll is
    /// made once at start and stored; finish grants exactly the stored item; a second
    /// finish finds no job (404) and so cannot re-roll; and the `GET /crafts` repair pass
    /// leaves the stored enchant untouched.
    #[test]
    fn enchant_is_rolled_once_and_finish_cannot_reroll() {
        let e = deploy_enchanting();
        let item_id = Uuid::new_v4();
        let rolled = apply_item_mod(
            &madness_battleaxe(Some(2)),
            0,
            uuid(MAGICKA_DAMAGE_T10),
            None,
            e,
            no_game_items(),
            &mut seeded(11),
        );
        let results =
            serde_json::json!({ "items": [RewardItem { id: item_id, item: rolled.clone() }] });
        let job = CraftJob {
            id: Uuid::new_v4(),
            recipe_id: uuid(MAGICKA_DAMAGE_T10),
            building_id: Uuid::nil(),
            crafting_type_id: item_mod_crafting_type(0),
            completed_at_ms: 0,
            results,
            batch_size: None,
        };
        let sd = static_data_from_deploy();
        let (_, repaired) = repaired_craft_fields(&job, &sd, repair_data_from_deploy());
        assert_eq!(
            *repaired, job.results,
            "GET /crafts must not touch a stored enchant"
        );

        let mut jobs = vec![job.clone()];
        let taken = take_craft_job(&mut jobs, job.id).expect("first finish");
        let reward = reward_from_results(&taken.results);
        assert_eq!(reward.items.len(), 1);
        assert_eq!(
            reward.items[0].id, item_id,
            "the original item id comes back"
        );
        assert_eq!(
            reward.items[0].item.properties.enchanting,
            rolled.properties.enchanting
        );
        assert_eq!(reward.items[0].item.arcane_tier, Some(2));
        let again = take_craft_job(&mut jobs, job.id);
        assert!(
            again.is_err(),
            "a second finish must 404, not re-grant or re-roll"
        );
    }

    #[test]
    fn finish_preserves_stored_item_id() {
        // temper/enchant store the ORIGINAL backpack item id in results; finish must
        // return it unchanged (re-minting it desynced the client → temper hang).
        let item_id = "fad31819-b941-4446-a229-e22b3647b142";
        let results = serde_json::json!({"items":[{
            "id": item_id, "itemTemplateId": "616b64ef-4184-4efb-af55-1a3f122431dc",
            "temperingLevel": 10, "durability": 675.0
        }]});
        let r = reward_from_results(&results);
        assert_eq!(r.items.len(), 1);
        assert_eq!(
            r.items[0].id.to_string(),
            item_id,
            "finish must preserve the item id"
        );
        assert_eq!(r.items[0].item.tempering_level, 10);
    }

    /// Report #229's data loss, at the unit level: collecting an item whose id the
    /// player already holds used to REPLACE the held item (the backpack is keyed by id).
    #[test]
    fn a_collected_item_never_takes_an_id_that_is_already_held() {
        use blades_lib::user_data::{
            Backpack, CompleteInventory, Loadout, SingleEquippedItem, Treasury,
        };
        let held_in_backpack = Uuid::new_v4();
        let held_equipped = Uuid::new_v4();
        let free = Uuid::new_v4();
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
            .insert(held_in_backpack, item_with(0, vec![]));
        let slot = uuid("48021ab1-a1a6-487b-80a4-ca472a4d0c77");
        inv.loadout.equipped_items.0.insert(
            slot,
            SingleEquippedItem {
                id: held_equipped,
                slot,
                item: item_with(0, vec![]),
            },
        );
        let mut reward = RewardGrant::default();
        for id in [held_in_backpack, held_equipped, free] {
            reward.items.push(RewardItem {
                id,
                item: item_with(0, vec![]),
            });
        }

        remint_colliding_reward_ids(&mut reward, &inv);

        let ids: Vec<Uuid> = reward.items.iter().map(|r| r.id).collect();
        assert_ne!(ids[0], held_in_backpack, "backpack collision re-minted");
        assert_ne!(ids[1], held_equipped, "equipped collision re-minted");
        assert_eq!(ids[2], free, "CONTROL: a free id is kept as minted");
        assert!(!ids[..2].contains(&free));
    }

    #[test]
    fn plain_craft_remint_makes_ids_unique() {
        // plain-craft recipe ids are shared placeholders → must be unique per craft.
        let results = serde_json::json!({"items":[{
            "id": "00000000-0000-0000-0000-000000000001",
            "itemTemplateId": "616b64ef-4184-4efb-af55-1a3f122431dc"
        }]});
        let a = remint_result_item_ids(results.clone());
        let b = remint_result_item_ids(results);
        let ida = a["items"][0]["id"].as_str().unwrap();
        let idb = b["items"][0]["id"].as_str().unwrap();
        assert_ne!(ida, idb, "each craft gets a unique id");
        assert_ne!(
            ida, "00000000-0000-0000-0000-000000000001",
            "placeholder replaced"
        );
    }

    #[test]
    fn stackable_plain_craft_batch_is_minted_and_advertised() {
        let template = Uuid::from_u128(0xA1C0);
        let results = apply_batch_size_to_results(
            serde_json::json!({ "stackableItems": { template.to_string(): 1 } }),
            5,
        );
        assert_eq!(results["stackableItems"][template.to_string()], 5);

        let job = CraftJob {
            id: Uuid::new_v4(),
            recipe_id: Uuid::new_v4(),
            building_id: Uuid::new_v4(),
            crafting_type_id: Uuid::parse_str(ALCHEMY_CRAFTING_TYPE_ID).unwrap(),
            completed_at_ms: 12_345,
            results,
            batch_size: None,
        };
        let wire = CraftJobWire::from_job(
            &job,
            Uuid::new_v4(),
            Uuid::new_v4(),
            &blades_lib::static_data::StaticData::default(),
            repair_data_from_deploy(),
        );
        assert_eq!(
            wire.batch_size, 5,
            "wire reflects the stored multi-craft batch"
        );
    }

    /// Tracker #645 (HauDrauf): EVERY APK Alchemy recipe (all potions and poisons) yields
    /// 20 for a full brew of 5, and the brew time is still retail's `seconds x 5`, the
    /// same as before the rule. Red before: the count was the batch, 5.
    #[test]
    fn every_potion_and_poison_recipe_brews_twenty_in_the_same_time() {
        use blades_lib::features::recipe_durations;
        let alchemy = Uuid::parse_str(ALCHEMY_CRAFTING_TYPE_ID).unwrap();
        let raw: Value =
            serde_json::from_str(include_str!("../../blades_lib/src/recipe_outputs.json")).unwrap();
        let mut n = 0;
        for (id, out) in raw["recipes"].as_object().unwrap() {
            if out["craftingType"] != "Alchemy" {
                continue;
            }
            n += 1;
            let recipe = uuid(id);
            let template = out["outputItemTemplateId"].as_str().unwrap();
            let minted = apply_batch_size_to_results(
                serde_json::json!({ "stackableItems": { template: 1 } }),
                5,
            );
            let (results, advertised) = apply_potion_yield_645(minted, alchemy, 5);
            assert_eq!(results["stackableItems"][template], 20, "{id}");
            assert_eq!(
                advertised,
                Some(5),
                "{id}: the client is told its batch of 5"
            );
            // The timer is the batch's, never the yield's.
            let secs = recipe_durations::duration_ms(&recipe, 0, 1).unwrap() / 1000;
            assert_eq!(
                craft_duration_ms(recipe, 0, 5, 0),
                secs * 5 * 1000,
                "{id}: brew time unchanged"
            );
        }
        assert_eq!(n, 140, "the APK ships 140 Alchemy recipes");
        assert_eq!(POTION_BREW_YIELD_645, 20);
        assert_eq!(potion_brew_yield(5), 20);
        assert_eq!(potion_brew_yield(1), 4, "pro rata for a smaller batch");
        assert_eq!(potion_brew_yield(4), 16);
    }

    /// A captured `recipes.json` brew carries its batch of 5 in `results` already:
    /// the yield SETS the count (20), it does not multiply it again (100).
    #[test]
    fn a_captured_brew_yields_twenty_not_a_multiple() {
        let alchemy = Uuid::parse_str(ALCHEMY_CRAFTING_TYPE_ID).unwrap();
        let t = "8da5101c-2e7c-446b-b3bd-d1b9aa5c44f6";
        let batched =
            apply_batch_size_to_results(serde_json::json!({ "stackableItems": { t: 5 } }), 5);
        let (results, _) = apply_potion_yield_645(batched, alchemy, 5);
        assert_eq!(results["stackableItems"][t], 20);
    }

    /// Negative control: forge, decoration and enchant results are never touched.
    #[test]
    fn the_potion_yield_leaves_other_crafts_alone() {
        let t = "8da5101c-2e7c-446b-b3bd-d1b9aa5c44f6";
        let stack = serde_json::json!({ "stackableItems": { t: 5 } });
        for ty in [
            smithing_crafting_type(&blades_lib::static_data::StaticData::default()),
            item_mod_crafting_type(0),
            item_mod_crafting_type(3),
            Uuid::from_u128(0xDEC0),
        ] {
            let (results, advertised) = apply_potion_yield_645(stack.clone(), ty, 5);
            assert_eq!(results, stack, "{ty}");
            assert_eq!(advertised, None, "{ty}");
        }
    }

    /// The wire keeps the batch the client started (5) while `results` grants 20, so
    /// the client's job record is the one it asked for; old rows still derive it.
    #[test]
    fn a_brew_of_twenty_is_advertised_as_the_batch_of_five() {
        let alchemy = Uuid::parse_str(ALCHEMY_CRAFTING_TYPE_ID).unwrap();
        let template = Uuid::from_u128(0xA1C0);
        let (results, advertised) = apply_potion_yield_645(
            serde_json::json!({ "stackableItems": { template.to_string(): 5 } }),
            alchemy,
            5,
        );
        let mut job = CraftJob {
            id: Uuid::new_v4(),
            recipe_id: Uuid::new_v4(),
            building_id: Uuid::new_v4(),
            crafting_type_id: alchemy,
            completed_at_ms: 12_345,
            results,
            batch_size: advertised,
        };
        let wire = |job: &CraftJob| {
            CraftJobWire::from_job(
                job,
                Uuid::new_v4(),
                Uuid::new_v4(),
                &blades_lib::static_data::StaticData::default(),
                repair_data_from_deploy(),
            )
            .batch_size
        };
        assert_eq!(wire(&job), 5);
        assert_eq!(
            reward_from_results(&job.results).stackable_items[&template],
            20,
            "the reward is the yield"
        );
        job.batch_size = None;
        assert_eq!(
            wire(&job),
            20,
            "a row without the field derives it from results"
        );
    }

    #[test]
    fn batch_size_does_not_clone_instanced_craft_results() {
        let results = apply_batch_size_to_results(
            serde_json::json!({"items":[{
                "id": "00000000-0000-0000-0000-000000000001",
                "itemTemplateId": "616b64ef-4184-4efb-af55-1a3f122431dc"
            }]}),
            5,
        );
        assert_eq!(results["items"].as_array().unwrap().len(), 1);
        assert_eq!(
            batch_size_from_results(&results),
            1,
            "negative control: one weapon craft is still one job result"
        );
    }

    #[test]
    fn crafted_jewelry_results_get_a_grade() {
        let item_id = Uuid::new_v4();
        let results = serde_json::json!({"items":[{
            "id": item_id,
            "itemTemplateId": GOLD_EMERALD_RING,
            "temperingLevel": 0,
            "durability": 150.0
        }]});
        let graded = grade_bare_jewelry_results(results, deploy_items(), &mut seeded(391));
        let reward: RewardItem =
            serde_json::from_value(graded["items"][0].clone()).expect("reward item");

        assert_eq!(reward.id, item_id);
        assert_eq!(reward.item.item_template_id, uuid(GOLD_EMERALD_RING));
        let grade = reward.item.grade.expect("crafted jewelry is graded");
        assert!(
            !reward.item.properties.grading.is_empty(),
            "grade must be backed by GRADING properties"
        );
        assert_eq!(
            grade,
            reward
                .item
                .properties
                .grading
                .iter()
                .map(|p| p.tier)
                .sum::<u64>()
        );
    }

    /// #560 (HauDrauf, corrected 2026-11-19): a crafted ring is grade 2 / 3 / 4 / 5 / 6
    /// 5 / 15 / 20 / 25 / 35% of the time and never 1. Before #560, crafting used the
    /// #393 split every source shares (8 / 17 / 75% by property count), which made
    /// grade 1 8% and grades 5-6 31%.
    #[test]
    fn crafted_jewelry_follows_haudraufs_grade_split() {
        use blades_lib::features::jewelry_grades::CRAFTED_JEWELRY_GRADE_PERCENT;
        let mut rng = seeded(560);
        let n = 4000u64;
        let mut by_grade = [0u64; 7];
        for _ in 0..n {
            let results = serde_json::json!({"items":[{
                "id": Uuid::new_v4(),
                "itemTemplateId": GOLD_EMERALD_RING,
                "temperingLevel": 0,
                "durability": 150.0
            }]});
            let graded = grade_bare_jewelry_results(results, deploy_items(), &mut rng);
            let item = serde_json::from_value::<RewardItem>(graded["items"][0].clone())
                .expect("reward item")
                .item;
            let g = &item.properties.grading;
            let grade = item.grade.expect("crafted jewelry is graded");
            assert_eq!(
                grade,
                g.iter().map(|p| p.tier).sum::<u64>(),
                "grade = sum of tiers"
            );
            by_grade[grade as usize] += 1;
        }
        eprintln!("#560 crafted grades: {by_grade:?} of {n}");
        assert_eq!(by_grade[1], 0, "grade 1 is never crafted");
        for (grade, pct) in CRAFTED_JEWELRY_GRADE_PERCENT {
            let got = by_grade[grade as usize] as f64 * 100.0 / n as f64;
            assert!(
                (got - f64::from(pct)).abs() <= 2.5,
                "grade {grade} {got:.1}% (want {pct}%)"
            );
        }
    }

    /// #560 reviewer: Ebony Diamond Necklace (Smithing recipe 94c7abd4) was captured
    /// at grade 5 with its GRADING, and that captured grade used to survive every
    /// craft. Through the real remint path it now follows the crafted split
    /// (grades 2-6, never 1).
    #[test]
    fn a_captured_grade_5_necklace_recipe_is_regraded() {
        let sd = static_data_from_deploy();
        let recipe = &sd.recipes[&uuid("94c7abd4-d6a6-4b04-9b79-a38c95e53753")];
        assert_eq!(
            recipe.results["items"][0]["grade"], 5,
            "the captured shell is grade 5"
        );
        let mut rng = seeded(5605);
        let mut by_grade = [0u32; 7];
        for _ in 0..400 {
            let results = remint_result_item_ids(apply_tempering_to_results(&recipe.results, 0));
            let graded = grade_bare_jewelry_results(results, deploy_items(), &mut rng);
            let item = serde_json::from_value::<RewardItem>(graded["items"][0].clone())
                .expect("reward item")
                .item;
            let grade = item.grade.expect("graded");
            assert!((2..=6).contains(&grade), "crafted grade {grade}");
            assert_eq!(
                grade,
                item.properties.grading.iter().map(|p| p.tier).sum::<u64>()
            );
            by_grade[grade as usize] += 1;
        }
        assert!(by_grade[2..=6].iter().all(|n| *n > 0), "{by_grade:?}");
    }

    #[test]
    fn crafted_non_jewelry_results_stay_ungraded() {
        let results = serde_json::json!({"items":[{
            "id": Uuid::new_v4(),
            "itemTemplateId": DRAGONSCALE_ARMOR,
            "temperingLevel": 0,
            "durability": 150.0
        }]});
        let graded = grade_bare_jewelry_results(results, deploy_items(), &mut seeded(391));
        let reward: RewardItem =
            serde_json::from_value(graded["items"][0].clone()).expect("reward item");

        assert_eq!(reward.item.item_template_id, uuid(DRAGONSCALE_ARMOR));
        assert_eq!(
            reward.item.grade, None,
            "negative control: armor is not jewelry"
        );
        assert!(reward.item.properties.grading.is_empty());
    }

    #[test]
    fn apk_output_smith_recipe_uses_craftable_duration_when_known() {
        use blades_lib::static_data::{SmithCraftable, SmithCraftables, StaticData};

        let out =
            blades_lib::features::recipe_outputs::output_for(&uuid(DRAGONSCALE_HELMET_RECIPE))
                .expect("APK output recipe");
        let duration_ms = 17_999_872;
        let mut sd = StaticData::default();
        sd.smith_craftables = SmithCraftables {
            smithing_crafting_type_id: Some(uuid(SMITHING_CRAFTING_TYPE_ID)),
            forge_building_type_id: None,
            by_recipe: Default::default(),
            by_template: {
                let mut m = std::collections::HashMap::new();
                m.insert(
                    uuid(DRAGONSCALE_HELMET),
                    SmithCraftable {
                        item_template_id: uuid(DRAGONSCALE_HELMET),
                        grade_index: 8,
                        recipe_id: None,
                        duration_ms,
                        name: Some("Dragonscale Helmet".into()),
                    },
                );
                m
            },
        };

        assert_eq!(out.output_item_template_id, uuid(DRAGONSCALE_HELMET));
        assert_eq!(recipe_output_duration_ms(out, &sd), duration_ms);
    }

    #[test]
    fn apk_output_without_craftable_duration_stays_instant() {
        let out = blades_lib::features::recipe_outputs::output_for(&uuid(DRAGONSCALE_ARMOR_RECIPE))
            .expect("APK output recipe");
        assert_eq!(
            recipe_output_duration_ms(out, &blades_lib::static_data::StaticData::default()),
            0,
            "negative control: do not invent durations absent from local data"
        );
    }

    /// #423: the job's duration is the APK recipe's, over any local fallback — the
    /// authored 5 hours (Steel Gauntlets) and the instant 0 (Dragonscale Armor, which
    /// has no craftable entry) alike; a recipe the APK does not ship keeps the fallback.
    #[test]
    fn craft_duration_prefers_the_apk_recipe_and_keeps_the_fallback_otherwise() {
        let steel_gauntlets = uuid("f069258d-b765-4c68-9218-0522f131e69f");
        assert_eq!(
            craft_duration_ms(steel_gauntlets, 0, 1, 17_999_872),
            600_000
        );
        assert_eq!(
            craft_duration_ms(uuid(DRAGONSCALE_ARMOR_RECIPE), 0, 1, 0),
            27_000_000
        );
        assert_eq!(craft_duration_ms(Uuid::new_v4(), 0, 1, 12_345), 12_345);
    }

    /// An unknown plain-craft recipe (e.g. an un-captured alchemy brew) must NOT get
    /// crafting_type_id == recipe_id (the temper-hang / Alchemist-freeze bug). With no
    /// known recipes at all, the derived type still falls back to the real alchemy type
    /// — never the recipe id.
    #[test]
    fn unknown_recipe_derives_a_valid_craft_type_not_recipe_id() {
        use blades_lib::static_data::StaticData;
        let recipe_id = Uuid::from_u128(0xDEAD_BEEF);

        // No recipes loaded → alchemy fallback, and it must not equal the recipe id.
        let empty = StaticData::default();
        let ctid = derive_plain_craft_type(Uuid::from_u128(1), &empty);
        assert_ne!(ctid, recipe_id, "must never echo the recipe id");
        assert_eq!(
            ctid.to_string(),
            ALCHEMY_CRAFTING_TYPE_ID,
            "empty recipe set → alchemy fallback"
        );
    }

    /// Temper/enchant (itemId present) reports the universal craftingTypeId, NEVER the recipe
    /// id — an unknown mod-recipe (all real on-device tempers are outside our captured 23) must
    /// still map to a CraftingStation or the temper UI spins forever (fix e5659c9).
    #[test]
    fn item_mod_crafting_type_is_universal_never_recipe_id() {
        assert_eq!(
            item_mod_crafting_type(3).to_string(),
            "06c8087b-ede4-4ce7-8103-6c2067d18498",
            "temper (level>0) → universal temper type"
        );
        assert_eq!(
            item_mod_crafting_type(0).to_string(),
            "aaef180b-8ee7-474a-a7eb-0156aa5529ba",
            "enchant (level==0) → universal enchant type"
        );
    }

    /// When the alchemy crafting type is present in the loaded recipes, the derived type
    /// is exactly that (a client-mappable CraftingStation), regardless of building id.
    #[test]
    fn derive_prefers_alchemy_type_when_present() {
        use blades_lib::static_data::{Recipe, StaticData};
        let alchemy = Uuid::parse_str(ALCHEMY_CRAFTING_TYPE_ID).unwrap();
        let mut sd = StaticData::default();
        sd.recipes.insert(
            Uuid::from_u128(1),
            Recipe {
                crafting_type_id: alchemy,
                results: serde_json::json!({}),
                duration_ms: 0,
            },
        );
        // A different (forge) recipe also present — alchemy must still win.
        sd.recipes.insert(
            Uuid::from_u128(2),
            Recipe {
                crafting_type_id: Uuid::from_u128(0xF0),
                results: serde_json::json!({}),
                duration_ms: 0,
            },
        );
        assert_eq!(derive_plain_craft_type(Uuid::from_u128(9), &sd), alchemy);
    }

    /// A smith craftable mints the REAL itemTemplateId at its grade (a proper instanced
    /// backpack item, `finish`-able) and reports the Smithing craftingTypeId — never the
    /// recipe id (echoing recipe_id hangs the client, fix e5659c9).
    #[test]
    fn smith_craftable_mints_real_item_and_smithing_type_not_recipe_id() {
        use blades_lib::static_data::{SmithCraftable, SmithCraftables, StaticData};

        let template = Uuid::from_u128(0x5A17_C0DE);
        let request_recipe_id = template; // client sends its own (== template) id
        let craftable = SmithCraftable {
            item_template_id: template,
            grade_index: 3,
            recipe_id: None,
            duration_ms: 12_345,
            name: Some("Ebony Longsword".into()),
        };
        let mut sd = StaticData::default();
        let smithing_type = Uuid::parse_str(SMITHING_CRAFTING_TYPE_ID).unwrap();
        sd.smith_craftables = SmithCraftables {
            smithing_crafting_type_id: Some(smithing_type),
            forge_building_type_id: Some(Uuid::from_u128(0xF0_47E)),
            by_recipe: Default::default(),
            by_template: {
                let mut m = std::collections::HashMap::new();
                m.insert(template, craftable.clone());
                m
            },
        };

        // The unknown-recipe smith path resolves + mints.
        let resolved = sd
            .smith_craftables
            .resolve(&request_recipe_id)
            .expect("resolves by template");
        let results = mint_smith_craftable(resolved, 10);
        let ctid = smithing_crafting_type(&sd);

        // Crafting type is Smithing, NOT the recipe id.
        assert_eq!(ctid, smithing_type, "reports the Smithing crafting type");
        assert_ne!(ctid, request_recipe_id, "must never echo the recipe id");

        // The minted item is the real template, is finish-able, and carries the tempering.
        let reward = reward_from_results(&results);
        assert_eq!(reward.items.len(), 1, "one instanced item minted");
        assert_eq!(
            reward.items[0].item.item_template_id, template,
            "real itemTemplateId"
        );
        assert_eq!(
            reward.items[0].item.tempering_level, 10,
            "requested tempering applied"
        );
        assert!(
            reward.items[0].item.durability > 0.0,
            "minted with durability"
        );
    }

    /// Resolution prefers the captured recipe id over the template id, and the two smith
    /// crafting-type consts agree (loaded value used when present, hardcoded fallback else).
    #[test]
    fn smith_resolve_by_recipe_id_and_type_fallback() {
        use blades_lib::static_data::{SmithCraftable, SmithCraftables, StaticData};
        let template = Uuid::from_u128(0xAA);
        let recipe = Uuid::from_u128(0xBB);
        let craftable = SmithCraftable {
            item_template_id: template,
            grade_index: 0,
            recipe_id: Some(recipe),
            duration_ms: 5,
            name: None,
        };
        let mut sd = StaticData::default();
        sd.smith_craftables = SmithCraftables {
            smithing_crafting_type_id: None, // force fallback
            forge_building_type_id: None,
            by_recipe: {
                let mut m = std::collections::HashMap::new();
                m.insert(recipe, craftable.clone());
                m
            },
            by_template: {
                let mut m = std::collections::HashMap::new();
                m.insert(template, craftable.clone());
                m
            },
        };
        assert!(
            sd.smith_craftables.resolve(&recipe).is_some(),
            "resolves by captured recipe id"
        );
        // No loaded type → the known Smithing station UUID fallback (a real CraftingStation).
        assert_eq!(
            smithing_crafting_type(&sd).to_string(),
            SMITHING_CRAFTING_TYPE_ID
        );
    }

    /// An unknown recipe grants NOTHING, and that is deliberate.
    ///
    /// This test used to assert the opposite — that the result was "well-formed
    /// and NON-empty (a single stackable), so the client's craft-completion flow
    /// can finish instead of freezing on `{}`". The single stackable it asserted
    /// was keyed by the RECIPE id, which is not an item template. Five characters
    /// on production were carrying one; two of them had open tickets saying the
    /// game would not start, and a third reported "the issue was a stackableitem".
    ///
    /// On the trade: the freeze that comment warns about is real but is a
    /// DIFFERENT bug — it is `crafting_type_id == recipe_id`, which the client
    /// cannot map to a CraftingStation (fix e5659c9). I could find no evidence
    /// that empty `results` freeze anything, and the read path at
    /// `results_are_empty` already treats empty as an ordinary, repairable state
    /// rather than an error. So the claim is unverified in both directions, and
    /// the choice is made on consequence: a frozen craft screen is recovered by
    /// restarting the app, an unloadable save is not.
    ///
    /// If a player ever reports the craft screen hanging on an uncaptured
    /// recipe, this is the place to look — but the answer will be to mint a REAL
    /// template, never the recipe id again.
    #[test]
    fn an_unknown_recipe_grants_nothing_rather_than_a_broken_item() {
        let reward = reward_from_results(&serde_json::json!({}));
        assert!(reward.stackable_items.is_empty());
        assert!(reward.items.is_empty());
        assert!(reward.currencies.is_empty());

        // And the shape that caused the outage must not be constructible from a
        // recipe id by this module any more.
        let recipe_id = Uuid::from_u128(0xC0FFEE);
        let bad = reward_from_results(
            &serde_json::json!({ "stackableItems": { recipe_id.to_string(): 1 } }),
        );
        assert_eq!(
            bad.stackable_items.get(&recipe_id),
            Some(&1),
            "reward_from_results still parses that shape -- it is old stored jobs \
             that must keep working, but nothing may CREATE it"
        );
    }

    // ── Report #34: stored craft jobs must be REPAIRED on the way out ─────────
    //
    // The create path (tests above) has been hardened three times; the READ path
    // never was. `GET /crafts` echoes `server_state.craft_jobs` verbatim, so a job
    // written by an older build — `craftingTypeId == recipeId`, `results: {}` — is
    // re-served forever. `GetCraftingStation(<item uuid>)` returns null, the
    // town-build coroutine never completes, and the player loads forever with no
    // way out from the client side. These tests pin the invariant at the
    // serialization seam, the one place that covers BOTH freshly-created jobs and
    // already-poisoned stored ones.

    /// The exact rows on the affected character (`f0405dbc-…-e2434ae5b607`, report
    /// #34): `craftingTypeId` is an *item* uuid, not a CraftingType, and `results`
    /// is empty even though `completedAt` is in the past.
    fn poisoned_alchemy_job() -> CraftJob {
        CraftJob {
            id: Uuid::parse_str("de08437c-dbd6-425f-b013-160cdf94b55d").unwrap(),
            recipe_id: Uuid::parse_str("b5a2dbe9-d115-4bf2-99d9-558be1de3ef7").unwrap(),
            building_id: Uuid::parse_str("b782d584-01b7-4c2f-a019-81f56cf44993").unwrap(),
            crafting_type_id: Uuid::parse_str("b5a2dbe9-d115-4bf2-99d9-558be1de3ef7").unwrap(),
            completed_at_ms: 1_783_175_604_008,
            results: serde_json::json!({}),
            batch_size: None,
        }
    }

    fn poisoned_smith_job() -> CraftJob {
        CraftJob {
            id: Uuid::parse_str("5e455253-dfa5-48f4-9c5a-4b699a40177f").unwrap(),
            recipe_id: Uuid::parse_str("fd13cfa0-0148-41c0-be70-b3d08852f673").unwrap(),
            building_id: Uuid::parse_str("cd83f12e-3a0d-4795-82ff-35c107ae07b3").unwrap(),
            crafting_type_id: Uuid::parse_str("fd13cfa0-0148-41c0-be70-b3d08852f673").unwrap(),
            completed_at_ms: 1_783_197_110_167,
            results: serde_json::json!({}),
            batch_size: None,
        }
    }

    /// The third row on the same character — written AFTER the create-path fix. It is
    /// already well-formed and must survive the repair untouched.
    fn healthy_alchemy_job() -> CraftJob {
        CraftJob {
            id: Uuid::parse_str("4f732c4d-5601-4fbd-ba0e-a23c60bf43b5").unwrap(),
            recipe_id: Uuid::parse_str("b5a2dbe9-d115-4bf2-99d9-558be1de3ef7").unwrap(),
            building_id: Uuid::parse_str("b782d584-01b7-4c2f-a019-81f56cf44993").unwrap(),
            crafting_type_id: Uuid::parse_str(ALCHEMY_CRAFTING_TYPE_ID).unwrap(),
            completed_at_ms: 1_783_204_348_637,
            results: serde_json::json!({
                "stackableItems": { "b5a2dbe9-d115-4bf2-99d9-558be1de3ef7": 1 }
            }),
            batch_size: None,
        }
    }

    /// A temper job as the (already fixed) create path writes it: universal temper
    /// CraftingType + the mutated item. Extends the temper regression coverage to the
    /// read path — the temper fix passing while alchemy/smith stayed broken is exactly
    /// what let report #34 through.
    fn healthy_temper_job() -> CraftJob {
        CraftJob {
            id: Uuid::from_u128(0x7E_9E_00),
            recipe_id: Uuid::from_u128(0xDEAD_BEEF),
            building_id: Uuid::from_u128(0xB1),
            crafting_type_id: item_mod_crafting_type(10),
            completed_at_ms: 1_783_204_348_637,
            results: serde_json::json!({"items":[{
                "id": "fad31819-b941-4446-a229-e22b3647b142",
                "itemTemplateId": "616b64ef-4184-4efb-af55-1a3f122431dc",
                "temperingLevel": 10, "durability": 675.0
            }]}),
            batch_size: None,
        }
    }

    /// StaticData shaped like the deployed set: alchemy present in `recipes`, a
    /// smithing crafting type loaded. NEITHER report-#34 recipe id is in it (verified
    /// against the committed `recipes.json` / `smith_craftables.json`), so the repair
    /// must work from what it *does* have and never echo the recipe id.
    fn static_data_like_prod() -> blades_lib::static_data::StaticData {
        use blades_lib::static_data::{Recipe, SmithCraftables, StaticData};
        let mut sd = StaticData::default();
        sd.recipes.insert(
            Uuid::from_u128(0xA1),
            Recipe {
                crafting_type_id: Uuid::parse_str(ALCHEMY_CRAFTING_TYPE_ID).unwrap(),
                results: serde_json::json!({}),
                duration_ms: 0,
            },
        );
        sd.smith_craftables = SmithCraftables {
            smithing_crafting_type_id: Some(Uuid::parse_str(SMITHING_CRAFTING_TYPE_ID).unwrap()),
            forge_building_type_id: None,
            by_recipe: Default::default(),
            by_template: Default::default(),
        };
        sd
    }

    /// The committed APK durability ladder, as the server loads it. Real values matter
    /// here: a rebuilt forge item carries its template's own level-0 maximum, so a test
    /// running against an empty table would silently assert the fallback constant.
    fn repair_data_from_deploy() -> &'static RepairData {
        static CELL: std::sync::OnceLock<RepairData> = std::sync::OnceLock::new();
        CELL.get_or_init(|| {
            let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../deploy/static");
            let read = |name: &str| -> Value {
                std::fs::File::open(dir.join(name))
                    .ok()
                    .and_then(|f| serde_json::from_reader(std::io::BufReader::new(f)).ok())
                    .unwrap_or(Value::Null)
            };
            RepairData::from_json(&read("item_durability.json"), &read("repair_costs.json"))
        })
    }

    fn wire_of(job: &CraftJob, sd: &blades_lib::static_data::StaticData) -> Value {
        serde_json::to_value(CraftJobWire::from_job(
            job,
            Uuid::from_u128(0x11D),
            Uuid::from_u128(0xC1D),
            sd,
            repair_data_from_deploy(),
        ))
        .unwrap()
    }

    /// The forge recipes sitting in production `craftJobs` labelled Alchemy, with the
    /// stackable approximation as their results (owner character
    /// `5d1a3b4c-…-98e7e367beb7` holds twelve such rows across five of them; character
    /// `30581f3e-…` holds the sixth).
    const LIVE_FORGE_RECIPES_STORED_AS_ALCHEMY: [(&str, &str); 6] = [
        ("Iron Hand Axe", "b949b05f-2e46-4a0c-80e4-171c4aecb9e5"),
        ("Iron Light Hammer", "38671302-f4f1-4357-aef9-5f57972c423d"),
        ("Iron Dagger", "a57591a0-9354-411b-862a-5449dfbd335b"),
        ("Iron Greatsword", "5fe0e868-957e-47c2-a094-9c1daad097d5"),
        ("Iron Warhammer", "7ad4e3a0-49b0-4c2f-9a94-6158acbb51d9"),
        (
            "Dragonbone Longsword",
            "668a077b-2a2e-477b-894d-cb0878fa7dd3",
        ),
    ];

    /// The owner's forge row, verbatim: Alchemy in the `craftingTypeId` slot, the
    /// unknown-recipe stackable approximation in `results`, and the FORGE building
    /// (`105c24bf-…`, building type `26fdb92f-…`) it was actually crafted at.
    fn live_forge_row(recipe_id: Uuid, recipe_str: &str) -> CraftJob {
        CraftJob {
            id: Uuid::from_u128(0xF0),
            recipe_id,
            building_id: Uuid::parse_str("105c24bf-9e16-4cbb-bddd-514ad0b23e0e").unwrap(),
            crafting_type_id: Uuid::parse_str(ALCHEMY_CRAFTING_TYPE_ID).unwrap(),
            completed_at_ms: 1_785_999_240_168,
            results: serde_json::json!({"stackableItems": { recipe_str: 1 }}),
            batch_size: None,
        }
    }

    /// Every distinct `(recipeId, craftingTypeId, results)` shape in production
    /// `craftJobs`, read off arena PG on 2026-08-20 (19 rows, 8 distinct shapes,
    /// 6 characters). This is the set the table has to survive contact with.
    fn live_craft_rows() -> Vec<(&'static str, CraftJob)> {
        let alchemy = Uuid::parse_str(ALCHEMY_CRAFTING_TYPE_ID).unwrap();
        let mut rows: Vec<(&'static str, CraftJob)> = LIVE_FORGE_RECIPES_STORED_AS_ALCHEMY
            .iter()
            .map(|(name, id)| (*name, live_forge_row(Uuid::parse_str(id).unwrap(), id)))
            .collect();

        // N'wah: an alchemy recipe stored as Alchemy — the table agrees, nothing to do.
        let potion = "7a8600f2-24af-4a8e-8615-bc4d036825f3";
        rows.push((
            "Solution of Resist Fire (Alchemy, agrees)",
            CraftJob {
                id: Uuid::from_u128(0xF3),
                recipe_id: Uuid::parse_str(potion).unwrap(),
                building_id: Uuid::parse_str("faab4865-1657-484e-89e6-295fd0d0260f").unwrap(),
                crafting_type_id: alchemy,
                completed_at_ms: 1_785_038_215_000,
                results: serde_json::json!({"stackableItems": { potion: 1 }}),
                batch_size: None,
            },
        ));
        // RonnieRaider (report #34) — the two unmappable rows and the healthy third.
        rows.push(("report #34 alchemy row", poisoned_alchemy_job()));
        rows.push(("report #34 forge row", poisoned_smith_job()));
        rows.push(("report #34 healthy row", healthy_alchemy_job()));
        // The Trickster: a stored Enchanting with the mutated item — must be untouched.
        rows.push((
            "stored enchant with instanced results",
            CraftJob {
                id: Uuid::from_u128(0xF4),
                recipe_id: Uuid::parse_str("a4dfdf4f-cf18-4be5-b706-91aadb0c1bea").unwrap(),
                building_id: Uuid::parse_str("26f35cbd-080c-4360-95d4-958797076ddc").unwrap(),
                crafting_type_id: item_mod_crafting_type(0),
                completed_at_ms: 1_782_775_391_000,
                results: serde_json::json!({"items":[{
                    "id": "066a599a-d6dd-40cf-b336-e4ea87e6e4ab",
                    "itemTemplateId": "dc2c3bd9-fb5a-4203-ad29-30c9d1724b75",
                    "temperingLevel": 0, "durability": 100.0
                }]}),
                batch_size: None,
            },
        ));
        // WolfWalker: an UNMAPPABLE temper row that DOES carry its mutated item, so the
        // table's answer (Tempering) is both right and shapeable.
        rows.push((
            "unmappable temper with instanced results",
            CraftJob {
                id: Uuid::from_u128(0xF5),
                recipe_id: Uuid::parse_str("308f8752-518e-4e50-a5ce-12b20a4f871f").unwrap(),
                building_id: Uuid::parse_str("0e73f481-9efa-4dc8-a66b-46da95ff76ee").unwrap(),
                crafting_type_id: Uuid::parse_str("308f8752-518e-4e50-a5ce-12b20a4f871f").unwrap(),
                completed_at_ms: 1_782_511_435_000,
                results: serde_json::json!({"items":[{
                    "id": "a3891cfd-b131-48c1-a48a-4a6032b24f9d",
                    "itemTemplateId": "73c9bef2-2c2d-4a49-843c-a973fb7c3ee6",
                    "temperingLevel": 1, "durability": 100.0
                }]}),
                batch_size: None,
            },
        ));
        rows
    }

    /// The invariant the pre-existing tests were missing: a serialized craft record's
    /// `craftingTypeId` and `results` must be a pair retail actually emitted. Checking
    /// that `craftingTypeId` is merely *mappable* is not enough — a mappable type
    /// bound to the wrong result shape stalls the town build just as dead.
    fn assert_shape_consistent(
        label: &str,
        wire: &Value,
        sd: &blades_lib::static_data::StaticData,
    ) {
        let ctid = Uuid::parse_str(wire["craftingTypeId"].as_str().unwrap()).unwrap();
        let wanted = sd
            .recipe_crafting_types
            .result_shape_of_type(&ctid)
            .unwrap_or_else(|| {
                panic!("{label}: emitted craftingTypeId {ctid} is not a CraftingType")
            });
        let have = observed_result_shape(&wire["results"])
            .unwrap_or_else(|| panic!("{label}: emitted results have no recognisable shape"));
        assert_eq!(
            wanted, have,
            "{label}: retail never pairs {ctid} with {:?} results — this is the shape \
             that stalls loading pass 2 at town_level -1",
            have
        );
    }

    /// The Alchemy leg: a stored job whose `craftingTypeId` is an ITEM uuid must be
    /// repaired to a real CraftingType before it reaches the client.
    #[test]
    fn legacy_alchemy_job_is_repaired_on_read() {
        let sd = static_data_like_prod();
        let wire = wire_of(&poisoned_alchemy_job(), &sd);
        assert_ne!(
            wire["craftingTypeId"], wire["recipeId"],
            "craftingTypeId must never be the recipeId — GetCraftingStation() returns null \
             and the town-build coroutine never completes (report #34)"
        );
        assert_eq!(
            wire["craftingTypeId"].as_str().unwrap(),
            ALCHEMY_CRAFTING_TYPE_ID,
            "an unknown plain-craft recipe repairs to the Alchemy station"
        );
    }

    /// The Blacksmith leg: same defect, different building. Repaired the same way.
    #[test]
    fn legacy_smith_job_is_repaired_on_read() {
        use blades_lib::static_data::SmithCraftable;
        let mut sd = static_data_like_prod();
        // Make this recipe resolvable as a forge craftable, as a fuller data set would.
        let recipe = Uuid::parse_str("fd13cfa0-0148-41c0-be70-b3d08852f673").unwrap();
        sd.smith_craftables.by_recipe.insert(
            recipe,
            SmithCraftable {
                item_template_id: Uuid::from_u128(0xDBA7E),
                grade_index: 0,
                recipe_id: Some(recipe),
                duration_ms: 0,
                name: Some("Dragonbone War Axe".into()),
            },
        );
        let wire = wire_of(&poisoned_smith_job(), &sd);
        assert_ne!(
            wire["craftingTypeId"], wire["recipeId"],
            "must never echo the recipe id"
        );
        assert_eq!(
            wire["craftingTypeId"].as_str().unwrap(),
            SMITHING_CRAFTING_TYPE_ID,
            "a forge craftable repairs to the Smithing station"
        );
    }

    /// A completed craft must never serialize `results: {}` — the client shows a
    /// collectable craft with nothing to collect and `finish` grants nothing.
    #[test]
    fn a_completed_craft_never_serializes_empty_results() {
        let sd = static_data_like_prod();
        for job in [poisoned_alchemy_job(), poisoned_smith_job()] {
            let wire = wire_of(&job, &sd);
            let results = &wire["results"];
            assert!(
                results.is_object() && !results.as_object().unwrap().is_empty(),
                "completed craft {} serialized empty results",
                job.id
            );
            // …and the repaired result must actually be grantable by `finish`.
            let reward = reward_from_results(results);
            assert!(
                !reward.items.is_empty() || !reward.stackable_items.is_empty(),
                "repaired results must yield a real grant on finish"
            );
        }
    }

    /// The blanket invariant over EVERY emitted craft record — poisoned and healthy,
    /// alchemy, smith and temper alike. This is the assertion whose absence let the
    /// temper-only fix ship while the other two paths stayed broken.
    #[test]
    fn every_emitted_craft_record_carries_a_station_and_a_grantable_result() {
        let sd = static_data_like_prod();
        let jobs = [
            ("legacy alchemy", poisoned_alchemy_job()),
            ("legacy smith", poisoned_smith_job()),
            ("healthy alchemy", healthy_alchemy_job()),
            ("healthy temper", healthy_temper_job()),
        ];
        for (label, job) in jobs {
            let wire = wire_of(&job, &sd);
            assert_ne!(
                wire["craftingTypeId"], wire["recipeId"],
                "{label}: craftingTypeId == recipeId"
            );
            assert_ne!(
                wire["craftingTypeId"].as_str().unwrap(),
                Uuid::nil().to_string(),
                "{label}: craftingTypeId is nil"
            );
            let results = &wire["results"];
            assert!(
                results.is_object() && !results.as_object().unwrap().is_empty(),
                "{label}: empty results"
            );
        }
    }

    /// Repair is surgical: an already-well-formed job passes through unchanged.
    #[test]
    fn a_well_formed_job_is_not_rewritten() {
        let sd = static_data_like_prod();
        for job in [healthy_alchemy_job(), healthy_temper_job()] {
            let wire = wire_of(&job, &sd);
            assert_eq!(
                wire["craftingTypeId"].as_str().unwrap(),
                job.crafting_type_id.to_string(),
                "healthy craftingTypeId must be preserved"
            );
            assert_eq!(
                wire["results"], job.results,
                "healthy results must be preserved"
            );
        }
    }

    // ── The recipe -> CraftingType table (report #34, second half) ────────────
    //
    // Repairing a poisoned job to *a* real CraftingType unblocks the loading screen;
    // it does not make the job name the right bench. Report #34's forge craft is in
    // neither `recipes.json` nor `smith_craftables.json`, so before the APK table it
    // fell through to `derive_plain_craft_type` and the player's Dragonbone War Axe
    // was reported as an ALCHEMY craft. `recipe_crafting_types.json` is walked out of
    // the APK's own `RecipeData._recipeMap`, so every recipe the client ships now
    // names its real station.

    /// The committed `deploy/static` set, as the server actually loads it.
    fn static_data_from_deploy() -> blades_lib::static_data::StaticData {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../deploy/static");
        crate::static_loader::load(&dir)
    }

    /// Report #34's acceptance test, re-baselined a second time — and this time against
    /// retail rather than against what we could manage.
    ///
    /// The Dragonbone War Axe craft (`fd13cfa0-…-b3d08852f673`) is a forge craft with
    /// EMPTY stored results, and neither `recipes.json` nor `smith_craftables.json` can
    /// mint the axe. Until the recipe -> output mapping existed the only result this
    /// repair could build was the stackable approximation, so the bench had to follow
    /// the results down to Alchemy: a wrong name on a loading game, which was the right
    /// way round while it was the only choice.
    ///
    /// It is no longer the only choice. `recipe_crafting_types.json` now carries the
    /// recipe's own output template, so the axe can be minted and the bench named
    /// honestly at the same time. The expected item id is not a guess either: retail
    /// itself served this exact recipe as Smithing with
    /// `results.items[0].itemTemplateId = efb6d38f-…` (capture_id 79683-era rows on
    /// `blades.bgs.services`), so the record this test now demands is byte-for-byte the
    /// kind of record retail emitted for this very recipe.
    #[test]
    fn report_34_forge_row_is_named_smithing_with_the_item_retail_itself_sent() {
        let sd = static_data_from_deploy();
        let job = poisoned_smith_job();

        // The premise still holds: neither table that mints a REAL item knows this
        // recipe. The repair no longer depends on them.
        assert!(
            sd.recipes.get(&job.recipe_id).is_none(),
            "not a captured recipe"
        );
        assert!(
            sd.smith_craftables.resolve(&job.recipe_id).is_none(),
            "not a resolvable smith craftable"
        );
        assert_eq!(
            apk_crafting_type(&job.recipe_id, &sd)
                .map(|u| u.to_string())
                .as_deref(),
            Some(SMITHING_CRAFTING_TYPE_ID),
            "the APK table says Smithing"
        );

        let wire = wire_of(&job, &sd);
        let ctid = wire["craftingTypeId"].as_str().unwrap();
        assert_ne!(
            ctid,
            wire["recipeId"].as_str().unwrap(),
            "must never echo the recipe id"
        );
        assert_eq!(
            ctid, SMITHING_CRAFTING_TYPE_ID,
            "the Dragonbone War Axe is forged at the Smithy and its results can now be \
             built in the shape a Smithing station restores, so the bench is finally \
             named honestly"
        );
        assert_eq!(
            wire["results"]["items"][0]["itemTemplateId"].as_str(),
            Some("efb6d38f-ecc9-47bd-bde2-397cd35d888b"),
            "the item retail served for this recipe"
        );
        assert_shape_consistent("report #34 forge row", &wire, &sd);
    }

    /// Both report-#34 rows resolve from the table, each to its own bench — the alchemy
    /// row was right by luck (the fallback IS alchemy), the forge row was not.
    #[test]
    fn both_report_34_recipes_resolve_from_the_apk_table() {
        let sd = static_data_from_deploy();
        let alchemy_recipe = Uuid::parse_str("b5a2dbe9-d115-4bf2-99d9-558be1de3ef7").unwrap();
        let forge_recipe = Uuid::parse_str("fd13cfa0-0148-41c0-be70-b3d08852f673").unwrap();
        assert_eq!(
            apk_crafting_type(&alchemy_recipe, &sd)
                .map(|u| u.to_string())
                .as_deref(),
            Some(ALCHEMY_CRAFTING_TYPE_ID),
            "Deadly Aversion to Frost is brewed at the Alchemist"
        );
        assert_eq!(
            apk_crafting_type(&forge_recipe, &sd)
                .map(|u| u.to_string())
                .as_deref(),
            Some(SMITHING_CRAFTING_TYPE_ID),
            "Dragonbone War Axe is forged at the Smithy"
        );
    }

    /// Report #165: "I can't craft any weapon in town smithy."
    ///
    /// EVERY recipe that reaches the plain-craft path must resolve to something we
    /// can mint. The refusal at the end of that path is a safety net, not a
    /// feature — it exists so an unknown recipe cannot corrupt a save (#176, #179,
    /// #180) — and any recipe that lands there is a craft a player cannot perform.
    ///
    /// The APK's own table is the authority on what the client can ask for: 2,978
    /// recipes across seven crafting types. Only three of those types reach this
    /// path, and for those three the coverage must be TOTAL.
    ///
    /// The other four are excluded by construction and asserted separately below,
    /// because "we cover 921 of 2,978 recipes" is the false alarm this test exists
    /// to prevent — I raised exactly that alarm from a partial count that ignored
    /// both the `recipe_outputs` fallback and the item-mod branch.
    #[test]
    fn every_recipe_that_reaches_the_craft_path_can_be_minted() {
        let sd = static_data_from_deploy();

        let resolvable = |recipe_id: &Uuid| -> bool {
            sd.recipes.contains_key(recipe_id)
                || sd.smith_craftables.resolve(recipe_id).is_some()
                || blades_lib::features::recipe_outputs::output_for(recipe_id).is_some()
        };

        // The three types a plain craft (no itemId) can carry.
        for name in ["Smithing", "DecorationCrafting", "Alchemy"] {
            let type_id = sd
                .recipe_crafting_types
                .type_by_name(name)
                .unwrap_or_else(|| panic!("{name} crafting type in the table"));
            let of_type: Vec<&Uuid> = sd
                .recipe_crafting_types
                .recipes
                .iter()
                .filter(|(_, r)| r.crafting_type_id == type_id)
                .map(|(id, _)| id)
                .collect();
            assert!(
                !of_type.is_empty(),
                "{name}: no recipes — is the table loaded?"
            );

            let unresolvable: Vec<&Uuid> = of_type
                .iter()
                .copied()
                .filter(|id| !resolvable(id))
                .collect();
            assert!(
                unresolvable.is_empty(),
                "{name}: {} of {} recipes would be REFUSED, e.g. {:?}",
                unresolvable.len(),
                of_type.len(),
                &unresolvable[..unresolvable.len().min(3)]
            );
        }
    }

    /// CONTROL for the test above: the four types it does NOT cover are the ones
    /// that never reach the refusal, and they must stay that way.
    ///
    /// Repairing and Salvaging have their own endpoints (`repair::repair_items`,
    /// `salvage::salvage_items`) and never call `create_craft` at all. Tempering and
    /// Enchanting arrive WITH an `itemId`, which takes the item-mod branch — that
    /// branch is deliberately lenient for an unknown recipe, because retail has one
    /// temper recipe per item per level and our captured 23 are a rounding error.
    ///
    /// So their absence from the mintable set is expected, and this asserts it
    /// rather than leaving it to be rediscovered as a scare.
    #[test]
    fn the_other_crafting_types_deliberately_do_not_mint() {
        let sd = static_data_from_deploy();
        let resolvable = |recipe_id: &Uuid| -> bool {
            sd.recipes.contains_key(recipe_id)
                || sd.smith_craftables.resolve(recipe_id).is_some()
                || blades_lib::features::recipe_outputs::output_for(recipe_id).is_some()
        };
        for name in ["Repairing", "Salvaging", "Tempering", "Enchanting"] {
            let type_id = sd
                .recipe_crafting_types
                .type_by_name(name)
                .unwrap_or_else(|| panic!("{name} crafting type in the table"));
            let of_type: Vec<&Uuid> = sd
                .recipe_crafting_types
                .recipes
                .iter()
                .filter(|(_, r)| r.crafting_type_id == type_id)
                .map(|(id, _)| id)
                .collect();
            assert!(
                !of_type.is_empty(),
                "{name}: no recipes — is the table loaded?"
            );
            let covered = of_type.iter().filter(|id| resolvable(id)).count();
            assert!(
                covered * 4 < of_type.len(),
                "{name}: {covered} of {} now mint — if this type has started going \
                 through the plain-craft path, add it to the total-coverage test above",
                of_type.len()
            );
        }
    }

    /// An un-captured ENCHANTING recipe the capture never saw.
    fn an_uncaptured_enchanting_recipe(sd: &blades_lib::static_data::StaticData) -> (Uuid, Uuid) {
        let enchanting = sd
            .recipe_crafting_types
            .type_by_name("Enchanting")
            .expect("Enchanting crafting type in the table");
        let (recipe_id, _) = sd
            .recipe_crafting_types
            .recipes
            .iter()
            .find(|(id, r)| r.crafting_type_id == enchanting && !sd.recipes.contains_key(id))
            .expect("an un-captured enchanting recipe exists");
        (*recipe_id, enchanting)
    }

    /// The table is not smithing-only: an un-captured ENCHANTING recipe must report the
    /// Enchanter, where the alchemy fallback would have said Alchemist. The job carries
    /// the mutated item an enchant really stores (297/297 retail enchant rows carry
    /// `items`), so naming the Enchanter produces a record retail could have emitted.
    #[test]
    fn an_uncaptured_enchanting_recipe_reports_the_enchanter() {
        let sd = static_data_from_deploy();
        let (recipe_id, enchanting) = an_uncaptured_enchanting_recipe(&sd);
        let job = CraftJob {
            id: Uuid::from_u128(0xE0),
            recipe_id,
            building_id: Uuid::from_u128(0xB2),
            crafting_type_id: recipe_id, // poisoned exactly like report #34
            completed_at_ms: 1_783_204_348_637,
            results: serde_json::json!({"items":[{
                "id": "fad31819-b941-4446-a229-e22b3647b142",
                "itemTemplateId": "616b64ef-4184-4efb-af55-1a3f122431dc",
                "temperingLevel": 0, "durability": 100.0
            }]}),
            batch_size: None,
        };
        let wire = wire_of(&job, &sd);
        assert_eq!(
            wire["craftingTypeId"].as_str().unwrap(),
            enchanting.to_string(),
            "an enchanting recipe belongs to the Enchanter, not the Alchemist"
        );
        assert_shape_consistent("uncaptured enchant", &wire, &sd);
    }

    /// …but the bench is only named when the record can be SHAPED like that bench's
    /// craft. An enchant whose mutated item was never stored cannot be rebuilt (the
    /// original item left the backpack), so an `items` result is unavailable and the
    /// Enchanter cannot honestly be named. The repair must not paper over that with an
    /// Enchanting job carrying `stackableItems` — the pair that stalls the town build.
    #[test]
    fn an_enchant_whose_results_cannot_be_rebuilt_does_not_claim_the_enchanter() {
        let sd = static_data_from_deploy();
        let (recipe_id, enchanting) = an_uncaptured_enchanting_recipe(&sd);
        let job = CraftJob {
            id: Uuid::from_u128(0xE1),
            recipe_id,
            building_id: Uuid::from_u128(0xB2),
            crafting_type_id: recipe_id,
            completed_at_ms: 1_783_204_348_637,
            results: serde_json::json!({}),
            batch_size: None,
        };
        let wire = wire_of(&job, &sd);
        let ctid = wire["craftingTypeId"].as_str().unwrap();
        assert_ne!(
            ctid,
            wire["recipeId"].as_str().unwrap(),
            "must never echo the recipe id"
        );
        assert_ne!(
            ctid,
            enchanting.to_string(),
            "an Enchanting job may not carry stackable results"
        );
        assert_shape_consistent("un-rebuildable enchant", &wire, &sd);
    }

    /// The committed table covers everything the server already knew about, and agrees
    /// with it — the guard that a re-extraction has not moved the mapping under us.
    #[test]
    fn the_apk_table_covers_and_agrees_with_every_captured_recipe() {
        let sd = static_data_from_deploy();
        assert_eq!(
            sd.recipe_crafting_types.crafting_types.len(),
            7,
            "the client ships exactly 7 CraftingTypes"
        );
        for (id, recipe) in &sd.recipes {
            assert_eq!(
                apk_crafting_type(id, &sd),
                Some(recipe.crafting_type_id),
                "captured recipe {id} missing from / disagreeing with the APK table"
            );
        }
        for id in sd.item_mod_recipes.keys() {
            assert!(
                apk_crafting_type(id, &sd).is_some(),
                "mod recipe {id} missing from the table"
            );
        }
        for id in sd.salvage_recipes.keys() {
            assert!(
                apk_crafting_type(id, &sd).is_some(),
                "salvage recipe {id} missing from the table"
            );
        }
    }

    // ── The relabel that hung the town build ──────────────────────────────────
    //
    // Report #35 corrected a MAPPABLE but WRONG stored type from the APK table and
    // left `results` alone, on the reasoning that such rows "never hung the client —
    // they just name the wrong bench forever". The first half was true only for as
    // long as the rows stayed labelled Alchemy.
    //
    // `craftingTypeId` binds the job to a CraftingStation, and each station restores
    // its in-progress craft from `results` in the one shape it understands. In the
    // retail captures the pairing is total and exceptionless (482/482 craft records):
    // Smithing 26/26, Enchanting 297/297 and Tempering 51/51 carry `results.items`;
    // Alchemy 100/100 and DecorationCrafting 8/8 carry `results.stackableItems`.
    //
    // The live forge rows carry the unknown-recipe approximation
    // `{"stackableItems": {"<recipeId>": 1}}` — and the recipe id is not even an item
    // template (`items.json` has no `b949b05f-…`). Relabelled to Smithing they became
    // Smithing + stackableItems: a pair retail never emitted. As Alchemy they had been
    // inert, because their building is the Forge (type `26fdb92f-…`, whose stations
    // are Smithing / Tempering / Repair / Salvaging) and there is no Alchemy station
    // there to bind them to. The relabel is what ACTIVATED a malformed record that had
    // been harmlessly ignored, and loading pass 2 stalled with `town_level == -1`.

    /// The six recipe ids actually sitting in production `craftJobs` with
    /// `craftingTypeId = c9d3b3aa…` (Alchemy) and the stackable approximation as their
    /// results. All six are Smithing in the APK. This is the test the whole change
    /// exists for: each row is rebuilt into the `items` shape a Smithing station
    /// restores, and only then relabelled to the Smithy.
    ///
    /// Before the recipe -> output mapping this asserted the opposite — that the bench
    /// must stay Alchemy — because moving the name without the results emitted Smithing
    /// + `stackableItems`, a pair absent from all 482 retail craft records, and stalled
    /// loading pass 2 at `town_level == -1`. That constraint is satisfied here rather
    /// than dodged: the pair being emitted is Smithing + `items`, which is 26/26 of what
    /// retail sent for Smithing.
    #[test]
    fn the_live_forge_rows_are_rebuilt_as_items_and_named_smithing() {
        let sd = static_data_from_deploy();
        let smithing = Uuid::parse_str(SMITHING_CRAFTING_TYPE_ID).unwrap();
        for (name, id) in LIVE_FORGE_RECIPES_STORED_AS_ALCHEMY {
            let recipe_id = Uuid::parse_str(id).unwrap();
            assert_eq!(
                apk_crafting_type(&recipe_id, &sd),
                Some(smithing),
                "{name} is forged at the Smithy"
            );
            // The premise of the old behaviour: still unmintable from the two tables
            // that hold captured results. The output mapping is what replaced them.
            assert!(
                sd.smith_craftables.resolve(&recipe_id).is_none(),
                "{name}: still not a resolvable smith craftable"
            );
            let template = sd
                .recipe_crafting_types
                .output_template_of(&recipe_id)
                .unwrap_or_else(|| panic!("{name}: the APK table must know its output"));

            let job = live_forge_row(recipe_id, id);
            let wire = wire_of(&job, &sd);

            assert_eq!(
                wire["craftingTypeId"].as_str().unwrap(),
                smithing.to_string(),
                "{name}: the bench is finally named honestly"
            );
            let items = wire["results"]["items"].as_array().unwrap_or_else(|| {
                panic!(
                    "{name}: results must carry `items`, got {}",
                    wire["results"]
                )
            });
            assert_eq!(items.len(), 1, "{name}: a Recipe has exactly one output");
            assert_eq!(
                items[0]["itemTemplateId"].as_str(),
                Some(template.to_string().as_str()),
                "{name}: the real output item, not the recipe id"
            );
            assert!(
                wire["results"].get("stackableItems").is_none(),
                "{name}: the approximation must be gone, not merely accompanied"
            );
            // The recipe id must never survive into an item-template slot — that
            // category error is the original defect.
            assert_ne!(
                items[0]["itemTemplateId"].as_str(),
                Some(id),
                "{name}: recipe id leaked into itemTemplateId"
            );
            // Real durability from the APK ladder, not the 150.0 fallback constant.
            let want_durability = repair_data_from_deploy()
                .max_durability(template, 0)
                .unwrap_or_else(|| panic!("{name}: durability ladder must know {template}"));
            assert_eq!(
                items[0]["durability"].as_f64(),
                Some(want_durability),
                "{name}: durability must be this template's own level-0 maximum"
            );
            assert_eq!(
                items[0]["temperingLevel"].as_u64(),
                Some(0),
                "{name}: base level"
            );
            assert_shape_consistent(name, &wire, &sd);
        }
    }

    /// The synthesized item id must be STABLE. `repaired_craft_fields` runs on every
    /// read, so a random id would hand the client a different `results.items[0].id` on
    /// each `GET /crafts` poll for the same job — and `finish` grants whatever id was
    /// last read. Two independent renders of the same job must agree; two different
    /// jobs must not collide.
    #[test]
    fn a_rebuilt_forge_item_keeps_the_same_id_across_reads() {
        let sd = static_data_from_deploy();
        let (_, id) = LIVE_FORGE_RECIPES_STORED_AS_ALCHEMY[0];
        let recipe_id = Uuid::parse_str(id).unwrap();
        let job = live_forge_row(recipe_id, id);

        let first = wire_of(&job, &sd)["results"]["items"][0]["id"].clone();
        let second = wire_of(&job, &sd)["results"]["items"][0]["id"].clone();
        assert!(first.is_string(), "an instanced result carries an id");
        assert_eq!(
            first, second,
            "the same job must render the same item id every read"
        );

        let other = CraftJob {
            id: Uuid::from_u128(0xF1),
            ..live_forge_row(recipe_id, id)
        };
        assert_ne!(
            wire_of(&other, &sd)["results"]["items"][0]["id"],
            first,
            "two different jobs must not share an item id"
        );
    }

    /// A GENUINE retail stackable result — keyed by a real item template rather than by
    /// the job's own recipe id — is never rewritten, even on a row whose bench is being
    /// corrected. The rebuild is gated on the results being provably our own
    /// approximation: across the captures, retail produced 0 self-keyed stackables out
    /// of 108, and our server produced 328 out of 328.
    #[test]
    fn a_real_retail_stackable_result_is_never_rewritten() {
        let sd = static_data_from_deploy();
        let (_, id) = LIVE_FORGE_RECIPES_STORED_AS_ALCHEMY[0];
        let recipe_id = Uuid::parse_str(id).unwrap();
        // Same forge row, except the stackable is keyed by a real item template.
        let real_template = "cdbabba6-a6a2-46ed-a086-93d77acc274a";
        let job = CraftJob {
            results: serde_json::json!({"stackableItems": { real_template: 2 }}),
            ..live_forge_row(recipe_id, id)
        };
        assert!(
            !results_are_our_own_approximation(&job),
            "a template-keyed stackable is not our approximation"
        );
        let wire = wire_of(&job, &sd);
        assert_eq!(
            wire["results"], job.results,
            "retail data must be passed through untouched"
        );
        assert_shape_consistent("real stackable", &wire, &sd);
    }

    /// The safety net is still there for a recipe the APK table has never heard of: no
    /// output template means no instanced result can be built, so the bench must once
    /// again follow the results rather than the recipe. This is the behaviour the
    /// rewritten tests above replaced, kept for the case that still needs it.
    #[test]
    fn a_recipe_absent_from_the_table_still_keeps_the_bench_that_loads() {
        let sd = static_data_from_deploy();
        let unknown = Uuid::from_u128(0xDEADBEEF);
        assert!(
            sd.recipe_crafting_types
                .output_template_of(&unknown)
                .is_none(),
            "premise: the table cannot mint this recipe"
        );
        let job = live_forge_row(unknown, &unknown.to_string());
        let wire = wire_of(&job, &sd);
        assert_eq!(
            wire["craftingTypeId"].as_str().unwrap(),
            ALCHEMY_CRAFTING_TYPE_ID,
            "with no mintable output the stackable result keeps its matching bench"
        );
        assert_shape_consistent("untabled recipe", &wire, &sd);
    }

    /// The whole list, as `GET /crafts` builds it.
    fn wires_of(jobs: &[CraftJob], sd: &blades_lib::static_data::StaticData) -> Vec<Value> {
        craft_wires(
            jobs,
            Uuid::from_u128(0x11D),
            Uuid::from_u128(0xC1D),
            sd,
            repair_data_from_deploy(),
        )
        .into_iter()
        .map(|w| serde_json::to_value(w).unwrap())
        .collect()
    }

    /// All six live forge recipes as separate jobs at the SAME building — the owner's
    /// Forge, which is how production actually holds them.
    fn live_forge_pile() -> Vec<CraftJob> {
        LIVE_FORGE_RECIPES_STORED_AS_ALCHEMY
            .iter()
            .enumerate()
            .map(|(n, (_, id))| CraftJob {
                id: Uuid::from_u128(0xF00 + n as u128),
                completed_at_ms: 1_785_999_240_168 + n as i64,
                ..live_forge_row(Uuid::parse_str(id).unwrap(), id)
            })
            .collect()
    }

    /// Retail never showed two craft jobs on one station: 238 of 238
    /// `(buildingId, craftingTypeId)` groups across the 135 captured retail
    /// `GET /crafts` snapshots hold exactly one job. Correcting each of the owner's six
    /// forge rows on its own merits would bind all six to the Forge's single Smithing
    /// station, so the correction is rationed to one and the rest stay inert.
    #[test]
    fn one_station_holds_one_job_even_when_six_rows_could_be_corrected() {
        let sd = static_data_from_deploy();
        let jobs = live_forge_pile();
        let wires = wires_of(&jobs, &sd);
        assert_eq!(
            wires.len(),
            jobs.len(),
            "no job may be dropped from the list"
        );

        // The guarantee: a job we corrected is ALONE on the station we moved it to. The
        // rows we left alone stay as production serves them today (nominally on an
        // Alchemy station the Forge does not have, which is why they are inert) — thinning
        // that pile further would mean dropping the player's crafts.
        let mut per_station: std::collections::HashMap<(String, String), usize> =
            Default::default();
        for w in &wires {
            *per_station
                .entry((
                    w["buildingId"].as_str().unwrap().to_string(),
                    w["craftingTypeId"].as_str().unwrap().to_string(),
                ))
                .or_default() += 1;
        }
        for (job, w) in jobs.iter().zip(&wires) {
            let ctid = w["craftingTypeId"].as_str().unwrap();
            if ctid == job.crafting_type_id.to_string() {
                continue; // not corrected — it holds whatever station it was stored on
            }
            let building = w["buildingId"].as_str().unwrap().to_string();
            assert_eq!(
                per_station[&(building.clone(), ctid.to_string())],
                1,
                "corrected job {} shares station {ctid} at building {building} with another; \
                 retail showed 238/238 singletons",
                w["id"]
            );
        }
        // And no group may be bigger than it was before the repair ran.
        let mut before: std::collections::HashMap<(Uuid, Uuid), usize> = Default::default();
        for job in &jobs {
            *before
                .entry((job.building_id, job.crafting_type_id))
                .or_default() += 1;
        }
        for ((building, ctid), n) in &per_station {
            let key = (
                Uuid::parse_str(building).unwrap(),
                Uuid::parse_str(ctid).unwrap(),
            );
            assert!(
                *n <= before.get(&key).copied().unwrap_or(0).max(1),
                "station {ctid} at building {building} went from {:?} to {n} jobs",
                before.get(&key)
            );
        }

        let smithing: Vec<&Value> = wires
            .iter()
            .filter(|w| w["craftingTypeId"] == SMITHING_CRAFTING_TYPE_ID)
            .collect();
        assert_eq!(smithing.len(), 1, "exactly one row gets the honest bench");
        assert!(
            smithing[0]["results"]["items"].is_array(),
            "and it carries the instanced result that makes the bench legal"
        );

        // Every demoted row is back to exactly what it was stored as — both fields, so
        // the pair stays one retail emitted.
        for (job, w) in jobs.iter().zip(&wires) {
            if w["craftingTypeId"] == SMITHING_CRAFTING_TYPE_ID {
                continue;
            }
            assert_eq!(
                w["craftingTypeId"].as_str().unwrap(),
                ALCHEMY_CRAFTING_TYPE_ID,
                "a demoted row keeps the bench that leaves it inert"
            );
            assert_eq!(
                w["results"], job.results,
                "and its stored results, untouched"
            );
        }

        // The invariant that this whole change is downstream of, over the full list.
        for w in &wires {
            assert_shape_consistent("forge pile", w, &sd);
        }
    }

    /// The choice of which row is corrected must not depend on the order Postgres
    /// returned the rows in, or the same character would see the bench move between
    /// polls.
    #[test]
    fn which_row_gets_the_bench_does_not_depend_on_list_order() {
        let sd = static_data_from_deploy();
        let jobs = live_forge_pile();
        let winner = |js: &[CraftJob]| -> String {
            wires_of(js, &sd)
                .into_iter()
                .find(|w| w["craftingTypeId"] == SMITHING_CRAFTING_TYPE_ID)
                .map(|w| w["id"].as_str().unwrap().to_string())
                .expect("one row is corrected")
        };
        let forward = winner(&jobs);
        let mut reversed = jobs.clone();
        reversed.reverse();
        assert_eq!(
            forward,
            winner(&reversed),
            "the same job must win either way"
        );
    }

    /// A job already sitting on that station — one whose type we did not touch — outranks
    /// any repair. The repair must not shoulder a real job off its own bench.
    #[test]
    fn a_job_already_on_the_station_outranks_a_corrected_one() {
        let sd = static_data_from_deploy();
        let smithing = Uuid::parse_str(SMITHING_CRAFTING_TYPE_ID).unwrap();
        let mut jobs = live_forge_pile();
        // A well-formed Smithing job at the same building: correct type, instanced
        // result, nothing for the repair to do.
        let real = CraftJob {
            id: Uuid::from_u128(0xBEE),
            recipe_id: Uuid::parse_str("04730542-db74-46a8-89e9-c8c6bf951ee7").unwrap(),
            building_id: jobs[0].building_id,
            crafting_type_id: smithing,
            completed_at_ms: 1_786_000_000_000,
            results: serde_json::json!({"items": [{
                "id": "036d7be2-06ef-4a77-87c9-7d895327c708",
                "itemTemplateId": "bacb3089-2378-45d2-b717-2dd3f01e5939",
                "temperingLevel": 0,
                "durability": 162.5
            }]}),
            batch_size: None,
        };
        jobs.push(real.clone());

        let wires = wires_of(&jobs, &sd);
        let smiths: Vec<&Value> = wires
            .iter()
            .filter(|w| w["craftingTypeId"] == SMITHING_CRAFTING_TYPE_ID)
            .collect();
        assert_eq!(smiths.len(), 1, "the station still holds exactly one job");
        assert_eq!(
            smiths[0]["id"].as_str().unwrap(),
            real.id.to_string(),
            "and it is the real job, not a repaired one"
        );
        for w in &wires {
            assert_shape_consistent("forge pile + real smith job", w, &sd);
        }
    }

    /// Every distinct production craft row, as one list: no station may end up holding
    /// two jobs and no record may pair a type with results retail never paired.
    #[test]
    fn the_whole_production_row_set_keeps_both_retail_invariants() {
        let sd = static_data_from_deploy();
        let jobs: Vec<CraftJob> = live_craft_rows()
            .into_iter()
            .enumerate()
            // live_craft_rows reuses fixture ids; a real list has distinct ones.
            .map(|(n, (_, job))| CraftJob {
                id: Uuid::from_u128(0xA000 + n as u128),
                ..job
            })
            .collect();
        let wires = wires_of(&jobs, &sd);

        let mut occupancy: std::collections::HashMap<(String, String), usize> = Default::default();
        for w in &wires {
            assert_shape_consistent("production row set", w, &sd);
            *occupancy
                .entry((
                    w["buildingId"].as_str().unwrap().to_string(),
                    w["craftingTypeId"].as_str().unwrap().to_string(),
                ))
                .or_default() += 1;
        }
        // No station this repair MOVED a job onto may hold more than the one job retail
        // would have shown there — with one documented exception. A job whose STORED type
        // is unserveable has nowhere safe to be sent back to: reverting it would put
        // report #34's unmappable `craftingTypeId` back on the wire, which is a MEASURED
        // hang, whereas a shared station is an unproven one. Those keep their correction.
        for (job, w) in jobs.iter().zip(&wires) {
            let ctid = w["craftingTypeId"].as_str().unwrap().to_string();
            if ctid == job.crafting_type_id.to_string() {
                continue;
            }
            let building = w["buildingId"].as_str().unwrap().to_string();
            let n = occupancy[&(building.clone(), ctid.clone())];
            if stored_crafting_type_is_unserveable(job) {
                assert!(
                    n >= 1,
                    "a pinned row must still be present on the station it was moved to"
                );
                continue;
            }
            assert_eq!(
                n, 1,
                "repair put job {} onto station {ctid} at building {building} alongside \
                 another; retail showed 238/238 singletons",
                w["id"]
            );
        }
    }

    /// The forge half of production, verbatim: the owner's eleven broken forge rows as
    /// `characters.server_state->'craftJobs'` actually held them on 2026-08-20, read off
    /// arena PG. `(buildingId, recipeId)` in row order — note the two DIFFERENT buildings
    /// and the repeated recipes, neither of which the single-building fixture above
    /// reproduces. Three rows share `b949b05f` at one building, so a winner has to be
    /// picked among identical recipes as well as among different ones.
    const OWNER_FORGE_ROWS_2026_08_20: [(&str, &str); 11] = [
        (
            "0e73f481-9efa-4dc8-a66b-46da95ff76ee",
            "5fe0e868-957e-47c2-a094-9c1daad097d5",
        ),
        (
            "0e73f481-9efa-4dc8-a66b-46da95ff76ee",
            "7ad4e3a0-49b0-4c2f-9a94-6158acbb51d9",
        ),
        (
            "0e73f481-9efa-4dc8-a66b-46da95ff76ee",
            "a57591a0-9354-411b-862a-5449dfbd335b",
        ),
        (
            "0e73f481-9efa-4dc8-a66b-46da95ff76ee",
            "b949b05f-2e46-4a0c-80e4-171c4aecb9e5",
        ),
        (
            "105c24bf-9e16-4cbb-bddd-514ad0b23e0e",
            "38671302-f4f1-4357-aef9-5f57972c423d",
        ),
        (
            "105c24bf-9e16-4cbb-bddd-514ad0b23e0e",
            "38671302-f4f1-4357-aef9-5f57972c423d",
        ),
        (
            "105c24bf-9e16-4cbb-bddd-514ad0b23e0e",
            "38671302-f4f1-4357-aef9-5f57972c423d",
        ),
        (
            "105c24bf-9e16-4cbb-bddd-514ad0b23e0e",
            "5fe0e868-957e-47c2-a094-9c1daad097d5",
        ),
        (
            "105c24bf-9e16-4cbb-bddd-514ad0b23e0e",
            "a57591a0-9354-411b-862a-5449dfbd335b",
        ),
        (
            "105c24bf-9e16-4cbb-bddd-514ad0b23e0e",
            "b949b05f-2e46-4a0c-80e4-171c4aecb9e5",
        ),
        (
            "105c24bf-9e16-4cbb-bddd-514ad0b23e0e",
            "b949b05f-2e46-4a0c-80e4-171c4aecb9e5",
        ),
    ];

    /// The owner's real forge pile, on the real two buildings, must come out with one
    /// honestly-named Smithing bench PER BUILDING and no crowded station anywhere. This
    /// is the character that got stuck on the startup screen, so it is the one layout the
    /// change has to be right about.
    #[test]
    fn the_owners_real_two_building_forge_pile_yields_one_bench_per_building() {
        let sd = static_data_from_deploy();
        let alchemy = Uuid::parse_str(ALCHEMY_CRAFTING_TYPE_ID).unwrap();
        let jobs: Vec<CraftJob> = OWNER_FORGE_ROWS_2026_08_20
            .iter()
            .enumerate()
            .map(|(n, (building, recipe))| CraftJob {
                id: Uuid::from_u128(0xB000 + n as u128),
                recipe_id: Uuid::parse_str(recipe).unwrap(),
                building_id: Uuid::parse_str(building).unwrap(),
                crafting_type_id: alchemy,
                completed_at_ms: 1_785_999_240_168 + n as i64,
                results: serde_json::json!({"stackableItems": { *recipe: 1 }}),
                batch_size: None,
            })
            .collect();

        let wires = wires_of(&jobs, &sd);
        assert_eq!(wires.len(), 11, "no craft job may vanish from the list");

        let mut occupancy: std::collections::HashMap<(String, String), usize> = Default::default();
        for w in &wires {
            assert_shape_consistent("owner forge pile", w, &sd);
            *occupancy
                .entry((
                    w["buildingId"].as_str().unwrap().to_string(),
                    w["craftingTypeId"].as_str().unwrap().to_string(),
                ))
                .or_default() += 1;
        }

        let mut smith_buildings: Vec<String> = wires
            .iter()
            .filter(|w| w["craftingTypeId"] == SMITHING_CRAFTING_TYPE_ID)
            .map(|w| w["buildingId"].as_str().unwrap().to_string())
            .collect();
        smith_buildings.sort();
        assert_eq!(
            smith_buildings,
            vec![
                "0e73f481-9efa-4dc8-a66b-46da95ff76ee".to_string(),
                "105c24bf-9e16-4cbb-bddd-514ad0b23e0e".to_string(),
            ],
            "each Forge gets exactly one honestly-named Smithing job"
        );
        for b in &smith_buildings {
            assert_eq!(
                occupancy[&(b.clone(), SMITHING_CRAFTING_TYPE_ID.to_string())],
                1,
                "the Smithing station at {b} must hold one job, not a crowd"
            );
        }
        // Each promoted row carries a real instanced item the durability ladder knows.
        for w in wires
            .iter()
            .filter(|w| w["craftingTypeId"] == SMITHING_CRAFTING_TYPE_ID)
        {
            let tpl = w["results"]["items"][0]["itemTemplateId"]
                .as_str()
                .expect("an item");
            assert_ne!(tpl, w["recipeId"].as_str().unwrap(), "not the recipe id");
            assert!(
                repair_data_from_deploy()
                    .max_durability(Uuid::parse_str(tpl).unwrap(), 0)
                    .is_some(),
                "{tpl} must be a template the durability ladder knows"
            );
        }
        // The nine that stayed behind are byte-identical to what is stored, so this
        // change cannot have made them worse than the state that loads today.
        for (job, w) in jobs.iter().zip(&wires) {
            if w["craftingTypeId"] == SMITHING_CRAFTING_TYPE_ID {
                continue;
            }
            assert_eq!(
                w["craftingTypeId"].as_str().unwrap(),
                ALCHEMY_CRAFTING_TYPE_ID
            );
            assert_eq!(w["results"], job.results);
        }
    }

    /// The gate itself, directly: a retail-impossible `(craftingTypeId, results)` pair
    /// must be refused whatever the caller asks for. Smithing never carries a stackable
    /// result in retail (26/26 carry `items`), so handing `reconcile_type_with_results`
    /// that pair must not yield it back.
    #[test]
    fn reconcile_refuses_a_pairing_retail_never_emitted() {
        let sd = static_data_from_deploy();
        let smithing = Uuid::parse_str(SMITHING_CRAFTING_TYPE_ID).unwrap();
        let (_, id) = LIVE_FORGE_RECIPES_STORED_AS_ALCHEMY[0];
        let job = live_forge_row(Uuid::parse_str(id).unwrap(), id);

        let stackable = Cow::Owned(serde_json::json!({"stackableItems": { id: 1 }}));
        let (ctid, results) = reconcile_type_with_results(&job, smithing, stackable, &sd, false);
        assert_ne!(
            ctid, smithing,
            "Smithing + stackableItems is the pair that stalled the town build"
        );
        assert!(
            results.get("stackableItems").is_some(),
            "the results are the evidence and must survive; only the bench name yields"
        );

        // And the mirror direction: an instanced result under Alchemy, which retail
        // also never sent (100/100 Alchemy rows carry `stackableItems`).
        let alchemy = Uuid::parse_str(ALCHEMY_CRAFTING_TYPE_ID).unwrap();
        let instanced = Cow::Owned(serde_json::json!({
            "items": [{ "id": Uuid::from_u128(7).to_string(), "itemTemplateId": id }]
        }));
        let (ctid, _) = reconcile_type_with_results(&job, alchemy, instanced, &sd, true);
        assert_ne!(
            ctid, alchemy,
            "Alchemy + items is equally absent from retail"
        );
    }

    /// The relabel is not abandoned — it is conditioned. The same six recipes, stored
    /// as Alchemy but carrying the instanced result a forge craft really produces, are
    /// still corrected to the Smithy: that record is one retail could have emitted, so
    /// naming the right bench costs nothing.
    #[test]
    fn a_forge_craft_with_instanced_results_is_still_relabelled_to_the_smithy() {
        let sd = static_data_from_deploy();
        let alchemy = Uuid::parse_str(ALCHEMY_CRAFTING_TYPE_ID).unwrap();
        for (name, id) in LIVE_FORGE_RECIPES_STORED_AS_ALCHEMY {
            let job = CraftJob {
                id: Uuid::from_u128(0xF0),
                recipe_id: Uuid::parse_str(id).unwrap(),
                building_id: Uuid::from_u128(0xB4),
                crafting_type_id: alchemy,
                completed_at_ms: 1_783_204_348_637,
                results: serde_json::json!({"items":[{
                    "id": "6f2b8f66-2c0a-4a2f-9f9f-1d5d3b7a1f11",
                    "itemTemplateId": "606c8bf6-9dc7-4c5f-b44b-36eb02306c96",
                    "temperingLevel": 0, "durability": 150.0
                }]}),
                batch_size: None,
            };
            let wire = wire_of(&job, &sd);
            assert_eq!(
                wire["craftingTypeId"].as_str().unwrap(),
                SMITHING_CRAFTING_TYPE_ID,
                "{name}: a forge craft that CAN be shaped like one names the Smithy"
            );
            assert_eq!(
                wire["results"], job.results,
                "a safe relabel still leaves results alone"
            );
            assert_shape_consistent(name, &wire, &sd);
        }
    }

    /// The mod-craft exception: `temperingLevel` decides temper vs enchant and the
    /// recipe table cannot see it, so a stored Tempering/Enchanting type is left alone
    /// even when the table would say otherwise.
    #[test]
    fn a_stored_temper_or_enchant_type_is_never_second_guessed() {
        let sd = static_data_from_deploy();
        // A recipe the table calls Smithing, stored as a temper — the stored value wins.
        let recipe_id = Uuid::parse_str("b949b05f-2e46-4a0c-80e4-171c4aecb9e5").unwrap();
        for level in [0u64, 10] {
            let stored = item_mod_crafting_type(level);
            let job = CraftJob {
                id: Uuid::from_u128(0xF2),
                recipe_id,
                building_id: Uuid::from_u128(0xB5),
                crafting_type_id: stored,
                completed_at_ms: 1_783_204_348_637,
                results: serde_json::json!({"items":[{
                    "id": "fad31819-b941-4446-a229-e22b3647b142",
                    "itemTemplateId": "616b64ef-4184-4efb-af55-1a3f122431dc",
                    "temperingLevel": level, "durability": 675.0
                }]}),
                batch_size: None,
            };
            let wire = wire_of(&job, &sd);
            assert_eq!(
                wire["craftingTypeId"].as_str().unwrap(),
                stored.to_string(),
                "a stored mod-craft type must survive (temperingLevel is not in the table)"
            );
        }
    }

    /// The regression net. Every distinct craft row in production, through the real
    /// loaded static data, asserting the whole emission contract at once: mappable
    /// CraftingType, non-empty grantable results, AND the two of them paired the way
    /// retail paired them.
    ///
    /// The last clause is the one that was missing. `#35` shipped with its own live-row
    /// test — the same six recipes, the same stackable results — and it passed, because
    /// it asserted only that the type had been rewritten to Smithing. It even pinned
    /// the defect as intended behaviour: `assert_eq!(wire["results"], job.results, "a
    /// mislabel must not touch the results")`. The oracle came from report #34's
    /// post-mortem ("an UNMAPPABLE craftingTypeId hangs") and was never widened to the
    /// real invariant, which is that the client must be handed a record it has seen
    /// the shape of before.
    #[test]
    fn no_emitted_craft_record_pairs_a_type_with_results_retail_never_paired() {
        let sd = static_data_from_deploy();
        for (label, job) in live_craft_rows() {
            let wire = wire_of(&job, &sd);
            assert_ne!(
                wire["craftingTypeId"], wire["recipeId"],
                "{label}: craftingTypeId == recipeId"
            );
            assert_ne!(
                wire["craftingTypeId"].as_str().unwrap(),
                Uuid::nil().to_string(),
                "{label}: craftingTypeId is nil"
            );
            let results = &wire["results"];
            assert!(
                results.is_object() && !results.as_object().unwrap().is_empty(),
                "{label}: empty results"
            );
            assert_shape_consistent(label, &wire, &sd);
        }
    }

    /// `finish` runs the same repair, so a row that cannot be relabelled safely must
    /// still grant something. Pins that the shape gate did not reintroduce the empty
    /// grant report #34's second half was about.
    #[test]
    fn every_live_row_still_grants_something_on_finish() {
        let sd = static_data_from_deploy();
        for (label, job) in live_craft_rows() {
            let (_, results) = repaired_craft_fields(&job, &sd, repair_data_from_deploy());
            let reward = reward_from_results(&results);
            assert!(
                !reward.items.is_empty() || !reward.stackable_items.is_empty(),
                "{label}: finish would grant nothing"
            );
        }
    }

    /// The classification behind the gate, pinned against what the captures show, so a
    /// re-extraction that renames or adds a CraftingType fails here rather than in
    /// someone's loading screen.
    #[test]
    fn every_crafting_type_classifies_as_the_captures_show_it() {
        let sd = static_data_from_deploy();
        let expected = [
            ("Smithing", CraftResultShape::Instanced),
            ("Tempering", CraftResultShape::Instanced),
            ("Enchanting", CraftResultShape::Instanced),
            ("Repairing", CraftResultShape::Instanced),
            ("Salvaging", CraftResultShape::Instanced),
            ("Alchemy", CraftResultShape::Stackable),
            ("DecorationCrafting", CraftResultShape::Stackable),
        ];
        assert_eq!(
            expected.len(),
            sd.recipe_crafting_types.crafting_types.len(),
            "a CraftingType was added or removed — classify it before shipping"
        );
        for (name, shape) in expected {
            let id = sd
                .recipe_crafting_types
                .type_by_name(name)
                .unwrap_or_else(|| panic!("{name} missing from the table"));
            assert_eq!(
                sd.recipe_crafting_types.result_shape_of_type(&id),
                Some(shape),
                "{name} classified against the captured result shape"
            );
        }
    }

    /// A recipe genuinely absent from the shipped client data keeps the old fallback —
    /// the table adds an answer, it does not remove the safety net.
    #[test]
    fn a_recipe_absent_from_the_table_still_falls_back() {
        let sd = static_data_from_deploy();
        let unknown = Uuid::from_u128(0xDEAD_BEEF_DEAD_BEEF);
        assert!(
            apk_crafting_type(&unknown, &sd).is_none(),
            "not in the shipped data"
        );
        let job = CraftJob {
            id: Uuid::from_u128(0xF1),
            recipe_id: unknown,
            building_id: Uuid::from_u128(0xB3),
            crafting_type_id: unknown,
            completed_at_ms: 1_783_204_348_637,
            results: serde_json::json!({}),
            batch_size: None,
        };
        let wire = wire_of(&job, &sd);
        let ctid = wire["craftingTypeId"].as_str().unwrap();
        assert_ne!(ctid, unknown.to_string(), "must never echo the recipe id");
        assert_eq!(
            ctid, ALCHEMY_CRAFTING_TYPE_ID,
            "falls back exactly as before"
        );
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Speed-up (tracker #88): `finish` with `speedUp: true` used to hand the
    // craft over for free. It is billed from the SAME global curve as town
    // construction — retail's `RecipeData._skipTimeData` and
    // `BuildingConstructionDataList._skipTimeData` point at one asset.
    // ─────────────────────────────────────────────────────────────────────────

    use blades_lib::economy::skip_time::SkipTimeCostTable;
    use blades_lib::economy::{GEMS, Price};

    fn shipped_table() -> SkipTimeCostTable {
        let v: serde_json::Value =
            serde_json::from_str(include_str!("../../deploy/static/building_upgrades.json"))
                .expect("valid JSON");
        SkipTimeCostTable::from_static(&v).expect("the shipped static carries the table")
    }

    fn wallet_with(gems: u64) -> CompleteWallet {
        let mut w = CompleteWallet::default();
        w.credit(GEMS, gems);
        w
    }

    /// The captured band-join price applies to crafts too: 47 994 s left = 152 gems.
    #[test]
    fn craft_speed_up_debits_the_measured_gem_price() {
        let now = 1_800_000_000_000i64;
        let mut w = wallet_with(1_000);
        let charged =
            charge_craft_speed_up(true, Some(&shipped_table()), now + 47_994_000, now, &mut w)
                .expect("affordable");
        assert_eq!(charged, vec![Price::new(GEMS, 152)]);
        assert_eq!(w.balance(GEMS), 848);
    }

    /// Collecting a finished craft is free, flag or no flag.
    #[test]
    fn craft_speed_up_without_the_flag_or_on_an_elapsed_job_is_free() {
        let now = 1_800_000_000_000i64;

        let mut w = wallet_with(1_000);
        assert!(
            charge_craft_speed_up(false, Some(&shipped_table()), now + 47_994_000, now, &mut w)
                .unwrap()
                .is_empty()
        );
        assert_eq!(w.balance(GEMS), 1_000, "speedUp:false must not debit");

        let mut w = wallet_with(1_000);
        assert!(
            charge_craft_speed_up(true, Some(&shipped_table()), now - 60_000, now, &mut w)
                .unwrap()
                .is_empty()
        );
        assert_eq!(w.balance(GEMS), 1_000, "an elapsed job is just a collect");
    }

    /// Not enough gems fails, and the wallet is untouched — the player keeps the
    /// job instead of collecting it early for nothing.
    #[test]
    fn craft_speed_up_without_enough_gems_fails_and_debits_nothing() {
        use actix_web::ResponseError;
        let now = 1_800_000_000_000i64;
        let mut w = wallet_with(151);
        let err =
            charge_craft_speed_up(true, Some(&shipped_table()), now + 47_994_000, now, &mut w)
                .expect_err("151 gems cannot buy a 152-gem skip");
        assert_eq!(err.status_code(), StatusCode::BAD_REQUEST);
        assert_eq!(w.balance(GEMS), 151);
    }

    /// No table (static not pushed to the box yet) → free, not an error.
    #[test]
    fn craft_speed_up_without_a_table_is_free_not_broken() {
        let now = 1_800_000_000_000i64;
        let mut w = wallet_with(1_000);
        assert!(
            charge_craft_speed_up(true, None, now + 47_994_000, now, &mut w)
                .expect("a missing table must not error")
                .is_empty()
        );
        assert_eq!(w.balance(GEMS), 1_000);
    }
    // ─────────────────────────────────────────────────────────────────────────
    // Paying for an enchant: the recipe's `_inputs`, charged at start.
    //
    // The expected numbers are NOT read back from enchanting.json — they are what
    // retail took, measured from consecutive captured enchant-start responses of
    // `Enchant.Recipe.DamageMagickaT10` (snapshot 2026-06-07, capture ids
    // 41558 → 41561 and 27 more pairs): −42 000 gold, −99 / −1 / −2 / −4 of the four
    // stackables. A wrong extraction therefore fails here, not just a wrong charge.
    // ─────────────────────────────────────────────────────────────────────────

    use blades_lib::economy::GOLD;
    use blades_lib::user_data::{Backpack, CompleteInventory, Loadout, Treasury};

    const MAT_99: &str = "9687d83c-aa7b-4cf3-a69f-0bba8204fa61";
    const MAT_1: &str = "d94bab85-53d5-4c9c-a637-acd94fc66c98";
    const MAT_2: &str = "bafe6ed5-6473-4a4c-aef5-421d3af5c8cb";
    const MAT_4: &str = "68d7941e-8c8d-47bf-9f66-becb058f1817";
    /// A stack the recipe does not use — it must come through untouched.
    const BYSTANDER: &str = "55e82826-2d68-469c-8870-753665ca62cd";
    const RETAIL_MAGICKA_T10_GOLD: u64 = 42_000;

    fn purse(gold: u64) -> CompleteWallet {
        let mut w = CompleteWallet::default();
        w.credit(GOLD, gold);
        w.credit(GEMS, 500);
        w
    }

    /// Enough of every Magicka T10 input, with `MAT_1` and `MAT_4` at exactly what the
    /// recipe needs so the charge drains them (retail then lists them as removed).
    fn enchanter_inventory(
        item_id: Uuid,
        item: Item,
        short_by_one: Option<&str>,
    ) -> CompleteInventory {
        let mut inv = CompleteInventory {
            backpack: Backpack::default(),
            loadout: Loadout::default(),
            treasury: Treasury::default(),
            overflow_treasury: Treasury::default(),
            backpack_version: 1,
            treasury_version: 0,
        };
        for (t, n) in [
            (MAT_99, 150),
            (MAT_1, 1),
            (MAT_2, 10),
            (MAT_4, 4),
            (BYSTANDER, 7),
        ] {
            let n = if short_by_one == Some(t) { n - 1 } else { n };
            inv.backpack.stackable_items.add(uuid(t), n);
        }
        inv.backpack.items.0.insert(item_id, item);
        inv
    }

    fn counts(inv: &CompleteInventory) -> Vec<(Uuid, u64)> {
        let mut v: Vec<_> = inv.backpack.stackable_items.counts().collect();
        v.sort();
        v
    }

    fn stacks(pairs: &[(&str, u64)]) -> Vec<(Uuid, u64)> {
        let mut v: Vec<_> = pairs.iter().map(|(t, n)| (uuid(t), *n)).collect();
        v.sort();
        v
    }

    #[test]
    fn an_enchant_start_charges_exactly_what_retail_charged() {
        let item_id = Uuid::new_v4();
        let mut wallet = purse(50_000);
        let mut inv = enchanter_inventory(item_id, madness_battleaxe(Some(2)), None);
        let mut tracker = InventoryChangeTracker::default();

        let charged = charge_enchant_inputs(
            0,
            uuid(MAGICKA_DAMAGE_T10),
            deploy_enchanting(),
            &mut wallet,
            &mut inv,
            &mut tracker,
            false,
        )
        .expect("affordable");

        assert_eq!(
            charged,
            vec![
                (GOLD, RETAIL_MAGICKA_T10_GOLD),
                (uuid(MAT_99), 99),
                (uuid(MAT_1), 1),
                (uuid(MAT_2), 2),
                (uuid(MAT_4), 4),
            ]
        );
        assert_eq!(wallet.balance(GOLD), 50_000 - RETAIL_MAGICKA_T10_GOLD);
        assert_eq!(wallet.balance(GEMS), 500, "gems are not an input");
        assert_eq!(
            counts(&inv),
            stacks(&[(MAT_99, 51), (MAT_2, 8), (BYSTANDER, 7)])
        );

        // The client diff has retail's shape: a partly-used stack at its new count, a
        // drained one under `removedStackableItems` (capture 41606 drained 68d7941e the
        // same way), and the bystander not mentioned at all.
        let diff = serde_json::to_value(inv.generate_client_update(&tracker)).unwrap();
        let bp = &diff["backpack"];
        let mut listed: Vec<(String, u64)> = bp["stackableItems"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| {
                (
                    s["itemTemplateId"].as_str().unwrap().to_string(),
                    s["count"].as_u64().unwrap(),
                )
            })
            .collect();
        listed.sort();
        assert_eq!(
            listed,
            vec![(MAT_99.to_string(), 51), (MAT_2.to_string(), 8)]
        );
        let mut removed: Vec<&str> = bp["removedStackableItems"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        removed.sort();
        assert_eq!(removed, vec![MAT_4, MAT_1]);
    }

    #[test]
    fn an_unaffordable_enchant_is_refused_and_nothing_is_debited() {
        let item_id = Uuid::new_v4();
        // One gold short, materials plentiful → the economy 400 for gold.
        let mut wallet = purse(RETAIL_MAGICKA_T10_GOLD - 1);
        let mut inv = enchanter_inventory(item_id, madness_battleaxe(None), None);
        let before = (serde_json::to_value(&wallet).unwrap(), counts(&inv));
        let mut tracker = InventoryChangeTracker::default();
        let err = charge_enchant_inputs(
            0,
            uuid(MAGICKA_DAMAGE_T10),
            deploy_enchanting(),
            &mut wallet,
            &mut inv,
            &mut tracker,
            false,
        )
        .expect_err("one gold short");
        assert_eq!(
            err.to_string(),
            "BladeApiError { http_status_code: 400, service_id: 9001, error_code: 1 }"
        );
        assert_eq!(
            (serde_json::to_value(&wallet).unwrap(), counts(&inv)),
            before
        );
        assert!(tracker.modified_backpack.stackable_items.is_empty());

        // One of a material short, gold plentiful → the economy 400 for a material,
        // and the gold is NOT taken either (all or nothing).
        let mut wallet = purse(1_000_000);
        let mut inv = enchanter_inventory(item_id, madness_battleaxe(None), Some(MAT_4));
        let before = (serde_json::to_value(&wallet).unwrap(), counts(&inv));
        let mut tracker = InventoryChangeTracker::default();
        let err = charge_enchant_inputs(
            0,
            uuid(MAGICKA_DAMAGE_T10),
            deploy_enchanting(),
            &mut wallet,
            &mut inv,
            &mut tracker,
            false,
        )
        .expect_err("one material short");
        assert_eq!(
            err.to_string(),
            "BladeApiError { http_status_code: 400, service_id: 9001, error_code: 4 }"
        );
        assert_eq!(
            (serde_json::to_value(&wallet).unwrap(), counts(&inv)),
            before
        );
        assert!(tracker.modified_backpack.stackable_items.is_empty());

        // Control: exactly the price is enough — the refusal above is the price.
        let mut wallet = purse(RETAIL_MAGICKA_T10_GOLD);
        let mut inv = enchanter_inventory(item_id, madness_battleaxe(None), None);
        charge_enchant_inputs(
            0,
            uuid(MAGICKA_DAMAGE_T10),
            deploy_enchanting(),
            &mut wallet,
            &mut inv,
            &mut InventoryChangeTracker::default(),
            false,
        )
        .expect("exactly affordable");
        assert_eq!(wallet.balance(GOLD), 0);
    }

    // ── #226: `gemsPayment: true` — spend gems on the missing inputs ──────────
    //
    // The client restarted after every gem-paid enchant that was short of a
    // material: the server answered 400 9001/4 (prod, 2026-09-25 20:05:58 and
    // 20:27:43). Retail answered 200, used what the player held and billed the
    // shortfall in gems. The two retail gem-paid starts below are replayed from
    // the 2026-06-07 snapshot, balances and stacks exactly as captured.

    /// `Enchant.Recipe.ShieldStaminaDamageT10`: 35 000 gold, 82 Honeycomb, 1
    /// Legendary + 2 Elder + 4 Grand soul gems.
    const SHIELD_STAMINA_T10: &str = "a4dfdf4f-cf18-4be5-b706-91aadb0c1bea";
    const HONEYCOMB: &str = "7116a2a8-ac2d-4cd9-8b7c-b80c397d3f50";
    /// `Enchant.Recipe.FrostDamageT10` — the reporter's case: 99 Frost Salts.
    const FROST_DAMAGE_T10: &str = "441ac895-b30f-46c0-9346-bd77bd267f6d";
    const FROST_SALTS: &str = "05b4dd6b-796f-4088-a772-0e33ea3db976";

    fn yaskrava(
        gold: u64,
        gems: u64,
        stacks: &[(&str, u64)],
    ) -> (CompleteWallet, CompleteInventory) {
        let mut w = CompleteWallet::default();
        w.credit(GOLD, gold);
        w.credit(GEMS, gems);
        let mut inv = enchanter_inventory(Uuid::new_v4(), madness_battleaxe(None), None);
        inv.backpack.stackable_items = Default::default();
        for (t, n) in stacks {
            inv.backpack.stackable_items.add(uuid(t), *n);
        }
        (w, inv)
    }

    /// The `inventory` + `wallet` a start answers with, as retail would list them.
    fn diff_of(
        inv: &CompleteInventory,
        tracker: &InventoryChangeTracker,
    ) -> (Vec<(String, u64)>, Vec<String>) {
        let diff = serde_json::to_value(inv.generate_client_update(tracker)).unwrap();
        let bp = &diff["backpack"];
        let mut listed: Vec<(String, u64)> = bp["stackableItems"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|s| {
                        (
                            s["itemTemplateId"].as_str().unwrap().to_string(),
                            s["count"].as_u64().unwrap(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        listed.sort();
        let mut removed: Vec<String> = bp["removedStackableItems"]
            .as_array()
            .map(|a| a.iter().map(|v| v.as_str().unwrap().to_string()).collect())
            .unwrap_or_default();
        removed.sort();
        (listed, removed)
    }

    fn sorted(pairs: &[(&str, u64)]) -> Vec<(String, u64)> {
        let mut v: Vec<_> = pairs.iter().map(|(t, n)| (t.to_string(), *n)).collect();
        v.sort();
        v
    }

    #[test]
    fn a_gem_paid_enchant_replays_retail_capture_59598() {
        // Before: gold 26 533 (8 467 short), gems 14 897 (the 59596 finish).
        let (mut w, mut inv) = yaskrava(
            26_533,
            14_897,
            &[
                (MAT_4, 8),
                (MAT_2, 5_013),
                (MAT_1, 1_297),
                (HONEYCOMB, 7_111),
            ],
        );
        let mut tracker = InventoryChangeTracker::default();
        charge_enchant_inputs(
            0,
            uuid(SHIELD_STAMINA_T10),
            deploy_enchanting(),
            &mut w,
            &mut inv,
            &mut tracker,
            true,
        )
        .expect("retail answered 200");
        // Retail's response: gold 0, gems 14 769, and these four stacks.
        assert_eq!((w.balance(GOLD), w.balance(GEMS)), (0, 14_769));
        let (listed, removed) = diff_of(&inv, &tracker);
        assert_eq!(
            listed,
            sorted(&[
                (MAT_4, 4),
                (MAT_2, 5_011),
                (MAT_1, 1_296),
                (HONEYCOMB, 7_029)
            ])
        );
        assert!(removed.is_empty());
        // Retail listed gold at 0 rather than dropping it; so does our wallet.
        let wire = serde_json::to_value(&w).unwrap();
        assert!(
            wire.as_array()
                .unwrap()
                .iter()
                .any(|e| e["currencyId"] == GOLD.to_string() && e["balance"] == 0),
            "{wire}"
        );
    }

    #[test]
    fn a_gem_paid_enchant_replays_retail_capture_59601() {
        // Before: gold 0 (35 000 short), gems 14 739 (the 59600 finish), 4 Grand soul gems.
        let (mut w, mut inv) = yaskrava(
            0,
            14_739,
            &[
                (MAT_4, 4),
                (MAT_2, 5_011),
                (MAT_1, 1_296),
                (HONEYCOMB, 7_029),
            ],
        );
        let mut tracker = InventoryChangeTracker::default();
        charge_enchant_inputs(
            0,
            uuid(SHIELD_STAMINA_T10),
            deploy_enchanting(),
            &mut w,
            &mut inv,
            &mut tracker,
            true,
        )
        .expect("retail answered 200");
        assert_eq!((w.balance(GOLD), w.balance(GEMS)), (0, 14_214));
        let (listed, removed) = diff_of(&inv, &tracker);
        assert_eq!(
            listed,
            sorted(&[(MAT_2, 5_009), (MAT_1, 1_295), (HONEYCOMB, 6_947)])
        );
        assert_eq!(
            removed,
            vec![MAT_4.to_string()],
            "retail: removedStackableItems [68d7941e]"
        );
    }

    /// The reporter's case: plenty of gold, SHORT of Frost Salts, `gemsPayment: true`.
    /// Before the fix this was the 400 9001/4 the client restarted on.
    #[test]
    fn a_gem_paid_enchant_short_of_frost_salts_starts_and_buys_the_rest() {
        let held = [(FROST_SALTS, 40), (MAT_1, 3), (MAT_2, 9), (MAT_4, 10)];
        let (mut w, mut inv) = yaskrava(15_503_434, 61_303, &held);
        let mut tracker = InventoryChangeTracker::default();
        charge_enchant_inputs(
            0,
            uuid(FROST_DAMAGE_T10),
            deploy_enchanting(),
            &mut w,
            &mut inv,
            &mut tracker,
            true,
        )
        .expect("gems buy the 59 missing Frost Salts");
        // 59 salts × 5 gems (IngredientValueTable), everything else from stock.
        assert_eq!(w.balance(GEMS), 61_303 - 59 * 5);
        assert_eq!(w.balance(GOLD), 15_503_434 - 42_000);
        let (listed, removed) = diff_of(&inv, &tracker);
        assert_eq!(listed, sorted(&[(MAT_1, 2), (MAT_2, 7), (MAT_4, 6)]));
        assert_eq!(
            removed,
            vec![FROST_SALTS.to_string()],
            "the held salts are all used"
        );

        // Control: the same player WITHOUT gemsPayment is still refused, and it is
        // the material refusal — so the case above is the shortfall path.
        let (mut w, mut inv) = yaskrava(15_503_434, 61_303, &held);
        let err = charge_enchant_inputs(
            0,
            uuid(FROST_DAMAGE_T10),
            deploy_enchanting(),
            &mut w,
            &mut inv,
            &mut InventoryChangeTracker::default(),
            false,
        )
        .expect_err("short of salts, no gems offered");
        assert_eq!(
            err.to_string(),
            "BladeApiError { http_status_code: 400, service_id: 9001, error_code: 4 }"
        );
        assert_eq!(w.balance(GEMS), 61_303);
    }

    #[test]
    fn a_gem_paid_enchant_without_the_gems_is_refused_and_nothing_moves() {
        let held = [(FROST_SALTS, 40), (MAT_1, 3), (MAT_2, 9), (MAT_4, 10)];
        let (mut w, mut inv) = yaskrava(100_000, 59 * 5 - 1, &held);
        let before = (serde_json::to_value(&w).unwrap(), counts(&inv));
        let mut tracker = InventoryChangeTracker::default();
        let err = charge_enchant_inputs(
            0,
            uuid(FROST_DAMAGE_T10),
            deploy_enchanting(),
            &mut w,
            &mut inv,
            &mut tracker,
            true,
        )
        .expect_err("one gem short");
        assert_eq!(
            err.to_string(),
            "BladeApiError { http_status_code: 400, service_id: 9001, error_code: 1 }"
        );
        assert_eq!((serde_json::to_value(&w).unwrap(), counts(&inv)), before);
        assert!(tracker.modified_backpack.stackable_items.is_empty());
    }

    /// `gemsPayment: true` with everything in hand costs no gems — identical to a
    /// normal start (retail's client sends the flag only when something is short,
    /// but a stale client view must not be billed for nothing).
    #[test]
    fn a_gem_paid_enchant_with_everything_held_charges_no_gems() {
        for gems_payment in [false, true] {
            let mut wallet = purse(50_000);
            let mut inv = enchanter_inventory(Uuid::new_v4(), madness_battleaxe(None), None);
            charge_enchant_inputs(
                0,
                uuid(MAGICKA_DAMAGE_T10),
                deploy_enchanting(),
                &mut wallet,
                &mut inv,
                &mut InventoryChangeTracker::default(),
                gems_payment,
            )
            .expect("affordable");
            assert_eq!(wallet.balance(GEMS), 500, "gemsPayment={gems_payment}");
            assert_eq!(wallet.balance(GOLD), 50_000 - RETAIL_MAGICKA_T10_GOLD);
            assert_eq!(
                counts(&inv),
                stacks(&[(MAT_99, 51), (MAT_2, 8), (BYSTANDER, 7)])
            );
        }
    }

    #[test]
    fn a_temper_and_an_unlisted_enchant_charge_nothing() {
        let item_id = Uuid::new_v4();
        for (tempering_level, recipe) in [(10, uuid(MAGICKA_DAMAGE_T10)), (0, ANY_RECIPE)] {
            let mut wallet = purse(50_000);
            let mut inv = enchanter_inventory(item_id, madness_battleaxe(None), None);
            let before = (serde_json::to_value(&wallet).unwrap(), counts(&inv));
            let mut tracker = InventoryChangeTracker::default();
            let charged = charge_enchant_inputs(
                tempering_level,
                recipe,
                deploy_enchanting(),
                &mut wallet,
                &mut inv,
                &mut tracker,
                false,
            )
            .expect("never refused");
            assert!(charged.is_empty(), "temper {tempering_level} / {recipe}");
            assert_eq!(
                (serde_json::to_value(&wallet).unwrap(), counts(&inv)),
                before
            );
        }
        // Control: the fallback case really is absent from the table, and the charged
        // case really is present — otherwise the loop above proves nothing.
        assert!(!deploy_enchanting().recipes.contains_key(&ANY_RECIPE));
        assert!(
            !deploy_enchanting().recipes[&uuid(MAGICKA_DAMAGE_T10)]
                .inputs
                .is_empty()
        );
    }

    /// Every one of the 202 recipes has a gold input and at least one material, so no
    /// recipe the client offers can start for free once the table is deployed.
    #[test]
    fn every_enchant_recipe_costs_gold_and_materials() {
        let e = deploy_enchanting();
        assert_eq!(e.recipes.len(), 202);
        for (id, r) in &e.recipes {
            let gold = r.inputs.iter().filter(|i| i.template_id == GOLD).count();
            let mats = r
                .inputs
                .iter()
                .filter(|i| !blades_lib::economy::is_currency(i.template_id))
                .count();
            assert_eq!(gold, 1, "{id}: exactly one gold line");
            assert!(mats >= 2, "{id}: soul gem + at least one material");
            assert!(r.inputs.iter().all(|i| i.quantity > 0), "{id}");
        }
    }

    /// The handlers' own start/finish bodies, against a real Postgres. They SKIP
    /// without TEST_DATABASE_URL (CI provides one) rather than failing.
    mod enchant_payment_db {
        use super::*;
        use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};

        const SCHEMA: &str = "CREATE TABLE characters ( \
             id UUID PRIMARY KEY, \
             user_id UUID NOT NULL, \
             character JSONB NOT NULL, \
             data JSONB NOT NULL, \
             inventory JSONB NOT NULL, \
             wallet JSONB NOT NULL, \
             town JSONB, \
             server_state JSONB NOT NULL, \
             source_alt_uuid UUID)";

        async fn fixture() -> Option<AsyncPgConnection> {
            let url = std::env::var("TEST_DATABASE_URL").ok()?;
            let mut conn = AsyncPgConnection::establish(&url)
                .await
                .expect("TEST_DATABASE_URL is set but unreachable");
            conn.begin_test_transaction()
                .await
                .expect("test transaction");
            let schema = format!("t{}", Uuid::new_v4().simple());
            diesel::sql_query(format!("CREATE SCHEMA {schema}"))
                .execute(&mut conn)
                .await
                .unwrap();
            diesel::sql_query(format!("SET LOCAL search_path TO {schema}"))
                .execute(&mut conn)
                .await
                .unwrap();
            diesel::sql_query(SCHEMA).execute(&mut conn).await.unwrap();
            Some(conn)
        }

        macro_rules! db {
            () => {
                match fixture().await {
                    Some(c) => c,
                    None => {
                        eprintln!("SKIP: TEST_DATABASE_URL unset — enchant payment NOT verified");
                        return;
                    }
                }
            };
        }

        struct Seeded {
            character_id: Uuid,
            user_id: Uuid,
            item_id: Uuid,
        }

        async fn seed(conn: &mut AsyncPgConnection, gold: u64) -> Seeded {
            seed_short(conn, gold, None).await
        }

        async fn seed_short(
            conn: &mut AsyncPgConnection,
            gold: u64,
            short_by_one: Option<&str>,
        ) -> Seeded {
            let (character_id, user_id, item_id) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
            let inv = enchanter_inventory(item_id, madness_battleaxe(Some(2)), short_by_one);
            diesel::sql_query(
                "INSERT INTO characters (id, user_id, character, data, inventory, wallet, town, server_state) \
                 VALUES ($1, $2, $3::jsonb, '{}'::jsonb, $4::jsonb, $5::jsonb, NULL, '{}'::jsonb)",
            )
            .bind::<diesel::sql_types::Uuid, _>(character_id)
            .bind::<diesel::sql_types::Uuid, _>(user_id)
            .bind::<diesel::sql_types::Text, _>(
                serde_json::to_string(&blades_lib::user_data::CompleteCharacter::default()).unwrap(),
            )
            .bind::<diesel::sql_types::Text, _>(serde_json::to_string(&inv).unwrap())
            .bind::<diesel::sql_types::Text, _>(serde_json::to_string(&purse(gold)).unwrap())
            .execute(conn)
            .await
            .unwrap();
            Seeded {
                character_id,
                user_id,
                item_id,
            }
        }

        fn request(item_id: Uuid, tempering_level: u64) -> CreateCraftRequest {
            request_paying(item_id, tempering_level, false)
        }

        /// The body the client sends — retail's exact key set (captures 59598/59601).
        fn request_paying(
            item_id: Uuid,
            tempering_level: u64,
            gems_payment: bool,
        ) -> CreateCraftRequest {
            serde_json::from_value(serde_json::json!({
                "recipeId": MAGICKA_DAMAGE_T10,
                "itemId": item_id,
                "buildingId": "561e3e1f-d941-40e2-899d-d11f125cd9ef",
                "temperingLevel": tempering_level,
                "gemsPayment": gems_payment,
                "batchSize": 1
            }))
            .unwrap()
        }

        /// Tracker #504 (HauDrauf, 2026-11-13: "schon ein paar mal die gleichen
        /// Kombination"): crafting the Ebony Faerite Ring 60 times for ONE character
        /// through the live start path must give 60 independently rolled GRADING sets,
        /// not a sequence that repeats per character, recipe or day. With 34 ring
        /// properties a three-property ring has thousands of outcomes, so even a
        /// handful of exact repeats in 60 would mean the roll is not fresh.
        #[tokio::test]
        async fn ring_crafts_for_one_character_roll_fresh_grading_each_time() {
            const EBONY_FAERITE_RING_RECIPE: &str = "f678c878-ca9e-41b0-83b2-5dc9cab7d1be";
            let mut conn = db!();
            let sd = static_data_from_deploy();
            let rd = repair_data_from_deploy();
            let s = seed(&mut conn, 10_000_000).await;
            // The ring's forge inputs (APK `Recipe._inputs`), enough for every craft.
            let mut inv = enchanter_inventory(s.item_id, madness_battleaxe(Some(2)), None);
            for t in [
                "75112030-b248-49b0-9c70-0da8dea150d1",
                "ab97efe1-bae9-4d16-8fd9-e05bad9ecb95",
                "70f2c013-813e-4f63-8b29-7a54a13b5e58",
            ] {
                inv.backpack.stackable_items.add(uuid(t), 1_000);
            }
            diesel::sql_query("UPDATE characters SET inventory = $1::jsonb WHERE id = $2")
                .bind::<diesel::sql_types::Text, _>(serde_json::to_string(&inv).unwrap())
                .bind::<diesel::sql_types::Uuid, _>(s.character_id)
                .execute(&mut conn)
                .await
                .unwrap();
            let n = 60;
            for _ in 0..n {
                let req: CreateCraftRequest = serde_json::from_value(serde_json::json!({
                    "recipeId": EBONY_FAERITE_RING_RECIPE,
                    "buildingId": "561e3e1f-d941-40e2-899d-d11f125cd9ef",
                    "temperingLevel": 0,
                    "gemsPayment": false,
                    "batchSize": 1
                }))
                .unwrap();
                start_craft(
                    &mut conn,
                    &sd,
                    rd,
                    deploy_items(),
                    s.user_id,
                    s.character_id,
                    req,
                )
                .await
                .expect("ring craft starts");
            }
            let row = stored(&mut conn, &s).await;
            let jobs = &row.server_state.0.craft_jobs;
            assert_eq!(jobs.len(), n);
            let mut sets = std::collections::HashSet::new();
            for job in jobs {
                let item = serde_json::from_value::<RewardItem>(job.results["items"][0].clone())
                    .expect("reward item")
                    .item;
                assert_eq!(
                    item.item_template_id,
                    uuid("240eb001-fe3e-4899-b0cc-dd87cb8a72b6")
                );
                let mut g: Vec<(Uuid, u64)> = item
                    .properties
                    .grading
                    .iter()
                    .map(|p| (p.id, p.tier))
                    .collect();
                assert!(!g.is_empty(), "a crafted ring is graded");
                g.sort();
                sets.insert(g);
            }
            eprintln!(
                "#504: {} distinct GRADING sets in {n} ring crafts",
                sets.len()
            );
            assert!(
                sets.len() >= n - 3,
                "only {} distinct GRADING sets in {n} crafts: the roll repeats",
                sets.len()
            );
        }

        /// Tracker #940 (Dagmar, 2026-12-27): "enchanting the Hero's Helm makes it
        /// show as an Iron Helm with the same enchant, over and over; the Blade turns
        /// into a Dragonbone dagger with shock and fire secondaries." Those are
        /// exactly the captured retail jobs `recipes.json` files under the two
        /// enchant recipes, which the plain-craft path minted for an enchant that
        /// arrived without `itemId`. That path is closed for every item-mod recipe.
        const FORTIFY_HEALTH_T10: &str = "5d89180f-b4fc-4e57-b440-c9d018a4f55f";
        const FROST_DAMAGE_T10: &str = "441ac895-b30f-46c0-9346-bd77bd267f6d";

        #[test]
        fn report_940_the_captured_jobs_are_the_reported_items() {
            let sd = static_data_from_deploy();
            let item = |recipe: &str| {
                let r = &sd.recipes[&uuid(recipe)].results["items"][0];
                (
                    r["itemTemplateId"].as_str().unwrap().to_string(),
                    r["properties"]["ENCHANTING"].as_array().unwrap().len(),
                )
            };
            // Iron Helmet, Fortify Health + one secondary.
            assert_eq!(
                item(FORTIFY_HEALTH_T10),
                ("167ce4ec-a043-48ae-bd9c-037ad90f15b4".to_string(), 2)
            );
            // Dragonbone Dagger, Frost Damage + two secondaries.
            assert_eq!(
                item(FROST_DAMAGE_T10),
                ("03b1e366-3d2a-48b8-99f2-f06be005e207".to_string(), 3)
            );
        }

        #[test]
        fn every_enchant_and_temper_recipe_is_an_item_mod_recipe() {
            let sd = static_data_from_deploy();
            let is_mod = |id: Uuid| {
                is_item_mod_recipe(id, sd.recipes.get(&id), sd.item_mod_recipes.get(&id), &sd)
            };
            for id in sd.enchanting.recipes.keys() {
                assert!(is_mod(*id), "enchant recipe {id}");
            }
            for id in sd.item_mod_recipes.keys() {
                assert!(is_mod(*id), "captured mod recipe {id}");
            }
            let mod_types = [item_mod_crafting_type(0), item_mod_crafting_type(1)];
            let mut captured_mod_jobs = 0;
            for (id, r) in &sd.recipes {
                if mod_types.contains(&r.crafting_type_id) {
                    captured_mod_jobs += 1;
                    assert!(is_mod(*id), "captured enchant/temper job {id}");
                } else {
                    assert!(!is_mod(*id), "plain recipe {id} must stay craftable");
                }
            }
            assert!(captured_mod_jobs >= 20, "{captured_mod_jobs}");
            // A forge craft is not one.
            assert!(!is_mod(uuid("f678c878-ca9e-41b0-83b2-5dc9cab7d1be")));
        }

        #[tokio::test]
        async fn report_940_an_enchant_without_item_id_mints_nothing() {
            let mut conn = db!();
            let sd = static_data_from_deploy();
            let rd = repair_data_from_deploy();
            let s = seed(&mut conn, 10_000_000).await;
            let before = stored(&mut conn, &s).await;
            for recipe in [FORTIFY_HEALTH_T10, FROST_DAMAGE_T10, MAGICKA_DAMAGE_T10] {
                // The client's body when its selected item has no instance id:
                // `itemId` is left out (CraftRecipeRequest.Setup adds it only when
                // non-empty).
                let req: CreateCraftRequest = serde_json::from_value(serde_json::json!({
                    "recipeId": recipe,
                    "buildingId": "561e3e1f-d941-40e2-899d-d11f125cd9ef",
                    "temperingLevel": 0,
                    "gemsPayment": false,
                    "batchSize": 1
                }))
                .unwrap();
                let err = start_craft(
                    &mut conn,
                    &sd,
                    rd,
                    deploy_items(),
                    s.user_id,
                    s.character_id,
                    req,
                )
                .await
                .err()
                .unwrap_or_else(|| panic!("{recipe}: an enchant with no item was accepted"));
                assert_eq!(
                    actix_web::ResponseError::status_code(&err),
                    StatusCode::BAD_REQUEST,
                    "{recipe}"
                );
            }
            let after = stored(&mut conn, &s).await;
            assert!(
                after.server_state.0.craft_jobs.is_empty(),
                "no job was filed"
            );
            assert_eq!(gold_of(&after), gold_of(&before), "nothing was charged");
            let held = |e: &CharacterDbEntryEconomy| {
                let b = &e.inventory.0.backpack;
                let mut items: Vec<String> = b
                    .items
                    .0
                    .iter()
                    .map(|(id, i)| format!("{id} {}", serde_json::to_string(i).unwrap()))
                    .collect();
                items.sort();
                let stacks: std::collections::BTreeMap<Uuid, u64> =
                    b.stackable_items.counts().collect();
                (items, stacks)
            };
            assert_eq!(held(&after), held(&before), "the backpack is untouched");
        }

        async fn stored(conn: &mut AsyncPgConnection, s: &Seeded) -> CharacterDbEntryEconomy {
            load_owned(conn, s.character_id, s.user_id)
                .await
                .expect("row")
        }

        fn gold_of(e: &CharacterDbEntryEconomy) -> u64 {
            e.wallet.0.balance(GOLD)
        }

        /// Tracker #415 (d17) end to end: the pity counter is read from and written
        /// to the character's stored `server_state`, so it survives a restart. An
        /// arcane-2 battleaxe with 95 misses on record gets both Ravages on its next
        /// enchant and the stored counter clears; the other class is untouched.
        #[tokio::test]
        async fn the_pity_counter_lives_in_server_state_and_forces_the_pair() {
            use crate::enchant_pity::{RAVAGE_MAGICKA, RAVAGE_STAMINA, has_double_ravage};
            let mut conn = db!();
            let sd = static_data_from_deploy();
            let rd = repair_data_from_deploy();
            let s = seed(&mut conn, 1_000_000).await;
            diesel::sql_query(
                "UPDATE characters SET server_state = \
                 '{\"enchantPityMisses\": {\"arcane2\": 95, \"normal\": 7}}'::jsonb WHERE id = $1",
            )
            .bind::<diesel::sql_types::Uuid, _>(s.character_id)
            .execute(&mut conn)
            .await
            .unwrap();

            start_craft(
                &mut conn,
                &sd,
                rd,
                deploy_items(),
                s.user_id,
                s.character_id,
                request(s.item_id, 0),
            )
            .await
            .expect("enchant starts");
            let row = stored(&mut conn, &s).await;
            let job = &row.server_state.0.craft_jobs[0];
            let item = serde_json::from_value::<RewardItem>(job.results["items"][0].clone())
                .unwrap()
                .item;
            let ids: Vec<Uuid> = item.properties.enchanting.iter().map(|p| p.id).collect();
            assert!(
                has_double_ravage(&item.properties.enchanting),
                "95 misses on record: the pair is due ({ids:?})"
            );
            assert!(ids.contains(&RAVAGE_MAGICKA) && ids.contains(&RAVAGE_STAMINA));
            assert_eq!(
                row.server_state.0.enchant_pity_misses,
                [("normal".to_string(), 7)].into(),
                "arcane2 cleared, the other class untouched"
            );
            // #513 (2026-12-10): Arcane II weapons are on a rotating 50..=55 counter.
            // The character had no drawn point, drew one (draw 1), was already past it
            // with 95 kept misses, so the pair was forced and the next point drawn.
            let d = row.server_state.0.enchant_pity_draws["arcane2"];
            assert_eq!(d.draws, 2, "{d:?}");
            assert!((50..=55).contains(&d.at), "{d:?}");
        }

        /// Starts an enchant on the seeded item, then makes the item in the smithy an
        /// artifact (Ebony Mail), as if the player had put their artifact in. Returns
        /// the job id.
        async fn artifact_in_the_smithy(conn: &mut AsyncPgConnection, s: &Seeded) -> Uuid {
            let sd = static_data_from_deploy();
            let rd = repair_data_from_deploy();
            start_craft(conn, &sd, rd, deploy_items(), s.user_id, s.character_id, request(s.item_id, 0))
                .await
                .expect("enchant starts");
            let mut row = stored(conn, s).await;
            let job = &mut row.server_state.0.craft_jobs[0];
            job.results["items"][0]["itemTemplateId"] = serde_json::json!(EBONY_MAIL_705.to_string());
            let craft_id = job.id;
            diesel::sql_query("UPDATE characters SET server_state = $1::jsonb WHERE id = $2")
                .bind::<diesel::sql_types::Text, _>(serde_json::to_string(&row.server_state.0).unwrap())
                .bind::<diesel::sql_types::Uuid, _>(s.character_id)
                .execute(conn)
                .await
                .unwrap();
            craft_id
        }

        async fn give_backpack_copy(conn: &mut AsyncPgConnection, s: &Seeded, id: Uuid) {
            let mut inv = stored(conn, s).await.inventory.0;
            let mut copy = madness_battleaxe(Some(2));
            copy.item_template_id = EBONY_MAIL_705;
            inv.backpack.items.0.insert(id, copy);
            diesel::sql_query("UPDATE characters SET inventory = $1::jsonb WHERE id = $2")
                .bind::<diesel::sql_types::Text, _>(serde_json::to_string(&inv).unwrap())
                .bind::<diesel::sql_types::Uuid, _>(s.character_id)
                .execute(conn)
                .await
                .unwrap();
        }

        const EBONY_MAIL_705: Uuid = Uuid::from_u128(0xdef810af_e9f5_4e23_9247_1edf391d82e1);

        /// #705 review, scenario A (five such characters on prod): a character holding
        /// two Ebony Mails enchants one. Collecting must hand it back; the artifact
        /// rule only stops NEW copies, never the player's own item.
        #[tokio::test]
        async fn collecting_a_modded_artifact_returns_it_when_another_copy_is_held() {
            let mut conn = db!();
            let sd = static_data_from_deploy();
            let rd = repair_data_from_deploy();
            let s = seed(&mut conn, 100_000).await;
            let craft_id = artifact_in_the_smithy(&mut conn, &s).await;
            give_backpack_copy(&mut conn, &s, Uuid::new_v4()).await;

            let fin = collect_craft(&mut conn, &sd, rd, None, s.user_id, s.character_id, craft_id, false)
                .await
                .expect("finish");
            assert_eq!(fin.reward.items.len(), 1);
            let row = stored(&mut conn, &s).await;
            let mails = row
                .inventory
                .0
                .backpack
                .items
                .0
                .values()
                .filter(|i| i.item_template_id == EBONY_MAIL_705)
                .count();
            assert_eq!(mails, 2, "the enchanted copy came back; nothing was deleted");
            assert!(row.inventory.0.backpack.items.0.contains_key(&fin.reward.items[0].id));
        }

        /// #705 review, scenario B: a one-copy player's artifact is in the smithy. It
        /// still counts as held, so a grant in the meantime (store chest, daily chest,
        /// gift) does not hand out a fresh copy, and the collect then returns theirs.
        #[tokio::test]
        async fn an_artifact_in_the_smithy_counts_as_held_and_comes_back() {
            let mut conn = db!();
            let sd = static_data_from_deploy();
            let rd = repair_data_from_deploy();
            let s = seed(&mut conn, 100_000).await;
            let craft_id = artifact_in_the_smithy(&mut conn, &s).await;

            let row = stored(&mut conn, &s).await;
            assert!(
                !row.inventory.0.item_templates().contains(&EBONY_MAIL_705),
                "control: the backpack alone does not show it"
            );
            let held = blades_lib::economy::held_item_templates(&row.inventory.0, &row.server_state.0);
            assert!(held.contains(&EBONY_MAIL_705), "the smithy's item is held");
            let mut gift = RewardGrant {
                items: vec![blades_lib::economy::RewardItem {
                    id: Uuid::new_v4(),
                    item: madness_battleaxe(None),
                }],
                ..Default::default()
            };
            gift.items[0].item.item_template_id = EBONY_MAIL_705;
            assert_eq!(
                blades_lib::economy::strip_duplicate_artifacts(&mut gift, &held),
                vec![EBONY_MAIL_705],
                "a grant while it is in the smithy gives no second copy"
            );

            collect_craft(&mut conn, &sd, rd, None, s.user_id, s.character_id, craft_id, false)
                .await
                .expect("finish");
            let row = stored(&mut conn, &s).await;
            assert!(row.inventory.0.item_templates().contains(&EBONY_MAIL_705), "it came back");
        }

        #[tokio::test]
        async fn start_charges_once_and_neither_finish_charges_again() {
            let mut conn = db!();
            let sd = static_data_from_deploy();
            let rd = repair_data_from_deploy();
            let s = seed(&mut conn, 100_000).await;

            let resp = start_craft(
                &mut conn,
                &sd,
                rd,
                deploy_items(),
                s.user_id,
                s.character_id,
                request(s.item_id, 0),
            )
            .await
            .expect("affordable enchant starts");
            // The response carries the charged wallet and the material diff.
            assert_eq!(resp.wallet.balance(GOLD), 100_000 - RETAIL_MAGICKA_T10_GOLD);
            let inv = serde_json::to_value(&resp.inventory).unwrap();
            let removed = inv["backpack"]["removedStackableItems"]
                .as_array()
                .unwrap()
                .len();
            let listed = inv["backpack"]["stackableItems"].as_array().unwrap().len();
            assert_eq!((listed, removed), (2, 2), "{inv}");
            assert!(
                inv["backpack"]["removedItems"]
                    .as_array()
                    .unwrap()
                    .contains(&serde_json::json!(s.item_id))
            );

            let row = stored(&mut conn, &s).await;
            assert_eq!(gold_of(&row), 100_000 - RETAIL_MAGICKA_T10_GOLD);
            assert_eq!(
                counts(&row.inventory.0),
                stacks(&[(MAT_99, 51), (MAT_2, 8), (BYSTANDER, 7)])
            );
            assert_eq!(row.server_state.0.craft_jobs.len(), 1);
            let craft_id = row.server_state.0.craft_jobs[0].id;

            let fin = collect_craft(
                &mut conn,
                &sd,
                rd,
                None,
                s.user_id,
                s.character_id,
                craft_id,
                false,
            )
            .await
            .expect("first finish");
            assert_eq!(fin.reward.items.len(), 1);
            assert_eq!(fin.reward.items[0].id, s.item_id);
            let row = stored(&mut conn, &s).await;
            assert_eq!(
                gold_of(&row),
                100_000 - RETAIL_MAGICKA_T10_GOLD,
                "finish charges nothing"
            );
            assert_eq!(
                counts(&row.inventory.0),
                stacks(&[(MAT_99, 51), (MAT_2, 8), (BYSTANDER, 7)])
            );
            let enchanted = &row.inventory.0.backpack.items.0[&s.item_id];
            assert_eq!(
                enchanted.properties.enchanting.len(),
                3,
                "arcane 2 = primary + 2"
            );

            let again = collect_craft(
                &mut conn,
                &sd,
                rd,
                None,
                s.user_id,
                s.character_id,
                craft_id,
                false,
            )
            .await;
            assert_eq!(
                again.err().map(|e| e.to_string()).as_deref(),
                Some("BladeApiError { http_status_code: 404, service_id: 20000, error_code: 5 }")
            );
            let row = stored(&mut conn, &s).await;
            assert_eq!(
                gold_of(&row),
                100_000 - RETAIL_MAGICKA_T10_GOLD,
                "a second finish charges nothing"
            );
            assert_eq!(
                counts(&row.inventory.0),
                stacks(&[(MAT_99, 51), (MAT_2, 8), (BYSTANDER, 7)])
            );
        }

        /// Tracker #645 end to end: a brew of 5 "Malign Aversion to Frost" (an APK
        /// Alchemy recipe, 600 s each) starts with retail's 50-minute timer (x the
        /// timer scale), tells the client its batch of 5, and collecting it puts 20 in
        /// the backpack.
        #[tokio::test]
        async fn a_full_brew_collects_twenty_potions_on_the_retail_timer() {
            const MALIGN_AVERSION_TO_FROST: &str = "07e3d4ff-3565-4722-bfad-83d8fedd8480";
            let mut conn = db!();
            let sd = static_data_from_deploy();
            let rd = repair_data_from_deploy();
            let s = seed(&mut conn, 1_000).await;
            // A brew of 5 costs five batch units of the recipe's retail inputs.
            for _ in 0..5 {
                stock_inputs(&mut conn, &s, &[MALIGN_AVERSION_TO_FROST]).await;
            }
            let template =
                blades_lib::features::recipe_outputs::output_for(&uuid(MALIGN_AVERSION_TO_FROST))
                    .unwrap()
                    .output_item_template_id;
            let mut req = plain_request(MALIGN_AVERSION_TO_FROST);
            req.batch_size = 5;
            let before = now_ms();
            let started = start_craft(
                &mut conn,
                &sd,
                rd,
                deploy_items(),
                s.user_id,
                s.character_id,
                req,
            )
            .await
            .expect("the brew starts");
            let after = now_ms();
            assert_eq!(started.craft["batchSize"], 5);
            assert_eq!(
                started.craft["results"]["stackableItems"][template.to_string()],
                20
            );
            let timer = blades_lib::economy::timer_scale::scale_ms(600 * 5 * 1000);
            let completed = started.craft["completedAt"].as_i64().unwrap();
            assert!(
                (before + timer..=after + timer).contains(&completed),
                "brew time is 5 x 600 s, not 20 x: {} vs {timer}",
                completed - before
            );
            let had = stored(&mut conn, &s)
                .await
                .inventory
                .0
                .backpack
                .stackable_items
                .counts()
                .find(|(t, _)| *t == template)
                .map_or(0, |(_, n)| n);
            let craft_id: Uuid = started.craft["id"].as_str().unwrap().parse().unwrap();
            let fin = collect_craft(
                &mut conn,
                &sd,
                rd,
                None,
                s.user_id,
                s.character_id,
                craft_id,
                false,
            )
            .await
            .expect("collect");
            assert_eq!(fin.reward.stackable_items[&template], 20);
            let has = stored(&mut conn, &s)
                .await
                .inventory
                .0
                .backpack
                .stackable_items
                .counts()
                .find(|(t, _)| *t == template)
                .map_or(0, |(_, n)| n);
            assert_eq!(has, had + 20);
        }

        /// A plain craft body for an APK-output recipe (no itemId).
        fn plain_request(recipe_id: &str) -> CreateCraftRequest {
            serde_json::from_value(serde_json::json!({
                "recipeId": recipe_id,
                "buildingId": "561e3e1f-d941-40e2-899d-d11f125cd9ef",
                "temperingLevel": 0,
                "gemsPayment": false,
                "batchSize": 1
            }))
            .unwrap()
        }

        fn result_item_id(craft_wire: &Value) -> Uuid {
            craft_wire["results"]["items"][0]["id"]
                .as_str()
                .and_then(|s| s.parse().ok())
                .unwrap_or_else(|| panic!("an instanced result: {craft_wire}"))
        }

        /// Report #229, end to end through the handlers' own bodies: craft a Dragonscale
        /// Helmet, then a Dragonscale Armor. Both recipes resolve only through the APK
        /// output table, which minted every result from a nil job id — so both carried
        /// `00000000-0000-8000-8000-000000000000`, the second collect REPLACED the
        /// helmet in the id-keyed backpack, and "enchanting the helmet" then rolled onto
        /// the cuirass.
        #[tokio::test]
        async fn two_apk_output_crafts_get_distinct_ids_and_neither_replaces_the_other() {
            let mut conn = db!();
            let sd = static_data_from_deploy();
            let rd = repair_data_from_deploy();
            let s = seed(&mut conn, 0).await;
            // Forge crafts are paid now: stock exactly what the two recipes cost.
            stock_inputs(
                &mut conn,
                &s,
                &[DRAGONSCALE_HELMET_RECIPE, DRAGONSCALE_ARMOR_RECIPE],
            )
            .await;
            // Precondition: both recipes really take the APK-output path (not a captured
            // recipe, not a smith craftable) — otherwise this proves nothing.
            for r in [DRAGONSCALE_HELMET_RECIPE, DRAGONSCALE_ARMOR_RECIPE] {
                let id = uuid(r);
                assert!(
                    !sd.recipes.contains_key(&id) && sd.smith_craftables.resolve(&id).is_none(),
                    "{r}"
                );
                assert!(
                    blades_lib::features::recipe_outputs::output_for(&id).is_some(),
                    "{r}"
                );
            }

            let mut crafted = Vec::new();
            for (recipe, template) in [
                (DRAGONSCALE_HELMET_RECIPE, DRAGONSCALE_HELMET),
                (DRAGONSCALE_ARMOR_RECIPE, DRAGONSCALE_ARMOR),
            ] {
                let started = start_craft(
                    &mut conn,
                    &sd,
                    rd,
                    deploy_items(),
                    s.user_id,
                    s.character_id,
                    plain_request(recipe),
                )
                .await
                .expect("APK-output craft starts");
                let minted = result_item_id(&started.craft);
                assert_eq!(
                    started.craft["results"]["items"][0]["itemTemplateId"],
                    template
                );
                let craft_id: Uuid = started.craft["id"].as_str().unwrap().parse().unwrap();
                let fin = collect_craft(
                    &mut conn,
                    &sd,
                    rd,
                    None,
                    s.user_id,
                    s.character_id,
                    craft_id,
                    false,
                )
                .await
                .expect("finish");
                assert_eq!(fin.reward.items.len(), 1);
                assert_eq!(
                    fin.reward.items[0].id, minted,
                    "nothing was held at that id: kept as minted"
                );
                crafted.push((minted, template));
            }

            let (helmet_id, armor_id) = (crafted[0].0, crafted[1].0);
            assert_ne!(helmet_id, armor_id, "each craft mints its own item id");
            let row = stored(&mut conn, &s).await;
            let items = &row.inventory.0.backpack.items.0;
            assert_eq!(
                items[&helmet_id].item_template_id,
                uuid(DRAGONSCALE_HELMET),
                "the helmet is still a helmet"
            );
            assert_eq!(items[&armor_id].item_template_id, uuid(DRAGONSCALE_ARMOR));
            assert_eq!(
                items.len(),
                3,
                "the seeded battleaxe + both crafts: {items:?}"
            );
        }

        /// CONTROL for the collision guard: a temper takes its item out of the backpack
        /// at start and hands it back under the SAME id at finish (the client tracks the
        /// item in the smithy by it). The guard must never re-mint that.
        #[tokio::test]
        async fn a_temper_still_returns_the_item_under_its_own_id() {
            let mut conn = db!();
            let sd = static_data_from_deploy();
            let rd = repair_data_from_deploy();
            let s = seed(&mut conn, 0).await;
            start_craft(
                &mut conn,
                &sd,
                rd,
                deploy_items(),
                s.user_id,
                s.character_id,
                request(s.item_id, 10),
            )
            .await
            .expect("temper starts");
            let craft_id = stored(&mut conn, &s).await.server_state.0.craft_jobs[0].id;
            let fin = collect_craft(
                &mut conn,
                &sd,
                rd,
                None,
                s.user_id,
                s.character_id,
                craft_id,
                false,
            )
            .await
            .expect("finish");
            assert_eq!(fin.reward.items[0].id, s.item_id);
            let row = stored(&mut conn, &s).await;
            assert_eq!(
                row.inventory.0.backpack.items.0[&s.item_id].tempering_level,
                10
            );
            assert_eq!(row.inventory.0.backpack.items.0.len(), 1);
        }

        #[tokio::test]
        async fn an_unaffordable_start_leaves_no_job_no_roll_and_no_debit() {
            let mut conn = db!();
            let sd = static_data_from_deploy();
            let rd = repair_data_from_deploy();
            let s = seed(&mut conn, RETAIL_MAGICKA_T10_GOLD - 1).await;
            let before = stored(&mut conn, &s).await;

            let err = start_craft(
                &mut conn,
                &sd,
                rd,
                deploy_items(),
                s.user_id,
                s.character_id,
                request(s.item_id, 0),
            )
            .await
            .err()
            .expect("one gold short is refused");
            assert_eq!(
                err.to_string(),
                "BladeApiError { http_status_code: 400, service_id: 9001, error_code: 1 }"
            );

            let after = stored(&mut conn, &s).await;
            assert_eq!(gold_of(&after), RETAIL_MAGICKA_T10_GOLD - 1);
            assert_eq!(counts(&after.inventory.0), counts(&before.inventory.0));
            assert!(after.server_state.0.craft_jobs.is_empty(), "no job");
            let item = &after.inventory.0.backpack.items.0[&s.item_id];
            assert!(
                item.properties.enchanting.is_empty(),
                "no roll: the item is still in the backpack, unenchanted"
            );
            assert_eq!(
                after.inventory.0.backpack_version,
                before.inventory.0.backpack_version
            );

            // Control: the same character with one more gold starts fine.
            let s2 = seed(&mut conn, RETAIL_MAGICKA_T10_GOLD).await;
            start_craft(
                &mut conn,
                &sd,
                rd,
                deploy_items(),
                s2.user_id,
                s2.character_id,
                request(s2.item_id, 0),
            )
            .await
            .expect("exactly affordable");
            assert_eq!(gold_of(&stored(&mut conn, &s2).await), 0);
        }

        /// #226 end to end: a start short of one Grand soul gem with `gemsPayment:
        /// true` answers 200, bills 16 gems (its IngredientValueTable price) and
        /// leaves a job `/finish` can collect. Without the flag it is still the 400.
        #[tokio::test]
        async fn a_gem_paid_start_short_of_a_material_answers_200_and_bills_gems() {
            let mut conn = db!();
            let sd = static_data_from_deploy();
            let rd = repair_data_from_deploy();

            let refused = seed_short(&mut conn, 100_000, Some(MAT_4)).await;
            let err = start_craft(
                &mut conn,
                &sd,
                rd,
                deploy_items(),
                refused.user_id,
                refused.character_id,
                request(refused.item_id, 0),
            )
            .await
            .err()
            .expect("short, no gems offered");
            assert_eq!(
                err.to_string(),
                "BladeApiError { http_status_code: 400, service_id: 9001, error_code: 4 }"
            );

            let s = seed_short(&mut conn, 100_000, Some(MAT_4)).await;
            let resp = start_craft(
                &mut conn,
                &sd,
                rd,
                deploy_items(),
                s.user_id,
                s.character_id,
                request_paying(s.item_id, 0, true),
            )
            .await
            .expect("gems buy the missing soul gem");
            assert_eq!(resp.wallet.balance(GEMS), 500 - 16);
            assert_eq!(resp.wallet.balance(GOLD), 100_000 - RETAIL_MAGICKA_T10_GOLD);
            let inv = serde_json::to_value(&resp.inventory).unwrap();
            let mut removed: Vec<&str> = inv["backpack"]["removedStackableItems"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            removed.sort();
            assert_eq!(
                removed,
                vec![MAT_4, MAT_1],
                "the 3 held Grand soul gems are used: {inv}"
            );
            assert_eq!(
                resp.craft["craftingTypeId"], "aaef180b-8ee7-474a-a7eb-0156aa5529ba",
                "{}",
                resp.craft
            );

            let row = stored(&mut conn, &s).await;
            assert_eq!(row.wallet.0.balance(GEMS), 500 - 16);
            assert_eq!(row.server_state.0.craft_jobs.len(), 1);
            let craft_id = row.server_state.0.craft_jobs[0].id;
            collect_craft(
                &mut conn,
                &sd,
                rd,
                None,
                s.user_id,
                s.character_id,
                craft_id,
                false,
            )
            .await
            .expect("the gem-paid job is collectable");
            assert_eq!(
                stored(&mut conn, &s).await.wallet.0.balance(GEMS),
                500 - 16,
                "finish bills nothing more"
            );
        }

        /// A temper whose recipe id is not a retail TemperingRecipe (here an enchant
        /// recipe sent with a level) has no table row, so it stays uncharged rather
        /// than refused: refusing would break a temper that works today.
        #[tokio::test]
        async fn a_temper_with_no_tempering_recipe_charges_nothing() {
            let mut conn = db!();
            let sd = static_data_from_deploy();
            let rd = repair_data_from_deploy();
            let s = seed(&mut conn, 100_000).await;
            let before = stored(&mut conn, &s).await;

            start_craft(
                &mut conn,
                &sd,
                rd,
                deploy_items(),
                s.user_id,
                s.character_id,
                request(s.item_id, 10),
            )
            .await
            .expect("temper starts");
            let after = stored(&mut conn, &s).await;
            assert_eq!(gold_of(&after), 100_000);
            assert_eq!(counts(&after.inventory.0), counts(&before.inventory.0));
            assert_eq!(after.server_state.0.craft_jobs.len(), 1);
            let job = &after.server_state.0.craft_jobs[0];
            assert_eq!(job.crafting_type_id, item_mod_crafting_type(10));
            assert_eq!(job.results["items"][0]["temperingLevel"], 10);
        }

        /// The retail TemperingRecipe for [`TEMPER_419_TEMPLATE`], and its level-9
        /// inputs from the client's `TemperingRecipeList` (`_levels[8]._inputs`).
        const TEMPER_419_RECIPE: &str = "15c31327-435a-426f-b3b4-96d39b498c0a";
        const TEMPER_419_L9_GOLD: u64 = 25_003;
        const TEMPER_419_L9_MATERIALS: [(&str, u64); 3] = [
            ("32ef7be4-88aa-4a0b-a198-fa88d484a41d", 3),
            ("70f2c013-813e-4f63-8b29-7a54a13b5e58", 4),
            ("f9181a67-b094-4c37-a145-ced9dfe610d6", 205),
        ];

        fn temper_request(item_id: Uuid, recipe: &str, level: u64) -> CreateCraftRequest {
            serde_json::from_value(serde_json::json!({
                "recipeId": recipe,
                "itemId": item_id,
                "buildingId": "561e3e1f-d941-40e2-899d-d11f125cd9ef",
                "temperingLevel": level,
                "gemsPayment": false,
                "batchSize": 1
            }))
            .unwrap()
        }

        async fn give_temper_419_materials(conn: &mut AsyncPgConnection, s: &Seeded) {
            let mut row = stored(conn, s).await;
            for (t, n) in TEMPER_419_L9_MATERIALS {
                row.inventory.0.backpack.stackable_items.add(uuid(t), n);
            }
            write_back(conn, row).await.unwrap();
        }

        /// The T2 Smithy gate (2026-12-01): a temper on this server took no gold and no
        /// materials. Retail takes the TemperingRecipe's inputs for the target level when
        /// the temper starts; at exactly enough, everything it needs is gone afterwards.
        #[tokio::test]
        async fn a_temper_charges_the_retail_level_inputs() {
            let mut conn = db!();
            let sd = static_data_from_deploy();
            let rd = repair_data_from_deploy();
            let s = seed(&mut conn, TEMPER_419_L9_GOLD).await;
            seed_plus_eight(&mut conn, &s).await;
            give_temper_419_materials(&mut conn, &s).await;
            let before = stored(&mut conn, &s).await;
            for (t, n) in TEMPER_419_L9_MATERIALS {
                assert_eq!(
                    before.inventory.0.backpack.stackable_items.count(uuid(t)),
                    n
                );
            }

            let resp = start_craft(
                &mut conn,
                &sd,
                rd,
                deploy_items(),
                s.user_id,
                s.character_id,
                temper_request(s.item_id, TEMPER_419_RECIPE, 9),
            )
            .await
            .expect("an affordable temper starts");
            assert_eq!(
                resp.wallet.balance(GOLD),
                0,
                "the response carries the charge"
            );
            let after = stored(&mut conn, &s).await;
            assert_eq!(gold_of(&after), 0);
            for (t, _) in TEMPER_419_L9_MATERIALS {
                assert_eq!(
                    after.inventory.0.backpack.stackable_items.count(uuid(t)),
                    0,
                    "{t}"
                );
            }
            assert_eq!(after.server_state.0.craft_jobs.len(), 1);
            assert_eq!(
                after.server_state.0.craft_jobs[0].results["items"][0]["temperingLevel"],
                9
            );
        }

        /// Short by one gold: refused with the economy 400, and nothing changes — the
        /// item is still in the backpack at +8, no material is taken, no job is stored.
        #[tokio::test]
        async fn an_unaffordable_temper_is_refused_and_changes_nothing() {
            let mut conn = db!();
            let sd = static_data_from_deploy();
            let rd = repair_data_from_deploy();
            let s = seed(&mut conn, TEMPER_419_L9_GOLD - 1).await;
            seed_plus_eight(&mut conn, &s).await;
            give_temper_419_materials(&mut conn, &s).await;
            let before = stored(&mut conn, &s).await;

            let err = start_craft(
                &mut conn,
                &sd,
                rd,
                deploy_items(),
                s.user_id,
                s.character_id,
                temper_request(s.item_id, TEMPER_419_RECIPE, 9),
            )
            .await;
            assert!(err.is_err(), "one gold short must be refused");
            let after = stored(&mut conn, &s).await;
            assert_eq!(gold_of(&after), TEMPER_419_L9_GOLD - 1);
            assert_eq!(counts(&after.inventory.0), counts(&before.inventory.0));
            assert_eq!(
                after.inventory.0.backpack.items.0[&s.item_id].tempering_level,
                8
            );
            assert!(after.server_state.0.craft_jobs.is_empty());
        }

        /// The template behind this server's own pre-fix temper captures (343548 /
        /// 343555): a +9 temper came back at 388.125 against a new maximum of 560.
        const TEMPER_419_TEMPLATE: &str = "0e24274c-1f9f-4a75-b724-59237776a6f5";

        /// Put a +8 item of [`TEMPER_419_TEMPLATE`] in the seeded backpack, unworn
        /// (full condition at +8, which is 487.5).
        async fn seed_plus_eight(conn: &mut AsyncPgConnection, s: &Seeded) -> f64 {
            let full_at_8 = repair_data_from_deploy()
                .max_durability(uuid(TEMPER_419_TEMPLATE), 8)
                .expect("template is in item_durability.json");
            let mut row = stored(conn, s).await;
            row.inventory.0.backpack.items.0.insert(
                s.item_id,
                Item {
                    item_template_id: uuid(TEMPER_419_TEMPLATE),
                    tempering_level: 8,
                    durability: full_at_8,
                    grade: None,
                    arcane_tier: None,
                    properties: ItemPropertiesAll::default(),
                },
            );
            write_back(conn, row).await.unwrap();
            full_at_8
        }

        /// Tracker report #419: "Tempering an item completes but the resulting item
        /// requires repair." An unworn +8 item tempered to +9 must come back at the
        /// +9 maximum — in the start response, the stored job, and the backpack after
        /// collecting — exactly as all 13 captured retail temper results do.
        #[tokio::test]
        async fn a_tempered_item_comes_back_at_full_condition_for_its_new_level() {
            let mut conn = db!();
            let sd = static_data_from_deploy();
            let rd = repair_data_from_deploy();
            let s = seed(&mut conn, 0).await;
            let full_at_8 = seed_plus_eight(&mut conn, &s).await;
            let full_at_9 = rd.max_durability(uuid(TEMPER_419_TEMPLATE), 9).unwrap();
            assert!(
                full_at_9 > full_at_8,
                "the ladder climbs: {full_at_8} -> {full_at_9}"
            );

            let resp = start_craft(
                &mut conn,
                &sd,
                rd,
                deploy_items(),
                s.user_id,
                s.character_id,
                request(s.item_id, 9),
            )
            .await
            .expect("temper starts");
            let shown = &resp.craft["results"]["items"][0];
            assert_eq!(shown["temperingLevel"], 9);
            assert_eq!(shown["durability"].as_f64(), Some(full_at_9));

            let craft_id = stored(&mut conn, &s).await.server_state.0.craft_jobs[0].id;
            collect_craft(
                &mut conn,
                &sd,
                rd,
                None,
                s.user_id,
                s.character_id,
                craft_id,
                false,
            )
            .await
            .expect("finish");
            let row = stored(&mut conn, &s).await;
            let item = &row.inventory.0.backpack.items.0[&s.item_id];
            assert_eq!(item.tempering_level, 9);
            assert_eq!(item.durability, full_at_9);
            assert!(
                !rd.needs_repair(item),
                "a fresh temper must not need repair"
            );
        }

        /// A temper started BEFORE the fix stored the item at its old condition.
        /// Collecting it after the deploy must still hand it back whole.
        #[tokio::test]
        async fn a_temper_stored_before_the_fix_still_collects_at_full_condition() {
            let mut conn = db!();
            let sd = static_data_from_deploy();
            let rd = repair_data_from_deploy();
            let s = seed(&mut conn, 0).await;
            let full_at_8 = seed_plus_eight(&mut conn, &s).await;
            let full_at_9 = rd.max_durability(uuid(TEMPER_419_TEMPLATE), 9).unwrap();

            // What the pre-fix server stored: the item pulled out of the backpack,
            // level raised, durability untouched.
            let mut row = stored(&mut conn, &s).await;
            let mut item = row.inventory.0.backpack.items.0.remove(&s.item_id).unwrap();
            item.tempering_level = 9;
            assert_eq!(item.durability, full_at_8);
            let craft_id = Uuid::new_v4();
            row.server_state.0.craft_jobs.push(CraftJob {
                id: craft_id,
                recipe_id: Uuid::new_v4(),
                building_id: Uuid::new_v4(),
                crafting_type_id: item_mod_crafting_type(9),
                completed_at_ms: 0,
                results: serde_json::json!({
                    "items": [RewardItem { id: s.item_id, item }]
                }),
                ..healthy_temper_job()
            });
            write_back(&mut conn, row).await.unwrap();

            collect_craft(
                &mut conn,
                &sd,
                rd,
                None,
                s.user_id,
                s.character_id,
                craft_id,
                false,
            )
            .await
            .expect("finish");
            let row = stored(&mut conn, &s).await;
            assert_eq!(
                row.inventory.0.backpack.items.0[&s.item_id].durability,
                full_at_9
            );
        }

        /// Credit a seeded character with exactly the retail inputs of one batch unit of
        /// each of `recipes` (forge, alchemy or decoration).
        async fn stock_inputs(conn: &mut AsyncPgConnection, s: &Seeded, recipes: &[&str]) {
            let mut row = stored(conn, s).await;
            for r in recipes {
                for (t, q) in blades_lib::features::smithing_inputs::inputs_for(&uuid(r), 1)
                    .or_else(|| blades_lib::features::craft_inputs::inputs_for(&uuid(r), 1))
                    .unwrap()
                {
                    if blades_lib::economy::is_currency(t) {
                        row.wallet.0.credit(t, q);
                    } else {
                        row.inventory.0.backpack.stackable_items.add(t, q);
                    }
                }
            }
            write_back(conn, row).await.unwrap();
        }

        /// Seconds from now until the started job completes, from the wire `completedAt`.
        fn seconds_left(craft_wire: &Value) -> i64 {
            (craft_wire["completedAt"].as_i64().expect("completedAt") - now_ms()) / 1000
        }

        /// Tracker report #423. Gamermaus404 forged Steel Gauntlets (recipe f069258d):
        /// the client's recipe screen shows the APK's `Recipe._duration` (600 s), and the
        /// job the server started was 5 hours — the authored `smith_craftables.json`
        /// approximation (17,999,872 ms) that 132 of its 134 items carry. Prod row:
        /// character 13dca5e5, started 09:28:20, completedAt 14:28:20 UTC.
        #[tokio::test]
        async fn a_forge_craft_takes_the_apk_recipe_duration_not_the_authored_five_hours() {
            const STEEL_GAUNTLETS_RECIPE: &str = "f069258d-b765-4c68-9218-0522f131e69f";
            let mut conn = db!();
            let sd = static_data_from_deploy();
            let rd = repair_data_from_deploy();
            let s = seed(&mut conn, 0).await;
            stock_inputs(&mut conn, &s, &[STEEL_GAUNTLETS_RECIPE]).await;
            // Precondition: this recipe takes the authored-craftable path.
            let template =
                blades_lib::features::recipe_outputs::output_for(&uuid(STEEL_GAUNTLETS_RECIPE))
                    .unwrap()
                    .output_item_template_id;
            assert_eq!(
                sd.smith_craftables
                    .resolve(&template)
                    .map(|c| c.duration_ms),
                Some(17_999_872)
            );

            let started = start_craft(
                &mut conn,
                &sd,
                rd,
                deploy_items(),
                s.user_id,
                s.character_id,
                plain_request(STEEL_GAUNTLETS_RECIPE),
            )
            .await
            .expect("forge craft starts");
            // #436: the job runs at half of the APK's 600 s.
            let left = seconds_left(&started.craft);
            assert!((295..=300).contains(&left), "300 s, got {left} s");
            let row = stored(&mut conn, &s).await;
            assert_eq!(
                row.server_state.0.craft_jobs[0].completed_at_ms,
                started.craft["completedAt"].as_i64().unwrap(),
                "the stored job and the wire agree"
            );
        }

        /// The other half of the same table: a temper's duration is the APK's
        /// `TemperingRecipe._levels[temperingLevel - 1]` (retail captures 227610: tL 1 →
        /// 901 s; 84722: tL 10 → 17,400 s on this ladder). It used to be 0 — instant —
        /// for every temper recipe outside the 23 captured ones.
        #[tokio::test]
        async fn a_temper_takes_the_apk_level_duration() {
            const TEMPER_RECIPE: &str = "b6e4dfaf-0d5b-470b-a26b-dd423222f435";
            let mut conn = db!();
            let sd = static_data_from_deploy();
            let rd = repair_data_from_deploy();
            // #436: half of the APK's 900 s (tL 1) and 17,400 s (tL 10).
            for (level, want) in [(1u64, 450i64), (10, 8_700)] {
                let s = seed(&mut conn, 0).await;
                // A real temper is paid (the T2 Smithy gate fix): fund exactly its inputs.
                let mut row = stored(&mut conn, &s).await;
                for (t, n) in
                    blades_lib::features::tempering_inputs::inputs_for(&uuid(TEMPER_RECIPE), level)
                        .expect("a retail tempering recipe")
                {
                    if t == GOLD {
                        row.wallet.0.credit(t, n);
                    } else {
                        row.inventory.0.backpack.stackable_items.add(t, n);
                    }
                }
                write_back(&mut conn, row).await.unwrap();
                let mut req = request(s.item_id, level);
                req.recipe_id = uuid(TEMPER_RECIPE);
                let started = start_craft(
                    &mut conn,
                    &sd,
                    rd,
                    deploy_items(),
                    s.user_id,
                    s.character_id,
                    req,
                )
                .await
                .expect("temper starts");
                let left = seconds_left(&started.craft);
                assert!(
                    (want - 5..=want).contains(&left),
                    "tL {level}: {want} s, got {left} s"
                );
            }
        }

        /// Report #942: the client tempers a Hero's item (an item clone) with the
        /// clone's own Tempering row, a uid only the asset pack knows. The temper costs
        /// and takes exactly what its retail base's does instead of nothing.
        #[tokio::test]
        async fn report_942_a_clone_temper_is_priced_and_timed_as_its_base() {
            const HEROS_BLADE: &str = "81ad6e0a-19e6-5939-8f14-2e7068c45471";
            const DRAGONBONE_LONGSWORD: &str = "c4e077d7-2a55-4b4d-a5b8-bcec9121d3d6";
            let content: blades_lib::game_data::newblades_content::NewbladesContent =
                serde_json::from_str(include_str!("../../deploy/static/newblades_content.json"))
                    .unwrap();
            blades_lib::game_data::newblades_content::install_clone_bases(content.clone_bases());
            let base_recipe = blades_lib::features::tempering_inputs::recipe_id_for_template(
                &uuid(DRAGONBONE_LONGSWORD),
            )
            .expect("the base has a retail tempering recipe");
            let inputs = blades_lib::features::tempering_inputs::inputs_for(&base_recipe, 1)
                .expect("level 1 inputs");
            let mut conn = db!();
            let sd = static_data_from_deploy();
            let rd = repair_data_from_deploy();
            let s = seed(&mut conn, 0).await;
            let mut row = stored(&mut conn, &s).await;
            row.inventory.0.backpack.items.0.insert(
                s.item_id,
                Item {
                    item_template_id: uuid(HEROS_BLADE),
                    tempering_level: 0,
                    durability: 243.75,
                    grade: None,
                    arcane_tier: Some(2),
                    properties: ItemPropertiesAll::default(),
                },
            );
            for (t, n) in &inputs {
                if *t == GOLD {
                    row.wallet.0.credit(*t, *n);
                } else {
                    row.inventory.0.backpack.stackable_items.add(*t, *n);
                }
            }
            write_back(&mut conn, row).await.unwrap();
            let before = stored(&mut conn, &s).await;
            assert!(gold_of(&before) > 0);

            // The Hero's Blade's pack-added TemperingRecipe row (clone_recipes.py uid).
            let clone_recipe = uuid("6f0f59bb-db72-5028-8b6d-81f78b621310");
            let mut req = request(s.item_id, 1);
            req.recipe_id = clone_recipe;
            let started = start_craft(
                &mut conn,
                &sd,
                rd,
                deploy_items(),
                s.user_id,
                s.character_id,
                req,
            )
            .await
            .expect("an affordable clone temper starts");
            let after = stored(&mut conn, &s).await;
            assert_eq!(gold_of(&after), 0, "charged the base's level-1 gold");
            for (t, _) in &inputs {
                if *t != GOLD {
                    assert_eq!(
                        after.inventory.0.backpack.stackable_items.count(*t),
                        0,
                        "{t}"
                    );
                }
            }
            let job = &after.server_state.0.craft_jobs[0];
            assert_eq!(
                job.recipe_id, clone_recipe,
                "the job keeps the client's recipe id"
            );
            assert_eq!(job.results["items"][0]["itemTemplateId"], HEROS_BLADE);
            assert_eq!(job.results["items"][0]["temperingLevel"], 1);
            assert!(
                seconds_left(&started.craft) > 0,
                "timed like the base, not instant"
            );
        }

        /// Tracker report #366. Stalhrim Boots (tier 8, the armour the client offers a
        /// veteran at Forge level 8) start, mint Stalhrim Boots, and consume exactly
        /// the APK's inputs: 8 Stalhrim, 5 Malachite, 3 Quicksilver and 3,367 gold.
        #[tokio::test]
        async fn a_stalhrim_forge_craft_mints_the_item_and_consumes_its_inputs() {
            const STALHRIM_BOOTS_RECIPE: &str = "f1721857-3b94-4d2b-9a5d-9e6eaf8a2184";
            const STALHRIM_BOOTS: &str = "b73fa9ab-fdd0-49a0-8b16-de3b8a8961fd";
            const STALHRIM: &str = "ba9fe442-2cf8-48a8-9416-6d91c2a00cab";
            const MALACHITE: &str = "85ed5500-3581-4699-8095-4b5ff6514355";
            const QUICKSILVER: &str = "e80bee76-f92c-4005-9eff-20d1e8c64d24";
            let mut conn = db!();
            let sd = static_data_from_deploy();
            let rd = repair_data_from_deploy();
            let s = seed(&mut conn, 10_000).await;
            let mut row = stored(&mut conn, &s).await;
            for (t, n) in [(STALHRIM, 20), (MALACHITE, 5), (QUICKSILVER, 9)] {
                row.inventory.0.backpack.stackable_items.add(uuid(t), n);
            }
            write_back(&mut conn, row).await.unwrap();
            let before = stored(&mut conn, &s).await;

            let started = start_craft(
                &mut conn,
                &sd,
                rd,
                deploy_items(),
                s.user_id,
                s.character_id,
                plain_request(STALHRIM_BOOTS_RECIPE),
            )
            .await
            .expect("an affordable Stalhrim craft starts");
            assert_eq!(
                started.craft["results"]["items"][0]["itemTemplateId"],
                STALHRIM_BOOTS
            );
            assert_eq!(
                started.craft["craftingTypeId"], "a47707e6-59e9-43b0-a29f-6d703acd8171",
                "a Smithing job"
            );
            assert_eq!(started.wallet.balance(GOLD), 10_000 - 3367);

            let after = stored(&mut conn, &s).await;
            let count = |e: &CharacterDbEntryEconomy, t: &str| {
                e.inventory.0.backpack.stackable_items.count(uuid(t))
            };
            assert_eq!(count(&before, STALHRIM) - count(&after, STALHRIM), 8);
            assert_eq!(count(&before, MALACHITE) - count(&after, MALACHITE), 5);
            assert_eq!(count(&before, QUICKSILVER) - count(&after, QUICKSILVER), 3);
            assert_eq!(gold_of(&after), 10_000 - 3367);

            let craft_id: Uuid = started.craft["id"].as_str().unwrap().parse().unwrap();
            let fin = collect_craft(
                &mut conn,
                &sd,
                rd,
                None,
                s.user_id,
                s.character_id,
                craft_id,
                false,
            )
            .await
            .expect("finish");
            assert_eq!(fin.reward.items.len(), 1);
            assert_eq!(
                fin.reward.items[0].item.item_template_id,
                uuid(STALHRIM_BOOTS)
            );
            assert_eq!(
                gold_of(&stored(&mut conn, &s).await),
                10_000 - 3367,
                "finish is free"
            );
        }

        /// CONTROL: one Stalhrim short and the forge craft is refused with the economy
        /// 400 — nothing charged, nothing stored.
        #[tokio::test]
        async fn an_unaffordable_forge_craft_is_refused_and_persists_nothing() {
            const STALHRIM_BOOTS_RECIPE: &str = "f1721857-3b94-4d2b-9a5d-9e6eaf8a2184";
            let mut conn = db!();
            let sd = static_data_from_deploy();
            let rd = repair_data_from_deploy();
            let s = seed(&mut conn, 10_000).await;
            stock_inputs(&mut conn, &s, &[STALHRIM_BOOTS_RECIPE]).await;
            let mut row = stored(&mut conn, &s).await;
            row.inventory
                .0
                .backpack
                .stackable_items
                .remove(uuid("ba9fe442-2cf8-48a8-9416-6d91c2a00cab"), 1)
                .unwrap();
            write_back(&mut conn, row).await.unwrap();
            let before = stored(&mut conn, &s).await;

            let err = start_craft(
                &mut conn,
                &sd,
                rd,
                deploy_items(),
                s.user_id,
                s.character_id,
                plain_request(STALHRIM_BOOTS_RECIPE),
            )
            .await;
            assert!(err.is_err(), "one ingot short must refuse");
            let after = stored(&mut conn, &s).await;
            assert_eq!(gold_of(&after), gold_of(&before));
            assert_eq!(counts(&after.inventory.0), counts(&before.inventory.0));
            assert!(after.server_state.0.craft_jobs.is_empty());
        }

        /// A full alchemy brew (batch 5) consumes five times the recipe's retail inputs
        /// when it starts. Retail capture 16538 brewed recipe e8034051 (batch 1) for
        /// 6/4/2/8 materials and 1,090 gold; before this fix a brew was free.
        #[tokio::test]
        async fn a_full_alchemy_brew_consumes_five_batch_units_of_inputs() {
            const BREW: &str = "e8034051-4d5d-4f2d-8213-ee10a9787c12";
            let mut conn = db!();
            let sd = static_data_from_deploy();
            let rd = repair_data_from_deploy();
            let s = seed(&mut conn, 10_000).await;
            for _ in 0..6 {
                stock_inputs(&mut conn, &s, &[BREW]).await;
            }
            let before = stored(&mut conn, &s).await;
            let mut req = plain_request(BREW);
            req.batch_size = 5;
            let started = start_craft(
                &mut conn,
                &sd,
                rd,
                deploy_items(),
                s.user_id,
                s.character_id,
                req,
            )
            .await
            .expect("an affordable brew starts");
            assert_eq!(
                started.craft["craftingTypeId"], ALCHEMY_CRAFTING_TYPE_ID,
                "an Alchemy job"
            );
            let after = stored(&mut conn, &s).await;
            for (t, q) in blades_lib::features::craft_inputs::inputs_for(&uuid(BREW), 1).unwrap() {
                if blades_lib::economy::is_currency(t) {
                    assert_eq!(gold_of(&before) - gold_of(&after), q * 5, "gold x 5");
                } else {
                    let n = |e: &CharacterDbEntryEconomy| {
                        e.inventory.0.backpack.stackable_items.count(t)
                    };
                    assert_eq!(n(&before) - n(&after), q * 5, "{t} x 5");
                }
            }
            assert_eq!(gold_of(&before) - gold_of(&after), 5 * 1090);
        }

        /// CONTROL: a Workshop decoration one material short is refused with the economy
        /// 400 — nothing charged, nothing stored. With exactly its inputs it starts and
        /// takes them all (retail capture 17250, the Ancient Tree: 25 + 10 materials and
        /// 22,500 gold).
        #[tokio::test]
        async fn a_decoration_craft_charges_its_inputs_and_refuses_when_short() {
            const ANCIENT_TREE_RECIPE: &str = "6d164b3d-6532-4c4b-adcc-b4b8bc75f2dd";
            const SHORT: &str = "8ac9076c-cba9-4cf4-a8a5-d2303aab22b0";
            let mut conn = db!();
            let sd = static_data_from_deploy();
            let rd = repair_data_from_deploy();
            let s = seed(&mut conn, 0).await;
            stock_inputs(&mut conn, &s, &[ANCIENT_TREE_RECIPE]).await;
            let mut row = stored(&mut conn, &s).await;
            row.inventory
                .0
                .backpack
                .stackable_items
                .remove(uuid(SHORT), 1)
                .unwrap();
            write_back(&mut conn, row).await.unwrap();
            let before = stored(&mut conn, &s).await;

            let err = start_craft(
                &mut conn,
                &sd,
                rd,
                deploy_items(),
                s.user_id,
                s.character_id,
                plain_request(ANCIENT_TREE_RECIPE),
            )
            .await;
            assert!(err.is_err(), "one material short must refuse");
            let after = stored(&mut conn, &s).await;
            assert_eq!(gold_of(&after), gold_of(&before));
            assert_eq!(counts(&after.inventory.0), counts(&before.inventory.0));
            assert!(after.server_state.0.craft_jobs.is_empty());

            let mut row = stored(&mut conn, &s).await;
            row.inventory.0.backpack.stackable_items.add(uuid(SHORT), 1);
            write_back(&mut conn, row).await.unwrap();
            start_craft(
                &mut conn,
                &sd,
                rd,
                deploy_items(),
                s.user_id,
                s.character_id,
                plain_request(ANCIENT_TREE_RECIPE),
            )
            .await
            .expect("with exactly its inputs the decoration starts");
            let spent = stored(&mut conn, &s).await;
            let n = |e: &CharacterDbEntryEconomy, t: &str| {
                e.inventory.0.backpack.stackable_items.count(uuid(t))
            };
            assert_eq!(
                gold_of(&before) - gold_of(&spent),
                22_500,
                "22,500 gold taken"
            );
            // `before` was one short of 10; one was added back, then 10 were taken.
            assert_eq!(n(&before, SHORT) + 1 - n(&spent, SHORT), 10);
            assert_eq!(
                n(&before, "b94c2028-dba7-44bd-b6f9-6f85ab0195b6")
                    - n(&spent, "b94c2028-dba7-44bd-b6f9-6f85ab0195b6"),
                25
            );
        }

        /// Tracker #966: the Workshop refuses the three Abyss decorations even with
        /// every input in hand — nothing charged, no job — and the Abyssal Altar the
        /// character already owns stays in the backpack.
        #[tokio::test]
        async fn the_abyss_decorations_are_not_crafted_and_an_owned_one_stays() {
            const ALTAR: &str = "9a239d75-a7be-4c34-8ab0-874101aff147";
            let mut conn = db!();
            let sd = static_data_from_deploy();
            let rd = repair_data_from_deploy();
            let s = seed(&mut conn, 1_000_000).await;
            let recipes: Vec<String> = crate::removed_from_shop::REMOVED_CRAFT_RECIPES
                .iter()
                .map(Uuid::to_string)
                .collect();
            let recipes: Vec<&str> = recipes.iter().map(String::as_str).collect();
            stock_inputs(&mut conn, &s, &recipes).await;
            let mut row = stored(&mut conn, &s).await;
            row.inventory.0.backpack.stackable_items.add(uuid(ALTAR), 1);
            write_back(&mut conn, row).await.unwrap();
            let before = stored(&mut conn, &s).await;

            for recipe in &recipes {
                let err = start_craft(
                    &mut conn,
                    &sd,
                    rd,
                    deploy_items(),
                    s.user_id,
                    s.character_id,
                    plain_request(recipe),
                )
                .await;
                assert!(err.is_err(), "{recipe} must be refused");
            }
            let after = stored(&mut conn, &s).await;
            assert_eq!(gold_of(&after), gold_of(&before));
            assert_eq!(counts(&after.inventory.0), counts(&before.inventory.0));
            assert!(after.server_state.0.craft_jobs.is_empty());
            assert_eq!(
                after.inventory.0.backpack.stackable_items.count(uuid(ALTAR)),
                1,
                "the owned Altar stays"
            );
        }

        /// Tracker #353, the crafted half: collecting a decoration craft owes the town
        /// that decoration's prestige. Retail capture 17253 collected an Ancient Tree
        /// (recipe 6d164b3d) and the town went 87565 -> 87656, +91. Before the fix the
        /// collect owed nothing at all.
        #[tokio::test]
        async fn collecting_a_crafted_decoration_owes_its_town_prestige() {
            const ANCIENT_TREE_RECIPE: &str = "6d164b3d-6532-4c4b-adcc-b4b8bc75f2dd";
            const ANCIENT_TREE: &str = "d25c8faa-5943-4ab1-99d2-aab025ecb581";
            let mut conn = db!();
            let sd = static_data_from_deploy();
            let rd = repair_data_from_deploy();
            let s = seed(&mut conn, 100_000).await;
            stock_inputs(&mut conn, &s, &[ANCIENT_TREE_RECIPE]).await;

            let started = start_craft(
                &mut conn,
                &sd,
                rd,
                deploy_items(),
                s.user_id,
                s.character_id,
                plain_request(ANCIENT_TREE_RECIPE),
            )
            .await
            .expect("the decoration craft starts");
            let craft_id: Uuid = started.craft["id"].as_str().unwrap().parse().unwrap();
            let fin = collect_craft(
                &mut conn,
                &sd,
                rd,
                None,
                s.user_id,
                s.character_id,
                craft_id,
                false,
            )
            .await
            .expect("finish");
            assert_eq!(
                fin.reward.stackable_items.get(&uuid(ANCIENT_TREE)),
                Some(&1)
            );
            assert_eq!(fin.town_xp, 91, "retail paid +91 for one Ancient Tree");
            let wire = serde_json::to_value(&fin).unwrap();
            assert!(
                wire["reward"].get("townXp").is_none(),
                "retail's craft reward has no townXp: {wire}"
            );
        }

        /// CONTROL: a craft that is not a Workshop decoration owes the town nothing,
        /// and its response carries no `town`.
        #[tokio::test]
        async fn collecting_gear_owes_no_town_prestige() {
            let mut conn = db!();
            let sd = static_data_from_deploy();
            let rd = repair_data_from_deploy();
            let s = seed(&mut conn, 100_000).await;
            let started = start_craft(
                &mut conn,
                &sd,
                rd,
                deploy_items(),
                s.user_id,
                s.character_id,
                request(s.item_id, 0),
            )
            .await
            .expect("enchant starts");
            let craft_id: Uuid = started.craft["id"].as_str().unwrap().parse().unwrap();
            let fin = collect_craft(
                &mut conn,
                &sd,
                rd,
                None,
                s.user_id,
                s.character_id,
                craft_id,
                false,
            )
            .await
            .expect("finish");
            assert_eq!(fin.town_xp, 0);
            assert!(serde_json::to_value(&fin).unwrap().get("town").is_none());
        }
    }

    /// Tracker #361 / #369: a craft started at one of the player's own buildings must
    /// still be on that building after the game reloads, exactly as retail served it.
    ///
    /// The fixtures are verbatim retail `GET /crafts` bodies (local capture snapshot
    /// 2026-06-07, `blades.bgs.services`), so "the same as retail" is checked field for
    /// field rather than described.
    mod crafts_stay_on_their_building {
        use super::*;
        use serde_json::json;

        /// Retail capture 26484 (2026-05-20T00:12:44Z): a temper running for another
        /// nine hours, served on the player's real Blacksmith building.
        const RETAIL_IN_PROGRESS_TEMPER: &str = r#"{"id":"944f3a8d-775c-426d-8fb5-dfcb983646f2","userId":"0ac367f4-8d57-4bef-be51-9158893975ab","characterId":"128f1c2a-f599-4d43-8448-8701646f7cb2","buildingId":"5e8ac649-62ba-426f-9799-93b9d3ba8c2d","recipeId":"35abb59d-d2cd-4992-a8ab-edaf0542252c","craftingTypeId":"06c8087b-ede4-4ce7-8103-6c2067d18498","completedAt":1779269697269,"batchSize":1,"results":{"items":[{"id":"e47d3864-e952-40ec-b928-488d434c1321","itemTemplateId":"9094f0d1-20c8-4013-ab38-77177a009a78","temperingLevel":10,"durability":431.25}]},"version":1}"#;

        /// Retail capture 46849 (2026-06-01T00:49:25Z): an enchant 26 minutes from done
        /// plus two Prime Elixirs that had finished on 2026-03-17 and were STILL on
        /// their Alchemist buildings — retail never collected on the player's behalf.
        const RETAIL_MIXED: &str = r#"[{"id":"98159df2-0be7-435a-bbfe-722356c54ec6","userId":"3b728e14-1efe-42e7-b666-e6320107af93","characterId":"e667e127-14c4-44e2-a923-abe7716b6b6c","buildingId":"edb07824-cabe-4637-ada5-a32e2ada3113","recipeId":"e0d48d1a-8d8e-4c76-bfeb-970d80f9b838","craftingTypeId":"aaef180b-8ee7-474a-a7eb-0156aa5529ba","completedAt":1780276558386,"batchSize":1,"results":{"items":[{"id":"90ffa055-aedd-471b-8f1d-b85e7f0405dd","itemTemplateId":"dad106ff-62e9-4d23-b7a7-e897b554bd5d","temperingLevel":0,"durability":325.0,"properties":{"ENCHANTING":[{"id":"5a145cf8-3a20-4b8a-bf6d-8ee1607d3417","tier":10},{"id":"1674a05b-355a-4c01-9994-7a28e2654d4c","tier":10},{"id":"bf107d7d-8777-4411-b07a-56819a58a709","tier":10}]},"arcaneTier":2}]},"version":1},{"id":"cfc5fbcf-fe9c-4781-8f9b-575dc7f7520b","userId":"3b728e14-1efe-42e7-b666-e6320107af93","characterId":"e667e127-14c4-44e2-a923-abe7716b6b6c","buildingId":"540a103a-a235-412b-8b61-66f6bb89cbeb","recipeId":"2cd0b4a3-59e9-45ba-ad45-2f280c381c90","craftingTypeId":"c9d3b3aa-6f27-4869-9523-c10861f3e292","completedAt":1773708258151,"batchSize":5,"results":{"stackableItems":{"c4e0de4f-813c-45b9-9ed7-943b4ac2e729":5}},"version":1},{"id":"e5e11e5f-ffd5-40f5-b720-556896a27475","userId":"3b728e14-1efe-42e7-b666-e6320107af93","characterId":"e667e127-14c4-44e2-a923-abe7716b6b6c","buildingId":"67c8491d-4623-44ad-bec4-be5cf18a789c","recipeId":"2cd0b4a3-59e9-45ba-ad45-2f280c381c90","craftingTypeId":"c9d3b3aa-6f27-4869-9523-c10861f3e292","completedAt":1773708272427,"batchSize":5,"results":{"stackableItems":{"c4e0de4f-813c-45b9-9ed7-943b4ac2e729":5}},"version":1}]"#;

        /// The stored row a retail wire record corresponds to.
        fn stored_from_wire(w: &Value) -> CraftJob {
            let id = |k: &str| Uuid::parse_str(w[k].as_str().unwrap()).unwrap();
            CraftJob {
                id: id("id"),
                recipe_id: id("recipeId"),
                building_id: id("buildingId"),
                crafting_type_id: id("craftingTypeId"),
                completed_at_ms: w["completedAt"].as_i64().unwrap(),
                results: w["results"].clone(),
                batch_size: None,
            }
        }

        fn serve(retail: &[Value]) -> Vec<Value> {
            let jobs: Vec<CraftJob> = retail.iter().map(stored_from_wire).collect();
            let id = |k: &str| Uuid::parse_str(retail[0][k].as_str().unwrap()).unwrap();
            crafts_for_client(
                id("characterId"),
                id("userId"),
                &jobs,
                &static_data_from_deploy(),
                repair_data_from_deploy(),
                deploy_items(),
            )
        }

        /// THE regression for #369: an in-progress craft is served on its real
        /// building, byte-for-byte what retail sent, including every key.
        #[test]
        fn an_in_progress_craft_is_served_exactly_as_retail_served_it() {
            let retail: Value = serde_json::from_str(RETAIL_IN_PROGRESS_TEMPER).unwrap();
            let served = serve(std::slice::from_ref(&retail));
            assert_eq!(served, vec![retail]);
        }

        /// Finished jobs stay listed on their building too: retail served the same
        /// finished elixir for 27 reads over nine days and let the client collect it.
        #[test]
        fn finished_and_running_jobs_together_match_retail_and_nothing_is_collected() {
            let retail: Vec<Value> = serde_json::from_str(RETAIL_MIXED).unwrap();
            assert_eq!(serve(&retail), retail);
        }

        /// The shape our own create path writes today (HauDrauf's Dragonbone Dagger,
        /// #369): a Smithing job on the player's Forge with empty GRADING/ENCHANTING
        /// lists. Every template resolves, so it stays on the Forge.
        #[test]
        fn a_smithing_job_minted_by_our_create_path_stays_on_its_forge() {
            let forge = uuid("b4725702-d301-49bb-a75d-2c638f6c5abd");
            let job = CraftJob {
                id: uuid("f70499fb-c36d-4df9-bba6-bdf7222267b6"),
                recipe_id: uuid("c419c89a-3dbe-4475-a2cb-409f45c36272"),
                building_id: forge,
                crafting_type_id: uuid("a47707e6-59e9-43b0-a29f-6d703acd8171"),
                completed_at_ms: i64::MAX / 2,
                results: json!({"items": [{
                    "id": "f70499fb-c36d-8df9-bba6-bdf7222267b6",
                    "itemTemplateId": "03b1e366-3d2a-48b8-99f2-f06be005e207",
                    "temperingLevel": 0, "durability": 162.5,
                    "properties": {"GRADING": [], "ENCHANTING": []}
                }]}),
                batch_size: None,
            };
            let served = crafts_for_client(
                Uuid::from_u128(1),
                Uuid::from_u128(2),
                std::slice::from_ref(&job),
                &static_data_from_deploy(),
                repair_data_from_deploy(),
                deploy_items(),
            );
            assert_eq!(served[0]["buildingId"], json!(forge.to_string()));
            assert_eq!(served[0]["results"], job.results);
        }

        /// A legacy job carrying our old fake result (`{ <recipe id>: 1 }`) whose
        /// recipe the APK knows is REBUILT into the real item and served on its
        /// building — not detached. Shape from production (character "Adventurer").
        #[test]
        fn a_legacy_fake_result_with_a_known_recipe_is_rebuilt_and_stays_on_its_building() {
            let forge = uuid("e057777c-fcb4-4a85-9fbf-80332e08d2d8");
            let recipe = "f678c878-ca9e-41b0-83b2-5dc9cab7d1be"; // Ebony Faerite Ring
            let job = CraftJob {
                id: uuid("a8d880ad-d45b-44d2-92a6-9e7ac0ac53a4"),
                recipe_id: uuid(recipe),
                building_id: forge,
                crafting_type_id: uuid("a47707e6-59e9-43b0-a29f-6d703acd8171"),
                completed_at_ms: 1_789_072_220_478,
                results: json!({"stackableItems": {recipe: 1}}),
                batch_size: None,
            };
            let served = crafts_for_client(
                Uuid::from_u128(1),
                Uuid::from_u128(2),
                std::slice::from_ref(&job),
                &static_data_from_deploy(),
                repair_data_from_deploy(),
                deploy_items(),
            );
            assert_eq!(served[0]["buildingId"], json!(forge.to_string()));
            assert_eq!(
                served[0]["results"]["items"][0]["itemTemplateId"],
                json!("240eb001-fe3e-4899-b0cc-dd87cb8a72b6"),
                "the ring the recipe really makes: {}",
                served[0]
            );
            assert!(results_resolve_in_client(
                &served[0]["results"],
                deploy_items()
            ));
        }

        /// Production's worst pile (character "Imported", Forge `105c24bf`): one
        /// Smithing row and three forge rows stored as Alchemy, all four carrying the
        /// old fake result. Exactly one job may hold the Forge's Smithing station, and
        /// every job the client CAN retrieve from a station must resolve; the three
        /// that fall back to their stored Alchemy fake are held off the building.
        #[test]
        fn the_legacy_forge_pile_puts_one_real_item_on_the_station_and_holds_the_rest() {
            let forge = uuid("105c24bf-9e16-4cbb-bddd-514ad0b23e0e");
            let smithing = uuid("a47707e6-59e9-43b0-a29f-6d703acd8171");
            let alchemy = uuid("c9d3b3aa-6f27-4869-9523-c10861f3e292");
            let row = |id: u128, recipe: &str, ty: Uuid| CraftJob {
                id: Uuid::from_u128(id),
                recipe_id: uuid(recipe),
                building_id: forge,
                crafting_type_id: ty,
                completed_at_ms: 1_786_000_000_000 + id as i64,
                results: json!({"stackableItems": {recipe: 1}}),
                batch_size: None,
            };
            let jobs = [
                row(1, "b949b05f-2e46-4a0c-80e4-171c4aecb9e5", alchemy),
                row(2, "38671302-f4f1-4357-aef9-5f57972c423d", alchemy),
                row(3, "5fe0e868-957e-47c2-a094-9c1daad097d5", alchemy),
                row(4, "6bd1fb89-7004-4737-86d5-a6bae969697e", smithing),
            ];
            let served = crafts_for_client(
                Uuid::from_u128(0xC),
                Uuid::from_u128(0xD),
                &jobs,
                &static_data_from_deploy(),
                repair_data_from_deploy(),
                deploy_items(),
            );
            let on_forge: Vec<&Value> = served
                .iter()
                .filter(|w| w["buildingId"] == json!(forge.to_string()))
                .collect();
            assert_eq!(on_forge.len(), 1, "{served:#?}");
            assert_eq!(on_forge[0]["craftingTypeId"], json!(smithing.to_string()));
            assert_eq!(
                on_forge[0]["results"]["items"][0]["itemTemplateId"],
                json!("3d1a4db9-6a16-4c56-af55-7a612ceb2dc3"),
                "Iron Gauntlets, the recipe's real output"
            );
            for w in &served {
                let detached = w["buildingId"] != json!(forge.to_string());
                assert_eq!(
                    detached,
                    !results_resolve_in_client(&w["results"], deploy_items()),
                    "detached exactly when unresolvable: {w}"
                );
            }
        }

        /// THE CONTROL: the hang's actual trigger is still held off a real building.
        /// A fake result naming a recipe the APK has no output for (the 2026-08-26
        /// bricking shape: Alchemy, `{ <recipe id>: 1 }`) cannot be repaired, so it is
        /// detached — stably, and with its row untouched.
        #[test]
        fn an_unresolvable_result_is_still_detached() {
            let shop = uuid("540a103a-a235-412b-8b61-66f6bb89cbeb");
            let unknown_recipe = Uuid::from_u128(0xDEAD_BEEF);
            assert!(!deploy_items().contains_key(&unknown_recipe));
            let job = CraftJob {
                id: Uuid::from_u128(7),
                recipe_id: unknown_recipe,
                building_id: shop,
                crafting_type_id: uuid("c9d3b3aa-6f27-4869-9523-c10861f3e292"),
                completed_at_ms: i64::MAX / 2,
                results: json!({"stackableItems": {unknown_recipe.to_string(): 1}}),
                batch_size: None,
            };
            let serve_once = || {
                crafts_for_client(
                    Uuid::from_u128(1),
                    Uuid::from_u128(2),
                    std::slice::from_ref(&job),
                    &static_data_from_deploy(),
                    repair_data_from_deploy(),
                    deploy_items(),
                )
            };
            let a = serve_once();
            assert_eq!(
                a[0]["buildingId"],
                json!(detached_building_id(shop).to_string())
            );
            assert_eq!(a, serve_once(), "stable across reads");
            assert_eq!(
                a[0]["id"],
                json!(job.id.to_string()),
                "the job itself is kept"
            );
        }

        #[test]
        fn results_resolve_only_when_every_template_is_a_real_item() {
            let items = deploy_items();
            let real = "c4e0de4f-813c-45b9-9ed7-943b4ac2e729";
            let fake = "2cd0b4a3-59e9-45ba-ad45-2f280c381c90"; // a recipe id, not an item
            for (results, want) in [
                (json!({"stackableItems": {real: 5}}), true),
                (json!({"items": [{"itemTemplateId": real}]}), true),
                (json!({}), true),
                (Value::Null, true),
                (json!({"stackableItems": {fake: 1}}), false),
                (json!({"stackableItems": {real: 1, fake: 1}}), false),
                (json!({"items": [{"itemTemplateId": fake}]}), false),
                (json!({"items": [{"id": real}]}), false),
                (json!({"items": {"itemTemplateId": real}}), false),
                (json!({"stackableItems": [real]}), false),
                (json!({"stackableItems": {"not-a-uuid": 1}}), false),
            ] {
                assert_eq!(
                    results_resolve_in_client(&results, items),
                    want,
                    "{results}"
                );
            }
        }

        /// The stand-in must be stable (the client would otherwise see the job jump
        /// between reads), never name the building it replaces, and stay distinct.
        #[test]
        fn detached_building_ids_are_stable_distinct_and_never_the_original() {
            let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
            assert_eq!(detached_building_id(a), detached_building_id(a));
            assert_ne!(detached_building_id(a), a);
            assert_ne!(detached_building_id(a), detached_building_id(b));
        }
    }
}

#[cfg(test)]
mod never_grant_a_recipe_id_tests {
    /// A craft must never write a recipe id into an item slot.
    ///
    /// The unknown-recipe fallback used to grant
    /// `stackableItems: { recipe_id: 1 }`. A recipe id is not an item template,
    /// the client cannot resolve it, and the save stops loading. Five characters
    /// on production were carrying one; two had open tickets saying the game
    /// would not start.
    ///
    /// A source assertion because the branch needs a database, a session and an
    /// uncaptured recipe to reach. What can be checked cheaply is that the shape
    /// is gone and does not come back — it read as a reasonable approximation
    /// for months, so the next person needs to be stopped by something.
    #[test]
    fn no_result_is_ever_built_from_the_recipe_id() {
        let whole = include_str!("craft.rs");
        // Only the NON-test half. `include_str!` reads this test too, so a test
        // that quotes the bad shape -- to prove old stored jobs still parse --
        // would trip the guard on itself. It did exactly that, twice.
        let src = whole
            .split_once("\n#[cfg(test)]")
            .map(|(before, _)| before)
            .unwrap_or(whole);
        let needle = format!("{}{}", "recipe_id.to_string()", ": 1 }");
        for (n, line) in src.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with("//") || trimmed.starts_with("let needle") {
                continue;
            }
            // The repair path is exempt and says why in its own comment: it
            // serves jobs already stored in players' towns, cannot refuse, and
            // three tests require it to yield a real grant. What must never come
            // back is CREATING one — `job.recipe_id` is the repair path, bare
            // `recipe_id` is the create path.
            let is_repair = trimmed.contains("job.recipe_id.to_string()");
            if !is_repair
                && (trimmed.contains(&needle)
                    || (trimmed.contains("recipe_id.to_string()") && trimmed.contains("stackable")))
            {
                panic!(
                    "line {}: a NEW craft is minting the recipe id as an item: {trimmed}",
                    n + 1
                );
            }
        }
    }
}
