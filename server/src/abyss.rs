//! Abyss endless-dungeon mode endpoints.
//!
//! Wire shapes confirmed against `api_captures` (character 78f2b668 / 97cf5fa6):
//!
//! `POST /abysses/current`            → `{abyss: null}`, or for a live run
//!                                      `{abyss: AbyssWire + currentState + enemyStatus?, abyssDungeonGeneratedData}`
//! `POST /abysses/current/start`      → `{abyss: AbyssWire, abyssDungeonGeneratedData: {...}}`
//! `POST /abysses/current/update`     → `{reward?, abyssFutureRewards, abyssDungeonGeneratedData?, character,
//!                                       abyssProgress, inventory, wallet?}`
//! `POST /abysses/current/end`        → `{reward, character, wallet?, inventory}`
//!
//! State is persisted in `characters.server_state` JSONB (`server_state.abyss`).
//!
//! ## Scoring and rewards
//!
//! Both come from `AbyssScaling`, the game's own ScriptableObject, extracted from the
//! APK bundles and shipped in `deploy/static/abyss.json`:
//!
//! * `/update` score — `killScoreMultiplier * GetKillScore(enemyLevel - initialPlayerLevel)`
//!   per kill, reading `sameLevelKillScore` / `underLeveledKillScore` /
//!   `overLeveledKillScore`. This used to be a flat `1` per kill; a same-level kill is
//!   worth `10`.
//! * `/end` reward — `Σ over rewarded floors of baseReward(floorIndex) * multiplier(offset)`
//!   with `offset = thatSlice'sDifficultyLevel - initialPlayerLevel`. So the payout scales
//!   with BOTH depth and how far above your level you fought. It used to be
//!   `floors * 195` gold / `floors * 64` XP — one guess produced by dividing a single
//!   captured total (~2923 gold / 958 XP) by an assumed floor count, i.e. fitted with zero
//!   degrees of freedom, so its apparent agreement with that total meant nothing.
//!   Plus retail's `/end` package — one material or soul-gem stack, drawn by
//!   character level from the retail packages (#294; below level 60, soul gems
//!   graded to the level, #371); see [`end_reward`].
//! * Score-gauge rungs (`abyssFutureRewards`) — paid on the `/update` whose action
//!   crosses them, as a top-level `reward`, once per rung per run; see
//!   [`grant_reached_rungs`].
//! * A floor cleared with NO kill grants no per-floor reward
//!   (`DATA_HAS_GOTTEN_KILL_SINCE_FLOOR_CHANGE` / `_floorsWithNoRewards` in `dump.cs`).
//!
//! Every number is confirmed against 18 retail `/end` captures, five of them
//! single-floor, exact to the unit — see the tests at the bottom of this file.
//!
//! ## `initialPlayerLevel` is the client's Effective Player Level
//!
//! It drives the kill score, the `/end` multiplier AND every slice's difficulty (see
//! `slice_difficulty`). The client does NOT read it off `/start`:
//! `LevelManager.EndCreateLevelLoadTaskList` calls `AbyssController.NotifyStart(
//! firstSliceFloorIndex, GameplayManager.EffectivePlayerLevel)` (call at RVA 0x1B01580),
//! and `EffectivePlayerLevel` is `GearLevelParameters.GetEffectiveLevelForPlayer` — a
//! blend of character level and the levels of the player's gear. `NotifyEnemyKill`
//! then scores `GetKillScore(enemy.Level - thatLevel) * killScoreMultiplier`. Retail's
//! server computed the same number, which is why its `/start` carried it: the captured
//! (charLevel → ipl) pairs 7→10, 8→11, 3→4, 38→40, 34→38, 66→67, 79→75, 81→76, 93→81,
//! 100→84 track power, and the client's own analytics report the identical value as
//! `gear_rating` (10, 11 and 75 beside the three captured `/start`s).
//!
//! We do not compute the gear blend, so [`initial_player_level`] estimates it from the
//! retail-measured EPL-by-level table. Writing the CHARACTER level instead (#468) broke
//! deep runs: a level-100 player's floors are all difficulty 100, so the server scored
//! every kill same-level (10) while the client, at an EPL near 84, scored it 30 — its
//! gauge filled, the server never paid, and the gauge stuck (#294).

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use actix_web::{
    http::StatusCode,
    post,
    web::{self, Json},
};
use blades_lib::{
    economy::{RewardGrant, apply_reward, consume_stackable, grant_chest},
    features::{abyss_kill_score, abyss_rewards, revive},
    server_state::{AbyssRun, AbyssSliceEntry},
    user_data::{
        CompleteCharacterWithIdWithoutData, CompleteInventory, CompleteInventoryUpdate,
        CompleteWallet, DungeonGeneratedData, EnemyIndex, EnemyStatus, InventoryChangeTracker,
        LootTableResult,
    },
};
use diesel::{ExpressionMethods, QueryDsl, SelectableHelper};
use diesel_async::{AsyncConnection, RunQueryDsl, scoped_futures::ScopedFutureExt};
use rand::RngExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::{
    BladeApiError, ServerGlobal, models::CharacterDbEntryEconomy, session::SessionLookedUpMaybe,
    util::check_permission_for_character_and_get_it,
};

// ────────────────────────────────────────────────────────────────────────────
// Wire types
// ────────────────────────────────────────────────────────────────────────────

/// One slice as the client expects it.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct AbyssSliceWire {
    dungeon_settings_id: Uuid,
    difficulty_level: u32,
    hardcore: bool,
    slice_index: u32,
    floor_index: u32,
    completed: bool,
    enemy_killed: bool,
}

/// The `abyss` object returned inside `/current` and `/start`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AbyssWire {
    slices: Vec<AbyssSliceWire>,
    revive_count: u32,
    initial_player_level: u32,
    seed: i64,
    score: f64,
    algorithm_version: u32,
    version: u32,
    abyss_future_rewards: Vec<AbyssFutureRewardWire>,
    /// `{"b64": ""}` on `/current` for a live run (22 of 22 retail); absent on `/start`
    /// (0 of 23). The Abyss never uploads its level state, so it is always empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    current_state: Option<Value>,
    /// The current floor's kills, on `/current` only, and only once the floor has
    /// one (10 of 22 retail live runs). See [`AbyssRun::enemy_status`].
    #[serde(skip_serializing_if = "Option::is_none")]
    enemy_status: Option<HashMap<EnemyIndex, EnemyStatus>>,
}

/// One future-reward threshold wire entry.
///
/// The reward is a plain `RewardGrant`, which already omits every empty
/// collection — so a stackable rung serialises as `{"stackableItems":{…}}`, a
/// chest rung as `{"chests":[{"level":N,"tier":T}]}` and a gear rung as
/// `{"items":[…]}`, which is exactly the per-rung shape retail sent. The old
/// dedicated struct could only express stackables, so the chest and gear rungs
/// had no wire representation at all.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct AbyssFutureRewardWire {
    reward: RewardGrant,
    score: u32,
}

// ────────────────────────────────────────────────────────────────────────────
// POST /abysses/current  — get current run (null if none)
// ────────────────────────────────────────────────────────────────────────────

/// Retail's `/current` (457 captured, 22 of them a live run, section 2.1 of
/// `docs/client6-abyss-spec.md` in newblades-project): `{"abyss": null}` with no run,
/// else the run with `currentState: {b64: ""}`, `enemyStatus` when the current floor
/// has a kill, and — top level, like `/start` — the CURRENT floor's
/// `abyssDungeonGeneratedData` (22 of 22; its enemy level is
/// `slices[completedCount].difficultyLevel`). We used to send `{abyss}` alone, which is
/// the first suspect for a resume that breaks the client (trap 1, `0-10001-1`).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GetAbyssResponse {
    abyss: Option<AbyssWire>,
    #[serde(skip_serializing_if = "Option::is_none")]
    abyss_dungeon_generated_data: Option<AbyssDungeonGeneratedData>,
}

#[post("/blades.bgs.services/api/game/v1/public/characters/{character_id}/abysses/current")]
pub async fn get_abyss(
    path: web::Path<Uuid>,
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
) -> Result<Json<GetAbyssResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let character_id = path.into_inner();
    let app_state = app_state.into_inner();
    let mut conn = app_state.db_pool.get().await.unwrap();

    let entry = load_economy(&mut conn, &session.session, character_id).await?;
    Ok(Json(current_response(
        &app_state.game_data,
        entry.server_state.0.abyss.as_ref(),
        u64::from(entry.character.0.level),
    )))
}

/// The `/current` body for a run (or none) — see [`GetAbyssResponse`].
fn current_response(
    game_data: &blades_lib::game_data::GameData,
    run: Option<&AbyssRun>,
    character_level: u64,
) -> GetAbyssResponse {
    let Some(run) = run else {
        return GetAbyssResponse {
            abyss: None,
            abyss_dungeon_generated_data: None,
        };
    };
    let generated = active_floor_generated_data(game_data, run);
    let mut wire = run_to_wire(run, character_level);
    wire.current_state = Some(serde_json::json!({"b64": ""}));
    let status = current_floor_enemy_status(run, generated.as_ref().map(|g| &g.inner));
    wire.enemy_status = (!status.is_empty()).then_some(status);
    GetAbyssResponse {
        abyss: Some(wire),
        abyss_dungeon_generated_data: generated,
    }
}

/// The current floor's `enemyStatus`: what [`collect_enemy_loot`] recorded, plus — for
/// a run stored before that record existed — every kill `killed_enemies` holds for this
/// floor, rebuilt from the floor's generated data (time unknown: 0).
fn current_floor_enemy_status(
    run: &AbyssRun,
    generated: Option<&DungeonGeneratedData>,
) -> HashMap<EnemyIndex, EnemyStatus> {
    let mut status = run.enemy_status.clone();
    let (Some(slice), Some(generated)) = (run.slices.get(run.current_floor_index), generated)
    else {
        return status;
    };
    let prefix = format!("{}:", slice.floor_index);
    for key in run.killed_enemies.iter().filter(|k| k.starts_with(&prefix)) {
        let mut parts = key[prefix.len()..].split(':');
        let (Some(group), Some(spawner), Some(enemy)) = (
            parts.next().and_then(|p| Uuid::parse_str(p).ok()),
            parts.next().and_then(|p| p.parse().ok()),
            parts.next().and_then(|p| p.parse().ok()),
        ) else {
            continue;
        };
        let index = EnemyIndex::new(group, spawner, enemy);
        if status.contains_key(&index) {
            continue;
        }
        let Some(data) = generated.get_enemy(&index) else {
            continue;
        };
        let looted = run.collected_enemy_loot.contains(key);
        status.insert(index, killed_status(group, data, 0, looted));
    }
    status
}

/// One `enemyStatus` entry: killed, with what is still on the corpse (nothing once
/// looted — the Abyss takes a corpse whole).
fn killed_status(
    spawn_group_id: Uuid,
    enemy: &blades_lib::user_data::DungeonEnemyResult,
    time: u64,
    looted: bool,
) -> EnemyStatus {
    EnemyStatus {
        spawn_group_id,
        xp_reward: enemy.given_xp,
        killed: true,
        time,
        loot: if looted {
            LootTableResult::default()
        } else {
            enemy.merged_loot_table()
        },
    }
}

// ────────────────────────────────────────────────────────────────────────────
// POST /abysses/current/start
// ────────────────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StartAbyssRequest {
    starting_difficulty: Option<u32>,
}

/// The `abyssDungeonGeneratedData` object returned alongside the run on `/start`.
/// This is a top-level key in the response (not nested inside `abyss`).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AbyssDungeonGeneratedData {
    quest_id: Uuid,
    #[serde(flatten)]
    inner: DungeonGeneratedData,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StartAbyssResponse {
    abyss: AbyssWire,
    abyss_dungeon_generated_data: AbyssDungeonGeneratedData,
}

/// Sentinel UUID used for abyss generated-data questId (captured from prod).
const ABYSS_QUEST_ID: &str = "ab133000-0000-0000-0000-000000000000";

/// Gold currency UUID (captured from both abyss and quest loot responses).
const GOLD_CURRENCY_UUID: &str = "f8d27767-a85e-4fd6-a5bb-bf8a13d0daa2";

#[post("/blades.bgs.services/api/game/v1/public/characters/{character_id}/abysses/current/start")]
pub async fn start_abyss(
    path: web::Path<Uuid>,
    body: Json<StartAbyssRequest>,
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
) -> Result<Json<StartAbyssResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let character_id = path.into_inner();
    // The floor to resume from (`startingDifficulty`, 1-based; None → fresh from floor 1).
    // Pulled out of the extractor here so the transaction closure moves a plain value.
    let starting_difficulty = body.into_inner().starting_difficulty;
    let app_state = app_state.into_inner(); // Arc<ServerGlobal>
    let mut conn = app_state.db_pool.get().await.unwrap();

    conn.transaction(|mut conn| {
        let app_state = app_state.clone();
        async move {
            let mut entry =
                load_economy_for_update(&mut conn, &session.session, character_id).await?;

            let character_level = entry.character.0.level as u32;
            // NOT the character level: the client scores and shows everything against
            // its own Effective Player Level (#294) — the number its analytics report as
            // `gear_rating` when we have it, else the retail estimate (#360).
            let reported_epl = session.session.gear_rating(character_id);
            let player_level = run_initial_player_level(
                initial_player_level(&app_state.job_pools, character_level),
                reported_epl,
            );
            let client_epl_reported = is_client_epl(reported_epl, player_level);
            // A fresh seed per RUN, not per character (#294: "I always get the same
            // two rewards"). Persisted on the run, so /current, /update and /end of
            // this run all resolve the same draws.
            let seed = generate_run_seed(character_id, rand::rng().random());
            let static_abyss = &app_state.static_data.abyss;

            // Honor `startingDifficulty` — the floor the player chose to start from. It
            // used to be IGNORED (a `_body` bind), so every run restarted at the bottom.
            //
            // The run always starts at POSITION 0. The client never reads the requested
            // floor when it builds the run: `GenerateAbyss` stores it and nothing reads it
            // back, and `DoGenerateAbyss` walks the slices from position 0, numbering each
            // floor `slices[0].floorIndex + position` (#294 RE). So the served list must
            // BEGIN at the chosen floor — which is exactly what retail sends: three
            // captured `/start`s at startingDifficulty 1 / 15 / 90 are 150 slices each,
            // sliceIndex 0..149, floorIndex N..N+149 (so past floor 150 when N > 1).
            let start_floor = starting_difficulty.unwrap_or(1).clamp(1, MAX_START_FLOOR);
            // Retail served a quest-gated slice (Skeletons, Liches, Warlord, ...) only to
            // a character that had finished its quest — see [`retail_deep_floors`].
            let has_completed = completed_quest_gate(&entry.character.0.completed_quests);
            let slices = build_run_slices(
                static_abyss,
                seed,
                start_floor,
                player_level,
                &has_completed,
            );

            let run = AbyssRun {
                slices,
                revive_count: 0,
                initial_player_level: player_level,
                character_level,
                seed,
                score: 0.0,
                algorithm_version: static_abyss.algorithm_version.max(1),
                version: 1,
                current_floor_index: 0,
                killed_enemies: Default::default(),
                collected_enemy_loot: Default::default(),
                granted_future_rewards: Default::default(),
                client_epl_reported,
                enemy_status: Default::default(),
            };

            // The gauge's reward ladder is keyed to the CHARACTER level, as on `/update`.
            let wire = run_to_wire(&run, u64::from(character_level));

            // Generated data for the floor the run STARTS on — which is
            // `slices[0]`, not floor 1: a resumed run's first slice is the
            // floor the player is returning to. Serving floor 1's data here is
            // what hung every resumed run. Computed before `run` is moved into
            // the persisted state.
            // `.iter().next()` rather than `.first()`: diesel's `FirstDsl` is in
            // scope here and shadows the slice method.
            let gen_data = run
                .slices
                .get(run.current_floor_index)
                .and_then(|slice| {
                    floor_generated_data(&app_state.game_data, slice, run.seed, run.character_level)
                })
                .unwrap_or_else(empty_generated_data);

            // Persist run into server_state
            entry.server_state.0.abyss = Some(run);
            save_economy(&mut conn, character_id, &entry).await?;

            Ok::<_, BladeApiError>(Json(StartAbyssResponse {
                abyss: wire,
                abyss_dungeon_generated_data: AbyssDungeonGeneratedData {
                    quest_id: Uuid::parse_str(ABYSS_QUEST_ID).unwrap(),
                    inner: gen_data,
                },
            }))
        }
        .scope_boxed()
    })
    .await
}

// ────────────────────────────────────────────────────────────────────────────
// POST /abysses/current/update
// ────────────────────────────────────────────────────────────────────────────

/// One `enemy_killed` action from the client.
///
/// NOTHING on this action is trusted for scoring. `xp_reward` in particular is a
/// client-supplied number and using it would be a straight score/XP exploit; it is
/// parsed only so an unexpected shape does not reject the whole body. The enemy's level
/// comes from the server's own slice (`difficulty_level`) — the same value the server
/// put into that floor's generated data — and the score comes from the static tables.
#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct EnemyKilledAction {
    #[allow(dead_code)]
    spawn_group_id: Uuid,
    #[allow(dead_code)]
    spawner_index: usize,
    #[allow(dead_code)]
    enemy_index: usize,
    /// Client-reported XP. NEVER used — see the type doc.
    #[allow(dead_code)]
    xp_reward: f64,
    #[allow(dead_code)]
    time: u64,
}

/// `abyss_slice_completed` — the action that ends a floor. Carries only `time`.
#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct SliceCompletedAction {
    #[allow(dead_code)]
    #[serde(default)]
    time: u64,
}

/// `revive` — the player stood back up after dying.
///
/// Paid in Scrolls of Revival, charged by the server: see
/// [`blades_lib::features::revive`]. `gemsPayment` is `false` in all 14 captured
/// abyss revives (and all 80 dungeon ones); the client sends `true` when it is short
/// of scrolls and buys the missing ones with gems (`GetRevivalCost`).
#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct ReviveAction {
    /// A BOOL on the wire in all 14 captured revives — see
    /// [`count_from_bool_or_number`]. Non-zero = short of scrolls, pay the rest in gems.
    #[serde(default, deserialize_with = "count_from_bool_or_number")]
    gems_payment: u64,
    #[allow(dead_code)]
    #[serde(default)]
    time: u64,
}

/// The six `/update` action types the client actually sends.
///
/// Only one arm used to exist (`EnemyKilled`); the other five fell into `Unknown` and
/// were dropped, `abyss_slice_completed` — the floor-advance signal — among them.
/// The one arm not acted on yet (`enemy_loot_collected`) is named rather than swallowed
/// so the next change can see it, and so a body carrying it is not silently reduced to
/// "unknown".
#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct CombatCompletedAction {
    #[serde(default)]
    items: Vec<DurabilityUpdate>,
    #[allow(dead_code)]
    #[serde(default)]
    time: u64,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct DurabilityUpdate {
    id: Uuid,
    /// Sent as a JSON **string**, not a number: `"durability": "673.2878"`.
    ///
    /// All 838 durability values in the captured corpus are strings and not one
    /// is a number, so `f64` here rejected every post-fight update — and because
    /// serde fails the whole body, the entire request 400s, not just this field.
    ///
    /// The dungeon path already reads both forms
    /// ([`crate::dungeon_update::deserialize_f64_number_or_string`]); the Abyss
    /// kept its own `f64` and never got the same treatment. Reuse it rather than
    /// grow a second reader for one wire quirk.
    ///
    /// That is report #156. The shape on the wire is exact and repeatable:
    ///
    /// ```text
    /// 12:11:45  abysses/current/start   200
    /// 12:11:50  .../update              200   <- enemy_killed
    /// 12:12:15  .../update              200   <- enemy_killed
    /// 12:12:16  .../update              400   <- first combat_completed
    /// 12:12:19  .../update              400   <- client retries the same action
    /// 12:12:27  .../update              400      …forever
    /// ```
    ///
    /// The client shows "Network Not Reachable" and the run is dead about a
    /// minute in, every time. The reporter did it twice, five minutes apart, and
    /// both runs have byte-identical shapes.
    #[serde(deserialize_with = "crate::dungeon_update::deserialize_f64_number_or_string")]
    durability: f64,
}

/// Accept a JSON integer OR a JSON bool.
///
/// `gemsPayment` is a **bool** in all 14 captured revives — `true`/`false`, not a
/// count — so `u64` rejected every one of them, killing the whole update the way
/// the durability field did. A bool maps to 1/0 rather than being invented; only
/// zero versus non-zero is read.
fn count_from_bool_or_number<'de, D>(d: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    match Value::deserialize(d)? {
        Value::Bool(b) => Ok(u64::from(b)),
        Value::Number(n) => Ok(n.as_u64().unwrap_or(0)),
        Value::Null => Ok(0),
        other => Err(D::Error::custom(format!(
            "gemsPayment must be a number or a bool, got {other}"
        ))),
    }
}

/// A potion or food used during the current run.
///
/// The client names the stackable template, never an instanced inventory id. Only a
/// currently equipped consumable is eligible, and the server debits its own backpack
/// count instead of trusting a request-side quantity.
#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct ItemConsumedAction {
    item_template_id: Uuid,
    #[allow(dead_code)]
    #[serde(default)]
    time: u64,
}

/// A corpse the player looted during the current floor.
///
/// Only the generated-enemy identity is authoritative. `loot` is deliberately
/// accepted as an opaque value and ignored: trusting it would let a modified
/// client name its own payout. The server reconstructs the enemy from the same
/// deterministic generated data it sent when the floor opened.
#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct EnemyLootCollectedAction {
    spawn_group_id: Uuid,
    spawner_index: usize,
    enemy_index: usize,
    #[allow(dead_code)]
    #[serde(default)]
    loot: Value,
    #[allow(dead_code)]
    #[serde(default)]
    time: u64,
}

#[derive(Deserialize, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AbyssUpdateAction {
    /// The body is intentionally not trusted; the arm itself is the kill signal.
    #[allow(dead_code)]
    EnemyKilled(EnemyKilledAction),
    /// The body is intentionally not trusted; the arm itself advances the floor.
    #[allow(dead_code)]
    AbyssSliceCompleted(SliceCompletedAction),
    /// The arm counts the revive; `gemsPayment` picks the tender (see [`pay_body_revives`]).
    Revive(ReviveAction),
    /// Gear durability after a fight.
    CombatCompleted(CombatCompletedAction),
    /// Loot the player picked up off a corpse. The request names the corpse;
    /// the payout comes exclusively from server-generated floor data.
    EnemyLootCollected(EnemyLootCollectedAction),
    /// A potion/food used mid-run. The server removes one owned, equipped stack.
    ItemConsumed(ItemConsumedAction),
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateAbyssRequest {
    /// `{"b64": ""}` in 711 of 711 captured bodies — nothing to read.
    #[allow(dead_code)]
    current_state: Option<Value>,
    #[serde(default)]
    actions: Vec<AbyssUpdateAction>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AbyssProgressWire {
    revive_count: u32,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UpdateAbyssResponse {
    /// The score-gauge rung(s) this request crossed, merged into one block —
    /// present only on the response that crosses (see [`grant_reached_rungs`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    reward: Option<RewardGrant>,
    abyss_future_rewards: Vec<AbyssFutureRewardWire>,
    /// The next floor's data — ONLY on a response to a body carrying
    /// `abyss_slice_completed` (70 of 70 retail; 0 of 637 without). See
    /// [`update_generated_data`].
    #[serde(skip_serializing_if = "Option::is_none")]
    abyss_dungeon_generated_data: Option<AbyssDungeonGeneratedData>,
    character: CompleteCharacterWithIdWithoutData,
    abyss_progress: AbyssProgressWire,
    inventory: CompleteInventoryUpdate,
    /// The wallet after corpse gold — see [`loot_wallet`].
    #[serde(skip_serializing_if = "Option::is_none")]
    wallet: Option<CompleteWallet>,
}

/// `abyssDungeonGeneratedData` on an `/update` response: retail sent it iff the body
/// carried `abyss_slice_completed` (70 of 70; control: 0 of 637 bodies without one),
/// and it is the floor the run has just advanced to. We sent it on every update,
/// which tells a client that takes the floor hand-over from it (client6 gate A6) to
/// rebuild on every kill.
fn update_generated_data(
    game_data: &blades_lib::game_data::GameData,
    run: &AbyssRun,
    actions: &[AbyssUpdateAction],
) -> Option<AbyssDungeonGeneratedData> {
    actions
        .iter()
        .any(|a| matches!(a, AbyssUpdateAction::AbyssSliceCompleted(_)))
        .then(|| active_floor_generated_data(game_data, run))
        .flatten()
}

/// `wallet` on an `/update` response: retail sent it with `enemy_loot_collected` (135
/// of 144; control 0 of 563 without). In the local retail snapshot the rule is exact:
/// 28 of 28 loot bodies that picked up gold carry it, the one that picked up only a
/// stackable does not. So: present iff this body's corpse loot paid a currency. We
/// never sent it, so the HUD kept showing the gold from before the corpse.
fn loot_wallet(loot: &[RewardGrant], wallet: &CompleteWallet) -> Option<CompleteWallet> {
    loot.iter()
        .any(|grant| !grant.currencies.is_empty())
        .then(|| wallet.clone())
}

#[post("/blades.bgs.services/api/game/v1/public/characters/{character_id}/abysses/current/update")]
pub async fn update_abyss(
    path: web::Path<Uuid>,
    body: Json<UpdateAbyssRequest>,
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
) -> Result<Json<UpdateAbyssResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let character_id = path.into_inner();
    let app_state = app_state.into_inner();
    let mut conn = app_state.db_pool.get().await.unwrap();

    conn.transaction(|mut conn| {
        let app_state = app_state.clone();
        async move {
            let mut entry =
                load_economy_for_update(&mut conn, &session.session, character_id).await?;

            let mut tracker = InventoryChangeTracker::default();
            let character_level = entry.character.0.level as u32;
            // Items in the smithy, for the artifact chance's held set.
            let mut crafting_held = entry.server_state.0.crafting_item_templates();
            // Hidden gear is still held (td-board19): no second copy of an artifact.
            crafting_held.extend(entry.server_state.0.hidden_items.templates());

            if let Some(run) = entry.server_state.0.abyss.as_mut() {
                // A run started before #383 has no character level; band its
                // bonus materials to the character's level from here on.
                if run.character_level == 0 {
                    run.character_level = character_level;
                }
                // Before anything is applied: a replayed kill refuses the whole
                // body, as retail did (spec F5). A replayed loot pays nothing (#939).
                refuse_replayed_actions(run, &body.actions)?;
                reconcile_client_epl(run, session.session.gear_rating(character_id));
                let enemy_loot = collect_enemy_loot(&app_state.game_data, run, &body.actions);
                let looted_inventory = enemy_loot
                    .iter()
                    .any(|grant| !grant.stackable_items.is_empty() || !grant.items.is_empty());
                for grant in &enemy_loot {
                    apply_reward(
                        grant,
                        &mut entry.wallet.0,
                        &mut entry.inventory.0,
                        &mut entry.character.0,
                        &mut tracker,
                    );
                }

                // A revive the player cannot pay for refuses the whole body: nothing
                // charged, `reviveCount` unmoved. Charged after the corpse loot, so a
                // scroll looted in the same body can pay; before `apply_actions`
                // counts the revive.
                let revive_paid = pay_body_revives(
                    run,
                    &body.actions,
                    &mut entry.wallet.0,
                    &mut entry.inventory.0,
                    &mut tracker,
                )?;
                let floors_before = floors_from_100_completed(run);
                apply_actions(&app_state.static_data.abyss, run, &body.actions);
                // The artifact chance counts floors per character, over all runs.
                entry.server_state.0.abyss_floors_from_100 +=
                    floors_from_100_completed(run).saturating_sub(floors_before);

                // Pay every gauge rung the score now reaches, BEFORE the next rung
                // is advertised below — retail moves `abyssFutureRewards` on in the
                // same response that carries the granted `reward`.
                let rung_reward = grant_reached_rungs(
                    run,
                    u64::from(entry.character.0.level),
                    &mut entry.wallet.0,
                    &mut entry.inventory.0,
                    &mut entry.character.0,
                    &mut tracker,
                );
                // HauDrauf's artifact chance (board item 30): after the rungs, so
                // the held set sees a rung's gear.
                let held = artifact_chance_held(
                    &entry.inventory.0,
                    &crafting_held,
                    &entry.server_state.0.deferred_gift_gear,
                );
                let won = roll_abyss_artifacts(
                    generate_seed(character_id),
                    entry.server_state.0.abyss_floors_from_100,
                    &mut entry.server_state.0.abyss_artifact_rolls,
                    u64::from(entry.character.0.level),
                    &held,
                );
                let artifacts = pay_abyss_artifacts(
                    &won,
                    &mut entry.wallet.0,
                    &mut entry.inventory.0,
                    &mut entry.character.0,
                    &mut entry.server_state.0.deferred_gift_gear,
                    now_secs(),
                    &mut tracker,
                );
                let rung_reward = merge_reward_items(rung_reward, artifacts);
                let rung_backpack = rung_reward.as_ref().is_some_and(|reward| {
                    !reward.stackable_items.is_empty() || !reward.items.is_empty()
                });
                if rung_reward
                    .as_ref()
                    .is_some_and(|reward| !reward.chests.is_empty())
                {
                    entry.inventory.0.treasury_version += 1;
                }

                let revive_count = run.revive_count;
                let future_rewards =
                    build_future_rewards(run.score, u64::from(entry.character.0.level), run.seed);
                let abyss_dungeon_generated_data =
                    update_generated_data(&app_state.game_data, run, &body.actions);
                apply_combat_durability(&body.actions, &mut entry.inventory.0, &mut tracker);
                let consumed =
                    apply_item_consumption(&body.actions, &mut entry.inventory.0, &mut tracker);
                // A revive is paid for by the server, not by a client-sent
                // `item_consumed`: all 14 captured abyss revives come back with the
                // Scroll of Revival at its new count (1802 -> 1800 -> 1796, the same
                // 1/2/4 ladder the quest dungeons charge). Charged above.
                let charged_revive = revive_paid.scrolls > 0;

                if looted_inventory || rung_backpack || consumed > 0 || charged_revive {
                    // Retail increments once per inventory-mutating request, not once
                    // per action in the batch.
                    entry.inventory.0.backpack_version += 1;
                }

                save_economy(&mut conn, character_id, &entry).await?;

                let inv = entry.inventory.0.generate_client_update(&tracker);
                // A gem-paid revive moved the wallet too (inferred: retail's 14 abyss
                // revives were all scroll-paid and carried no wallet).
                let wallet = loot_wallet(&enemy_loot, &entry.wallet.0)
                    .or_else(|| (revive_paid.gems > 0).then(|| entry.wallet.0.clone()));

                Ok::<_, BladeApiError>(Json(UpdateAbyssResponse {
                    reward: rung_reward,
                    abyss_future_rewards: future_rewards,
                    abyss_dungeon_generated_data,
                    character: CompleteCharacterWithIdWithoutData {
                        id: character_id,
                        character: entry.character.0,
                    },
                    abyss_progress: AbyssProgressWire { revive_count },
                    inventory: inv,
                    wallet,
                }))
            } else {
                // No active run — lenient: return empty progress rather than 404.
                let inv = entry.inventory.0.generate_client_update(&tracker);
                Ok::<_, BladeApiError>(Json(UpdateAbyssResponse {
                    reward: None,
                    // No active run: nothing to advertise against.
                    abyss_future_rewards: Vec::new(),
                    abyss_dungeon_generated_data: None,
                    character: CompleteCharacterWithIdWithoutData {
                        id: character_id,
                        character: entry.character.0,
                    },
                    abyss_progress: AbyssProgressWire { revive_count: 0 },
                    inventory: inv,
                    wallet: None,
                }))
            }
        }
        .scope_boxed()
    })
    .await
}

// ────────────────────────────────────────────────────────────────────────────
// POST /abysses/current/end
// ────────────────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EndAbyssRequest {
    #[serde(default)]
    #[allow(dead_code)]
    actions: Vec<Value>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct EndAbyssResponse {
    reward: RewardGrant,
    character: CompleteCharacterWithIdWithoutData,
    /// Present iff the reward paid a currency: retail sent it in 15 of 18 `/end`s, and
    /// the three without paid no gold (`{}` once, `stackableItems` only twice).
    #[serde(skip_serializing_if = "Option::is_none")]
    wallet: Option<CompleteWallet>,
    inventory: CompleteInventoryUpdate,
}

/// `wallet` on `/end`: only when the reward paid a currency (see [`EndAbyssResponse`]).
fn end_wallet(reward: &RewardGrant, wallet: &CompleteWallet) -> Option<CompleteWallet> {
    (!reward.currencies.is_empty()).then(|| wallet.clone())
}

/// The top floor: `AbyssScaling._perFloorData` has 150 rows, floors 0..=149, and the
/// client's floor menu offers at most `FloorCount - 1` (`GetFloorIndices`). Retail's
/// `maximumAbyssLevelReached` never exceeded it (highest of 18 captured: 149, from a
/// run started at 90), while a run started at 149 is served floors up to 298.
const TOP_FLOOR: u32 = RUN_FLOORS - 1;

/// `maximumAbyssLevelReached` after `/end`: `max(previous, highest floor entered)`,
/// capped at [`TOP_FLOOR`]. The highest floor entered is the last completed slice's
/// floor, which is `start + count(abyss_slice_completed) - 1` (18 of 18 retail): the
/// client posts the action on ENTERING a floor.
fn record_after_end(previous: u16, run: Option<&AbyssRun>) -> u16 {
    let entered = run
        .and_then(|r| r.slices.iter().filter(|s| s.completed).last())
        .map_or(0, |s| s.floor_index.min(TOP_FLOOR));
    previous.max(entered as u16)
}

#[post("/blades.bgs.services/api/game/v1/public/characters/{character_id}/abysses/current/end")]
pub async fn end_abyss(
    path: web::Path<Uuid>,
    _body: Json<EndAbyssRequest>,
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
) -> Result<Json<EndAbyssResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let character_id = path.into_inner();
    let app_state = app_state.into_inner();
    let mut conn = app_state.db_pool.get().await.unwrap();

    conn.transaction(|mut conn| {
        let app_state = app_state.clone();
        async move {
            let mut entry =
                load_economy_for_update(&mut conn, &session.session, character_id).await?;

            entry.character.0.maximum_abyss_level_reached = record_after_end(
                entry.character.0.maximum_abyss_level_reached,
                entry.server_state.0.abyss.as_ref(),
            );
            entry.character.0.version += 1;

            // Sum the per-floor base rewards, each scaled by how far that floor's
            // difficulty sat above the level the run started at. Lenient: no active run
            // → no reward.
            let reward = match entry.server_state.0.abyss.as_ref() {
                Some(run) => end_reward(
                    &app_state.static_data.abyss,
                    run,
                    u64::from(entry.character.0.level),
                ),
                None => RewardGrant::default(),
            };

            let mut tracker = InventoryChangeTracker::default();
            apply_reward(
                &reward,
                &mut entry.wallet.0,
                &mut entry.inventory.0,
                &mut entry.character.0,
                &mut tracker,
            );
            if !reward.stackable_items.is_empty() || !reward.items.is_empty() {
                entry.inventory.0.backpack_version += 1;
            }

            // Clear the run.
            entry.server_state.0.abyss = None;

            let inv = entry.inventory.0.generate_client_update(&tracker);
            let wallet = end_wallet(&reward, &entry.wallet.0);
            let character = entry.character.0.clone();

            save_economy(&mut conn, character_id, &entry).await?;

            Ok::<_, BladeApiError>(Json(EndAbyssResponse {
                reward,
                character: CompleteCharacterWithIdWithoutData {
                    id: character_id,
                    character,
                },
                wallet,
                inventory: inv,
            }))
        }
        .scope_boxed()
    })
    .await
}

// ────────────────────────────────────────────────────────────────────────────
// Helpers
// ────────────────────────────────────────────────────────────────────────────

/// Load the character economy entry (read-only — no row lock).
async fn load_economy(
    conn: &mut diesel_async::AsyncPgConnection,
    session: &crate::session::Session,
    character_id: Uuid,
) -> Result<CharacterDbEntryEconomy, BladeApiError> {
    let _ = check_permission_for_character_and_get_it(conn, session, character_id).await?;

    use crate::schema::characters;
    let entry = characters::table
        .filter(characters::id.eq(character_id))
        .filter(characters::user_id.eq(session.user_id))
        .select(CharacterDbEntryEconomy::as_select())
        .load(conn)
        .await?
        .into_iter()
        .next()
        .ok_or_else(BladeApiError::unauthorized)?;
    Ok(entry)
}

/// Load the character economy entry with a FOR NO KEY UPDATE row lock (inside txn).
async fn load_economy_for_update(
    conn: &mut diesel_async::AsyncPgConnection,
    session: &crate::session::Session,
    character_id: Uuid,
) -> Result<CharacterDbEntryEconomy, BladeApiError> {
    use crate::schema::characters;
    let entry = characters::table
        .filter(characters::id.eq(character_id))
        .filter(characters::user_id.eq(session.user_id))
        .select(CharacterDbEntryEconomy::as_select())
        .for_no_key_update()
        .load(conn)
        .await?
        .into_iter()
        .next()
        .ok_or_else(BladeApiError::unauthorized)?;
    Ok(entry)
}

/// Write the economy entry back.
async fn save_economy(
    conn: &mut diesel_async::AsyncPgConnection,
    character_id: Uuid,
    entry: &CharacterDbEntryEconomy,
) -> Result<(), BladeApiError> {
    use crate::schema::characters;
    diesel::update(characters::table)
        .filter(characters::id.eq(character_id))
        .set(entry)
        .execute(conn)
        .await?;
    Ok(())
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Deterministic seed from character UUID (XOR of upper/lower 64-bit halves).
fn generate_seed(character_id: Uuid) -> i64 {
    let b = character_id.as_bytes();
    let hi = i64::from_le_bytes(b[0..8].try_into().unwrap());
    let lo = i64::from_le_bytes(b[8..16].try_into().unwrap());
    hi ^ lo
}

/// The seed of ONE run: the character's seed mixed with a per-run `nonce` (random
/// at `/start`), folded into an `i32`.
///
/// Retail gave every run its own seed — the same character's two captured runs
/// carried 842607555, then 1458169631 — and every captured seed fits an `int`,
/// which is what the client's `ResponseAbyssData._seed` is. A seed from the
/// character id alone handed every run of a character the same draw at every
/// rung and the same deep-floor dungeons (#294).
fn generate_run_seed(character_id: Uuid, nonce: u64) -> i64 {
    let mut z = (generate_seed(character_id) as u64 ^ nonce).wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    i64::from(z as u32 as i32)
}

/// The FALLBACK pick for a deep floor (past the fixed slices), used only when
/// `abyss.json` has no `abyssSlices` — see [`retail_deep_floors`], which replaced it.
/// Its bands and tiers were designed, not measured: floors 80-149 came out a third
/// Liches Outcast Nether and a quarter dragons, and floors past 150 (no band) cycled
/// `randomPool`, Atronach and Dremora only (#294).
///
/// When `dungeonPool` + `depthBands` are loaded: seeded weighted-random over the pool,
/// each dungeon weighted by `depthBands[floor].tierWeights[ monsterTiers[dungeon] ]`, so
/// weak monsters cluster in shallow bands and tough monsters deep. Candidates with a tier
/// that carries no weight in the floor's band are excluded. The seed is `(seed, floor)`,
/// so a resumed run reproduces the same per-floor content (the resume-determinism the
/// `build_slices_from_resumes_at_requested_floor` test locks in).
///
/// Falls back — in order — to: the legacy `randomPool` cycling (`(seed + abs) % len`) when
/// the new data is absent or yields no weighted candidate; else the last fixed slice; else
/// the nil UUID (only if there is no data at all — never panics).
fn pick_deep_dungeon(
    static_abyss: &blades_lib::static_data::AbyssStaticData,
    seed: i64,
    floor: u32,
    abs: usize,
) -> Uuid {
    // Preferred path: seeded weighted-random over the depth-weighted dungeon pool.
    if !static_abyss.dungeon_pool.is_empty() {
        if let Some(band) = static_abyss.band_for_floor(floor) {
            // Gather (id, weight) candidates for this floor's band. Iterate the pool in a
            // STABLE (sorted-by-uuid) order so the weighted pick is deterministic
            // regardless of HashMap iteration order.
            let mut candidates: Vec<(Uuid, u32)> = static_abyss
                .dungeon_pool
                .iter()
                .filter_map(|(id, def)| {
                    let tier = static_abyss.dungeon_tier(def)?;
                    let w = band
                        .tier_weights
                        .get(&tier.to_string())
                        .copied()
                        .unwrap_or(0);
                    if w > 0 { Some((*id, w)) } else { None }
                })
                .collect();
            if !candidates.is_empty() {
                candidates.sort_by(|a, b| a.0.cmp(&b.0));
                let total: u64 = candidates.iter().map(|(_, w)| *w as u64).sum();
                // Deterministic roll in [0, total) from (seed, floor).
                let roll = deep_floor_roll(seed, floor) % total;
                let mut acc = 0u64;
                for (id, w) in &candidates {
                    acc += *w as u64;
                    if roll < acc {
                        return *id;
                    }
                }
                // Rounding guard (unreachable given roll < total): last candidate.
                return candidates.last().unwrap().0;
            }
        }
    }

    // Fallback 1: legacy randomPool cycling (unchanged from the original handler).
    if !static_abyss.random_pool.is_empty() {
        let idx = ((seed.unsigned_abs() as usize) + abs) % static_abyss.random_pool.len();
        return static_abyss.random_pool[idx];
    }

    // Fallback 2: repeat the last fixed slice; else nil (no data at all).
    static_abyss
        .fixed_slices
        .last()
        .map(|s| s.dungeon_settings_id)
        .unwrap_or_else(Uuid::nil)
}

/// A family of Abyss dungeons served at a fixed share of deep floors instead of its
/// turn in the shuffle bag: from `from_floor` on, each floor rolls once and serves one
/// of the family's eligible dungeons with probability `share`; otherwise the family is
/// left out of that floor's draw. A dungeon belongs to the family when its `AbyssSlice`
/// name contains `name_token`.
#[derive(Debug, Clone, Copy)]
struct ThinnedFamily {
    name_token: &'static str,
    from_floor: u32,
    share: f64,
}

/// HauDrauf's rule (tracker #487, 2026-11-10): "Im Abgrund bitte die Lichs und
/// Kriegsmeister auf jeweils 1% ab Level 120 setzen." Liches (every `*_Liches*` slice,
/// Liches Outcast Nether included) and Warmasters (`Enemy.Name.Warlord` = "Warmaster":
/// the `*_Warlord*` slices) each fill 1% of floors from floor 120. Retail's table dealt
/// them 9 and 3 of the 33 difficulty-100 dungeons (27% and 9%). NOT retail — a
/// community rule; revert by making this slice empty (`&[]`).
const THINNED_FAMILIES: &[ThinnedFamily] = &[
    ThinnedFamily {
        name_token: "_Liches",
        from_floor: 120,
        share: 0.01,
    },
    ThinnedFamily {
        name_token: "_Warlord",
        from_floor: 120,
        share: 0.01,
    },
];

/// The floor's thinned-family outcome: `Ok(Some(id))` serves that dungeon (the family
/// won its roll), `Ok(None)` means no thinned family applies on this floor, and
/// `Err(excluded)` lists the dungeons to leave out of the bag draw.
fn thinned_family_pick(
    static_abyss: &blades_lib::static_data::AbyssStaticData,
    thinned: &[ThinnedFamily],
    eligible: &std::collections::BTreeMap<Uuid, f64>,
    seed: i64,
    floor: u32,
) -> Result<Option<Uuid>, std::collections::HashSet<Uuid>> {
    let active: Vec<(&ThinnedFamily, Vec<Uuid>)> = thinned
        .iter()
        .filter(|family| floor >= family.from_floor)
        .map(|family| {
            let members: std::collections::BTreeSet<Uuid> = static_abyss
                .abyss_slices
                .iter()
                .filter(|slice| slice.name.contains(family.name_token))
                .map(|slice| slice.dungeon_settings_id)
                .filter(|id| eligible.contains_key(id))
                .collect();
            (family, members.into_iter().collect())
        })
        .filter(|(_, members): &(_, Vec<Uuid>)| !members.is_empty())
        .collect();
    if active.is_empty() {
        return Ok(None);
    }
    // An independent roll per floor, so the bag's own sequence is untouched.
    let roll = deep_floor_roll(seed ^ 0x0487_0487, floor);
    let u = (roll >> 11) as f64 / (1u64 << 53) as f64;
    let mut cumulative = 0.0;
    for (family, members) in &active {
        cumulative += family.share;
        if u < cumulative {
            let which = deep_floor_roll(seed ^ 0x0487_1487, floor) as usize % members.len();
            return Ok(Some(members[which]));
        }
    }
    Err(active
        .into_iter()
        .flat_map(|(_, members)| members)
        .collect())
}

/// The dungeons retail's own table serves on deep floors `first_floor..=last_floor`
/// of a run at `initial_player_level` (#294). One entry per floor; `None` where the
/// table has nothing eligible (never for difficulties 1-100), and an empty list when
/// `abyss.json` carries no `abyssSlices` — both fall back to [`pick_deep_dungeon`].
///
/// THE RULE, from the client's `AbyssSlice` assets checked against the 3,900 slices
/// of 26 captured retail runs:
///
/// * a slice is ELIGIBLE on a floor when its `levelRange` contains the floor's
///   `difficultyLevel` (3,900 of 3,900 captured slices are), its `randomWeight` is
///   above 0 (the `Forest_*` slices are 0 and never appear), and its required quest is
///   completed (the level 4-38 runs never got any of the quest-gated deep dungeons);
/// * the eligible DUNGEONS are dealt from a shuffle bag: drawn by weight, each once
///   before any repeats. Retail's per-dungeon counts are flat — the 2,730
///   difficulty-100 floors of the 20 runs with every quest done fit equal shares of
///   the 33 eligible dungeons (chi-square 7 on 32 df) and not the weights (37) — and a
///   dungeon rarely recurs within a few floors (0.3% of repeat gaps are 1-3 floors;
///   independent draws give 11%, the bag 0.6%).
///
/// From floor `ipl + 14` every floor is difficulty 100, where 33 dungeons are eligible:
/// Dremora, Atronach and mixed Atronach/Dremora (15), Skeletons (6), Liches Outcast
/// Nether (5), Liches (4) and Warlord (3) — no dragon, whose slices stop at 95-99.
///
/// The bag makes floor N depend on the floors before it, so the walk always starts at
/// the first deep floor: a run resumed at floor N gets the floor-N dungeon a fresh run
/// would have reached.
fn retail_deep_floors(
    static_abyss: &blades_lib::static_data::AbyssStaticData,
    seed: i64,
    first_floor: u32,
    last_floor: u32,
    initial_player_level: u32,
    has_completed: &dyn Fn(Uuid) -> bool,
    thinned: &[ThinnedFamily],
) -> Vec<Option<Uuid>> {
    if static_abyss.abyss_slices.is_empty() || last_floor < first_floor {
        return Vec::new();
    }
    let mut dealt: std::collections::HashSet<Uuid> = std::collections::HashSet::new();
    (first_floor..=last_floor)
        .map(|floor| {
            let difficulty = slice_difficulty(floor, initial_player_level);
            // Eligible dungeons in a stable (uuid) order; a dungeon two slices share
            // (Stone_Liches_2Rooms) is ONE dungeon — retail served it no more often
            // than the rest.
            let mut eligible: std::collections::BTreeMap<Uuid, f64> = Default::default();
            for slice in &static_abyss.abyss_slices {
                if slice.random_weight > 0.0
                    && (slice.min_level..=slice.max_level).contains(&difficulty)
                    && slice
                        .required_quest_id
                        .is_none_or(|quest| has_completed(quest))
                {
                    let weight = eligible.entry(slice.dungeon_settings_id).or_insert(0.0);
                    *weight = weight.max(slice.random_weight);
                }
            }
            if eligible.is_empty() {
                return None;
            }
            match thinned_family_pick(static_abyss, thinned, &eligible, seed, floor) {
                Ok(Some(pick)) => return Some(pick),
                Ok(None) => {}
                Err(excluded) => {
                    if eligible.keys().any(|id| !excluded.contains(id)) {
                        eligible.retain(|id, _| !excluded.contains(id));
                    }
                }
            }
            let mut bag: Vec<(Uuid, f64)> = eligible
                .iter()
                .filter(|(id, _)| !dealt.contains(*id))
                .map(|(id, w)| (*id, *w))
                .collect();
            if bag.is_empty() {
                dealt.clear();
                bag = eligible.into_iter().collect();
            }
            let total: f64 = bag.iter().map(|(_, w)| w).sum();
            let mut x = (deep_floor_roll(seed, floor) >> 11) as f64 / (1u64 << 53) as f64 * total;
            let mut pick = bag[bag.len() - 1].0;
            for (id, weight) in &bag {
                if x < *weight {
                    pick = *id;
                    break;
                }
                x -= weight;
            }
            dealt.insert(pick);
            Some(pick)
        })
        .collect()
}

/// Whether the character has completed `quest`, read from `character.completedQuests`
/// (an object keyed by quest id; a missing or non-object value completes nothing).
fn completed_quest_gate(completed_quests: &serde_json::Value) -> impl Fn(Uuid) -> bool + '_ {
    move |quest: Uuid| completed_quests.get(quest.to_string()).is_some()
}

/// Deterministic 64-bit roll from `(seed, floor)` (splitmix64-style finalizer). Same
/// inputs → same roll, so resume-at-floor and a fresh full run agree per absolute floor.
fn deep_floor_roll(seed: i64, floor: u32) -> u64 {
    let mut z = (seed as u64)
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .wrapping_add(floor as u64)
        .wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Build a slice list resuming from floor `start_floor` (1-based), producing floors
/// `start_floor ..< start_floor + n_from_start` (capped so `floor_index` never exceeds
/// `total`). Slice `k` represents ABSOLUTE floor `start_floor + k`, so the run's
/// `current_floor_index: 0` resumes at the requested depth — fixing the "abyss restarts
/// at floor 1" bug where `startingDifficulty` was ignored.
///
/// Each slice's content is chosen by its ABSOLUTE floor (floor `f`, 0-based `f-1`): the
/// first `fixed.len()` absolute floors come from the fixed list, the rest cycle the
/// random pool deterministically by seed — so resuming at floor N yields the SAME
/// per-floor content a fresh full run would have at floor N.
fn build_slices_from(
    static_abyss: &blades_lib::static_data::AbyssStaticData,
    seed: i64,
    total: usize,
    start_floor: u32,
    initial_player_level: u32,
    has_completed: &dyn Fn(Uuid) -> bool,
) -> Vec<AbyssSliceEntry> {
    build_slices_from_with(
        static_abyss,
        seed,
        total,
        start_floor,
        initial_player_level,
        has_completed,
        THINNED_FAMILIES,
    )
}

/// [`build_slices_from`] with an explicit thinned-family rule (`&[]` = retail's table).
fn build_slices_from_with(
    static_abyss: &blades_lib::static_data::AbyssStaticData,
    seed: i64,
    total: usize,
    start_floor: u32,
    initial_player_level: u32,
    has_completed: &dyn Fn(Uuid) -> bool,
    thinned: &[ThinnedFamily],
) -> Vec<AbyssSliceEntry> {
    let start_floor = start_floor.max(1);
    // Number of slices remaining from `start_floor` to the top (`total`).
    let remaining = (total as u32).saturating_sub(start_floor - 1) as usize;
    let mut slices = Vec::with_capacity(remaining);
    let first_deep_floor = static_abyss.fixed_slices.len() as u32 + 1;
    let retail = retail_deep_floors(
        static_abyss,
        seed,
        first_deep_floor,
        total as u32,
        initial_player_level,
        has_completed,
        thinned,
    );
    for k in 0..remaining {
        let floor = start_floor + k as u32; // absolute 1-based floor
        let abs = (floor - 1) as usize; // absolute 0-based floor
        // The difficulty is relative to the run's `initialPlayerLevel`, never a
        // per-floor constant — see [`slice_difficulty`].
        let diff = slice_difficulty(floor, initial_player_level);
        let dungeon_uuid = if abs < static_abyss.fixed_slices.len() {
            static_abyss.fixed_slices[abs].dungeon_settings_id
        } else if let Some(Some(id)) = retail.get((floor - first_deep_floor) as usize) {
            // Deep floor: retail's own slice table (#294).
            *id
        } else {
            // No `abyssSlices` in the static file: the older designed picker.
            pick_deep_dungeon(static_abyss, seed, floor, abs)
        };
        slices.push(AbyssSliceEntry {
            dungeon_settings_id: dungeon_uuid,
            difficulty_level: diff,
            hardcore: false,
            // slice_index / floor_index are ABSOLUTE (not k-relative): a resumed run's
            // first slice is floor `start_floor` with slice_index `start_floor-1`, so the
            // client shows the correct depth.
            slice_index: floor - 1,
            floor_index: floor,
            completed: false,
            enemy_killed: false,
        });
    }
    slices
}

/// `AbyssScaling._abyssScalingCurve[k].difficultyOffset` for k = 0..14, the full asset
/// (`deploy/static/abyss.json` stores only the first six rows, the ones whose gold/XP
/// multiplier differs; the rest repeat x6). Cross-checked against the independent
/// extraction in blades-capture `reference/game-defs/abyss.json` `scaling_curve`.
const DIFFICULTY_OFFSETS: [u32; 15] = [0, 2, 4, 6, 10, 14, 18, 24, 32, 40, 50, 60, 72, 84, 99];

/// The highest difficulty retail ever generated: every captured slice from floor
/// `initialPlayerLevel + 14` upward is exactly 100, out to floor 239.
const MAX_SLICE_DIFFICULTY: u32 = 100;

/// The `difficultyLevel` of absolute floor `floor` in a run started at
/// `initial_player_level` — retail's rule, which matches all 450 slices of the three
/// captured `/start`s (initialPlayerLevel 10 from floor 1, 11 from floor 15, 75 from
/// floor 90) and the initialPlayerLevel-4 run (1,2,3,4,6,8,10,14,18 on floors 1-9):
///
/// * floors at or below the player's level are their own number;
/// * floor `ipl + k` is `ipl + DIFFICULTY_OFFSETS[k]` — the gold/XP bonus curve's own
///   offsets, so floor `ipl + k` pays curve row k, which is the row the client's
///   `AbyssScaling.GetGoldAndXPBonusMultipliers(floorIndex, initialPlayerLevel)` shows;
/// * capped at [`MAX_SLICE_DIFFICULTY`].
///
/// This used to be a fixed ladder (1..10, 12, 14, 16, 20, 24, ... 100) copied from the
/// one captured run that happened to have initialPlayerLevel 10, ramping on to 400 past
/// floor 24. For any other player the bonus started on the wrong floor: at
/// initialPlayerLevel 9, floor 10 paid x1.25 while the client showed x2, floor 11 x2
/// against x3 — the multiplier arriving a floor late (#312) — and above 10 it arrived
/// early. Past floor 24 enemies ran up to level 400 where retail stops at 100.
fn slice_difficulty(floor: u32, initial_player_level: u32) -> u32 {
    let difficulty = if floor <= initial_player_level {
        floor
    } else {
        let k = ((floor - initial_player_level) as usize).min(DIFFICULTY_OFFSETS.len() - 1);
        initial_player_level + DIFFICULTY_OFFSETS[k]
    };
    difficulty.min(MAX_SLICE_DIFFICULTY)
}

/// `job_pools.json` `globals.initialEplByPlayerLevel` as of 2026-10-03 — (character level,
/// retail EPL), measured from the 2026-06-07 retail job boards. The fallback when the
/// static file lacks the table; a test keeps the two identical.
const RETAIL_EPL_BY_LEVEL: [(u32, u32); 34] = [
    (1, 1),
    (2, 2),
    (3, 4),
    (4, 7),
    (5, 7),
    (6, 7),
    (7, 10),
    (8, 10),
    (10, 12),
    (15, 17),
    (17, 19),
    (18, 20),
    (19, 21),
    (20, 22),
    (21, 23),
    (22, 24),
    (23, 25),
    (24, 26),
    (25, 26),
    (26, 28),
    (27, 30),
    (28, 31),
    (29, 32),
    (30, 33),
    (31, 34),
    (40, 45),
    (41, 46),
    (42, 47),
    (43, 48),
    (57, 60),
    (62, 63),
    (79, 75),
    (86, 78),
    (100, 84),
];

/// The `initialPlayerLevel` a run is started at: our estimate of the client's Effective
/// Player Level, which is what the client scores kills and shows bonuses against (module
/// docs). Retail's server sent the client's exact EPL; it blends the character level with
/// the gear's, and we do not compute that blend. The estimate is the retail-measured EPL
/// by character level (`job_pools.json` `globals.initialEplByPlayerLevel`, the job boards'
/// `jobSetup.initialEPL` — the same quantity), linearly interpolated between measured
/// levels and rounded. Exact on seven of the ten captured Abyss `/start` pairs and within
/// 3 of the rest (8→10 for 11, 38→43 for 40, 66→66 for 67) — the character level misses
/// all ten, by up to 16. Never more than [`CLIENT_EPL_MARGIN`] below a captured pair,
/// which is the direction that would put the server's gauge ahead of the client's.
///
/// The level-100 end of this is what deep runs need. Every floor from `ipl + 14` up is
/// difficulty 100; with the character level (100) as ipl the server scored those kills
/// same-level, 10 apiece, while a client at a retail EPL (83-84 at level 100) scored them
/// 30 — and the gauge stuck on the first rung the client reached alone (#294). So a
/// static file without the table falls back to [`RETAIL_EPL_BY_LEVEL`], never to the
/// character level.
fn initial_player_level(job_pools: &serde_json::Value, character_level: u32) -> u32 {
    let level = character_level.max(1);
    let from_static: Option<Vec<(u32, u32)>> = job_pools
        .get("globals")
        .and_then(|g| g.get("initialEplByPlayerLevel"))
        .and_then(serde_json::Value::as_object)
        .map(|table| {
            table
                .iter()
                .filter_map(|(k, v)| Some((k.parse().ok()?, u32::try_from(v.as_u64()?).ok()?)))
                .collect()
        })
        .filter(|points: &Vec<(u32, u32)>| !points.is_empty());
    let mut points = from_static.unwrap_or_else(|| {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            log::warn!(
                "abyss: job_pools.json has no globals.initialEplByPlayerLevel; \
                 starting runs from the compiled-in retail EPL table"
            )
        });
        RETAIL_EPL_BY_LEVEL.to_vec()
    });
    points.sort_unstable();
    let below = points.iter().rev().find(|(at, _)| *at <= level).copied();
    let above = points.iter().find(|(at, _)| *at >= level).copied();
    let epl = match (below, above) {
        (Some((lo, lo_epl)), Some((hi, hi_epl))) if hi > lo => {
            let t = f64::from(level - lo) / f64::from(hi - lo);
            (f64::from(lo_epl) + t * (f64::from(hi_epl) - f64::from(lo_epl))).round() as u32
        }
        (Some((_, epl)), _) | (None, Some((_, epl))) => epl,
        (None, None) => level,
    };
    epl.max(1)
}

/// How far a client-reported `gear_rating` may sit from the [`initial_player_level`]
/// estimate and still be believed. Retail's ten captured (level → EPL) pairs sit within 3
/// of the estimate; the band is wide enough for a player whose gear lags or leads their
/// level by a lot, and stops a doctored analytics batch from claiming an EPL of 1 at level
/// 100 to pump the gauge.
const REPORTED_EPL_BAND: u32 = 20;

/// The `initialPlayerLevel` a run starts at: the client's own Effective Player Level when
/// its analytics reported one (`gear_rating`, [`crate::analytics`]) within
/// [`REPORTED_EPL_BAND`] of the estimate, else the estimate.
///
/// Why the reported number matters (#360): the client scores each kill
/// `GetKillScore(enemyLevel - EPL)`, and below the player's level that table falls off a
/// cliff (delta -1 → 10, -7 → 1). A level-20 character starting low is estimated at EPL
/// 22; a client whose gear puts it at 16 scores its floor-10..21 kills 2-10x what the
/// server books, reaches rungs 50, 70, 95 while the server is still short of 50, and its
/// gauge sits full for the rest of the run — "never advances past the first reward".
/// Retail's server sent the client's exact EPL, so the two never disagreed.
fn run_initial_player_level(estimate: u32, reported: Option<u32>) -> u32 {
    reported
        .filter(|epl| *epl >= 1 && epl.abs_diff(estimate) <= REPORTED_EPL_BAND)
        .unwrap_or(estimate)
}

/// Whether a run's `initial_player_level` is the client's own reported EPL — then the
/// server scores its kills exactly as the client does (#8) — rather than the estimate,
/// which a report outside [`REPORTED_EPL_BAND`] also falls back to.
fn is_client_epl(reported: Option<u32>, initial_player_level: u32) -> bool {
    reported == Some(initial_player_level)
}

/// Drop a run back onto the never-ahead margin, for good, once the client's EPL may no
/// longer be the one it started at.
///
/// The client does not keep the `/start` EPL: `AbyssController.NotifyStart` (RVA
/// 0x1C80170) rewrites `_initialPlayerLevel` (`str w20, [x19, 0xd0]`) from
/// `GameplayManager.EffectivePlayerLevel` on every level load, reloads included, and
/// does not persist it. A level-up or a gear change mid-run therefore moves the
/// client's scoring, and exact scoring tolerates no drift: one level is enough for
/// the server to pay a rung before the client's gauge reaches it, the #312 stall.
/// So exact scoring holds only while the session still reports the run's EPL; a new
/// report, or none (a relaunched client has not sent one yet), ends it. Never turned
/// back on: an early rung cannot be taken back, a late one only toasts twice (#8).
fn reconcile_client_epl(run: &mut AbyssRun, reported: Option<u32>) {
    if run.client_epl_reported && !is_client_epl(reported, run.initial_player_level) {
        run.client_epl_reported = false;
    }
}

/// How many floors one run is served with — retail's length for every start floor.
const RUN_FLOORS: u32 = 150;

/// A sanity cap on `startingDifficulty`. Retail measured a start at floor 90 (run to
/// 239); the cap only stops a bogus request from building absurd floor numbers.
const MAX_START_FLOOR: u32 = 10_000;

/// The slice list a run is SERVED with, retail's shape: [`RUN_FLOORS`] floors starting
/// at `start_floor`, `sliceIndex` = array position, `floorIndex` = `start_floor` +
/// position, nothing pre-completed.
///
/// #356 served all 150 floors from floor 1 and marked those below the start floor
/// `completed`, on the theory that the client starts at the first uncompleted slice.
/// It does not — the client parses only `dungeonSettingsId`, `difficultyLevel`,
/// `hardcore` and `floorIndex`, and builds from position 0 — so a floor-149 start put
/// the player on floor 1 while the server tracked floor 149 (#294).
///
/// Content is per ABSOLUTE floor, so floor 78 of a run started at 78 is the same
/// dungeon as floor 78 of a fresh run, and the same difficulty at the same
/// `initial_player_level` ([`slice_difficulty`]).
fn build_run_slices(
    static_abyss: &blades_lib::static_data::AbyssStaticData,
    seed: i64,
    start_floor: u32,
    initial_player_level: u32,
    has_completed: &dyn Fn(Uuid) -> bool,
) -> Vec<AbyssSliceEntry> {
    build_run_slices_with(
        static_abyss,
        seed,
        start_floor,
        initial_player_level,
        has_completed,
        THINNED_FAMILIES,
    )
}

/// [`build_run_slices`] with an explicit thinned-family rule (`&[]` = retail's table).
fn build_run_slices_with(
    static_abyss: &blades_lib::static_data::AbyssStaticData,
    seed: i64,
    start_floor: u32,
    initial_player_level: u32,
    has_completed: &dyn Fn(Uuid) -> bool,
    thinned: &[ThinnedFamily],
) -> Vec<AbyssSliceEntry> {
    let start_floor = start_floor.max(1);
    let last_floor = start_floor + RUN_FLOORS - 1;
    let mut slices = build_slices_from_with(
        static_abyss,
        seed,
        last_floor as usize,
        start_floor,
        initial_player_level,
        has_completed,
        thinned,
    );
    for (position, slice) in slices.iter_mut().enumerate() {
        slice.slice_index = position as u32;
    }
    slices
}

/// Build `n` slices for a FRESH run (floor 1 upward). Thin wrapper over
/// [`build_slices_from`] with `start_floor = 1` — preserves the original behaviour /
/// call sites and keeps the existing unit tests meaningful.
#[cfg(test)]
fn build_slices(
    static_abyss: &blades_lib::static_data::AbyssStaticData,
    seed: i64,
    n: usize,
) -> Vec<AbyssSliceEntry> {
    build_slices_from(static_abyss, seed, n, 1, TEST_IPL, &ALL_QUESTS)
}

/// A character that has finished every quest (the slice-building tests' default).
#[cfg(test)]
const ALL_QUESTS: fn(Uuid) -> bool = |_| true;

/// The initialPlayerLevel the slice-building tests run at — the captured run's.
#[cfg(test)]
const TEST_IPL: u32 = 10;

/// Convert a server-side `AbyssRun` to the wire shape.
fn run_to_wire(run: &AbyssRun, character_level: u64) -> AbyssWire {
    let slices = run
        .slices
        .iter()
        .map(|s| AbyssSliceWire {
            dungeon_settings_id: s.dungeon_settings_id,
            difficulty_level: s.difficulty_level,
            hardcore: s.hardcore,
            slice_index: s.slice_index,
            floor_index: s.floor_index,
            completed: s.completed,
            enemy_killed: s.enemy_killed,
        })
        .collect();

    AbyssWire {
        slices,
        revive_count: run.revive_count,
        initial_player_level: run.initial_player_level,
        seed: run.seed,
        score: run.score,
        algorithm_version: run.algorithm_version,
        version: run.version,
        abyss_future_rewards: build_future_rewards(run.score, character_level, run.seed),
        current_state: None,
        enemy_status: None,
    }
}

/// The future rewards to advertise: the NEXT rung this run has not reached.
///
/// This used to map the whole of `static_data.abyss.future_rewards` onto the
/// wire, which was only ever correct by accident — that list holds ONE rung, so
/// a run past score 35 was advertised the same reward for the rest of its life
/// and the nine rungs above it did not exist (#172). Retail sends exactly one
/// entry, the next unreached rung, in 707 of 707 captured responses.
///
/// The ladder and its contents now come from the mined corpus in
/// `blades_lib::features::abyss_rewards`, which also knows that the two chest
/// rungs are deterministic and cut to the player's own level.
fn build_future_rewards(
    score: f64,
    character_level: u64,
    run_seed: i64,
) -> Vec<AbyssFutureRewardWire> {
    abyss_rewards::next_future_reward(score, character_level, run_seed)
        .map(|(score, reward)| AbyssFutureRewardWire { score, reward })
        .into_iter()
        .collect()
}

/// Generated dungeon data for ONE abyss floor, built from that floor's ACTUAL
/// dungeon.
///
/// WHY THIS IS NOT A CONSTANT ANY MORE
///
/// This used to return a hard-coded stub whose two spawn groups
/// (`c41668b3…`, `9a057ca6…`) exist only in the floor-1 dungeon
/// `663053f0…`. The client looks each generated id up as it populates the
/// level, so on any other floor nothing resolved: no enemies spawned, no
/// `enemy_killed` action was ever sent, and the run could not advance.
///
/// That was not theoretical. Of the seven live runs in prod, the only one
/// making progress was a fresh floor-1 run; the six that had resumed deeper
/// (floors 30, 43, 78, 149…) all sat at `currentFloorIndex: 0` with zero
/// floors completed — the reported "abyss just hung".
///
/// Enemy level comes from the slice's own `difficulty_level`, which the floor
/// ramp already produces (1 at floor 1, 400 near the top). The stub said every
/// enemy was level 1, which is also why a deep floor would have been trivial
/// had it spawned at all.
///
/// `None` when the floor's dungeon is missing from `parsed.json`; the caller
/// serves an empty body rather than data for the wrong dungeon, because the
/// wrong dungeon is what caused the hang.
/// An empty body, for a floor whose dungeon is not in `parsed.json`.
///
/// Deliberately empty rather than a stand-in from some other dungeon: ids from
/// the wrong dungeon are precisely what hung the run, and an empty body at
/// least fails visibly instead of silently pointing the client at enemies that
/// are not there.
fn empty_generated_data() -> DungeonGeneratedData {
    DungeonGeneratedData {
        enemy_generated_data: Default::default(),
        chest_generated_data: Default::default(),
        item_generated_data: Default::default(),
        algorithm_version: 1,
        version: 0,
    }
}

/// The generated data of one floor of a run — the ONE place it is built, so the
/// data served to the client and the corpse loot paid at `/update` agree.
///
/// Corpses roll retail's Abyss loot (gold, the odd Atronite; report #381), seeded
/// by the run so two runs through the same floor do not drop the same things --
/// plus, NOT retail, the owner-approved bonus material of #383, banded to
/// `character_level` (0: none).
fn floor_generated_data(
    game_data: &blades_lib::game_data::GameData,
    slice: &AbyssSliceEntry,
    run_seed: i64,
    character_level: u32,
) -> Option<DungeonGeneratedData> {
    blades_lib::util::dungeon::generate_for_abyss_floor(
        game_data,
        &slice.dungeon_settings_id,
        run_seed as u64,
        slice.difficulty_level as i64,
        (character_level > 0).then_some(i64::from(character_level)),
    )
}

fn active_floor_generated_data(
    game_data: &blades_lib::game_data::GameData,
    run: &AbyssRun,
) -> Option<AbyssDungeonGeneratedData> {
    run.slices
        .get(run.current_floor_index)
        .and_then(|slice| floor_generated_data(game_data, slice, run.seed, run.character_level))
        .map(|inner| AbyssDungeonGeneratedData {
            quest_id: Uuid::parse_str(ABYSS_QUEST_ID).unwrap(),
            inner,
        })
}

fn abyss_enemy_key(
    floor_index: u32,
    spawn_group_id: Uuid,
    spawner_index: usize,
    enemy_index: usize,
) -> String {
    format!("{floor_index}:{spawn_group_id}:{spawner_index}:{enemy_index}")
}

/// Retail's DUNGEON service, which also answers the Abyss's `/update`.
const DUNGEON_SERVICE_ID: u64 = 110;
/// `110_200 ENEMY_SPAWN_GROUP_DOES_NOT_EXIST` — what retail answered to an
/// `enemy_killed` for an enemy its `/current` already listed as killed.
const ENEMY_SPAWN_GROUP_DOES_NOT_EXIST: u64 = 200;
// Retail answered a replayed `enemy_loot_collected` with `110_300
// LOOT_INVALID_CURRENCY_AMOUNT`; we answer 200 and pay nothing (#939).

/// Refuse an `/update` that replays a kill the run already holds (spec F5), before
/// anything in the body is applied. A replayed corpse loot is NOT refused: it is
/// answered 200 and pays nothing (#939).
///
/// Retail refused both with HTTP 400: `110/200` on a replayed `enemy_killed` and
/// `110/300` on a replayed `enemy_loot_collected`, each right after a reboot, for
/// enemies its `/current` already listed as killed (n = 2, `docs/client6-abyss-spec.md`
/// section 2.3). We accepted them: the loot was already paid once only, but every
/// replayed kill added its score again, so a resumed run climbed the gauge — and was
/// paid its rungs — on kills it had already been credited.
///
/// Both codes are rows of the client's own `HttpErrorsHandling` table
/// (`sharedassets0.assets` in the shipped APK): `ShowMessage` "Communication error" with
/// the single option `SoftResync`, the same handling as every other DUNGEON row. The
/// retail client survives it: the captured quest-dungeon `110/300` (snapshot
/// 2026-06-07, `api_captures` 49142) is followed by `/sync` and a normal reload of the
/// character, wallet, inventory, `abysses/current` and town, with the refused update
/// never resent. The table's dedicated `110_201 ENEMY_ALREADY_KILLED` is never what
/// retail sent for a replayed Abyss kill, so it is not used; it has the same handling.
///
/// Why loot is different (#939): our client re-sends `enemy_loot_collected` for a
/// corpse it already looted in the middle of a live run — no reboot, no slow response
/// — 24 times on 12 characters in the three days after the loot refusal shipped
/// (often the same floor-1 corpse, `1:c41668b3-…:{0,1}:0`). Each refusal is the "In the
/// name of the Nine" dialog, and after the resync the client posted the next quest
/// dungeon's kills to the Abyss (`enemy_killed for unknown generated enemy`): every one
/// of those warnings in that window follows a refusal. Loot was already idempotent —
/// [`collect_enemy_loot`] pays a corpse once — so the refusal bought nothing. The kill
/// refusal stays: a replayed kill would score again, and it was never hit (0 in 7 days).
///
/// The whole body is refused, as retail refuses a request: nothing in it scores,
/// pays, consumes or advances. A duplicate kill inside one body counts too. Loot of a
/// corpse that was never killed is not a replay and is still ignored silently.
fn refuse_replayed_actions(
    run: &AbyssRun,
    actions: &[AbyssUpdateAction],
) -> Result<(), BladeApiError> {
    let mut active_slice = run.current_floor_index;
    let mut killed = HashSet::new();
    let mut looted = HashSet::new();
    for action in actions {
        let floor_index = run.slices.get(active_slice).map(|s| s.floor_index);
        match action {
            AbyssUpdateAction::EnemyKilled(kill) => {
                let Some(floor_index) = floor_index else {
                    continue;
                };
                let key = abyss_enemy_key(
                    floor_index,
                    kill.spawn_group_id,
                    kill.spawner_index,
                    kill.enemy_index,
                );
                if run.killed_enemies.contains(&key) || !killed.insert(key.clone()) {
                    log::info!("abyss: refused replayed enemy_killed {key} (110/200)");
                    return Err(BladeApiError::new(
                        StatusCode::BAD_REQUEST,
                        DUNGEON_SERVICE_ID,
                        ENEMY_SPAWN_GROUP_DOES_NOT_EXIST,
                    ));
                }
            }
            AbyssUpdateAction::EnemyLootCollected(collected) => {
                let Some(floor_index) = floor_index else {
                    continue;
                };
                let key = abyss_enemy_key(
                    floor_index,
                    collected.spawn_group_id,
                    collected.spawner_index,
                    collected.enemy_index,
                );
                if run.collected_enemy_loot.contains(&key) || !looted.insert(key.clone()) {
                    // Answered 200; `collect_enemy_loot` pays the corpse nothing.
                    log::info!("abyss: ignored replayed enemy_loot_collected {key} (pays nothing)");
                }
            }
            AbyssUpdateAction::AbyssSliceCompleted(_) => {
                // Mirrors `collect_enemy_loot`'s floor pointer.
                if active_slice + 1 < run.slices.len() {
                    active_slice += 1;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Resolve corpse-loot actions against the generated data for the floor on which
/// each action occurred.
///
/// The client is allowed to identify a corpse, never to choose its contents. A
/// kill is recorded only when that identity exists in the server-generated floor;
/// loot is paid only after such a kill and only once. Both sets live in the
/// server-only abyss state, so retries are idempotent and no new client wire keys
/// are introduced.
fn collect_enemy_loot(
    game_data: &blades_lib::game_data::GameData,
    run: &mut AbyssRun,
    actions: &[AbyssUpdateAction],
) -> Vec<RewardGrant> {
    let mut active_slice = run.current_floor_index;
    let run_seed = run.seed;
    let character_level = run.character_level;
    let mut grants = Vec::new();
    // A request commonly carries `enemy_killed` and `enemy_loot_collected` for
    // the same floor. Generate that floor once, not once per action.
    let mut generated_by_slice: HashMap<usize, Option<DungeonGeneratedData>> = HashMap::new();

    for action in actions {
        match action {
            AbyssUpdateAction::EnemyKilled(kill) => {
                let Some(slice) = run.slices.get(active_slice) else {
                    continue;
                };
                let floor_index = slice.floor_index;
                let generated = generated_by_slice.entry(active_slice).or_insert_with(|| {
                    floor_generated_data(game_data, slice, run_seed, character_level)
                });
                let Some(generated) = generated.as_ref() else {
                    continue;
                };
                let enemy = blades_lib::user_data::EnemyIndex::new(
                    kill.spawn_group_id,
                    kill.spawner_index,
                    kill.enemy_index,
                );
                if let Some(data) = generated.get_enemy(&enemy) {
                    run.killed_enemies.insert(abyss_enemy_key(
                        floor_index,
                        kill.spawn_group_id,
                        kill.spawner_index,
                        kill.enemy_index,
                    ));
                    // First kill wins: a replayed `enemy_killed` must not refill a
                    // corpse that was already looted.
                    run.enemy_status.entry(enemy).or_insert_with(|| {
                        killed_status(kill.spawn_group_id, data, kill.time, false)
                    });
                } else {
                    log::warn!(
                        "abyss: enemy_killed for unknown generated enemy {enemy} on floor {}",
                        floor_index
                    );
                }
            }
            AbyssUpdateAction::EnemyLootCollected(collected) => {
                let Some(slice) = run.slices.get(active_slice) else {
                    continue;
                };
                let floor_index = slice.floor_index;
                let key = abyss_enemy_key(
                    floor_index,
                    collected.spawn_group_id,
                    collected.spawner_index,
                    collected.enemy_index,
                );
                if !run.killed_enemies.contains(&key) || run.collected_enemy_loot.contains(&key) {
                    continue;
                }

                let generated = generated_by_slice.entry(active_slice).or_insert_with(|| {
                    floor_generated_data(game_data, slice, run_seed, character_level)
                });
                let Some(generated) = generated.as_ref() else {
                    continue;
                };
                let enemy_index = blades_lib::user_data::EnemyIndex::new(
                    collected.spawn_group_id,
                    collected.spawner_index,
                    collected.enemy_index,
                );
                let Some(enemy) = generated.get_enemy(&enemy_index) else {
                    continue;
                };

                let loot = enemy.merged_loot_table();
                run.collected_enemy_loot.insert(key);
                if let Some(status) = run.enemy_status.get_mut(&enemy_index) {
                    status.loot = LootTableResult::default();
                }
                grants.push(RewardGrant {
                    currencies: loot.currencies,
                    stackable_items: loot.stackable_items,
                    items: loot
                        .item
                        .0
                        .into_iter()
                        .map(|(id, item)| blades_lib::economy::RewardItem { id, item })
                        .collect(),
                    ..RewardGrant::default()
                });
            }
            AbyssUpdateAction::AbyssSliceCompleted(_) => {
                if active_slice + 1 < run.slices.len() {
                    active_slice += 1;
                    // `enemyStatus` is the current floor's only.
                    run.enemy_status.clear();
                }
            }
            _ => {}
        }
    }

    grants
}

/// Pay every score-gauge rung the run has reached and not yet been paid (#294, #8).
///
/// The server advertised the next rung (`abyssFutureRewards`) but never paid one:
/// `/end` pays the per-floor gold/XP and `/update` the corpse loot, and nothing
/// granted a rung when the score crossed it. Retail paid it on the `/update` whose
/// action crossed it (captured: the `enemy_killed` response), as a top-level
/// `reward` — `{"stackableItems":{…}}`, `{"chests":[{"id","tier","level"}]}` or
/// `{"items":[…]}` — with the matching `inventory.backpack` / `inventory.treasury`
/// delta, and the SAME response already advertising the next rung. One kill that
/// crossed 35 and 50 at once came back with both merged into one `reward`.
///
/// The reward is [`abyss_rewards::future_reward_for_rung`] — the resolution the
/// advertisement uses, same seed — so a rung pays exactly what it showed. Each
/// rung is recorded in `run.granted_future_rewards` before it is applied, which
/// makes a retried request pay nothing twice. The set lives on the run, and a new
/// run starts empty, because retail's gauge restarts at rung 35 every run.
///
/// Returns the merged grant, `None` when nothing was crossed. Does not bump the
/// inventory versions; the caller bumps once per request.
fn grant_reached_rungs(
    run: &mut AbyssRun,
    character_level: u64,
    wallet: &mut CompleteWallet,
    inventory: &mut CompleteInventory,
    character: &mut blades_lib::user_data::CompleteCharacter,
    tracker: &mut InventoryChangeTracker,
) -> Option<RewardGrant> {
    let due: Vec<u32> = abyss_rewards::reached_rungs(run.score)
        .filter(|rung| !run.granted_future_rewards.contains(rung))
        .collect();
    if due.is_empty() {
        return None;
    }

    let mut total = RewardGrant::default();
    for rung in due {
        run.granted_future_rewards.insert(rung);
        let Some(reward) = abyss_rewards::future_reward_for_rung(rung, character_level, run.seed)
        else {
            continue;
        };
        for (currency, amount) in reward.currencies {
            *total.currencies.entry(currency).or_default() += amount;
        }
        for (template, count) in reward.stackable_items {
            *total.stackable_items.entry(template).or_default() += count;
        }
        for mut item in reward.items {
            // The advertised instance id is a function of the run seed. Seeds are
            // per run now, but two runs can still meet on one, and granting an id
            // twice would overwrite the first copy — and any tempering on it — so
            // a held id is re-minted.
            let held = inventory.backpack.items.0.contains_key(&item.id)
                || inventory
                    .loadout
                    .equipped_items
                    .0
                    .values()
                    .any(|equipped| equipped.id == item.id)
                || total.items.iter().any(|granted| granted.id == item.id);
            if held {
                item.id = Uuid::new_v4();
            }
            total.items.push(item);
        }
        total.chests.extend(reward.chests);
    }

    apply_reward(&total, wallet, inventory, character, tracker);
    for chest in &mut total.chests {
        // Retail echoes the treasury id it assigned: {"id":"1","tier":1,"level":7}.
        chest.id = Some(grant_chest(inventory, chest.tier, chest.level, tracker));
    }
    (!total.is_empty()).then_some(total)
}

// ── HauDrauf's artifact chance (moderator board item 30, from #724) ──────────

/// Floors at or above this one count toward the artifact chance: "applies from
/// Abyss floor 100".
const ARTIFACT_CHANCE_FROM_FLOOR: u32 = 100;
/// One roll per this many counted floors.
const ARTIFACT_CHANCE_EVERY: u64 = 10;
/// The chance of each roll, in percent.
const ARTIFACT_CHANCE_PERCENT: u64 = 30;
/// The pool is "artifacts you can no longer get from level 45": never smaller
/// than the level-45 list, and the tier-7 artifacts join it from level 50.
const ARTIFACT_CHANCE_POOL_MIN_LEVEL: u64 = 45;
/// The audit id on an artifact filed as deferred gear because the backpack was
/// full; [`gift_capacity::DEFERRED_GEAR_GIFT_ID`] pays it out once there is room.
const ABYSS_ARTIFACT_GIFT_ID: Uuid = Uuid::from_u128(0xab133a47_1fac_4c30_9e1d_000000000030);

/// How many of this run's slices at or above floor 100 are completed. The
/// handler takes it before and after a body's actions: the difference is the
/// floors that body completed. A slice completes once, so a replayed completion
/// of a slice that is already completed adds nothing.
fn floors_from_100_completed(run: &AbyssRun) -> u64 {
    run.slices
        .iter()
        .filter(|s| s.completed && s.floor_index >= ARTIFACT_CHANCE_FROM_FLOOR)
        .count() as u64
}

/// The draw for one milestone of one character: a function of the character's
/// seed and the milestone alone, so a replay or a retry draws the same number.
fn artifact_roll(character_seed: i64, milestone: u64) -> u64 {
    let mut z = (character_seed as u64)
        ^ milestone.wrapping_mul(0xA24B_AED4_963E_E407)
        ^ 0xA87F_0AC7_0030_0724;
    for _ in 0..2 {
        z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
    }
    z
}

/// HauDrauf's rule (board item 30, 21 Dec, from Arwald's #724; counting
/// confirmed on the board afterwards): every 10 Abyss floors at or above floor
/// 100 a character completes, over ALL its runs, give one 30 % roll for a random
/// artifact a character of this level can no longer find in a chest.
///
/// The count is per character, not per run, because the Abyss menu stops at
/// floor 149: players replay 149 run after run, so ten single-floor runs at 149
/// are ten floors and one roll (610 completions, 61 rolls).
///
/// `floors` is the character's count ([`ServerState::abyss_floors_from_100`]),
/// `rolled` how many milestones have been rolled; each milestone is counted in
/// `rolled` before it is drawn with [`artifact_roll`]`(character seed,
/// milestone)`, so a replayed `/update` neither rolls again nor turns a miss
/// into a hit. The artifact is drawn uniformly from the pool minus what the
/// character holds (`held`: backpack, loadout, smithy, deferred gear) —
/// artifacts are unique (#705). If every artifact of the pool is held, the roll
/// pays nothing.
///
/// Returns the artifact templates won.
///
/// [`ServerState::abyss_floors_from_100`]: blades_lib::server_state::ServerState::abyss_floors_from_100
fn roll_abyss_artifacts(
    character_seed: i64,
    floors: u64,
    rolled: &mut u64,
    character_level: u64,
    held: &HashSet<Uuid>,
) -> Vec<Uuid> {
    let reached = floors / ARTIFACT_CHANCE_EVERY;
    let mut won = Vec::new();
    while *rolled < reached {
        *rolled += 1;
        let milestone = *rolled;
        let roll = artifact_roll(character_seed, milestone);
        if roll % 100 >= ARTIFACT_CHANCE_PERCENT {
            continue;
        }
        let pool: Vec<Uuid> = blades_lib::features::store_bundles::artifacts_retired_below(
            character_level.max(ARTIFACT_CHANCE_POOL_MIN_LEVEL),
        )
        .into_iter()
        .filter(|t| !held.contains(t) && !won.contains(t))
        .collect();
        if pool.is_empty() {
            log::info!(
                "abyss: artifact chance hit at milestone {milestone}, but every artifact of the pool is held"
            );
        } else {
            let pick = (roll / 100) % pool.len() as u64;
            won.push(pool[pick as usize]);
        }
    }
    won
}

/// Pay the artifacts [`roll_abyss_artifacts`] won: into the backpack while it
/// stays within the deferred-gear limit (95 %, the arena events' rule), the rest
/// filed as deferred gear (#499) that the deferred-gear gift pays out later.
/// Returns what landed now; the caller echoes it in the `/update` `reward`.
fn pay_abyss_artifacts(
    won: &[Uuid],
    wallet: &mut CompleteWallet,
    inventory: &mut CompleteInventory,
    character: &mut blades_lib::user_data::CompleteCharacter,
    deferred: &mut Vec<blades_lib::features::gift_capacity::DeferredGiftGear>,
    now: i64,
    tracker: &mut InventoryChangeTracker,
) -> RewardGrant {
    use blades_lib::features::gift_capacity;
    let mut reward = RewardGrant {
        items: won
            .iter()
            .filter_map(|t| blades_lib::features::store_bundles::artifact_reward_item(*t))
            .map(|item| blades_lib::economy::RewardItem {
                id: Uuid::new_v4(),
                item,
            })
            .collect(),
        ..RewardGrant::default()
    };
    if reward.items.is_empty() {
        return reward;
    }
    let room = gift_capacity::gear_room(
        character,
        inventory,
        gift_capacity::DEFERRED_PAYOUT_FALLBACK_LIMIT,
        now,
    );
    let filed =
        gift_capacity::withhold_gear(&mut reward, room, ABYSS_ARTIFACT_GIFT_ID, 0, deferred);
    if filed > 0 {
        log::info!("abyss: backpack full, {filed} artifact(s) filed as deferred gear");
    }
    apply_reward(&reward, wallet, inventory, character, tracker);
    reward
}

/// Every artifact template the character holds or is owed, for the artifact chance.
fn artifact_chance_held(
    inventory: &CompleteInventory,
    crafting: &HashSet<Uuid>,
    deferred: &[blades_lib::features::gift_capacity::DeferredGiftGear],
) -> HashSet<Uuid> {
    let mut held = inventory.item_templates();
    held.extend(crafting.iter().copied());
    held.extend(deferred.iter().map(|d| d.item_template_id));
    held
}

/// Add `extra`'s gear to the `/update` reward, keeping `None` when both are empty.
fn merge_reward_items(reward: Option<RewardGrant>, extra: RewardGrant) -> Option<RewardGrant> {
    if extra.items.is_empty() {
        return reward;
    }
    let mut reward = reward.unwrap_or_default();
    reward.items.extend(extra.items);
    Some(reward)
}

/// Apply one `/update` body's actions to the run, in the order the client sent them.
///
/// Order matters: a body can carry the last kill of a floor AND that floor's
/// `abyss_slice_completed`, and the kill has to be credited to the floor the player was
/// still standing on when it happened.
/// A `revive` only counts here; [`pay_body_revives`] charged it first.
fn apply_actions(
    static_abyss: &blades_lib::static_data::AbyssStaticData,
    run: &mut AbyssRun,
    actions: &[AbyssUpdateAction],
) {
    for action in actions {
        match action {
            AbyssUpdateAction::EnemyKilled(kill) => {
                let slice = run.slices.get(run.current_floor_index);
                run.score += kills_score(
                    static_abyss,
                    slice,
                    run.initial_player_level,
                    run.client_epl_reported,
                    Some(kill.spawn_group_id),
                    1,
                );
                // The kill gate for the end-of-run reward.
                if let Some(slice) = run.slices.get_mut(run.current_floor_index) {
                    slice.enemy_killed = true;
                }
            }
            AbyssUpdateAction::AbyssSliceCompleted(_) => {
                // THE floor-advance signal — retail advances on this action, full stop.
                // This handler used to advance on any `enemy_killed` instead, because
                // `abyss_slice_completed` was one of the five action types that fell into
                // the enum's `Unknown` arm and were dropped. That approximation completed
                // a floor on its FIRST kill, so a floor the player abandoned halfway
                // still counted as cleared and still paid out.
                if let Some(slice) = run.slices.get_mut(run.current_floor_index) {
                    slice.completed = true;
                }
                if run.current_floor_index + 1 < run.slices.len() {
                    run.current_floor_index += 1;
                }
            }
            AbyssUpdateAction::Revive(_) => {
                run.revive_count += 1;
            }
            // Inventory changes are applied separately from run scoring below.
            AbyssUpdateAction::CombatCompleted(_) | AbyssUpdateAction::ItemConsumed(_) => {}
            // Parsed, named, and deliberately not acted on yet — see the enum's doc.
            AbyssUpdateAction::EnemyLootCollected(_) | AbyssUpdateAction::Unknown => {}
        }
    }
}

/// Charge this body's `revive` actions, priced off the run's revive count as each
/// one lands — a body carrying two revives pays two different rungs of the ladder —
/// ALL OR NOTHING ([`revive::pay_revives`]).
///
/// A revive that cannot be paid used to be answered 200, counted, and logged
/// "charged nothing". Now it refuses the whole body with the DUNGEON service's
/// envelope ([`crate::dungeon_update::revive_refusal`]) and the caller saves
/// nothing, so `reviveCount` stays where it was. The run is not touched here.
fn pay_body_revives(
    run: &AbyssRun,
    actions: &[AbyssUpdateAction],
    wallet: &mut CompleteWallet,
    inventory: &mut CompleteInventory,
    tracker: &mut InventoryChangeTracker,
) -> Result<revive::RevivePaid, BladeApiError> {
    let gems_payments: Vec<bool> = actions
        .iter()
        .filter_map(|action| match action {
            AbyssUpdateAction::Revive(r) => Some(r.gems_payment > 0),
            _ => None,
        })
        .collect();
    revive::pay_revives(
        u64::from(run.revive_count),
        &gems_payments,
        wallet,
        inventory,
        tracker,
    )
    .map_err(crate::dungeon_update::revive_refusal)
}

/// Apply the durability reported after abyss combat to gear this character has equipped.
///
/// The client reports absolute durability. It is authoritative only in the damaging
/// direction: accepting a higher value would let a modified client repair for free, while
/// accepting an unknown id would let it invent inventory. Repeated updates in one request
/// are safe because every accepted value must be below the value already stored.
fn apply_combat_durability(
    actions: &[AbyssUpdateAction],
    inventory: &mut CompleteInventory,
    tracker: &mut InventoryChangeTracker,
) -> usize {
    let mut changed = 0;
    for action in actions {
        let AbyssUpdateAction::CombatCompleted(action) = action else {
            continue;
        };
        for update in &action.items {
            if !update.durability.is_finite() || update.durability < 0.0 {
                continue;
            }
            let Some(equipped) = inventory
                .loadout
                .equipped_items
                .0
                .values_mut()
                .find(|item| item.id == update.id)
            else {
                continue;
            };
            if update.durability >= equipped.item.durability {
                continue;
            }
            equipped.item.durability = update.durability;
            tracker
                .modified_loadout
                .modified_equipped_items
                .insert(equipped.slot);
            changed += 1;
        }
    }
    changed
}

/// Debit one unit of the named stackable for each `item_consumed` action, as retail
/// and the quest-dungeon handler (`dungeon_update::charge_stackable`) both do.
///
/// There is deliberately no check against `loadout.equipped_consumables`. That list is
/// only filled by an `equippedConsumables` field on `/loadouts/current`, which the client
/// does not send: 0 of 2,280 retail `/loadouts/current` captures and 0 of 606 retail
/// inventory reads carry it, and 0 of 540 prod characters hold one. Gating on it ignored
/// every abyss potion (84 `unequipped template` warnings from 2026-09-16 to 2026-10-03),
/// so the client healed and the count bounced back on the next sync. Retail debited
/// the one captured abyss `item_consumed` (Health T10 890 -> 889) and all 110 distinct
/// captured quest-dungeon ones, with no equipped-slot data on the server at all.
///
/// `consume_stackable` keeps it safe: it touches only the named template, leaves the
/// stack untouched when the player does not own one (never negative), and records the
/// diff the response must carry. A shortfall is logged, not failed: the same POST
/// carries the floor's kills and loot, which a 400 would throw away.
fn apply_item_consumption(
    actions: &[AbyssUpdateAction],
    inventory: &mut CompleteInventory,
    tracker: &mut InventoryChangeTracker,
) -> usize {
    let mut consumed = 0;
    for action in actions {
        let AbyssUpdateAction::ItemConsumed(action) = action else {
            continue;
        };
        match consume_stackable(inventory, action.item_template_id, 1, tracker) {
            Ok(()) => consumed += 1,
            Err(error) => log::warn!(
                "abyss: ignored item_consumed for unavailable template {}: {}",
                action.item_template_id,
                error
            ),
        }
    }
    consumed
}

/// The `killScoreMultiplier` for a kill neither multiplier table resolves.
///
/// Every enemy carries one in the game data (`enemies.json` `variants[*].stats
/// .killScoreMultiplier`: 0.33 on 22 critter variants, 1.0 on 559, 2.0 on 50 bosses),
/// and the client multiplies every kill by it before filling the reward gauge. The kill
/// names its spawn group, so the multiplier is that group's enemy's
/// ([`abyss_kill_score::kill_multiplier`]), falling back to the floor's; this is only for
/// a dungeon neither table holds (the four `AbyssEntrance` settings, which no slice uses).
const FALLBACK_KILL_SCORE_MULTIPLIER: f64 = 1.0;

/// How far ABOVE our [`initial_player_level`] estimate the client's real Effective Player
/// Level may sit without the server's gauge running ahead of it. Two of the ten captured
/// (level → ipl) pairs are one above the estimate (8→11 against 10, 66→67 against 66).
const CLIENT_EPL_MARGIN: i32 = 1;

/// The per-kill score the server books for `level_delta = enemyLevel - ipl`: never more
/// than a client at any EPL up to `ipl + CLIENT_EPL_MARGIN` scores for the same kill.
///
/// Running AHEAD of the client is the failure that cannot recover: a rung paid before
/// the client reaches it stalls its gauge for the rest of the run (#312). Running behind
/// only delays a rung. The ipl is an estimate (#294), so the server scores the kill as if
/// the client's EPL were `CLIENT_EPL_MARGIN` higher, and caps it at the table's flat tail
/// (30): the table is not monotonic (delta 6 → 40, delta 7+ → 30), so on floor `ipl + 3`
/// (difficulty `ipl + 6`) the raw 40 outscored every client below the estimate. Capped,
/// the score is non-decreasing in the delta, so a client whose delta is at least ours
/// minus the margin always scores at least as much. Floors past the flat tail (every
/// deep floor) still score exactly what the client does. A client at exactly the
/// estimate lags by a few kills per rung on near-level floors.
fn never_ahead_kill_score(
    static_abyss: &blades_lib::static_data::AbyssStaticData,
    level_delta: i32,
) -> i64 {
    let flat_tail = static_abyss.kill_score(i32::MAX / 2);
    static_abyss
        .kill_score(level_delta - CLIENT_EPL_MARGIN)
        .min(flat_tail)
}

/// Score for `count` kills on `slice`, for a run started at `initial_player_level`.
///
/// The enemy level is the slice's own `difficulty_level` — the value the server itself
/// wrote into that floor's generated data, so it is authoritative and not client input.
/// With no slice (a run whose floor pointer is past the end) nothing scores.
///
/// `client_epl_reported`: `initial_player_level` is the EPL the client itself reported,
/// so the kill is booked exactly as `AbyssController.NotifyEnemyKill` books it. A run on
/// the server's estimate keeps the [`never_ahead_kill_score`] margin instead, which
/// trails the client on near-level floors. Trailing is not free (#8): until the
/// `reward` arrives, every `NotifyLeavingCombat` -> `UpdateRewards` (RVA 0x1C8158C)
/// appends the advertised reward to `_previousRewardsPendingUIConsumption` again, with
/// no guard, and `NotifyOfPreviousRewards` (RVA 0x1C82A64) then shows one
/// "+19 Quicksilver Ingot" per copy — the same rung toasted twice or three times,
/// paid once. Exact scoring is only safe while the client's EPL has not moved since
/// `/start`; the client re-reads it on every level load ([`reconcile_client_epl`]).
fn kills_score(
    static_abyss: &blades_lib::static_data::AbyssStaticData,
    slice: Option<&AbyssSliceEntry>,
    initial_player_level: u32,
    client_epl_reported: bool,
    spawn_group_id: Option<Uuid>,
    count: usize,
) -> f64 {
    let Some(slice) = slice else { return 0.0 };
    let level_delta = slice.difficulty_level as i32 - initial_player_level as i32;
    let per_kill = if client_epl_reported {
        static_abyss.kill_score(level_delta)
    } else {
        never_ahead_kill_score(static_abyss, level_delta)
    } as f64;
    // The server must cross each gauge rung on the kill the client does (#312). Scored
    // at 1.0 everywhere it ran ahead on critter floors; scored at the floor's lowest
    // multiplier it ran behind on mixed ones, leaving the client's gauge pinned full.
    let multiplier = abyss_kill_score::kill_multiplier(
        spawn_group_id,
        slice.dungeon_settings_id,
        slice.difficulty_level,
    )
    .unwrap_or(FALLBACK_KILL_SCORE_MULTIPLIER);
    multiplier * per_kill * count as f64
}

/// Everything `/end` pays: the per-floor gold and XP ([`end_run_reward`]) plus the
/// package of one stackable — a material or a stack of soul gems — that retail paid
/// on 16 of 18 captured `/end`s ([`abyss_rewards::end_package`]). The package does
/// not need a rewarded floor: two captured runs that cleared none still paid four
/// soul gems.
fn end_reward(
    static_abyss: &blades_lib::static_data::AbyssStaticData,
    run: &AbyssRun,
    character_level: u64,
) -> RewardGrant {
    let mut reward = end_run_reward(static_abyss, run);
    // The floor the run ended on: from floor 120 its soul gems follow #490's mix.
    let floor = run
        .slices
        .get(run.current_floor_index)
        .or(run.slices.last())
        .map_or(0, |s| s.floor_index);
    let package = abyss_rewards::end_package_at_floor(run.score, character_level, floor, run.seed);
    for (template, count) in package.stackable_items {
        *reward.stackable_items.entry(template).or_default() += count;
    }
    reward
}

/// Which floors of a finished run pay out.
///
/// A floor must be completed AND have had a kill on it: `dump.cs` tracks
/// `DATA_HAS_GOTTEN_KILL_SINCE_FLOOR_CHANGE` and collects `_floorsWithNoRewards`. The
/// gate is load-bearing, not defensive — it turns four apparently anomalous captured
/// `/end` payouts into exact fits. One run completed five floors but spent 79 seconds on
/// floor 147 with zero actions; dropping that floor reproduces the observed reward
/// exactly. Another, whose only completed floor had no kill, paid no gold and no XP.
fn rewarded_floors(run: &AbyssRun) -> impl Iterator<Item = &AbyssSliceEntry> {
    run.slices.iter().filter(|s| s.completed && s.enemy_killed)
}

/// The `/end` reward: `Σ over rewarded floors of baseReward(floorIndex) * multiplier(offset)`,
/// `offset = thatSlice'sDifficultyLevel - initialPlayerLevel`.
///
/// Both halves come from `AbyssScaling` (see `deploy/static/abyss.json`). The offset uses
/// the slice's own generated difficulty, NOT its floor index: the two diverge as soon as
/// a run starts below the player's level (a captured run at `initialPlayerLevel` 4
/// carried difficulties 1,2,3,4,6,8,10,14,18 on floors 1–9). The summed float is rounded
/// half-up — several captured runs land exactly on `.5`, so the rounding mode is
/// observable and this is the observed one.
fn end_run_reward(
    static_abyss: &blades_lib::static_data::AbyssStaticData,
    run: &AbyssRun,
) -> RewardGrant {
    use std::collections::HashMap;

    let mut gold = 0.0f64;
    let mut xp = 0.0f64;
    for slice in rewarded_floors(run) {
        let (base_gold, base_xp) = static_abyss.base_rewards_for_floor(slice.floor_index);
        let offset = slice.difficulty_level as i32 - run.initial_player_level as i32;
        let (gold_mult, xp_mult) = static_abyss.multiplier_for_offset(offset);
        gold += base_gold as f64 * gold_mult;
        xp += base_xp as f64 * xp_mult;
    }

    let gold = gold.round().max(0.0) as u64;
    let xp = xp.round().max(0.0) as u64;
    if gold == 0 && xp == 0 {
        return RewardGrant::default();
    }

    let gold_uuid = Uuid::parse_str(GOLD_CURRENCY_UUID).unwrap();
    RewardGrant {
        currencies: {
            let mut m = HashMap::new();
            if gold > 0 {
                m.insert(gold_uuid, gold);
            }
            m
        },
        character_xp: xp,
        ..Default::default()
    }
}

// ────────────────────────────────────────────────────────────────────────────
// Unit tests
// ────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use blades_lib::static_data::{AbyssFixedSlice, AbyssFutureRewardDef, AbyssStaticData};
    use blades_lib::user_data::{Item, ItemPropertiesAll, SingleEquippedItem};

    fn test_static_abyss() -> AbyssStaticData {
        let fixed: Vec<AbyssFixedSlice> = (1u32..=24)
            .map(|i| AbyssFixedSlice {
                dungeon_settings_id: Uuid::new_v4(),
                difficulty_level: i,
            })
            .collect();
        let pool: Vec<Uuid> = (0..5).map(|_| Uuid::new_v4()).collect();
        AbyssStaticData {
            fixed_slices: fixed,
            random_pool: pool,
            future_rewards: vec![AbyssFutureRewardDef {
                score: 35,
                stackable_items: {
                    let mut m = std::collections::HashMap::new();
                    m.insert(Uuid::new_v4(), 1u64);
                    m
                },
            }],
            algorithm_version: 1,
            total_pregen_floors: 150,
            // New keys absent in the base fixture → the deep-floor path falls back to
            // random_pool cycling + the legacy hard-coded difficulty 100 (locks in the
            // pre-existing build_slices_150_floors / _exact_pool_cycling behaviour).
            ..Default::default()
        }
    }

    /// A fixture with the NEW keys populated: a difficulty curve that ramps past 100,
    /// a small dungeon pool spanning two tiers, monster tiers, and two depth bands so
    /// tier-1 dungeons dominate shallow deep-floors and tier-9 dungeons dominate the
    /// deepest floors.
    fn test_static_abyss_with_new_keys() -> (AbyssStaticData, Uuid, Uuid) {
        use blades_lib::static_data::{
            AbyssDepthBand, AbyssDifficultyEntry, AbyssDungeonDef, AbyssMonsterTier,
        };
        let mut sd = test_static_abyss();

        // Difficulty curve: floors 1-24 = fixed ladder, 25+ ramps +6/floor from 100.
        sd.difficulty_curve = (1u32..=150)
            .map(|f| AbyssDifficultyEntry {
                floor: f,
                difficulty_level: if f <= 24 { f } else { 100 + (f - 24) * 6 },
            })
            .collect();

        // Two dungeons: a weak (tier 1) goblin cave and a tough (tier 9) dragon lair.
        let weak = Uuid::from_u128(0x0001);
        let tough = Uuid::from_u128(0x0009);
        let mut pool = std::collections::HashMap::new();
        pool.insert(
            weak,
            AbyssDungeonDef {
                handle: "Cave_Goblin".into(),
                environment: "Cave".into(),
                monsters: vec!["Goblin".into()],
                is_boss: false,
                enemy_count: 3,
            },
        );
        pool.insert(
            tough,
            AbyssDungeonDef {
                handle: "Ayleid_Dragon".into(),
                environment: "Ayleid".into(),
                monsters: vec!["Dragon".into()],
                is_boss: true,
                enemy_count: 1,
            },
        );
        sd.dungeon_pool = pool;

        let mut tiers = std::collections::HashMap::new();
        tiers.insert("goblin".to_string(), AbyssMonsterTier { tier: 1 });
        tiers.insert("dragon".to_string(), AbyssMonsterTier { tier: 9 });
        sd.monster_tiers = tiers;

        // Shallow deep-band (25-40): only tier 1 has weight → always the weak cave.
        // Deepest band (41-150): only tier 9 has weight → always the dragon lair.
        sd.depth_bands = vec![
            AbyssDepthBand {
                floor_min: 25,
                floor_max: 40,
                tier_weights: [("1".to_string(), 100u32)].into_iter().collect(),
            },
            AbyssDepthBand {
                floor_min: 41,
                floor_max: 150,
                tier_weights: [("9".to_string(), 100u32)].into_iter().collect(),
            },
        ];
        (sd, weak, tough)
    }

    /// The captured retail `/start`s: `(initialPlayerLevel, start floor, the captured
    /// difficulties from the start floor on, whether the rest of the 150 were all 100)`.
    /// The first three are whole `/start` responses (450 slices); the ipl-4 run is the
    /// nine floors that capture covered.
    const RETAIL_STARTS: [(u32, u32, &[u32], bool); 4] = [
        (
            10,
            1,
            &[
                1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 12, 14, 16, 20, 24, 28, 34, 42, 50, 60, 70, 82, 94,
            ],
            true,
        ),
        (11, 15, &[21, 25, 29, 35, 43, 51, 61, 71, 83, 95], true),
        (75, 90, &[], true),
        (4, 1, &[1, 2, 3, 4, 6, 8, 10, 14, 18], false),
    ];

    /// Retail's slice difficulty is relative to the run's `initialPlayerLevel`. The
    /// served list used to carry one fixed ladder (the ipl-10 run's) and a ramp to 400:
    /// the ipl-11 start at floor 15 came back 24, 28, 34 ... instead of 21, 25, 29, and
    /// the ipl-75 start at floor 90 came back 400 instead of 100.
    #[test]
    fn served_difficulties_are_the_captured_retail_ones() {
        let sd = real_static_abyss();
        for (ipl, start, head, rest_is_100) in RETAIL_STARTS {
            let served = build_run_slices(&sd, 7, start, ipl, &ALL_QUESTS);
            assert_eq!(served.len(), 150);
            for (position, slice) in served.iter().enumerate() {
                let expected = match head.get(position) {
                    Some(d) => *d,
                    None if rest_is_100 => 100,
                    None => break,
                };
                assert_eq!(
                    slice.difficulty_level, expected,
                    "ipl {ipl}, start {start}: floor {}",
                    slice.floor_index
                );
            }
        }
    }

    /// What `/end` pays per floor is the bonus the client shows for that floor:
    /// `GetGoldAndXPBonusMultipliers(floorIndex, initialPlayerLevel)`, row
    /// `floorIndex - initialPlayerLevel` of the curve, none below the player's level.
    /// With the fixed ipl-10 ladder a level-9 player was paid a floor late (x1.25 on
    /// floor 10 where the client showed x2) and a level-13 player a floor early — the
    /// "multiplier kicks in later" in the report.
    #[test]
    fn the_bonus_multiplier_is_paid_on_the_floor_the_client_shows_it() {
        let sd = real_static_abyss();
        let client = |floor: u32, ipl: u32| -> f64 {
            if floor < ipl {
                return 1.0;
            }
            let row =
                DIFFICULTY_OFFSETS[((floor - ipl) as usize).min(DIFFICULTY_OFFSETS.len() - 1)];
            sd.multiplier_for_offset(row as i32).0
        };
        for ipl in [1, 4, 9, 10, 13, 30, 60, 75] {
            for slice in build_run_slices(&sd, 7, 1, ipl, &ALL_QUESTS)
                .iter()
                .take(80)
            {
                let paid = sd
                    .multiplier_for_offset(slice.difficulty_level as i32 - ipl as i32)
                    .0;
                assert_eq!(
                    paid,
                    client(slice.floor_index, ipl),
                    "ipl {ipl}, floor {}",
                    slice.floor_index
                );
            }
        }
    }

    /// The deep-floor dungeon pick is depth-appropriate (weak shallow, tough deep) AND
    /// deterministic for a given (seed, floor) — resume-at-floor reproduces it (fix 2b).
    #[test]
    fn deep_floor_dungeon_pick_is_depth_appropriate_and_deterministic() {
        let (sd, weak, tough) = test_static_abyss_with_new_keys();
        let seed = 7i64;
        let fresh = build_slices_from(&sd, seed, 150, 1, TEST_IPL, &ALL_QUESTS);

        // Shallow deep-band (floors 25-40): only tier 1 weighted → the weak cave.
        for s in fresh.iter().filter(|s| (25..=40).contains(&s.floor_index)) {
            assert_eq!(
                s.dungeon_settings_id, weak,
                "floor {} weak (tier 1)",
                s.floor_index
            );
        }
        // Deepest band (41+): only tier 9 weighted → the dragon lair.
        for s in fresh.iter().filter(|s| s.floor_index >= 41) {
            assert_eq!(
                s.dungeon_settings_id, tough,
                "floor {} tough (tier 9)",
                s.floor_index
            );
        }

        // Determinism: a run resumed at floor 45 yields the SAME floor-45 content.
        let resumed = build_slices_from(&sd, seed, 150, 45, TEST_IPL, &ALL_QUESTS);
        assert_eq!(resumed[0].floor_index, 45);
        assert_eq!(
            resumed[0].dungeon_settings_id,
            fresh[44].dungeon_settings_id
        );
        assert_eq!(resumed[0].difficulty_level, fresh[44].difficulty_level);
    }

    /// The composite-family prefix fallback resolves a tier for a dungeon whose family
    /// has no exact `monsterTiers` key (e.g. `GoblinSkeleton` → `goblin`).
    #[test]
    fn dungeon_tier_prefix_fallback() {
        use blades_lib::static_data::{AbyssDungeonDef, AbyssMonsterTier};
        let mut sd = AbyssStaticData::default();
        sd.monster_tiers
            .insert("goblin".into(), AbyssMonsterTier { tier: 1 });
        sd.monster_tiers
            .insert("liches".into(), AbyssMonsterTier { tier: 8 });
        let composite = AbyssDungeonDef {
            monsters: vec!["GoblinSkeleton".into()],
            ..Default::default()
        };
        assert_eq!(
            sd.dungeon_tier(&composite),
            Some(1),
            "prefix match → goblin tier"
        );
        let unknown = AbyssDungeonDef {
            monsters: vec!["AbyssEntrance".into()],
            ..Default::default()
        };
        assert_eq!(sd.dungeon_tier(&unknown), None, "no prefix → None");
    }

    #[test]
    fn build_slices_150_floors() {
        let sd = test_static_abyss();
        let seed = 12345i64;
        let slices = build_slices(&sd, seed, 150);
        assert_eq!(slices.len(), 150);
        // First 24: fixed slices, correct floor indices
        assert_eq!(slices[0].floor_index, 1);
        assert_eq!(slices[0].slice_index, 0);
        assert_eq!(slices[23].floor_index, 24);
        // ipl 10: floor 23 is ipl + 13 (+84); floor 24 is past the ramp -> the cap.
        assert_eq!(slices[22].difficulty_level, 94);
        assert_eq!(slices[23].difficulty_level, 100);
        // Floors 25+: from random pool, all diff=100
        assert_eq!(slices[24].difficulty_level, 100);
        assert_eq!(slices[24].floor_index, 25);
        assert_eq!(slices[149].floor_index, 150);
        // No completed/enemy_killed flags set at start
        assert!(slices.iter().all(|s| !s.completed && !s.enemy_killed));
    }

    #[test]
    fn build_slices_exact_pool_cycling() {
        let sd = test_static_abyss();
        let seed = 0i64;
        let slices = build_slices(&sd, seed, 30);
        // Floors 25–30 must all come from the pool (5 entries) in deterministic order
        for s in &slices[24..30] {
            assert!(
                sd.random_pool.contains(&s.dungeon_settings_id),
                "floor {} dungeon not in pool",
                s.floor_index
            );
        }
    }

    /// `startingDifficulty = N` must build a slice list that RESUMES at floor N (the
    /// abyss-restarts-at-floor-1 fix): the first slice is floor N (slice_index N-1), the
    /// list runs up to floor 150, and each floor's content matches what a fresh full run
    /// would have at that ABSOLUTE floor (so `currentFloorIndex: 0` = the requested depth).
    #[test]
    fn build_slices_from_resumes_at_requested_floor() {
        let sd = test_static_abyss();
        let seed = 12345i64;

        // Resume at floor 40.
        let resumed = build_slices_from(&sd, seed, 150, 40, TEST_IPL, &ALL_QUESTS);
        assert_eq!(resumed.len(), 150 - 39, "floors 40..=150");
        assert_eq!(
            resumed[0].floor_index, 40,
            "first slice is the requested floor"
        );
        assert_eq!(
            resumed[0].slice_index, 39,
            "slice_index is absolute (floor-1)"
        );
        assert_eq!(
            resumed.last().unwrap().floor_index,
            150,
            "runs to the top floor"
        );

        // The per-floor content matches a fresh full run at the same absolute floor.
        let fresh = build_slices_from(&sd, seed, 150, 1, TEST_IPL, &ALL_QUESTS);
        assert_eq!(
            resumed[0].dungeon_settings_id, fresh[39].dungeon_settings_id,
            "floor 40 content is stable whether resumed or reached fresh"
        );
        assert_eq!(resumed[0].difficulty_level, fresh[39].difficulty_level);
    }

    /// #294 / retail: a run started at floor N is 150 slices, `sliceIndex` 0..149 and
    /// `floorIndex` N..N+149, none pre-completed. The three captured retail `/start`s
    /// (startingDifficulty 1, 15, 90) all have exactly this shape.
    #[test]
    fn a_run_starts_at_the_chosen_floor_in_retail_shape() {
        let sd = test_static_abyss();
        for start in [1u32, 15, 90, 149] {
            let served = build_run_slices(&sd, 12345, start, TEST_IPL, &ALL_QUESTS);
            assert_eq!(served.len(), 150, "start {start}: retail serves 150 floors");
            for (p, s) in served.iter().enumerate() {
                assert_eq!(
                    s.slice_index as usize, p,
                    "start {start}: sliceIndex = position"
                );
                assert_eq!(
                    s.floor_index,
                    start + p as u32,
                    "start {start}: floorIndex = N + position"
                );
                assert!(
                    !s.completed && !s.enemy_killed,
                    "start {start}: nothing pre-completed"
                );
            }
        }
    }

    /// The client builds from position 0, so the FIRST slice must be the chosen floor.
    /// This is the assertion #356's shape fails: it put floor 1 first.
    #[test]
    fn the_first_served_slice_is_the_chosen_floor() {
        let sd = test_static_abyss();
        assert_eq!(
            build_run_slices(&sd, 12345, 149, TEST_IPL, &ALL_QUESTS)[0].floor_index,
            149
        );
    }

    /// Content is chosen per absolute floor: resuming does not reshuffle the dungeons.
    #[test]
    fn a_resumed_floor_has_the_fresh_runs_content() {
        let sd = test_static_abyss();
        let resumed = build_run_slices(&sd, 12345, 78, TEST_IPL, &ALL_QUESTS);
        let fresh = build_run_slices(&sd, 12345, 1, TEST_IPL, &ALL_QUESTS);
        assert_eq!(
            resumed[0].dungeon_settings_id,
            fresh[77].dungeon_settings_id
        );
        assert_eq!(resumed[0].difficulty_level, fresh[77].difficulty_level);
    }

    /// CONTROL: a fresh run is the unchanged floor-1..150 list.
    #[test]
    fn a_fresh_run_is_unchanged() {
        let sd = test_static_abyss();
        let served = build_run_slices(&sd, 12345, 1, TEST_IPL, &ALL_QUESTS);
        let fresh = build_slices_from(&sd, 12345, 150, 1, TEST_IPL, &ALL_QUESTS);
        assert_eq!(served.len(), fresh.len());
        for (a, b) in served.iter().zip(fresh.iter()) {
            assert_eq!(a.slice_index, b.slice_index);
            assert_eq!(a.floor_index, b.floor_index);
            assert_eq!(a.dungeon_settings_id, b.dungeon_settings_id);
            assert_eq!(a.difficulty_level, b.difficulty_level);
        }
    }

    /// `startingDifficulty` of 1 (or None → 1) yields the original fresh-run slices, and
    /// a value past the top clamps to a single top floor — never panics, never empty of
    /// the requested floor.
    #[test]
    fn build_slices_from_floor_one_matches_fresh() {
        let sd = test_static_abyss();
        let seed = 7i64;
        let fresh = build_slices_from(&sd, seed, 150, 1, TEST_IPL, &ALL_QUESTS);
        assert_eq!(fresh.len(), 150);
        assert_eq!(fresh[0].floor_index, 1);
        assert_eq!(fresh[0].slice_index, 0);

        // Resume at the top floor → exactly one slice (floor 150).
        let top = build_slices_from(&sd, seed, 150, 150, TEST_IPL, &ALL_QUESTS);
        assert_eq!(top.len(), 1);
        assert_eq!(top[0].floor_index, 150);
        assert_eq!(top[0].slice_index, 149);
    }

    // ────────────────────────────────────────────────────────────────────────
    // Scoring + reward scaling — against the REAL shipped tables
    //
    // Every test below reads `deploy/static/abyss.json`, the same file the server
    // loads, so it pins the DATA as well as the code. Fixtures that restate the
    // implementation's own assumption have shipped green against broken code in this
    // repo three times; the anchors here are captured `/end` totals, which neither half
    // of the model was fitted to.
    // ────────────────────────────────────────────────────────────────────────

    /// The real `deploy/static/abyss.json`, deserialized exactly as the server does.
    fn real_static_abyss() -> AbyssStaticData {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../deploy/static/abyss.json");
        let raw = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path:?}: {e}"));
        serde_json::from_str(&raw).expect("valid abyss.json")
    }

    fn gold_uuid() -> Uuid {
        Uuid::parse_str(GOLD_CURRENCY_UUID).unwrap()
    }

    /// Build a run from explicit `(floor_index, difficulty_level)` pairs, every floor
    /// completed with a kill. The difficulties come from the captures, not from our own
    /// generator — a fixture that fed its own slice-picking back in would prove nothing
    /// about the reward model.
    fn run_from(floors: &[(u32, u32)], initial_player_level: u32) -> AbyssRun {
        let slices = floors
            .iter()
            .map(|&(floor_index, difficulty_level)| AbyssSliceEntry {
                dungeon_settings_id: Uuid::nil(),
                difficulty_level,
                hardcore: false,
                slice_index: floor_index.saturating_sub(1),
                floor_index,
                completed: true,
                enemy_killed: true,
            })
            .collect::<Vec<_>>();
        let n = slices.len();
        AbyssRun {
            slices,
            revive_count: 0,
            initial_player_level,
            character_level: 0,
            seed: 1,
            score: 0.0,
            algorithm_version: 1,
            version: 1,
            current_floor_index: n,
            killed_enemies: Default::default(),
            collected_enemy_loot: Default::default(),
            granted_future_rewards: Default::default(),
            client_epl_reported: false,
            enemy_status: Default::default(),
        }
    }

    /// The per-floor base-reward table is the extracted one, not the old flat guess.
    ///
    /// `perFloorData[i] = (10 + 8i, 10 + 2i)` where `i` is the wire `floorIndex`. Five
    /// SINGLE-floor captured `/end` responses pin five separate rows exactly — a
    /// single-floor run has no summation to hide an error in, so each is a direct read
    /// of one row (the ×6 ones divided by the plateau multiplier).
    #[test]
    fn per_floor_base_rewards_are_the_extracted_table() {
        let sd = real_static_abyss();
        assert_eq!(
            sd.per_floor_rewards.entries.len(),
            150,
            "150 rows, indices 0–149"
        );

        // The five single-floor captures, as base rewards (observed payout / multiplier).
        for (floor_index, gold, xp) in [
            (49u32, 402u64, 108u64), // observed 402 / 108 at ×1
            (90, 730, 190),          // observed 4380 / 1140 at ×6
            (118, 954, 246),         // observed 5724 / 1476 at ×6, 3 runs
            (147, 1186, 304),        // observed 7116 / 1824 at ×6
            (149, 1202, 308),        // observed 7212 / 1848 at ×6, 3 runs
        ] {
            assert_eq!(
                sd.base_rewards_for_floor(floor_index),
                (gold, xp),
                "floorIndex {floor_index}"
            );
        }

        // The whole table is linear, and it is NOT the off-by-one variant (8i+2 / 2i+8)
        // that an earlier reading of the asset produced: that gives 394 for floorIndex
        // 49 where the capture says 402.
        for i in 0..150u32 {
            assert_eq!(
                sd.base_rewards_for_floor(i),
                (10 + 8 * i as u64, 10 + 2 * i as u64),
                "row {i}"
            );
        }
        assert_ne!(
            sd.base_rewards_for_floor(49),
            (394, 106),
            "not the off-by-one ramp"
        );

        // The old model claimed a flat 195 gold / 64 XP on EVERY floor.
        assert_ne!(sd.base_rewards_for_floor(1), (195, 64));
        // Past the last row the last row repeats rather than falling off to zero.
        assert_eq!(sd.base_rewards_for_floor(150), (1202, 308));
        assert_eq!(sd.base_rewards_for_floor(9_999), (1202, 308));
    }

    /// The scaling curve is the 6 measured breakpoints. Below offset 0 the multiplier is
    /// 1.0 — the bare base reward — and above offset 14 it plateaus at ×6.
    #[test]
    fn scaling_curve_breakpoints_floor_at_one_and_plateau() {
        let sd = real_static_abyss();
        for (offset, expected) in [
            (0, 1.25),
            (1, 1.25),
            (2, 2.0),
            (3, 2.0),
            (4, 3.0),
            (5, 3.0),
            (6, 4.0),
            (9, 4.0),
            (10, 5.0),
            (13, 5.0),
            (14, 6.0),
        ] {
            let (g, x) = sd.multiplier_for_offset(offset);
            assert_eq!(g, expected, "offset {offset} gold multiplier");
            assert_eq!(
                x, expected,
                "offset {offset} xp multiplier — gold and xp are equal"
            );
        }
        // Below offset 0: 1.0. Not a 0.5 penalty (the invented `{-5, 0.5, 0.5}` row this
        // file used to carry) and not a clamp up to the offset-0 row's ×1.25.
        for offset in [-1, -5, -10, -24, -99] {
            assert_eq!(
                sd.multiplier_for_offset(offset),
                (1.0, 1.0),
                "offset {offset} gets the unmultiplied base"
            );
        }
        // Above the last breakpoint: plateau, not extrapolation.
        for offset in [15, 18, 40, 99, 400] {
            assert_eq!(
                sd.multiplier_for_offset(offset),
                (6.0, 6.0),
                "offset {offset} plateaus"
            );
        }
    }

    /// THE IDENTITY CHECKS. These are the tests that prove the reward MODEL rather than
    /// restating the implementation, so they are spelled out.
    ///
    /// Each case is a real retail `/end` capture: the run's floor indices, the slices'
    /// generated difficulty levels and the run's `initialPlayerLevel` are the observed
    /// inputs, and the assertion is the observed payout. Nothing in the model was fitted
    /// to any of them — the per-floor rows and the curve were read out of `AbyssScaling`,
    /// and the fits are exact to the unit, not approximate.
    ///
    /// Contrast the model this replaces: `floors * 195` gold was obtained by dividing
    /// case A's own total by an assumed floor count, so it had zero degrees of freedom
    /// and its agreement with case A was arithmetic, not evidence. It also has no term
    /// for `initialPlayerLevel` or slice difficulty at all, so it cannot fit cases A and
    /// B simultaneously.
    ///
    /// Case A, floor by floor (base = 10+8i / 10+2i, offset = difficulty - 10):
    ///   floors 1-9   offsets -9..-1 → ×1.00 · gold 450 = 450.0,  xp 180 = 180.0
    ///   floor 10     offset  0      → ×1.25 · gold  90 = 112.5,  xp  30 =  37.5
    ///   floor 11     offset  2      → ×2.00 · gold  98 = 196.0,  xp  32 =  64.0
    ///   floor 12     offset  4      → ×3.00 · gold 106 = 318.0,  xp  34 = 102.0
    ///   floor 13     offset  6      → ×4.00 · gold 114 = 456.0,  xp  36 = 144.0
    ///   floor 14     offset 10      → ×5.00 · gold 122 = 610.0,  xp  38 = 190.0
    ///   floor 15     offset 14      → ×6.00 · gold 130 = 780.0,  xp  40 = 240.0
    ///                                          total  = 2922.5 → 2923,      957.5 → 958
    #[test]
    fn end_reward_reproduces_the_captured_runs_exactly() {
        let sd = real_static_abyss();

        // Case A — 15 floors, initialPlayerLevel 10, character level 7→8.
        let a = run_from(
            &[
                (1, 1),
                (2, 2),
                (3, 3),
                (4, 4),
                (5, 5),
                (6, 6),
                (7, 7),
                (8, 8),
                (9, 9),
                (10, 10),
                (11, 12),
                (12, 14),
                (13, 16),
                (14, 20),
                (15, 24),
            ],
            10,
        );
        let ra = end_run_reward(&sd, &a);
        assert_eq!(ra.currencies[&gold_uuid()], 2923, "case A gold");
        assert_eq!(ra.character_xp, 958, "case A XP");

        // Case B — 8 floors, initialPlayerLevel 4. The slice difficulties (1,2,3,4,6,8,
        // 10,14) are NOT the floor indices, so this case fails for any model that keys
        // the multiplier on depth alone.
        let b = run_from(
            &[
                (1, 1),
                (2, 2),
                (3, 3),
                (4, 4),
                (5, 6),
                (6, 8),
                (7, 10),
                (8, 14),
            ],
            4,
        );
        let rb = end_run_reward(&sd, &b);
        assert_eq!(rb.currencies[&gold_uuid()], 1039, "case B gold");
        assert_eq!(rb.character_xp, 397, "case B XP");

        // Case C — one floor, index 49, at initialPlayerLevel 59. Offset -10, so the
        // bare base reward. This is the case that rules out a 1.25 floor on the curve:
        // 402 × 1.25 = 502.5, which is not what retail paid.
        let c = run_from(&[(49, 49)], 59);
        let rc = end_run_reward(&sd, &c);
        assert_eq!(
            rc.currencies[&gold_uuid()],
            402,
            "case C gold — unmultiplied"
        );
        assert_eq!(rc.character_xp, 108, "case C XP — unmultiplied");

        // Case D — one floor, index 149, deep enough to plateau at ×6.
        let d = run_from(&[(149, 200)], 1);
        let rd = end_run_reward(&sd, &d);
        assert_eq!(rd.currencies[&gold_uuid()], 7212, "case D gold");
        assert_eq!(rd.character_xp, 1848, "case D XP");
    }

    /// Both identity cases land on exactly `.5` before rounding, so the rounding mode is
    /// observable: retail rounds HALF-UP. Pinned separately from the totals so a change
    /// of rounding mode names itself instead of showing up as a one-gold mystery.
    #[test]
    fn fractional_totals_round_half_up() {
        let sd = real_static_abyss();
        // A single floor at ×1.25 on an even base gives a .5 total: 10+8·1 = 18 → 22.5.
        let run = run_from(&[(1, 10)], 10);
        assert_eq!(sd.multiplier_for_offset(0), (1.25, 1.25));
        assert_eq!(sd.base_rewards_for_floor(1), (18, 12));
        let r = end_run_reward(&sd, &run);
        assert_eq!(
            r.currencies[&gold_uuid()],
            23,
            "22.5 rounds up to 23, not down to 22"
        );
        assert_eq!(r.character_xp, 15, "15.0 exactly");
    }

    /// The reward depends on how far the slices sat above the level you started at, not
    /// only on how deep you went. The model this replaces was a function of floor count
    /// alone, so it cannot express this at all.
    #[test]
    fn end_reward_depends_on_initial_player_level_not_just_depth() {
        let sd = real_static_abyss();
        let floors: Vec<(u32, u32)> = (1..=15).map(|f| (f, f)).collect();
        let low = end_run_reward(&sd, &run_from(&floors, 1));
        let high = end_run_reward(&sd, &run_from(&floors, 60));
        assert!(
            low.currencies[&gold_uuid()] > high.currencies[&gold_uuid()],
            "the same 15 floors pay MORE to a run started at level 1 than at level 60: \
             {} vs {}",
            low.currencies[&gold_uuid()],
            high.currencies[&gold_uuid()]
        );
        // The level-60 run is entirely below offset 0 → every floor pays its bare base.
        let base_gold: u64 = floors
            .iter()
            .map(|&(f, _)| sd.base_rewards_for_floor(f).0)
            .sum();
        assert_eq!(high.currencies[&gold_uuid()], base_gold);
    }

    /// A floor cleared with NO kill pays nothing (`_floorsWithNoRewards`). Measured: a
    /// captured run whose only completed floor had no kill returned no gold and no XP.
    #[test]
    fn a_floor_cleared_without_a_kill_pays_nothing() {
        let sd = real_static_abyss();
        let floors: Vec<(u32, u32)> = vec![
            (1, 1),
            (2, 2),
            (3, 3),
            (4, 4),
            (5, 5),
            (6, 6),
            (7, 7),
            (8, 8),
            (9, 9),
            (10, 10),
            (11, 12),
            (12, 14),
            (13, 16),
            (14, 20),
            (15, 24),
        ];
        let full_reward = end_run_reward(&sd, &run_from(&floors, 10));

        // Same run, but the deepest floor was walked through without a kill. Floor 15
        // was worth 130 × 6 = 780 gold and 40 × 6 = 240 XP.
        let mut no_kill = run_from(&floors, 10);
        no_kill.slices[14].enemy_killed = false;
        let no_kill_reward = end_run_reward(&sd, &no_kill);
        assert_eq!(
            full_reward.currencies[&gold_uuid()] - no_kill_reward.currencies[&gold_uuid()],
            780,
            "the kill-less floor's 780 gold is withheld"
        );
        assert_eq!(full_reward.character_xp - no_kill_reward.character_xp, 240);

        // A run whose only completed floor had no kill pays nothing at all.
        let mut only_floor = run_from(&[(49, 49)], 59);
        only_floor.slices[0].enemy_killed = false;
        assert!(
            end_run_reward(&sd, &only_floor).is_empty(),
            "no kill → no reward"
        );

        // Neither does a floor that had a kill but was never completed.
        let mut incomplete = run_from(&[(49, 49)], 59);
        incomplete.slices[0].completed = false;
        assert!(
            end_run_reward(&sd, &incomplete).is_empty(),
            "not completed → no reward"
        );
    }

    /// An empty run pays nothing (unchanged behaviour, kept pinned).
    #[test]
    fn end_reward_zero_floors() {
        let sd = real_static_abyss();
        assert!(
            end_run_reward(&sd, &run_from(&[], 25)).is_empty(),
            "no floors → no reward"
        );
    }

    /// A same-level kill scores 10, not 1. The handler used to add a flat
    /// `enemy_killed_count as f64`, so this is 10x its old value.
    #[test]
    fn a_same_level_kill_scores_ten_not_one() {
        let sd = real_static_abyss();
        assert_eq!(sd.kill_score(0), 10, "sameLevelKillScore");

        let slice = AbyssSliceEntry {
            dungeon_settings_id: Uuid::nil(),
            difficulty_level: 40,
            hardcore: false,
            slice_index: 0,
            floor_index: 1,
            completed: false,
            enemy_killed: false,
        };
        // One kill on a floor whose difficulty equals the run's starting level.
        assert_eq!(kills_score(&sd, Some(&slice), 40, false, None, 1), 10.0);
        // Three kills → 30, where the old code gave 3.
        assert_eq!(kills_score(&sd, Some(&slice), 40, false, None, 3), 30.0);
        assert_eq!(
            kills_score(&sd, None, 40, false, None, 3),
            0.0,
            "no slice → no score"
        );
    }

    /// The kill-score tables are level-scaled in both directions and flat-tailed.
    /// The index alignment asserted here is backed by wire evidence — see
    /// `kill_score_alignment_matches_the_captured_score` below.
    #[test]
    fn kill_score_scales_with_level_delta() {
        let sd = real_static_abyss();
        assert_eq!(sd.kill_scores.under_leveled_kill_score.len(), 100);
        assert_eq!(sd.kill_scores.over_leveled_kill_score.len(), 60);

        // Under-levelled player (enemy above you): the ramp above 10.
        assert_eq!(sd.kill_score(1), 12);
        assert_eq!(sd.kill_score(2), 15);
        assert_eq!(sd.kill_score(3), 19);
        assert_eq!(sd.kill_score(4), 24);
        assert_eq!(sd.kill_score(5), 30);
        assert_eq!(sd.kill_score(6), 40);
        // Over-levelled player (enemy below you): the ramp below 10.
        assert_eq!(sd.kill_score(-1), 10);
        assert_eq!(sd.kill_score(-2), 8);
        assert_eq!(sd.kill_score(-3), 5);
        assert_eq!(sd.kill_score(-6), 2);
        // Past either table, the last entry repeats — never 0, never a panic.
        assert_eq!(
            sd.kill_score(400),
            *sd.kill_scores.under_leveled_kill_score.last().unwrap()
        );
        assert_eq!(
            sd.kill_score(-400),
            *sd.kill_scores.over_leveled_kill_score.last().unwrap()
        );
        assert_eq!(sd.kill_score(-400), 1);
    }

    /// The evidence for the index alignment, written down as an assertion.
    ///
    /// A captured floor-43 run at `initialPlayerLevel` 45 (`levelDelta` -2) reported a
    /// score of 16.0. Under this alignment `over[1] = 8`, and 16 = 8 × 2 with a boss's
    /// `killScoreMultiplier`. The obvious alternative alignment — `over[-delta]`, i.e.
    /// `over[2] = 5` — cannot reach 16 under ANY of the three multipliers the game data
    /// uses (0.33 / 1.0 / 2.0), which is what makes the observation discriminating rather
    /// than merely consistent.
    #[test]
    fn kill_score_alignment_matches_the_captured_score() {
        let sd = real_static_abyss();
        let chosen = sd.kill_score(-2);
        assert_eq!(chosen, 8, "over[-delta-1] = over[1]");
        assert!(
            [0.33f64, 1.0, 2.0]
                .iter()
                .any(|m| (chosen as f64 * m - 16.0).abs() < 1e-9),
            "the chosen alignment reaches the observed 16.0"
        );
        let alternative = sd.kill_scores.over_leveled_kill_score[2];
        assert_eq!(
            alternative, 5,
            "the alternative alignment would read over[2]"
        );
        assert!(
            ![0.33f64, 1.0, 2.0]
                .iter()
                .any(|m| (alternative as f64 * m - 16.0).abs() < 1e-9),
            "and the alternative cannot reach 16.0 under any killScoreMultiplier — \
             which is why the capture discriminates between them"
        );
    }

    /// `_slicesCountAbovePlayerLevel` is 20. The file shipped 2 — wrong by 10x — and the
    /// Rust default is 20 too, so a stale data file cannot quietly restore the old value.
    #[test]
    fn slices_count_above_player_level_is_twenty() {
        assert_eq!(
            real_static_abyss()
                .scaling_backend
                .slices_count_above_player_level,
            20
        );
        assert_eq!(
            AbyssStaticData::default()
                .scaling_backend
                .slices_count_above_player_level,
            20,
            "the built-in default must not be the old 2 either"
        );
    }

    /// `deploy/static/` is a bind-mounted data directory: merging this repo ships CODE
    /// but not DATA, so between the merge and `deploy/arena.sh static` the server runs
    /// new code against the OLD `abyss.json`. Prove that window pays the same rewards
    /// rather than zero, by running the model against static data with no tables at all.
    #[test]
    fn the_built_in_fallback_matches_the_shipped_tables() {
        let real = real_static_abyss();
        let mut bare = real.clone();
        bare.per_floor_rewards = Default::default();
        bare.scaling_curve = Default::default();
        bare.kill_scores = Default::default();

        for floor in 0..=150u32 {
            assert_eq!(
                bare.base_rewards_for_floor(floor),
                real.base_rewards_for_floor(floor),
                "floor {floor} base reward"
            );
        }
        for offset in -30..=40 {
            assert_eq!(
                bare.multiplier_for_offset(offset),
                real.multiplier_for_offset(offset),
                "offset {offset} multiplier"
            );
        }
        for delta in -120..=120 {
            assert_eq!(
                bare.kill_score(delta),
                real.kill_score(delta),
                "delta {delta}"
            );
        }

        // And the identity case still lands on the captured total with no data at all.
        let run = run_from(
            &[
                (1, 1),
                (2, 2),
                (3, 3),
                (4, 4),
                (5, 5),
                (6, 6),
                (7, 7),
                (8, 8),
                (9, 9),
                (10, 10),
                (11, 12),
                (12, 14),
                (13, 16),
                (14, 20),
                (15, 24),
            ],
            10,
        );
        assert_eq!(
            end_run_reward(&bare, &run).currencies[&gold_uuid()],
            2923,
            "an un-deployed abyss.json must not zero out the reward"
        );
    }

    // ────────────────────────────────────────────────────────────────────────
    // /update action handling
    // ────────────────────────────────────────────────────────────────────────

    /// All six real action types parse into their own arm. Five of them used to fall
    /// into `Unknown` and be dropped — `abyss_slice_completed`, the floor-advance
    /// signal, among them.
    #[test]
    fn all_six_client_actions_parse_into_their_own_arm() {
        let body = serde_json::json!({
            "currentState": {"b64": ""},
            "actions": [
                {"type": "enemy_killed", "spawnGroupId": Uuid::nil(), "spawnerIndex": 0,
                 "enemyIndex": 0, "xpReward": 12.0, "time": 1},
                {"type": "combat_completed", "items": [{"id": Uuid::nil(), "durability": 90}],
                 "time": 2},
                {"type": "enemy_loot_collected", "spawnGroupId": Uuid::nil(),
                 "spawnerIndex": 0, "enemyIndex": 0, "loot": {"currencies": {}}, "time": 3},
                {"type": "item_consumed", "itemTemplateId": Uuid::nil(), "time": 4},
                {"type": "abyss_slice_completed", "time": 5},
                {"type": "revive", "gemsPayment": 20, "time": 6},
            ]
        });
        let req: UpdateAbyssRequest = serde_json::from_value(body).expect("parses");
        assert_eq!(req.actions.len(), 6);
        assert!(matches!(req.actions[0], AbyssUpdateAction::EnemyKilled(_)));
        let AbyssUpdateAction::CombatCompleted(combat) = &req.actions[1] else {
            panic!("combat_completed must have its own arm");
        };
        assert_eq!(combat.items.len(), 1);
        assert_eq!(combat.items[0].id, Uuid::nil());
        assert_eq!(combat.items[0].durability, 90.0);
        assert!(matches!(
            req.actions[2],
            AbyssUpdateAction::EnemyLootCollected(_)
        ));
        assert!(matches!(req.actions[3], AbyssUpdateAction::ItemConsumed(_)));
        assert!(matches!(
            req.actions[4],
            AbyssUpdateAction::AbyssSliceCompleted(_)
        ));
        assert!(matches!(req.actions[5], AbyssUpdateAction::Revive(_)));
        assert!(
            !req.actions
                .iter()
                .any(|a| matches!(a, AbyssUpdateAction::Unknown)),
            "no real action may land in Unknown"
        );
        // An action type we have never seen still parses rather than 400-ing the body.
        let odd: UpdateAbyssRequest =
            serde_json::from_value(serde_json::json!({"actions": [{"type": "who_knows"}]}))
                .expect("unknown types stay lenient");
        assert!(matches!(odd.actions[0], AbyssUpdateAction::Unknown));
    }

    fn parse_actions(v: serde_json::Value) -> Vec<AbyssUpdateAction> {
        serde_json::from_value::<UpdateAbyssRequest>(serde_json::json!({"actions": v}))
            .expect("parses")
            .actions
    }

    #[test]
    fn combat_durability_only_damages_owned_equipped_gear() {
        let slot = Uuid::new_v4();
        let item_id = Uuid::new_v4();
        let unknown_id = Uuid::new_v4();
        let mut inventory = CompleteInventory {
            backpack: Default::default(),
            loadout: Default::default(),
            treasury: Default::default(),
            overflow_treasury: Default::default(),
            backpack_version: 0,
            treasury_version: 0,
        };
        inventory.loadout.equipped_items.0.insert(
            slot,
            SingleEquippedItem {
                id: item_id,
                slot,
                item: Item {
                    item_template_id: Uuid::new_v4(),
                    grade: None,
                    tempering_level: 0,
                    durability: 100.0,
                    properties: ItemPropertiesAll::default(),
                    arcane_tier: None,
                },
            },
        );

        let actions = parse_actions(serde_json::json!([
            {"type": "combat_completed", "items": [
                {"id": item_id, "durability": 75.0},
                {"id": item_id, "durability": 95.0},
                {"id": item_id, "durability": -1.0},
                {"id": unknown_id, "durability": 0.0}
            ]}
        ]));
        let mut tracker = InventoryChangeTracker::default();

        assert_eq!(
            apply_combat_durability(&actions, &mut inventory, &mut tracker),
            1
        );
        assert_eq!(
            inventory.loadout.equipped_items.0[&slot].item.durability,
            75.0
        );
        assert_eq!(
            tracker.modified_loadout.modified_equipped_items,
            std::collections::HashSet::from([slot])
        );

        let update = inventory.generate_client_update(&tracker);
        assert_eq!(
            update.loadout.equipped_items.0[&slot].item.durability, 75.0,
            "the client diff must carry the changed durability"
        );
    }

    fn empty_inventory() -> CompleteInventory {
        CompleteInventory {
            backpack: Default::default(),
            loadout: Default::default(),
            treasury: Default::default(),
            overflow_treasury: Default::default(),
            backpack_version: 0,
            treasury_version: 0,
        }
    }

    /// The prod shape: the client never sends `equippedConsumables` on
    /// `/loadouts/current` (0 of 2,280 retail captures; 0 of 540 prod characters hold
    /// one), so the saved potion-slot list is empty. Retail still debits the drunk
    /// potion — its one captured abyss `item_consumed` took Health T10 from 890 to 889
    /// — and the old equipped-list gate ignored every abyss potion instead (84 journal
    /// warnings since 2026-09-16), handing them back on the next sync.
    #[test]
    fn item_consumed_debits_a_potion_that_is_not_in_the_saved_slots() {
        let health_t10: Uuid = "c2139cd9-1d9d-4d4e-80b2-133e07440158".parse().unwrap();
        let other = Uuid::new_v4();
        let mut inventory = empty_inventory();
        inventory.backpack.stackable_items.add(health_t10, 890);
        inventory.backpack.stackable_items.add(other, 7);
        assert!(inventory.loadout.equipped_consumables.is_empty());

        let actions = parse_actions(serde_json::json!([
            {"type": "item_consumed", "itemTemplateId": health_t10, "time": 1}
        ]));
        let mut tracker = InventoryChangeTracker::default();

        assert_eq!(
            apply_item_consumption(&actions, &mut inventory, &mut tracker),
            1
        );
        assert_eq!(inventory.backpack.stackable_items.count(health_t10), 889);
        assert_eq!(
            inventory.backpack.stackable_items.count(other),
            7,
            "other stacks untouched"
        );
        let update = inventory.generate_client_update(&tracker);
        assert_eq!(
            update.backpack.stackable_items.count(health_t10),
            889,
            "the response diff must carry the new count, as retail's did"
        );
        assert_eq!(
            update.backpack.stackable_items.count(other),
            0,
            "and nothing else"
        );
    }

    /// One unit per action, never below zero, and only the named template moves.
    #[test]
    fn item_consumed_debits_owned_stackables_and_never_goes_negative() {
        let potion = Uuid::new_v4();
        let equipped = Uuid::new_v4();
        let untouched = Uuid::new_v4();
        let mut inventory = empty_inventory();
        inventory.backpack.stackable_items.add(potion, 2);
        inventory.backpack.stackable_items.add(equipped, 4);
        inventory.backpack.stackable_items.add(untouched, 9);
        inventory.loadout.equipped_consumables.push(equipped);

        let actions = parse_actions(serde_json::json!([
            {"type": "item_consumed", "itemTemplateId": potion, "time": 1},
            {"type": "item_consumed", "itemTemplateId": potion, "time": 2},
            {"type": "item_consumed", "itemTemplateId": potion, "time": 3},
            {"type": "item_consumed", "itemTemplateId": equipped, "time": 4},
            {"type": "item_consumed", "itemTemplateId": Uuid::new_v4(), "time": 5}
        ]));
        let mut tracker = InventoryChangeTracker::default();

        assert_eq!(
            apply_item_consumption(&actions, &mut inventory, &mut tracker),
            3,
            "two owned potions plus the equipped one; the third potion and the unowned \
             template are ignored"
        );
        assert_eq!(inventory.backpack.stackable_items.count(potion), 0);
        assert_eq!(inventory.backpack.stackable_items.count(equipped), 3);
        assert_eq!(inventory.backpack.stackable_items.count(untouched), 9);
        assert!(
            !tracker
                .modified_backpack
                .stackable_items
                .contains(&untouched)
        );

        let update = inventory.generate_client_update(&tracker);
        assert!(
            update.backpack.removed_stackable_items.contains(&potion),
            "consuming the final potion must remove it in the client diff"
        );
    }

    fn kill(time: u64) -> serde_json::Value {
        serde_json::json!({"type": "enemy_killed", "spawnGroupId": Uuid::nil(),
                           "spawnerIndex": 0, "enemyIndex": 0, "xpReward": 0.0, "time": time})
    }

    /// A kill alone must NOT complete or advance a floor; only
    /// `abyss_slice_completed` does. The old handler completed and advanced on the first
    /// kill, so a player who killed one enemy and quit banked the whole floor.
    #[test]
    fn only_abyss_slice_completed_advances_the_floor() {
        let sd = real_static_abyss();
        let mut run = run_from(&[(1, 10), (2, 12), (3, 14)], 10);
        for s in run.slices.iter_mut() {
            s.completed = false;
            s.enemy_killed = false;
        }
        run.current_floor_index = 0;

        apply_actions(
            &sd,
            &mut run,
            &parse_actions(serde_json::json!([kill(1), kill(2)])),
        );
        assert!(run.slices[0].enemy_killed, "the kills are recorded");
        assert!(
            !run.slices[0].completed,
            "but two kills do not clear the floor"
        );
        assert_eq!(run.current_floor_index, 0, "and do not advance it");
        assert!(
            end_run_reward(&sd, &run).is_empty(),
            "an un-completed floor pays nothing"
        );

        apply_actions(
            &sd,
            &mut run,
            &parse_actions(serde_json::json!([{"type": "abyss_slice_completed", "time": 3}])),
        );
        assert!(
            run.slices[0].completed,
            "the slice-completed action clears it"
        );
        assert_eq!(run.current_floor_index, 1, "and advances to the next floor");
        assert_eq!(
            end_run_reward(&sd, &run).currencies[&gold_uuid()],
            23,
            "floor 1 at offset 0: 18 × 1.25 = 22.5 → 23"
        );
    }

    #[test]
    fn update_after_floor_completion_advertises_the_new_floors_generated_data() {
        let gd = game_data();
        let sd = real_static_abyss();
        let floor_1 = "663053f0-3a46-4012-b004-6cb2e907f33c";
        let floor_76 = "65375990-e5b3-41cf-b5d3-cbe2c740cb1d";
        let mut run = run_from(&[(1, 10), (76, 400)], 10);
        run.slices[0].dungeon_settings_id = Uuid::parse_str(floor_1).unwrap();
        run.slices[1].dungeon_settings_id = Uuid::parse_str(floor_76).unwrap();
        run.current_floor_index = 0;

        let before = active_floor_generated_data(&gd, &run).expect("floor 1 generated data");
        assert!(
            before
                .inner
                .enemy_generated_data
                .contains_key(&Uuid::parse_str("c41668b3-ad8b-42b4-ba5d-a0574039a3cc").unwrap()),
            "control: c416... is a floor-1 spawn group"
        );

        apply_actions(
            &sd,
            &mut run,
            &parse_actions(serde_json::json!([{"type": "abyss_slice_completed", "time": 1}])),
        );

        let after = active_floor_generated_data(&gd, &run).expect("floor 76 generated data");
        assert_eq!(run.current_floor_index, 1);
        assert!(
            !after
                .inner
                .enemy_generated_data
                .contains_key(&Uuid::parse_str("c41668b3-ad8b-42b4-ba5d-a0574039a3cc").unwrap()),
            "floor 76 must not keep advertising floor-1 enemy ids"
        );
        let expected: std::collections::HashSet<_> = gd
            .dungeons
            .get(&Uuid::parse_str(floor_76).unwrap())
            .unwrap()
            .spawn_info
            .enemy_spawn_groups
            .keys()
            .copied()
            .collect();
        let got: std::collections::HashSet<_> =
            after.inner.enemy_generated_data.keys().copied().collect();
        assert_eq!(got, expected);
    }

    /// A body carrying a floor's last kill AND its `abyss_slice_completed` credits the
    /// kill to the floor the player was on, not to the next one.
    #[test]
    fn a_kill_in_the_same_body_as_the_completion_credits_the_old_floor() {
        let sd = real_static_abyss();
        // Floor 1 difficulty 10 (delta 0 → 10 points), floor 2 difficulty 16 (delta 6 →
        // 40 points). Crediting the kill to the wrong floor would score 40, not 10.
        let mut run = run_from(&[(1, 10), (2, 16)], 10);
        for s in run.slices.iter_mut() {
            s.completed = false;
            s.enemy_killed = false;
        }
        run.current_floor_index = 0;

        apply_actions(
            &sd,
            &mut run,
            &parse_actions(
                serde_json::json!([kill(1), {"type": "abyss_slice_completed", "time": 2}]),
            ),
        );
        assert_eq!(
            run.score, 10.0,
            "scored on floor 1's difficulty, not floor 2's"
        );
        assert!(run.slices[0].enemy_killed && run.slices[0].completed);
        assert!(!run.slices[1].enemy_killed, "floor 2 got nothing");
        assert_eq!(run.current_floor_index, 1);
    }

    /// `revive` increments the revive count. It used to be dropped, so `reviveCount` was
    /// always 0 on the wire no matter how many gems the player spent.
    #[test]
    fn revive_actions_are_counted() {
        let sd = real_static_abyss();
        let mut run = run_from(&[(1, 10)], 10);
        assert_eq!(run.revive_count, 0);
        apply_actions(
            &sd,
            &mut run,
            &parse_actions(serde_json::json!([
                {"type": "revive", "gemsPayment": 20, "time": 1},
                {"type": "revive", "gemsPayment": 40, "time": 2},
            ])),
        );
        assert_eq!(run.revive_count, 2);
    }

    /// Score accrues at the table rate per kill, and it is the SERVER's slice difficulty
    /// that sets the rate — not the client's `xpReward`, which is ignored.
    #[test]
    fn score_uses_server_side_difficulty_not_client_input() {
        let sd = real_static_abyss();
        let mut run = run_from(&[(1, 10)], 10);
        run.slices[0].completed = false;
        run.slices[0].enemy_killed = false;
        run.current_floor_index = 0;

        // A client claiming an enormous xpReward earns exactly the same 10 points.
        let actions = parse_actions(serde_json::json!([
            {"type": "enemy_killed", "spawnGroupId": Uuid::nil(), "spawnerIndex": 0,
             "enemyIndex": 0, "xpReward": 999999.0, "time": 1},
        ]));
        apply_actions(&sd, &mut run, &actions);
        assert_eq!(
            run.score, 10.0,
            "client-supplied xpReward must not reach the score"
        );
    }

    /// Abyss corpse loot comes from the same capture-derived generated data the
    /// server sent for the floor. The request may name a corpse, but it cannot
    /// choose the contents, claim a corpse that was not killed, or replay one.
    #[test]
    fn abyss_enemy_loot_is_server_owned_and_once_only() {
        let gd = game_data();

        // Find one deterministic generated enemy that actually pays. This keeps
        // the test tied to the compiled 49,602-observation corpus rather than a
        // hand-authored payout that could disagree with it.
        let mut run = run_from(&[(1, 40)], 40);
        let mut fixture = None;
        'dungeons: for dungeon_id in gd.dungeons.keys() {
            let mut slice = run.slices[0].clone();
            slice.dungeon_settings_id = *dungeon_id;
            let Some(generated) = floor_generated_data(&gd, &slice, run.seed, run.character_level)
            else {
                continue;
            };
            for (spawn_group_id, spawners) in &generated.enemy_generated_data {
                for (spawner_index, enemies) in spawners.iter().enumerate() {
                    for (enemy_index, enemy) in enemies.iter().enumerate() {
                        let loot = enemy.merged_loot_table();
                        if !loot.currencies.is_empty()
                            || !loot.stackable_items.is_empty()
                            || !loot.item.is_empty()
                        {
                            fixture = Some((
                                *dungeon_id,
                                *spawn_group_id,
                                spawner_index,
                                enemy_index,
                                loot,
                            ));
                            break 'dungeons;
                        }
                    }
                }
            }
        }
        let (dungeon_id, spawn_group_id, spawner_index, enemy_index, expected) =
            fixture.expect("the retail-derived corpus must contain a paying enemy");

        run.current_floor_index = 0;
        run.slices[0].dungeon_settings_id = dungeon_id;
        run.slices[0].completed = false;
        run.slices[0].enemy_killed = false;

        let actions = parse_actions(serde_json::json!([
            {
                "type": "enemy_killed",
                "spawnGroupId": spawn_group_id,
                "spawnerIndex": spawner_index,
                "enemyIndex": enemy_index,
                "xpReward": 999999999.0,
                "time": 1
            },
            {
                "type": "enemy_loot_collected",
                "spawnGroupId": spawn_group_id,
                "spawnerIndex": spawner_index,
                "enemyIndex": enemy_index,
                "loot": {"currencies": {GOLD_CURRENCY_UUID: 999999999}},
                "time": 2
            }
        ]));

        let grants = collect_enemy_loot(&gd, &mut run, &actions);
        assert_eq!(grants.len(), 1, "a killed generated corpse pays once");
        assert_eq!(grants[0].currencies, expected.currencies);
        assert_eq!(grants[0].stackable_items, expected.stackable_items);
        assert_eq!(grants[0].items.len(), expected.item.0.len());
        for item in &grants[0].items {
            assert_eq!(
                item.item.item_template_id, expected.item.0[&item.id].item_template_id,
                "the generated item, not the request body, is granted"
            );
        }
        assert_eq!(run.killed_enemies.len(), 1);
        assert_eq!(run.collected_enemy_loot.len(), 1);

        assert!(
            collect_enemy_loot(&gd, &mut run, &actions).is_empty(),
            "a retried body must not pay the corpse twice"
        );

        let loot_only = parse_actions(serde_json::json!([{
            "type": "enemy_loot_collected",
            "spawnGroupId": spawn_group_id,
            "spawnerIndex": spawner_index,
            "enemyIndex": enemy_index,
            "loot": {"currencies": {GOLD_CURRENCY_UUID: 999999999}},
            "time": 3
        }]));
        let mut unearned = run_from(&[(1, 40)], 40);
        unearned.current_floor_index = 0;
        unearned.slices[0].dungeon_settings_id = dungeon_id;
        assert!(collect_enemy_loot(&gd, &mut unearned, &loot_only).is_empty());
        assert!(unearned.collected_enemy_loot.is_empty());
    }

    #[test]
    fn generate_seed_deterministic() {
        let id = Uuid::parse_str("78f2b668-97ff-45d0-99fa-7343fd059480").unwrap();
        let s1 = generate_seed(id);
        let s2 = generate_seed(id);
        assert_eq!(s1, s2, "same id → same seed");
        assert_ne!(s1, 0, "non-zero seed");
    }

    fn game_data() -> blades_lib::game_data::GameData {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../deploy/static/parsed.json");
        let raw = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path:?}: {e}"));
        serde_json::from_str(&raw).expect("valid parsed.json")
    }

    fn slice_for(dungeon: &str, difficulty: u32, floor: u32) -> AbyssSliceEntry {
        AbyssSliceEntry {
            dungeon_settings_id: Uuid::parse_str(dungeon).unwrap(),
            difficulty_level: difficulty,
            hardcore: false,
            slice_index: 0,
            floor_index: floor,
            completed: false,
            enemy_killed: false,
        }
    }

    /// EVERY floor's generated data must describe THAT floor's dungeon.
    ///
    /// WHY THIS EXISTS
    ///
    /// The test that used to sit here asserted the opposite: that
    /// `build_generated_data()` always returns the two spawn groups
    /// `c41668b3…` / `9a057ca6…`. Those exist only in the floor-1 dungeon
    /// `663053f0…`, so the assertion was really "the Abyss always serves
    /// floor 1's enemies" — the bug, written down as the requirement, which is
    /// why it stayed green while six of seven live runs sat frozen at floor 0.
    ///
    /// The client resolves each generated id against the dungeon it was told to
    /// load. Ids from another dungeon resolve to nothing, so no enemy spawns, so
    /// no `enemy_killed` is sent, so the floor never completes.
    #[test]
    fn generated_data_matches_the_floors_own_dungeon() {
        let gd = game_data();
        // Floor 1, and three dungeons taken from real resumed runs in prod
        // (floors 30, 78 and 149) that were hung.
        for (dungeon, difficulty, floor) in [
            ("663053f0-3a46-4012-b004-6cb2e907f33c", 1u32, 1u32),
            ("85bf1a3a-0006-4abf-993c-f483ec7db298", 136, 30),
            ("65375990-e5b3-41cf-b5d3-cbe2c740cb1d", 400, 78),
            ("ef24eeb3-8181-48e2-ae3d-320bd6f5992c", 400, 149),
        ] {
            let uuid = Uuid::parse_str(dungeon).unwrap();
            let expected: std::collections::HashSet<Uuid> = gd
                .dungeons
                .get(&uuid)
                .unwrap_or_else(|| panic!("floor {floor} dungeon {dungeon} in parsed.json"))
                .spawn_info
                .enemy_spawn_groups
                .keys()
                .copied()
                .collect();
            assert!(
                !expected.is_empty(),
                "floor {floor} dungeon has spawn groups"
            );

            let data =
                blades_lib::util::dungeon::generate_for_dungeon(&gd, &uuid, difficulty as i64, 0)
                    .unwrap_or_else(|| panic!("floor {floor} generated data"));

            let got: std::collections::HashSet<Uuid> =
                data.enemy_generated_data.keys().copied().collect();
            assert_eq!(
                got, expected,
                "floor {floor} must be given its OWN spawn groups, not another dungeon's"
            );
            // And the enemies must be at the floor's difficulty, not level 1 —
            // the stub hard-coded 1, so a deep floor would have been trivial.
            for enemies in data.enemy_generated_data.values() {
                for e in enemies.iter().flatten() {
                    assert_eq!(
                        e.enemy_level, difficulty as i64,
                        "floor {floor} enemy level"
                    );
                }
            }
        }
    }

    /// The floor-1 dungeon is the ONLY one carrying the spawn groups the old
    /// stub hard-coded. This is the measurement that explains the bug: it is
    /// why floor 1 played and every other floor hung.
    #[test]
    fn the_old_stubs_spawn_groups_are_floor_one_only() {
        let gd = game_data();
        let a = Uuid::parse_str("c41668b3-ad8b-42b4-ba5d-a0574039a3cc").unwrap();
        let b = Uuid::parse_str("9a057ca6-5f8d-4700-8665-6c56de0e1103").unwrap();
        let floor1 = Uuid::parse_str("663053f0-3a46-4012-b004-6cb2e907f33c").unwrap();

        let f1 = &gd.dungeons[&floor1].spawn_info.enemy_spawn_groups;
        assert!(
            f1.contains_key(&a) && f1.contains_key(&b),
            "floor 1 has both"
        );

        for (id, d) in &gd.dungeons {
            if *id == floor1 {
                continue;
            }
            let g = &d.spawn_info.enemy_spawn_groups;
            assert!(
                !g.contains_key(&a) && !g.contains_key(&b),
                "dungeon {id} also carries a stub spawn group — the explanation \
                 for the hang would not hold"
            );
        }
    }

    /// A run resuming deep starts on the floor it resumed to, so `slices[0]`
    /// is that floor — not floor 1. Serving floor 1's data to a resumed run is
    /// what hung six of the seven live runs.
    #[test]
    fn a_resumed_runs_first_slice_is_the_resumed_floor() {
        let sd = test_static_abyss();
        let slices = build_slices_from(&sd, 12345, 150, 78, TEST_IPL, &ALL_QUESTS);
        assert_eq!(slices[0].floor_index, 78);
        // The guard that matters: whatever start_abyss serves must come from
        // slices[0], whose dungeon is NOT the floor-1 dungeon.
        let floor1 =
            build_slices_from(&sd, 12345, 150, 1, TEST_IPL, &ALL_QUESTS)[0].dungeon_settings_id;
        assert_ne!(
            slices[0].dungeon_settings_id, floor1,
            "a floor-78 resume must not be handed the floor-1 dungeon"
        );
    }

    /// A start floor past the top yields an empty run rather than a slice list
    /// that can never advance.
    #[test]
    fn a_start_floor_past_the_top_is_empty_not_stuck() {
        let sd = test_static_abyss();
        assert!(build_slices_from(&sd, 1, 150, 151, TEST_IPL, &ALL_QUESTS).is_empty());
    }

    #[test]
    fn a_floor_whose_dungeon_is_unknown_serves_an_empty_body() {
        let gd = game_data();
        assert!(
            blades_lib::util::dungeon::generate_for_dungeon(&gd, &Uuid::nil(), 1, 0).is_none(),
            "an unknown dungeon must yield None, never another dungeon's ids"
        );
        let empty = empty_generated_data();
        assert!(empty.enemy_generated_data.is_empty());
    }

    // ── Score-gauge rungs (#294, #8) ─────────────────────────────────────────

    struct Player {
        wallet: CompleteWallet,
        inventory: CompleteInventory,
        character: blades_lib::user_data::CompleteCharacter,
    }

    /// A level-40 run on a level-40 floor: every kill is a same-level kill worth 10.
    fn gauge_fixture() -> (AbyssRun, Player) {
        let mut run = run_from(&[(1, 40), (2, 40)], 40);
        run.current_floor_index = 0;
        for slice in &mut run.slices {
            slice.completed = false;
            slice.enemy_killed = false;
        }
        run.seed = 0x5EED_294;
        let mut character = blades_lib::user_data::CompleteCharacter::default();
        character.level = 40;
        let player = Player {
            wallet: CompleteWallet::default(),
            inventory: CompleteInventory {
                backpack: Default::default(),
                loadout: Default::default(),
                treasury: Default::default(),
                overflow_treasury: Default::default(),
                backpack_version: 0,
                treasury_version: 0,
            },
            character,
        };
        (run, player)
    }

    fn kills(n: u64) -> Vec<AbyssUpdateAction> {
        parse_actions(serde_json::Value::Array((0..n).map(kill).collect()))
    }

    /// One `/update`: score the actions, then pay what they crossed — the order the
    /// handler runs them in.
    fn update(
        run: &mut AbyssRun,
        player: &mut Player,
        actions: &[AbyssUpdateAction],
        tracker: &mut InventoryChangeTracker,
    ) -> Option<RewardGrant> {
        apply_actions(&real_static_abyss(), run, actions);
        grant_reached_rungs(
            run,
            u64::from(player.character.level),
            &mut player.wallet,
            &mut player.inventory,
            &mut player.character,
            tracker,
        )
    }

    fn advertised(run: &AbyssRun, level: u64) -> Option<(u32, RewardGrant)> {
        build_future_rewards(run.score, level, run.seed)
            .into_iter()
            .next()
            .map(|wire| (wire.score, wire.reward))
    }

    fn stack_counts(inventory: &CompleteInventory, grant: &RewardGrant) -> Vec<(Uuid, u64)> {
        let mut counts: Vec<_> = grant
            .stackable_items
            .keys()
            .map(|t| (*t, inventory.backpack.stackable_items.count(*t)))
            .collect();
        counts.sort();
        counts
    }

    /// NEGATIVE CONTROL — the bug. The update path as it stood (corpse loot +
    /// scoring) runs the score past the advertised rung and pays nothing for it.
    #[test]
    fn the_old_update_path_pays_no_rung() {
        let gd = game_data();
        let (mut run, mut player) = gauge_fixture();
        let (rung, promised) = advertised(&run, 40).unwrap();
        assert_eq!(rung, 35);

        let actions = kills(4);
        let mut tracker = InventoryChangeTracker::default();
        for grant in collect_enemy_loot(&gd, &mut run, &actions) {
            apply_reward(
                &grant,
                &mut player.wallet,
                &mut player.inventory,
                &mut player.character,
                &mut tracker,
            );
        }
        apply_actions(&real_static_abyss(), &mut run, &actions);

        assert_eq!(run.score, 40.0, "the gauge did fill past 35");
        assert_eq!(
            advertised(&run, 40).unwrap().0,
            50,
            "and the gauge moved on"
        );
        for template in promised.stackable_items.keys() {
            assert_eq!(
                player.inventory.backpack.stackable_items.count(*template),
                0,
                "without the grant step the advertised rung-35 reward never arrives"
            );
        }
        assert!(run.granted_future_rewards.is_empty());
    }

    /// Crossing one rung pays exactly what was advertised for it, once, and the
    /// advertisement moves on to the next rung in the same response.
    #[test]
    fn crossing_a_rung_pays_what_it_advertised_once() {
        let (mut run, mut player) = gauge_fixture();
        let (rung, promised) = advertised(&run, 40).unwrap();
        assert_eq!(rung, 35);
        assert!(!promised.is_empty());

        let mut tracker = InventoryChangeTracker::default();
        assert!(
            update(&mut run, &mut player, &kills(3), &mut tracker).is_none(),
            "30 points is below the first rung"
        );
        let paid = update(&mut run, &mut player, &kills(1), &mut tracker)
            .expect("the kill that reaches 40 crosses rung 35");
        assert_eq!(paid, promised, "the rung pays exactly what it advertised");
        assert_eq!(
            run.granted_future_rewards,
            std::collections::BTreeSet::from([35])
        );
        assert_eq!(advertised(&run, 40).unwrap().0, 50, "next rung advertised");

        let after_grant = stack_counts(&player.inventory, &paid);
        for (template, count) in &after_grant {
            assert_eq!(*count, promised.stackable_items[template]);
        }
        let update_wire = player.inventory.generate_client_update(&tracker);
        assert!(
            !update_wire.backpack.stackable_items.is_empty(),
            "the backpack delta carries the granted stack"
        );

        // A retried request — the same state handed to the grant again — pays nothing.
        let mut retry_tracker = InventoryChangeTracker::default();
        assert!(
            grant_reached_rungs(
                &mut run,
                40,
                &mut player.wallet,
                &mut player.inventory,
                &mut player.character,
                &mut retry_tracker,
            )
            .is_none(),
            "a rung is paid once per run"
        );
        assert_eq!(stack_counts(&player.inventory, &paid), after_grant);
    }

    /// A run persisted between the two requests (the server_state round trip) still
    /// remembers what it paid — the idempotency survives the database.
    #[test]
    fn the_paid_set_survives_persistence() {
        let (mut run, mut player) = gauge_fixture();
        let mut tracker = InventoryChangeTracker::default();
        update(&mut run, &mut player, &kills(4), &mut tracker).unwrap();
        let stored = serde_json::to_value(&run).unwrap();
        assert_eq!(stored["grantedFutureRewards"], serde_json::json!([35]));
        let mut reloaded: AbyssRun = serde_json::from_value(stored).unwrap();
        assert!(
            grant_reached_rungs(
                &mut reloaded,
                40,
                &mut player.wallet,
                &mut player.inventory,
                &mut player.character,
                &mut tracker,
            )
            .is_none()
        );

        // A run stored before this field existed deserializes with nothing paid.
        let mut legacy = serde_json::to_value(&gauge_fixture().0).unwrap();
        legacy
            .as_object_mut()
            .unwrap()
            .remove("grantedFutureRewards");
        let legacy: AbyssRun = serde_json::from_value(legacy).unwrap();
        assert!(legacy.granted_future_rewards.is_empty());
    }

    /// #312: one kill per request, all the way up — the ladder has ten rungs and the
    /// handler pays every one of them; nothing stops after the fifth. #424: nor after
    /// the tenth — past 650 the ladder steps on, and every response still advertises
    /// the next rung, which the client's reward handler requires.
    #[test]
    fn a_run_climbs_all_ten_rungs_and_on_past_650() {
        for level in [9u64, 40, 77, 100] {
            let (mut run, mut player) = gauge_fixture();
            player.character.level = level as u16;
            let mut paid = Vec::new();
            while run.score < 1_300.0 {
                let mut tracker = InventoryChangeTracker::default();
                let showing = advertised(&run, level).map(|(rung, _)| rung);
                if update(&mut run, &mut player, &kills(1), &mut tracker).is_some() {
                    paid.push(showing.expect("a paid rung was advertised first"));
                }
                assert!(
                    !build_future_rewards(run.score, level, run.seed).is_empty(),
                    "level {level}: score {} advertises no next rung",
                    run.score
                );
            }
            let mut expected = abyss_rewards::ABYSS_LADDER.to_vec();
            expected.extend([810, 970, 1130, 1290]);
            assert_eq!(paid, expected, "level {level}");
        }
    }

    /// #424 (Dwalin, level 77): a level-100 character run from floor 149 — 30 a kill on
    /// the flat deep-floor tail — crosses 650 around kill 22 and keeps being paid on
    /// the kill it reaches each later rung, as the client's own gauge does.
    #[test]
    fn a_level_100_run_from_floor_149_keeps_paying_past_650() {
        let ipl = initial_player_level(&real_job_pools(), 100);
        let floors = served_run(ipl, 149, 12, DEEP_FLOOR_KILLS);
        assert_eq!(floors[0].0, 149);
        let server = replay(ipl, &floors);
        let rungs: Vec<u32> = server.iter().flat_map(|(_, r)| r.iter().copied()).collect();
        let mut expected = abyss_rewards::ABYSS_LADDER.to_vec();
        expected.extend([810, 970]);
        assert_eq!(rungs, expected, "{server:?}");
        assert_eq!(
            client_gauge(84, &floors),
            server,
            "paid on the client's own kill"
        );
    }

    /// The wire shape the client needs on the response that pays 650: `reward` AND a
    /// one-entry `abyssFutureRewards` naming 810. An empty list there is what threw.
    #[test]
    fn the_response_that_pays_650_advertises_810() {
        let (mut run, mut player) = gauge_fixture();
        run.granted_future_rewards = abyss_rewards::ABYSS_LADDER
            .iter()
            .copied()
            .filter(|r| *r < 650)
            .collect();
        run.score = 640.0;
        let mut tracker = InventoryChangeTracker::default();
        let mut paid = None;
        while paid.is_none() {
            paid = update(&mut run, &mut player, &kills(1), &mut tracker);
        }
        assert!(run.granted_future_rewards.contains(&650));
        let wire = serde_json::to_value(build_future_rewards(run.score, 40, run.seed)).unwrap();
        let list = wire.as_array().expect("abyssFutureRewards is a list");
        assert_eq!(list.len(), 1, "{wire}");
        assert_eq!(list[0]["score"], serde_json::json!(810));
        assert!(
            list[0]["reward"].as_object().is_some_and(|r| !r.is_empty()),
            "{wire}"
        );
        // #424, Durin: after the first golden chest's two materials comes the second.
        assert_eq!(
            list[0]["reward"],
            serde_json::json!({"chests": [{"level": 40, "tier": 3}]}),
            "810 is the second golden chest: {wire}"
        );
    }

    /// One kill per `/update`, through the handler's own scoring and paying, recording
    /// for every paying update the rung the client was advertised before it and the
    /// grant the update actually paid.
    fn paid_with_adverts(
        level: u32,
        ipl: u32,
        seed: i64,
        floors: &[(u32, &str, u32, &[&str])],
    ) -> Vec<((u32, RewardGrant), Vec<u32>, RewardGrant)> {
        let mut run = run_from(&floors.iter().map(|f| (f.0, f.2)).collect::<Vec<_>>(), ipl);
        run.current_floor_index = 0;
        run.seed = seed;
        for (slice, floor) in run.slices.iter_mut().zip(floors) {
            slice.dungeon_settings_id = Uuid::parse_str(floor.1).unwrap();
            slice.completed = false;
            slice.enemy_killed = false;
        }
        let (_, mut player) = gauge_fixture();
        player.character.level = level as u16;
        let mut tracker = InventoryChangeTracker::default();
        let mut out = Vec::new();
        let mut time = 0;
        for (_, _, _, groups) in floors {
            for group in *groups {
                time += 1;
                let showing =
                    advertised(&run, u64::from(level)).expect("a next rung is always advertised");
                let before = run.granted_future_rewards.clone();
                let action = parse_actions(serde_json::json!([{
                    "type": "enemy_killed", "spawnGroupId": group, "spawnerIndex": 0,
                    "enemyIndex": 0, "xpReward": 0.0, "time": time
                }]));
                if let Some(grant) = update(&mut run, &mut player, &action, &mut tracker) {
                    let mut rungs: Vec<u32> = run
                        .granted_future_rewards
                        .difference(&before)
                        .copied()
                        .collect();
                    rungs.sort();
                    out.push((showing, rungs, grant));
                }
            }
            let completed =
                parse_actions(serde_json::json!([{"type": "abyss_slice_completed", "time": 0}]));
            update(&mut run, &mut player, &completed, &mut tracker);
        }
        out
    }

    fn is_golden_chest(grant: &RewardGrant) -> bool {
        grant.chests.iter().any(|c| c.tier == 3)
    }

    /// A grant with the ids the grant path mints (item instance ids, treasury chest
    /// ids) blanked, so an advertisement and a payment compare on what they give.
    fn without_minted_ids(grant: &RewardGrant) -> RewardGrant {
        let mut grant = grant.clone();
        grant
            .items
            .iter_mut()
            .for_each(|item| item.id = Uuid::nil());
        grant.chests.iter_mut().for_each(|chest| chest.id = None);
        grant
    }

    /// Checks [`paid_with_adverts`]' updates: the first rung each one paid is the rung
    /// advertised before it, and a one-rung update paid exactly the advertised reward.
    /// Returns, rung by rung from the golden chest (360) on, `G` for a golden chest and
    /// `m` for anything else.
    fn check_paid_as_advertised(
        level: u32,
        seed: i64,
        paid: &[((u32, RewardGrant), Vec<u32>, RewardGrant)],
    ) -> String {
        let mut kinds = String::new();
        for ((rung, shown), paid_rungs, grant) in paid {
            assert_eq!(
                paid_rungs[0], *rung,
                "level {level}: the first rung paid is the advertised one"
            );
            if paid_rungs.len() == 1 {
                assert_eq!(
                    without_minted_ids(grant),
                    without_minted_ids(shown),
                    "level {level}: rung {rung}"
                );
            }
            for r in paid_rungs.iter().filter(|r| **r >= 360) {
                let one =
                    abyss_rewards::future_reward_for_rung(*r, u64::from(level), seed).unwrap();
                kinds.push(if is_golden_chest(&one) { 'G' } else { 'm' });
            }
        }
        kinds
    }

    /// #424, Durin (message 2927): "Completing the Abyss from levels 140 to 149 used to
    /// earn two golden chests" — and the build he tested paid one. Ten floors from 140
    /// at retail's deep-floor kills reach the second golden chest (810) and not the
    /// third (1290), at his level and at 100, on the kill the client's gauge gets there,
    /// and each paid rung is exactly the one advertised before it.
    #[test]
    fn a_run_from_floor_140_to_149_earns_two_golden_chests() {
        for level in [77u32, 100] {
            let ipl = initial_player_level(&real_job_pools(), level);
            let floors = served_run(ipl, 140, 10, DEEP_FLOOR_KILLS);
            assert_eq!((floors[0].0, floors[9].0), (140, 149));
            let server = replay(ipl, &floors);
            assert_eq!(
                client_gauge(ipl, &floors),
                server,
                "level {level}: paid on the client's kill"
            );
            for nonce in 0..16u64 {
                let seed = generate_run_seed(Uuid::from_u128(0x424), nonce);
                let paid = paid_with_adverts(level, ipl, seed, &floors);
                let golden = paid
                    .iter()
                    .filter(|(_, _, grant)| is_golden_chest(grant))
                    .count();
                assert_eq!(golden, 2, "level {level} nonce {nonce}: {paid:?}");
                let rungs: Vec<u32> = paid
                    .iter()
                    .flat_map(|(_, r, _)| r.iter().copied())
                    .collect();
                assert!(
                    rungs.contains(&810) && !rungs.contains(&1290),
                    "level {level}: {rungs:?}"
                );
                assert_eq!(
                    check_paid_as_advertised(level, seed, &paid),
                    "GmmG",
                    "level {level}: {rungs:?}"
                );
            }
        }
    }

    /// The cycle on a long run, low level and deep: a level-9 character from floor 1 and
    /// a level-100 one from floor 149 (memory: Abyss changes need both). Past the first
    /// golden chest every third rung is a golden chest, the two between are materials,
    /// every response advertises one next rung, and each paid reward is the one shown.
    #[test]
    fn long_runs_cycle_golden_chest_then_two_materials_at_level_9_and_100() {
        for (level, start, count, kills) in [
            (9u32, 1u32, 60usize, MIXED_KILLS),
            (100, 149, 30, DEEP_FLOOR_KILLS),
        ] {
            let ipl = initial_player_level(&real_job_pools(), level);
            let floors = served_run(ipl, start, count, kills);
            assert_eq!(floors.len(), count, "level {level}: {count} floors served");
            let paid = paid_with_adverts(level, ipl, 0x5EED_424, &floors);
            let rungs: Vec<u32> = paid
                .iter()
                .flat_map(|(_, r, _)| r.iter().copied())
                .collect();
            assert!(
                rungs.iter().any(|r| *r >= 1_770),
                "level {level}: the run reaches a third cycle: {rungs:?}"
            );
            let kinds = check_paid_as_advertised(level, 0x5EED_424, &paid);
            let expected: String = "Gmm"
                .repeat(kinds.len().div_ceil(3))
                .chars()
                .take(kinds.len())
                .collect();
            assert_eq!(kinds, expected, "level {level}: {rungs:?}");
            let golden = paid
                .iter()
                .filter(|(_, _, grant)| is_golden_chest(grant))
                .count();
            assert_eq!(
                golden,
                kinds.matches('G').count(),
                "level {level}: golden chests actually paid"
            );
        }
    }

    /// A captured retail run (`initialPlayerLevel` 10, from floor 1): each floor's
    /// dungeon, its difficulty, and the `enemy_killed` actions sent on it, in order.
    const RETAIL_RUN_FLOORS: [(&str, u32, u64); 16] = [
        ("663053f0-3a46-4012-b004-6cb2e907f33c", 1, 3),
        ("4de80b69-fe4e-4ed5-a556-71e5b7c82ed0", 2, 3),
        ("1396d90c-c38e-47c6-a9da-6e98c49788e5", 3, 2),
        ("fe22c3c8-e4c9-491c-bd85-7c0ba9dc6b31", 4, 5),
        ("44e0d7cd-26a1-4183-996b-056a484a5e2e", 5, 3),
        ("5cc26070-12ac-4adc-b55d-da6fed6934ee", 6, 6),
        ("cc9c27fd-1917-4b0a-a62e-87cfb07e7c6d", 7, 2),
        ("d30de853-68ca-4360-b060-81aaf182d940", 8, 2),
        ("84e70169-4e8c-4820-936d-18976b871c8d", 9, 6),
        ("7924c82d-f6b3-4eb6-9edb-9b1349a1da84", 10, 3),
        ("ad7a91a8-c47e-47ab-b78f-f7559123a879", 12, 6),
        ("73aa75cb-1109-4e96-b7a2-73e55aaa99a2", 14, 3),
        ("0ec5e913-6074-4490-abaa-f1802827b007", 16, 6),
        ("2c0e2b66-2642-409c-a7c9-2184c6c51c6c", 20, 7),
        ("28ffdb77-161e-49a4-897e-7a8f679264d6", 24, 7),
        ("4c793f15-aa4b-406f-be88-9689085fdc05", 28, 1),
    ];

    /// The kill (1-based, over the whole run) on whose response retail paid each rung,
    /// 35 through 490. Retail's server and the client agree by construction, so these
    /// are where the client's own gauge crossed.
    const RETAIL_PAID_AT_KILL: [usize; 9] = [24, 26, 28, 33, 38, 43, 47, 51, 61];

    /// Replays the captured run through the real handler steps, one kill per request,
    /// and returns the kill each rung was paid on.
    fn replay_retail_run() -> Vec<usize> {
        let (_, mut player) = gauge_fixture();
        let mut run = run_from(&[], 10);
        run.slices = RETAIL_RUN_FLOORS
            .iter()
            .enumerate()
            .map(|(i, (dungeon, difficulty, _))| slice_for(dungeon, *difficulty, i as u32 + 1))
            .collect();
        run.current_floor_index = 0;
        let completed = parse_actions(serde_json::json!([
            {"type": "abyss_slice_completed", "time": 1}
        ]));
        let mut paid_at = Vec::new();
        let mut kill_no = 0;
        for (_, _, floor_kills) in RETAIL_RUN_FLOORS {
            for _ in 0..floor_kills {
                kill_no += 1;
                let mut tracker = InventoryChangeTracker::default();
                let before = run.granted_future_rewards.len();
                update(&mut run, &mut player, &kills(1), &mut tracker);
                paid_at.extend(
                    std::iter::repeat(kill_no).take(run.granted_future_rewards.len() - before),
                );
            }
            update(
                &mut run,
                &mut player,
                &completed,
                &mut InventoryChangeTracker::default(),
            );
        }
        paid_at
    }

    /// #312, the defect. The server must never pay a rung before the client's gauge gets
    /// there: the client then takes that rung as its new floor, its own score sits below
    /// it, and the gauge stops filling for the rest of the run. Scored at a flat 1.0 the
    /// critter floors of this captured run put the server ahead from the first rung (35
    /// paid on kill 18, the client got there on kill 24).
    #[test]
    fn the_server_never_pays_a_rung_before_the_clients_gauge_reaches_it() {
        let paid_at = replay_retail_run();
        for (rung, (server, client)) in abyss_rewards::ABYSS_LADDER
            .iter()
            .zip(paid_at.iter().zip(RETAIL_PAID_AT_KILL))
        {
            assert!(
                *server >= client,
                "rung {rung} paid on kill {server}, before the client's gauge reached it on kill {client} (all: {paid_at:?})"
            );
        }
        // With the one-level EPL margin (`never_ahead_kill_score`) the rungs land after
        // retail's, never before. These kills name no spawn group, so they score at the
        // floor's LOWEST multiplier, which trails on its own (#468); the spawn-group
        // replay `replaying_the_retail_run_never_pays_ahead_of_retails_client` trails by 5.
        for (server, client) in paid_at.iter().zip(RETAIL_PAID_AT_KILL) {
            assert!(
                server - client <= 13,
                "trailed retail by {} kills: {paid_at:?}",
                server - client
            );
        }
    }

    /// NEGATIVE CONTROL: the same run scored at a flat 1.0, as the server did, pays the
    /// first rung six kills early — the replay above can tell the two apart.
    #[test]
    fn a_flat_multiplier_pays_the_first_rung_early() {
        let sd = real_static_abyss();
        let mut score = 0.0;
        let mut kill_no = 0;
        'run: for (_, difficulty, floor_kills) in RETAIL_RUN_FLOORS {
            for _ in 0..floor_kills {
                kill_no += 1;
                score += sd.kill_score(difficulty as i32 - 10) as f64;
                if score >= 35.0 {
                    break 'run;
                }
            }
        }
        assert_eq!(kill_no, 18);
        assert!(kill_no < RETAIL_PAID_AT_KILL[0]);
    }

    /// One request that crosses two rungs pays both, merged into one `reward` —
    /// the captured retail shape (a level-79 kill crossing 35 and 50 came back as
    /// `{"stackableItems":{…},"chests":[{"id":"875","tier":1,"level":79}]}`).
    #[test]
    fn crossing_two_rungs_in_one_update_pays_both() {
        let (mut run, mut player) = gauge_fixture();
        run.score = 34.0;
        let rung35 = abyss_rewards::future_reward_for_rung(35, 40, run.seed).unwrap();

        let mut tracker = InventoryChangeTracker::default();
        let paid = update(&mut run, &mut player, &kills(2), &mut tracker)
            .expect("34 + 20 crosses 35 and 50");
        assert_eq!(run.score, 54.0);
        assert_eq!(
            run.granted_future_rewards,
            std::collections::BTreeSet::from([35, 50])
        );
        assert_eq!(
            paid.stackable_items, rung35.stackable_items,
            "rung 35's stack"
        );
        assert_eq!(paid.chests.len(), 1, "rung 50's chest");
        assert_eq!((paid.chests[0].tier, paid.chests[0].level), (1, 40));
        let chest_id = paid.chests[0]
            .id
            .clone()
            .expect("the treasury id is echoed");
        assert!(player.inventory.treasury.get_chest(&chest_id).is_some());
        assert_eq!(tracker.modified_treasury.added, vec![chest_id]);
        assert_eq!(advertised(&run, 40).unwrap().0, 70, "next rung advertised");

        let wire = serde_json::to_value(&paid).unwrap();
        let mut keys: Vec<_> = wire.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, vec!["chests", "stackableItems"]);
        assert_eq!(wire["chests"][0]["tier"], 1);
        assert!(wire["chests"][0]["id"].is_string());
    }

    /// CONTROL: a run that never reaches the first rung is paid nothing, and a run
    /// that ends there leaves nothing behind for the next run.
    #[test]
    fn a_run_below_the_first_rung_pays_nothing() {
        let (mut run, mut player) = gauge_fixture();
        let mut tracker = InventoryChangeTracker::default();
        assert!(update(&mut run, &mut player, &kills(3), &mut tracker).is_none());
        assert_eq!(run.score, 30.0);
        assert!(run.granted_future_rewards.is_empty());
        assert!(player.inventory.backpack.stackable_items.is_empty());
        assert!(player.inventory.treasury.chests().is_empty());
        assert_eq!(advertised(&run, 40).unwrap().0, 35, "still climbing to 35");
    }

    /// The gear rung's instance id is a function of the per-character seed, so a
    /// second run advertises the same id. Paying it must not overwrite the copy the
    /// player already holds.
    /// Pinned before #964, which pays smithing materials for gear: run with it off
    /// ([`blades_lib::features::abyss_smithing::without`]).
    #[test]
    fn a_held_gear_id_is_reminted_not_overwritten() {
        blades_lib::features::abyss_smithing::without(a_held_gear_id_is_reminted_not_overwritten_before_964)
    }

    fn a_held_gear_id_is_reminted_not_overwritten_before_964() {
        let (mut run, mut player) = gauge_fixture();
        let gear = abyss_rewards::future_reward_for_rung(260, 40, run.seed).unwrap();
        assert_eq!(gear.items.len(), 1, "rung 260 grants one piece of gear");
        let advertised_id = gear.items[0].id;
        let mut held = gear.items[0].item.clone();
        held.tempering_level = 5;
        player
            .inventory
            .backpack
            .items
            .0
            .insert(advertised_id, held);

        run.granted_future_rewards = abyss_rewards::ABYSS_LADDER
            .iter()
            .copied()
            .filter(|r| *r < 260)
            .collect();
        run.score = 255.0;
        let mut tracker = InventoryChangeTracker::default();
        let paid = update(&mut run, &mut player, &kills(1), &mut tracker).unwrap();
        assert_eq!(paid.items.len(), 1);
        assert_ne!(paid.items[0].id, advertised_id, "a held id is re-minted");
        assert_eq!(
            player.inventory.backpack.items.0[&advertised_id].tempering_level, 5,
            "the copy already held is untouched"
        );
        assert!(
            player
                .inventory
                .backpack
                .items
                .0
                .contains_key(&paid.items[0].id)
        );
    }

    // ── The gauge against the captured retail runs (#312) ──────────────────

    /// Every kill of the captured retail runs that paid gauge rungs, floor by floor:
    /// `(floorIndex, dungeon, difficulty, the spawnGroupId of each kill in order)`.
    /// The first is character 78f2b668 at initialPlayerLevel 10 from floor 1 (65 kills,
    /// `/start` capture 12011); the second 97cf5fa6 at 75 from floor 90 (35087).
    const RETAIL_RUN_IPL10: [(u32, &str, u32, &[&str]); 16] = [
        (
            1,
            "663053f0-3a46-4012-b004-6cb2e907f33c",
            1,
            &[
                "c41668b3-ad8b-42b4-ba5d-a0574039a3cc",
                "c41668b3-ad8b-42b4-ba5d-a0574039a3cc",
                "9a057ca6-5f8d-4700-8665-6c56de0e1103",
            ],
        ),
        (
            2,
            "4de80b69-fe4e-4ed5-a556-71e5b7c82ed0",
            2,
            &[
                "421ede71-4cf3-499c-aee3-ef83db34f22d",
                "d0ec4eee-089c-4909-ba6e-6cadcc453121",
                "d0ec4eee-089c-4909-ba6e-6cadcc453121",
            ],
        ),
        (
            3,
            "1396d90c-c38e-47c6-a9da-6e98c49788e5",
            3,
            &[
                "e885f3eb-a828-47a6-b4a8-96eec96d17c7",
                "e885f3eb-a828-47a6-b4a8-96eec96d17c7",
            ],
        ),
        (
            4,
            "fe22c3c8-e4c9-491c-bd85-7c0ba9dc6b31",
            4,
            &[
                "0e302177-29b0-4808-8bb6-f429d1812102",
                "0e302177-29b0-4808-8bb6-f429d1812102",
                "0e302177-29b0-4808-8bb6-f429d1812102",
                "0e302177-29b0-4808-8bb6-f429d1812102",
                "0e302177-29b0-4808-8bb6-f429d1812102",
            ],
        ),
        (
            5,
            "44e0d7cd-26a1-4183-996b-056a484a5e2e",
            5,
            &[
                "7597ec37-ca26-43ea-8aef-50cb2aed320b",
                "7597ec37-ca26-43ea-8aef-50cb2aed320b",
                "7597ec37-ca26-43ea-8aef-50cb2aed320b",
            ],
        ),
        (
            6,
            "5cc26070-12ac-4adc-b55d-da6fed6934ee",
            6,
            &[
                "2d2a213f-dd06-49bb-8925-c370a2b2d766",
                "2d2a213f-dd06-49bb-8925-c370a2b2d766",
                "2d2a213f-dd06-49bb-8925-c370a2b2d766",
                "2d2a213f-dd06-49bb-8925-c370a2b2d766",
                "2d2a213f-dd06-49bb-8925-c370a2b2d766",
                "2d2a213f-dd06-49bb-8925-c370a2b2d766",
            ],
        ),
        (
            7,
            "cc9c27fd-1917-4b0a-a62e-87cfb07e7c6d",
            7,
            &[
                "832b5f9a-6ce1-4391-829b-8457ad3172ff",
                "832b5f9a-6ce1-4391-829b-8457ad3172ff",
            ],
        ),
        (
            8,
            "d30de853-68ca-4360-b060-81aaf182d940",
            8,
            &[
                "c45159d4-9630-457c-a703-9f74fdf4be7e",
                "c45159d4-9630-457c-a703-9f74fdf4be7e",
            ],
        ),
        (
            9,
            "84e70169-4e8c-4820-936d-18976b871c8d",
            9,
            &[
                "d3f5848e-ba7f-4484-93be-52e15b2407ad",
                "89f7c6a9-bfaa-4191-8a3b-ffff433f1766",
                "cc150364-705d-4ae5-b5f4-9c0e46128f6a",
                "cc150364-705d-4ae5-b5f4-9c0e46128f6a",
                "cc150364-705d-4ae5-b5f4-9c0e46128f6a",
                "d3f5848e-ba7f-4484-93be-52e15b2407ad",
            ],
        ),
        (
            10,
            "7924c82d-f6b3-4eb6-9edb-9b1349a1da84",
            10,
            &[
                "da988347-e455-43ce-b205-f48724631301",
                "da988347-e455-43ce-b205-f48724631301",
                "da988347-e455-43ce-b205-f48724631301",
            ],
        ),
        (
            11,
            "ad7a91a8-c47e-47ab-b78f-f7559123a879",
            12,
            &[
                "409178a6-44a7-462b-aa96-bfd0b83e8df0",
                "409178a6-44a7-462b-aa96-bfd0b83e8df0",
                "409178a6-44a7-462b-aa96-bfd0b83e8df0",
                "409178a6-44a7-462b-aa96-bfd0b83e8df0",
                "409178a6-44a7-462b-aa96-bfd0b83e8df0",
                "409178a6-44a7-462b-aa96-bfd0b83e8df0",
            ],
        ),
        (
            12,
            "73aa75cb-1109-4e96-b7a2-73e55aaa99a2",
            14,
            &[
                "cd20d169-2cf7-4490-825f-3342fbfa79ae",
                "cd20d169-2cf7-4490-825f-3342fbfa79ae",
                "cd20d169-2cf7-4490-825f-3342fbfa79ae",
            ],
        ),
        (
            13,
            "0ec5e913-6074-4490-abaa-f1802827b007",
            16,
            &[
                "998b8cd8-75e2-4826-af97-253bd1ad378a",
                "998b8cd8-75e2-4826-af97-253bd1ad378a",
                "17fca83f-dfe0-484c-a1e8-6a96c104f621",
                "998b8cd8-75e2-4826-af97-253bd1ad378a",
                "17fca83f-dfe0-484c-a1e8-6a96c104f621",
                "998b8cd8-75e2-4826-af97-253bd1ad378a",
            ],
        ),
        (
            14,
            "2c0e2b66-2642-409c-a7c9-2184c6c51c6c",
            20,
            &[
                "7d4e8432-9477-4642-a56d-80f88c62f817",
                "7d4e8432-9477-4642-a56d-80f88c62f817",
                "7d4e8432-9477-4642-a56d-80f88c62f817",
                "d6a0f996-661a-4a15-b0b7-9a9add22aa22",
                "7d4e8432-9477-4642-a56d-80f88c62f817",
                "7d4e8432-9477-4642-a56d-80f88c62f817",
                "7d4e8432-9477-4642-a56d-80f88c62f817",
            ],
        ),
        (
            15,
            "28ffdb77-161e-49a4-897e-7a8f679264d6",
            24,
            &[
                "c39c5257-ce4f-4160-a992-1e3a523a253e",
                "c39c5257-ce4f-4160-a992-1e3a523a253e",
                "c39c5257-ce4f-4160-a992-1e3a523a253e",
                "6ad2e6c0-40ac-456c-b294-7422dafe0fb0",
                "c39c5257-ce4f-4160-a992-1e3a523a253e",
                "c39c5257-ce4f-4160-a992-1e3a523a253e",
                "6ad2e6c0-40ac-456c-b294-7422dafe0fb0",
            ],
        ),
        (
            16,
            "4c793f15-aa4b-406f-be88-9689085fdc05",
            28,
            &["eaf9d5f0-3ee3-4e9e-bac6-0f866a704d2a"],
        ),
    ];
    const RETAIL_RUN_IPL75: [(u32, &str, u32, &[&str]); 1] = [(
        90,
        "f00dea4c-025d-4233-a503-8ab28ef53c80",
        100,
        &[
            "16d2aa0a-70e4-4a6e-b423-a188b163beb9",
            "473b13bd-0e2a-4efe-9c72-be5746d1ba33",
            "473b13bd-0e2a-4efe-9c72-be5746d1ba33",
        ],
    )];

    /// Replay a captured run kill by kill, one `/update` per kill as retail sent them,
    /// and return `(kill number, rungs that update paid)` for every paying update.
    fn replay(ipl: u32, floors: &[(u32, &str, u32, &[&str])]) -> Vec<(usize, Vec<u32>)> {
        replay_with(ipl, false, floors)
    }

    /// [`replay`] for a run whose `ipl` is the client's own reported EPL (#8).
    fn replay_with(
        ipl: u32,
        client_epl_reported: bool,
        floors: &[(u32, &str, u32, &[&str])],
    ) -> Vec<(usize, Vec<u32>)> {
        replay_reporting(ipl, client_epl_reported, floors, None)
    }

    /// [`replay_with`], with the session reporting `session_epl` on every `/update`
    /// (the handler's [`reconcile_client_epl`] step); `None` skips that step.
    fn replay_reporting(
        ipl: u32,
        client_epl_reported: bool,
        floors: &[(u32, &str, u32, &[&str])],
        session_epl: Option<Option<u32>>,
    ) -> Vec<(usize, Vec<u32>)> {
        let mut run = run_from(&floors.iter().map(|f| (f.0, f.2)).collect::<Vec<_>>(), ipl);
        run.client_epl_reported = client_epl_reported;
        run.current_floor_index = 0;
        let reconcile = |run: &mut AbyssRun| {
            if let Some(reported) = session_epl {
                reconcile_client_epl(run, reported);
            }
        };
        for (slice, floor) in run.slices.iter_mut().zip(floors) {
            slice.dungeon_settings_id = Uuid::parse_str(floor.1).unwrap();
            slice.completed = false;
            slice.enemy_killed = false;
        }
        let (_, mut player) = gauge_fixture();
        let mut tracker = InventoryChangeTracker::default();
        let mut paid = Vec::new();
        let mut kill_no = 0;
        for (_, _, _, groups) in floors {
            for group in *groups {
                kill_no += 1;
                let before = run.granted_future_rewards.clone();
                let action = parse_actions(serde_json::json!([{
                    "type": "enemy_killed", "spawnGroupId": group, "spawnerIndex": 0,
                    "enemyIndex": 0, "xpReward": 0.0, "time": kill_no
                }]));
                reconcile(&mut run);
                if update(&mut run, &mut player, &action, &mut tracker).is_some() {
                    let mut rungs: Vec<u32> = run
                        .granted_future_rewards
                        .difference(&before)
                        .copied()
                        .collect();
                    rungs.sort();
                    paid.push((kill_no, rungs));
                }
            }
            let completed =
                parse_actions(serde_json::json!([{"type": "abyss_slice_completed", "time": 0}]));
            update(&mut run, &mut player, &completed, &mut tracker);
        }
        paid
    }

    /// The report: "the gauge isn't showing the progress after the first one". The
    /// client fills the gauge from its own score and moves it on only when a response
    /// carries `reward`, so every rung has to be paid on the kill that crosses it on
    /// the client. Retail did exactly that: its client, at the run's EPL 10 and the
    /// spawn-group multipliers, reaches each rung on the kill retail paid it. The
    /// per-floor table (lowest multiplier of the floor) paid 2 of 9 on time and the rest
    /// up to 7 kills late — by kill 58, when it paid 360, the client had passed 490 —
    /// leaving the gauge pinned full.
    ///
    /// Our server no longer knows the EPL exactly, so it scores with a one-level margin
    /// ([`never_ahead_kill_score`]): replaying the same kills it must never pay a rung
    /// before the client reaches it, and trails by a bounded number of kills.
    #[test]
    fn replaying_the_retail_run_never_pays_ahead_of_retails_client() {
        let retail_paid = vec![
            (24, vec![35]),
            (26, vec![50]),
            (28, vec![70]),
            (33, vec![95]),
            (38, vec![135]),
            (43, vec![190]),
            (47, vec![260]),
            (51, vec![360]),
            (61, vec![490]),
        ];
        assert_eq!(
            client_gauge(10, &RETAIL_RUN_IPL10),
            retail_paid,
            "retail paid these rungs on these kills (captures 12117 ... 12222), and no others"
        );
        let server = replay(10, &RETAIL_RUN_IPL10);
        let (early, lag) = early_and_lag(&server, &retail_paid);
        println!("ipl-10 retail replay: server {server:?}, worst lag {lag}");
        assert!(early.is_empty(), "paid before the client reached {early:?}");
        assert!(
            lag <= MAX_LAG_KILLS,
            "a rung trailed the client by {lag} kills"
        );
    }

    /// The deep run: one kill crossed 35 and 50 at once (retail merged both into one
    /// `reward`), the next crossed 70.
    #[test]
    fn replaying_the_deep_retail_run_pays_its_two_updates() {
        assert_eq!(
            replay(75, &RETAIL_RUN_IPL75),
            vec![(2, vec![35, 50]), (3, vec![70])]
        );
    }

    // ── A level-100 run from floor 149 (#294) ──────────────────────────────

    /// The real `deploy/static/job_pools.json`, as the server loads it.
    fn real_job_pools() -> serde_json::Value {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../deploy/static/job_pools.json");
        let raw = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path:?}: {e}"));
        serde_json::from_str(&raw).expect("valid job_pools.json")
    }

    /// The client's gauge, as `AbyssController.NotifyEnemyKill` fills it: each kill adds
    /// `GetKillScore(enemy.Level - EffectivePlayerLevel) * killScoreMultiplier` (RVA
    /// 0x1C811D4), the level being the enemy's — the slice difficulty, which is the
    /// `enemyLevel` the generated data carries — and the EPL the client's own
    /// (`NotifyStart`'s argument, never `/start`'s `initialPlayerLevel`). Returns
    /// `(kill number, rungs that kill reached)` for every kill that reached one.
    fn client_gauge(epl: u32, floors: &[(u32, &str, u32, &[&str])]) -> Vec<(usize, Vec<u32>)> {
        let sd = real_static_abyss();
        let (mut score, mut kill_no, mut reached) = (0.0, 0, Vec::new());
        for (_, dungeon, level, groups) in floors {
            for group in *groups {
                kill_no += 1;
                let multiplier = abyss_kill_score::kill_multiplier(
                    Uuid::parse_str(group).ok(),
                    Uuid::parse_str(dungeon).unwrap(),
                    *level,
                )
                .unwrap_or(FALLBACK_KILL_SCORE_MULTIPLIER);
                let before = score;
                score += multiplier * sd.kill_score(*level as i32 - epl as i32) as f64;
                // The client knows only the rung it was advertised, so its gauge
                // crosses whatever the ladder holds — past 650 too (#424).
                let rungs: Vec<u32> = abyss_rewards::ladder()
                    .take_while(|rung| score >= f64::from(*rung))
                    .filter(|rung| before < f64::from(*rung))
                    .collect();
                if !rungs.is_empty() {
                    reached.push((kill_no, rungs));
                }
            }
        }
        reached
    }

    /// Retail's own deep-floor kills (character 97cf5fa6, floor 90, difficulty 100).
    const DEEP_FLOOR_KILLS: &[&str] = &[
        "16d2aa0a-70e4-4a6e-b423-a188b163beb9",
        "473b13bd-0e2a-4efe-9c72-be5746d1ba33",
        "473b13bd-0e2a-4efe-9c72-be5746d1ba33",
    ];

    /// A mixed floor's kills: a critter (0.33), an ordinary enemy and a deep-floor one,
    /// so the never-ahead sweeps cover every multiplier, not just 1.0.
    const MIXED_KILLS: &[&str] = &[
        "998b8cd8-75e2-4826-af97-253bd1ad378a",
        "17fca83f-dfe0-484c-a1e8-6a96c104f621",
        "473b13bd-0e2a-4efe-9c72-be5746d1ba33",
    ];

    /// The first `count` floors a run started at floor `start` and `ipl` serves, each
    /// cleared with `kills`.
    fn served_run(
        ipl: u32,
        start: u32,
        count: usize,
        kills: &'static [&'static str],
    ) -> Vec<(u32, &'static str, u32, &'static [&'static str])> {
        build_run_slices(&real_static_abyss(), 0x294, start, ipl, &ALL_QUESTS)
            .iter()
            .take(count)
            .map(|s| {
                (
                    s.floor_index,
                    "f00dea4c-025d-4233-a503-8ab28ef53c80",
                    s.difficulty_level,
                    kills,
                )
            })
            .collect()
    }

    /// The first four floors #294's run serves from floor 149 at `ipl` — twelve kills.
    fn level_100_run_from_149(ipl: u32) -> Vec<(u32, &'static str, u32, &'static [&'static str])> {
        served_run(ipl, 149, 4, DEEP_FLOOR_KILLS)
    }

    /// The most kills a rung may trail the client by on the replays and sweeps below.
    const MAX_LAG_KILLS: usize = 12;

    /// Every rung the server paid before the client's gauge reached it, and the worst
    /// number of kills a paid rung trailed the client by.
    fn early_and_lag(
        server: &[(usize, Vec<u32>)],
        client: &[(usize, Vec<u32>)],
    ) -> (Vec<u32>, usize) {
        let reached = |rung: u32| {
            client
                .iter()
                .find(|(_, rungs)| rungs.contains(&rung))
                .map(|(k, _)| *k)
        };
        let (mut early, mut lag) = (Vec::new(), 0);
        for (kill, rungs) in server {
            for rung in rungs {
                match reached(*rung) {
                    Some(at) if at <= *kill => lag = lag.max(kill - at),
                    _ => early.push(*rung),
                }
            }
        }
        (early, lag)
    }

    /// #294's level-100 character, run from floor 149: the server pays every rung on the
    /// kill the client's gauge reaches it, for any EPL a level-100 client can have (retail
    /// measured 83-84; the range here is wider) — and `/end` pays the bonus the client
    /// shows. Every one of these floors is difficulty 100, so each kill sits on the
    /// kill-score table's flat tail (delta >= 7 → 30) on both sides, margin or not.
    #[test]
    fn a_level_100_run_from_floor_149_pays_every_rung_on_the_clients_kill() {
        let ipl = initial_player_level(&real_job_pools(), 100);
        assert_eq!(ipl, 84, "retail's level-100 initialPlayerLevel");
        let floors = level_100_run_from_149(ipl);
        assert_eq!(floors[0].0, 149);
        assert!(
            floors.iter().all(|f| f.2 == 100),
            "deep floors are difficulty 100: {floors:?}"
        );

        let server = replay(ipl, &floors);
        assert_eq!(
            server,
            vec![
                (2, vec![35, 50]),
                (3, vec![70]),
                (4, vec![95]),
                (5, vec![135]),
                (7, vec![190]),
                (9, vec![260]),
                (12, vec![360]),
            ]
        );
        for epl in 77..=93 {
            assert_eq!(client_gauge(epl, &floors), server, "client EPL {epl}");
        }

        // `/end`: the floor's bonus is the one the client shows for it,
        // `GetGoldAndXPBonusMultipliers(149, epl)` = curve row 149 - epl, capped = x6.
        let sd = real_static_abyss();
        let shown =
            sd.multiplier_for_offset(DIFFICULTY_OFFSETS[DIFFICULTY_OFFSETS.len() - 1] as i32);
        assert_eq!(sd.multiplier_for_offset(100 - ipl as i32), shown);
        assert_eq!(shown.0, 6.0);
    }

    /// The same character with a weaker client (EPL 77) starting at floor 87 = ipl + 3,
    /// difficulty 90: the raw table scores that first floor at delta 6 → 40, the client
    /// at delta 13 → 30, and the server paid 35 on kill 1 before the client's gauge got
    /// there. With the margin and the flat-tail cap it never runs ahead.
    #[test]
    fn a_level_100_run_from_floor_87_never_pays_ahead_of_a_weaker_client() {
        let ipl = initial_player_level(&real_job_pools(), 100);
        let floors = served_run(ipl, 87, 6, DEEP_FLOOR_KILLS);
        assert_eq!((floors[0].0, floors[0].2), (87, 90));
        let sd = real_static_abyss();
        assert_eq!(
            sd.kill_score(90 - ipl as i32),
            40,
            "the spike the server used to book"
        );
        let server = replay(ipl, &floors);
        let client = client_gauge(77, &floors);
        let (early, lag) = early_and_lag(&server, &client);
        assert!(
            early.is_empty(),
            "paid ahead of the client: {early:?} (server {server:?}, client {client:?})"
        );
        assert!(lag <= MAX_LAG_KILLS, "lag {lag}");
    }

    /// The kill-score table's spike: floor ipl + 3 is difficulty ipl + 6, which the raw
    /// table scores 40 and every delta above it 30. A level-50 character (estimate 54)
    /// starting at floor 57 against clients below the estimate, down to 7 below.
    #[test]
    fn the_spike_floor_never_pays_ahead_of_a_client_below_the_estimate() {
        let ipl = initial_player_level(&real_job_pools(), 50);
        assert_eq!(ipl, 54);
        let floors = served_run(ipl, ipl + 3, 8, MIXED_KILLS);
        assert_eq!(floors[0].2, ipl + 6);
        let server = replay(ipl, &floors);
        for epl in ipl - 7..ipl {
            let (early, _) = early_and_lag(&server, &client_gauge(epl, &floors));
            assert!(early.is_empty(), "client EPL {epl}: paid ahead {early:?}");
        }
    }

    /// A client one level ABOVE the estimate — the direction two of the ten captured
    /// pairs lean (8→11 against 10, 66→67 against 66) — on floors at and below ipl + 3,
    /// where the deltas are small and every level counts.
    #[test]
    fn a_client_one_above_the_estimate_is_never_paid_ahead() {
        let pools = real_job_pools();
        for level in [8, 10, 50, 66] {
            let ipl = initial_player_level(&pools, level);
            for start in [1, ipl.saturating_sub(5).max(1), ipl, ipl + 3] {
                let floors: Vec<_> = served_run(ipl, start, 8, MIXED_KILLS)
                    .into_iter()
                    .filter(|f| f.0 <= ipl + 3)
                    .collect();
                if floors.is_empty() {
                    continue;
                }
                let server = replay(ipl, &floors);
                let (early, _) = early_and_lag(&server, &client_gauge(ipl + 1, &floors));
                assert!(
                    early.is_empty(),
                    "level {level}, start {start}: paid ahead {early:?}"
                );
            }
        }
    }

    /// The reviewer's sweep: levels 10, 50 and 100, starts at ipl .. ipl + 3 (where the
    /// raw table broke 24-100% of runs for realistic mismatches), every client EPL from
    /// 7 below the estimate to 1 above. Never ahead, and a bounded lag.
    #[test]
    fn starts_at_the_estimate_never_pay_ahead_for_any_nearby_client_epl() {
        let pools = real_job_pools();
        for level in [10, 50, 100] {
            let ipl = initial_player_level(&pools, level);
            for start in ipl..=ipl + 3 {
                let floors = served_run(ipl, start, 10, MIXED_KILLS);
                let server = replay(ipl, &floors);
                for epl in ipl.saturating_sub(7).max(1)..=ipl + 1 {
                    let (early, lag) = early_and_lag(&server, &client_gauge(epl, &floors));
                    assert!(
                        early.is_empty(),
                        "level {level}, start {start}, client EPL {epl}: paid ahead {early:?}"
                    );
                    assert!(
                        lag <= MAX_LAG_KILLS,
                        "level {level}, start {start}, EPL {epl}: lag {lag}"
                    );
                }
            }
        }
    }

    /// What #468 shipped and #294 reported ("the bar fills and gets stuck ... no reward
    /// except gold"): `initialPlayerLevel` = the character level, 100. Every deep floor is
    /// then same-level on the server (10 a kill) while the client, at a retail EPL of 84,
    /// scores 30 — it reaches 35 and 50 on kill 2, where the server has 20. Not one rung
    /// is paid on the kill the client reaches it, and `/end` pays the x1.25 row where the
    /// client shows x6.
    #[test]
    fn the_character_level_as_initial_player_level_strands_a_level_100_gauge() {
        let floors = level_100_run_from_149(100);
        assert!(floors.iter().all(|f| f.2 == 100));
        let server = replay(100, &floors);
        let client = client_gauge(84, &floors);
        assert_eq!(
            server,
            vec![(4, vec![35]), (5, vec![50]), (7, vec![70]), (10, vec![95])]
        );
        assert_eq!(client.get(0), Some(&(2, vec![35, 50])));
        for (kill, rungs) in &client {
            assert!(
                !server.iter().any(|(k, r)| k == kill && r == rungs),
                "kill {kill}: the server must not have paid {rungs:?} with ipl 100"
            );
        }
        let sd = real_static_abyss();
        assert_eq!(
            sd.multiplier_for_offset(0).0,
            1.25,
            "what #468's /end paid per floor"
        );
    }

    /// The low end of the same estimate reproduces the captured low-level `/start`: a
    /// level-7 character (78f2b668) was served initialPlayerLevel 10 and retail's
    /// difficulty ladder, whose kills `replaying_the_retail_run_never_pays_ahead_of_retails_client`
    /// replays.
    #[test]
    fn a_level_7_character_is_served_the_captured_retail_run() {
        let ipl = initial_player_level(&real_job_pools(), 7);
        assert_eq!(ipl, 10);
        let served = build_run_slices(&real_static_abyss(), 7, 1, ipl, &ALL_QUESTS);
        let (_, _, head, _) = RETAIL_STARTS[0];
        let difficulties: Vec<u32> = served
            .iter()
            .take(head.len())
            .map(|s| s.difficulty_level)
            .collect();
        assert_eq!(difficulties, head.to_vec());
    }

    /// The estimate against all ten captured (character level → initialPlayerLevel)
    /// pairs, by direction. A captured EPL ABOVE the estimate puts the server's gauge
    /// ahead, so it may be at most [`CLIENT_EPL_MARGIN`] above; below only costs lag,
    /// at most 3. The character level is off by up to 16.
    #[test]
    fn the_initial_player_level_estimate_tracks_the_captured_pairs() {
        let pools = real_job_pools();
        let pairs = [
            (7, 10),
            (8, 11),
            (3, 4),
            (38, 40),
            (34, 38),
            (66, 67),
            (79, 75),
            (81, 76),
            (93, 81),
            (100, 84),
        ];
        for (level, retail) in pairs {
            let estimate = initial_player_level(&pools, level) as i32;
            let retail = retail as i32;
            assert!(
                retail - estimate <= CLIENT_EPL_MARGIN,
                "level {level}: estimate {estimate} under retail {retail}"
            );
            assert!(
                estimate - retail <= 3,
                "level {level}: estimate {estimate} over retail {retail}"
            );
        }
        assert_eq!(initial_player_level(&pools, 0), 1);
    }

    /// A static file without the table falls back to the compiled-in copy — never to the
    /// character level, which is #468's bug — and the copy is the shipped table.
    #[test]
    fn a_missing_epl_table_falls_back_to_the_compiled_in_one() {
        let pools = real_job_pools();
        for level in [1, 7, 42, 66, 100] {
            assert_eq!(
                initial_player_level(&serde_json::Value::Null, level),
                initial_player_level(&pools, level),
                "level {level}"
            );
        }
        assert_eq!(initial_player_level(&serde_json::Value::Null, 100), 84);
        let shipped: std::collections::BTreeMap<u32, u32> =
            pools["globals"]["initialEplByPlayerLevel"]
                .as_object()
                .unwrap()
                .iter()
                .filter_map(|(k, v)| Some((k.parse().ok()?, v.as_u64()? as u32)))
                .collect();
        assert_eq!(shipped, RETAIL_EPL_BY_LEVEL.iter().copied().collect());
    }

    // ── The deep-floor roster: retail's AbyssSlice table (#294) ──────────────

    /// Dungeon family (`dungeonPool[id].monsters[0]`) of every served floor, by band.
    fn family_mix(
        sd: &AbyssStaticData,
        runs: &[(u32, u32)],
        seeds: std::ops::Range<i64>,
        has_completed: &dyn Fn(Uuid) -> bool,
    ) -> std::collections::HashMap<&'static str, std::collections::HashMap<String, usize>> {
        let mut mix: std::collections::HashMap<
            &'static str,
            std::collections::HashMap<String, usize>,
        > = Default::default();
        for &(ipl, start) in runs {
            for seed in seeds.clone() {
                // Retail's table: #487's community rule is measured on its own.
                for s in build_run_slices_with(sd, seed, start, ipl, has_completed, &[]) {
                    let band = match s.floor_index {
                        0..=79 => "<80",
                        80..=148 => "80-148",
                        _ => "149+",
                    };
                    let family = sd.dungeon_pool[&s.dungeon_settings_id].monsters[0].clone();
                    *mix.entry(band).or_default().entry(family).or_default() += 1;
                }
            }
        }
        mix
    }

    /// The (initialPlayerLevel, start floor) of the 20 captured retail runs whose
    /// characters had the quest-gated content, and the families those runs were
    /// served, by floor band — measured from the 3,000 slices of their `/start`s.
    const RETAIL_GATED_RUNS: [(u32, u32); 20] = [
        (40, 15),
        (40, 27),
        (45, 43),
        (45, 43),
        (57, 145),
        (59, 49),
        (64, 15),
        (67, 67),
        (67, 89),
        (67, 89),
        (72, 35),
        (72, 35),
        (75, 90),
        (76, 145),
        (76, 145),
        (76, 149),
        (79, 125),
        (81, 81),
        (81, 149),
        (84, 149),
    ];
    const RETAIL_MIX_80_148: [(&str, usize); 7] = [
        ("Skeletons", 167),
        ("Atronach", 162),
        ("Dremora", 161),
        ("LichesOutcastNether", 136),
        ("Liches", 107),
        ("AtronachDremora", 86),
        ("Warlord", 81),
    ];
    const RETAIL_MIX_149_UP: [(&str, usize); 7] = [
        ("Dremora", 321),
        ("Skeletons", 304),
        ("Atronach", 302),
        ("LichesOutcastNether", 270),
        ("Liches", 207),
        ("AtronachDremora", 155),
        ("Warlord", 146),
    ];

    fn share(mix: &std::collections::HashMap<String, usize>, family: &str) -> f64 {
        let total: usize = mix.values().sum();
        *mix.get(family).unwrap_or(&0) as f64 / total as f64
    }

    /// #294: "From about floor 80 the enemy structure changes: mostly Dremora and
    /// warlocks, skeletons, one warmaster, a lich now and then". Retail's captured
    /// family shares per band, against the same twenty (ipl, start) runs served by us.
    /// Before this the 80-148 band was a third Liches Outcast Nether and a quarter
    /// dragons, and 149+ only Atronach/Dremora.
    #[test]
    fn deep_floor_family_mix_matches_retail_per_band() {
        let sd = real_static_abyss();
        let mix = family_mix(&sd, &RETAIL_GATED_RUNS, 0..40, &ALL_QUESTS);
        for (band, retail, tolerance) in [
            ("80-148", &RETAIL_MIX_80_148[..], 0.03),
            ("149+", &RETAIL_MIX_149_UP[..], 0.03),
        ] {
            let ours = &mix[band];
            let total: usize = retail.iter().map(|(_, n)| n).sum();
            let mut covered = 0.0;
            for (family, n) in retail {
                let want = *n as f64 / total as f64;
                let got = share(ours, family);
                covered += got;
                assert!(
                    (got - want).abs() <= tolerance,
                    "{band} {family}: ours {got:.3}, retail {want:.3} ({ours:?})"
                );
            }
            // Retail's 80-148 had 4 stray slices of 1,204 (2 dragons at difficulty
            // 83-87, a troll, a lich-skeleton): nothing else beyond the seven families.
            assert!(
                covered >= 0.98,
                "{band}: {:.3} outside retail's seven families: {ours:?}",
                1.0 - covered
            );
        }
        assert!(
            !mix["149+"].keys().any(|f| f.starts_with("Dragon")),
            "retail served no dragon past floor 148: {:?}",
            mix["149+"]
        );
        // Below 80 retail was a broad mix; the same top families lead.
        let low = &mix["<80"];
        for family in [
            "Atronach",
            "Skeletons",
            "Dremora",
            "Liches",
            "LichesOutcastNether",
            "Warlord",
        ] {
            assert!(
                share(low, family) >= 0.03,
                "<80 {family}: {:.3} ({low:?})",
                share(low, family)
            );
        }
    }

    /// #294's own character: level 100 (ipl 84), from floor 149, every quest done (all
    /// ten gating quests are on its `completedQuests`). Every run meets Dremora,
    /// skeletons and a warlord; liches are under a third of the floors, not all of them.
    #[test]
    fn a_level_100_run_from_floor_149_meets_the_retail_roster() {
        let sd = real_static_abyss();
        let ipl = initial_player_level(&real_job_pools(), 100);
        assert_eq!(ipl, 84);
        let random_pool: std::collections::HashSet<Uuid> = sd.random_pool.iter().copied().collect();
        for seed in 0..200i64 {
            // Retail's table; #487 thins liches and warmasters on top of it.
            let served = build_run_slices_with(&sd, seed, 149, ipl, &ALL_QUESTS, &[]);
            assert_eq!((served[0].floor_index, served.len()), (149, 150));
            let mut families: std::collections::HashMap<String, usize> = Default::default();
            for s in &served {
                assert_eq!(s.difficulty_level, 100);
                *families
                    .entry(sd.dungeon_pool[&s.dungeon_settings_id].monsters[0].clone())
                    .or_default() += 1;
            }
            let n = |f: &str| *families.get(f).unwrap_or(&0);
            let liches = n("Liches") + n("LichesOutcastNether");
            assert!(
                liches * 100 <= 30 * 150,
                "seed {seed}: {liches}/150 lich floors {families:?}"
            );
            assert!(
                n("Dremora") + n("AtronachDremora") >= 20,
                "seed {seed}: {families:?}"
            );
            assert!(
                n("Skeletons") >= 10 && n("Warlord") >= 5,
                "seed {seed}: {families:?}"
            );
            assert!(
                !families.keys().any(|f| f.starts_with("Dragon")),
                "seed {seed}: {families:?}"
            );
            // Past floor 150 it is no longer the 15-dungeon randomPool cycle.
            assert!(
                served
                    .iter()
                    .skip(2)
                    .any(|s| !random_pool.contains(&s.dungeon_settings_id))
            );
            // The bag: 33 dungeons over 150 floors, each 3-6 times (retail: 1-6).
            let mut per_dungeon: std::collections::HashMap<Uuid, usize> = Default::default();
            for s in &served {
                *per_dungeon.entry(s.dungeon_settings_id).or_default() += 1;
            }
            assert_eq!(per_dungeon.len(), 33, "seed {seed}");
            assert!(
                per_dungeon.values().all(|c| (3..=6).contains(c)),
                "seed {seed}: {per_dungeon:?}"
            );
        }
        // The reporter's runs are ONE floor each (start, a kill, /end), so floor 149
        // alone is what they meet. The designed band served it 31% lich dungeons and
        // 34% dragons; retail's table: 9 lich of 33 dungeons, no dragon.
        let mut first: std::collections::HashMap<String, usize> = Default::default();
        for seed in 0..1000i64 {
            let s = &build_run_slices_with(&sd, seed, 149, ipl, &ALL_QUESTS, &[])[0];
            *first
                .entry(sd.dungeon_pool[&s.dungeon_settings_id].monsters[0].clone())
                .or_default() += 1;
        }
        let lich = share(&first, "Liches") + share(&first, "LichesOutcastNether");
        assert!(
            (0.22..=0.33).contains(&lich),
            "floor 149 liches {lich:.3}: {first:?}"
        );
        let dremora_atronach =
            share(&first, "Dremora") + share(&first, "Atronach") + share(&first, "AtronachDremora");
        assert!(
            (0.40..=0.51).contains(&dremora_atronach),
            "floor 149 {dremora_atronach:.3}: {first:?}"
        );
        assert!(!first.keys().any(|f| f.starts_with("Dragon")), "{first:?}");
    }

    /// The low-level control: a level-7 character (ipl 10, the captured run's) with no
    /// gating quest done. Floors 1-24 are the fixed retail ladder, unchanged; every deep
    /// floor is one of the 15 ungated Atronach/Dremora dungeons — exactly what retail
    /// served the level 4-38 runs (15 distinct deep dungeons, 640 floors, all in this set).
    #[test]
    fn a_low_level_run_without_the_quests_keeps_the_ungated_roster() {
        let sd = real_static_abyss();
        let ipl = initial_player_level(&real_job_pools(), 7);
        assert_eq!(ipl, 10);
        let none = completed_quest_gate(&serde_json::Value::Null);
        let random_pool: std::collections::HashSet<Uuid> = sd.random_pool.iter().copied().collect();
        for seed in 0..50i64 {
            let served = build_run_slices(&sd, seed, 1, ipl, &none);
            for (s, fixed) in served.iter().zip(&sd.fixed_slices) {
                assert_eq!(
                    s.dungeon_settings_id, fixed.dungeon_settings_id,
                    "floor {}",
                    s.floor_index
                );
            }
            let deep: std::collections::HashSet<Uuid> =
                served[24..].iter().map(|s| s.dungeon_settings_id).collect();
            assert_eq!(
                deep, random_pool,
                "seed {seed}: the ungated deep roster is retail's 15"
            );
        }
    }

    /// The gate reads `completedQuests`: with the skeleton quests done and nothing else,
    /// skeletons join the ungated roster and liches do not.
    #[test]
    fn the_quest_gate_reads_completed_quests() {
        let sd = real_static_abyss();
        let skeleton_quests = serde_json::json!({
            "bd82425a-dfa4-47b2-a091-b4dea4c2ce15": 1,
            "d4a88399-0518-4b72-872c-de8cbb191dae": 1,
        });
        let gate = completed_quest_gate(&skeleton_quests);
        let mix = family_mix(&sd, &[(84, 149)], 0..20, &gate);
        let deep = &mix["149+"];
        assert!(share(deep, "Skeletons") > 0.2, "{deep:?}");
        assert!(
            !deep
                .keys()
                .any(|f| f.starts_with("Liches") || f == "Warlord"),
            "{deep:?}"
        );
    }

    /// Whether a served dungeon is a lich or a warmaster (`Enemy.Name.Warlord`) floor,
    /// read from the dungeon pool's monster family, not from the slice names the rule
    /// itself matches on.
    fn lich_or_warmaster(sd: &AbyssStaticData, id: Uuid) -> (bool, bool) {
        let family = &sd.dungeon_pool[&id].monsters[0];
        (family.starts_with("Liches"), family.starts_with("Warlord"))
    }

    /// Lich and warmaster shares of the floors `floors` of `seeds` runs.
    fn lich_warmaster_shares(
        sd: &AbyssStaticData,
        seeds: std::ops::Range<i64>,
        start: u32,
        ipl: u32,
        floors: std::ops::RangeInclusive<u32>,
        thinned: &[ThinnedFamily],
    ) -> (f64, f64, usize) {
        let (mut lich, mut warmaster, mut total) = (0usize, 0usize, 0usize);
        for seed in seeds {
            for s in build_run_slices_with(sd, seed, start, ipl, &ALL_QUESTS, thinned) {
                if floors.contains(&s.floor_index) {
                    let (l, w) = lich_or_warmaster(sd, s.dungeon_settings_id);
                    lich += l as usize;
                    warmaster += w as usize;
                    total += 1;
                }
            }
        }
        (
            lich as f64 / total as f64,
            warmaster as f64 / total as f64,
            total,
        )
    }

    /// #487 (HauDrauf): liches and warmasters 1% each from floor 120. The deep-floor
    /// population: a level-100 character (ipl 84) from floor 149, every quest done.
    /// Retail's table gave them ~27% and ~9% of those floors.
    #[test]
    fn report_487_a_level_100_run_from_floor_149_meets_liches_and_warmasters_1_percent_each() {
        let sd = real_static_abyss();
        let ipl = initial_player_level(&real_job_pools(), 100);
        let (lich, warmaster, n) = lich_warmaster_shares(&sd, 0..400, 149, ipl, 149..=298, &[]);
        assert!(
            lich > 0.2 && warmaster > 0.06,
            "retail control {lich:.3} {warmaster:.3} of {n}"
        );
        let (lich, warmaster, n) =
            lich_warmaster_shares(&sd, 0..400, 149, ipl, 149..=298, THINNED_FAMILIES);
        assert_eq!(n, 400 * 150);
        assert!(
            (0.008..=0.012).contains(&lich),
            "lich share {lich:.4} of {n} floors"
        );
        assert!(
            (0.008..=0.012).contains(&warmaster),
            "warmaster share {warmaster:.4} of {n} floors"
        );
        // Both still turn up now and then, on all three dungeon sets.
        let mut seen = std::collections::HashSet::new();
        for seed in 0..400 {
            for s in build_run_slices(&sd, seed, 149, ipl, &ALL_QUESTS) {
                if lich_or_warmaster(&sd, s.dungeon_settings_id) != (false, false) {
                    seen.insert(s.dungeon_settings_id);
                }
            }
        }
        assert!(seen.len() >= 6, "{seen:?}");
    }

    /// #487 at the shallow end: a level-7 character (ipl 10) from floor 1. Floors below
    /// 120 — floor 9 among them — are exactly retail's table; from floor 120 the rule.
    #[test]
    fn report_487_a_low_level_run_is_untouched_below_floor_120() {
        let sd = real_static_abyss();
        let ipl = initial_player_level(&real_job_pools(), 7);
        for seed in 0..200i64 {
            let ruled = build_run_slices(&sd, seed, 1, ipl, &ALL_QUESTS);
            let retail = build_run_slices_with(&sd, seed, 1, ipl, &ALL_QUESTS, &[]);
            assert_eq!(ruled[8].floor_index, 9);
            for (r, t) in ruled.iter().zip(&retail).take(119) {
                assert_eq!(
                    (r.floor_index, r.dungeon_settings_id),
                    (t.floor_index, t.dungeon_settings_id),
                    "seed {seed}"
                );
            }
        }
        let (lich, warmaster, n) = lich_warmaster_shares(&sd, 0..2000, 1, ipl, 120..=150, &[]);
        assert!(
            lich > 0.15 && warmaster > 0.05,
            "retail control {lich:.3} {warmaster:.3} of {n}"
        );
        let (lich, warmaster, n) =
            lich_warmaster_shares(&sd, 0..2000, 1, ipl, 120..=150, THINNED_FAMILIES);
        assert!((0.006..=0.014).contains(&lich), "lich {lich:.4} of {n}");
        assert!(
            (0.006..=0.014).contains(&warmaster),
            "warmaster {warmaster:.4} of {n}"
        );
    }

    /// Resuming does not reshuffle: the bag is walked from the first deep floor, so
    /// floor 149 of a run started there is floor 149 of the same run reached from below.
    #[test]
    fn a_resumed_deep_floor_has_the_fresh_runs_dungeon_with_the_real_table() {
        let sd = real_static_abyss();
        for (seed, ipl, start) in [(1i64, 84u32, 149u32), (2, 10, 40), (3, 75, 90)] {
            let resumed = build_slices_from(&sd, seed, 300, start, ipl, &ALL_QUESTS);
            let fresh = build_slices_from(&sd, seed, 300, 1, ipl, &ALL_QUESTS);
            for (r, f) in resumed.iter().zip(&fresh[(start - 1) as usize..]) {
                assert_eq!(
                    (r.floor_index, r.dungeon_settings_id),
                    (f.floor_index, f.dungeon_settings_id)
                );
            }
        }
    }

    /// Every dungeon the table can serve is one the server can generate a floor for,
    /// and every captured retail slice's (dungeon, difficulty) is eligible — spot-checked
    /// on the dungeons and difficulty extremes the captures pinned.
    #[test]
    fn every_table_dungeon_generates_and_the_captured_extremes_are_eligible() {
        let sd = real_static_abyss();
        let gd = game_data();
        assert_eq!(sd.abyss_slices.len(), 161);
        for slice in sd.abyss_slices.iter().filter(|s| s.random_weight > 0.0) {
            assert!(
                sd.dungeon_pool.contains_key(&slice.dungeon_settings_id),
                "{}",
                slice.name
            );
            assert!(
                blades_lib::util::dungeon::generate_for_dungeon(
                    &gd,
                    &slice.dungeon_settings_id,
                    100,
                    0
                )
                .is_some(),
                "{} has no generated data",
                slice.name
            );
        }
        // (handle, difficulty) pairs retail served, from its lowest and highest uses.
        for (handle, difficulty) in [
            ("Stone_Atronach_2Rooms_AbyssDungeonSetting", 28),
            ("Cave_Troll_3Rooms_AbyssDungeonSetting", 95),
            ("Cave_Skeletons_2Rooms_AbyssDungeonSetting", 19),
            (
                "Ayleid_DragonAncientFire_Boss_2Rooms_AbyssDungeonSetting",
                87,
            ),
            ("Test_Stone_Dremora_AbyssDungeonSetting", 100),
        ] {
            let id = sd
                .dungeon_pool
                .iter()
                .find(|(_, d)| d.handle == handle)
                .map(|(id, _)| *id)
                .unwrap();
            assert!(
                sd.abyss_slices.iter().any(|s| s.dungeon_settings_id == id
                    && s.random_weight > 0.0
                    && (s.min_level..=s.max_level).contains(&difficulty)),
                "{handle} at {difficulty}"
            );
        }
    }

    // ── Per-run seed, rewards by level, the /end package (#294) ─────────────

    /// #294's reporter, a level-100 character.
    const HAUDRAUF: &str = "489620db-7f90-4a03-bb7c-f7e92a9c73cb";

    fn template_of(grant: &RewardGrant) -> Option<Uuid> {
        grant.stackable_items.keys().next().copied()
    }

    /// Drive a run floor by floor, one `/update` per kill as retail sent them, and
    /// return every rung's reward as it was paid, then what `/end` pays.
    fn drive(
        level: u32,
        ipl: u32,
        seed: i64,
        floors: &[(u32, &str, u32, &[&str])],
    ) -> (Vec<(u32, RewardGrant)>, RewardGrant) {
        let mut run = run_from(&floors.iter().map(|f| (f.0, f.2)).collect::<Vec<_>>(), ipl);
        run.current_floor_index = 0;
        run.seed = seed;
        for (slice, floor) in run.slices.iter_mut().zip(floors) {
            slice.dungeon_settings_id = Uuid::parse_str(floor.1).unwrap();
            slice.completed = false;
            slice.enemy_killed = false;
        }
        let (_, mut player) = gauge_fixture();
        player.character.level = level as u16;
        let mut tracker = InventoryChangeTracker::default();
        let mut paid = Vec::new();
        let mut time = 0;
        for (_, _, _, groups) in floors {
            for group in *groups {
                time += 1;
                let before = run.granted_future_rewards.clone();
                let action = parse_actions(serde_json::json!([{
                    "type": "enemy_killed", "spawnGroupId": group, "spawnerIndex": 0,
                    "enemyIndex": 0, "xpReward": 0.0, "time": time
                }]));
                update(&mut run, &mut player, &action, &mut tracker);
                let mut fresh: Vec<u32> = run
                    .granted_future_rewards
                    .difference(&before)
                    .copied()
                    .collect();
                fresh.sort();
                for rung in fresh {
                    paid.push((
                        rung,
                        abyss_rewards::future_reward_for_rung(rung, u64::from(level), run.seed)
                            .unwrap(),
                    ));
                }
            }
            let completed =
                parse_actions(serde_json::json!([{"type": "abyss_slice_completed", "time": 0}]));
            update(&mut run, &mut player, &completed, &mut tracker);
        }
        let end = end_reward(&real_static_abyss(), &run, u64::from(level));
        (paid, end)
    }

    /// Retail gave each run its own seed; ours came from the character id alone, so
    /// every run of a character drew the same reward at every rung (#294: "I always
    /// get the same two rewards"). Seeds are now per run, in `int` range like
    /// retail's, and the same character's runs draw different rewards.
    #[test]
    fn two_runs_of_the_same_character_get_different_rewards() {
        let id = Uuid::parse_str(HAUDRAUF).unwrap();
        let seeds: Vec<i64> = (0..64u64)
            .map(|nonce| generate_run_seed(id, nonce))
            .collect();
        let distinct: std::collections::HashSet<_> = seeds.iter().collect();
        assert_eq!(distinct.len(), seeds.len(), "every run gets its own seed");
        for seed in &seeds {
            assert!(
                i32::try_from(*seed).is_ok(),
                "{seed} does not fit the client's int"
            );
        }
        assert_ne!(generate_run_seed(id, 1), generate_run_seed(id, 2));

        let draws: std::collections::HashSet<_> = seeds
            .iter()
            .map(|seed| {
                let rung = |r| abyss_rewards::future_reward_for_rung(r, 100, *seed).unwrap();
                (template_of(&rung(35)), template_of(&rung(70)))
            })
            .collect();
        assert!(
            draws.len() > 8,
            "64 runs drew only {} different (35, 70) pairs",
            draws.len()
        );

        // Negative control: the old per-character seed is one seed for every run.
        assert_eq!(generate_seed(id), generate_seed(id));
    }

    /// The seed is stored on the run, so a run that is re-read (`/current`) or
    /// reloaded from the database mid-way keeps every reward it advertised.
    #[test]
    fn a_resumed_run_keeps_its_rewards() {
        let id = Uuid::parse_str(HAUDRAUF).unwrap();
        let (mut run, _) = gauge_fixture();
        run.seed = generate_run_seed(id, 0xC0FFEE);
        run.score = 40.0;
        let ladder = |run: &AbyssRun| -> Vec<RewardGrant> {
            abyss_rewards::ABYSS_LADDER
                .iter()
                .map(|r| abyss_rewards::future_reward_for_rung(*r, 100, run.seed).unwrap())
                .collect()
        };
        let before = (
            ladder(&run),
            advertised(&run, 100),
            end_reward(&real_static_abyss(), &run, 100),
        );
        let wire = serde_json::to_value(run_to_wire(&run, 100)).unwrap();
        assert_eq!(
            wire["seed"],
            serde_json::json!(run.seed),
            "the client sees the run's seed"
        );

        let reloaded: AbyssRun =
            serde_json::from_value(serde_json::to_value(&run).unwrap()).unwrap();
        assert_eq!(reloaded.seed, run.seed);
        let after = (
            ladder(&reloaded),
            advertised(&reloaded, 100),
            end_reward(&real_static_abyss(), &reloaded, 100),
        );
        assert_eq!(before.0, after.0, "every rung");
        assert_eq!(before.1, after.1, "the advertised rung");
        assert_eq!(before.2, after.2, "the /end package");
    }

    /// #294's run: level 100 from floor 149. Rung 35 is a material, 50 the wooden
    /// chest at the character's level, 70 one of the high-level kinds retail paid
    /// level 66-100 characters (Nightshade, Giant's Toe, Chaurus Chitin, Malachite
    /// Ingot) — on #471's kill schedule, which this must not move.
    #[test]
    fn a_level_100_run_from_floor_149_pays_retails_high_level_table() {
        let ipl = initial_player_level(&real_job_pools(), 100);
        let floors = level_100_run_from_149(ipl);
        let rung_70 = [
            "4d7420db-8042-4946-a43f-e0b3bd9bec81", // Nightshade
            "a4d5e792-5a27-4bb3-851f-e0917c0962db", // Giant's Toe
            "8ef9f10c-3c46-492c-9a00-29fd1626d85e", // Chaurus Chitin
            "85ed5500-3581-4699-8095-4b5ff6514355", // Malachite Ingot
        ]
        .map(|u| Uuid::parse_str(u).unwrap());
        let low_level_70 = [
            "fbf96b07-e9aa-4157-8761-10179fa05138", // Garlic
            "92b77b2f-bd33-469f-8aad-8a228b9537eb", // Brass Ingot
        ]
        .map(|u| Uuid::parse_str(u).unwrap());
        let id = Uuid::parse_str(HAUDRAUF).unwrap();
        let mut seventies = std::collections::HashSet::new();
        for nonce in 0..40u64 {
            let (paid, end) = drive(100, ipl, generate_run_seed(id, nonce), &floors);
            let rungs: Vec<u32> = paid.iter().map(|(r, _)| *r).collect();
            assert_eq!(
                rungs,
                vec![35, 50, 70, 95, 135, 190, 260, 360],
                "#471's schedule"
            );
            let at = |r: u32| &paid.iter().find(|(x, _)| *x == r).unwrap().1;
            assert_eq!(at(35).stackable_items.len(), 1, "rung 35 is one material");
            assert_eq!(at(50).chests.len(), 1);
            assert_eq!(
                (at(50).chests[0].tier, at(50).chests[0].level),
                (1, 100),
                "wooden chest, level 100"
            );
            let seventy = template_of(at(70)).unwrap();
            assert!(
                rung_70.contains(&seventy),
                "nonce {nonce}: rung 70 drew {seventy}"
            );
            assert!(!low_level_70.contains(&seventy));
            seventies.insert(seventy);
            assert!(!end.currencies.is_empty(), "/end pays the floors' gold");
            assert_eq!(end.stackable_items.len(), 1, "and one package stack");
        }
        assert!(seventies.len() >= 3, "runs vary at rung 70: {seventies:?}");
    }

    /// The low-level control for the same change: a level-7 character from floor 1
    /// still draws retail's level 3-7 results at rung 70 (Garlic, Brass Ingot).
    #[test]
    fn a_level_7_run_from_floor_1_still_pays_the_low_level_table() {
        let ipl = initial_player_level(&real_job_pools(), 7);
        let floors = served_run(ipl, 1, 30, MIXED_KILLS);
        let allowed = [
            "fbf96b07-e9aa-4157-8761-10179fa05138", // Garlic
            "92b77b2f-bd33-469f-8aad-8a228b9537eb", // Brass Ingot
        ]
        .map(|u| Uuid::parse_str(u).unwrap());
        let id = Uuid::parse_str("78f2b668-97ff-45d0-99fa-7343fd059480").unwrap();
        for nonce in 0..20u64 {
            let (paid, end) = drive(7, ipl, generate_run_seed(id, nonce), &floors);
            let seventy = paid
                .iter()
                .find(|(r, _)| *r == 70)
                .expect("the run reaches rung 70");
            assert!(allowed.contains(&template_of(&seventy.1).unwrap()));
            let fifty = paid.iter().find(|(r, _)| *r == 50).unwrap();
            assert_eq!(fifty.1.chests[0].level, 7);
            assert_eq!(end.stackable_items.len(), 1, "/end pays its package");
        }
    }

    /// Report #371: Sephoris, level 43 (ipl 48), was never paid a soul gem at `/end` —
    /// the level 20-59 band's retail packages are all materials. Driven the same way
    /// as the level-100 and level-7 runs above, from his deepest floor (149) and from
    /// his own level (floor 48): `/end` still pays the floors' gold and one package
    /// stack, and about half of those stacks are soul gems ("from level 39 to 45, 3
    /// Grand at the end"; 3-7 of them since #407). Since board item 48 (HauDrauf,
    /// 2026-12-29) they are Elevated, as in a chest at level 43, at every floor
    /// (#490's deep-floor mix starts at level 45): never Grand or above.
    #[test]
    fn a_level_43_run_is_paid_soul_gems_at_end_sometimes() {
        const SEPHORIS: &str = "f7817aa6-5892-4794-871e-9b51a475a606";
        const GRAND: &str = "a3351353-f613-4368-bac7-05783f857b07"; // Elevated
        const GLORIOUS: &str = "bafe6ed5-6473-4a4c-aef5-421d3af5c8cb";
        let ipl = initial_player_level(&real_job_pools(), 43);
        assert_eq!(ipl, 48);
        let grand = Uuid::parse_str(GRAND).unwrap();
        let id = Uuid::parse_str(SEPHORIS).unwrap();
        for (start, kills) in [(149u32, DEEP_FLOOR_KILLS), (48, MIXED_KILLS)] {
            let floors = served_run(ipl, start, 4, kills);
            let mut gem_ends = 0;
            for nonce in 0..64u64 {
                let (_, end) = drive(43, ipl, generate_run_seed(id, nonce), &floors);
                assert!(
                    !end.currencies.is_empty(),
                    "start {start}: /end pays the floors' gold"
                );
                assert_eq!(
                    end.stackable_items.len(),
                    1,
                    "start {start} nonce {nonce}: one package stack"
                );
                let (template, count) = end.stackable_items.iter().next().unwrap();
                let tid = template.to_string();
                let deep = start >= abyss_rewards::DEEP_FLOOR_END_GEMS_FROM_FLOOR;
                // From floor 120 the kind is #490's Grand/Glorious/Transcendent.
                let gem = *template == grand
                    || (deep && (tid == GLORIOUS || tid == abyss_rewards::TRANSCENDENT_SOUL_GEM));
                if gem {
                    gem_ends += 1;
                    // HauDrauf, #407: 3 to 7 (it was 1-3).
                    assert!(
                        abyss_rewards::END_SOUL_GEM_COUNT.contains(count),
                        "start {start}: {count} gems"
                    );
                }
                // Level 43: Elevated at every floor, never Grand or above.
                let _ = deep;
                assert_ne!(tid, abyss_rewards::TRANSCENDENT_SOUL_GEM);
                assert_ne!(tid, GLORIOUS);
                assert_ne!(tid, "68d7941e-8c8d-47bf-9f66-becb058f1817", "Grand at 43");
            }
            assert!(
                (20..=44).contains(&gem_ends),
                "start {start}: {gem_ends}/64 /ends paid soul gems"
            );
        }
    }

    // ── Report #383: every Abyss reward reachable by level 49 ────────────────

    const NIGHTSHADE: &str = "4d7420db-8042-4946-a43f-e0b3bd9bec81";
    const CHAURUS_CHITIN: &str = "8ef9f10c-3c46-492c-9a00-29fd1626d85e";
    const MALACHITE_INGOT: &str = "85ed5500-3581-4699-8095-4b5ff6514355";
    const QUICKSILVER_INGOT: &str = "e80bee76-f92c-4005-9eff-20d1e8c64d24";

    type Payout = (Vec<(u32, RewardGrant)>, RewardGrant);

    /// Every rung and the `/end` a run pays, over 64 runs (seeds) of a character of
    /// `level` started at `start` and cleared floor by floor with `kills`.
    fn payouts(
        level: u32,
        start: u32,
        count: usize,
        kills: &'static [&'static str],
    ) -> Vec<Payout> {
        let ipl = initial_player_level(&real_job_pools(), level);
        let floors = served_run(ipl, start, count, kills);
        let id = Uuid::from_u128(0x383);
        (0..64u64)
            .map(|nonce| drive(level, ipl, generate_run_seed(id, nonce), &floors))
            .collect()
    }

    /// FNV-1a over [`payouts`], rung by rung then `/end`. `to_value` sorts every map,
    /// so the text — and the digest — is canonical: two versions of the reward code
    /// that pay the same thing for the same seeds hash the same.
    fn payout_digest(runs: &[Payout]) -> u64 {
        let text = serde_json::to_value(runs).unwrap().to_string();
        text.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
        })
    }

    /// The runs with the count of every stack #438 resizes zeroed (HauDrauf, levels
    /// 45-100: effect ingredients 30, tempering 1, dragon 1-7), rungs and `/end`, for
    /// a character of `level`. Which items are paid still counts. A no-op below 45.
    fn blind_438(runs: &[Payout], level: u32) -> Vec<Payout> {
        let mut runs = runs.to_vec();
        for (rungs, end) in &mut runs {
            for g in rungs.iter_mut().map(|(_, g)| g).chain(std::iter::once(end)) {
                for (id, q) in g.stackable_items.iter_mut() {
                    // HauDrauf's 45, literally, so the digest printed with #438
                    // switched off blinds the same stacks.
                    if level >= 45 && blades_lib::features::high_level_materials::names(id) {
                        *q = 0;
                    }
                }
            }
        }
        runs
    }

    /// The runs with every rung past 650 taken out — what a run paid before #424
    /// continued the ladder, so a digest pinned before it still holds.
    fn without_rungs_past_650(runs: &[Payout]) -> Vec<Payout> {
        let last = *abyss_rewards::ABYSS_LADDER.last().unwrap();
        runs.iter()
            .map(|(rungs, end)| {
                (
                    rungs.iter().filter(|(r, _)| *r <= last).cloned().collect(),
                    end.clone(),
                )
            })
            .collect()
    }

    /// #964 (smithing materials instead of weapons and armour) moves rung 260 and
    /// nothing else a run pays: the same score schedule, every other rung and `/end`
    /// exactly as before, for the level-7 run from floor 1 AND the level-100 run from
    /// floor 149 (an Abyss change once fixed one and broke the other). Rung 260 pays
    /// one smithing stack and no gear; from level 45 it is a level-100 (dragon) material.
    #[test]
    fn smithing_964_moves_only_rung_260_at_low_and_deep_floors() {
        use blades_lib::features::abyss_smithing::{
            TOP_MATERIAL_LEVEL, candidate_materials, is_smithing_material, without,
        };
        for (level, start, count, kills) in [
            (7u32, 1u32, 30usize, MIXED_KILLS),
            (50, 40, 30, MIXED_KILLS),
            (100, 149, 4, DEEP_FLOOR_KILLS),
        ] {
            let before = without(|| payouts(level, start, count, kills));
            let after = payouts(level, start, count, kills);
            let at_cap: Vec<Uuid> = candidate_materials(TOP_MATERIAL_LEVEL)
                .into_iter()
                .map(|(m, _)| m)
                .collect();
            let mut rung_260 = 0;
            for (was, now) in before.iter().zip(&after) {
                assert_eq!(now.1, was.1, "L{level}: /end moved");
                let rungs = |p: &Payout| p.0.iter().map(|(r, _)| *r).collect::<Vec<_>>();
                assert_eq!(rungs(now), rungs(was), "L{level}: the rung schedule moved");
                for ((rung, g0), (_, g1)) in was.0.iter().zip(&now.0) {
                    if *rung != 260 {
                        assert_eq!(g1, g0, "L{level}: rung {rung} moved");
                        continue;
                    }
                    rung_260 += 1;
                    assert!(!g0.items.is_empty(), "L{level}: rung 260 had no gear before");
                    assert!(g1.items.is_empty(), "L{level}: rung 260 still pays gear");
                    let added: Vec<&Uuid> = g1
                        .stackable_items
                        .keys()
                        .filter(|id| !g0.stackable_items.contains_key(id))
                        .collect();
                    assert_eq!(added.len(), 1, "L{level}: {:?}", g1.stackable_items);
                    assert!(is_smithing_material(added[0]));
                    if level >= 45 {
                        assert!(at_cap.contains(added[0]), "L{level}: not a level-100 material");
                    }
                }
            }
            assert!(rung_260 > 0, "L{level} from {start}: no run reached rung 260");
        }
    }

    fn rung_draw(run: &Payout, rung: u32) -> Option<&RewardGrant> {
        run.0.iter().find(|(r, _)| *r == rung).map(|(_, g)| g)
    }

    /// The level-100 run from floor 149 pays EXACTLY what it paid before #383's band
    /// move, rung by rung and at `/end`, for the same 64 seeds. The digest was taken on
    /// fork/main before that change. (An Abyss change once fixed level 9 and broke 100.)
    ///
    /// Re-pinned ONCE, on purpose, by #383's retail end screens: they add three
    /// top-band observations at rung 35, one at rung 70 and three at `/end`, so the
    /// level-100 pools hold 16, 9 and 13 results and the same seed lands elsewhere.
    /// What it may land on is pinned by `level_92_and_95_runs_from_floor_149_*` below;
    /// levels 7 and 45 keep their digests.
    /// Pinned before #964, which pays smithing materials for gear: run with it off
    /// ([`blades_lib::features::abyss_smithing::without`]).
    #[test]
    fn a_level_100_run_from_floor_149_is_unchanged_by_383() {
        blades_lib::features::abyss_smithing::without(a_level_100_run_from_floor_149_is_unchanged_by_383_before_964)
    }

    fn a_level_100_run_from_floor_149_is_unchanged_by_383_before_964() {
        let runs = payouts(100, 149, 4, DEEP_FLOOR_KILLS);
        for run in &runs {
            let rungs: Vec<u32> = run.0.iter().map(|(r, _)| *r).collect();
            assert_eq!(
                rungs,
                vec![35, 50, 70, 95, 135, 190, 260, 360],
                "#471's schedule"
            );
        }
        // #438 resizes the effect-ingredient, tempering and dragon stacks from 45
        // (sizes pinned in report_438); everything else pays as before it.
        // #490: from floor 120 the `/end` gem kind moves; blind to it too.
        assert_eq!(
            payout_digest(&blind_490(&blind_438(&runs, 100))),
            LEVEL_100_FROM_149_DIGEST_438_490_BLIND
        );
        assert_ne!(
            payout_digest(&runs),
            LEVEL_100_FROM_149_DIGEST,
            "the run pays what it paid before #438"
        );
    }
    /// [`LEVEL_100_FROM_149_DIGEST`] blind to #438 ([`blind_438`]), printed by
    /// [`print_438_blind_digests`] with #438 switched off (`FROM_LEVEL` 101) and the
    /// same with it on. The full digest moves with #438.
    /// It was 0x80a7_e7ea_daac_d29d before #490 blinded the `/end` gem kind; re-pinned
    /// with #490 switched off and the same with it on.
    const LEVEL_100_FROM_149_DIGEST_438_490_BLIND: u64 = 0x1b5b_7b7a_6575_84d9;
    /// Re-pinned by #388 (owner-approved deviation from retail, 2026-10-16): its
    /// `/end` materials are 20; everything else is pinned unchanged by
    /// [`abyss_runs_move_only_what_388_moves`].
    /// Re-pinned by #407 (HauDrauf, 2026-10-17): its `/end` soul gems are 3 to 7;
    /// everything else is pinned unchanged by [`abyss_runs_move_only_what_407_moves`].
    const LEVEL_100_FROM_149_DIGEST: u64 = 0xcf8b_4b70_b467_bfb6;

    /// Level 7 from floor 1: unchanged, rung by rung, for the same seeds.
    /// Pinned before #964, which pays smithing materials for gear: run with it off
    /// ([`blades_lib::features::abyss_smithing::without`]).
    #[test]
    fn a_level_7_run_from_floor_1_is_unchanged_by_383() {
        blades_lib::features::abyss_smithing::without(a_level_7_run_from_floor_1_is_unchanged_by_383_before_964)
    }

    fn a_level_7_run_from_floor_1_is_unchanged_by_383_before_964() {
        let runs = payouts(7, 1, 30, MIXED_KILLS);
        assert!(
            runs.iter().all(|r| rung_draw(r, 70).is_some()),
            "every run reaches rung 70"
        );
        // #424: these 30-floor runs pass 650, and now keep being paid past it...
        for (rungs, _) in &runs {
            let past: Vec<u32> = rungs.iter().map(|(r, _)| *r).filter(|r| *r > 650).collect();
            assert_eq!(past, vec![810, 970, 1130, 1290]);
        }
        // ...while everything up to 650 and `/end` pay exactly what they did before.
        assert_eq!(
            payout_digest(&without_rungs_past_650(&runs)),
            LEVEL_7_FROM_1_DIGEST
        );
        assert_eq!(payout_digest(&runs), LEVEL_7_FROM_1_DIGEST_WITH_424);
    }
    /// [`LEVEL_7_FROM_1_DIGEST`] with #424's rungs past 650 in it — re-pinned when they
    /// became golden chest, 490's pool, 650's pool in turn (it was 0x2cd9_4254_0bc5_7483
    /// while every one paid 650's pool).
    const LEVEL_7_FROM_1_DIGEST_WITH_424: u64 = 0x41ba_801d_3f2e_46bf;
    /// Re-pinned by #388 (owner-approved deviation from retail, 2026-10-16): its
    /// `/end` materials are 20; everything else is pinned unchanged by
    /// [`abyss_runs_move_only_what_388_moves`].
    /// Re-pinned by #407 (HauDrauf, 2026-10-17): its `/end` soul gems are 3 to 7;
    /// everything else is pinned unchanged by [`abyss_runs_move_only_what_407_moves`].
    const LEVEL_7_FROM_1_DIGEST: u64 = 0x9e72_4b46_4b92_47e7;

    /// Sephoris, level 45, from floor 149. Until #432 he was below #383's 49, so rung
    /// 70 was the level 34-40 captures' Nightshade, Chaurus Chitin, Quicksilver or
    /// Malachite and his run was pinned to a digest (0x3275_357d_1f5a_769c). HauDrauf
    /// (#432, 2026-10-26): "No more differences between levels 45 and 100", so a
    /// level-45 run now draws the top band — Giant's Toe at rung 70, never
    /// Quicksilver — and pays what a level-100 run pays
    /// ([`a_level_45_to_99_run_from_floor_149_pays_what_level_100_pays`]).
    #[test]
    fn a_level_45_run_from_floor_149_draws_the_top_band_since_432() {
        const GIANTS_TOE: &str = "a4d5e792-5a27-4bb3-851f-e0917c0962db";
        let giants_toe = Uuid::parse_str(GIANTS_TOE).unwrap();
        let quicksilver = Uuid::parse_str(QUICKSILVER_INGOT).unwrap();
        let mut toes = 0;
        for run in &payouts(45, 149, 4, DEEP_FLOOR_KILLS) {
            let seventy = template_of(rung_draw(run, 70).expect("reaches rung 70")).unwrap();
            assert_ne!(seventy, quicksilver, "level 45 rung 70 drew Quicksilver");
            toes += usize::from(seventy == giants_toe);
        }
        assert!(toes >= 8, "Giant's Toe on only {toes}/64 level-45 rung 70s");
    }

    /// [`payout_digest`] blind to what #388 (owner-approved deviation from retail,
    /// 2026-10-16) moves in a run: every soul gem taken out (the three best at
    /// 45-48), and the `/end` stack's count zeroed (its materials are always 20).
    fn payout_digest_388_blind(runs: &[Payout]) -> u64 {
        let soul_gems = blades_lib::features::beginner_economy::SOUL_GEMS;
        let mut runs = runs.to_vec();
        for (rungs, end) in &mut runs {
            for (_, g) in rungs.iter_mut() {
                g.stackable_items.retain(|id, _| !soul_gems.contains(id));
            }
            end.stackable_items.retain(|id, _| !soul_gems.contains(id));
            end.stackable_items.values_mut().for_each(|q| *q = 0);
        }
        payout_digest(&runs)
    }

    /// #388, the mandatory runs: level 7 from floor 1 and level 100 from floor 149
    /// pay everything exactly as before #388 but for its two Abyss changes (the
    /// blind digests were taken on the commit before them); every `/end` material is
    /// 20. The level-45 run (0xd5bd_df6a_7c49_1cb9, every soul gem one of the three
    /// best) left this test with #432: it now pays level 100's.
    /// Pinned before #964, which pays smithing materials for gear: run with it off
    /// ([`blades_lib::features::abyss_smithing::without`]).
    #[test]
    fn abyss_runs_move_only_what_388_moves() {
        blades_lib::features::abyss_smithing::without(abyss_runs_move_only_what_388_moves_before_964)
    }

    fn abyss_runs_move_only_what_388_moves_before_964() {
        use blades_lib::features::beginner_economy::{
            ABYSS_END_MATERIAL_STACK, is_crafting_material,
        };
        for (level, start, count, kills, blind) in [
            (7u32, 1u32, 30usize, MIXED_KILLS, 0x70de_e0c6_4225_b2ac_u64),
            // Blind to #438 too ([`blind_438`]; 0xb599_e98b_9612_3a1a before it),
            // printed with #438 switched off and the same with it on.
            (100, 149, 4, DEEP_FLOOR_KILLS, 0x71a3_ec71_327a_11cd),
        ] {
            let runs = blind_438(
                &without_rungs_past_650(&payouts(level, start, count, kills)),
                level,
            );
            assert_eq!(
                payout_digest_388_blind(&runs),
                blind,
                "level {level} from floor {start}"
            );
            let mut end_materials = 0;
            for (_, end) in &runs {
                for (id, q) in &end.stackable_items {
                    // #438's stacks are HauDrauf's sizes from 45 (report_438).
                    if is_crafting_material(id) {
                        if !is_438(id, level) {
                            assert_eq!(
                                *q, ABYSS_END_MATERIAL_STACK,
                                "level {level}: /end paid {q} of {id}"
                            );
                        }
                        end_materials += 1;
                    }
                }
            }
            assert!(
                end_materials > 0,
                "level {level}: no /end material in {} runs",
                runs.len()
            );
        }
    }

    /// `runs` blind to what #490 moves (HauDrauf, 2026-11-11): the KIND of every soul
    /// gem `/end` pays is replaced by one placeholder; its count, and whether one is
    /// paid at all, still count. Identical with #490 on and off
    /// (`DEEP_FLOOR_END_GEMS_FROM_FLOOR` `u32::MAX`).
    fn blind_490(runs: &[Payout]) -> Vec<Payout> {
        let soul_gems = blades_lib::features::beginner_economy::SOUL_GEMS;
        let mut runs = runs.to_vec();
        for (_, end) in &mut runs {
            let gems: u64 = end
                .stackable_items
                .iter()
                .filter(|(id, _)| soul_gems.contains(id))
                .map(|(_, q)| *q)
                .sum();
            end.stackable_items.retain(|id, _| !soul_gems.contains(id));
            if gems > 0 {
                end.stackable_items.insert(Uuid::nil(), gems);
            }
        }
        runs
    }

    /// [`payout_digest`] blind to what #407 moves in a run: the count of every soul
    /// gem `/end` pays is zeroed. Rungs, `/end` materials, and which gem kind `/end`
    /// pays (and whether it pays one) all still count.
    fn payout_digest_407_blind(runs: &[Payout]) -> u64 {
        let soul_gems = blades_lib::features::beginner_economy::SOUL_GEMS;
        let mut runs = runs.to_vec();
        for (_, end) in &mut runs {
            for (id, q) in end.stackable_items.iter_mut() {
                if soul_gems.contains(id) {
                    *q = 0;
                }
            }
        }
        payout_digest(&runs)
    }

    /// #407 (HauDrauf, 2026-10-17), the mandatory runs: level 7 from floor 1 and
    /// level 100 from floor 149 pay everything exactly as before but for the `/end`
    /// soul-gem count (the blind digests were taken on the commit before it), and
    /// every `/end` soul-gem stack is 3 to 7. The level-45 run (0x74c9_d235_fd2a_9a71)
    /// left this test with #432: it now pays level 100's.
    /// Pinned before #964, which pays smithing materials for gear: run with it off
    /// ([`blades_lib::features::abyss_smithing::without`]).
    #[test]
    fn abyss_runs_move_only_what_407_moves() {
        blades_lib::features::abyss_smithing::without(abyss_runs_move_only_what_407_moves_before_964)
    }

    fn abyss_runs_move_only_what_407_moves_before_964() {
        let soul_gems = blades_lib::features::beginner_economy::SOUL_GEMS;
        for (level, start, count, kills, blind) in [
            (7u32, 1u32, 30usize, MIXED_KILLS, 0x2f20_6b6d_cfe3_5242_u64),
            // Blind to #438 too ([`blind_438`]; 0xbf70_0091_a7e2_266a before it),
            // printed with #438 switched off and the same with it on.
            // Blind to #490 too (0xe81a_df8a_9663_3b25 before it), printed with
            // #490 switched off and the same with it on.
            (100, 149, 4, DEEP_FLOOR_KILLS, 0x1b5b_7b7a_6575_84d9),
        ] {
            let mut runs = blind_438(
                &without_rungs_past_650(&payouts(level, start, count, kills)),
                level,
            );
            if start >= abyss_rewards::DEEP_FLOOR_END_GEMS_FROM_FLOOR {
                runs = blind_490(&runs);
            }
            assert_eq!(
                payout_digest_407_blind(&runs),
                blind,
                "level {level} from floor {start}"
            );
            for (_, end) in &runs {
                for (id, q) in &end.stackable_items {
                    if soul_gems.contains(id) || id.is_nil() {
                        assert!(
                            abyss_rewards::END_SOUL_GEM_COUNT.contains(q),
                            "level {level}: /end paid {q} soul gems"
                        );
                    }
                }
            }
        }
    }

    /// Prints the #438-blind digests of the level-100 run from floor 149
    /// (`--ignored --nocapture`). Pinned with #438 switched off
    /// (`high_level_materials::FROM_LEVEL` 101, `NO_LOW_TIER_POTIONS_FROM_LOOT_LEVEL`
    /// `i64::MAX`), and the same with it on.
    #[test]
    #[ignore]
    fn print_438_blind_digests() {
        let all = blind_438(&payouts(100, 149, 4, DEEP_FLOOR_KILLS), 100);
        let runs = without_rungs_past_650(&all);
        println!("full {:#x}", payout_digest(&all));
        println!("388 {:#x}", payout_digest_388_blind(&runs));
        println!("407 {:#x}", payout_digest_407_blind(&runs));
        println!("438+490 {:#x}", payout_digest(&blind_490(&all)));
        println!("407+490 {:#x}", payout_digest_407_blind(&blind_490(&runs)));
    }

    /// Prints the #407-blind digests (`--ignored --nocapture`), to pin them on the
    /// commit before #407.
    #[test]
    #[ignore]
    fn print_407_blind_digests() {
        for (level, start, count, kills) in [
            (7u32, 1u32, 30usize, MIXED_KILLS),
            (45, 149, 4, DEEP_FLOOR_KILLS),
            (100, 149, 4, DEEP_FLOOR_KILLS),
        ] {
            let runs = payouts(level, start, count, kills);
            println!(
                "407-blind level {level} from {start}: {:#018x}",
                payout_digest_407_blind(&runs)
            );
        }
    }

    /// Report #383: "by 50 [a player is] completely done … everything must be
    /// obtainable by level 49". A level-49 run from floor 149 draws every material
    /// rung and its `/end` package from the top band — the very draw a level-100
    /// character makes for the same seed — so rung 70 pays Giant's Toe and never
    /// Quicksilver. Rungs 50/360 are chests at the character's own level, and
    /// 190/490 keep #371's extra Grand gem (levels 39-59), so those differ by design.
    #[test]
    fn a_level_49_run_from_floor_149_draws_the_top_band() {
        const GIANTS_TOE: &str = "a4d5e792-5a27-4bb3-851f-e0917c0962db";
        let giants_toe = Uuid::parse_str(GIANTS_TOE).unwrap();
        let quicksilver = Uuid::parse_str(QUICKSILVER_INGOT).unwrap();
        let top = [NIGHTSHADE, GIANTS_TOE, CHAURUS_CHITIN, MALACHITE_INGOT]
            .map(|u| Uuid::parse_str(u).unwrap());
        let mut toes = 0;
        for run in &payouts(49, 149, 4, DEEP_FLOOR_KILLS) {
            let seventy = template_of(rung_draw(run, 70).expect("reaches rung 70")).unwrap();
            assert!(top.contains(&seventy), "level 49 rung 70 drew {seventy}");
            assert_ne!(seventy, quicksilver);
            toes += usize::from(seventy == giants_toe);
            // #398: from 49 the rung chests are the level-100 character's.
            let fifty = rung_draw(run, 50).unwrap();
            assert_eq!((fifty.chests[0].tier, fifty.chests[0].level), (1, 100));
        }
        assert!(toes >= 8, "Giant's Toe on only {toes}/64 level-49 rung 70s");

        let id = Uuid::from_u128(0x383);
        for nonce in 0..64u64 {
            let seed = generate_run_seed(id, nonce);
            for rung in [35u32, 70, 95, 135, 260, 650] {
                assert_eq!(
                    abyss_rewards::future_reward_for_rung(rung, 49, seed),
                    abyss_rewards::future_reward_for_rung(rung, 100, seed),
                    "rung {rung} nonce {nonce}"
                );
            }
            assert_eq!(
                abyss_rewards::end_package(100.0, 49, seed),
                abyss_rewards::end_package(100.0, 100, seed),
                "/end nonce {nonce}"
            );
        }
    }

    /// Report #398: from level 49 an Abyss run pays exactly what a level-100 run pays
    /// for the same seed and kills — every rung (chests at level 100) and `/end` —
    /// except rungs 190 and 490, where a level 49-59 character keeps #371's extra
    /// Grand Soul Gem result on top of level 100's pool. Run from floor 149, where
    /// both stand at difficulty 100. Levels 7 and 100 keep their digests above.
    /// #432 (HauDrauf, 2026-10-26) moved it to 45: 45, 46 and 48 are checked too,
    /// with #371's extra Grand at 190/490 as at 49-59.
    #[test]
    fn a_level_45_to_99_run_from_floor_149_pays_what_level_100_pays() {
        let at_100 = payouts(100, 149, 4, DEEP_FLOOR_KILLS);
        for level in [45u32, 46, 48, 49, 60, 80] {
            let at = payouts(level, 149, 4, DEEP_FLOOR_KILLS);
            for (run, run_100) in at.iter().zip(&at_100) {
                assert_eq!(run.1, run_100.1, "/end at level {level}");
                for (rung, grant) in &run.0 {
                    if level <= 59 && (*rung == 190 || *rung == 490) {
                        continue;
                    }
                    if let Some(g100) = rung_draw(run_100, *rung) {
                        assert_eq!(grant, g100, "rung {rung} at level {level}");
                    }
                }
                for (rung, grant) in &run.0 {
                    for chest in &grant.chests {
                        assert_eq!(chest.level, 100, "rung {rung} chest at level {level}");
                    }
                }
            }
        }
        // 190/490 at 49: level 100's pool plus the Grand gem, nothing else.
        let id = Uuid::from_u128(0x398);
        let mut pool_100 = std::collections::HashSet::new();
        for nonce in 0..400u64 {
            let seed = generate_run_seed(id, nonce);
            for rung in [190u32, 490] {
                pool_100.insert(
                    serde_json::to_string(&abyss_rewards::future_reward_for_rung(rung, 100, seed))
                        .unwrap(),
                );
            }
        }
        let mut extra = std::collections::HashSet::new();
        for nonce in 0..400u64 {
            let seed = generate_run_seed(id, nonce);
            for rung in [190u32, 490] {
                let g =
                    serde_json::to_string(&abyss_rewards::future_reward_for_rung(rung, 49, seed))
                        .unwrap();
                if !pool_100.contains(&g) {
                    extra.insert(g);
                }
            }
        }
        assert!(
            extra.len() <= 1,
            "level 49 at 190/490 paid more than level 100's pool + one Grand gem: {extra:?}"
        );
    }

    /// Report #383's retail end screens — level 92 and 95, floor 150, three kills;
    /// level 82, floor 136, one kill — paid Transcendent Soul Gem ×4 at `/end` and an
    /// enchanting ingredient at rung 35 (Frost Salts ×6, Imp Stool ×6, Honeycomb ×5),
    /// and the level-95 run Nightshade ×30 at rung 70. Driven from floor 149, a
    /// level-92 or level-95 run (and level 49 and 100, the band's ends) pays every
    /// rung-35 and `/end` stack from the top band's retail results, and across 64 runs
    /// `/end` sometimes pays an enchanting ingredient and sometimes Transcendent gems.
    #[test]
    fn level_92_and_95_runs_from_floor_149_draw_the_retail_end_screens_pools() {
        let ids = |list: &[&str]| -> Vec<Uuid> {
            list.iter().map(|u| Uuid::parse_str(u).unwrap()).collect()
        };
        let rung_35 = ids(&[
            "e7193116-d761-479b-8a20-5633737977f5", // Lumber
            "fd67bbc6-20f4-44a3-9614-28265ebb8c67", // Limestone
            "f1c5c03c-5297-48fb-a9d2-5f32bffb467c", // Fire Salts
            "07f380dd-f123-4ef7-9b12-8b9fdb03c3e1", // Imp Stool
            "10c54e43-a2a1-4833-9491-4c19149f43b5", // Void Salts
            "7116a2a8-ac2d-4cd9-8b7c-b80c397d3f50", // Honeycomb
            "9687d83c-aa7b-4cf3-a69f-0bba8204fa61", // Glow Dust
            "05b4dd6b-796f-4088-a772-0e33ea3db976", // Frost Salts (#383)
        ]);
        let end_materials = ids(&[
            "9687d83c-aa7b-4cf3-a69f-0bba8204fa61", // Glow Dust
            "f1c5c03c-5297-48fb-a9d2-5f32bffb467c", // Fire Salts
            "07f380dd-f123-4ef7-9b12-8b9fdb03c3e1", // Imp Stool
        ]);
        let transcendent = Uuid::parse_str(abyss_rewards::TRANSCENDENT_SOUL_GEM).unwrap();
        let elder_or_lower = ids(&[
            "a1d41da0-51e0-4a80-ba9a-b8e9046be27e", // Greater
            "a3351353-f613-4368-bac7-05783f857b07", // Elevated
            "68d7941e-8c8d-47bf-9f66-becb058f1817", // Grand
            "bafe6ed5-6473-4a4c-aef5-421d3af5c8cb", // Glorious (Elder)
        ]);
        for level in [49u32, 92, 95, 100] {
            let (mut enchanting, mut transcendent_ends) = (0, 0);
            for run in &payouts(level, 149, 4, DEEP_FLOOR_KILLS) {
                let rungs: Vec<u32> = run.0.iter().map(|(r, _)| *r).collect();
                assert!(rungs.starts_with(&[35, 50, 70]), "level {level}: {rungs:?}");
                let thirty_five = template_of(rung_draw(run, 35).unwrap()).unwrap();
                assert!(
                    rung_35.contains(&thirty_five),
                    "level {level} rung 35 drew {thirty_five}"
                );
                let fifty = rung_draw(run, 50).unwrap();
                // #398: from 49 the rung chest is the level-100 character's.
                assert_eq!((fifty.chests[0].tier, fifty.chests[0].level), (1, 100));
                let package: Vec<Uuid> = run
                    .1
                    .stackable_items
                    .keys()
                    .copied()
                    .filter(|t| {
                        end_materials.contains(t)
                            || *t == transcendent
                            || elder_or_lower.contains(t)
                    })
                    .collect();
                assert_eq!(
                    package.len(),
                    1,
                    "level {level}: one top-band /end package: {:?}",
                    run.1
                );
                enchanting += usize::from(end_materials.contains(&package[0]));
                transcendent_ends += usize::from(package[0] == transcendent);
                // #490: from floor 120 no `/end` gem below Grand.
                assert!(
                    !elder_or_lower[..2].contains(&package[0]),
                    "level {level}: /end paid {} below Grand on floor 149+",
                    package[0]
                );
            }
            assert!(
                (12..=40).contains(&enchanting),
                "level {level}: /end enchanting on {enchanting}/64"
            );
            // #490: a quarter of the gem `/end`s (it was half before, >= 8/64).
            assert!(
                transcendent_ends >= 3,
                "level {level}: Transcendent on only {transcendent_ends}/64"
            );
        }
    }

    /// Prints the digests [`payouts`] gives today (`--ignored --nocapture`), to pin
    /// them: run on the unchanged code, never to paper over a moved level-100 draw.
    #[test]
    #[ignore]
    fn print_383_payout_digests() {
        for (level, start, count, kills) in [
            (100u32, 149u32, 4usize, DEEP_FLOOR_KILLS),
            (7, 1, 30, MIXED_KILLS),
            (45, 149, 4, DEEP_FLOOR_KILLS),
            (49, 149, 4, DEEP_FLOOR_KILLS),
        ] {
            let runs = payouts(level, start, count, kills);
            println!("level {level} from {start}: {:#018x}", payout_digest(&runs));
            for (nonce, run) in runs.iter().enumerate().take(6) {
                let line: Vec<String> = run
                    .0
                    .iter()
                    .map(|(r, g)| format!("{r}={}", serde_json::to_value(g).unwrap()))
                    .collect();
                println!(
                    "  n{nonce}: {} | end={}",
                    line.join(" "),
                    serde_json::to_value(&run.1).unwrap()
                );
            }
        }
    }

    /// Corpse loot of every floor a run serves, tallied over `seeds` runs: (corpses,
    /// corpses paying any stackable, count per stackable, mean gold per paying corpse).
    /// `abyss` picks the Abyss generator; `false` is the dungeon path abyss floors
    /// used before report #381, kept as the control.
    fn corpse_loot_tally(
        level: u32,
        start: u32,
        floors: usize,
        seeds: u64,
        abyss: bool,
        bonus: bool,
    ) -> (usize, usize, HashMap<Uuid, usize>, f64) {
        let gd = game_data();
        let ipl = initial_player_level(&real_job_pools(), level);
        let (mut corpses, mut with_stacks, mut gold, mut gold_corpses) = (0, 0, 0u64, 0u64);
        let mut per_item: HashMap<Uuid, usize> = HashMap::new();
        for nonce in 0..seeds {
            let seed = generate_run_seed(Uuid::from_u128(0x381), nonce);
            let slices = build_run_slices(&real_static_abyss(), seed, start, ipl, &ALL_QUESTS);
            for slice in slices.iter().take(floors) {
                let data = if abyss {
                    floor_generated_data(&gd, slice, seed, if bonus { level } else { 0 })
                } else {
                    blades_lib::util::dungeon::generate_for_dungeon(
                        &gd,
                        &slice.dungeon_settings_id,
                        slice.difficulty_level as i64,
                        0,
                    )
                };
                for enemy in data
                    .iter()
                    .flat_map(|d| d.enemy_generated_data.values())
                    .flatten()
                    .flatten()
                {
                    corpses += 1;
                    let loot = enemy.merged_loot_table();
                    if !loot.stackable_items.is_empty() {
                        with_stacks += 1;
                    }
                    for id in loot.stackable_items.keys() {
                        *per_item.entry(*id).or_default() += 1;
                    }
                    if let Some(g) = loot
                        .currencies
                        .get(&Uuid::parse_str(GOLD_CURRENCY_UUID).unwrap())
                    {
                        gold += g;
                        gold_corpses += 1;
                    }
                }
            }
        }
        (
            corpses,
            with_stacks,
            per_item,
            gold as f64 / gold_corpses.max(1) as f64,
        )
    }

    /// Report #381: "in the Abyss there is always only Quicksilver, too much
    /// Nightshade, Pearls where Diamonds and Atronite belong". Those were corpse
    /// drops: abyss enemies rolled the general dungeon table (871c2e9b) at the
    /// floor's level. Retail's abyss enemies roll the Abyss table, which paid gold
    /// only (189/189), plus Atronite 5 times in 31 on one table: over 284 retail
    /// abyss corpses 12 paid any stackable (4%), none a Pearl, Garlic, Quicksilver or
    /// Nightshade.
    ///
    /// Driven the three ways the Abyss rule asks for: a level-7 run from floor 1, a
    /// level-43 run from floor 40 and a level-100 run from floor 149.
    #[test]
    fn abyss_corpses_pay_retails_abyss_loot_at_every_depth() {
        const PEARL: &str = "89ece62c-9ff6-470a-a152-d45ef4e0c222";
        const GARLIC: &str = "fbf96b07-e9aa-4157-8761-10179fa05138";
        const QUICKSILVER: &str = "e80bee76-f92c-4005-9eff-20d1e8c64d24";
        const NIGHTSHADE: &str = "4d7420db-8042-4946-a43f-e0b3bd9bec81";
        const ATRONITE: &str = "ab97efe1-bae9-4d16-8fd9-e05bad9ecb95";
        let count = |m: &HashMap<Uuid, usize>, id: &str| {
            *m.get(&Uuid::parse_str(id).unwrap()).unwrap_or(&0)
        };
        for (level, start, floors, gold_range) in [
            (7u32, 1u32, 30usize, 50.0..=140.0),
            (43, 40, 30, 110.0..=190.0),
            (100, 149, 30, 180.0..=220.0),
        ] {
            // Retail's Abyss loot alone; the #383 bonus on top is measured below.
            let (before, before_stacks, before_items, _) =
                corpse_loot_tally(level, start, floors, 16, false, false);
            let (corpses, stacks, items, gold) =
                corpse_loot_tally(level, start, floors, 16, true, false);
            let low_tier: usize = [PEARL, GARLIC, QUICKSILVER, NIGHTSHADE]
                .iter()
                .map(|id| count(&items, id))
                .sum();
            println!(
                "L{level} from {start}: before {before_stacks}/{before} corpses paid stackables \
                 (Pearl {}, Garlic {}, Quicksilver {}, Nightshade {}); after {stacks}/{corpses} \
                 (Pearl/Garlic/Quicksilver/Nightshade {low_tier}, Atronite {}), mean gold {gold:.0}",
                count(&before_items, PEARL),
                count(&before_items, GARLIC),
                count(&before_items, QUICKSILVER),
                count(&before_items, NIGHTSHADE),
                count(&items, ATRONITE),
            );
            assert!(
                corpses > 200,
                "L{level}: {corpses} corpses is too few to measure"
            );
            // Control: the old path paid materials on a large share of corpses.
            assert!(
                before_stacks * 100 >= before * 20,
                "L{level}: control {before_stacks}/{before}"
            );
            // Retail: 12 of 284 (4%). Unseen groups draw the pooled abyss sets.
            assert!(
                stacks * 100 <= corpses * 8,
                "L{level}: {stacks}/{corpses} corpses paid a stackable"
            );
            assert!(
                low_tier * 100 <= corpses,
                "L{level}: {low_tier} Pearl/Garlic/Quicksilver/Nightshade"
            );
            assert!(
                gold_range.contains(&gold),
                "L{level}: mean corpse gold {gold}"
            );
        }
    }

    /// A run's corpses are fixed for the run (the client and `/update` must agree)
    /// but differ between runs, as retail's did.
    #[test]
    fn abyss_corpse_loot_is_stable_per_run_and_varies_between_runs() {
        let gd = game_data();
        let slices = build_run_slices(&real_static_abyss(), 1, 149, 84, &ALL_QUESTS);
        // Every corpse's loot, in a canonical order (the maps are unordered).
        let corpses = |seed: i64| {
            let mut out = Vec::new();
            for (floor, slice) in slices.iter().take(20).enumerate() {
                let data = floor_generated_data(&gd, slice, seed, 100).unwrap();
                for (group, spawners) in &data.enemy_generated_data {
                    for (spawner, enemies) in spawners.iter().enumerate() {
                        for (index, enemy) in enemies.iter().enumerate() {
                            let loot = enemy.merged_loot_table();
                            let mut paid: Vec<(Uuid, u64)> = loot
                                .currencies
                                .into_iter()
                                .chain(loot.stackable_items)
                                .collect();
                            paid.sort();
                            out.push((floor, *group, spawner, index, paid));
                        }
                    }
                }
            }
            out.sort();
            out
        };
        assert!(corpses(11) == corpses(11), "same run, same corpses");
        assert!(
            corpses(11) != corpses(12),
            "another run rolls its corpses afresh"
        );
    }

    /// Item names from the APK ingredient table, for readable test output.
    fn ingredient_names() -> HashMap<Uuid, String> {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../blades_lib/src/ingredient_values.json"
        );
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        raw["_meta"]["names"]
            .as_object()
            .unwrap()
            .iter()
            .filter_map(|(id, name)| Some((Uuid::parse_str(id).ok()?, name.as_str()?.to_string())))
            .collect()
    }

    /// Whether `id` is a stack #438 resizes for a character of `level` (HauDrauf:
    /// effect ingredients 30, tempering 1, dragon 1-7, from 45).
    fn is_438(id: &Uuid, level: u32) -> bool {
        blades_lib::features::high_level_materials::applies(i64::from(level))
            && blades_lib::features::high_level_materials::names(id)
    }

    /// `stacks` without what [`is_438`] names.
    fn without_438(stacks: &mut HashMap<Uuid, u64>, level: u32) {
        stacks.retain(|id, _| !is_438(id, level));
    }

    /// What one Abyss run's corpses dropped, with and without the #383 bonus.
    struct BonusTally {
        corpses: usize,
        /// Corpses carrying a material ([`crafting_materials`]), retail's and the bonus.
        with_material: usize,
        /// Corpses carrying a bonus stack.
        bonus: usize,
        /// Bonus stacks that are an enchanting ingredient.
        enchanting: usize,
        /// Bonus stacks that are a town material (`TOWN_MATERIALS`).
        town: usize,
        per_item: HashMap<Uuid, usize>,
    }

    /// The Abyss rule's run for a `level` character from floor `start`: 64 runs of
    /// 30 floors. Every corpse is generated twice, without the bonus (#509 as live)
    /// and with it, so the bonus is measured as exactly the difference, and every
    /// corpse is checked: retail's gold and gear untouched, the bonus exactly the pure
    /// draw and something retail paid at the character's level, never gear.
    ///
    /// Measured with #964 off: it replaces retail's corpse gear, which this tally
    /// pins as untouched by the bonus.
    fn abyss_bonus_tally(level: u32, start: u32) -> BonusTally {
        blades_lib::features::abyss_smithing::without(|| abyss_bonus_tally_before_964(level, start))
    }

    fn abyss_bonus_tally_before_964(level: u32, start: u32) -> BonusTally {
        use blades_lib::util::dungeon::{
            ENCHANTING_INGREDIENTS, TOWN_MATERIALS, abyss_bonus_candidates, abyss_bonus_material,
        };
        const PEARL: &str = "89ece62c-9ff6-470a-a152-d45ef4e0c222";
        const GARLIC: &str = "fbf96b07-e9aa-4157-8761-10179fa05138";
        let gd = game_data();
        let names = ingredient_names();
        let materials = crafting_materials();
        let name = |id: &Uuid| names.get(id).cloned().unwrap_or_else(|| id.to_string());
        let pearl_garlic = [PEARL, GARLIC].map(|id| Uuid::parse_str(id).unwrap());
        let ipl = initial_player_level(&real_job_pools(), level);
        let mut t = BonusTally {
            corpses: 0,
            with_material: 0,
            bonus: 0,
            enchanting: 0,
            town: 0,
            per_item: HashMap::new(),
        };
        for nonce in 0..64u64 {
            let seed = generate_run_seed(Uuid::from_u128(0x383), nonce);
            let slices = build_run_slices(&real_static_abyss(), seed, start, ipl, &ALL_QUESTS);
            assert_eq!(
                slices[0].floor_index, start,
                "L{level}: the run starts at floor {start}"
            );
            for slice in slices.iter().take(30) {
                let before = floor_generated_data(&gd, slice, seed, 0).unwrap();
                let after = floor_generated_data(&gd, slice, seed, level).unwrap();
                for (group, spawners) in &after.enemy_generated_data {
                    for (spawner, enemies) in spawners.iter().enumerate() {
                        for (index, enemy) in enemies.iter().enumerate() {
                            t.corpses += 1;
                            let mut was = before.enemy_generated_data[group][spawner][index]
                                .merged_loot_table();
                            let full = enemy.merged_loot_table();
                            let mut now = full.clone();
                            // From 45 the stacks #438 resizes (HauDrauf: effect
                            // ingredients 30, tempering 1, dragon 1-7) are checked in
                            // report_438, not here.
                            without_438(&mut was.stackable_items, level);
                            without_438(&mut now.stackable_items, level);
                            // The retail loot is untouched: same gold, same gear.
                            assert_eq!(now.currencies, was.currencies, "L{level}: gold moved");
                            let gear = |l: &blades_lib::user_data::LootTableResult| {
                                let mut ids: Vec<Uuid> = l.item.0.keys().copied().collect();
                                ids.sort();
                                ids
                            };
                            assert_eq!(gear(&now), gear(&was), "L{level}: the bonus added gear");
                            // Retail's own stackables (#509's Atronite) are all still there.
                            for (id, q) in &was.stackable_items {
                                assert!(
                                    now.stackable_items.get(id).is_some_and(|n| n >= q),
                                    "L{level}: lost {}",
                                    name(id)
                                );
                            }
                            t.with_material += usize::from(
                                full.stackable_items.keys().any(|id| materials.contains(id)),
                            );
                            // The bonus is exactly what the pure draw says, and nothing else.
                            let mut added: Vec<(Uuid, u64)> = now
                                .stackable_items
                                .iter()
                                .map(|(id, q)| {
                                    (*id, q - was.stackable_items.get(id).copied().unwrap_or(0))
                                })
                                .filter(|(_, q)| *q > 0)
                                .collect();
                            added.sort();
                            let drawn = abyss_bonus_material(
                                &slice.dungeon_settings_id,
                                seed as u64,
                                group,
                                spawner,
                                index,
                                i64::from(level),
                            );
                            // As the corpse pays it (#388: a soul gem the three best at 45-48).
                            let paid = blades_lib::util::dungeon::abyss_bonus_as_paid(
                                &slice.dungeon_settings_id,
                                seed as u64,
                                group,
                                spawner,
                                index,
                                i64::from(level),
                            );
                            let paid: Vec<(Uuid, u64)> = paid
                                .into_iter()
                                .filter(|(id, _)| !is_438(id, level))
                                .collect();
                            assert_eq!(added, paid, "L{level}");
                            let Some((item, qty)) = drawn else { continue };
                            assert!(
                                materials.contains(&item),
                                "L{level}: the bonus paid a non-material {}",
                                name(&item)
                            );
                            t.bonus += 1;
                            *t.per_item.entry(item).or_default() += 1;
                            let is_enchanting = ENCHANTING_INGREDIENTS.contains(&item.as_u128());
                            t.enchanting += usize::from(is_enchanting);
                            t.town += usize::from(TOWN_MATERIALS.contains(&item.as_u128()));
                            // Banded to the level the character is paid as: 100 from
                            // 45 (#432; 49 under #398).
                            let paid_as = blades_lib::features::loot_level::effective_loot_level(
                                i64::from(level),
                            );
                            assert!(
                                abyss_bonus_candidates(paid_as, is_enchanting)
                                    .iter()
                                    .any(|c| c.0 == item && c.1 == qty),
                                "L{level}: {} x{qty} is not in the level's retail band",
                                name(&item)
                            );
                            if level == 100 {
                                assert!(!pearl_garlic.contains(&item), "L100 drew {}", name(&item));
                            }
                        }
                    }
                }
            }
        }
        assert!(
            t.corpses >= 3000,
            "L{level}: {} corpses is too few to measure",
            t.corpses
        );
        t
    }

    /// The Abyss rule's runs: a level-7 run from floor 1, a level-20 run from floor
    /// 15 (#381 found level 20 lent level-3/7 rewards), a level-43 run from floor 40,
    /// HauDrauf's level-45 Sephoris on floor 149 (paid as 100 since #432), and a
    /// level-100 run from floor 149 (the floors [`level_100_run_from_149`] serves).
    const BONUS_RUNS: [(u32, u32); 5] = [(7, 1), (20, 15), (43, 40), (45, 149), (100, 149)];

    /// Report #383 (owner-approved deviation from retail, 2026-10-13): on top of
    /// #381's retail Abyss loot, [`ABYSS_BONUS_MATERIAL_SHARE`] of corpses drop ONE
    /// material stack from the retail dungeon enemy table at the CHARACTER's level,
    /// a third of them an enchanting ingredient, never gear.
    ///
    /// [`ABYSS_BONUS_MATERIAL_SHARE`]: blades_lib::util::dungeon::ABYSS_BONUS_MATERIAL_SHARE
    #[test]
    fn abyss_bonus_materials_follow_the_character_level_at_every_depth() {
        use blades_lib::util::dungeon::{ABYSS_BONUS_ENCHANTING_SHARE, ABYSS_BONUS_MATERIAL_SHARE};
        let names = ingredient_names();
        let name = |id: &Uuid| names.get(id).cloned().unwrap_or_else(|| id.to_string());
        assert_eq!(
            level_100_run_from_149(84)[0].0,
            149,
            "the deep run starts at floor 149"
        );

        for (level, start) in BONUS_RUNS {
            let t = abyss_bonus_tally(level, start);
            let share = t.bonus as f64 / t.corpses as f64;
            let enchanting_share = t.enchanting as f64 / t.bonus.max(1) as f64;
            let mut top: Vec<(usize, String)> =
                t.per_item.iter().map(|(id, n)| (*n, name(id))).collect();
            top.sort_by(|a, b| b.cmp(a));
            println!(
                "L{level} from {start}: {} corpses; with a material {:.1}%; bonus {:.1}%, enchanting {:.1}% \
                 of bonus; top {:?}",
                t.corpses,
                100.0 * t.with_material as f64 / t.corpses as f64,
                100.0 * share,
                100.0 * enchanting_share,
                top.iter()
                    .take(10)
                    .map(|(n, s)| format!("{s} {n}"))
                    .collect::<Vec<_>>(),
            );
            assert!(
                (share - ABYSS_BONUS_MATERIAL_SHARE).abs() <= 0.03,
                "L{level}: bonus share {share}"
            );
            assert!(
                (enchanting_share - ABYSS_BONUS_ENCHANTING_SHARE).abs() <= 0.05,
                "L{level}: enchanting {enchanting_share}"
            );
        }
    }

    /// #383 tuning, HauDrauf after 23 runs: "the ingredients dropped by enemies:
    /// please make it like in normal quests". An Abyss corpse now carries a material
    /// as often as a normal-quest corpse at the same character level does, as our own
    /// generators serve both, within 3 points.
    #[test]
    fn abyss_corpses_drop_a_material_as_often_as_normal_quest_corpses() {
        for (level, start) in BONUS_RUNS {
            let ((jc, jm), (qc, qm)) = normal_quest_material_corpses(level);
            let normal = (jm + qm) as f64 / (jc + qc) as f64;
            let t = abyss_bonus_tally(level, start);
            let abyss = t.with_material as f64 / t.corpses as f64;
            println!(
                "L{level} from {start}: normal quests {:.1}% (jobs {:.1}%, quests {:.1}%), Abyss {:.1}%",
                100.0 * normal,
                100.0 * jm as f64 / jc as f64,
                100.0 * qm as f64 / qc as f64,
                100.0 * abyss,
            );
            // The measurement means something: normal corpses drop materials often,
            // and not every time.
            assert!(
                jc >= 5000 && qc >= 1000,
                "L{level}: too few normal corpses ({jc}, {qc})"
            );
            assert!(
                (0.3..0.8).contains(&normal),
                "L{level}: normal-quest rate {normal}"
            );
            assert!(
                (abyss - normal).abs() <= 0.03,
                "L{level}: Abyss {abyss} vs normal quests {normal}"
            );
        }
    }

    /// #383 tuning, HauDrauf: "there have been too many building materials from the
    /// start; you can lower them a bit". On every Abyss rule run, town materials
    /// are drawn at [`ABYSS_BONUS_TOWN_MATERIAL_WEIGHT`]: among the bonus's
    /// non-enchanting stacks their odds against every other material are half
    /// what retail's table pays, and the enchanting third and the no-gear rule hold.
    ///
    /// [`ABYSS_BONUS_TOWN_MATERIAL_WEIGHT`]: blades_lib::util::dungeon::ABYSS_BONUS_TOWN_MATERIAL_WEIGHT
    #[test]
    fn abyss_bonus_building_materials_are_halved_at_every_depth() {
        use blades_lib::util::dungeon::{
            TOWN_MATERIALS, abyss_bonus_candidates, abyss_bonus_weight,
        };
        let odds = |s: f64| s / (1.0 - s);
        for (level, start) in BONUS_RUNS {
            // The band the character is paid as: 100 from 45 (#432).
            let candidates = abyss_bonus_candidates(
                blades_lib::features::loot_level::effective_loot_level(i64::from(level)),
                false,
            );
            let town_share =
                |weight: &dyn Fn(&blades_lib::util::dungeon::BonusCandidate) -> f64| {
                    let all: f64 = candidates.iter().map(weight).sum();
                    candidates
                        .iter()
                        .filter(|c| TOWN_MATERIALS.contains(&c.0.as_u128()))
                        .map(weight)
                        .sum::<f64>()
                        / all
                };
            let retail = town_share(&|c| c.2 as f64);
            let t = abyss_bonus_tally(level, start);
            let measured = t.town as f64 / (t.bonus - t.enchanting) as f64;
            println!(
                "L{level} from {start}: town materials {:.1}% of non-enchanting bonus stacks (retail's table \
                 {:.1}%, expected {:.1}%), {:.1}% of all bonus stacks, on {:.1}% of corpses",
                100.0 * measured,
                100.0 * retail,
                100.0 * town_share(&abyss_bonus_weight),
                100.0 * t.town as f64 / t.bonus as f64,
                100.0 * t.town as f64 / t.corpses as f64,
            );
            // Three standard errors of the sampled share.
            let expected = town_share(&abyss_bonus_weight);
            let n = (t.bonus - t.enchanting) as f64;
            let tolerance = 3.0 * (expected * (1.0 - expected) / n).sqrt();
            assert!(
                (measured - expected).abs() <= tolerance,
                "L{level}: {measured} vs {expected} ±{tolerance}"
            );
            let ratio = odds(measured) / odds(retail);
            assert!(
                (0.4..=0.6).contains(&ratio),
                "L{level}: town odds x{ratio}, not halved"
            );
        }
    }

    /// The stackables that count as "a material" on a corpse: every ingredient the
    /// client prices in `IngredientValueTable`, less gold, gems, the door key and the
    /// revive scroll. Potions, which normal corpses also drop, are not in it.
    fn crafting_materials() -> std::collections::HashSet<Uuid> {
        const NOT_MATERIALS: [&str; 4] = [
            "f8d27767-a85e-4fd6-a5bb-bf8a13d0daa2", // Gold
            "470c8f58-a8dd-4c07-8c92-843b785e1139", // Gem
            "faa3aeb3-9284-4d83-8981-1af00e3a6398", // Door Key
            "05a7d501-f096-41e9-8443-fd6a090d8425", // Revive Scroll
        ];
        let not: Vec<Uuid> = NOT_MATERIALS
            .iter()
            .map(|s| Uuid::parse_str(s).unwrap())
            .collect();
        let set: std::collections::HashSet<Uuid> = ingredient_names()
            .into_keys()
            .filter(|id| !not.contains(id))
            .collect();
        assert!(
            set.len() >= 60,
            "the ingredient table lost its materials: {}",
            set.len()
        );
        set
    }

    /// Corpses, and corpses that drop a material, in one generated dungeon.
    fn material_corpses(
        data: &blades_lib::user_data::DungeonGeneratedData,
        materials: &std::collections::HashSet<Uuid>,
    ) -> (usize, usize) {
        let mut out = (0, 0);
        for enemy in data.enemy_generated_data.values().flatten().flatten() {
            out.0 += 1;
            out.1 += usize::from(
                enemy
                    .merged_loot_table()
                    .stackable_items
                    .keys()
                    .any(|id| materials.contains(id)),
            );
        }
        out
    }

    /// Report #383: the share of NORMAL-quest corpses that drop a material, for a
    /// character at `level`, from our own generators as `/quests` serves them:
    /// `(town jobs, story/event quests)` as `(corpses, with a material)`.
    ///
    /// Jobs: the real job board (`job_pools.json`) of 48 characters on 4 days, each
    /// job's dungeon generated by `generated_data_for_job`. Quests: every
    /// dungeon-backed quest in `parsed.json`, generated by `generate_quest_data`.
    fn normal_quest_material_corpses(level: u32) -> ((usize, usize), (usize, usize)) {
        let gd = game_data();
        let pools = real_job_pools();
        let scaling = crate::quest::shipped_scaling();
        let materials = crafting_materials();
        let mut jobs = (0, 0);
        for day in 0..4u64 {
            let now = 1_778_648_400 + 3600 + day * 86_400;
            let boundary = crate::quest::jobs_gen::current_reset_boundary(&pools, now);
            for character in 0..48u128 {
                let character_id = Uuid::from_u128(0x383_0000 + character);
                let (board, _) = crate::quest::jobs_gen::generate(
                    &pools,
                    character_id,
                    level as u16,
                    day as i64,
                    boundary,
                    now,
                );
                for job in &board {
                    let data =
                        crate::quest::jobs_gen::generated_data_for_job(&gd, job, &scaling, 0)
                            .expect("the job reference dungeon resolves");
                    let (c, m) = material_corpses(&data, &materials);
                    jobs = (jobs.0 + c, jobs.1 + m);
                }
            }
        }
        let mut quests = (0, 0);
        let mut ids: Vec<Uuid> = gd.quests.keys().copied().collect();
        ids.sort();
        for id in ids {
            let Ok((_, Some(data))) =
                blades_lib::util::quest::generate_quest_data(&gd, id, i64::from(level), &scaling)
            else {
                continue;
            };
            let (c, m) = material_corpses(&data, &materials);
            quests = (quests.0 + c, quests.1 + m);
        }
        (jobs, quests)
    }

    /// The bonus is paid with the corpse at `/update`, from the server's own
    /// generation, banded to the level the run was STARTED at.
    #[test]
    fn the_bonus_material_is_paid_with_the_corpse() {
        let gd = game_data();
        let mut run = run_from(&[(149, 100)], 84);
        run.character_level = 100;
        // Walk dungeons and groups in a fixed order: both live in HashMaps, and
        // picking whichever came first made this test flaky (it failed ~4% of
        // runs, on the release build of 2026-11-20).
        let mut dungeon_ids: Vec<Uuid> = gd.dungeons.keys().copied().collect();
        dungeon_ids.sort();
        let mut fixture = None;
        'dungeons: for dungeon_id in &dungeon_ids {
            let mut slice = run.slices[0].clone();
            slice.dungeon_settings_id = *dungeon_id;
            let Some(generated) = floor_generated_data(&gd, &slice, run.seed, run.character_level)
            else {
                continue;
            };
            let mut groups: Vec<_> = generated.enemy_generated_data.iter().collect();
            groups.sort_by_key(|(group, _)| **group);
            for (group, spawners) in groups {
                for (spawner, enemies) in spawners.iter().enumerate() {
                    for index in 0..enemies.len() {
                        if let Some(bonus) = blades_lib::util::dungeon::abyss_bonus_material(
                            dungeon_id,
                            run.seed as u64,
                            group,
                            spawner,
                            index,
                            100,
                        ) {
                            // Seeds and Dye (town materials the draw can pick) are
                            // removed at level 45+ by #438, so such a corpse rightly
                            // pays no bonus: not a fixture for "the bonus is paid".
                            if blades_lib::features::high_level_materials::SEEDS_DYE_PELT
                                .contains(&bonus.0)
                            {
                                continue;
                            }
                            fixture = Some((*dungeon_id, *group, spawner, index, bonus));
                            break 'dungeons;
                        }
                    }
                }
            }
        }
        let (dungeon_id, group, spawner, index, (item, qty)) =
            fixture.expect("some corpse carries a bonus");
        run.current_floor_index = 0;
        run.slices[0].dungeon_settings_id = dungeon_id;
        let actions = parse_actions(serde_json::json!([
            {"type": "enemy_killed", "spawnGroupId": group, "spawnerIndex": spawner,
             "enemyIndex": index, "xpReward": 1.0, "time": 1},
            {"type": "enemy_loot_collected", "spawnGroupId": group, "spawnerIndex": spawner,
             "enemyIndex": index, "loot": {}, "time": 2}
        ]));
        let grants = collect_enemy_loot(&gd, &mut run, &actions);
        assert_eq!(grants.len(), 1);
        // A stack #438 resizes at level 100 (HauDrauf: effect ingredients 30,
        // tempering 1, dragon 1-7) is paid at that size, not the draw's.
        let qty = if is_438(&item, 100) { 1 } else { qty };
        assert!(
            grants[0]
                .stackable_items
                .get(&item)
                .is_some_and(|q| *q >= qty),
            "{grants:?}"
        );
        assert!(grants[0].items.is_empty(), "the bonus never pays gear");
    }

    /// #383, HauDrauf: the enchanting ingredients are "these and treated the same".
    /// On the Abyss rule's runs -- level 7 from floor 1, level 45 and level 100 from
    /// floor 149 -- each of the seven effect ingredients is 1/7 of the enchanting
    /// bonus (within 3 points), Deathbell included, at the stack sizes the level's
    /// candidates list. Every corpse is generated with and without the bonus: gold,
    /// gear and retail's own stackables are the same, the bonus is the only addition.
    /// Pinned before #964, which pays smithing materials for gear: run with it off
    /// ([`blades_lib::features::abyss_smithing::without`]).
    #[test]
    fn abyss_runs_draw_each_effect_ingredient_equally() {
        blades_lib::features::abyss_smithing::without(abyss_runs_draw_each_effect_ingredient_equally_before_964)
    }

    fn abyss_runs_draw_each_effect_ingredient_equally_before_964() {
        use blades_lib::util::dungeon::{
            EFFECT_INGREDIENTS, abyss_bonus_as_paid, abyss_bonus_candidates,
        };
        const DEATHBELL: &str = "8b7d0044-3a38-4ee0-af45-d2892b0f508d";
        let gd = game_data();
        let names = ingredient_names();
        let deathbell = Uuid::parse_str(DEATHBELL).unwrap();
        // `ingredient_values.json` still labels Deathbell "Beehive Husk".
        let name = |id: &Uuid| {
            if *id == deathbell {
                "Deathbell".to_string()
            } else {
                names.get(id).cloned().unwrap_or_else(|| id.to_string())
            }
        };
        for (level, start) in [(7u32, 1u32), (45, 149), (100, 149)] {
            let ipl = initial_player_level(&real_job_pools(), level);
            let (mut corpses, mut enchanting) = (0usize, 0usize);
            let mut per_item: HashMap<Uuid, usize> = HashMap::new();
            for nonce in 0..256u64 {
                let seed = generate_run_seed(Uuid::from_u128(0x383e), nonce);
                let slices = build_run_slices(&real_static_abyss(), seed, start, ipl, &ALL_QUESTS);
                assert_eq!(
                    slices[0].floor_index, start,
                    "L{level}: the run starts at floor {start}"
                );
                for slice in slices.iter().take(30) {
                    let before = floor_generated_data(&gd, slice, seed, 0).unwrap();
                    let after = floor_generated_data(&gd, slice, seed, level).unwrap();
                    for (group, spawners) in &after.enemy_generated_data {
                        for (spawner, enemies) in spawners.iter().enumerate() {
                            for (index, enemy) in enemies.iter().enumerate() {
                                corpses += 1;
                                let mut was = before.enemy_generated_data[group][spawner][index]
                                    .merged_loot_table();
                                let mut now = enemy.merged_loot_table();
                                // From 45 the stacks #438 resizes are checked in
                                // report_438, not here.
                                without_438(&mut was.stackable_items, level);
                                without_438(&mut now.stackable_items, level);
                                assert_eq!(now.currencies, was.currencies, "L{level}: gold moved");
                                let gear = |l: &blades_lib::user_data::LootTableResult| {
                                    let mut ids: Vec<Uuid> = l.item.0.keys().copied().collect();
                                    ids.sort();
                                    ids
                                };
                                assert_eq!(
                                    gear(&now),
                                    gear(&was),
                                    "L{level}: the bonus changed gear"
                                );
                                // As the corpse pays it (#388).
                                let drawn = abyss_bonus_as_paid(
                                    &slice.dungeon_settings_id,
                                    seed as u64,
                                    group,
                                    spawner,
                                    index,
                                    i64::from(level),
                                );
                                // Retail's stackables are exactly what is left once the bonus is taken off.
                                if let Some((item, qty)) =
                                    drawn.filter(|(id, _)| !is_438(id, level))
                                {
                                    let left = now.stackable_items[&item] - qty;
                                    if left == 0 {
                                        now.stackable_items.remove(&item);
                                    } else {
                                        now.stackable_items.insert(item, left);
                                    }
                                }
                                assert_eq!(
                                    now.stackable_items, was.stackable_items,
                                    "L{level}: retail stackables moved"
                                );
                                let Some((item, qty)) = drawn else { continue };
                                if !EFFECT_INGREDIENTS.contains(&item.as_u128()) {
                                    continue;
                                }
                                // Since #388 (owner-approved deviation) a material's
                                // quantity is 5, 10 or 20, not the band's.
                                // From 45 it is HauDrauf's 30 (#438).
                                let sized = if is_438(&item, level) {
                                    qty == blades_lib::features::high_level_materials::EFFECT_INGREDIENT_STACK
                                } else {
                                    blades_lib::features::beginner_economy::MATERIAL_STACK_SIZES
                                        .contains(&qty)
                                };
                                assert!(
                                    abyss_bonus_candidates(i64::from(level), true)
                                        .iter()
                                        .any(|c| c.0 == item)
                                        && sized,
                                    "L{level}: {} x{qty} is not one of the level's stack sizes",
                                    name(&item)
                                );
                                enchanting += 1;
                                *per_item.entry(item).or_default() += 1;
                            }
                        }
                    }
                }
            }
            let mut shares: Vec<(String, f64)> = EFFECT_INGREDIENTS
                .iter()
                .map(|id| {
                    let id = Uuid::from_u128(*id);
                    (
                        name(&id),
                        per_item.get(&id).copied().unwrap_or(0) as f64 / enchanting.max(1) as f64,
                    )
                })
                .collect();
            shares.sort_by(|a, b| a.0.cmp(&b.0));
            println!(
                "L{level} from {start}: {corpses} corpses, {enchanting} enchanting bonus stacks: {:?}",
                shares
                    .iter()
                    .map(|(n, s)| format!("{n} {:.1}%", 100.0 * s))
                    .collect::<Vec<_>>()
            );
            assert!(
                enchanting >= 1000,
                "L{level}: {enchanting} enchanting stacks is too few to measure"
            );
            for (n, s) in &shares {
                assert!(
                    (s - 1.0 / 7.0).abs() <= 0.03,
                    "L{level}: {n} is {s} of the enchanting bonus"
                );
            }
            assert!(
                per_item.get(&deathbell).is_some_and(|n| *n > 0),
                "L{level}: no Deathbell"
            );
        }
    }

    /// `/end` is the floors' gold and XP plus the package. Retail paid the package
    /// with no rewarded floor at all (two level-66 runs: four soul gems, no gold),
    /// and nothing to a run that scored nothing (level 8, no kill).
    #[test]
    fn end_pays_the_package_beside_the_floor_gold() {
        let sd = real_static_abyss();
        let mut nothing = run_from(&[(15, 15)], 11);
        nothing.slices[0].completed = false;
        nothing.slices[0].enemy_killed = false;
        nothing.score = 0.0;
        assert_eq!(end_reward(&sd, &nothing, 8), RewardGrant::default());

        let mut no_floor = run_from(&[(89, 100)], 67);
        no_floor.slices[0].completed = false;
        no_floor.slices[0].enemy_killed = false;
        no_floor.score = 30.0;
        let paid = end_reward(&sd, &no_floor, 66);
        assert!(
            paid.currencies.is_empty() && paid.character_xp == 0,
            "no rewarded floor, no gold"
        );
        assert_eq!(paid.stackable_items.len(), 1, "but the package is paid");

        let floors = run_from(&[(149, 100)], 84);
        let mut scored = floors;
        scored.score = 120.0;
        let with_package = end_reward(&sd, &scored, 100);
        let gold_only = end_run_reward(&sd, &scored);
        assert_eq!(with_package.currencies, gold_only.currencies);
        assert_eq!(with_package.character_xp, gold_only.character_xp);
        assert_eq!(with_package.stackable_items.len(), 1);
    }

    // ── #360: a level-20 run, scored against the client's own EPL ───────────

    /// Rungs the client's gauge reached that the server never paid.
    fn unpaid(server: &[(usize, Vec<u32>)], client: &[(usize, Vec<u32>)]) -> Vec<u32> {
        client
            .iter()
            .flat_map(|(_, rungs)| rungs.iter().copied())
            .filter(|rung| !server.iter().any(|(_, paid)| paid.contains(rung)))
            .collect()
    }

    /// THE REPORT (#360, level-20 alt): every `/update` 200, the bar never moves past the
    /// first reward. A level-20 character is estimated at EPL 22; a client whose gear
    /// puts it at 16 starting low (floor 10, difficulties 10..21, all below the estimate)
    /// scores kills the server books at 1-5 as 2-10. The client reaches 35, 50, 70, 95,
    /// 135 and 190; the server pays 35 and 50, each a dozen-plus kills late, and the
    /// gauge sits full from rung 70 on.
    #[test]
    fn a_level_20_run_off_the_estimate_strands_the_gauge_after_the_first_rung() {
        let estimate = initial_player_level(&real_job_pools(), 20);
        assert_eq!(estimate, 22);
        let floors = served_run(estimate, 10, 12, MIXED_KILLS);
        assert!(
            floors.iter().all(|f| f.2 < estimate),
            "all below the estimate: {floors:?}"
        );
        let server = replay(estimate, &floors);
        let client = client_gauge(16, &floors);
        assert_eq!(
            server
                .iter()
                .flat_map(|(_, r)| r.clone())
                .collect::<Vec<_>>(),
            vec![35, 50]
        );
        let (early, lag) = early_and_lag(&server, &client);
        assert!(early.is_empty());
        assert!(
            lag > MAX_LAG_KILLS,
            "lag {lag}: the gauge sat full that long"
        );
        assert!(
            unpaid(&server, &client).len() >= 4,
            "client {client:?} server {server:?}"
        );
    }

    /// The fix: the run starts at the EPL the client's analytics reported. The served
    /// floors and the server's kill score then follow the client's own number, as
    /// retail's did, and every rung the client reaches is paid within a few kills —
    /// for level 9 and level 20, from floor 1 and from below and at the EPL, for gear
    /// below, at and above the estimate.
    #[test]
    fn low_level_runs_at_the_reported_epl_pay_every_rung_on_time() {
        let pools = real_job_pools();
        for level in [9u32, 20] {
            let estimate = initial_player_level(&pools, level);
            for reported in [estimate - 6, estimate - 3, estimate, estimate + 4] {
                let ipl = run_initial_player_level(estimate, Some(reported));
                assert_eq!(ipl, reported);
                for start in [1, 5, 10, ipl.saturating_sub(4).max(1), ipl] {
                    let floors = served_run(ipl, start, 14, MIXED_KILLS);
                    let server = replay_with(ipl, true, &floors);
                    let client = client_gauge(reported, &floors);
                    let (early, lag) = early_and_lag(&server, &client);
                    let case = format!(
                        "level {level}, EPL {reported}, start {start}: server {server:?} client {client:?}"
                    );
                    assert!(early.is_empty(), "paid ahead {early:?} -- {case}");
                    assert_eq!(lag, 0, "lag {lag} -- {case}");
                    // At most the rung the client crossed on the last kills is still due.
                    assert!(unpaid(&server, &client).len() <= 1, "{case}");
                }
            }
        }
    }

    /// The deep end must not move (#468 broke it): a level-100 character from floor 149
    /// at any reported EPL in the band still pays every rung on the client's kill —
    /// every floor is difficulty 100, the flat tail, for both.
    #[test]
    fn a_level_100_run_from_floor_149_at_a_reported_epl_pays_on_the_clients_kill() {
        let estimate = initial_player_level(&real_job_pools(), 100);
        for reported in [70, 77, 84, 90, 100] {
            let ipl = run_initial_player_level(estimate, Some(reported));
            assert_eq!(ipl, reported);
            let floors = level_100_run_from_149(ipl);
            assert!(floors.iter().all(|f| f.2 == 100), "{floors:?}");
            let server = replay_with(ipl, true, &floors);
            assert_eq!(
                server,
                client_gauge(reported, &floors),
                "reported EPL {reported}"
            );
            if reported + 7 <= 100 {
                // Delta >= 7: the flat tail, 30 a kill, rungs 35..360 in twelve kills.
                assert_eq!(server.len(), 7, "reported EPL {reported}: {server:?}");
            }
        }
    }

    // ── #8: a rung paid after the client's gauge reached it is toasted twice ─────

    /// How many times the client toasts each rung's reward, by the client code:
    /// `NotifyLeavingCombat` -> `UpdateRewards` (RVA 0x1C8158C) appends the advertised
    /// reward to `_previousRewardsPendingUIConsumption` whenever the gauge is past the
    /// rung, and nothing clears that until a response carries `reward`;
    /// `NotifyOfPreviousRewards` (RVA 0x1C82A64) then shows one side notification per
    /// entry. One combat per kill (the replays here), so a rung the server pays `n`
    /// kills after the client reached it is toasted `n + 1` times.
    fn client_toasts(
        server: &[(usize, Vec<u32>)],
        client: &[(usize, Vec<u32>)],
    ) -> Vec<(u32, usize)> {
        client
            .iter()
            .flat_map(|(reached, rungs)| rungs.iter().map(move |rung| (*reached, *rung)))
            .filter_map(|(reached, rung)| {
                let paid = server.iter().find(|(_, paid)| paid.contains(&rung))?.0;
                Some((rung, paid.saturating_sub(reached) + 1))
            })
            .collect()
    }

    /// THE REPORT (#8, Михаил's video, 2026-10-20): a level-48 character whose client
    /// reports EPL 52 starts the Abyss at floor 52 — the floor the menu recommends —
    /// and every few rungs the reward is toasted twice ("+19 Quicksilver Ingot" x2),
    /// though it is paid once. Floors 52-59 are difficulty 52, 54, 56, 58, 62, ...: the
    /// near-level ramp of the kill-score table (10, 15, 24, 40, 30), where the margin
    /// booked each kill a step lower (10, 12, 19, 30) and the server paid rungs kills
    /// after the client's gauge reached them. Scored at the reported EPL, every rung is
    /// paid on the very kill the client reaches it, so it is toasted once.
    #[test]
    fn a_level_48_run_from_floor_52_toasts_every_rung_once() {
        let estimate = initial_player_level(&real_job_pools(), 48);
        let ipl = run_initial_player_level(estimate, Some(52));
        assert_eq!(ipl, 52);
        assert!(is_client_epl(Some(52), ipl));
        let floors = served_run(ipl, 52, 8, MIXED_KILLS);
        assert_eq!(
            floors.iter().map(|f| (f.0, f.2)).collect::<Vec<_>>()[..4],
            [(52, 52), (53, 54), (54, 56), (55, 58)],
            "the near-level ramp"
        );
        let client = client_gauge(52, &floors);
        assert!(
            client.len() >= 5,
            "the run climbs several rungs: {client:?}"
        );

        // NEGATIVE CONTROL: the margin the run used to be scored with toasts some rung
        // twice or more — the video.
        let trailing = replay_with(ipl, false, &floors);
        assert!(
            client_toasts(&trailing, &client)
                .iter()
                .any(|(_, toasts)| *toasts > 1),
            "the margin trails the client: server {trailing:?} client {client:?}"
        );

        let server = replay_with(ipl, true, &floors);
        assert_eq!(server, client, "every rung paid on the client's kill");
        assert!(
            client_toasts(&server, &client)
                .iter()
                .all(|(_, toasts)| *toasts == 1)
        );
    }

    /// Every character level, every reported EPL in the band around its estimate, and
    /// starts from floor 1 through the near-level ramp to the deep end (floor 149, where
    /// a level-100 run is difficulty 100 throughout — #468's regression floor): a run
    /// scored at the reported EPL pays each rung on exactly the kill the client's gauge
    /// reaches it. Never ahead (#312) and never behind (#8).
    #[test]
    fn runs_at_a_reported_epl_pay_every_rung_on_the_clients_kill_at_every_depth() {
        let pools = real_job_pools();
        for level in [9u32, 20, 48, 50, 66, 100] {
            let estimate = initial_player_level(&pools, level);
            for reported in [
                estimate.saturating_sub(6).max(1),
                estimate.saturating_sub(3).max(1),
                estimate,
                estimate + 1,
                estimate + 4,
            ] {
                let ipl = run_initial_player_level(estimate, Some(reported));
                assert!(is_client_epl(Some(reported), ipl));
                for start in [
                    1,
                    ipl.saturating_sub(10).max(1),
                    ipl.saturating_sub(3).max(1),
                    ipl,
                    ipl + 3,
                    149,
                ] {
                    for kills in [MIXED_KILLS, DEEP_FLOOR_KILLS] {
                        let floors = served_run(ipl, start, 10, kills);
                        let server = replay_with(ipl, true, &floors);
                        let client = client_gauge(reported, &floors);
                        assert_eq!(
                            server, client,
                            "level {level}, EPL {reported}, start {start}"
                        );
                    }
                }
            }
        }
    }

    /// The client re-reads its EPL on every level load (`NotifyStart`, RVA 0x1C80170),
    /// so a level-up or gear change mid-run plus a reload moves its scoring off the
    /// `/start` value. A run started at reported EPL `r` whose client then scores at
    /// `r - 1` or `r + 1` — and whose session now reports that, or nothing (a relaunch)
    /// — must never be paid ahead (within the margin's one level, as for the estimate): [`reconcile_client_epl`] drops it onto the
    /// margin. NEGATIVE CONTROL: without that step, exact scoring at the stale EPL pays
    /// some rung before the client's gauge reaches it (#312's stall).
    #[test]
    fn a_client_whose_epl_drifts_mid_run_is_never_paid_ahead() {
        let pools = real_job_pools();
        let mut control_early = Vec::new();
        for level in [20u32, 48, 50, 66, 94, 100] {
            let reported = initial_player_level(&pools, level);
            for start in [
                reported.saturating_sub(3).max(1),
                reported,
                reported + 3,
                149,
            ] {
                for kills in [MIXED_KILLS, DEEP_FLOOR_KILLS] {
                    let floors = served_run(reported, start, 10, kills);
                    for drifted in [reported - 1, reported + 1] {
                        let client = client_gauge(drifted, &floors);
                        for session in [Some(drifted), None] {
                            let server = replay_reporting(reported, true, &floors, Some(session));
                            let (early, lag) = early_and_lag(&server, &client);
                            let case = format!(
                                "level {level}, start {start}, EPL {reported} -> {drifted}, session {session:?}"
                            );
                            assert!(early.is_empty(), "paid ahead {early:?} -- {case}");
                            assert!(lag <= MAX_LAG_KILLS, "lag {lag} -- {case}");
                        }
                        let stale = replay_with(reported, true, &floors);
                        let (early, _) = early_and_lag(&stale, &client);
                        if !early.is_empty() {
                            control_early.push((level, start, drifted, early));
                        }
                    }
                }
            }
        }
        assert!(
            !control_early.is_empty(),
            "the control must show that exact scoring at a stale EPL pays ahead"
        );
    }

    /// While the session keeps reporting the run's EPL, exact scoring stays on; the
    /// first different report (or none) turns it off, and it never comes back.
    #[test]
    fn exact_scoring_ends_for_good_on_the_first_different_report() {
        let mut run = run_from(&[(1, 52)], 52);
        run.client_epl_reported = true;
        reconcile_client_epl(&mut run, Some(52));
        assert!(run.client_epl_reported);
        reconcile_client_epl(&mut run, Some(53));
        assert!(!run.client_epl_reported);
        reconcile_client_epl(&mut run, Some(52));
        assert!(!run.client_epl_reported, "never turned back on");

        let mut relaunched = run_from(&[(1, 52)], 52);
        relaunched.client_epl_reported = true;
        reconcile_client_epl(&mut relaunched, None);
        assert!(
            !relaunched.client_epl_reported,
            "a relaunched client has not reported"
        );
    }

    /// A report outside the band is not the client's EPL: the run falls back to the
    /// estimate and keeps the never-ahead margin.
    #[test]
    fn an_out_of_band_report_keeps_the_margin() {
        let ipl = run_initial_player_level(22, Some(43));
        assert_eq!(ipl, 22);
        assert!(!is_client_epl(Some(43), ipl));
        assert!(!is_client_epl(None, ipl));
        // A run stored before #8 deserializes onto the margin.
        let mut legacy = serde_json::to_value(&run_from(&[(1, 22)], 22)).unwrap();
        assert!(
            legacy.get("clientEplReported").is_none(),
            "false is not stored"
        );
        legacy.as_object_mut().unwrap().remove("clientEplReported");
        let legacy: AbyssRun = serde_json::from_value(legacy).unwrap();
        assert!(!legacy.client_epl_reported);
        let mut reported = run_from(&[(1, 22)], 22);
        reported.client_epl_reported = true;
        assert_eq!(
            serde_json::to_value(&reported).unwrap()["clientEplReported"],
            true
        );
    }

    #[test]
    fn a_reported_epl_is_used_only_inside_the_band() {
        assert_eq!(run_initial_player_level(22, None), 22);
        assert_eq!(run_initial_player_level(22, Some(16)), 16);
        assert_eq!(run_initial_player_level(22, Some(2)), 2);
        assert_eq!(run_initial_player_level(22, Some(42)), 42);
        assert_eq!(run_initial_player_level(22, Some(43)), 22, "too far above");
        assert_eq!(
            run_initial_player_level(84, Some(1)),
            84,
            "a level-100 EPL of 1 is a lie"
        );
        assert_eq!(run_initial_player_level(84, Some(0)), 84);
    }
}

#[cfg(test)]
mod update_body_shape_tests {
    use super::*;

    /// THE regression. `durability` arrives as a JSON string.
    ///
    /// All 838 durability values in the captured corpus are strings —
    /// `"durability": "673.2878"` — and not one is a number. `f64` rejected
    /// them, and because serde fails the whole body that 400s the entire
    /// request, not just the field. Report #156: the first post-fight update a
    /// minute into the Abyss 400s, the client retries the same action forever,
    /// and the player sees "Network Not Reachable".
    #[test]
    fn a_string_durability_is_accepted() {
        let body: UpdateAbyssRequest = serde_json::from_value(serde_json::json!({
            "currentState": {"b64": ""},
            "actions": [{
                "type": "combat_completed",
                "time": 1787617384801u64,
                "items": [
                    {"id": "11111111-2222-4333-8444-555555555555", "durability": "673.2878"},
                    {"id": "66666666-7777-4888-8999-aaaaaaaaaaaa", "durability": "6.074898"}
                ]
            }]
        }))
        .expect("a captured combat_completed body must deserialize");
        let AbyssUpdateAction::CombatCompleted(action) = &body.actions[0] else {
            panic!("expected combat_completed, got {:?}", body.actions[0]);
        };
        assert_eq!(action.items.len(), 2);
        assert!((action.items[0].durability - 673.2878).abs() < 1e-9);
        assert!((action.items[1].durability - 6.074898).abs() < 1e-9);
    }

    /// The control: a NUMBER must still work. Swapping one wire type for the
    /// other would have passed the test above and broken every other client.
    #[test]
    fn a_numeric_durability_still_works() {
        let body: UpdateAbyssRequest = serde_json::from_value(serde_json::json!({
            "actions": [{
                "type": "combat_completed",
                "items": [{"id": "11111111-2222-4333-8444-555555555555", "durability": 42.5}]
            }]
        }))
        .expect("a numeric durability must still deserialize");
        let AbyssUpdateAction::CombatCompleted(action) = &body.actions[0] else {
            panic!("expected combat_completed");
        };
        assert!((action.items[0].durability - 42.5).abs() < 1e-9);
    }

    /// `gemsPayment` is a BOOL in all 14 captured revives, not a count. `u64`
    /// rejected every one, killing the whole update the same way.
    #[test]
    fn a_boolean_gems_payment_is_accepted() {
        let body: UpdateAbyssRequest = serde_json::from_value(serde_json::json!({
            "actions": [
                {"type": "revive", "gemsPayment": true,  "time": 1782858208727u64},
                {"type": "revive", "gemsPayment": false, "time": 1782858208728u64}
            ]
        }))
        .expect("a captured revive body must deserialize");
        assert_eq!(body.actions.len(), 2);
        assert!(matches!(body.actions[0], AbyssUpdateAction::Revive(_)));
    }

    /// Garbage must still be rejected — the field is permissive about the wire
    /// type, not about the value. Without this the deserializer could silently
    /// default and hide a real client change.
    #[test]
    fn a_non_numeric_durability_string_is_still_an_error() {
        let err = serde_json::from_value::<UpdateAbyssRequest>(serde_json::json!({
            "actions": [{
                "type": "combat_completed",
                "items": [{"id": "11111111-2222-4333-8444-555555555555", "durability": "banana"}]
            }]
        }));
        assert!(err.is_err(), "a non-numeric string must not be accepted");
    }

    /// One whole captured update body, every action type in it at once, with the
    /// exact key sets the corpus shows. This is what the handler really receives.
    #[test]
    fn a_full_captured_body_with_every_action_type_deserializes() {
        let body: UpdateAbyssRequest = serde_json::from_value(serde_json::json!({
            "currentState": {"b64": ""},
            "actions": [
                {"type": "enemy_killed", "spawnGroupId": "11111111-2222-4333-8444-555555555555",
                 "spawnerIndex": 3, "enemyIndex": 2, "xpReward": 214.0, "time": 1787617384801u64},
                {"type": "enemy_loot_collected", "spawnGroupId": "11111111-2222-4333-8444-555555555555",
                 "spawnerIndex": 0, "enemyIndex": 0, "loot": [], "time": 1787617384802u64},
                {"type": "combat_completed", "time": 1787617384803u64,
                 "items": [{"id": "66666666-7777-4888-8999-aaaaaaaaaaaa", "durability": "355.0"}]},
                {"type": "item_consumed", "itemTemplateId": "22222222-3333-4444-8555-666666666666",
                 "time": 1787617384804u64},
                {"type": "revive", "gemsPayment": true, "time": 1787617384805u64},
                {"type": "abyss_slice_completed", "time": 1787617384806u64}
            ]
        }))
        .expect("the full captured action set must deserialize");
        assert_eq!(body.actions.len(), 6);
        assert!(
            !body
                .actions
                .iter()
                .any(|a| matches!(a, AbyssUpdateAction::Unknown)),
            "no captured action may fall into Unknown: {:?}",
            body.actions
        );
    }
}

/// The retail shapes of `docs/client6-abyss-spec.md` (newblades-project, section 2.6,
/// fork divergences F1-F4 and F6), each at a low start and at a level-100 start from
/// floor 149 (spec trap 2: #468 fixed a level-9 run and broke level-100 ones).
#[cfg(test)]
mod retail_shape_tests {
    use super::*;
    use blades_lib::static_data::AbyssStaticData;
    use serde_json::json;
    use std::collections::BTreeSet;

    fn game_data() -> blades_lib::game_data::GameData {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../deploy/static/parsed.json");
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn static_abyss() -> AbyssStaticData {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../deploy/static/abyss.json");
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn level_100_ipl() -> u32 {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../deploy/static/job_pools.json");
        let pools: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        initial_player_level(&pools, 100)
    }

    /// A freshly started run as `/start` builds it: 150 slices from `start`.
    fn started(start: u32, ipl: u32, character_level: u32) -> AbyssRun {
        AbyssRun {
            slices: build_run_slices(&static_abyss(), 0x0835, start, ipl, &ALL_QUESTS),
            revive_count: 0,
            initial_player_level: ipl,
            character_level,
            seed: 0x0835,
            score: 0.0,
            algorithm_version: 1,
            version: 1,
            current_floor_index: 0,
            killed_enemies: Default::default(),
            collected_enemy_loot: Default::default(),
            granted_future_rewards: Default::default(),
            client_epl_reported: false,
            enemy_status: Default::default(),
        }
    }

    fn actions(v: Value) -> Vec<AbyssUpdateAction> {
        serde_json::from_value(v).unwrap()
    }

    /// One `/update` body, applied the way the handler applies it. Returns the loot.
    fn update(
        gd: &blades_lib::game_data::GameData,
        run: &mut AbyssRun,
        body: Value,
    ) -> Vec<RewardGrant> {
        let body = actions(body);
        let loot = collect_enemy_loot(gd, run, &body);
        apply_actions(&static_abyss(), run, &body);
        loot
    }

    fn completed() -> Value {
        json!({"type": "abyss_slice_completed", "time": 1})
    }

    /// The current floor's enemies, `(group, spawner, enemy, pays gold)`.
    fn enemies(
        gd: &blades_lib::game_data::GameData,
        run: &AbyssRun,
    ) -> Vec<(Uuid, usize, usize, bool)> {
        let generated = active_floor_generated_data(gd, run).expect("the floor's generated data");
        let mut out = Vec::new();
        for (group, spawners) in &generated.inner.enemy_generated_data {
            for (s, list) in spawners.iter().enumerate() {
                for (e, enemy) in list.iter().enumerate() {
                    out.push((
                        *group,
                        s,
                        e,
                        !enemy.merged_loot_table().currencies.is_empty(),
                    ));
                }
            }
        }
        out.sort();
        out
    }

    fn kill_of(group: Uuid, s: usize, e: usize, time: u64) -> Value {
        json!({"type": "enemy_killed", "spawnGroupId": group, "spawnerIndex": s,
               "enemyIndex": e, "xpReward": 0.0, "time": time})
    }

    fn loot_of(group: Uuid, s: usize, e: usize) -> Value {
        json!({"type": "enemy_loot_collected", "spawnGroupId": group, "spawnerIndex": s,
               "enemyIndex": e, "loot": {}, "time": 2})
    }

    fn keys(v: &Value) -> BTreeSet<String> {
        v.as_object().unwrap().keys().cloned().collect()
    }

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn current_without_a_run_is_retail_null() {
        // 435 of 457 retail answers: exactly `{"abyss": null}`.
        let body = serde_json::to_value(current_response(&game_data(), None, 50)).unwrap();
        assert_eq!(body, json!({"abyss": null}));
    }

    /// F1. Retail's live-run `/current` (22 of 22): 150 slices from position 0 with a
    /// completed prefix, `currentState: {b64: ""}`, `enemyStatus` once the current floor
    /// has a kill, and the CURRENT floor's `abyssDungeonGeneratedData` beside `abyss`.
    fn check_live_current(start: u32, ipl: u32, character_level: u32) {
        let gd = game_data();
        let mut run = started(start, ipl, character_level);
        update(&gd, &mut run, json!([completed()]));
        update(&gd, &mut run, json!([completed()]));
        assert_eq!(run.current_floor_index, 2);

        // Control: the current floor has no kill yet, so no `enemyStatus` (12 of 22).
        let before =
            serde_json::to_value(current_response(&gd, Some(&run), character_level.into()))
                .unwrap();
        assert_eq!(keys(&before), set(&["abyss", "abyssDungeonGeneratedData"]));
        assert!(
            before["abyss"].get("enemyStatus").is_none(),
            "no kill, no enemyStatus"
        );

        // Kill two enemies on the current floor and loot the first.
        let list = enemies(&gd, &run);
        assert!(list.len() >= 2, "floor {start}+2 has enemies: {list:?}");
        let (g0, s0, e0, _) = list[0];
        let (g1, s1, e1, _) = list[1];
        update(
            &gd,
            &mut run,
            json!([kill_of(g0, s0, e0, 1_717_000_000_001), loot_of(g0, s0, e0)]),
        );
        update(
            &gd,
            &mut run,
            json!([kill_of(g1, s1, e1, 1_717_000_000_002)]),
        );

        let body = serde_json::to_value(current_response(&gd, Some(&run), character_level.into()))
            .unwrap();
        println!("F1 /current start {start} ipl {ipl}: {}", {
            let mut short = body.clone();
            short["abyss"]["slices"] = json!(format!(
                "[{} slices]",
                body["abyss"]["slices"].as_array().unwrap().len()
            ));
            short["abyssDungeonGeneratedData"]["enemyGeneratedData"] = json!("{…}");
            short
        });
        assert_eq!(keys(&body), set(&["abyss", "abyssDungeonGeneratedData"]));
        let abyss = &body["abyss"];
        assert_eq!(
            keys(abyss),
            set(&[
                "slices",
                "reviveCount",
                "initialPlayerLevel",
                "seed",
                "score",
                "algorithmVersion",
                "version",
                "abyssFutureRewards",
                "currentState",
                "enemyStatus"
            ]),
        );
        assert_eq!(abyss["currentState"], json!({"b64": ""}));

        let slices = abyss["slices"].as_array().unwrap();
        assert_eq!(slices.len(), 150, "all 150 slices, never front-trimmed");
        for (i, slice) in slices.iter().enumerate() {
            assert_eq!(slice["sliceIndex"], json!(i), "sliceIndex = position");
            assert_eq!(slice["floorIndex"], json!(start as usize + i));
            assert_eq!(
                slice["completed"],
                json!(i < 2),
                "completed is a strict prefix"
            );
        }
        assert_eq!(
            slices[2]["enemyKilled"],
            json!(true),
            "the current floor has a kill"
        );

        // The generated data is the CURRENT floor's: retail's key set, and its enemy
        // level is `slices[completedCount].difficultyLevel` (21 of 22).
        let generated = &body["abyssDungeonGeneratedData"];
        assert_eq!(
            keys(generated),
            set(&[
                "questId",
                "enemyGeneratedData",
                "algorithmVersion",
                "version"
            ])
        );
        let level = slices[2]["difficultyLevel"].as_i64().unwrap();
        for spawners in generated["enemyGeneratedData"]
            .as_object()
            .unwrap()
            .values()
        {
            for enemy in spawners
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|l| l.as_array().unwrap())
            {
                assert_eq!(enemy["enemyLevel"].as_i64(), Some(level));
            }
        }
        assert!(
            generated["enemyGeneratedData"]
                .get(g0.to_string())
                .is_some(),
            "the floor the kills were on"
        );

        // `enemyStatus`: "<spawnGroupId>-<spawnerIndex>-<enemyIndex>" → the retail entry.
        let status = abyss["enemyStatus"].as_object().unwrap();
        assert_eq!(status.len(), 2);
        let first = &status[&format!("{g0}-{s0}-{e0}")];
        assert_eq!(
            keys(first),
            set(&["spawnGroupId", "xpReward", "killed", "time", "loot"])
        );
        assert_eq!(first["spawnGroupId"], json!(g0));
        assert_eq!(first["xpReward"], json!(0));
        assert_eq!(first["killed"], json!(true));
        assert_eq!(first["time"], json!(1_717_000_000_001u64));
        assert_eq!(first["loot"], json!({}), "a looted corpse is empty");
        let second = &status[&format!("{g1}-{s1}-{e1}")];
        assert_eq!(second["time"], json!(1_717_000_000_002u64));

        // The next floor starts without one.
        update(&gd, &mut run, json!([completed()]));
        let next = serde_json::to_value(current_response(&gd, Some(&run), character_level.into()))
            .unwrap();
        assert!(
            next["abyss"].get("enemyStatus").is_none(),
            "enemyStatus is the current floor's only"
        );
        assert_eq!(next["abyss"]["slices"].as_array().unwrap().len(), 150);
    }

    #[test]
    fn current_serves_a_live_run_in_retail_shape() {
        check_live_current(1, 10, 9);
    }

    #[test]
    fn current_serves_a_level_100_run_from_floor_149_in_retail_shape() {
        let ipl = level_100_ipl();
        check_live_current(149, ipl, 100);
    }

    /// A run stored before `enemy_status` existed still gets its current floor's kills
    /// back, rebuilt from `killed_enemies`.
    #[test]
    fn current_rebuilds_enemy_status_for_a_run_stored_before_it() {
        let gd = game_data();
        let mut run = started(1, 10, 9);
        let (g, s, e, _) = enemies(&gd, &run)[0];
        update(&gd, &mut run, json!([kill_of(g, s, e, 5)]));
        run.enemy_status.clear(); // what an old row deserializes to
        let body = serde_json::to_value(current_response(&gd, Some(&run), 9)).unwrap();
        let entry = &body["abyss"]["enemyStatus"][format!("{g}-{s}-{e}")];
        assert_eq!(entry["killed"], json!(true));
        assert_eq!(entry["time"], json!(0));
    }

    /// F2. `abyssDungeonGeneratedData` on `/update` iff the body has
    /// `abyss_slice_completed` (70 of 70; 0 of 637 without), and it is the floor the
    /// run moved to.
    fn check_generated_data_only_with_completion(start: u32, ipl: u32, character_level: u32) {
        let gd = game_data();
        let mut run = started(start, ipl, character_level);
        let (g, s, e, _) = enemies(&gd, &run)[0];

        let kill = actions(json!([kill_of(g, s, e, 1)]));
        collect_enemy_loot(&gd, &mut run, &kill);
        apply_actions(&static_abyss(), &mut run, &kill);
        assert!(
            update_generated_data(&gd, &run, &kill).is_none(),
            "a kill sends none"
        );
        let empty = actions(json!([]));
        assert!(
            update_generated_data(&gd, &run, &empty).is_none(),
            "the first, empty update sends none"
        );

        let body = actions(json!([completed()]));
        collect_enemy_loot(&gd, &mut run, &body);
        apply_actions(&static_abyss(), &mut run, &body);
        let sent = update_generated_data(&gd, &run, &body).expect("slice completed sends it");
        let wire = serde_json::to_value(&sent).unwrap();
        let level = i64::from(run.slices[1].difficulty_level);
        for spawners in wire["enemyGeneratedData"].as_object().unwrap().values() {
            for enemy in spawners
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|l| l.as_array().unwrap())
            {
                assert_eq!(
                    enemy["enemyLevel"].as_i64(),
                    Some(level),
                    "the next floor's"
                );
            }
        }
    }

    #[test]
    fn update_sends_generated_data_only_with_slice_completed() {
        check_generated_data_only_with_completion(1, 10, 9);
    }

    #[test]
    fn update_sends_generated_data_only_with_slice_completed_level_100_floor_149() {
        check_generated_data_only_with_completion(149, level_100_ipl(), 100);
    }

    /// F3. `wallet` after corpse gold: the captured retail pair is a loot body
    /// `{"loot":{"currencies":{gold:4}}}` answered with
    /// `"wallet":[{"currencyId":gold,"balance":656403}]`; the one loot body that took
    /// only a stackable had no wallet, nor did any body without loot.
    fn check_wallet_after_loot(start: u32, ipl: u32, character_level: u32) {
        let gd = game_data();
        let mut run = started(start, ipl, character_level);
        // Walk forward to a floor with a gold-paying enemy.
        let (g, s, e) = loop {
            if let Some(&(g, s, e, _)) = enemies(&gd, &run).iter().find(|x| x.3) {
                break (g, s, e);
            }
            assert!(
                run.current_floor_index < 20,
                "no gold-paying enemy in 20 floors"
            );
            update(&gd, &mut run, json!([completed()]));
        };
        let gold = Uuid::parse_str(GOLD_CURRENCY_UUID).unwrap();
        let mut wallet = CompleteWallet::default();
        wallet
            .0
            .insert(gold, blades_lib::user_data::WalletEntry { balance: 656403 });

        let kill = update(&gd, &mut run, json!([kill_of(g, s, e, 1)]));
        assert!(
            loot_wallet(&kill, &wallet).is_none(),
            "a kill alone sends no wallet"
        );

        let loot = update(&gd, &mut run, json!([loot_of(g, s, e)]));
        let sent = loot_wallet(&loot, &wallet).expect("gold loot sends the wallet");
        assert_eq!(
            serde_json::to_value(&sent).unwrap(),
            json!([{"currencyId": gold, "balance": 656403}]),
            "retail's wallet shape"
        );

        // Control: loot that paid no currency (retail: a stackable-only corpse).
        let stackable_only = RewardGrant {
            stackable_items: [(Uuid::nil(), 1)].into_iter().collect(),
            ..RewardGrant::default()
        };
        assert!(loot_wallet(&[stackable_only], &wallet).is_none());
        // A retried loot pays nothing, so it sends no wallet either.
        let again = update(&gd, &mut run, json!([loot_of(g, s, e)]));
        assert!(again.is_empty() && loot_wallet(&again, &wallet).is_none());
    }

    #[test]
    fn update_sends_the_wallet_after_gold_loot() {
        check_wallet_after_loot(1, 10, 9);
    }

    #[test]
    fn update_sends_the_wallet_after_gold_loot_level_100_floor_149() {
        check_wallet_after_loot(149, level_100_ipl(), 100);
    }

    /// One `/update` as the handler runs it: the replay check first, then the body.
    fn handled(
        gd: &blades_lib::game_data::GameData,
        run: &mut AbyssRun,
        body: Value,
    ) -> Result<Vec<RewardGrant>, BladeApiError> {
        refuse_replayed_actions(run, &actions(body.clone()))?;
        Ok(update(gd, run, body))
    }

    fn assert_refused(result: Result<Vec<RewardGrant>, BladeApiError>, code: u64, what: &str) {
        use actix_web::ResponseError;
        let error = result.expect_err(what);
        assert_eq!(error.status_code(), StatusCode::BAD_REQUEST, "{what}");
        assert_eq!(
            (error.service_id(), error.error_code()),
            (110, code),
            "{what}"
        );
    }

    /// F5. A replayed `enemy_killed` scores nothing: retail answered `110/200` and
    /// applied nothing. Control: the first kill of the same enemy scores, and a
    /// different enemy after the refusal still scores.
    fn check_replayed_kill(start: u32, ipl: u32, character_level: u32) {
        let gd = game_data();
        let mut run = started(start, ipl, character_level);
        let list = enemies(&gd, &run);
        assert!(list.len() >= 2, "floor {start} has enemies: {list:?}");
        let (g, s, e, _) = list[0];

        handled(&gd, &mut run, json!([kill_of(g, s, e, 1)])).expect("the first kill");
        let after_first = run.score;
        assert!(after_first > 0.0, "control: the first kill scores");

        let snapshot = serde_json::to_value(&run).unwrap();
        assert_refused(
            handled(&gd, &mut run, json!([kill_of(g, s, e, 2)])),
            ENEMY_SPAWN_GROUP_DOES_NOT_EXIST,
            "a replayed kill",
        );
        assert_eq!(run.score, after_first, "the replayed kill scores nothing");
        assert_eq!(
            serde_json::to_value(&run).unwrap(),
            snapshot,
            "a refused body changes nothing"
        );

        // A replay riding with legitimate actions refuses the whole body: the
        // floor does not advance on it either.
        assert_refused(
            handled(&gd, &mut run, json!([kill_of(g, s, e, 3), completed()])),
            ENEMY_SPAWN_GROUP_DOES_NOT_EXIST,
            "a replay with a completion",
        );
        assert_eq!(run.current_floor_index, 0);

        // Control: another enemy on the same floor still scores after a refusal.
        let (g1, s1, e1, _) = list[1];
        handled(&gd, &mut run, json!([kill_of(g1, s1, e1, 4)])).expect("another enemy");
        assert!(run.score > after_first, "control: a new kill scores");

        // The same enemy twice inside ONE body is a replay too.
        let mut fresh = started(start, ipl, character_level);
        assert_refused(
            handled(
                &gd,
                &mut fresh,
                json!([kill_of(g, s, e, 1), kill_of(g, s, e, 2)]),
            ),
            ENEMY_SPAWN_GROUP_DOES_NOT_EXIST,
            "a duplicate inside one body",
        );
        assert_eq!(fresh.score, 0.0);
    }

    #[test]
    fn a_replayed_kill_is_refused_and_scores_nothing() {
        check_replayed_kill(1, 10, 9);
    }

    #[test]
    fn a_replayed_kill_is_refused_and_scores_nothing_level_100_floor_149() {
        check_replayed_kill(149, level_100_ipl(), 100);
    }

    /// #939. A replayed `enemy_loot_collected` is answered 200 and pays nothing (retail
    /// answered `110/300`, which our client shows as "In the name of the Nine" mid-run).
    /// Control: the first loot of the corpse pays, in a body that also carries its kill.
    fn check_replayed_loot(start: u32, ipl: u32, character_level: u32) {
        let gd = game_data();
        let mut run = started(start, ipl, character_level);
        let (g, s, e) = loop {
            if let Some(&(g, s, e, _)) = enemies(&gd, &run).iter().find(|x| x.3) {
                break (g, s, e);
            }
            assert!(run.current_floor_index < 20, "no paying enemy in 20 floors");
            handled(&gd, &mut run, json!([completed()])).expect("a completion");
        };

        let paid = handled(
            &gd,
            &mut run,
            json!([kill_of(g, s, e, 1), loot_of(g, s, e)]),
        )
        .expect("kill and loot in one body is not a replay");
        assert_eq!(paid.len(), 1, "control: the first loot pays");
        assert!(!paid[0].currencies.is_empty());
        let score = run.score;

        let snapshot = serde_json::to_value(&run).unwrap();
        let again = handled(&gd, &mut run, json!([loot_of(g, s, e)]))
            .expect("a replayed loot is answered, not refused");
        assert!(again.is_empty(), "a replayed loot pays nothing");
        assert_eq!(serde_json::to_value(&run).unwrap(), snapshot, "and changes nothing");
        assert_eq!(run.score, score);

        // The same corpse twice inside ONE body pays once.
        let mut fresh = started(start, ipl, character_level);
        fresh.current_floor_index = run.current_floor_index;
        let once = handled(
            &gd,
            &mut fresh,
            json!([kill_of(g, s, e, 1), loot_of(g, s, e), loot_of(g, s, e)]),
        )
        .expect("a duplicate loot inside one body is answered");
        assert_eq!(once.len(), 1, "the corpse pays once");

        // A replayed loot riding with legitimate actions does not hold them back:
        // another enemy's kill still scores and the floor still advances.
        let floor = run.current_floor_index;
        let other = enemies(&gd, &run)
            .into_iter()
            .find(|x| (x.0, x.1, x.2) != (g, s, e));
        let mut body = vec![loot_of(g, s, e)];
        if let Some((g1, s1, e1, _)) = other {
            body.push(kill_of(g1, s1, e1, 5));
        }
        body.push(completed());
        let rest = handled(&gd, &mut run, Value::Array(body)).expect("answered");
        assert!(rest.is_empty(), "the replayed loot still pays nothing");
        if other.is_some() {
            assert!(run.score > score, "control: the new kill scores");
        }
        assert_eq!(run.current_floor_index, floor + 1, "the floor advances");

        // Retail's reboot case: kill and loot replayed together; the kill is met
        // first and still refuses the whole body (`110/200`).
        let mut replay = fresh;
        let snapshot = serde_json::to_value(&replay).unwrap();
        assert_refused(
            handled(
                &gd,
                &mut replay,
                json!([kill_of(g, s, e, 2), loot_of(g, s, e)]),
            ),
            ENEMY_SPAWN_GROUP_DOES_NOT_EXIST,
            "a replayed kill and loot",
        );
        assert_eq!(serde_json::to_value(&replay).unwrap(), snapshot);

        // Loot of a corpse never killed is not a replay: accepted, pays nothing.
        let mut unearned = started(start, ipl, character_level);
        unearned.current_floor_index = floor;
        assert!(
            handled(&gd, &mut unearned, json!([loot_of(g, s, e)]))
                .expect("not a replay")
                .is_empty()
        );
    }

    #[test]
    fn a_replayed_loot_is_answered_and_pays_nothing() {
        check_replayed_loot(1, 10, 9);
    }

    #[test]
    fn a_replayed_loot_is_answered_and_pays_nothing_level_100_floor_149() {
        check_replayed_loot(149, level_100_ipl(), 100);
    }

    /// The kill key carries the floor: the same spawner identity on the next floor is
    /// a new enemy, not a replay.
    #[test]
    fn the_same_identity_on_another_floor_is_not_a_replay() {
        let gd = game_data();
        let mut run = started(1, 10, 9);
        let (g, s, e, _) = enemies(&gd, &run)[0];
        handled(&gd, &mut run, json!([kill_of(g, s, e, 1)])).unwrap();
        let mut moved = run.clone();
        handled(&gd, &mut moved, json!([completed()])).unwrap();
        assert!(refuse_replayed_actions(&moved, &actions(json!([kill_of(g, s, e, 2)]))).is_ok());
        assert!(refuse_replayed_actions(&run, &actions(json!([kill_of(g, s, e, 2)]))).is_err());
    }

    /// F4. `/end`'s wallet only when the reward paid a currency (15 of 18; the three
    /// without paid none — e.g. the captured start-15 run that ended with `reward: {}`).
    #[test]
    fn end_sends_the_wallet_only_with_gold() {
        let gold = Uuid::parse_str(GOLD_CURRENCY_UUID).unwrap();
        let wallet = CompleteWallet::default();
        assert!(end_wallet(&RewardGrant::default(), &wallet).is_none());
        let stackables = RewardGrant {
            stackable_items: [(Uuid::nil(), 4)].into_iter().collect(),
            ..RewardGrant::default()
        };
        assert!(end_wallet(&stackables, &wallet).is_none());
        let paid = RewardGrant {
            currencies: [(gold, 2923)].into_iter().collect(),
            ..RewardGrant::default()
        };
        assert!(end_wallet(&paid, &wallet).is_some());
    }

    fn entered(start: u32, ipl: u32, character_level: u32, floors: usize) -> AbyssRun {
        let gd = game_data();
        let mut run = started(start, ipl, character_level);
        for _ in 0..floors {
            update(&gd, &mut run, json!([completed()]));
        }
        run
    }

    /// F6. The record is `start + count(abyss_slice_completed) - 1` (18 of 18), never
    /// above 149 (highest retail record: 149, from a start at 90).
    #[test]
    fn the_record_is_the_highest_floor_entered() {
        // Captured: start 1, 15 floors entered → 15.
        assert_eq!(record_after_end(0, Some(&entered(1, 10, 9, 15))), 15);
        // A lower run never lowers it; no run, no change.
        assert_eq!(record_after_end(40, Some(&entered(1, 10, 9, 15))), 40);
        assert_eq!(record_after_end(40, None), 40);
        // Ending on the entrance (nothing entered) keeps it.
        assert_eq!(record_after_end(7, Some(&entered(1, 10, 9, 0))), 7);
    }

    #[test]
    fn the_record_caps_at_149_for_a_level_100_run_from_floor_149() {
        let ipl = level_100_ipl();
        let run = entered(149, ipl, 100, 12);
        let last = run.slices.iter().filter(|s| s.completed).last().unwrap();
        assert_eq!(
            last.floor_index, 160,
            "control: the run did go past the top"
        );
        assert_eq!(record_after_end(0, Some(&run)), 149);
        assert_eq!(record_after_end(149, Some(&run)), 149);
        // Captured: a start at 90 recorded 149.
        assert_eq!(record_after_end(0, Some(&entered(90, ipl, 100, 70))), 149);
        assert_eq!(record_after_end(0, Some(&entered(90, ipl, 100, 60))), 149);
        assert_eq!(record_after_end(0, Some(&entered(90, ipl, 100, 59))), 148);
    }

    // ── Revives the player cannot pay for (client6 PR #842) ──────────────────

    const SCROLL: Uuid = revive::REVIVE_SCROLL_TEMPLATE;

    fn holding(scrolls: u64, gems: u64) -> (CompleteWallet, CompleteInventory) {
        let mut inventory = CompleteInventory {
            backpack: Default::default(),
            loadout: Default::default(),
            treasury: Default::default(),
            overflow_treasury: Default::default(),
            backpack_version: 0,
            treasury_version: 0,
        };
        if scrolls > 0 {
            inventory.backpack.stackable_items.add(SCROLL, scrolls);
        }
        let mut wallet = CompleteWallet::default();
        wallet.credit(blades_lib::economy::GEMS, gems);
        (wallet, inventory)
    }

    fn revive_of(gems_payment: bool) -> Value {
        json!({"type": "revive", "gemsPayment": gems_payment, "time": 9})
    }

    /// One `/update` the way the handler runs it from the replay check through the
    /// revive charge to the run actions. On `Err` the handler saves nothing, so the
    /// caller's run, wallet and backpack are what persists — they must be untouched.
    fn paid_update(
        gd: &blades_lib::game_data::GameData,
        run: &mut AbyssRun,
        wallet: &mut CompleteWallet,
        inventory: &mut CompleteInventory,
        body: Value,
    ) -> Result<revive::RevivePaid, BladeApiError> {
        let body = actions(body);
        refuse_replayed_actions(run, &body)?;
        let mut scratch = run.clone();
        collect_enemy_loot(gd, &mut scratch, &body);
        let mut tracker = InventoryChangeTracker::default();
        let paid = pay_body_revives(&scratch, &body, wallet, inventory, &mut tracker)?;
        apply_actions(&static_abyss(), &mut scratch, &body);
        *run = scratch;
        Ok(paid)
    }

    fn assert_revive_refused(
        result: Result<revive::RevivePaid, BladeApiError>,
        envelope: (u64, u64),
        what: &str,
    ) {
        use actix_web::ResponseError;
        let error = result.expect_err(what);
        assert_eq!(error.status_code(), StatusCode::BAD_REQUEST, "{what}");
        assert_eq!((error.service_id(), error.error_code()), envelope, "{what}");
    }

    /// Retail's ladder is 1, 2, 4, 4… scrolls. Control: seven scrolls pay three
    /// revives exactly. Then short: the fourth (4 scrolls, none left) without gems
    /// is refused — nothing charged, `reviveCount` stays 3, and a kill riding in the
    /// same body does not score. With `gemsPayment: true` the four missing scrolls
    /// cost 100 gems; with 99 gems that is refused too.
    fn check_revive_cost(start: u32, ipl: u32, character_level: u32) {
        let gd = game_data();
        let mut run = started(start, ipl, character_level);
        let (mut wallet, mut inventory) = holding(7, 99);

        for (n, cost) in [1u64, 2, 4].into_iter().enumerate() {
            let before = inventory.backpack.stackable_items.count(SCROLL);
            let paid = paid_update(
                &gd,
                &mut run,
                &mut wallet,
                &mut inventory,
                json!([revive_of(false)]),
            )
            .expect("an affordable revive");
            assert_eq!(paid.scrolls, cost, "revive {} costs {cost}", n + 1);
            assert_eq!(
                inventory.backpack.stackable_items.count(SCROLL),
                before - cost
            );
            assert_eq!(run.revive_count, n as u32 + 1);
        }
        assert_eq!(inventory.backpack.stackable_items.count(SCROLL), 0);
        assert_eq!(wallet.balance(blades_lib::economy::GEMS), 99);

        let (g, s, e, _) = enemies(&gd, &run)[0];
        let run_before = serde_json::to_value(&run).unwrap();
        let inventory_before = serde_json::to_value(&inventory).unwrap();
        assert_revive_refused(
            paid_update(
                &gd,
                &mut run,
                &mut wallet,
                &mut inventory,
                json!([kill_of(g, s, e, 1), revive_of(false)]),
            ),
            (112, 102),
            "a revive with no scrolls and no gems offered",
        );
        assert_eq!(
            serde_json::to_value(&run).unwrap(),
            run_before,
            "refused: reviveCount and score unchanged"
        );
        assert_eq!(serde_json::to_value(&inventory).unwrap(), inventory_before);

        assert_revive_refused(
            paid_update(
                &gd,
                &mut run,
                &mut wallet,
                &mut inventory,
                json!([revive_of(true)]),
            ),
            (6, 101),
            "four missing scrolls cost 100 gems; 99 held",
        );
        assert_eq!(run.revive_count, 3);
        assert_eq!(wallet.balance(blades_lib::economy::GEMS), 99);

        // Control: one more gem and the same revive goes through, in gems.
        wallet.credit(blades_lib::economy::GEMS, 1);
        let paid = paid_update(
            &gd,
            &mut run,
            &mut wallet,
            &mut inventory,
            json!([revive_of(true)]),
        )
        .expect("100 gems buy the four missing scrolls");
        assert_eq!(
            paid,
            revive::RevivePaid {
                scrolls: 0,
                gems: 100
            }
        );
        assert_eq!(wallet.balance(blades_lib::economy::GEMS), 0);
        assert_eq!(run.revive_count, 4);
    }

    #[test]
    fn a_revive_short_of_scrolls_is_refused_and_counts_nothing() {
        check_revive_cost(1, 10, 9);
    }

    #[test]
    fn a_revive_short_of_scrolls_is_refused_and_counts_nothing_level_100_floor_149() {
        check_revive_cost(149, level_100_ipl(), 100);
    }

    /// Two revives in one body price two rungs and are paid together or not at all.
    #[test]
    fn two_revives_in_one_body_are_all_or_nothing() {
        let gd = game_data();
        let mut run = started(149, level_100_ipl(), 100);
        let (mut wallet, mut inventory) = holding(2, 0);
        assert_revive_refused(
            paid_update(
                &gd,
                &mut run,
                &mut wallet,
                &mut inventory,
                json!([revive_of(false), revive_of(false)]),
            ),
            (112, 102),
            "1 + 2 scrolls, 2 held",
        );
        assert_eq!(inventory.backpack.stackable_items.count(SCROLL), 2);
        assert_eq!(run.revive_count, 0);

        inventory.backpack.stackable_items.add(SCROLL, 1);
        let paid = paid_update(
            &gd,
            &mut run,
            &mut wallet,
            &mut inventory,
            json!([revive_of(false), revive_of(false)]),
        )
        .expect("three scrolls pay rungs 1 and 2");
        assert_eq!(paid.scrolls, 3);
        assert_eq!(run.revive_count, 2);
        assert_eq!(inventory.backpack.stackable_items.count(SCROLL), 0);
    }

    /// The eleventh revive is refused with `110_1001 REACHED_MAX_REVIVES` even when
    /// it could be paid; the tenth (control) is not.
    #[test]
    fn the_eleventh_revive_is_refused() {
        let gd = game_data();
        let mut run = started(1, 10, 9);
        run.revive_count = 9;
        let (mut wallet, mut inventory) = holding(100, 1000);
        paid_update(
            &gd,
            &mut run,
            &mut wallet,
            &mut inventory,
            json!([revive_of(false)]),
        )
        .expect("the tenth revive");
        assert_eq!(run.revive_count, 10);
        assert_revive_refused(
            paid_update(
                &gd,
                &mut run,
                &mut wallet,
                &mut inventory,
                json!([revive_of(false)]),
            ),
            (110, 1001),
            "the eleventh revive",
        );
        assert_eq!(run.revive_count, 10);
        assert_eq!(inventory.backpack.stackable_items.count(SCROLL), 96);
    }
}

#[cfg(test)]
mod artifact_chance_tests {
    //! HauDrauf's artifact chance (moderator board item 30, from #724): every 10
    //! Abyss floors at or above 100 a character completes, over all runs.
    use super::*;
    use blades_lib::features::gift_capacity::DeferredGiftGear;
    use blades_lib::features::store_bundles::artifacts_retired_below;
    use blades_lib::static_data::AbyssStaticData;
    use serde_json::json;

    fn static_abyss() -> AbyssStaticData {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../deploy/static/abyss.json");
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn level_100_ipl() -> u32 {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../deploy/static/job_pools.json");
        let pools: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        initial_player_level(&pools, 100)
    }

    fn started(statics: &AbyssStaticData, start: u32, run_seed: i64) -> AbyssRun {
        let ipl = level_100_ipl();
        AbyssRun {
            slices: build_run_slices(statics, run_seed, start, ipl, &ALL_QUESTS),
            revive_count: 0,
            initial_player_level: ipl,
            character_level: 100,
            seed: run_seed,
            score: 0.0,
            algorithm_version: 1,
            version: 1,
            current_floor_index: 0,
            killed_enemies: Default::default(),
            collected_enemy_loot: Default::default(),
            granted_future_rewards: Default::default(),
            client_epl_reported: false,
            enemy_status: Default::default(),
        }
    }

    /// A character: its economy plus the server-state counters the rule keeps.
    #[derive(Clone)]
    struct Player {
        seed: i64,
        wallet: CompleteWallet,
        inventory: CompleteInventory,
        character: blades_lib::user_data::CompleteCharacter,
        deferred: Vec<DeferredGiftGear>,
        floors: u64,
        rolled: u64,
    }

    fn player(seed: i64, level: u32) -> Player {
        let mut character = blades_lib::user_data::CompleteCharacter::default();
        character.level = level as _;
        Player {
            seed,
            wallet: CompleteWallet::default(),
            inventory: CompleteInventory {
                backpack: Default::default(),
                loadout: Default::default(),
                treasury: Default::default(),
                overflow_treasury: Default::default(),
                backpack_version: 0,
                treasury_version: 0,
            },
            character,
            deferred: Vec::new(),
            floors: 0,
            rolled: 0,
        }
    }

    /// Outside the New Year window: a level-0 backpack holds 40, 95 % is 38.
    const NOT_NEW_YEAR: i64 = 1_700_000_000;

    /// One `/update` carrying one `abyss_slice_completed`, through the artifact
    /// step, in the handler's order. Returns what was won and what landed.
    fn complete_floor(
        statics: &AbyssStaticData,
        run: &mut AbyssRun,
        p: &mut Player,
    ) -> (Vec<Uuid>, RewardGrant) {
        let body: Vec<AbyssUpdateAction> =
            serde_json::from_value(json!([{"type": "abyss_slice_completed", "time": 1}])).unwrap();
        let before = floors_from_100_completed(run);
        apply_actions(statics, run, &body);
        p.floors += floors_from_100_completed(run).saturating_sub(before);
        let held = artifact_chance_held(&p.inventory, &HashSet::new(), &p.deferred);
        let won = roll_abyss_artifacts(
            p.seed,
            p.floors,
            &mut p.rolled,
            u64::from(p.character.level),
            &held,
        );
        let mut tracker = InventoryChangeTracker::default();
        let paid = pay_abyss_artifacts(
            &won,
            &mut p.wallet,
            &mut p.inventory,
            &mut p.character,
            &mut p.deferred,
            NOT_NEW_YEAR,
            &mut tracker,
        );
        (won, paid)
    }

    fn last_completed_floor(run: &AbyssRun) -> u32 {
        run.slices
            .iter()
            .filter(|s| s.completed)
            .last()
            .unwrap()
            .floor_index
    }

    /// A one-floor run at 149: the "replay floor 149" pattern.
    fn single_floor_run(statics: &AbyssStaticData, run_seed: i64) -> AbyssRun {
        let mut run = started(statics, 149, run_seed);
        run.slices.truncate(1);
        run
    }

    /// A character seed whose first milestone hits (found by search, so the hit
    /// tests below are not vacuous), and one whose first milestone misses.
    fn seed_hitting_first_milestone() -> i64 {
        (1..10_000i64)
            .find(|&s| artifact_roll(s, 1) % 100 < ARTIFACT_CHANCE_PERCENT)
            .unwrap()
    }

    fn seed_missing_first_milestone() -> i64 {
        (1..10_000i64)
            .find(|&s| artifact_roll(s, 1) % 100 >= ARTIFACT_CHANCE_PERCENT)
            .unwrap()
    }

    /// Floor 100 counts ("at or above 100"): a run from 90 rolls on completing
    /// 109 (its 10th floor from 100) and 119; floors below 100 count nothing.
    #[test]
    fn a_run_from_90_counts_from_floor_100() {
        let statics = static_abyss();
        let mut run = started(&statics, 90, 7);
        let mut p = player(seed_hitting_first_milestone(), 100);
        let mut rolled_on = Vec::new();
        for _ in 0..40 {
            let before = p.rolled;
            complete_floor(&statics, &mut run, &mut p);
            if p.rolled > before {
                rolled_on.push(last_completed_floor(&run));
            }
        }
        assert_eq!(
            last_completed_floor(&run),
            129,
            "control: the run passed 100"
        );
        assert_eq!(p.floors, 30);
        assert_eq!(rolled_on, vec![109, 119, 129]);
    }

    /// The count carries over between runs: 6 floors in one run from 149 and 4
    /// in the next make the first roll, on the second run's 4th floor.
    #[test]
    fn the_count_is_cumulative_across_runs() {
        let statics = static_abyss();
        let mut p = player(seed_hitting_first_milestone(), 100);
        let mut first = started(&statics, 149, 11);
        for _ in 0..6 {
            let (won, _) = complete_floor(&statics, &mut first, &mut p);
            assert!(won.is_empty());
        }
        assert_eq!((p.floors, p.rolled), (6, 0));
        // `/end`, then a new run: the character's counter stays.
        let mut second = started(&statics, 149, 12);
        for n in 1..=4 {
            let (won, paid) = complete_floor(&statics, &mut second, &mut p);
            if n < 4 {
                assert!(won.is_empty());
            } else {
                assert_eq!(
                    won.len(),
                    1,
                    "the 10th floor overall rolls (and this seed hits)"
                );
                assert_eq!(paid.items.len(), 1);
                assert!(artifacts_retired_below(100).contains(&won[0]));
                assert!(p.inventory.item_templates().contains(&won[0]));
            }
        }
        assert_eq!((p.floors, p.rolled), (10, 1));
    }

    /// Board item 30's case: replaying floor 149. Ten single-floor runs roll
    /// once, on the tenth; 610 completions are 61 rolls.
    #[test]
    fn ten_single_floor_runs_at_149_roll_once_and_610_roll_61_times() {
        let statics = static_abyss();
        let mut p = player(seed_hitting_first_milestone(), 100);
        for i in 0..10 {
            let mut run = single_floor_run(&statics, i);
            let before = p.rolled;
            let (won, _) = complete_floor(&statics, &mut run, &mut p);
            assert_eq!(p.rolled - before, u64::from(i == 9));
            assert_eq!(won.len(), usize::from(i == 9));
        }
        assert_eq!((p.floors, p.rolled), (10, 1));

        let mut q = player(424_242, 100);
        let mut won_total = Vec::new();
        for i in 0..610 {
            let mut run = single_floor_run(&statics, i);
            won_total.extend(complete_floor(&statics, &mut run, &mut q).0);
        }
        assert_eq!((q.floors, q.rolled), (610, 61));
        // ~18 hits expected over 61 rolls; at most the 16 of the pool land, once each.
        assert!(!won_total.is_empty() && won_total.len() <= 16);
        let unique: HashSet<_> = won_total.iter().collect();
        assert_eq!(unique.len(), won_total.len());
    }

    /// A replayed floor completion is not counted twice: the slice is already
    /// completed. Replaying the artifact step on the saved state pays nothing,
    /// and a retry from the pre-request state draws the same artifact; a miss
    /// stays a miss.
    #[test]
    fn a_replayed_completion_counts_once_pays_once_and_cannot_reroll() {
        let statics = static_abyss();
        let mut p = player(seed_hitting_first_milestone(), 100);
        p.floors = 9;
        let mut run = single_floor_run(&statics, 1);
        let saved = (run.clone(), p.clone());

        let (won, paid) = complete_floor(&statics, &mut run, &mut p);
        assert_eq!((p.floors, p.rolled), (10, 1));
        assert_eq!((won.len(), paid.items.len()), (1, 1));
        let backpack = p.inventory.backpack.items.0.len();

        // The client re-sends the same completion: nothing counted, nothing paid.
        let (again, paid_again) = complete_floor(&statics, &mut run, &mut p);
        assert_eq!((p.floors, p.rolled), (10, 1));
        assert!(again.is_empty() && paid_again.items.is_empty());
        assert_eq!(p.inventory.backpack.items.0.len(), backpack);

        // A retry of the whole request from the saved state: the same artifact.
        let (mut retry_run, mut retry_p) = saved;
        assert_eq!(
            complete_floor(&statics, &mut retry_run, &mut retry_p).0,
            won
        );

        // A miss stays a miss on every retry.
        let mut m = player(seed_missing_first_milestone(), 100);
        m.floors = 9;
        for _ in 0..3 {
            let (mut r, mut mp) = (single_floor_run(&statics, 1), m.clone());
            assert!(complete_floor(&statics, &mut r, &mut mp).0.is_empty());
            assert_eq!(mp.rolled, 1);
        }
    }

    /// Artifacts are unique (#705): a held one is never drawn; when the whole
    /// pool is held — owed deferred gear included — a hit pays nothing, and the
    /// milestone is spent.
    #[test]
    fn held_artifacts_are_skipped_and_a_full_collection_pays_nothing() {
        let pool = artifacts_retired_below(100);
        let seed = seed_hitting_first_milestone();
        let missing = pool[5];
        let held: HashSet<Uuid> = pool.iter().copied().filter(|t| *t != missing).collect();
        let mut rolled = 0;
        assert_eq!(
            roll_abyss_artifacts(seed, 10, &mut rolled, 100, &held),
            vec![missing]
        );

        let all: HashSet<Uuid> = pool.iter().copied().collect();
        let mut rolled = 0;
        assert!(roll_abyss_artifacts(seed, 10, &mut rolled, 100, &all).is_empty());
        assert_eq!(rolled, 1);

        let mut p = player(seed, 100);
        p.floors = 9;
        p.deferred = pool
            .iter()
            .map(|t| DeferredGiftGear {
                gift_id: ABYSS_ARTIFACT_GIFT_ID,
                item_template_id: *t,
                quantity: 1,
                arcane_tier: None,
                enchanting: Vec::new(),
                payable_from_secs: 0,
            })
            .collect();
        let statics = static_abyss();
        assert!(
            complete_floor(&statics, &mut single_floor_run(&statics, 1), &mut p)
                .0
                .is_empty()
        );
    }

    /// The pool follows the rule's "from level 45": below 50 the 13 of tiers 2-6.
    #[test]
    fn below_level_50_the_pool_is_the_level_45_list() {
        let seed = seed_hitting_first_milestone();
        let at_45 = artifacts_retired_below(45);
        for level in [20u64, 45, 49] {
            let mut rolled = 0;
            let won = roll_abyss_artifacts(seed, 10, &mut rolled, level, &HashSet::new());
            assert_eq!(won.len(), 1);
            assert!(at_45.contains(&won[0]), "level {level}");
        }
    }

    /// A full backpack: the artifact is filed as deferred gear (#499), not pushed
    /// over the limit, and not echoed as landed.
    #[test]
    fn a_full_backpack_defers_the_artifact() {
        let statics = static_abyss();
        let mut p = player(seed_hitting_first_milestone(), 100);
        p.floors = 9;
        let filler = blades_lib::features::store_bundles::artifact_reward_item(
            artifacts_retired_below(100)[0],
        )
        .unwrap();
        for _ in 0..38 {
            let mut item = filler.clone();
            item.item_template_id = Uuid::new_v4();
            p.inventory.backpack.items.0.insert(Uuid::new_v4(), item);
        }
        let (won, paid) = complete_floor(&statics, &mut single_floor_run(&statics, 1), &mut p);
        assert_eq!(won.len(), 1);
        assert!(paid.items.is_empty());
        assert_eq!(p.inventory.backpack.items.0.len(), 38);
        assert_eq!(p.deferred.len(), 1);
        assert_eq!(p.deferred[0].item_template_id, won[0]);
        assert_eq!(p.deferred[0].gift_id, ABYSS_ARTIFACT_GIFT_ID);
        assert!(merge_reward_items(None, paid).is_none());
    }

    /// 30 %: the hit rate over many characters' milestones.
    #[test]
    fn the_chance_is_30_percent() {
        let n = 20_000u64;
        let hits = (0..n)
            .filter(|i| artifact_roll(*i as i64 * 7919, 1 + i % 61) % 100 < 30)
            .count() as f64;
        let rate = hits / n as f64;
        assert!((0.28..0.32).contains(&rate), "rate {rate}");
    }

    /// The rung reward and the artifact share one `reward`.
    #[test]
    fn the_artifact_joins_a_rung_reward() {
        let rung = RewardGrant {
            stackable_items: [(Uuid::from_u128(1), 3)].into_iter().collect(),
            ..RewardGrant::default()
        };
        let artifact = RewardGrant {
            items: vec![blades_lib::economy::RewardItem {
                id: Uuid::from_u128(2),
                item: blades_lib::features::store_bundles::artifact_reward_item(
                    artifacts_retired_below(100)[0],
                )
                .unwrap(),
            }],
            ..RewardGrant::default()
        };
        let merged = merge_reward_items(Some(rung), artifact.clone()).unwrap();
        assert_eq!(merged.items.len(), 1);
        assert_eq!(merged.stackable_items.len(), 1);
        assert_eq!(merge_reward_items(None, artifact).unwrap().items.len(), 1);
    }
}
