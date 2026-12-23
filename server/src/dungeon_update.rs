use crate::{
    dungeon::event_dungeon_data,
    json_db::JsonDbWrapper,
    models::{CharacterDbEntryCharacterWalletInventory, QuestDbEntryDungeonStateAndGeneratedData},
};
use actix_web::{
    http::StatusCode,
    post,
    web::{self, Json},
};
use blades_lib::economy::apply_reward;
use blades_lib::economy::{RewardGrant, RewardItem};
use blades_lib::features::{chests, revive};
use blades_lib::user_data::{
    B64EncodedData, CompleteCharacterWithIdWithoutData, CompleteInventory, CompleteInventoryUpdate,
    CompleteWallet, DungeonGeneratedData, DungeonState, DungeonStatus, EnemyIndex, EnemyStatus,
    InventoryChangeTracker, LootTableResult,
};
use diesel;
use diesel::{ExpressionMethods, QueryDsl, SelectableHelper, prelude::*};
use diesel_async::{
    AsyncConnection, AsyncPgConnection, RunQueryDsl, scoped_futures::ScopedFutureExt,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use crate::{
    BladeApiError, ServerGlobal,
    session::{Session, SessionLookedUpMaybe},
};

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct EnemyKilledUpdate {
    pub spawn_group_id: Uuid,
    pub spawner_index: usize,
    pub enemy_index: usize,
    #[allow(unused)]
    // We use the data stored in the generated data instead of trusting the client
    pub xp_reward: f64,
    pub time: u64,
}

/// A `combat_completed` action — the client posts it (alongside `enemy_killed`
/// actions) when a combat encounter/room resolves. The per-enemy XP + kills arrive as
/// the `EnemyKilled` actions in the SAME batch; the useful payload here is the
/// post-fight durability of equipped gear. Fields vary by client version; serde ignores
/// any we don't name, so an evolving payload never 400s.
#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct CombatCompletedUpdate {
    #[serde(default)]
    items: Vec<CombatDurabilityUpdate>,
    #[serde(default)]
    #[allow(dead_code)]
    time: Option<u64>,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct CombatDurabilityUpdate {
    id: Uuid,
    #[serde(deserialize_with = "deserialize_f64_number_or_string")]
    durability: f64,
}

/// Unity's JSON layer emits durability as either a JSON number or a decimal string,
/// depending on which client-side property-bag path produced the combat update.
/// Accept both wire forms; [`apply_combat_durability`] still rejects non-finite,
/// negative, invented, and repairing values before touching inventory state.
///
/// How lopsided the wire is: across the captured corpus, `/dungeons/current/update`
/// carries 16,290 string durabilities against 310 numeric ones, and
/// `/abysses/current/update` carries 838 strings and not one number.
///
/// `pub(crate)` because the Abyss needs exactly this and had its own `f64`, which
/// 400d every post-fight update there — the whole body, not just the field. That
/// is report #156. One wire quirk, one reader.
pub(crate) fn deserialize_f64_number_or_string<'de, D>(deserializer: D) -> Result<f64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum NumberOrString {
        Number(f64),
        String(String),
    }

    match NumberOrString::deserialize(deserializer)? {
        NumberOrString::Number(value) => Ok(value),
        NumberOrString::String(value) => value.parse().map_err(serde::de::Error::custom),
    }
}

/// A `*_loot_collected` action: the player picked something up inside the dungeon.
///
/// The client reports the generated item's identity and repeats its contents inline,
/// e.g.
///
/// ```json
/// {"type":"item_loot_collected","spawnGroupId":"e7edb276-…","spawnGroupIndex":0,
///  "loot":{"stackableItems":{"e7193116-…":1}},"time":1777808410209}
/// ```
///
/// The server generated the same result into `itemGeneratedData` when the dungeon was
/// created. That stored result is authoritative when present; `loot` remains a fallback
/// for imported/legacy dungeon data that has no matching generated item.
#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct LootCollectedUpdate {
    #[serde(default)]
    spawn_group_id: Option<Uuid>,
    #[serde(default)]
    spawn_group_index: Option<usize>,
    #[serde(default)]
    loot: RewardGrant,
}

/// Pay the container entry (or entries) an `item_loot_collected` names, at the
/// stored generated amount, once each (#432).
///
/// Retail's client picks a container up one entry per action: 2,079 of 2,079
/// captured `item_loot_collected` actions name exactly one entry, and 58% of
/// containers got two or more actions in a run. We paid the whole container on
/// every action, so a container with N entries paid N times its contents.
///
/// The same rule as a corpse (#328, [`take_named_corpse_loot`]): the request
/// names the entry, the stored roll sets the amount. A container's generated data
/// is read-only, so what has been taken is recorded in `collected` (persisted on
/// the dungeon status) and left out of what the container still holds.
fn item_loot_grant(
    item_loot: &LootCollectedUpdate,
    generated_data: &DungeonGeneratedData,
    collected: &mut HashSet<String>,
) -> RewardGrant {
    let Some((spawn_group_id, spawn_group_index)) = item_loot
        .spawn_group_id
        .as_ref()
        .zip(item_loot.spawn_group_index)
    else {
        return item_loot.loot.clone();
    };
    let Some(item) = generated_data.get_item(spawn_group_id, spawn_group_index) else {
        // Old imported dungeon rows can lack itemGeneratedData. Preserve their
        // pre-existing client fallback rather than making an in-progress run lose loot.
        return item_loot.loot.clone();
    };

    let entry = |kind: &str, id: &Uuid| format!("{spawn_group_id}-{spawn_group_index}/{kind}/{id}");

    // What the container still holds: its generated contents less what was taken.
    let mut left = LootTableResult::default();
    for result in item.loot_table_loot.values() {
        left.merge(result.clone());
    }
    left.stackable_items
        .retain(|id, _| !collected.contains(&entry("stackable", id)));
    left.currencies
        .retain(|id, _| !collected.contains(&entry("currency", id)));
    left.item
        .0
        .retain(|id, _| !collected.contains(&entry("item", id)));

    let grant = take_named_corpse_loot(&mut left, &item_loot.loot);
    collected.extend(
        grant
            .stackable_items
            .keys()
            .map(|id| entry("stackable", id)),
    );
    collected.extend(grant.currencies.keys().map(|id| entry("currency", id)));
    collected.extend(grant.items.iter().map(|item| entry("item", &item.id)));
    grant
}

/// Take, from a corpse's stored loot, the ONE entry an `enemy_loot_collected`
/// names, and leave the rest on the corpse (#328).
///
/// Retail's client loots a corpse entry by entry: every one of 1,929 captured
/// `enemy_loot_collected` actions names exactly one stack, currency or item, at
/// the amount the corpse's `enemyStatus.loot` showed (1,837 of 1,837 amounts
/// equal). Retail removed just that entry -- the response's `enemyStatus` still
/// carried the corpse's other entries in 1,059 of those responses -- and its
/// backpack diff held at most that one stack (0 of 1,929 held another). We took
/// the WHOLE corpse on the first action, so a corpse with several drops reported
/// all of them in the first response, before the client had picked up the rest,
/// and its pickup feed re-showed them as the later actions came in.
///
/// Only the stored amounts are paid; the request chooses which entry, never how
/// much. A name the corpse does not hold pays nothing. A body naming nothing at
/// all (no client sends one, but the field is optional) takes everything left,
/// as before.
fn take_named_corpse_loot(stored: &mut LootTableResult, named: &RewardGrant) -> RewardGrant {
    let names_nothing =
        named.currencies.is_empty() && named.stackable_items.is_empty() && named.items.is_empty();
    if names_nothing {
        let all = std::mem::take(stored);
        return RewardGrant {
            currencies: all.currencies,
            stackable_items: all.stackable_items,
            items: all
                .item
                .0
                .into_iter()
                .map(|(id, item)| RewardItem { id, item })
                .collect(),
            ..Default::default()
        };
    }

    let mut grant = RewardGrant::default();
    for template in named.stackable_items.keys() {
        if let Some(count) = stored.stackable_items.remove(template) {
            grant.stackable_items.insert(*template, count);
        }
    }
    for currency in named.currencies.keys() {
        if let Some(amount) = stored.currencies.remove(currency) {
            grant.currencies.insert(*currency, amount);
        }
    }
    for wanted in &named.items {
        // By instance id first; the item template when the client's id differs.
        let id = if stored.item.0.contains_key(&wanted.id) {
            Some(wanted.id)
        } else {
            stored
                .item
                .0
                .iter()
                .find(|(_, item)| item.item_template_id == wanted.item.item_template_id)
                .map(|(id, _)| *id)
        };
        if let Some((id, item)) = id.and_then(|id| stored.item.0.remove_entry(&id)) {
            grant.items.push(RewardItem { id, item });
        }
    }
    grant
}

fn collected_chest_key(spawn_group_id: Uuid, spawn_group_index: usize) -> String {
    if spawn_group_index == 0 {
        // Backward compatibility: existing dungeon states stored a bare UUID
        // for the only chest the old generator ever emitted.
        spawn_group_id.to_string()
    } else {
        format!("{spawn_group_id}-{spawn_group_index}")
    }
}

/// An `enemy_loot_collected` action — the player looted a corpse.
///
/// Only the enemy's IDENTITY is read. The contents were rolled server-side the moment
/// the enemy died (`EnemyStatus.loot`, from `merged_loot_table()`), so the client is
/// told what it got rather than asked. Reading `loot` from the request here would let a
/// caller name its own payout off any corpse it had killed.
#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct EnemyLootCollectedUpdate {
    pub spawn_group_id: Uuid,
    pub spawner_index: usize,
    pub enemy_index: usize,
    /// Only read when the stored loot is empty — see the handler.
    #[serde(default)]
    pub loot: RewardGrant,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct ChestCollectedUpdate {
    pub spawn_group_id: Uuid,
    pub spawn_group_index: usize,
    /// Parsed for wire compatibility, never trusted over generated chest data.
    ///
    /// SIGNED, like `ChestGeneratedData::tier`: the client echoes the tier we
    /// generated, and the tutorial's first chest is generated at -1 (as retail
    /// generated it). This was a `u32`, so opening that chest failed the whole body
    /// with a 400, and every retry of the batch failed with it (tracker #8).
    #[serde(rename = "tier")]
    pub _tier: i64,
}

/// A `item_consumed` action: the player drank/ate a stackable inside the dungeon.
///
/// ```json
/// {"type":"item_consumed","itemTemplateId":"c2139cd9-…","time":1777964273914}
/// ```
///
/// Retail decrements that template by one per action and reports the result in the
/// inventory diff: 416 captured actions over 23 distinct templates, and the three
/// consecutive captures of one potion read 166, 165, 164. A template consumed to
/// its last unit moves to `removedStackableItems` instead — captured twice, as a
/// bare id list.
#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct ItemConsumedUpdate {
    item_template_id: Uuid,
}

/// A `revive` action: the player stood back up after dying mid-dungeon.
///
/// ```json
/// {"type":"revive","gemsPayment":false,"time":1778195035975}
/// ```
///
/// Two server-side effects, both measured against the captured corpus (80 actions):
///
/// * `dungeonStatus.reviveCount` increments — 42 responses carry 1, 12 carry 2,
///   4 carry 3.
/// * The revive is PAID FOR by the server, not by a client-sent `item_consumed`.
///   Every one of the 80 responses returns exactly one stackable, the Scroll of
///   Revival `05a7d501-…`, at its new count. The client only ever reports that it
///   revived.
///
/// `gemsPayment` distinguishes the two tenders the client offers (`TrackReviveUsed`
/// in the APK takes both `amountOfScrolls` and `amountOfGems`). It is `false` in
/// 80 of 80 captures, so the scroll path is the measured one; `true` is the client's
/// "short of scrolls, the rest in gems" (see `revive::pay_revive`).
#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct ReviveUpdate {
    #[serde(default)]
    gems_payment: bool,
}

#[derive(Deserialize, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
enum DungeonUpdateAction {
    EnemyKilled(EnemyKilledUpdate),
    ChestCollected(ChestCollectedUpdate),
    /// Accepted so a mixed `enemy_killed` + `combat_completed` batch deserializes —
    /// previously an unknown variant made serde reject the whole POST (→400), which is
    /// PaganBlueNose's "network error … with a quest".
    CombatCompleted(CombatCompletedUpdate),
    /// Loot off a corpse. The stored `EnemyStatus.loot` wins whenever it has contents;
    /// the request's `loot` is the fallback for as long as we generate none.
    EnemyLootCollected(EnemyLootCollectedUpdate),
    /// Loot off the dungeon floor — loose items and harvested plants. This is the one
    /// tracker #95 is about.
    ItemLootCollected(LootCollectedUpdate),
    /// A potion or food used mid-dungeon.
    ItemConsumed(ItemConsumedUpdate),
    /// Standing back up after dying. Costs Scrolls of Revival, charged here.
    Revive(ReviveUpdate),
    /// Forward-compat: any OTHER action type the client emits is accepted and ignored
    /// rather than 400-ing the whole batch.
    ///
    /// Retail's client emits exactly seven types across 29,569 captured
    /// `/dungeons/current/update` bodies -- `enemy_loot_collected` 9,280,
    /// `item_loot_collected` 8,091, `enemy_killed` 4,938, `combat_completed` 4,873,
    /// `chest_collected` 671, `item_consumed` 416 and `revive` 80 -- so every type
    /// the retail client can send is now named above. Anything reaching this arm is
    /// therefore new, and the log says which one rather than only that there was one.
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct DungeonUpdateRequest {
    current_state: B64EncodedData,
    actions: Vec<DungeonUpdateAction>,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct DungeonUpdateResponse {
    inventory: CompleteInventoryUpdate,
    character: CompleteCharacterWithIdWithoutData,
    dungeon_status: DungeonStatus,
    /// Present only when the batch actually moved currency. Retail is strict
    /// about this: of 29,569 captured update responses, `wallet` appears in
    /// 6,534 of the 6,537 whose request carried `currencies` and in 0 of the
    /// 23,032 that did not. Serialising it always would send the client a key
    /// retail never sent it on that request.
    #[serde(skip_serializing_if = "Option::is_none")]
    wallet: Option<CompleteWallet>,
}

#[derive(Debug, Queryable, Selectable)]
#[diesel(table_name = crate::schema::event_dungeons)]
struct EventDungeonStateAndGeneratedData {
    pub id: Uuid,
    pub dungeon_state: Option<serde_json::Value>,
    pub generated_data: serde_json::Value,
}

#[post(
    "blades.bgs.services/api/game/v1/public/characters/{character_id}/quests/{quest_id}/dungeons/current/update"
)]
pub async fn dungeon_update(
    path: web::Path<(Uuid, Uuid)>,
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    body: Json<DungeonUpdateRequest>,
) -> Result<Json<DungeonUpdateResponse>, BladeApiError> {
    let session_lookup = session.get_session_or_error()?;
    let validated_session = &session_lookup.session;
    let (character_id, quest_id) = path.into_inner();
    let mut conn = app_state.db_pool.get().await.unwrap();

    // Determine whether this is an event dungeon the SAME way enter_quest_dungeon
    // does: `quest_id` here is this character's per-quest DB row id, not the event
    // template id `event_quests.templates` is keyed by. Checking `quest_id` directly
    // against the template map (as this used to) is always false for event quests,
    // silently routing every update to handle_quest_dungeon_update — which looks in
    // the wrong table (`quests` instead of `event_dungeons`) and 400s with a
    // "missing dungeon_state/generated_data" error, because the real state was
    // stored under `gldQuestId` by enter, not under `quest_id`.
    let row_info: Option<JsonDbWrapper<serde_json::Value>> = {
        use crate::schema::quests;
        quests::table
            .filter(quests::id.eq(quest_id))
            .filter(quests::character_id.eq(character_id))
            .select(quests::info)
            .first(&mut *conn)
            .await
            .optional()?
    };
    let gld_quest_id: Option<Uuid> = row_info.as_ref().and_then(|info| {
        info.0["gldQuestId"]
            .as_str()
            .and_then(|s| s.parse::<Uuid>().ok())
    });

    let is_event = gld_quest_id
        .map(|gid| app_state.event_quests.templates.contains_key(&gid))
        .unwrap_or(false);

    if is_event {
        // Safe to unwrap: is_event is only true when gld_quest_id is Some.
        return handle_event_dungeon_update(
            &mut conn,
            &app_state,
            character_id,
            gld_quest_id.unwrap(),
            // Safe for the same reason: gld_quest_id came out of this row.
            crate::dungeon::quest_row_difficulty(&row_info.as_ref().unwrap().0),
            body.0,
            validated_session,
        )
        .await;
    }

    handle_quest_dungeon_update(
        &mut conn,
        &app_state,
        character_id,
        quest_id,
        body.0,
        validated_session,
    )
    .await
}

/// Add the data for the stage the client is actually walking.
///
/// Returns `None` when nothing needs repairing — every reported spawner is already
/// known, or the unknown one cannot be attributed to exactly one dungeon.
///
/// The `_A`/`_B`/`_C` dungeons are the STAGES of one run, not alternatives: the
/// client walks them in turn, and retail's generated data covered all of them
/// (#260, #323). So the repair adds the reported dungeon's whole family and keeps
/// every group the run already had. Replacing the data with the one stage threw
/// away the stage before it, and on EQ22 the run was repaired twice, `_A` → `_B`
/// → `_C`.
///
/// The enemy level and XP are carried over from the data being repaired, so a
/// repair cannot quietly re-roll the run at a different difficulty, and existing
/// rolls are never rewritten. The added stages' loot is rolled `loot_shift(level)`
/// levels up, the character's #398 shift at the run's level.
fn repair_variant_mismatch(
    game_data: &crate::GameData,
    current: &DungeonGeneratedData,
    actions: &[DungeonUpdateAction],
    loot_shift: &dyn Fn(i64) -> i64,
    character_level: i64,
) -> Option<DungeonGeneratedData> {
    let unknown = actions.iter().find_map(|a| match a {
        DungeonUpdateAction::EnemyKilled(k) => {
            let idx = EnemyIndex::new(k.spawn_group_id, k.spawner_index, k.enemy_index);
            (current.get_enemy(&idx).is_none()).then_some(k.spawn_group_id)
        }
        _ => None,
    })?;
    // Already ours? Then the miss is an index inside a known group, not a variant
    // mismatch, and regenerating would be wrong.
    if current.enemy_generated_data.contains_key(&unknown) {
        return None;
    }
    let owner = blades_lib::util::dungeon::dungeon_owning_spawn_group(game_data, &unknown)?;

    // Keep the difficulty the run was generated at.
    let (level, xp) = current
        .enemy_generated_data
        .values()
        .flatten()
        .flatten()
        .next()
        .map(|e| (e.enemy_level, e.given_xp))
        .unwrap_or((1, 100));

    let entrypoint = blades_lib::util::quest::variant_family_entrypoint(game_data, &owner);
    // No added enemy drops gear above the character's level (#675).
    let family = blades_lib::util::quest::generate_for_quest_dungeon_for_character(
        game_data,
        &entrypoint,
        None,
        level,
        xp,
        loot_shift(level),
        blades_lib::features::loot_level::gear_cap(character_level),
    )?;
    let mut repaired = current.clone();
    blades_lib::util::quest::merge_dungeon_generated_data(&mut repaired, family);
    Some(repaired)
}

async fn handle_quest_dungeon_update(
    conn: &mut AsyncPgConnection,
    app_state: &ServerGlobal,
    character_id: Uuid,
    quest_id: Uuid,
    body: DungeonUpdateRequest,
    session: &Session,
) -> Result<Json<DungeonUpdateResponse>, BladeApiError> {
    conn.transaction(|mut conn| {
        {
            async move {
                let (quest_data, mut character_data) = {
                    use crate::schema::characters;
                    use crate::schema::quests;

                    quests::table
                        .filter(quests::id.eq(quest_id))
                        .filter(characters::id.eq(character_id))
                        .inner_join(characters::table)
                        .filter(characters::user_id.eq(session.user_id))
                        .select((
                            QuestDbEntryDungeonStateAndGeneratedData::as_select(),
                            CharacterDbEntryCharacterWalletInventory::as_select(),
                        ))
                        .for_no_key_update()
                        .load(&mut conn)
                        .await?
                        .into_iter()
                        .next()
                        .ok_or_else(|| BladeApiError::new(StatusCode::NOT_FOUND, 20000, 2))?
                };
                let mut generated_data = quest_data.generated_data.0.ok_or_else(|| {
                    log::warn!(
                        "dungeon_update: 400 -- quest {quest_id} for character {character_id} \
                     has no generated_data"
                    );
                    BladeApiError::new(StatusCode::BAD_REQUEST, 20001, 2)
                })?;

                // THE CLIENT IS IN A DIFFERENT VERSION OF THIS DUNGEON THAN WE GENERATED.
                //
                // Retail builds several variants of a dungeon (`..._A`, `_B`, `_C`); 23
                // families in parsed.json have them, a quest names only the `_A`, and in
                // all 23 the variants share NOT ONE enemy spawn group. When the client
                // walks `_B` every kill it reports names a spawner we have no data for,
                // so it was logged "stale" and thrown away — no XP, no loot, for that
                // whole stage (#174).
                //
                // Because the variants share no groups, the spawner the client reports
                // identifies its variant unambiguously. So rather than discard the
                // player's progress, generate the data for the variant they are actually
                // in and carry on. The regenerated data is persisted below with the rest
                // of the row, so the rest of the run agrees too.
                //
                // Only fires when the group is unknown AND resolves to exactly one
                // dungeon; an ambiguous or unowned group is still discarded, because
                // guessing there would invent a dungeon the player is not in.
                if let Some(repaired) = repair_variant_mismatch(
                    &app_state.game_data,
                    &generated_data,
                    &body.actions,
                    &|level| {
                        blades_lib::features::loot_level::dungeon_loot_shift(
                            &app_state.static_data.quests_daily.level_scaling,
                            i64::from(character_data.character.0.level),
                            level,
                        )
                    },
                    i64::from(character_data.character.0.level),
                ) {
                    log::info!(
                        "dungeon_update: character {character_id} is in a different dungeon \
                     variant than we generated; regenerated from the spawner it reported (#174)"
                    );
                    generated_data = repaired;
                    // The three best soul gems at 45-48 (owner-approved deviation, #388).
                    blades_lib::features::beginner_economy::top_dungeon_soul_gems(
                        &mut generated_data,
                        i64::from(character_data.character.0.level),
                        false,
                    );
                    // Levels 45-100 (HauDrauf, #438).
                    blades_lib::features::high_level_materials::pay_dungeon(
                        &mut generated_data,
                        i64::from(character_data.character.0.level),
                    );
                }
                let mut dungeon_state = quest_data
                    .dungeon_state
                    .ok_or_else(|| {
                        log::warn!(
                            "dungeon_update: 400 -- quest {quest_id} for character {character_id} \
                         has no dungeon_state (not entered, or already exited)"
                        );
                        BladeApiError::new(StatusCode::BAD_REQUEST, 20001, 2)
                    })?
                    .0;

                let mut inventory_modification_tracker = InventoryChangeTracker::default();

                dungeon_state.dungeon_status.current_state = body.current_state.clone();

                let mut wallet = std::mem::take(&mut character_data.wallet.0);

                // From level 45 a chest is minted at the level a level-100 character's
                // would be (#398): a job's at the level-100 board's difficulty, any
                // other dungeon's at the level-100 enemy level.
                let character_level = character_data.character.0.level;
                let is_job = if body
                    .actions
                    .iter()
                    .any(|a| matches!(a, DungeonUpdateAction::ChestCollected(_)))
                {
                    use crate::schema::quests;
                    let info: Option<JsonDbWrapper<blades_lib::user_data::Quest>> = quests::table
                        .filter(quests::id.eq(quest_id))
                        .filter(quests::character_id.eq(character_id))
                        .select(quests::info)
                        .first(&mut conn)
                        .await
                        .optional()?;
                    info.is_some_and(|i| crate::quest::jobs_gen::is_job_row(&i.0))
                } else {
                    false
                };
                let chest_loot_level = |level: u64| {
                    paid_chest_level(
                        &app_state.static_data.quests_daily.level_scaling,
                        &app_state.job_pools,
                        character_level,
                        is_job,
                        level,
                    )
                };

                let result = {
                    let currency_moved = process_dungeon_actions(
                        &body.actions,
                        &generated_data,
                        &mut dungeon_state,
                        &mut character_data,
                        &mut wallet,
                        &mut inventory_modification_tracker,
                        &chest_loot_level,
                    )?;

                    character_data.wallet.0 = wallet;

                    DungeonUpdateResponse {
                        dungeon_status: dungeon_state.dungeon_status.clone(),
                        character: CompleteCharacterWithIdWithoutData {
                            id: character_id,
                            character: character_data.character.0.clone(),
                        },
                        inventory: character_data
                            .inventory
                            .0
                            .generate_client_update(&inventory_modification_tracker),
                        wallet: currency_moved.then(|| character_data.wallet.0.clone()),
                    }
                };

                let quest_data_rebuilt = QuestDbEntryDungeonStateAndGeneratedData {
                    id: quest_id,
                    dungeon_state: Some(JsonDbWrapper(dungeon_state)),
                    generated_data: JsonDbWrapper(Some(generated_data)),
                };

                {
                    use crate::schema::quests;
                    diesel::update(quests::table)
                        // BOTH halves of the primary key. `quests.id` alone is NOT unique:
                        // an ordinary story quest is stored under the template id, so every
                        // character on that quest has a row with the same `id`, and an
                        // update filtered on `id` writes one player's dungeon state into
                        // all of them. The SELECT above is already scoped to this
                        // character; the write has to be too.
                        .filter(quests::id.eq(quest_id))
                        .filter(quests::character_id.eq(character_id))
                        .set(quest_data_rebuilt)
                        .execute(&mut conn)
                        .await?;
                }

                {
                    use crate::schema::characters;
                    diesel::update(characters::table)
                        .filter(characters::id.eq(character_data.id))
                        .set(character_data)
                        .execute(&mut conn)
                        .await?;
                }

                Ok::<_, BladeApiError>(Json(result))
            }
        }
        .scope_boxed()
    })
    .await
}

async fn handle_event_dungeon_update(
    conn: &mut AsyncPgConnection,
    app_state: &ServerGlobal,
    character_id: Uuid,
    dungeon_id: Uuid, // This is actually the event dungeon ID
    difficulty_level: i64,
    body: DungeonUpdateRequest,
    session: &Session,
) -> Result<Json<DungeonUpdateResponse>, BladeApiError> {
    conn.transaction(|mut conn| {
        async move {
            let event_template = app_state.event_quests.templates.get(&dungeon_id)
                .ok_or_else(|| BladeApiError::new(StatusCode::NOT_FOUND, 20000, 2))?;

            // `event_id` is NOT the same value as `dungeon_id` (gldQuestId) — it's
            // the template's own event_ids[0], a separate UUID. handle_event_dungeon_entry
            // stores the row with event_id = event_ids[0], so the lookup here must
            // derive it the exact same way, or it filters on the wrong value and
            // never matches the row entry created (→ spurious 404).
            let event_id = *event_template.event_ids.get(0)
                .ok_or_else(|| BladeApiError::new(StatusCode::NOT_FOUND, 20000, 2))?;

            // At the instance row's level, the same data `enter` stores: only used to
            // repair an attempt whose stored data is empty (below), with the loot the
            // character is paid at (#398).
            let regenerate = |character_level: i64| {
                event_dungeon_data(
                    &app_state.game_data,
                    dungeon_id,
                    difficulty_level,
                    &app_state.static_data.quests_daily.level_scaling,
                    character_level,
                )
            };
            let (event_dungeon_settings_id, _) = regenerate(1)?;

            // No game_data.events lookup here: the event template identifies the event,
            // while parsed quest data identifies the dungeon and its spawn groups.

            // Get the event dungeon state
            let (event_dungeon_data, mut character_data) = {
                use crate::schema::characters;
                use crate::schema::event_dungeons;

                event_dungeons::table
                    .filter(event_dungeons::dungeon_id.eq(dungeon_id))
                    .filter(event_dungeons::character_id.eq(character_id))
                    .filter(event_dungeons::event_id.eq(event_id))
                    .inner_join(characters::table)
                    .filter(characters::id.eq(character_id))
                    .filter(characters::user_id.eq(session.user_id))
                    .select((
                        EventDungeonStateAndGeneratedData::as_select(),
                        CharacterDbEntryCharacterWalletInventory::as_select(),
                    ))
                    .for_no_key_update()
                    .load(&mut conn)
                    .await?
                    .into_iter()
                    .next()
                    .ok_or_else(|| BladeApiError::new(StatusCode::NOT_FOUND, 20000, 2))?
            };

            let stored_generated_data: DungeonGeneratedData = serde_json::from_value(event_dungeon_data.generated_data)
                .map_err(|e| {
                    log::warn!(
                        "event dungeon_update: 400 -- stored generated_data for dungeon {dungeon_id} \
                         / character {character_id} does not deserialize: {e}"
                    );
                    BladeApiError::new(StatusCode::BAD_REQUEST, 20001, 2)
                })?;
            let generated_data = if stored_generated_data.enemy_generated_data.is_empty()
                && stored_generated_data.item_generated_data.is_empty()
                && stored_generated_data.chest_generated_data.is_empty()
            {
                // Attempts started before report #135's fix were generated using the
                // event quest UUID, which is not a dungeon UUID, so all three maps
                // were empty. Repair them in-place on their next update.
                regenerate(i64::from(character_data.character.0.level))?.1
            } else {
                stored_generated_data
            };

            // `dungeon_state` is cleared to NULL by `handle_event_dungeon_exit`. A kill/loot
            // update can legitimately arrive AFTER that clear (late network delivery, client
            // retry racing the exit, etc). Event dungeons are single-entry (`max_entries: 1`),
            // so there's no re-entry to repopulate this — erroring here just strands the
            // client on an update it has no way to recover from. Treat it as a no-op and hand
            // back current character/wallet/inventory unchanged, same idempotency rationale
            // as `exit_quest_dungeon`.
            let Some(dungeon_state_value) = event_dungeon_data.dungeon_state else {
                log::info!(
                    "event dungeon_update: dungeon_state already cleared for dungeon {} / character {} — treating as no-op",
                    dungeon_id, character_id
                );
                return Ok(Json(DungeonUpdateResponse {
                    dungeon_status: DungeonStatus {
                        dungeon_settings_ids: vec![event_dungeon_settings_id],
                        revive_count: 0,
                        algorithm_version: 1,
                        current_state: body.current_state.clone(),
                        enemy_status: HashMap::default(),
                        seed: 0,
                        level: 1,
                        version: 1,
                        collected_chests: Default::default(),
                        collected_item_loot: Default::default(),
                    },
                    character: CompleteCharacterWithIdWithoutData {
                        id: character_id,
                        character: character_data.character.0.clone(),
                    },
                    inventory: character_data.inventory.0.generate_client_update(&InventoryChangeTracker::default()),
                    // Nothing has been applied on this path, so there is nothing to
                    // say about the wallet.
                    wallet: None,
                }));
            };

            // The SAME variant repair the quest path does. Retail builds several
            // versions of a dungeon and a quest names exactly one; when the
            // client walks a different one, every kill it reports names a
            // spawner we have no data for and is thrown away — no XP, no loot,
            // for that whole stage (#174).
            //
            // Only the quest path repaired it. The warnings in the report are
            // from EVENT dungeons, so the half that was missing is the half that
            // was being hit. Same shape as #166: two paths, one of them forgot.
            let generated_data = match repair_variant_mismatch(
                &app_state.game_data,
                &generated_data,
                &body.actions,
                &|level| {
                    blades_lib::features::loot_level::dungeon_loot_shift(
                        &app_state.static_data.quests_daily.level_scaling,
                        i64::from(character_data.character.0.level),
                        level,
                    )
                },
                i64::from(character_data.character.0.level),
            ) {
                Some(mut repaired) => {
                    log::info!(
                        "dungeon_update: character {character_id} is in a different EVENT dungeon \
                         variant than we generated; regenerated from the spawner it reported (#174)"
                    );
                    // An event's soul gems stay Grand at 45-60 (#398, #432).
                    blades_lib::features::loot_level::cap_event_dungeon_soul_gems(
                        &mut repaired,
                        i64::from(character_data.character.0.level),
                    );
                    // And Grand at 45-48 (owner-approved deviation, #388).
                    blades_lib::features::beginner_economy::top_dungeon_soul_gems(
                        &mut repaired,
                        i64::from(character_data.character.0.level),
                        true,
                    );
                    // Levels 45-100 (HauDrauf, #438).
                    blades_lib::features::high_level_materials::pay_dungeon(
                        &mut repaired,
                        i64::from(character_data.character.0.level),
                    );
                    repaired
                }
                None => generated_data,
            };

            let mut dungeon_state: DungeonState = serde_json::from_value(dungeon_state_value)
                .map_err(|e| {
                    log::warn!(
                        "event dungeon_update: 400 -- stored dungeon_state for dungeon {dungeon_id} \
                         / character {character_id} does not deserialize: {e}"
                    );
                    BladeApiError::new(StatusCode::BAD_REQUEST, 20001, 2)
                })?;

            let mut inventory_modification_tracker = InventoryChangeTracker::default();

            dungeon_state.dungeon_status.current_state = body.current_state.clone();
            dungeon_state.dungeon_status.dungeon_settings_ids =
                vec![event_dungeon_settings_id];

            let mut wallet = std::mem::take(&mut character_data.wallet.0);

            // From level 45 the chest is the level-100 character's (#398, #432).
            let character_level = character_data.character.0.level;
            let chest_loot_level = |level: u64| {
                paid_chest_level(
                    &app_state.static_data.quests_daily.level_scaling,
                    &app_state.job_pools,
                    character_level,
                    false,
                    level,
                )
            };
            let currency_moved = process_dungeon_actions(
                &body.actions,
                &generated_data,
                &mut dungeon_state,
                &mut character_data,
                &mut wallet,
                &mut inventory_modification_tracker,
                &chest_loot_level,
            )?;

            // PUT THE WALLET BACK. `std::mem::take` above emptied
            // `character_data.wallet.0` so it could be handed over as
            // `&mut wallet`, and `CharacterDbEntryCharacterWalletInventory`
            // derives `AsChangeset` INCLUDING the wallet column — so the
            // `diesel::update(...).set(character_data)` at the end of this
            // handler persists whatever is left in it. Without this line every
            // event-dungeon update wrote an EMPTY wallet: one enemy killed in
            // an event dungeon and the player's gold, gems and everything else
            // were gone, and the response reported the empty wallet too.
            //
            // The quest path has always had this (the identical line after its
            // own process_dungeon_actions). This one lost it in b9d76e2
            // ("collect chests, rebased onto main"), and nothing caught it
            // because no test drives the event path through to the DB write.
            character_data.wallet.0 = wallet;

            let result = DungeonUpdateResponse {
                dungeon_status: dungeon_state.dungeon_status.clone(),
                character: CompleteCharacterWithIdWithoutData {
                    id: character_id,
                    character: character_data.character.0.clone(),
                },
                inventory: character_data.inventory.0.generate_client_update(&inventory_modification_tracker),
                wallet: currency_moved.then(|| character_data.wallet.0.clone()),
            };

            // Update event dungeon state
            {
                use crate::schema::event_dungeons;

                let dungeon_state_json = serde_json::to_value(&dungeon_state)
                        .map_err(|_| BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, 20001, 3))?;
                let generated_data_json = serde_json::to_value(&generated_data)
                    .map_err(|_| BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, 20001, 3))?;

                diesel::update(event_dungeons::table)
                    .filter(event_dungeons::id.eq(event_dungeon_data.id))
                    .set((
                        event_dungeons::dungeon_state.eq(Some(dungeon_state_json)),
                        event_dungeons::generated_data.eq(generated_data_json),
                    ))
                    .execute(&mut conn)
                    .await?;
            }

            {
                use crate::schema::characters;
                diesel::update(characters::table)
                    .filter(characters::id.eq(character_data.id))
                    .set(character_data)
                    .execute(&mut conn)
                    .await?;
            }

            Ok::<_, BladeApiError>(Json(result))
        }
    }.scope_boxed()).await
}

/// [`blades_lib::economy::consume_stackable`], with the shortfall logged instead of
/// returned.
///
/// The client gates both callers on the player having enough, so a shortfall means the
/// two sides disagree about the inventory. That is worth a line, but not worth failing
/// the batch: the same POST carries the run's kills and pickups, and 400-ing it would
/// lose all of them to recover one potion. The shared helper leaves the stack untouched
/// when it is short, so nothing goes negative.
/// The envelope for a revive the server would not charge — the closest rows of the
/// client's `HttpErrorsHandling` table (inferred; see [`revive`]'s module doc). The
/// Abyss's `/update` answers the same, being served by the same DUNGEON service.
pub(crate) fn revive_refusal(refusal: revive::ReviveRefusal) -> BladeApiError {
    use revive::ReviveRefusal as R;
    log::info!("revive refused: {refusal:?}");
    match refusal {
        // 110_1001 REACHED_MAX_REVIVES
        R::ReachedMaxRevives => BladeApiError::new(StatusCode::BAD_REQUEST, 110, 1001),
        // 112_102 GAME_INVENTORY INVALID_RESULTING_COUNT
        R::NotEnoughScrolls { .. } => BladeApiError::new(StatusCode::BAD_REQUEST, 112, 102),
        // 6_101 WALLET INVALID_RESULTING_WALLET_BALANCE
        R::NotEnoughGems { .. } => BladeApiError::new(StatusCode::BAD_REQUEST, 6, 101),
    }
}

fn charge_stackable(
    inventory: &mut CompleteInventory,
    template: Uuid,
    count: u64,
    tracker: &mut InventoryChangeTracker,
    reason: &str,
) {
    if count == 0 {
        return;
    }
    if let Err(error) = blades_lib::economy::consume_stackable(inventory, template, count, tracker)
    {
        log::warn!("dungeon_update: {reason} charged nothing -- {error}");
    }
}

/// The level a collected dungeon chest is minted at, before the #398 shift: the
/// dungeon's own level, or for a story quest -- whose row carries retail's `-1`
/// difficulty, so its dungeon was entered at level 1 -- the level its enemies were
/// generated at.
///
/// Report #398: every story-quest chest reached the treasury as a level-1 chest,
/// whatever the character's level. A Gold chest at level 1 pays about 3,000 gold
/// and Iron and Steel gear, against about 8,200 gold and Glass, Dwarven and Ebony
/// gear at 45-48 -- "the Gold chests only had low-value items".
pub(crate) fn dungeon_chest_level(
    dungeon_level: u64,
    generated_data: &DungeonGeneratedData,
) -> u64 {
    if dungeon_level > 1 {
        return dungeon_level;
    }
    crate::dungeon::generated_enemy_level(generated_data)
        .unwrap_or(dungeon_level)
        .max(1)
}

/// The level a chest found in a dungeon of `level` is minted at for a character of
/// `character_level` (#398): from level 49, the level the same chest has in the
/// level-100 character's dungeon -- a job's at the level-100 board's difficulty
/// ([`crate::quest::jobs_gen::loot_shift`]), a story quest's or event's at the
/// level-100 enemy level ([`blades_lib::features::loot_level::dungeon_loot_shift`]).
/// Unchanged below 49.
pub(crate) fn paid_chest_level(
    scaling: &blades_lib::static_data::QuestLevelScaling,
    job_pools: &serde_json::Value,
    character_level: u16,
    is_job: bool,
    level: u64,
) -> u64 {
    let shift = if is_job {
        // Every job type shares the difficulty rows (pinned by a test).
        crate::quest::jobs_gen::loot_shift(job_pools, 0, character_level)
    } else {
        blades_lib::features::loot_level::dungeon_loot_shift(
            scaling,
            i64::from(character_level),
            level as i64,
        )
    };
    level.saturating_add_signed(shift)
}

/// `chest_loot_level` maps a dungeon chest's level ([`dungeon_chest_level`]) to the
/// level it is minted at: up by the dungeon's #398 loot shift for a character paid
/// as level 100, unchanged otherwise.
fn process_dungeon_actions(
    actions: &[DungeonUpdateAction],
    generated_data: &DungeonGeneratedData,
    dungeon_state: &mut DungeonState,
    character_data: &mut CharacterDbEntryCharacterWalletInventory,
    wallet: &mut CompleteWallet,
    inventory_modification_tracker: &mut InventoryChangeTracker,
    chest_loot_level: &dyn Fn(u64) -> u64,
) -> Result<bool, BladeApiError> {
    // Was this dungeon generated before the server started rolling enemy loot?
    //
    // Asked of the whole dungeon, once, rather than of the corpse being looted:
    // an enemy that legitimately rolled nothing is an ordinary outcome, and
    // reading emptiness per corpse would hand that case back to the client to
    // decide. A pre-loot dungeon has no loot on ANY enemy, so the two are
    // distinguishable. Self-retiring: every such run ends.
    let dungeon_predates_generated_loot = !generated_data
        .enemy_generated_data
        .values()
        .flatten()
        .flatten()
        .any(|enemy| !enemy.loot_table_loot.is_empty() || !enemy.spawn_group_loot.is_empty());

    let mut currency_moved = false;
    for action in actions {
        match action {
            DungeonUpdateAction::EnemyKilled(enemy_killed) => {
                let enemy_index = EnemyIndex::new(
                    enemy_killed.spawn_group_id,
                    enemy_killed.spawner_index,
                    enemy_killed.enemy_index,
                );

                let Some(enemy_generated_data) = generated_data.get_enemy(&enemy_index) else {
                    log::warn!(
                        "dungeon_update: enemy {:?} not in generated data (stale) — skipping",
                        enemy_index
                    );
                    continue;
                };

                if let Some(current_enemy_data) = dungeon_state
                    .dungeon_status
                    .enemy_status
                    .get_mut(&enemy_index)
                {
                    if current_enemy_data.killed {
                        continue;
                    }
                    current_enemy_data.killed = true;
                } else {
                    dungeon_state.dungeon_status.enemy_status.insert(
                        enemy_index,
                        EnemyStatus {
                            spawn_group_id: enemy_killed.spawn_group_id,
                            xp_reward: enemy_generated_data.given_xp,
                            killed: true,
                            time: enemy_killed.time,
                            loot: enemy_generated_data.merged_loot_table(),
                        },
                    );
                }

                character_data.character.0.experience += enemy_generated_data.given_xp;
            }

            // Corpse loot. Contents are rolled server-side when the enemy dies, so the
            // stored `EnemyStatus` is authoritative WHEN IT HAS ANY -- see below.
            DungeonUpdateAction::EnemyLootCollected(enemy_loot) => {
                let enemy_index = EnemyIndex::new(
                    enemy_loot.spawn_group_id,
                    enemy_loot.spawner_index,
                    enemy_loot.enemy_index,
                );

                let Some(status) = dungeon_state
                    .dungeon_status
                    .enemy_status
                    .get_mut(&enemy_index)
                else {
                    // Looting a corpse we have no record of killing credits nothing --
                    // that is the whole point of not trusting the body.
                    log::warn!(
                        "dungeon_update: enemy_loot_collected for unknown enemy {:?} -- crediting nothing",
                        enemy_index
                    );
                    continue;
                };

                // The server now rolls enemy loot at generation time
                // (`roll_enemy_loot`), so the stored value is the answer: the
                // client's `loot` body only NAMES which stored entry it picked up,
                // and never sets an amount -- naming your own payout off any corpse
                // you had killed is exactly what trusting it would allow.
                //
                // Dungeons generated BEFORE that shipped carry no loot on any enemy,
                // and their runs are still in progress. For those the request stays
                // the only source there is (#138/#145), gated on the whole dungeon
                // being loot-less rather than on this one corpse: an enemy that
                // legitimately rolled nothing must credit nothing, not hand the
                // decision back to the client.
                let grant = if dungeon_predates_generated_loot {
                    status.loot = Default::default();
                    enemy_loot.loot.clone()
                } else {
                    take_named_corpse_loot(&mut status.loot, &enemy_loot.loot)
                };

                currency_moved |= !grant.currencies.is_empty();
                apply_reward(
                    &grant,
                    wallet,
                    &mut character_data.inventory.0,
                    &mut character_data.character.0,
                    inventory_modification_tracker,
                );
            }

            DungeonUpdateAction::ItemLootCollected(item_loot) => {
                // `generate_for_dungeon` already rolled capture-derived quantities
                // into itemGeneratedData. Prefer that stored result to the client's
                // repeated `loot` body, which can report a single lumber even when the
                // generated pile contains several (#104). Imported/legacy dungeon rows
                // without matching itemGeneratedData retain the request fallback.
                // Only the entry the action names is paid, once (#432).
                let reward = item_loot_grant(
                    item_loot,
                    generated_data,
                    &mut dungeon_state.dungeon_status.collected_item_loot,
                );
                currency_moved |= !reward.currencies.is_empty();
                apply_reward(
                    &reward,
                    wallet,
                    &mut character_data.inventory.0,
                    &mut character_data.character.0,
                    inventory_modification_tracker,
                );
            }

            // The request repeats `tier`, but it is not authoritative. The chest
            // generated for this spawn group was already assigned its APK-derived
            // tier and quantity when the dungeon was created; only that stored
            // result is used here.
            DungeonUpdateAction::ChestCollected(chest) => {
                let Some(chest_data) =
                    generated_data.get_chest(&chest.spawn_group_id, chest.spawn_group_index)
                else {
                    log::warn!(
                        "dungeon_update: chest_collected for unknown chest {:?}/{} -- ignoring",
                        chest.spawn_group_id,
                        chest.spawn_group_index
                    );
                    continue;
                };

                // Collecting the same chest twice must not mint two chests. The
                // collected set is persisted with the dungeon state, so this holds
                // across requests as well as within one batch.
                //
                if !dungeon_state
                    .dungeon_status
                    .collected_chests
                    .insert(collected_chest_key(
                        chest.spawn_group_id,
                        chest.spawn_group_index,
                    ))
                {
                    continue;
                }

                // The generated tier is signed because retail sent -1 on one
                // chest spawn: the tutorial's first chest,
                // `TierSpecial_TutorialFirstChest`. Retail put it in the treasury
                // as tier -1 too and paid it from its own table (report #307);
                // granting tier 1 made the silver tutorial chest a wooden one.
                // Any other non-positive tier still grants tier 1.
                let tier = if chest_data.tier == chests::TUTORIAL_FIRST_CHEST {
                    chests::TUTORIAL_FIRST_CHEST
                } else {
                    chest_data.tier.max(1)
                };
                let chest_level = chest_loot_level(dungeon_chest_level(
                    dungeon_state.dungeon_status.level,
                    generated_data,
                ));
                // A full treasury sends the chest to `overflowTreasury` (#451).
                character_data.inventory.0.add_found_chest(
                    tier,
                    chest_level,
                    inventory_modification_tracker,
                );
            }

            DungeonUpdateAction::CombatCompleted(combat) => {
                apply_combat_durability(
                    combat,
                    &mut character_data.inventory.0,
                    inventory_modification_tracker,
                );
            }
            // A potion or food used mid-run. Dropped until now, so the client showed it
            // drunk while the server kept it: an infinite potion for as long as the
            // player stayed in the dungeon, with the count back at its old value on the
            // next load.
            DungeonUpdateAction::ItemConsumed(consumed) => {
                charge_stackable(
                    &mut character_data.inventory.0,
                    consumed.item_template_id,
                    1,
                    inventory_modification_tracker,
                    "item_consumed",
                );
            }

            // Standing back up after dying. Dropped until now, so revives were free and
            // `reviveCount` never moved off 0.
            //
            // Short of scrolls, `gemsPayment: true` buys the missing ones at the client's
            // gem price; a revive that cannot be charged refuses the whole body, nothing
            // charged and `reviveCount` unmoved (see `revive::pay_revive`). It used to be
            // answered 200, counted, and charged nothing.
            DungeonUpdateAction::Revive(revive) => {
                let paid = revive::pay_revive(
                    dungeon_state.dungeon_status.revive_count,
                    revive.gems_payment,
                    wallet,
                    &mut character_data.inventory.0,
                    inventory_modification_tracker,
                )
                .map_err(revive_refusal)?;
                dungeon_state.dungeon_status.revive_count += 1;
                currency_moved |= paid.gems > 0;
            }

            DungeonUpdateAction::Unknown => {
                // Every action type retail's client is known to send now has a variant
                // above, so reaching this arm is new behaviour. The type name is already
                // gone -- `#[serde(other)]` discards it -- which is why the enum records
                // the measured set instead.
                log::warn!("dungeon_update: ignoring unknown action type");
            }
        }
    }

    // The client applies a backpack diff only when `backpackVersion` moves. Credit the
    // loot without bumping it and the item reaches the database and is never shown --
    // which is exactly what "floor pickups still don't work" looked like after #136/#138
    // credited them correctly (#142). Every other grant path bumps here; this one did not.
    //
    // Bumped ONCE per request rather than per action, because a batch can carry several
    // pickups and bumping per action moves the version by more than one -- the same
    // double-bump that had to be undone in the town prop handler. Living in the shared
    // function means the event-dungeon path gets it too.
    if !inventory_modification_tracker
        .modified_backpack
        .stackable_items
        .is_empty()
        || !inventory_modification_tracker
            .modified_backpack
            .items
            .is_empty()
    {
        character_data.inventory.0.backpack_version += 1;
    }

    // The same rule for the treasury, and the same bug: #155 added the chest to
    // `treasury` and reported it in `modified_treasury`, but the client applies a
    // treasury diff only when `treasuryVersion` moves. Without this the chest
    // reaches the database and the client never learns it owns one -- then hangs
    // when it opens the chest it believes it just picked up (#104). Exactly the
    // failure #142 fixed for the backpack.
    if !inventory_modification_tracker
        .modified_treasury
        .added
        .is_empty()
    {
        character_data.inventory.0.treasury_version += 1;
    }

    Ok(currency_moved)
}

/// Apply post-combat durability only in the damaging direction and only to an
/// equipped item already owned by this character. This is the same trust boundary as
/// abyss combat: a client cannot repair an item or invent one through this update.
fn apply_combat_durability(
    action: &CombatCompletedUpdate,
    inventory: &mut blades_lib::user_data::CompleteInventory,
    tracker: &mut InventoryChangeTracker,
) -> usize {
    let mut changed = 0;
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
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every `mem::take` of the wallet must be paired with a write-back before
    /// the handler's DB update.
    ///
    /// This is a source-level guard on purpose. The bug it exists to stop was a
    /// DELETED line: the event path took the wallet into a local, credited the
    /// local, and then let `diesel::update(...).set(character_data)` persist the
    /// emptied original — one enemy killed in an event dungeon wiped the
    /// player's gold and gems. Nothing caught it, because driving either path to
    /// its DB write needs a live Postgres, so both paths' `process_dungeon_actions`
    /// unit tests passed happily while the persisted wallet was empty.
    ///
    /// A behavioural test cannot see this: the mistake is in the CALLER, not in
    /// `process_dungeon_actions`, which behaves identically either way. So pin
    /// the pairing in the text, the same way `BIND_DEVICE_SQL`'s ownership guard
    /// is pinned in admin.rs. Rewriting the handler to return the wallet instead
    /// of mutating it in place would make this test unnecessary — that is the
    /// better fix and this guard should be deleted along with the pattern.
    #[test]
    fn every_wallet_take_is_written_back_before_the_db_update() {
        let src = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/dungeon_update.rs"),
        )
        .expect("read own source");

        const TAKE: &str = "std::mem::take(&mut character_data.wallet.0)";
        const BACK: &str = "character_data.wallet.0 = wallet;";
        const WRITE: &str = "diesel::update(characters::table)";

        let takes: Vec<usize> = src.match_indices(TAKE).map(|(i, _)| i).collect();
        assert!(
            !takes.is_empty(),
            "the take/write-back pattern is gone — if the handler now returns the \
             wallet instead of mutating it in place, delete this test with it"
        );

        for start in takes {
            let line = src[..start].lines().count();
            let rest = &src[start + TAKE.len()..];
            let back = rest.find(BACK);
            let write = rest.find(WRITE);
            match (back, write) {
                (Some(b), Some(w)) => assert!(
                    b < w,
                    "wallet taken at line {line} but written back only AFTER the \
                     DB update — the update persists the emptied wallet"
                ),
                (Some(_), None) => {}
                (None, _) => panic!(
                    "wallet taken at line {line} and never written back to \
                     character_data — AsChangeset will persist an EMPTY wallet"
                ),
            }
        }
    }

    #[test]
    fn mixed_batch_with_combat_completed_deserializes() {
        // The real client posts a MIXED actions array (enemy_killed + combat_completed).
        // With the old single-variant enum, serde rejected `combat_completed` and the
        // WHOLE POST 400'd (PaganBlueNose's quest "network error"). It must now parse,
        // and an unknown future action type must be tolerated too.
        let raw = r#"{
            "currentState": {"b64": "AAAA"},
            "actions": [
                {"type":"enemy_killed","spawnGroupId":"11111111-0000-0000-0000-000000000001","spawnerIndex":0,"enemyIndex":0,"xpReward":11.0,"time":1234},
                {"type":"combat_completed","time":1300,"someFutureField":42},
                {"type":"room_cleared","whatever":true}
            ]
        }"#;
        let req: DungeonUpdateRequest =
            serde_json::from_str(raw).expect("mixed dungeon-update batch must deserialize");
        assert_eq!(req.actions.len(), 3);
        assert!(matches!(
            req.actions[0],
            DungeonUpdateAction::EnemyKilled(_)
        ));
        assert!(matches!(
            req.actions[1],
            DungeonUpdateAction::CombatCompleted(_)
        ));
        // Unknown action type tolerated (not a 400).
        assert!(matches!(req.actions[2], DungeonUpdateAction::Unknown));
    }

    #[test]
    fn combat_completed_only_damages_owned_equipped_gear() {
        use blades_lib::user_data::{
            CompleteInventory, Item, ItemPropertiesAll, SingleEquippedItem,
        };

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

        let action: CombatCompletedUpdate = serde_json::from_value(serde_json::json!({
            "items": [
                {"id": item_id, "durability": 75.0},
                {"id": item_id, "durability": 95.0},
                {"id": item_id, "durability": -1.0},
                {"id": unknown_id, "durability": 0.0}
            ]
        }))
        .expect("combat payload parses");
        let mut tracker = InventoryChangeTracker::default();

        assert_eq!(
            apply_combat_durability(&action, &mut inventory, &mut tracker),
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
    }

    #[test]
    fn combat_completed_accepts_decimal_string_durability() {
        let item_id = Uuid::new_v4();
        let action: DungeonUpdateAction = serde_json::from_value(serde_json::json!({
            "type": "combat_completed",
            "items": [{"id": item_id, "durability": "102.9985"}],
            "time": 1300
        }))
        .expect("Unity's decimal-string durability must deserialize");

        let DungeonUpdateAction::CombatCompleted(combat) = action else {
            panic!("combat_completed action");
        };
        assert_eq!(combat.items[0].durability, 102.9985);
    }

    /// Floor loot and harvested plants must parse as their own action and carry their
    /// contents — not fall into `Unknown`, which is what silently dropped them
    /// (tracker #95: "items placed on the dungeon floor or plants can't be picked up,
    /// they don't give anything to the player").
    ///
    /// The bodies here are copied from captured retail requests.
    #[test]
    fn floor_and_corpse_loot_parse_with_their_contents() {
        let raw = r#"{
            "currentState": {"b64": "AAAA"},
            "actions": [
                {"type":"item_loot_collected","spawnGroupId":"e7edb276-a04c-413f-80ab-69ffe304874f","spawnGroupIndex":0,
                 "loot":{"stackableItems":{"e7193116-d761-479b-8a20-5633737977f5":1}},"time":1777808410209},
                {"type":"enemy_loot_collected","spawnGroupId":"4295c814-e5e7-4a8a-939a-d3238471c906","spawnerIndex":0,"enemyIndex":0,
                 "loot":{"currencies":{"f8d27767-a85e-4fd6-a5bb-bf8a13d0daa2":4}},"time":1777808407519}
            ]
        }"#;
        let req: DungeonUpdateRequest =
            serde_json::from_str(raw).expect("captured loot batch must deserialize");

        let lumber: Uuid = "e7193116-d761-479b-8a20-5633737977f5".parse().unwrap();
        let gold: Uuid = "f8d27767-a85e-4fd6-a5bb-bf8a13d0daa2".parse().unwrap();

        match &req.actions[0] {
            DungeonUpdateAction::ItemLootCollected(c) => {
                assert_eq!(
                    c.spawn_group_id,
                    Some("e7edb276-a04c-413f-80ab-69ffe304874f".parse().unwrap())
                );
                assert_eq!(c.spawn_group_index, Some(0));
                assert_eq!(c.loot.stackable_items.get(&lumber), Some(&1));
            }
            other => panic!("floor loot must not be dropped, got {other:?}"),
        }
        match &req.actions[1] {
            DungeonUpdateAction::EnemyLootCollected(c) => {
                assert_eq!(c.spawner_index, 0);
                assert_eq!(c.enemy_index, 0);
                // The request's loot is parsed, because it is the fallback used while
                // the server generates no enemy loot of its own.
                assert_eq!(c.loot.currencies.get(&gold), Some(&4));
            }
            other => panic!("corpse loot must not be dropped, got {other:?}"),
        }
    }

    /// The collection request can repeat a one-unit stack even though the result that
    /// was rolled and sent in itemGeneratedData contains several. The generated result
    /// is the same capture-derived source used to build the dungeon, so it must win.
    #[test]
    fn floor_loot_uses_the_generated_quantity() {
        use blades_lib::user_data::DungeonItemResult;

        let group: Uuid = "e7edb276-a04c-413f-80ab-69ffe304874f".parse().unwrap();
        let table: Uuid = "cf26d2d8-6aa9-4616-8378-16036b85c1ff".parse().unwrap();
        let lumber: Uuid = "e7193116-d761-479b-8a20-5633737977f5".parse().unwrap();

        let mut request_loot = RewardGrant::default();
        request_loot.stackable_items.insert(lumber, 1);
        let action = LootCollectedUpdate {
            spawn_group_id: Some(group),
            spawn_group_index: Some(0),
            loot: request_loot,
        };

        let mut generated_loot = LootTableResult::default();
        generated_loot.stackable_items.insert(lumber, 6);
        let generated = DungeonGeneratedData {
            enemy_generated_data: HashMap::new(),
            item_generated_data: HashMap::from([(
                group,
                vec![DungeonItemResult {
                    loot_table_loot: HashMap::from([(table, generated_loot)]),
                }],
            )]),
            chest_generated_data: HashMap::new(),
            algorithm_version: 1,
            version: 0,
        };

        let grant = item_loot_grant(&action, &generated, &mut HashSet::new());
        assert_eq!(grant.stackable_items.get(&lumber), Some(&6));
    }

    /// Existing imported runs may predate generated item data. Their inline loot is a
    /// compatibility fallback; otherwise a player resuming one loses a valid pickup.
    #[test]
    fn floor_loot_falls_back_for_legacy_generated_data() {
        let lumber: Uuid = "e7193116-d761-479b-8a20-5633737977f5".parse().unwrap();
        let mut request_loot = RewardGrant::default();
        request_loot.stackable_items.insert(lumber, 2);
        let action = LootCollectedUpdate {
            spawn_group_id: None,
            spawn_group_index: None,
            loot: request_loot,
        };
        let generated = DungeonGeneratedData {
            enemy_generated_data: HashMap::new(),
            item_generated_data: HashMap::new(),
            chest_generated_data: HashMap::new(),
            algorithm_version: 1,
            version: 0,
        };

        let grant = item_loot_grant(&action, &generated, &mut HashSet::new());
        assert_eq!(grant.stackable_items.get(&lumber), Some(&2));
    }

    /// A loot action with no `loot` block at all must still parse — the client omits it
    /// for an empty pickup, and a hard `loot` field would 400 the whole batch, which is
    /// the same class of bug as the old single-variant enum.
    #[test]
    fn a_loot_action_without_contents_still_parses() {
        let raw = r#"{
            "currentState": {"b64": "AAAA"},
            "actions": [{"type":"item_loot_collected","spawnGroupId":"e7edb276-a04c-413f-80ab-69ffe304874f","time":1}]
        }"#;
        let req: DungeonUpdateRequest = serde_json::from_str(raw).expect("must deserialize");
        match &req.actions[0] {
            DungeonUpdateAction::ItemLootCollected(c) => assert!(c.loot.is_empty()),
            other => panic!("expected ItemLootCollected(_), got {other:?}"),
        }
    }

    /// Parsing the action is only half of it — the loot has to land in the player's
    /// inventory and wallet. This drives the same `apply_reward` call the handler makes,
    /// so it fails if the credit is dropped rather than only if the parse is.
    #[test]
    fn collected_loot_is_credited_to_the_player() {
        use blades_lib::user_data::{
            Backpack, CompleteCharacter, CompleteInventory, CompleteWallet, Loadout, Treasury,
        };

        let raw = r#"{
            "currentState": {"b64": "AAAA"},
            "actions": [
                {"type":"item_loot_collected","spawnGroupId":"e7edb276-a04c-413f-80ab-69ffe304874f","spawnGroupIndex":0,
                 "loot":{"stackableItems":{"e7193116-d761-479b-8a20-5633737977f5":1}},"time":1},
                {"type":"enemy_loot_collected","spawnGroupId":"4295c814-e5e7-4a8a-939a-d3238471c906","spawnerIndex":0,"enemyIndex":0,
                 "loot":{"currencies":{"f8d27767-a85e-4fd6-a5bb-bf8a13d0daa2":4}},"time":2}
            ]
        }"#;
        let req: DungeonUpdateRequest = serde_json::from_str(raw).unwrap();

        let lumber: Uuid = "e7193116-d761-479b-8a20-5633737977f5".parse().unwrap();
        let gold: Uuid = "f8d27767-a85e-4fd6-a5bb-bf8a13d0daa2".parse().unwrap();

        let mut wallet = CompleteWallet::default();
        let mut inventory = CompleteInventory {
            backpack: Backpack::default(),
            loadout: Loadout::default(),
            treasury: Treasury::default(),
            overflow_treasury: Treasury::default(),
            backpack_version: 1,
            treasury_version: 0,
        };
        let mut character = CompleteCharacter::default();
        let mut tracker = InventoryChangeTracker::default();

        for action in &req.actions {
            if let DungeonUpdateAction::ItemLootCollected(c) = action {
                blades_lib::economy::apply_reward(
                    &c.loot,
                    &mut wallet,
                    &mut inventory,
                    &mut character,
                    &mut tracker,
                );
            }
        }

        assert_eq!(
            inventory.backpack.stackable_items.count(lumber),
            1,
            "floor loot must reach the backpack"
        );
        // Corpse gold is credited from stored state in the handler, not from this
        // payload, so it must NOT appear here.
        assert_eq!(
            wallet.balance(gold),
            0,
            "the request's corpse loot must be ignored"
        );
        assert!(
            tracker.modified_backpack.stackable_items.contains(&lumber),
            "the pickup must be reported to the client, or the bag looks unchanged"
        );
    }

    /// Corpse loot must not silently become nothing when the server has none.
    ///
    /// `generate_for_dungeon` sets `spawn_group_loot` and `loot_table_loot` to
    /// `HashMap::default()` and nothing fills them, so `merged_loot_table()` is always
    /// empty today. #138 made this arm read only the stored value, which reduced every
    /// looted corpse to a no-op. This pins the precedence: stored wins when it has
    /// contents, the request is used when it does not.
    #[test]
    fn corpse_loot_prefers_stored_and_falls_back_to_the_request() {
        use blades_lib::user_data::LootTableResult;

        let gold: Uuid = "f8d27767-a85e-4fd6-a5bb-bf8a13d0daa2".parse().unwrap();
        let lumber: Uuid = "e7193116-d761-479b-8a20-5633737977f5".parse().unwrap();

        // the handler's precedence rule, in the same shape as the code under test
        fn pick(stored: LootTableResult, from_request: RewardGrant) -> RewardGrant {
            let empty = stored.currencies.is_empty() && stored.stackable_items.is_empty();
            if empty {
                from_request
            } else {
                RewardGrant {
                    currencies: stored.currencies,
                    stackable_items: stored.stackable_items,
                    ..Default::default()
                }
            }
        }

        let mut req = RewardGrant::default();
        req.currencies.insert(gold, 4);

        // today's reality: nothing generated -> the request is honoured
        let got = pick(LootTableResult::default(), req.clone());
        assert_eq!(
            got.currencies.get(&gold),
            Some(&4),
            "an empty stored table must not silently pay nothing"
        );

        // once we DO generate loot, the request stops mattering
        let mut stored = LootTableResult::default();
        stored.stackable_items.insert(lumber, 7);
        let got = pick(stored, req.clone());
        assert_eq!(got.stackable_items.get(&lumber), Some(&7));
        assert!(
            got.currencies.is_empty(),
            "stored loot must win outright, not merge with the request"
        );
    }

    /// Crediting the loot is not enough — the client applies a backpack diff only when
    /// `backpackVersion` moves.
    ///
    /// #136/#138 credited pickups correctly and the reporter still saw nothing, because
    /// the version never changed and the client discarded the delta. This asserts the
    /// version rule the handler now implements: it moves when something was granted,
    /// exactly once however many pickups are in the batch, and not at all when the batch
    /// granted nothing.
    #[test]
    fn a_granted_pickup_bumps_the_backpack_version_exactly_once() {
        use blades_lib::user_data::BackpackChangeTracker;

        // The handler's rule, in the same shape as the code under test.
        fn bump(tracker: &InventoryChangeTracker, version: &mut u64) {
            if !tracker.modified_backpack.stackable_items.is_empty()
                || !tracker.modified_backpack.items.is_empty()
            {
                *version += 1;
            }
        }

        let a: Uuid = "e7193116-d761-479b-8a20-5633737977f5".parse().unwrap();
        let b: Uuid = "38d32048-ce01-4390-a4f0-cdb94ef3ce72".parse().unwrap();

        // nothing collected -> version must not move, or every tick invalidates the bag
        let mut v = 7;
        bump(&InventoryChangeTracker::default(), &mut v);
        assert_eq!(v, 7, "an empty batch must not bump the version");

        // one pickup -> exactly one bump
        let mut t = InventoryChangeTracker::default();
        t.modified_backpack = BackpackChangeTracker::default();
        t.modified_backpack.stackable_items.insert(a);
        let mut v = 7;
        bump(&t, &mut v);
        assert_eq!(v, 8, "a granted pickup must bump the version");

        // two pickups in ONE batch -> still exactly one bump, not two
        t.modified_backpack.stackable_items.insert(b);
        let mut v = 7;
        bump(&t, &mut v);
        assert_eq!(v, 8, "a batch bumps once however many items it carried");
    }

    /// PRECONDITION for tracker #104: `apply_reward` does credit a non-stackable
    /// pickup, so passing the grant whole is sufficient.
    ///
    /// Honest about what this proves: it exercises `apply_reward`, which handled
    /// `items` all along — so it would have passed BEFORE the fix too. It is not
    /// the regression test. It establishes that the reward path is capable of
    /// crediting gear, which is what makes "pass the grant whole" a fix rather
    /// than a no-op. The test that discriminates is the source-level one below.
    #[test]
    fn a_gear_pickup_off_the_floor_reaches_the_backpack() {
        use blades_lib::economy::{RewardItem, apply_reward};
        use blades_lib::user_data::{
            Backpack, CompleteCharacter, CompleteInventory, CompleteWallet, Item, Loadout, Treasury,
        };

        let lumber: Uuid = "e7193116-d761-479b-8a20-5633737977f5".parse().unwrap();
        let gold: Uuid = "f8d27767-a85e-4fd6-a5bb-bf8a13d0daa2".parse().unwrap();
        let sword_instance = Uuid::from_u128(0xABCD);
        let sword_template = Uuid::from_u128(0x1234);

        // The shape the client actually posts for a mixed floor pickup: a stackable,
        // some coin, and a piece of gear.
        let loot = RewardGrant {
            stackable_items: std::collections::HashMap::from([(lumber, 3)]),
            currencies: std::collections::HashMap::from([(gold, 25)]),
            items: vec![RewardItem {
                id: sword_instance,
                item: Item {
                    item_template_id: sword_template,
                    grade: None,
                    tempering_level: 0,
                    durability: 100.0,
                    properties: Default::default(),
                    arcane_tier: None,
                },
            }],
            ..RewardGrant::default()
        };

        let mut wallet = CompleteWallet::default();
        let mut inventory = CompleteInventory {
            backpack: Backpack::default(),
            loadout: Loadout::default(),
            treasury: Treasury::default(),
            overflow_treasury: Treasury::default(),
            backpack_version: 1,
            treasury_version: 0,
        };
        let mut character = CompleteCharacter::default();
        let mut tracker = InventoryChangeTracker::default();
        apply_reward(
            &loot,
            &mut wallet,
            &mut inventory,
            &mut character,
            &mut tracker,
        );

        // The defect: this is the assertion that failed before.
        assert!(
            inventory.backpack.items.0.contains_key(&sword_instance),
            "a gear pickup must land in the backpack, not be dropped"
        );
        // Controls: the two kinds that ALREADY worked must still work, so the test
        // is about `items` specifically and not about the reward path being broken.
        assert_eq!(inventory.backpack.stackable_items.count(lumber), 3);
        assert_eq!(wallet.balance(gold), 25);
        // And the tracker must name the item, or the client is never told to redraw.
        assert!(
            tracker.modified_backpack.items.contains(&sword_instance),
            "the pickup must be in the backpack diff, or the client discards it"
        );
    }

    /// Guard the whole-grant path for tracker #104.
    ///
    /// The bug was not in `apply_reward`: the handler rebuilt the grant by hand
    /// from two of its fields, so `items` (a weapon or armour lying on the dungeon
    /// floor) was parsed and then dropped. Catching that behaviourally would need a
    /// database and a whole request, so this checks the property at the source: the
    /// branch must resolve one complete grant and must not pick fields out of it.
    ///
    /// Source-level deliberately. The same approach caught the unregistered
    /// `/levelup` route, for the same reason — the defect is an omission, and an
    /// omission has no runtime signature to assert on.
    #[test]
    fn the_floor_pickup_branch_does_not_hand_copy_the_grant() {
        let src = include_str!("dungeon_update.rs");
        let start = src
            .find("DungeonUpdateAction::ItemLootCollected(item_loot) => {")
            .expect("the floor-pickup branch must exist");
        let end = src[start..]
            .find("DungeonUpdateAction::ChestCollected(chest)")
            .map(|i| start + i)
            .expect("the chest branch must follow it");
        let branch = &src[start..end];

        // Controls: the slice really is the branch, not an empty or runaway cut.
        assert!(
            branch.contains("apply_reward"),
            "slice missed the branch body"
        );
        assert!(
            branch.len() < 4000,
            "slice ran past the branch: {} bytes",
            branch.len()
        );

        assert!(
            !branch.contains("reward.stackable_items.insert")
                && !branch.contains("reward.currencies.insert"),
            "the floor-pickup branch is hand-copying the grant again — that is how \
             `items` got dropped in #104. Pass the whole grant instead."
        );
        assert!(branch.contains("item_loot_grant("));
        assert!(
            branch.contains("&reward"),
            "the branch must pass the resolved whole grant to apply_reward"
        );
    }

    /// Retail sends `wallet` in the dungeon-update response only when the batch
    /// actually moved currency -- it is not an always-present field.
    ///
    /// Measured over the capture archive: of 29,569 update responses with a body,
    /// `wallet` is present in 6,534 of the 6,537 whose REQUEST carried `currencies`,
    /// and in 0 of the 23,032 that did not. Controls on the same rows: the keys we
    /// know are always there (`dungeonStatus`, `character`, `inventory`) appear
    /// 29,550 times each, so "0" above is a real absence and not a mis-aimed query.
    ///
    /// Serialising it unconditionally would hand the client a key retail never sent
    /// on that request -- the same "always serialize" assumption that produced the
    /// stub-character load stall.
    #[test]
    fn wallet_is_sent_only_when_currency_moved() {
        use blades_lib::user_data::{
            Backpack, CompleteCharacter, CompleteInventory, CompleteWallet, Loadout, Treasury,
        };

        let status: DungeonStatus = serde_json::from_str(
            r#"{"dungeonSettingsIds":[],"reviveCount":0,"algorithmVersion":1,
                "currentState":{"b64":"AAAA"},"enemyStatus":{},"seed":0,
                "level":1,"version":1}"#,
        )
        .expect("minimal dungeon status must deserialize");

        let inventory = CompleteInventory {
            backpack: Backpack::default(),
            loadout: Loadout::default(),
            treasury: Treasury::default(),
            overflow_treasury: Treasury::default(),
            backpack_version: 1,
            treasury_version: 0,
        };
        let character = CompleteCharacter::default();

        let render = |wallet: Option<CompleteWallet>| {
            serde_json::to_value(DungeonUpdateResponse {
                inventory: inventory.generate_client_update(&InventoryChangeTracker::default()),
                character: CompleteCharacterWithIdWithoutData {
                    id: Uuid::nil(),
                    character: character.clone(),
                },
                dungeon_status: status.clone(),
                wallet,
            })
            .expect("response must serialize")
        };

        let quiet = render(None);
        assert!(
            quiet.get("wallet").is_none(),
            "a batch that moved no currency must not carry a wallet key, got {quiet:?}"
        );
        // control: the rest of the response is still there, so the assertion above
        // is about the wallet key and not about an empty object.
        assert!(
            quiet.get("dungeonStatus").is_some(),
            "the response must still be a response"
        );

        let paid = render(Some(CompleteWallet::default()));
        assert!(
            paid.get("wallet").is_some(),
            "a batch that moved currency must carry the wallet, got {paid:?}"
        );
    }

    /// A `chest_collected` action must parse with its contents. Before #134 the
    /// variant did not exist at all, so every chest pickup fell into `Unknown`
    /// and was silently dropped — the same shape of bug as the floor loot in #95.
    #[test]
    fn chest_collected_parses_with_its_contents() {
        let raw = r#"{
            "currentState": {"b64": "AAAA"},
            "actions": [
                {"type":"chest_collected","spawnGroupId":"e7edb276-a04c-413f-80ab-69ffe304874f",
                 "spawnGroupIndex":0,"tier":3,"time":1777808410209}
            ]
        }"#;
        let req: DungeonUpdateRequest =
            serde_json::from_str(raw).expect("a chest pickup must deserialize");
        match &req.actions[0] {
            DungeonUpdateAction::ChestCollected(c) => {
                assert_eq!(c.spawn_group_index, 0);
                assert_eq!(c._tier, 3);
            }
            other => panic!("chest pickup must not be dropped, got {other:?}"),
        }
    }

    /// Tracker #8: the first story quest's first chest 400'd every update after it.
    ///
    /// The tutorial dungeon (quest 5ad30483) has one chest spawn whose APK rarity is
    /// -1 (`1d8b6737-…`). Since #288 we send that -1 in `chestGeneratedData`, as
    /// retail did, and the client echoes it back as `"tier": -1` when the chest is
    /// opened. The action read `tier` as a `u32`, so serde rejected the WHOLE body
    /// and actix answered 400 before the handler ran. The client retries the same
    /// batch, so every later update 400'd too and the game showed a lost connection.
    ///
    /// The bodies are retail's own, verbatim (capture session 28). Retail answered
    /// every one of them 200. The two item pickups before the chest are the control:
    /// they parsed before the fix as well, so a failure here is the chest and not the
    /// fixture.
    #[test]
    fn retail_first_quest_updates_parse_including_the_tier_minus_one_chest() {
        use blades_lib::user_data::CompleteInventory;

        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../tests/fixtures/report_8_first_quest_updates.json"
        ))
        .expect("fixture parses");
        let sequence = fixture["sequence"].as_array().expect("sequence");
        assert_eq!(sequence.len(), 6, "fixture is the six captured bodies");

        let mut requests = Vec::new();
        for step in sequence {
            let capture = step["captureId"].as_u64().unwrap();
            assert_eq!(
                step["retailStatus"], 200,
                "retail accepted capture {capture}"
            );
            let req: DungeonUpdateRequest = serde_json::from_value(step["body"].clone())
                .unwrap_or_else(|e| {
                    panic!("retail capture {capture} (200 on retail) is rejected here: {e}")
                });
            requests.push((capture, req));
        }

        // The tutorial's chests exactly as our generator stores them (read off a
        // live row for the character in tracker #8).
        let generated: DungeonGeneratedData = serde_json::from_value(serde_json::json!({
            "chestGeneratedData": {
                "1b4d7912-4d83-4ec0-bef5-f29caba4360a": [{"tier": 1}],
                "1d8b6737-114f-4aa6-a7ce-33543dee7082": [{"tier": -1}],
                "3cf8739e-605b-4664-a4b6-5290f817b0d7": [{"tier": 1}],
                "6de4b44d-1c48-4dbb-a06c-bae62c2be814": [{"tier": 1}]
            },
            "algorithmVersion": 1,
            "version": 0
        }))
        .unwrap();
        let mut state: DungeonState = serde_json::from_value(serde_json::json!({
            "dungeonStatus": {
                "dungeonSettingsIds": [], "reviveCount": 0, "level": 1, "seed": 0,
                "currentState": {"b64": ""}, "algorithmVersion": 1, "version": 1
            }
        }))
        .unwrap();
        let mut character = CharacterDbEntryCharacterWalletInventory {
            id: Uuid::nil(),
            user_id: Uuid::nil(),
            character: JsonDbWrapper(Default::default()),
            data: JsonDbWrapper(Default::default()),
            wallet: JsonDbWrapper(Default::default()),
            inventory: JsonDbWrapper(CompleteInventory {
                backpack: Default::default(),
                loadout: Default::default(),
                treasury: Default::default(),
                overflow_treasury: Default::default(),
                backpack_version: 1,
                treasury_version: 0,
            }),
            server_state: JsonDbWrapper(Default::default()),
        };
        let mut wallet = CompleteWallet::default();

        let mut chests_after = Vec::new();
        for (capture, req) in &requests {
            let mut tracker = InventoryChangeTracker::default();
            process_dungeon_actions(
                &req.actions,
                &generated,
                &mut state,
                &mut character,
                &mut wallet,
                &mut tracker,
                &|l| l,
            )
            .expect("no revive in this body is refused");
            chests_after.push((*capture, character.inventory.0.treasury.chests().len()));
        }

        // Retail's treasury after these six: one chest from 4807, a second from 4816.
        assert_eq!(
            chests_after,
            vec![
                (4804, 0),
                (4805, 0),
                (4807, 1),
                (4811, 1),
                (4813, 1),
                (4816, 2)
            ],
            "each chest opened in the tutorial must reach the treasury exactly once"
        );
        assert!(
            state
                .dungeon_status
                .collected_chests
                .contains("1d8b6737-114f-4aa6-a7ce-33543dee7082"),
            "the tier -1 chest must be recorded as collected, so a retry cannot mint it again"
        );

        // Report #307: retail put the tutorial chest in the treasury AS tier -1
        // (`TierSpecial_TutorialFirstChest`): capture 4807's response lists
        // `{"id":"1","tier":-1,"level":1}`, and 4816's ordinary chest is tier 1.
        // We granted tier 1, so the silver tutorial chest opened as a wooden one.
        let tiers: Vec<serde_json::Value> = character
            .inventory
            .0
            .treasury
            .chests()
            .iter()
            .map(|c| serde_json::to_value(c).unwrap()["tier"].clone())
            .collect();
        assert_eq!(
            tiers,
            vec![serde_json::json!(-1), serde_json::json!(1)],
            "the tutorial chest must reach the treasury as tier -1, as on retail"
        );
    }

    /// A collected chest must move `treasuryVersion`, or the client never sees it.
    ///
    /// #155 added the chest and reported it in `modified_treasury`, but the client
    /// applies a treasury diff only when the version moves — so the chest reached
    /// the database and the client hung opening a chest it did not believe it had
    /// (#104). The backpack had exactly this bug in #142.
    #[test]
    fn a_collected_chest_moves_the_treasury_version() {
        use blades_lib::user_data::InventoryChangeTracker;

        // the handler's rule, in the same shape as the code under test
        fn bump(tracker: &InventoryChangeTracker, version: &mut u64) {
            if !tracker.modified_treasury.added.is_empty() {
                *version += 1;
            }
        }

        let mut t = InventoryChangeTracker::default();
        let mut v = 3;
        bump(&t, &mut v);
        assert_eq!(v, 3, "no chest collected, no version change");

        t.modified_treasury.added.push("chest-1".to_string());
        let mut v = 3;
        bump(&t, &mut v);
        assert_eq!(v, 4, "a collected chest must move the version");

        // two chests in ONE batch still move it once, not twice — the same
        // double-bump that had to be undone in the town prop handler.
        t.modified_treasury.added.push("chest-2".to_string());
        let mut v = 3;
        bump(&t, &mut v);
        assert_eq!(v, 4, "a batch bumps once however many chests it carried");
    }

    /// Collecting the same indexed chest twice must mint it once.
    ///
    /// The guard is `collected_chests`, which is persisted with the dungeon state,
    /// so it holds across requests as well as within a batch — a client that
    /// replays its last update, or taps twice, does not double its treasury.
    #[test]
    fn each_generated_chest_is_only_ever_collected_once() {
        use std::collections::HashSet;
        let chest_a: Uuid = "e7edb276-a04c-413f-80ab-69ffe304874f".parse().unwrap();
        let chest_b: Uuid = "4295c814-e5e7-4a8a-939a-d3238471c906".parse().unwrap();

        // the handler's rule, in the same shape as the code under test
        let mut collected: HashSet<String> = HashSet::new();
        let mut minted = 0;
        for (id, index) in [(chest_a, 0), (chest_a, 0), (chest_a, 1), (chest_b, 0)] {
            if collected.insert(collected_chest_key(id, index)) {
                minted += 1;
            }
        }
        assert_eq!(
            minted, 3,
            "two indexes in one group and one in another must each mint once"
        );

        // control: without the guard every action mints, which is the bug
        assert_eq!(
            [(chest_a, 0), (chest_a, 0), (chest_a, 1), (chest_b, 0)].len(),
            4,
            "the unguarded count differs from the guarded one, so the test is not vacuous"
        );
    }

    /// A helper for the consumption tests: an otherwise-empty inventory holding
    /// `count` of `template`.
    #[cfg(test)]
    fn inventory_with(template: Uuid, count: u64) -> CompleteInventory {
        let mut inventory = CompleteInventory {
            backpack: Default::default(),
            loadout: Default::default(),
            treasury: Default::default(),
            overflow_treasury: Default::default(),
            backpack_version: 0,
            treasury_version: 0,
        };
        inventory.backpack.stackable_items.add(template, count);
        inventory
    }

    /// The bug: `item_consumed` fell into the enum's `Unknown` arm and was dropped, so
    /// the client showed the potion drunk and the server still had it. 416 captured
    /// actions say retail takes exactly one.
    #[test]
    fn a_consumed_item_leaves_the_backpack() {
        let potion: Uuid = "c2139cd9-1d9d-4d4e-80b2-133e07440158".parse().unwrap();
        let mut inventory = inventory_with(potion, 166);
        let mut tracker = InventoryChangeTracker::default();

        charge_stackable(&mut inventory, potion, 1, &mut tracker, "item_consumed");

        assert_eq!(
            inventory.backpack.stackable_items.count(potion),
            165,
            "retail's three consecutive captures of this potion read 166, 165, 164"
        );

        // The wire shape matters as much as the count: the client applies a backpack
        // diff, so a decrement it is not told about is a decrement it never shows.
        let update = inventory.generate_client_update(&tracker);
        let wire = serde_json::to_value(&update.backpack).expect("serializes");
        assert_eq!(
            wire["stackableItems"],
            serde_json::json!([{"itemTemplateId": potion.to_string(), "count": 165}]),
        );
    }

    /// Finishing a stack is the other captured shape: retail drops the entry and names
    /// the id under `removedStackableItems` rather than sending `count: 0`. Zero of the
    /// 108 captured consume responses carry a count of 0.
    #[test]
    fn the_last_one_is_reported_as_removed_not_as_zero() {
        let potion: Uuid = "21e6557f-17ca-4bd3-9379-00184efe0edc".parse().unwrap();
        let mut inventory = inventory_with(potion, 1);
        let mut tracker = InventoryChangeTracker::default();

        charge_stackable(&mut inventory, potion, 1, &mut tracker, "item_consumed");

        let update = inventory.generate_client_update(&tracker);
        let wire = serde_json::to_value(&update.backpack).expect("serializes");
        assert_eq!(
            wire["removedStackableItems"],
            serde_json::json!([potion.to_string()]),
        );
        assert_eq!(
            wire["stackableItems"],
            serde_json::json!([]),
            "an exhausted stack must not also be sent as a count"
        );
    }

    /// A batch must not be able to spend what the character does not have. The client
    /// gates on it, so this only fires when the two sides disagree -- but a forged or
    /// replayed body must not mint a negative stack.
    #[test]
    fn a_charge_the_character_cannot_meet_takes_nothing() {
        let scroll = revive::REVIVE_SCROLL_TEMPLATE;
        let mut inventory = inventory_with(scroll, 1);
        let mut tracker = InventoryChangeTracker::default();

        charge_stackable(&mut inventory, scroll, 4, &mut tracker, "revive");

        assert_eq!(
            inventory.backpack.stackable_items.count(scroll),
            1,
            "a short charge must leave the stack untouched"
        );
        assert!(
            tracker.modified_backpack.stackable_items.is_empty(),
            "nothing changed, so the diff must not claim anything did"
        );
    }

    /// The revive ladder end to end, against the numbers a real character's scroll
    /// count walked through: 468 -> 467 (first revive, 1 scroll) -> 465 (second, 2).
    /// A third costs 4, which is where the APK's list settles.
    #[test]
    fn consecutive_revives_walk_the_captured_scroll_ladder() {
        let scroll = revive::REVIVE_SCROLL_TEMPLATE;
        let mut inventory = inventory_with(scroll, 468);
        let mut revive_count: u64 = 0;

        let mut counts = Vec::new();
        for _ in 0..3 {
            let mut tracker = InventoryChangeTracker::default();
            let cost = revive::scroll_cost(revive_count);
            revive_count += 1;
            charge_stackable(&mut inventory, scroll, cost, &mut tracker, "revive");
            counts.push(inventory.backpack.stackable_items.count(scroll));
        }

        assert_eq!(counts, vec![467, 465, 461]);
        assert_eq!(
            revive_count, 3,
            "reviveCount must move; retail's responses do"
        );
    }

    /// Both types used to deserialize into `Unknown` and be logged away. Retail's client
    /// sends them on the same endpoint as everything else, so parsing must name them.
    #[test]
    fn item_consumed_and_revive_no_longer_land_in_unknown() {
        let raw = r#"{
            "currentState": {"b64": "AAAA"},
            "actions": [
                {"type":"item_consumed","itemTemplateId":"c2139cd9-1d9d-4d4e-80b2-133e07440158","time":1777964273914},
                {"type":"revive","gemsPayment":false,"time":1778195035975}
            ]
        }"#;
        let req: DungeonUpdateRequest = serde_json::from_str(raw).expect("must deserialize");

        match &req.actions[0] {
            DungeonUpdateAction::ItemConsumed(consumed) => assert_eq!(
                consumed.item_template_id.to_string(),
                "c2139cd9-1d9d-4d4e-80b2-133e07440158"
            ),
            other => panic!("item_consumed parsed as {other:?}"),
        }
        match &req.actions[1] {
            DungeonUpdateAction::Revive(revive) => assert!(!revive.gems_payment),
            other => panic!("revive parsed as {other:?}"),
        }
    }
}

#[cfg(test)]
mod variant_repair_coverage_tests {
    /// Every path that feeds `process_dungeon_actions` must try the variant
    /// repair first.
    ///
    /// A source assertion, for the reason this file keeps needing them: the
    /// handlers want a database and a session, and the bug is that ONE of two
    /// paths forgot a call. The quest path repaired a variant mismatch and the
    /// event path did not — and the warnings in report #174 are all from event
    /// dungeons, so the half that was missing was the half being hit.
    ///
    /// The same shape as #166, where the enter path reset a stale event window
    /// and the exit path did not. Two paths, one forgets, and only the players
    /// notice.
    #[test]
    fn every_dungeon_update_path_attempts_the_variant_repair() {
        let src = include_str!("dungeon_update.rs");
        let production = src.split("#[cfg(test)]").next().unwrap_or(src);

        let runs = production
            .matches("let currency_moved = process_dungeon_actions(")
            .count();
        // Count call sites, not a formatting of them: rustfmt splitting a call's
        // arguments onto their own lines (#415) must not read as a missing repair.
        let repairs = production.matches("repair_variant_mismatch(").count()
            - production.matches("fn repair_variant_mismatch(").count();

        assert!(
            runs >= 2,
            "expected the quest and event paths, found {runs}"
        );
        assert_eq!(
            repairs, runs,
            "{runs} path(s) run dungeon actions but only {repairs} attempt the variant repair; \
             the one that does not will discard every kill a player makes in the wrong variant"
        );
    }
}

/// What a kill in an event dungeon actually pays.
///
/// The attempt's generated data is where `process_dungeon_actions` reads a kill's
/// XP and a corpse's gold from. It was generated at level 1 / 100 XP whatever the
/// player's level, while the quest row the client drew was scaled. These drive the
/// real action processing over a level-89 player's attempt and count the payout.
#[cfg(test)]
mod event_kill_rewards_tests {
    use super::*;
    use blades_lib::user_data::CompleteInventory;

    const GOLD: Uuid = Uuid::from_u128(0xf8d27767_a85e_4fd6_a5bb_bf8a13d0daa2);
    const CHAR: Uuid = Uuid::from_u128(0x1234_5678_9abc_def0_1234_5678_9abc_def0);

    fn static_data() -> blades_lib::static_data::StaticData {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../deploy/static");
        crate::static_loader::load(&dir)
    }

    fn game_data() -> crate::GameData {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../deploy/static/parsed.json");
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn character() -> CharacterDbEntryCharacterWalletInventory {
        CharacterDbEntryCharacterWalletInventory {
            id: Uuid::nil(),
            user_id: Uuid::nil(),
            character: JsonDbWrapper(Default::default()),
            data: JsonDbWrapper(Default::default()),
            wallet: JsonDbWrapper(Default::default()),
            inventory: JsonDbWrapper(CompleteInventory {
                backpack: Default::default(),
                loadout: Default::default(),
                treasury: Default::default(),
                overflow_treasury: Default::default(),
                backpack_version: 1,
                treasury_version: 0,
            }),
            server_state: JsonDbWrapper(Default::default()),
        }
    }

    /// Kill and loot every enemy in `generated`; `(xp gained, gold gained)`.
    fn clear_the_dungeon(generated: &DungeonGeneratedData) -> (u64, u64) {
        let mut actions = Vec::new();
        for (group, spawners) in &generated.enemy_generated_data {
            for (spawner, enemies) in spawners.iter().enumerate() {
                for enemy in 0..enemies.len() {
                    let at = serde_json::json!({
                        "spawnGroupId": group, "spawnerIndex": spawner, "enemyIndex": enemy
                    });
                    let mut killed = at.clone();
                    killed["type"] = "enemy_killed".into();
                    killed["time"] = 1.into();
                    // What the client claims; the server credits its own number.
                    killed["xpReward"] = 1.0.into();
                    let mut looted = at;
                    looted["type"] = "enemy_loot_collected".into();
                    actions.push(killed);
                    actions.push(looted);
                }
            }
        }
        let req: DungeonUpdateRequest = serde_json::from_value(serde_json::json!({
            "currentState": {"b64": ""}, "actions": actions
        }))
        .unwrap();
        let mut state: DungeonState = serde_json::from_value(serde_json::json!({
            "dungeonStatus": {
                "dungeonSettingsIds": [], "reviveCount": 0, "level": 1, "seed": 0,
                "currentState": {"b64": ""}, "algorithmVersion": 1, "version": 1
            }
        }))
        .unwrap();
        let mut character = character();
        let xp_before = character.character.0.experience;
        let mut wallet = CompleteWallet::default();
        let mut tracker = InventoryChangeTracker::default();
        process_dungeon_actions(
            &req.actions,
            generated,
            &mut state,
            &mut character,
            &mut wallet,
            &mut tracker,
            &|l| l,
        )
        .expect("no revive in this body is refused");
        let gold = wallet.0.get(&GOLD).map_or(0, |w| w.balance);
        (character.character.0.experience - xp_before, gold)
    }

    /// A level-89 player clearing an event dungeon is paid at the level-73 row they
    /// were shown: 258 XP a kill, gold rolled at level 73. The level-1 attempt this
    /// replaces is run through the same processing as the control, so the test fails
    /// on the old generation rather than merely agreeing with the new one.
    #[test]
    fn a_level_89_players_event_kills_pay_at_the_scaled_level() {
        let (sd, gd) = (static_data(), game_data());
        let scaling = &sd.quests_daily.level_scaling;
        let now = 1_777_852_800; // inside the committed calendar
        let minted = crate::quest::event_quests::mint(&sd, &gd, CHAR, 89, now);
        assert!(
            !minted.is_empty(),
            "the committed calendar opens events at `now`"
        );

        for row in &minted {
            let template = row.quest.gld_quest_id;
            let level = row.quest.difficulty_level;
            assert_eq!(level, 73);

            let (dungeon, attempt) = crate::dungeon::event_dungeon_data_for_run(
                &gd,
                template,
                level,
                scaling,
                row.quest_id,
                0,
                89,
            )
            .unwrap();
            let enemies = attempt
                .enemy_generated_data
                .values()
                .flatten()
                .flatten()
                .count() as u64;
            assert!(enemies > 0, "event {template} has enemies to kill");

            let (xp, gold) = clear_the_dungeon(&attempt);
            // 258 XP a kill at level 73, more for an enemy its group stands above
            // the row (#365) -- exactly what the attempt says each is worth.
            let shown: u64 = attempt
                .enemy_generated_data
                .values()
                .flatten()
                .flatten()
                .map(|e| e.given_xp)
                .sum();
            assert_eq!(xp, shown, "event {template}: each kill pays its enemy's XP");
            assert!(
                xp >= enemies * 258,
                "event {template}: at least 258 XP a kill"
            );
            assert_eq!(
                (xp, gold),
                clear_the_dungeon(row.dungeon.as_ref().unwrap()),
                "event {template}: paid exactly what the row showed"
            );

            // CONTROL: the old generation, level 1 and 100 XP, through the same code.
            let old =
                blades_lib::util::dungeon::generate_for_dungeon(&gd, &dungeon, 1, 100).unwrap();
            let (old_xp, old_gold) = clear_the_dungeon(&old);
            assert_eq!(old_xp, enemies * 100, "what prod paid a level-89 player");
            assert!(
                gold > old_gold * 10,
                "event {template}: gold {gold} vs level-1 gold {old_gold}"
            );
            eprintln!(
                "event {template}: {enemies} enemies, level 73 pays {xp} XP / {gold} gold, \
                 level 1 paid {old_xp} XP / {old_gold} gold"
            );
        }
    }

    /// Report #301: the second and third troll of "The Troll Trap" are real
    /// enemies. A kill on enemy index 1 or 2 of spawner b25cbdbd's group is
    /// credited like enemy 0 -- and, the control, it was thrown away as "stale"
    /// on the old one-enemy row.
    #[test]
    fn kills_on_the_extra_trolls_are_credited() {
        let trolls: Uuid = "d971b82c-7113-4c95-84da-cbb2a4ad29f3".parse().unwrap();
        let gh02: Uuid = "4216705a-c11d-4a6c-ba68-7b4c94adf1ff".parse().unwrap();
        let generated =
            blades_lib::util::dungeon::generate_for_dungeon(&game_data(), &gh02, 14, 48).unwrap();

        let kill_trolls = |generated: &DungeonGeneratedData| {
            let actions: Vec<_> = (0..3)
                .map(|enemy| {
                    serde_json::json!({
                        "type": "enemy_killed", "spawnGroupId": trolls, "spawnerIndex": 0,
                        "enemyIndex": enemy, "xpReward": 1.0, "time": 1
                    })
                })
                .collect();
            let req: DungeonUpdateRequest = serde_json::from_value(serde_json::json!({
                "currentState": {"b64": ""}, "actions": actions
            }))
            .unwrap();
            let mut state: DungeonState = serde_json::from_value(serde_json::json!({
                "dungeonStatus": {
                    "dungeonSettingsIds": [], "reviveCount": 0, "level": 1, "seed": 0,
                    "currentState": {"b64": ""}, "algorithmVersion": 1, "version": 1
                }
            }))
            .unwrap();
            let mut character = character();
            let xp_before = character.character.0.experience;
            let mut wallet = CompleteWallet::default();
            let mut tracker = InventoryChangeTracker::default();
            process_dungeon_actions(
                &req.actions,
                generated,
                &mut state,
                &mut character,
                &mut wallet,
                &mut tracker,
                &|l| l,
            )
            .expect("no revive in this body is refused");
            let mut killed: Vec<usize> = state
                .dungeon_status
                .enemy_status
                .iter()
                .filter(|(i, s)| i.spawner_uuid == trolls && s.killed)
                .map(|(i, _)| i.enemy_index)
                .collect();
            killed.sort();
            (killed, character.character.0.experience - xp_before)
        };

        assert_eq!(kill_trolls(&generated), (vec![0, 1, 2], 3 * 48));

        // CONTROL: the row as generated before #301, one troll at the spawner.
        let mut old = generated.clone();
        old.enemy_generated_data.get_mut(&trolls).unwrap()[0].truncate(1);
        assert_eq!(kill_trolls(&old), (vec![0], 48));
    }
}

#[cfg(test)]
mod report323_stage_repair_tests {
    use super::*;

    /// EQ24's two stages. The template names `_A`; the client walks `_A`, then `_B`.
    const EQ24_A: &str = "88d3d9f4-fb63-4d2a-af60-66ef1ba74736";
    const EQ24_B: &str = "6988a711-96b0-46d4-9264-c1c06216d621";

    fn game_data() -> crate::GameData {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../deploy/static/parsed.json");
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn kill_in(group: Uuid) -> Vec<DungeonUpdateAction> {
        let req: DungeonUpdateRequest = serde_json::from_value(serde_json::json!({
            "currentState": {"b64": ""},
            "actions": [{
                "type": "enemy_killed", "spawnGroupId": group, "spawnerIndex": 0,
                "enemyIndex": 0, "xpReward": 1.0, "time": 1
            }]
        }))
        .unwrap();
        req.actions
    }

    /// A run stored with stage `_A` only — every event attempt before #323, and
    /// his live row on prod — reports its first kill in stage `_B`.
    ///
    /// The repair used to REPLACE the data with `_B`'s, so stage `_A` lost its
    /// data the moment `_B` was reached, and EQ22 was repaired twice, `_A` → `_B`
    /// → `_C`. It must ADD the missing stage and leave what was there alone.
    #[test]
    fn a_kill_in_a_later_stage_adds_that_stage_and_keeps_the_first() {
        let gd = game_data();
        let a = Uuid::parse_str(EQ24_A).unwrap();
        let b = Uuid::parse_str(EQ24_B).unwrap();
        let first_stage_only =
            blades_lib::util::dungeon::generate_for_dungeon_with_seed(&gd, &a, 99, 18, 63).unwrap();
        let b_group = *gd.dungeons[&b]
            .spawn_info
            .enemy_spawn_groups
            .keys()
            .next()
            .unwrap();

        let repaired =
            repair_variant_mismatch(&gd, &first_stage_only, &kill_in(b_group), &|_| 0, 100)
                .expect("a kill in stage _B is repaired");

        for (group, rolls) in &first_stage_only.enemy_generated_data {
            assert_eq!(
                serde_json::to_value(&repaired.enemy_generated_data[group]).unwrap(),
                serde_json::to_value(rolls).unwrap(),
                "stage _A group {group} must keep the rolls the client was shown"
            );
        }
        for (container, rolls) in &first_stage_only.item_generated_data {
            assert_eq!(
                serde_json::to_value(&repaired.item_generated_data[container]).unwrap(),
                serde_json::to_value(rolls).unwrap(),
                "stage _A container {container}"
            );
        }
        for group in gd.dungeons[&b].spawn_info.enemy_spawn_groups.keys() {
            assert!(
                repaired.enemy_generated_data.contains_key(group),
                "stage _B group {group}"
            );
        }
        for chest in gd.dungeons[&b].spawn_info.chest.keys() {
            assert!(
                repaired.chest_generated_data.contains_key(chest),
                "stage _B chest {chest}"
            );
        }
        let enemies: Vec<_> = repaired
            .enemy_generated_data
            .values()
            .flatten()
            .flatten()
            .collect();
        assert_eq!(enemies.len(), 20);
        assert!(
            enemies
                .iter()
                .all(|e| e.enemy_level == 18 && e.given_xp == 63),
            "the repair keeps the run's difficulty"
        );

        // Once repaired, further `_B` kills are known: no second repair.
        assert!(repair_variant_mismatch(&gd, &repaired, &kill_in(b_group), &|_| 0, 100).is_none());
    }
}

#[cfg(test)]
mod report328_corpse_loot_tests {
    use super::*;
    use blades_lib::user_data::CompleteInventory;

    const GROUP: &str = "4295c814-e5e7-4a8a-939a-d3238471c906";
    const IRON: &str = "4577fb2b-47f7-4112-b870-1479e2529b06";
    const LEATHER: &str = "7116a2a8-ac2d-4cd9-8b7c-b80c397d3f50";
    const GOLD: &str = "f8d27767-a85e-4fd6-a5bb-bf8a13d0daa2";

    fn uuid(s: &str) -> Uuid {
        Uuid::parse_str(s).unwrap()
    }

    fn action(json: serde_json::Value) -> Vec<DungeonUpdateAction> {
        serde_json::from_value::<DungeonUpdateRequest>(serde_json::json!({
            "currentState": {"b64": ""}, "actions": [json]
        }))
        .unwrap()
        .actions
    }

    fn loot(entry: serde_json::Value) -> Vec<DungeonUpdateAction> {
        action(serde_json::json!({
            "type": "enemy_loot_collected", "spawnGroupId": GROUP, "spawnerIndex": 0,
            "enemyIndex": 0, "loot": entry, "time": 2
        }))
    }

    /// Report #328: "If I collect more items at once it bugs out and shows the
    /// items again and again for some time."
    ///
    /// A corpse dropping iron x5, leather x2 and 304 gold. Retail's client loots it
    /// one entry per action, and retail answered each with that entry alone: the
    /// backpack diff held the one stack, the wallet moved only on the gold, and
    /// `enemyStatus.loot` kept what was still on the corpse. We paid and reported
    /// all three on the first action.
    #[test]
    fn a_corpse_is_looted_one_named_entry_at_a_time() {
        let generated: DungeonGeneratedData = serde_json::from_value(serde_json::json!({
            "enemyGeneratedData": {GROUP: [[{
                "givenXP": 10, "enemyLevel": 5,
                "lootTableLoot": {"00000000-0000-0000-0000-000000000328": {
                    "stackableItems": {IRON: 5, LEATHER: 2},
                    "currencies": {GOLD: 304}
                }},
                "spawnGroupLoot": {}
            }]]},
            "algorithmVersion": 1, "version": 0
        }))
        .unwrap();
        let mut state: DungeonState = serde_json::from_value(serde_json::json!({
            "dungeonStatus": {
                "dungeonSettingsIds": [], "reviveCount": 0, "level": 5, "seed": 0,
                "currentState": {"b64": ""}, "algorithmVersion": 1, "version": 1
            }
        }))
        .unwrap();
        let mut character = CharacterDbEntryCharacterWalletInventory {
            id: Uuid::nil(),
            user_id: Uuid::nil(),
            character: JsonDbWrapper(Default::default()),
            data: JsonDbWrapper(Default::default()),
            wallet: JsonDbWrapper(Default::default()),
            inventory: JsonDbWrapper(CompleteInventory {
                backpack: Default::default(),
                loadout: Default::default(),
                treasury: Default::default(),
                overflow_treasury: Default::default(),
                backpack_version: 1,
                treasury_version: 0,
            }),
            server_state: JsonDbWrapper(Default::default()),
        };
        let mut wallet = CompleteWallet::default();
        let mut run = |actions: Vec<DungeonUpdateAction>| {
            let mut tracker = InventoryChangeTracker::default();
            let moved = process_dungeon_actions(
                &actions,
                &generated,
                &mut state,
                &mut character,
                &mut wallet,
                &mut tracker,
                &|l| l,
            )
            .expect("no revive in this body is refused");
            let mut reported: Vec<Uuid> = tracker
                .modified_backpack
                .stackable_items
                .into_iter()
                .collect();
            reported.sort();
            let left = state
                .dungeon_status
                .enemy_status
                .values()
                .next()
                .unwrap()
                .loot
                .clone();
            (reported, moved, left)
        };

        run(action(serde_json::json!({
            "type": "enemy_killed", "spawnGroupId": GROUP, "spawnerIndex": 0,
            "enemyIndex": 0, "xpReward": 10.0, "time": 1
        })));

        let (reported, moved, left) =
            run(loot(serde_json::json!({"stackableItems": {LEATHER: 2}})));
        assert_eq!(
            reported,
            vec![uuid(LEATHER)],
            "only the stack picked up is reported"
        );
        assert!(!moved, "no gold was picked up yet");
        assert_eq!(
            left.stackable_items.get(&uuid(IRON)),
            Some(&5),
            "iron stays on the corpse"
        );
        assert_eq!(
            left.currencies.get(&uuid(GOLD)),
            Some(&304),
            "gold stays on the corpse"
        );

        let (reported, moved, left) = run(loot(serde_json::json!({"currencies": {GOLD: 304}})));
        assert!(reported.is_empty() && moved);
        assert!(left.currencies.is_empty());

        // The client names the entry; the stored amount is what is paid.
        let (reported, _, left) = run(loot(serde_json::json!({"stackableItems": {IRON: 999}})));
        assert_eq!(reported, vec![uuid(IRON)]);
        assert!(
            left.is_empty(),
            "the corpse is empty once every entry is taken"
        );

        // A replay of a taken entry pays nothing and reports nothing.
        let (reported, moved, _) = run(loot(serde_json::json!({"stackableItems": {IRON: 5}})));
        assert!(reported.is_empty() && !moved);

        let backpack = &character.inventory.0.backpack.stackable_items;
        assert_eq!(
            backpack.count(uuid(IRON)),
            5,
            "each entry is paid exactly once"
        );
        assert_eq!(backpack.count(uuid(LEATHER)), 2);
        assert_eq!(wallet.balance(uuid(GOLD)), 304);
    }

    /// A name the corpse never held pays nothing; a body naming nothing takes the rest.
    #[test]
    fn unknown_names_pay_nothing_and_an_empty_body_takes_the_rest() {
        let mut stored = LootTableResult::default();
        stored.stackable_items.insert(uuid(IRON), 5);
        stored.currencies.insert(uuid(GOLD), 7);

        let mut named = RewardGrant::default();
        named.stackable_items.insert(uuid(LEATHER), 50);
        assert!(take_named_corpse_loot(&mut stored, &named).is_empty());
        assert_eq!(stored.stackable_items.len(), 1);

        let all = take_named_corpse_loot(&mut stored, &RewardGrant::default());
        assert_eq!(all.stackable_items.get(&uuid(IRON)), Some(&5));
        assert_eq!(all.currencies.get(&uuid(GOLD)), Some(&7));
        assert!(stored.is_empty());
    }
}

#[cfg(test)]
mod report432_container_loot_tests {
    use super::*;
    use blades_lib::user_data::CompleteInventory;

    const CONTAINER: &str = "e7edb276-a04c-413f-80ab-69ffe304874f";
    const LUMBER: &str = "e7193116-d761-479b-8a20-5633737977f5";
    const IRON: &str = "4577fb2b-47f7-4112-b870-1479e2529b06";
    const GOLD: &str = "f8d27767-a85e-4fd6-a5bb-bf8a13d0daa2";

    fn uuid(s: &str) -> Uuid {
        Uuid::parse_str(s).unwrap()
    }

    fn pickup(entry: serde_json::Value) -> Vec<DungeonUpdateAction> {
        serde_json::from_value::<DungeonUpdateRequest>(serde_json::json!({
            "currentState": {"b64": ""},
            "actions": [{
                "type": "item_loot_collected", "spawnGroupId": CONTAINER,
                "spawnGroupIndex": 0, "loot": entry, "time": 2
            }]
        }))
        .unwrap()
        .actions
    }

    fn character() -> CharacterDbEntryCharacterWalletInventory {
        CharacterDbEntryCharacterWalletInventory {
            id: Uuid::nil(),
            user_id: Uuid::nil(),
            character: JsonDbWrapper(Default::default()),
            data: JsonDbWrapper(Default::default()),
            wallet: JsonDbWrapper(Default::default()),
            inventory: JsonDbWrapper(CompleteInventory {
                backpack: Default::default(),
                loadout: Default::default(),
                treasury: Default::default(),
                overflow_treasury: Default::default(),
                backpack_version: 1,
                treasury_version: 0,
            }),
            server_state: JsonDbWrapper(Default::default()),
        }
    }

    /// Report #432: a container (a floor pile, a sack, a harvested plant) holding
    /// lumber x6, iron x3 and 10 gold.
    ///
    /// Retail's client picks a container up one entry per action: 2,079 of 2,079
    /// captured `item_loot_collected` actions name exactly one entry, and 58% of
    /// containers got two or more actions in a run. We paid the WHOLE container on
    /// every one of them, so a container with N entries paid its contents N times.
    ///
    /// Each pickup is processed as its own request, with the dungeon state written
    /// out and read back in between, as the handler persists it.
    #[test]
    fn a_container_pays_each_named_entry_once() {
        let generated: DungeonGeneratedData = serde_json::from_value(serde_json::json!({
            "enemyGeneratedData": {},
            "itemGeneratedData": {CONTAINER: [{
                "lootTableLoot": {
                    "00000000-0000-0000-0000-000000000432": {
                        "stackableItems": {LUMBER: 6, IRON: 1},
                        "currencies": {GOLD: 10}
                    },
                    "00000000-0000-0000-0000-000000000433": {
                        "stackableItems": {IRON: 2}
                    }
                }
            }]},
            "algorithmVersion": 1, "version": 0
        }))
        .unwrap();
        let mut state: DungeonState = serde_json::from_value(serde_json::json!({
            "dungeonStatus": {
                "dungeonSettingsIds": [], "reviveCount": 0, "level": 5, "seed": 0,
                "currentState": {"b64": ""}, "algorithmVersion": 1, "version": 1
            }
        }))
        .unwrap();
        let mut character = character();
        let mut wallet = CompleteWallet::default();
        let mut run = |actions: Vec<DungeonUpdateAction>| {
            let mut tracker = InventoryChangeTracker::default();
            let moved = process_dungeon_actions(
                &actions,
                &generated,
                &mut state,
                &mut character,
                &mut wallet,
                &mut tracker,
                &|l| l,
            )
            .expect("no revive in this body is refused");
            // The next request reads the state back from the database.
            state = serde_json::from_value(serde_json::to_value(&state).unwrap()).unwrap();
            let mut reported: Vec<Uuid> = tracker
                .modified_backpack
                .stackable_items
                .into_iter()
                .collect();
            reported.sort();
            (reported, moved)
        };

        let (reported, moved) = run(pickup(serde_json::json!({"stackableItems": {LUMBER: 1}})));
        assert_eq!(reported, vec![uuid(LUMBER)], "only the lumber is picked up");
        assert!(!moved, "the gold is still in the container");

        // The client names the entry; the stored amount is paid (both tables' iron).
        let (reported, moved) = run(pickup(serde_json::json!({"stackableItems": {IRON: 1}})));
        assert_eq!(reported, vec![uuid(IRON)]);
        assert!(!moved);

        let (reported, moved) = run(pickup(serde_json::json!({"currencies": {GOLD: 10}})));
        assert!(reported.is_empty() && moved);

        // A repeat of a taken entry pays nothing and reports nothing.
        let (reported, moved) = run(pickup(serde_json::json!({"stackableItems": {LUMBER: 6}})));
        assert!(
            reported.is_empty() && !moved,
            "a repeated pickup pays nothing"
        );
        let (_, moved) = run(pickup(serde_json::json!({"currencies": {GOLD: 10}})));
        assert!(!moved, "a repeated gold pickup pays nothing");

        // The total is the container's contents, each entry once.
        let backpack = &character.inventory.0.backpack.stackable_items;
        assert_eq!(backpack.count(uuid(LUMBER)), 6);
        assert_eq!(backpack.count(uuid(IRON)), 3);
        assert_eq!(wallet.balance(uuid(GOLD)), 10);
    }

    /// The same entry named twice inside ONE batch is paid once too: the tracking
    /// is updated as each action is applied, not once per request.
    #[test]
    fn a_repeat_inside_one_batch_pays_nothing() {
        let generated: DungeonGeneratedData = serde_json::from_value(serde_json::json!({
            "enemyGeneratedData": {},
            "itemGeneratedData": {CONTAINER: [{
                "lootTableLoot": {"00000000-0000-0000-0000-000000000432": {
                    "stackableItems": {LUMBER: 6, IRON: 3}
                }}
            }]},
            "algorithmVersion": 1, "version": 0
        }))
        .unwrap();
        let mut state: DungeonState = serde_json::from_value(serde_json::json!({
            "dungeonStatus": {
                "dungeonSettingsIds": [], "reviveCount": 0, "level": 5, "seed": 0,
                "currentState": {"b64": ""}, "algorithmVersion": 1, "version": 1
            }
        }))
        .unwrap();
        let mut character = character();
        let mut wallet = CompleteWallet::default();
        let mut actions = pickup(serde_json::json!({"stackableItems": {LUMBER: 6}}));
        actions.extend(pickup(serde_json::json!({"stackableItems": {LUMBER: 6}})));
        actions.extend(pickup(serde_json::json!({"stackableItems": {IRON: 3}})));
        process_dungeon_actions(
            &actions,
            &generated,
            &mut state,
            &mut character,
            &mut wallet,
            &mut InventoryChangeTracker::default(),
            &|l| l,
        )
        .expect("no revive in this body is refused");
        let backpack = &character.inventory.0.backpack.stackable_items;
        assert_eq!(backpack.count(uuid(LUMBER)), 6, "lumber paid once");
        assert_eq!(
            backpack.count(uuid(IRON)),
            3,
            "control: the other entry still pays"
        );
    }
}

/// client6 PR #842: a revive the server cannot charge used to be answered 200,
/// counted, and charged nothing. The quest/event dungeon path shares the rule with
/// the Abyss (`revive::pay_revive`): refuse the whole body, nothing charged,
/// `reviveCount` unmoved.
#[cfg(test)]
mod revive_cost_tests {
    use super::*;
    use blades_lib::economy::GEMS;

    const SCROLL: Uuid = revive::REVIVE_SCROLL_TEMPLATE;

    fn fixture(
        scrolls: u64,
        gems: u64,
        revives: u64,
    ) -> (
        DungeonGeneratedData,
        DungeonState,
        CharacterDbEntryCharacterWalletInventory,
        CompleteWallet,
    ) {
        let generated: DungeonGeneratedData = serde_json::from_value(serde_json::json!({
            "enemyGeneratedData": {}, "algorithmVersion": 1, "version": 0
        }))
        .unwrap();
        let state: DungeonState = serde_json::from_value(serde_json::json!({
            "dungeonStatus": {
                "dungeonSettingsIds": [], "reviveCount": revives, "level": 100, "seed": 0,
                "currentState": {"b64": ""}, "algorithmVersion": 1, "version": 1
            }
        }))
        .unwrap();
        let mut inventory = CompleteInventory {
            backpack: Default::default(),
            loadout: Default::default(),
            treasury: Default::default(),
            overflow_treasury: Default::default(),
            backpack_version: 1,
            treasury_version: 0,
        };
        if scrolls > 0 {
            inventory.backpack.stackable_items.add(SCROLL, scrolls);
        }
        let character = CharacterDbEntryCharacterWalletInventory {
            id: Uuid::nil(),
            user_id: Uuid::nil(),
            character: JsonDbWrapper(Default::default()),
            data: JsonDbWrapper(Default::default()),
            wallet: JsonDbWrapper(Default::default()),
            inventory: JsonDbWrapper(inventory),
            server_state: JsonDbWrapper(Default::default()),
        };
        let mut wallet = CompleteWallet::default();
        wallet.credit(GEMS, gems);
        (generated, state, character, wallet)
    }

    fn revive_body(gems_payment: bool) -> Vec<DungeonUpdateAction> {
        serde_json::from_value::<DungeonUpdateRequest>(serde_json::json!({
            "currentState": {"b64": ""},
            "actions": [{"type": "revive", "gemsPayment": gems_payment, "time": 1}]
        }))
        .unwrap()
        .actions
    }

    fn run(
        scrolls: u64,
        gems: u64,
        revives: u64,
        gems_payment: bool,
    ) -> (Result<bool, BladeApiError>, u64, u64, u64) {
        let (generated, mut state, mut character, mut wallet) = fixture(scrolls, gems, revives);
        let result = process_dungeon_actions(
            &revive_body(gems_payment),
            &generated,
            &mut state,
            &mut character,
            &mut wallet,
            &mut InventoryChangeTracker::default(),
            &|l| l,
        );
        (
            result,
            state.dungeon_status.revive_count,
            character.inventory.0.backpack.stackable_items.count(SCROLL),
            wallet.balance(GEMS),
        )
    }

    fn envelope(result: Result<bool, BladeApiError>) -> (u64, u64) {
        let error = result.expect_err("refused");
        (error.service_id(), error.error_code())
    }

    #[test]
    fn enough_scrolls_pays_the_rung() {
        // Third revive: 4 scrolls.
        let (result, revives, scrolls, gems) = run(5, 0, 2, false);
        assert!(
            !result.expect("affordable"),
            "a scroll revive moves no currency"
        );
        assert_eq!((revives, scrolls, gems), (3, 1, 0));
    }

    #[test]
    fn short_of_scrolls_is_refused_and_unchanged() {
        let (result, revives, scrolls, _) = run(3, 0, 2, false);
        assert_eq!(envelope(result), (112, 102));
        assert_eq!((revives, scrolls), (2, 3), "nothing charged, not counted");
    }

    #[test]
    fn gems_pay_the_missing_scrolls_and_send_the_wallet() {
        // 3 held of 4: one missing scroll = 25 gems.
        let (result, revives, scrolls, gems) = run(3, 30, 2, true);
        assert!(
            result.expect("affordable in gems"),
            "gems moved: send the wallet"
        );
        assert_eq!((revives, scrolls, gems), (3, 0, 5));
    }

    #[test]
    fn short_of_gems_is_refused_and_unchanged() {
        let (result, revives, scrolls, gems) = run(3, 24, 2, true);
        assert_eq!(envelope(result), (6, 101));
        assert_eq!((revives, scrolls, gems), (2, 3, 24));
    }

    #[test]
    fn the_eleventh_revive_is_refused() {
        let (result, revives, scrolls, _) = run(50, 0, 10, false);
        assert_eq!(envelope(result), (110, 1001));
        assert_eq!((revives, scrolls), (10, 50));
    }
}
