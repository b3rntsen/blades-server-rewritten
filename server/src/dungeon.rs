use crate::{
    BladeApiError, ServerGlobal,
    event_quests::{EventCompletion, EventQuestData},
    json_db::JsonDbWrapper,
    models::{QuestDbEntry, QuestDbEntryDungeonStateAndInitialState},
    quest::jobs_gen,
    session::SessionLookedUpMaybe,
    util::check_permission_for_character_and_get_it,
};
use actix_web::{
    get,
    http::StatusCode,
    post,
    web::{self, Json},
};
use blades_lib::game_data::GameData;
use blades_lib::static_data::QuestLevelScaling;
use blades_lib::user_data::{
    B64EncodedData, CompleteCharacterWithIdWithoutData, DungeonGeneratedData,
    DungeonGeneratedDataWithId, DungeonState, DungeonStatus, ObjectiveStatus, Quest, QuestStatus,
    QuestWithId,
};
use blades_lib::util::dungeon::run_loot_seed;
use diesel;
use diesel::{
    BoolExpressionMethods, ExpressionMethods, QueryDsl, SelectableHelper, associations::HasTable,
    prelude::*,
};
use diesel_async::{
    AsyncConnection, AsyncPgConnection, RunQueryDsl, scoped_futures::ScopedFutureExt,
};
use rand;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use uuid::Uuid;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DungeonResponseEntry {
    quest_id: Uuid,
    initial_state: B64EncodedData,
    status: DungeonStatus,
    remaining_entries: Option<i32>,
    max_entries: Option<i32>,
}

#[derive(Serialize)]
pub struct DungeonResponse {
    dungeons: Vec<DungeonResponseEntry>,
}

#[derive(Debug, Queryable, Selectable)]
#[diesel(table_name = crate::schema::event_dungeons)]
pub struct EventDungeonEntryInfo {
    pub id: Uuid,
    pub dungeon_id: Uuid,
    pub dungeon_state: Option<serde_json::Value>,
    pub initial_state: Option<serde_json::Value>,
    pub entered_at: chrono::NaiveDateTime,
    pub entry_count: i32,
    pub expires_at: Option<chrono::NaiveDateTime>,
    pub max_entries: i32,
}

#[derive(Debug, Clone, Insertable, Queryable, Selectable)]
#[diesel(table_name = crate::schema::event_dungeons)]
pub struct EventDungeonDbEntry {
    pub id: Uuid,
    pub character_id: Uuid,
    pub event_id: Uuid,
    pub dungeon_id: Uuid,
    pub dungeon_state: Option<serde_json::Value>,
    pub initial_state: Option<serde_json::Value>,
    pub generated_data: serde_json::Value,
    pub entered_at: chrono::NaiveDateTime,
    pub expires_at: Option<chrono::NaiveDateTime>,
    pub entry_count: i32,
    pub max_entries: i32,
}

#[get("/blades.bgs.services/api/game/v1/public/characters/{character_id}/dungeons")]
pub async fn get_dungeons(
    path: web::Path<Uuid>,
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
) -> Result<Json<DungeonResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let character_id_normal = path.into_inner();
    let mut conn = app_state.db_pool.get().await.unwrap();

    let _ = check_permission_for_character_and_get_it(
        &mut *conn,
        &session.session,
        character_id_normal,
    )
    .await?;

    // Get quest dungeons
    let ongoing_quest_query = {
        use crate::schema::quests::dsl::*;
        quests::table()
            .filter(
                character_id
                    .eq(character_id_normal)
                    .and(dungeon_state.is_not_null())
                    .and(initial_state.is_not_null()),
            )
            .select(QuestDbEntryDungeonStateAndInitialState::as_select())
            .load(&mut conn)
            .await?
    };

    let mut dungeons: Vec<DungeonResponseEntry> = ongoing_quest_query
        .into_iter()
        .map(|entry| DungeonResponseEntry {
            quest_id: entry.id,
            initial_state: entry.initial_state.unwrap().0,
            status: entry.dungeon_state.unwrap().0.dungeon_status,
            // Regular quests don't have entry limits, so set to None
            remaining_entries: None,
            max_entries: None,
        })
        .collect();

    // Also get event dungeons
    let event_dungeons_query = {
        use crate::schema::event_dungeons::dsl::*;
        event_dungeons::table()
            .filter(
                character_id
                    .eq(character_id_normal)
                    .and(dungeon_state.is_not_null())
                    .and(initial_state.is_not_null()),
            )
            .select(EventDungeonEntryInfo::as_select())
            .load(&mut conn)
            .await?
    };

    // Convert event dungeons to the same response format, listed under the quest
    // INSTANCE id like retail (see `event_instances_by_template`).
    let instance_of = event_instances_by_template(&mut conn, character_id_normal).await?;
    for entry in event_dungeons_query {
        if let (Some(state_value), Some(initial_value)) = (entry.dungeon_state, entry.initial_state)
        {
            let state: DungeonState = serde_json::from_value(state_value)
                .map_err(|_| BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, 20001, 3))?;
            let initial: B64EncodedData = serde_json::from_value(initial_value)
                .map_err(|_| BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, 20001, 3))?;
            dungeons.push(DungeonResponseEntry {
                quest_id: instance_of
                    .get(&entry.dungeon_id)
                    .copied()
                    .unwrap_or(entry.id),
                initial_state: initial,
                status: state.dungeon_status,
                remaining_entries: Some(entry.max_entries - entry.entry_count),
                max_entries: Some(entry.max_entries),
            });
        }
    }

    Ok(Json(DungeonResponse { dungeons }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EnterDungeonRequest {
    dungeon_instance: Option<B64EncodedData>,
    current_state: B64EncodedData,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct EnterDungeonResponse {
    dungeon_status: DungeonStatus,
}

/// Retail's exit body: `{"restart": bool}`.
///
/// 215 of 215 distinct captured exits carry exactly that one key, 4 of them `true`.
/// We never read it, so a player who died and chose to restart was answered as if
/// they had walked out: the attempt was cleared (and, on an event, a tier was paid),
/// the client got no `dungeonStatus` to restart with, and its follow-up resume
/// `enter` found nothing and 400'd — "the quest spins and won't start again".
///
/// Parsed leniently: a missing or unreadable body is an ordinary exit. Rejecting it
/// would strand exactly the player an exit exists to release.
#[derive(Deserialize, Default, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
struct ExitDungeonRequest {
    #[serde(default)]
    restart: bool,
}

impl ExitDungeonRequest {
    fn parse(body: &[u8]) -> Self {
        serde_json::from_slice(body).unwrap_or_default()
    }
}

/// What retail's exit returns. Every shape carries `character`, with
/// `currentQuestDungeon: null`; the rest depends on how the attempt stands (see
/// [`exit_quest_dungeon`]).
///
/// `character` is NOT `CompleteCharacterWithIdAndData`: retail's body carries the
/// character's own fields and `id`, and NO `data` key. Verified against the smallest
/// captured response (982 B), which ends `…"nameValidated":true}}` with nothing after
/// the character object.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ExitDungeonResponse {
    /// The attempt that is still alive: after a restart, or after leaving one that
    /// was never completed.
    #[serde(skip_serializing_if = "Option::is_none")]
    dungeon_status: Option<DungeonStatus>,
    character: CompleteCharacterWithIdWithoutData,
    /// A finished event attempt: the instance's data for its next run.
    #[serde(skip_serializing_if = "Option::is_none")]
    dungeon_generated_data_list: Option<Vec<DungeonGeneratedDataWithId>>,
    /// A finished event attempt with tiers left: the instance, reset for its next run.
    #[serde(skip_serializing_if = "Option::is_none")]
    game_event_quest: Option<QuestWithId>,
    /// A finished event attempt that used the last tier.
    #[serde(skip_serializing_if = "Option::is_none")]
    game_event_quest_finished: Option<QuestWithId>,
}

impl ExitDungeonResponse {
    fn character_only(character: CompleteCharacterWithIdWithoutData) -> Self {
        Self {
            dungeon_status: None,
            character,
            dungeon_generated_data_list: None,
            game_event_quest: None,
            game_event_quest_finished: None,
        }
    }
}

/// Leave the current quest dungeon.
///
/// Reported as tracker #83. We served `dungeons/current/enter` and
/// `dungeons/current/update` but not `exit`, so the client got a 404 where retail
/// answered — 592 retail 200s exist for this route in the capture DB (982 B to
/// 60 KB) against our own 404s.
///
/// **Whether the attempt ends depends on whether it was COMPLETED**, i.e. whether
/// `/complete` answered for it, not on the exit alone. The 215 distinct retail
/// exits split without exception:
///
/// | attempt | `restart` | n | response | afterwards |
/// |---|---|---|---|---|
/// | completed | false | 127 | `{character, dungeonGeneratedDataList, gameEventQuest}` | event run ended |
/// | completed | false | 28 | `{character, gameEventQuestFinished}` | event exhausted |
/// | completed | false | 53 | `{character}` | ordinary run ended |
/// | not completed | false | 3 | `{character, dungeonStatus}` | attempt KEPT |
/// | not completed | true | 4 | `{character, dungeonStatus}` | attempt KEPT, restarted |
///
/// and every one of the 7 captured resume `enter`s (no `dungeonInstance`) follows
/// one of those 7 kept attempts, 7/7 answered 200. Clearing every attempt on exit
/// — what this did — is why a restart after death came back to a 400.
///
/// Nothing is paid here. Rewards arrive on `/complete` (217/217 captured responses
/// carry `reward`) and never on exit (0/216).
///
/// Every shape clears the character's `current_quest_dungeon`, in the same
/// transaction as the attempt's own row, so the client and the server cannot
/// disagree about whether the player is still inside.
///
/// Idempotent on purpose: exiting a dungeon that is already gone returns the
/// character rather than erroring. The client retries this on a dropped connection,
/// and a second 4xx would strand the very player the retry is meant to rescue.
#[post(
    "/blades.bgs.services/api/game/v1/public/characters/{character_id}/quests/{quest_id}/dungeons/current/exit"
)]
pub async fn exit_quest_dungeon(
    path: web::Path<(Uuid, Uuid)>,
    body: web::Bytes,
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
) -> Result<Json<ExitDungeonResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let (char_id, quest_id) = path.into_inner();
    let restart = ExitDungeonRequest::parse(&body).restart;
    let globals = app_state.get_ref().clone();
    let mut conn = app_state.db_pool.get().await?;

    check_permission_for_character_and_get_it(&mut conn, &session.session, char_id).await?;

    // Load as tuple and construct manually:
    let row_info: JsonDbWrapper<serde_json::Value> = match crate::schema::quests::table
        .filter(crate::schema::quests::id.eq(quest_id))
        .filter(crate::schema::quests::character_id.eq(char_id))
        .select(crate::schema::quests::info)
        .first(&mut *conn)
        .await
    {
        Ok(info) => info,
        Err(_) => {
            clear_current_dungeon_if(&mut conn, char_id, quest_id).await;
            return Err(BladeApiError::new(StatusCode::NOT_FOUND, 20000, 2));
        }
    };

    // Extract gldQuestId from the quest's info field
    let gld_quest_id: Uuid = row_info.0["gldQuestId"]
        .as_str()
        .ok_or_else(|| BladeApiError::new(StatusCode::BAD_REQUEST, 20001, 2))?
        .parse()
        .map_err(|_| BladeApiError::new(StatusCode::BAD_REQUEST, 20001, 2))?;

    // Now check if this is an event quest by looking up the template
    let is_event = app_state.event_quests.templates.contains_key(&gld_quest_id);
    let now = chrono::Utc::now().timestamp();

    conn.transaction(move |conn| {
        async move {
            if is_event {
                // Both ids: the TEMPLATE keys the event tables, the INSTANCE keys the
                // quest row and the client's completedQuests mirror.
                event_dungeon_exit(
                    conn,
                    &globals.game_data,
                    &globals.static_data,
                    char_id,
                    gld_quest_id,
                    quest_id,
                    restart,
                    now,
                )
                .await
            } else {
                quest_dungeon_exit(conn, char_id, quest_id, restart).await
            }
        }
        .scope_boxed()
    })
    .await
    .map(Json)
}

/// Retail's restart: the same run from the top.
///
/// Measured on the 4 captured restarts against the last `update` before each: the
/// `seed` is unchanged 4/4 (the follow-up resume `enter` carries it too), the
/// `currentState` is unchanged 4/4, `reviveCount` is 0 4/4, and every enemy that
/// had been killed is standing again (2/2 — the other two had no enemy entries),
/// its entry and loot roll kept. Chests are left collected: no capture shows a
/// chest across a restart, and a chest that could be looted again after every
/// restart would be a free loop.
fn restarted_status(mut status: DungeonStatus) -> DungeonStatus {
    status.revive_count = 0;
    for enemy in status.enemy_status.values_mut() {
        enemy.killed = false;
    }
    status
}

/// Point the character at the quest instance it just entered (tracker #566).
///
/// Retail's boot `GET character` and `/quests` carried `character.currentQuestDungeon`
/// = the instance the player was inside (12/12 non-null boot captures while in a
/// dungeon), and every `/exit` answered it `null` (216/216). A client relaunched
/// after a crash reads it to load straight back into the run: retail capture
/// 2026-06-03 (Flappety) went from auth to `dungeons/current/update` on the same
/// event instance with no `/enter`. This server only ever cleared the field, so a
/// crash always landed in town. One atomic `jsonb_set`, no read-modify-write of the
/// save. What a boot may SERVE is decided by `quest::boot_current_dungeon`.
pub(crate) async fn mark_current_dungeon(
    conn: &mut AsyncPgConnection,
    char_id: Uuid,
    quest_instance_id: Uuid,
) -> Result<(), BladeApiError> {
    diesel::sql_query(
        "UPDATE characters SET character = jsonb_set(character, '{currentQuestDungeon}', to_jsonb($1::text)) \
         WHERE id = $2",
    )
    .bind::<diesel::sql_types::Text, _>(quest_instance_id.to_string())
    .bind::<diesel::sql_types::Uuid, _>(char_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Clear the pointer only if it still names `quest_id` (tracker #566): an exit that
/// finds its row already pruned must not leave a relaunch pointing at nothing, and
/// must not clobber a pointer to some other live run either.
pub(crate) async fn clear_current_dungeon_if(
    conn: &mut AsyncPgConnection,
    char_id: Uuid,
    quest_id: Uuid,
) {
    let r = diesel::sql_query(
        "UPDATE characters SET character = jsonb_set(character, '{currentQuestDungeon}', 'null'::jsonb) \
         WHERE id = $1 AND character->>'currentQuestDungeon' = $2",
    )
    .bind::<diesel::sql_types::Uuid, _>(char_id)
    .bind::<diesel::sql_types::Text, _>(quest_id.to_string())
    .execute(conn)
    .await;
    if let Err(e) = r {
        log::warn!("currentQuestDungeon clear for {char_id} / {quest_id} failed: {e:?}");
    }
}

/// The GAME_EVENT quest instance each of this character's event templates is held
/// under, for listing event attempts on `GET /dungeons` (tracker #566). Retail listed
/// an event attempt under the INSTANCE id (captures 49695 -> 5cce6350, 11964 ->
/// 949dece0): the id `currentQuestDungeon` names and every dungeon route uses. This
/// listed the `event_dungeons` row's own random id, which nothing else knows. An open
/// instance wins over a completed one when a template has several.
pub(crate) async fn event_instances_by_template(
    conn: &mut AsyncPgConnection,
    char_id: Uuid,
) -> Result<std::collections::HashMap<Uuid, Uuid>, BladeApiError> {
    use crate::schema::quests::dsl as q;
    let rows: Vec<(Uuid, JsonDbWrapper<serde_json::Value>)> = q::quests
        .filter(q::character_id.eq(char_id))
        .select((q::id, q::info))
        .load(conn)
        .await?;
    let mut out: std::collections::HashMap<Uuid, (Uuid, bool)> = Default::default();
    for (qid, info) in rows {
        let i = &info.0;
        if i["type"].as_str() != Some("GAME_EVENT") {
            continue;
        }
        let Some(tpl) = i["gldQuestId"]
            .as_str()
            .and_then(|s| s.parse::<Uuid>().ok())
        else {
            continue;
        };
        let open = !i["completed"].as_bool().unwrap_or(false);
        match out.get(&tpl) {
            Some((_, true)) if !open => {}
            _ => {
                out.insert(tpl, (qid, open));
            }
        }
    }
    Ok(out.into_iter().map(|(k, (v, _))| (k, v)).collect())
}

/// Clear the character's pointer to its dungeon and hand the saved character back.
///
/// Only the `character` column: this touches one field of it, and selecting a wider
/// model would pull the whole save for no reason. `for_update` so a concurrent write
/// cannot interleave between the read and the clear. The response is the state just
/// committed rather than a copy made before the write.
async fn release_current_dungeon(
    conn: &mut AsyncPgConnection,
    char_id: Uuid,
) -> Result<CompleteCharacterWithIdWithoutData, BladeApiError> {
    use crate::schema::characters::dsl::*;
    let mut current: JsonDbWrapper<blades_lib::user_data::CompleteCharacter> = characters
        .filter(id.eq(char_id))
        .select(character)
        .for_update()
        .load(conn)
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| BladeApiError::new(StatusCode::NOT_FOUND, 20000, 3))?;

    current.0.current_quest_dungeon = serde_json::Value::Null;

    diesel::update(characters)
        .filter(id.eq(char_id))
        .set(character.eq(&current))
        .execute(conn)
        .await?;
    Ok(CompleteCharacterWithIdWithoutData {
        id: char_id,
        character: current.0,
    })
}

/// The ordinary (story quest, town job) half of [`exit_quest_dungeon`].
async fn quest_dungeon_exit(
    conn: &mut AsyncPgConnection,
    char_id: Uuid,
    quest_id: Uuid,
    restart: bool,
) -> Result<ExitDungeonResponse, BladeApiError> {
    use crate::schema::quests::dsl as q;
    // BOTH halves of the primary key. `quests.id` alone is NOT unique: an ordinary
    // story quest is stored under the template id, so every character on that quest
    // has a row with the same `id`, and exiting filtered on `id` would touch every
    // one of those players' dungeons.
    let row = q::quests
        .filter(q::id.eq(quest_id).and(q::character_id.eq(char_id)))
        .select(QuestDbEntry::as_select())
        .for_update()
        .load(conn)
        .await?
        .into_iter()
        .next();
    let completed = row.as_ref().is_some_and(|r| r.info.0.completed);

    let kept = match row.and_then(|r| r.dungeon_state) {
        Some(state) if restart || !completed => {
            let mut state = state.0;
            if restart {
                state.dungeon_status = restarted_status(state.dungeon_status);
                diesel::update(
                    q::quests.filter(q::id.eq(quest_id).and(q::character_id.eq(char_id))),
                )
                .set(q::dungeon_state.eq(Some(JsonDbWrapper(state.clone()))))
                .execute(conn)
                .await?;
            }
            Some(state.dungeon_status)
        }
        _ => {
            diesel::update(q::quests.filter(q::id.eq(quest_id).and(q::character_id.eq(char_id))))
                .set(q::dungeon_state.eq(None::<serde_json::Value>))
                .execute(conn)
                .await?;
            None
        }
    };

    let character = release_current_dungeon(conn, char_id).await?;
    Ok(ExitDungeonResponse {
        dungeon_status: kept,
        ..ExitDungeonResponse::character_only(character)
    })
}

/// Which dungeon the client should load for a run of `quest_id`.
///
/// **The URL carries an INSTANCE id, not a template id.** Only ordinary story
/// quests happen to reuse the template id as the instance id; anything minted per
/// character does not. An event quest's `questId` resolves to nothing in
/// `parsed.json` — its template is the row's `gldQuestId` (in the retail corpus
/// 1271 event rows had `questId != gldQuestId` and not one had them equal, pinned
/// by `an_event_quest_instance_id_is_not_its_template_id` in `quest.rs`). Looking
/// the template up by the URL id therefore missed for *every* event quest, so the
/// door to every event was a 404: tracker #90.
///
/// Three cases, tried in this order:
///
/// 1. the URL id IS a template — ordinary quests, unchanged;
/// 2. otherwise the stored row's `gldQuestId` is the template — event quests;
/// 3. a town JOB carries the sentinel `gldQuestId`, which resolves to no template
///    *by design*. Its dungeon is not missing, it is simply not reached through
///    `game_data.quests`: every job is rolled from the one shared reference
///    dungeon ([`jobs_gen::JOB_SPAWN_GROUPS_REFERENCE`]), which is also what the
///    job row's own `dungeonGeneratedData` was generated from, so handing the
///    client that id makes the two describe the same dungeon by construction.
///    Serving a different id is the Abyss failure documented in
///    `blades_lib::util::dungeon`: nothing resolves, no enemy spawns, the run
///    cannot progress.
///
/// `row` is `None` when no quest row exists; resolution still runs in that case so
/// that a wholly unknown `quest_id` keeps producing the 404 it always has instead
/// of turning into the "no such row" 400 further down.
fn resolve_dungeon_settings_id(
    game_data: &GameData,
    quest_id: Uuid,
    row: Option<&Quest>,
) -> Result<Uuid, BladeApiError> {
    // A town job is not a template lookup at all.
    if row.is_some_and(jobs_gen::is_job_row) {
        return if game_data
            .dungeons
            .contains_key(&jobs_gen::JOB_SPAWN_GROUPS_REFERENCE)
        {
            Ok(jobs_gen::JOB_SPAWN_GROUPS_REFERENCE)
        } else {
            // A parsed.json without the reference dungeon also gives the job a `None`
            // generatedData, so there is genuinely nothing to enter. 404 beats a
            // dungeon id the client cannot resolve.
            Err(BladeApiError::new(StatusCode::NOT_FOUND, 20000, 2))
        };
    }

    let template = game_data
        .quests
        .get(&quest_id)
        .or_else(|| game_data.quests.get(&row?.gld_quest_id));

    let Some(template) = template else {
        // Genuinely unknown: neither the instance id nor the row's template id is
        // anything we ship. Same 404 as before.
        return Err(BladeApiError::new(StatusCode::NOT_FOUND, 20000, 2));
    };

    match template.dungeon_info.as_ref() {
        Some(info) => Ok(info.dungeon_uuid),
        // A dialogue-only quest has no dungeon to enter.
        None => Err(BladeApiError::new(StatusCode::BAD_REQUEST, 20001, 2)),
    }
}

/// Resolve an event quest template to the dungeon the client actually loads, then
/// generate data for that dungeon. Event quest ids and dungeon ids are different
/// UUIDs in the retail corpus; treating them as interchangeable silently produced
/// an empty payload and made every real spawn look stale to `dungeon_update`.
///
/// `difficulty_level` is the player's event quest row's own `difficultyLevel`
/// ([`quest_row_difficulty`]). That is the level `/quests` minted the row at, through
/// `generate_quest_data` and the shipped `levelScaling`, and the level of the
/// `dungeonGeneratedData` the client was shown. The attempt is generated the same
/// way, with the enemy level set to the difficulty and XP taken from
/// `scaling.given_xp`, so what the server credits for a kill is what the client drew.
///
/// This used to be `generate_for_dungeon(.., 1, 100)`. A level-89 player saw
/// level-73 enemies worth 258 XP each on the quest row, but every kill paid 100 XP,
/// every corpse was rolled at level 1, and every chest was a level-1 chest.
///
/// `character_level` is the level of the character the run is for: from 45 its
/// corpse and container loot is the level-100 character's
/// ([`blades_lib::features::loot_level::dungeon_loot_shift`]), with soul gems Grand
/// at 45-60 ([`blades_lib::features::loot_level::cap_event_dungeon_soul_gems`],
/// #398, #432).
pub(crate) fn event_dungeon_data(
    game_data: &GameData,
    quest_id: Uuid,
    difficulty_level: i64,
    scaling: &QuestLevelScaling,
    character_level: i64,
) -> Result<(Uuid, DungeonGeneratedData), BladeApiError> {
    let dungeon_uuid = resolve_dungeon_settings_id(game_data, quest_id, None)?;
    let enemy_level = difficulty_level.max(1);
    // Every stage, not just the one the template names (#323) — and no stage the
    // event never had (#329).
    let generated_data = blades_lib::util::quest::generate_for_event_dungeon_for_character(
        game_data,
        &dungeon_uuid,
        None,
        enemy_level,
        scaling,
        character_level,
    )
    .ok_or_else(|| BladeApiError::new(StatusCode::NOT_FOUND, 20000, 2))?;
    Ok((dungeon_uuid, generated_data))
}

/// [`event_dungeon_data`] for one run of the instance, seeded per run.
pub(crate) fn event_dungeon_data_for_run(
    game_data: &GameData,
    quest_id: Uuid,
    difficulty_level: i64,
    scaling: &QuestLevelScaling,
    instance_quest_id: Uuid,
    completion_count: u64,
    character_level: i64,
) -> Result<(Uuid, DungeonGeneratedData), BladeApiError> {
    let dungeon_uuid = resolve_dungeon_settings_id(game_data, quest_id, None)?;
    let enemy_level = difficulty_level.max(1);
    // Every stage of a multi-stage event (`_A`, `_B`, `_C`), as retail generated it.
    // Only the named first stage left the rest of the run without experience, drops
    // or container loot (#323). A stage the event never had is left out (#329).
    let generated_data = blades_lib::util::quest::generate_for_event_dungeon_for_character(
        game_data,
        &dungeon_uuid,
        Some(run_loot_seed(&instance_quest_id, completion_count)),
        enemy_level,
        scaling,
        character_level,
    )
    .ok_or_else(|| BladeApiError::new(StatusCode::NOT_FOUND, 20000, 2))?;
    Ok((dungeon_uuid, generated_data))
}

/// The `difficultyLevel` of a stored quest row, read from its raw `info` JSON.
///
/// Both event handlers already hold that JSON, having read `gldQuestId` from it to
/// route the request. A row without the field has never been written by this
/// server, since `Quest::difficulty_level` is not optional. For one that turns up
/// anyway, level 1 is the old behaviour and the only honest default.
pub(crate) fn quest_row_difficulty(info: &serde_json::Value) -> i64 {
    info["difficultyLevel"].as_i64().unwrap_or(1).max(1)
}

/// When the window of the event behind `quest_id` that is open at `now` began,
/// against the same themed calendar the feed serves.
///
/// `event_completions` has no window column, so this is what tells a stale
/// lifetime count from a live one — see `EventCompletion::reset_if_before`.
/// `None` when the event has no active instance right now, in which case the
/// stored count is left alone rather than guessed at.
///
/// Themed, not the untouched calendar: a themed window re-opens an event days after
/// its last opening, and reading the untouched calendar here would miss that new
/// window and carry the old window's completions into it.
fn event_window_start_at(
    sd: &blades_lib::static_data::StaticData,
    quest_id: Uuid,
    now: i64,
) -> Option<chrono::NaiveDateTime> {
    blades_lib::features::game_events::active_events_themed(
        &sd.game_events,
        sd.game_event_theme.as_ref(),
        now,
    )
    .into_iter()
    .find(|e| e.quest_id == quest_id)
    .and_then(|e| chrono::DateTime::from_timestamp(e.start_time_secs, 0))
    .map(|dt| dt.naive_utc())
}

/// The player's completion counter for event TEMPLATE `template_id`, with any count
/// left over from a PREVIOUS window of that event already dropped.
///
/// The only way to get an [`EventCompletion`]: every path that reads the count must
/// reset it first, and routing them all through here is what makes that a property
/// of the code rather than of each caller's memory
/// (`every_completion_counter_goes_through_the_window_reset` pins it).
///
/// Why it matters, from the times it was missed: the counter is a LIFETIME total
/// against per-window tiers. The path that decides WHICH TIER pays once read a row
/// still carrying a finished window's count, so the payout came back `None`, the
/// increment gated on a payout was skipped, and the stale number was what the
/// client's `completedQuests` mirror was told. Rewards stopped, the counter stopped,
/// and the tick never appeared — "event tiers are not progressing, they are not
/// getting checkmarked" (#166). A player can reach any of these paths with a stale
/// row whenever the window rolls between entering and completing.
pub(crate) async fn event_completion_in_window(
    conn: &mut AsyncPgConnection,
    sd: &blades_lib::static_data::StaticData,
    char_id: Uuid,
    template_id: Uuid,
    now: i64,
) -> Result<EventCompletion, BladeApiError> {
    let mut completion = EventCompletion::get_or_create(conn, char_id, template_id).await?;
    if let Some(window_start) = event_window_start_at(sd, template_id, now) {
        completion.reset_if_before(conn, window_start).await?;
    }
    Ok(completion)
}

/// How many tiers of the event instance `instance_quest_id` the character's own
/// record says it has finished: its `character.completedQuests` entry, keyed by
/// the instance id for an event (see `quest::completed_quests_key`). 0 when the
/// entry, or the character, is missing.
async fn own_event_tiers(
    conn: &mut AsyncPgConnection,
    char_id: Uuid,
    instance_quest_id: Uuid,
) -> Result<i64, BladeApiError> {
    use crate::schema::characters::dsl as ch;
    let character: Option<JsonDbWrapper<serde_json::Value>> = ch::characters
        .filter(ch::id.eq(char_id))
        .select(ch::character)
        .first(conn)
        .await
        .optional()?;
    Ok(character
        .and_then(|c| c.0["completedQuests"][instance_quest_id.to_string()].as_i64())
        .unwrap_or(0)
        .max(0))
}

/// The lowest level any enemy of `generated` stands at: the level a story quest's
/// dungeon was generated at (every story enemy stands at one level). `None` for a
/// dungeon without enemies.
pub(crate) fn generated_enemy_level(generated: &DungeonGeneratedData) -> Option<u64> {
    generated
        .enemy_generated_data
        .values()
        .flatten()
        .flatten()
        .map(|e| e.enemy_level.max(1) as u64)
        .min()
}

/// The level an ordinary quest's dungeon is entered at: the row's
/// `difficultyLevel` for a job, and for a story quest -- whose row carries retail's
/// `-1` (`STORY_QUEST_DIFFICULTY_LEVEL`) -- the level its enemies were generated at.
///
/// Report #398: `-1` became level 1, so every story dungeon reported itself as a
/// level-1 dungeon and every chest found in one was minted as a level-1 chest. Retail
/// sent the real level (a level-40 dungeon in the captures).
pub(crate) fn quest_dungeon_level(
    difficulty_level: i64,
    generated: Option<&DungeonGeneratedData>,
) -> u64 {
    if difficulty_level >= 1 {
        return difficulty_level as u64;
    }
    generated.and_then(generated_enemy_level).unwrap_or(1)
}

/// The character's level, for the loot it is paid at (#398). 1 for a missing row.
pub(crate) async fn character_level(
    conn: &mut AsyncPgConnection,
    char_id: Uuid,
) -> Result<i64, BladeApiError> {
    use crate::schema::characters::dsl as ch;
    let character: Option<JsonDbWrapper<serde_json::Value>> = ch::characters
        .filter(ch::id.eq(char_id))
        .select(ch::character)
        .first(conn)
        .await
        .optional()?;
    Ok(character
        .and_then(|c| c.0["level"].as_i64())
        .unwrap_or(1)
        .max(1))
}

/// Put an event instance back to how its next run starts.
///
/// Retail's exit after a completed run hands the instance back with
/// `completed: false` and every objective `{"status":"Active","progress":0.0,
/// "completed":false}` — 155/155 completed event exits. `completed` is also what
/// `/complete` uses as its once-per-run guard, so an instance left `true` would
/// make every later run's `/complete` a replay that pays nothing.
///
/// It also rolls a new `seed`. The client lays the dungeon out from the quest's
/// `seed` (`GameQuestManager.GetCurrentQuestGenerationSeed`), and retail handed every
/// event instance a fresh, random one on each exit after a completed run (e.g. one
/// character's six consecutive runs of `a008cbbc…`, 2026-05-28: 1851601071,
/// -378231763, -563233043, -698353239, -969030930, 1825418945). Keeping one seed
/// for the whole window put every container, breakable and enemy in the same spot
/// run after run (report #567).
/// The `dungeonStatus.seed` a first enter reports: the quest's own `seed`.
///
/// The client lays the dungeon out from `quest.seed`; `dungeonStatus.seed` only
/// repeats it. Captured retail: on 154 of 154 event enters with a
/// `dungeonInstance` the status seed equals the quest's seed as last served
/// (control: equal to the previous run's first-entry seed, 0 of 115). Both were
/// a fresh unsigned `rand::random::<u32>()`, unrelated to the quest (client6
/// events spec, S1). Retail's seed is signed 32-bit; a value outside that range
/// or a non-integer (never served by this server) falls back to a fresh signed one.
pub(crate) fn layout_seed(quest_seed: &serde_json::Number) -> i64 {
    quest_seed
        .as_i64()
        .filter(|s| i32::try_from(*s).is_ok())
        .unwrap_or_else(|| i64::from(rand::random::<i32>()))
}

pub(crate) fn reset_event_instance_for_next_run(info: &mut Quest) {
    info.completed = false;
    info.seed = serde_json::Number::from(rand::random::<i32>());
    for status in info.objective_statuses.values_mut() {
        *status = ObjectiveStatus {
            status: QuestStatus::Active,
            progress: 0.0,
            completed: false,
        };
    }
}

/// The event half of [`exit_quest_dungeon`].
///
/// `template_id` is the event TEMPLATE (`gldQuestId`); `instance_id` is the player's
/// own row id from the URL. They are never equal on an event quest — 1271 of 1271
/// captured event rows have `questId != gldQuestId` — and they key different
/// things, which is the whole of report #166: the template keys `event_dungeons`
/// and `event_completions`, the instance keys the quest row.
///
/// This used to clear the attempt and PAY the next tier on every exit. Dying paid,
/// and entering and walking out five times paid all five tiers without playing.
/// The milestone is now paid by `/complete`, exactly as retail pays it; see
/// `quest::complete_quest_in_tx`.
pub(crate) async fn event_dungeon_exit(
    conn: &mut AsyncPgConnection,
    game_data: &GameData,
    sd: &blades_lib::static_data::StaticData,
    char_id: Uuid,
    template_id: Uuid,
    instance_id: Uuid,
    restart: bool,
    now: i64,
) -> Result<ExitDungeonResponse, BladeApiError> {
    let owner = char_id;
    let template = template_id;

    let attempt = {
        use crate::schema::event_dungeons::dsl::*;
        event_dungeons
            .filter(character_id.eq(owner))
            .filter(dungeon_id.eq(template))
            .select(EventDungeonEntryInfo::as_select())
            .for_update()
            .load(conn)
            .await?
            .into_iter()
            .next()
    };

    let quest_row = {
        use crate::schema::quests::dsl as q;
        q::quests
            .filter(q::id.eq(instance_id).and(q::character_id.eq(owner)))
            .select(QuestDbEntry::as_select())
            .for_update()
            .load(conn)
            .await?
            .into_iter()
            .next()
    };
    let completed = quest_row.as_ref().is_some_and(|r| r.info.0.completed);

    // The attempt lives on: a restart, or walking out of a run that was never
    // completed. Nothing is paid either way.
    if restart || !completed {
        let kept = match attempt.and_then(|a| a.dungeon_state.map(|state| (a.id, state))) {
            Some((row_id, value)) => {
                let mut state: DungeonState = serde_json::from_value(value)
                    .map_err(|_| BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, 20001, 3))?;
                if restart {
                    state.dungeon_status = restarted_status(state.dungeon_status);
                    let state_json = serde_json::to_value(&state).map_err(|_| {
                        BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, 20001, 3)
                    })?;
                    use crate::schema::event_dungeons::dsl::*;
                    diesel::update(event_dungeons.filter(id.eq(row_id)))
                        .set(dungeon_state.eq(Some(state_json)))
                        .execute(conn)
                        .await?;
                }
                Some(state.dungeon_status)
            }
            None => None,
        };
        log::info!(
            "event exit: character {} {} event quest {} (restart={}) — attempt {}, nothing paid",
            char_id,
            if completed {
                "restarted a completed run of"
            } else {
                "left an unfinished run of"
            },
            template_id,
            restart,
            if kept.is_some() {
                "kept"
            } else {
                "already gone"
            },
        );
        let character = release_current_dungeon(conn, char_id).await?;
        return Ok(ExitDungeonResponse {
            dungeon_status: kept,
            ..ExitDungeonResponse::character_only(character)
        });
    }

    // A completed run: end the attempt and set the instance up for its next run.
    {
        use crate::schema::event_dungeons::dsl::*;
        diesel::update(event_dungeons)
            .filter(character_id.eq(owner))
            .filter(dungeon_id.eq(template))
            .set(dungeon_state.eq(None::<serde_json::Value>))
            .execute(conn)
            .await?;
    }
    let mut row = quest_row.expect("`completed` is only true for a loaded row");
    reset_event_instance_for_next_run(&mut row.info.0);
    // Finished or not is read off the counter `/complete` just advanced: retail's
    // `gameEventQuestFinished` carries exactly 5 (56/56), a live `gameEventQuest` 1-4.
    let completion = event_completion_in_window(conn, sd, char_id, template_id, now).await?;
    let milestones = sd
        .event_quests
        .templates
        .get(&template_id)
        .map_or(0, |t| t.milestone_count());
    let exhausted = completion.completion_count as usize >= milestones;
    log::info!(
        "event exit: character {} finished a run of event quest {} ({}/{} tiers) — attempt ended",
        char_id,
        template_id,
        completion.completion_count,
        milestones,
    );
    if !exhausted {
        let level = character_level(conn, char_id).await?;
        let (_, next_data) = event_dungeon_data_for_run(
            game_data,
            template_id,
            row.info.0.difficulty_level,
            &sd.quests_daily.level_scaling,
            instance_id,
            completion.completion_count as u64,
            level,
        )?;
        row.generated_data.0 = Some(next_data);
    }
    {
        use crate::schema::quests::dsl as q;
        diesel::update(q::quests.filter(q::id.eq(instance_id).and(q::character_id.eq(owner))))
            .set((
                q::info.eq(JsonDbWrapper(row.info.0.clone())),
                q::generated_data.eq(JsonDbWrapper(row.generated_data.0.clone())),
            ))
            .execute(conn)
            .await?;
    }

    let character = release_current_dungeon(conn, char_id).await?;
    let quest = QuestWithId {
        quest_id: instance_id,
        quest: row.info.0,
    };
    Ok(if exhausted {
        ExitDungeonResponse {
            game_event_quest_finished: Some(quest),
            ..ExitDungeonResponse::character_only(character)
        }
    } else {
        ExitDungeonResponse {
            dungeon_generated_data_list: row.generated_data.0.map(|inner| {
                vec![DungeonGeneratedDataWithId {
                    quest_id: instance_id,
                    inner,
                }]
            }),
            game_event_quest: Some(quest),
            ..ExitDungeonResponse::character_only(character)
        }
    })
}

#[post(
    "/blades.bgs.services/api/game/v1/public/characters/{character_id}/quests/{quest_id}/dungeons/current/enter"
)]
pub async fn enter_quest_dungeon(
    path: web::Path<(Uuid, Uuid)>,
    body: Json<EnterDungeonRequest>,
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
) -> Result<Json<EnterDungeonResponse>, BladeApiError> {
    let session_lookup = session.get_session_or_error()?;
    let validated_session = &session_lookup.session;
    let body = body.0;
    let (character_id_normal, quest_id) = path.into_inner();
    let globals = app_state.get_ref().clone();
    let mut conn = app_state.db_pool.get().await.unwrap();

    // Route event quests to their own handler before the ordinary path. An event
    // quest's URL id is an INSTANCE id; its template is the row's `gldQuestId`,
    // which is also the key `event_quests.json` is indexed by.
    let row_info: JsonDbWrapper<serde_json::Value> = match crate::schema::quests::table
        .filter(crate::schema::quests::id.eq(quest_id))
        .filter(crate::schema::quests::character_id.eq(character_id_normal))
        .select(crate::schema::quests::info)
        .first(&mut *conn)
        .await
    {
        Ok(info) => info,
        Err(_) => return Err(BladeApiError::new(StatusCode::NOT_FOUND, 20000, 2)),
    };

    let gld_quest_id: Uuid = row_info.0["gldQuestId"]
        .as_str()
        .ok_or_else(|| BladeApiError::new(StatusCode::BAD_REQUEST, 20001, 2))?
        .parse()
        .map_err(|_| BladeApiError::new(StatusCode::BAD_REQUEST, 20001, 2))?;

    let _ = check_permission_for_character_and_get_it(
        &mut conn,
        validated_session,
        character_id_normal,
    )
    .await?;

    if app_state.event_quests.templates.contains_key(&gld_quest_id) {
        let entered = handle_event_dungeon_entry(
            &mut conn,
            &app_state.game_data,
            &app_state.event_quests,
            &app_state.static_data,
            character_id_normal,
            gld_quest_id,
            quest_id,
            quest_row_difficulty(&row_info.0),
            body,
            chrono::Utc::now().timestamp(),
        )
        .await?;
        // The run is committed; a failed pointer write only costs crash-resume, so it
        // must not turn a successful enter into a 5xx (tracker #566).
        if let Err(e) = mark_current_dungeon(&mut conn, character_id_normal, quest_id).await {
            log::warn!(
                "currentQuestDungeon set for {character_id_normal} / {quest_id} failed: {e:?}"
            );
        }
        return Ok(entered);
    }

    enter_ordinary_dungeon(
        &mut conn,
        &globals.game_data,
        character_id_normal,
        quest_id,
        body,
    )
    .await
}

/// The ordinary (story quest, town job) half of [`enter_quest_dungeon`], lifted out
/// so tests drive the real path. Both a first entry and a re-entry set
/// `currentQuestDungeon` in the same transaction (tracker #566).
async fn enter_ordinary_dungeon(
    conn: &mut AsyncPgConnection,
    game_data: &GameData,
    character_id_normal: Uuid,
    quest_id: Uuid,
    body: EnterDungeonRequest,
) -> Result<Json<EnterDungeonResponse>, BladeApiError> {
    conn.transaction(move |mut conn| {
        async move {
            let quest_query = {
                use crate::schema::quests::dsl::*;

                quests::table()
                    // Both halves of the primary key. Filtering on `id` alone would
                    // lock — and, below, WRITE — another character's row, and this
                    // handler now reads that row's `gldQuestId` to pick the dungeon.
                    .filter(id.eq(&quest_id).and(character_id.eq(&character_id_normal)))
                    .select(QuestDbEntry::as_select())
                    .for_update()
                    .load(&mut conn)
                    .await?
            };

            let quest_row = quest_query.into_iter().next();

            // Before the row-existence check on purpose — see the doc comment.
            let dungeon_settings_id = resolve_dungeon_settings_id(
                game_data,
                quest_id,
                quest_row.as_ref().map(|q| &q.info.0),
            )?;

            let quest = match quest_row {
                Some(v) => v,
                None => return Err(BladeApiError::new(StatusCode::BAD_REQUEST, 20002, 2)),
            };

            let fresh_instance = match body.dungeon_instance {
                // first time entering
                Some(instance) => {
                    if quest.dungeon_state.is_some() {
                        return Err(BladeApiError::new(StatusCode::CONFLICT, 20003, 1));
                    }
                    Some(instance)
                }
                None if quest.dungeon_state.is_some() => None,
                // A resume with nothing to resume. Retail never answered a resume
                // with an error (7/7 captured resumes 200, each after an exit that
                // kept its attempt), and this server stranded players here by
                // clearing attempts on every exit: the client still holds its save
                // and asks to resume, and a 400 spins it for good. Start the run
                // again from the dungeon the row was last entered with. A quest
                // already completed stays refused — there is no run left to play.
                None => {
                    use crate::schema::quests::dsl::*;
                    let stored: Option<JsonDbWrapper<B64EncodedData>> = if quest.info.0.completed {
                        None
                    } else {
                        quests
                            .filter(id.eq(quest_id).and(character_id.eq(character_id_normal)))
                            .select(initial_state)
                            .first(&mut conn)
                            .await?
                    };
                    let Some(stored) = stored else {
                        return Err(BladeApiError::new(StatusCode::BAD_REQUEST, 20004, 2));
                    };
                    log::info!(
                        "enter: character {character_id_normal} resumed quest {quest_id} with no \
                         live attempt — starting a fresh one from its stored dungeonInstance"
                    );
                    Some(stored.0)
                }
            };

            if let Some(dungeon_instance) = fresh_instance {
                // `level` is the dungeon's own power and `seed` its generation
                // seed. Both were the constants `1` and `54321` — so every dungeon
                // any player has ever entered on the ordinary quest path reported
                // itself as a level-1 dungeon with the same seed, whatever the
                // quest was. Retail's captures carry the real pair (a level-40
                // dungeon with seed 578299371), and the event-dungeon path beside
                // this one already derives both; this makes the two agree.
                //
                // The level comes from the quest's own `difficultyLevel`, which is
                // what the enemy generation was already scaled to, so the number the
                // client is shown matches the fight it gets. The seed is generated
                // once and persisted with the dungeon state, so re-entering restores
                // it rather than rolling a new one.
                let status = DungeonStatus {
                    dungeon_settings_ids: vec![dungeon_settings_id],
                    revive_count: 0,
                    algorithm_version: 1,
                    current_state: body.current_state,
                    enemy_status: HashMap::default(),
                    seed: layout_seed(&quest.info.0.seed),
                    level: quest_dungeon_level(
                        quest.info.0.difficulty_level,
                        quest.generated_data.0.as_ref(),
                    ),
                    version: 1, //TODO: figure out where this version come from.
                    collected_chests: HashSet::default(),
                    collected_item_loot: HashSet::default(),
                };

                {
                    use crate::schema::quests::dsl::*;

                    diesel::update(quests)
                        .filter(id.eq(quest_id).and(character_id.eq(character_id_normal)))
                        .set((
                            dungeon_state.eq(Some(JsonDbWrapper(DungeonState {
                                dungeon_status: status.clone(),
                            }))),
                            initial_state.eq(Some(JsonDbWrapper(dungeon_instance.clone()))),
                        ))
                        .execute(&mut conn)
                        .await
                        .unwrap();
                }
                // Same transaction as the attempt it names (tracker #566).
                mark_current_dungeon(conn, character_id_normal, quest_id).await?;

                Ok(Json(EnterDungeonResponse {
                    dungeon_status: status,
                }))
            } else {
                // we are re-entering the dungeon. Just save the progress
                let mut dungeon_state_actual = if let Some(dungeon_state) = quest.dungeon_state {
                    dungeon_state.0
                } else {
                    return Err(BladeApiError::new(StatusCode::BAD_REQUEST, 20004, 2));
                };
                dungeon_state_actual.dungeon_status.current_state = body.current_state;
                {
                    use crate::schema::quests::dsl::*;

                    diesel::update(quests)
                        .filter(id.eq(quest_id).and(character_id.eq(character_id_normal)))
                        .set(dungeon_state.eq(Some(JsonDbWrapper(dungeon_state_actual.clone()))))
                        .execute(&mut conn)
                        .await?;
                };
                // Same transaction as the attempt it names (tracker #566).
                mark_current_dungeon(conn, character_id_normal, quest_id).await?;
                Ok(Json(EnterDungeonResponse {
                    dungeon_status: dungeon_state_actual.dungeon_status,
                }))
            }
        }
        .scope_boxed()
    })
    .await
}

/// Tracker #90: the enter-dungeon door resolved the quest TEMPLATE by the URL's
/// INSTANCE id, so every event quest 404'd.
///
/// These run against the committed `deploy/static` corpus — the same data the
/// server loads — and against real minted event quests, not hand-written ids.
#[cfg(test)]
mod event_dungeon_shadowing_guard {
    /// A filter that compares a column with itself matches every row. This shape hid
    /// behind `use …::dsl::*` in the event-dungeon entry and let one player's enter
    /// resume another player's attempt.
    #[test]
    fn no_filter_compares_a_column_with_itself() {
        let src = include_str!("dungeon.rs");
        let code: String = src
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        for col in [
            "character_id",
            "event_id",
            "dungeon_id",
            "user_id",
            "quest_id",
        ] {
            let needle = format!("{col}.eq({col})");
            assert!(
                !code.contains(&needle),
                "self-comparing filter `{needle}` matches every row"
            );
        }
    }
}

#[cfg(test)]
mod event_seed_567 {
    use super::*;

    /// Client6 events spec S1: a first enter reports the quest's own seed,
    /// negative values included; control: a fresh run's seed (after the reset
    /// that follows a completion) is reported, not the old one.
    #[test]
    fn enter_reports_the_quests_own_seed() {
        for s in [1234_i64, -1_853_221_907, 0, i64::from(i32::MAX), i64::from(i32::MIN)] {
            assert_eq!(layout_seed(&serde_json::Number::from(s)), s);
        }
        let mut info: Quest = serde_json::from_value(serde_json::json!({
            "version": 2, "type": "GAME_EVENT", "objectiveStatuses": {},
            "difficultyLevel": 40, "seed": 1234,
            "gldQuestId": "a008cbbc-a164-4183-8b69-470ac8cd5707", "completed": true
        }))
        .expect("quest row");
        reset_event_instance_for_next_run(&mut info);
        let fresh = layout_seed(&info.seed);
        assert_eq!(fresh, info.seed.as_i64().unwrap(), "the reset row's seed is the one reported");
        assert_ne!(fresh, 1234, "control: not the finished run's seed");
    }

    /// Out of the signed 32-bit range (never served) falls back to a signed value.
    #[test]
    fn an_out_of_range_seed_falls_back_to_a_signed_one() {
        let s = layout_seed(&serde_json::Number::from(5_000_000_000_i64));
        assert!(i32::try_from(s).is_ok());
    }

    /// Report #567: retail rolled a new event layout seed on every exit after a
    /// completed run; we kept the instance's seed forever, so containers stood in
    /// the same spots run after run.
    #[test]
    fn a_completed_run_rolls_a_new_layout_seed() {
        let mut info: Quest = serde_json::from_value(serde_json::json!({
            "version": 2, "type": "GAME_EVENT", "objectiveStatuses": {},
            "difficultyLevel": 40, "seed": 1234,
            "gldQuestId": "a008cbbc-a164-4183-8b69-470ac8cd5707", "completed": true
        }))
        .expect("quest row");
        let mut seen = std::collections::HashSet::new();
        for _ in 0..8 {
            reset_event_instance_for_next_run(&mut info);
            assert!(!info.completed);
            seen.insert(info.seed.to_string());
        }
        assert!(!seen.contains("1234"), "the fixed seed must be replaced");
        assert!(seen.len() >= 7, "each run gets its own seed: {seen:?}");
    }
}

#[cfg(test)]
mod dungeon_settings_resolution {
    use super::*;
    use actix_web::ResponseError;
    use blades_lib::static_data::StaticData;
    use serde_json::json;

    /// The committed static data, loaded the way the server loads it.
    fn static_data() -> StaticData {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../deploy/static");
        crate::static_loader::load(&dir)
    }

    fn game_data() -> GameData {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../deploy/static/parsed.json");
        let raw = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path:?}: {e}"));
        serde_json::from_str(&raw).expect("valid parsed.json")
    }

    const CHAR: Uuid = Uuid::from_u128(0x1234_5678_9abc_def0_1234_5678_9abc_def0);
    /// 2026-05-03 00:00 UTC — inside the corpus's own event calendar.
    const NOW: i64 = 1_777_852_800;

    /// A quest body built through serde from the exact key set production stores.
    fn quest_row(gld: Uuid) -> Quest {
        serde_json::from_value(json!({
            "version": 0,
            "type": "NORMAL",
            "objectiveStatuses": {},
            "difficultyLevel": 0,
            "seed": 0,
            "gldQuestId": gld,
            "completed": false,
        }))
        .expect("fixture quest must deserialize")
    }

    /// `(status, rendered envelope)` of a rejection, so a test can pin WHICH error
    /// the client receives and not merely that it failed.
    fn envelope(e: &BladeApiError) -> (u16, String) {
        (e.status_code().as_u16(), e.to_string())
    }

    /// A themed re-opening is a NEW window for the completion ladder. The reset
    /// reads the window start from the themed calendar; against the untouched one
    /// it would find nothing (or last cycle's window) and the second run of a
    /// Halloween event would continue the first run's count instead of paying
    /// its five milestones again.
    #[test]
    fn a_themed_reopening_is_a_new_completion_window() {
        use blades_lib::features::game_events::{EventTheme, HALLOWEEN_THEME_QUESTS};

        let mut sd = static_data();
        let theme = EventTheme {
            start_secs: 1_791_590_400, // 2026-10-10 00:00 UTC
            end_secs: 1_793_404_800,   // 2026-10-31 00:00 UTC
            quest_ids: HALLOWEEN_THEME_QUESTS.to_vec(),
        };
        let openings: Vec<(i64, Uuid, bool)> = theme
            .plan(&sd.game_events)
            .expect("plans")
            .openings()
            .collect();
        sd.game_event_theme = Some(theme);

        let undying = HALLOWEEN_THEME_QUESTS[2];
        let runs: Vec<i64> = openings
            .iter()
            .filter(|(_, q, _)| *q == undying)
            .map(|(s, _, _)| *s)
            .collect();
        assert!(
            runs.len() >= 2,
            "Wrath of the Undying opens {} time(s)",
            runs.len()
        );
        let second = runs[1];
        let at = |t: i64| chrono::DateTime::from_timestamp(t, 0).unwrap().naive_utc();

        assert_eq!(
            event_window_start_at(&sd, undying, second + 3_600),
            Some(at(second)),
            "the second run is its own window"
        );
        // CONTROL: the untouched calendar does not know that window exists.
        let plain = StaticData {
            game_event_theme: None,
            ..sd.clone()
        };
        assert_ne!(
            event_window_start_at(&plain, undying, second + 3_600),
            Some(at(second))
        );
    }

    // ---------------------------------------------------------------- the defect

    /// THE reported bug. An event quest's instance id is not a template id, so the
    /// old `game_data.quests.get(&quest_id)` missed and the handler 404'd before it
    /// ever looked at the row. Resolution must go through the row's `gldQuestId`
    /// and land on the template's own dungeon.
    #[test]
    fn an_event_quest_instance_resolves_to_its_templates_dungeon() {
        let (sd, gd) = (static_data(), game_data());
        let minted = crate::quest::event_quests::mint(&sd, &gd, CHAR, 40, NOW);
        assert!(
            !minted.is_empty(),
            "the committed calendar opens events at NOW"
        );

        for m in &minted {
            // The precondition, restated here so a corpus change cannot quietly
            // turn this test into a tautology.
            assert!(
                !gd.quests.contains_key(&m.quest_id),
                "instance id must NOT be a template — otherwise this proves nothing"
            );

            let got = resolve_dungeon_settings_id(&gd, m.quest_id, Some(&m.quest))
                .unwrap_or_else(|e| panic!("event quest 404'd at the door: {e}"));

            let expected = gd
                .quests
                .get(&m.quest.gld_quest_id)
                .expect("template resolves")
                .dungeon_info
                .as_ref()
                .expect("an event template ships a dungeon")
                .dungeon_uuid;
            assert_eq!(got, expected, "must be the TEMPLATE's dungeon");
            assert!(
                gd.dungeons.contains_key(&got),
                "and it must be a dungeon the client can actually load"
            );
        }
    }

    /// Report #135 supplied the real group ids from EQ15. They all belong to the
    /// dungeon referenced by the event template, not to the event quest UUID.
    /// Pin both the indirection and the exact groups that production rejected.
    #[test]
    fn event_quest_generated_data_uses_its_referenced_dungeon() {
        let gd = game_data();
        let quest_id = Uuid::parse_str("e8f3614c-8672-4f77-9dad-4b400676f4b6").unwrap();
        let expected_dungeon = Uuid::parse_str("924f1147-fd7f-4736-9e2d-f33fa942dbdd").unwrap();
        let (dungeon_id, generated) =
            event_dungeon_data(&gd, quest_id, 40, &crate::quest::shipped_scaling(), 0)
                .expect("the EQ15 event quest must generate a real dungeon payload");

        assert_eq!(dungeon_id, expected_dungeon);
        for id in [
            "5dd87222-11c4-4152-991b-92703baff18a",
            "7461fd2c-c417-4b80-b185-6d491982787e",
            "a91ebfe6-0167-4643-bd6f-ed27d8dfad41",
            "9365e335-6682-4267-a9fb-cf1ac79c3b1f",
        ] {
            let id = Uuid::parse_str(id).unwrap();
            assert!(
                generated.enemy_generated_data.contains_key(&id),
                "reported enemy group {id} must be generated"
            );
        }
        let chest = Uuid::parse_str("d12be687-9c9f-4096-afd5-9854073d9870").unwrap();
        assert!(
            generated.chest_generated_data.contains_key(&chest),
            "reported chest group must be generated"
        );
    }

    /// Keep every shipped event template honest: its generated payload must name
    /// exactly the spawn groups of the dungeon the template references — every
    /// stage of it, for the events whose dungeon is a `_A`/`_B`/`_C` family (#323),
    /// no stage the event never had (#329), and nothing else.
    #[test]
    fn every_event_quest_generates_the_referenced_dungeons_groups() {
        let (sd, gd) = (static_data(), game_data());
        assert!(!sd.event_quests.templates.is_empty());

        for quest_id in sd.event_quests.templates.keys() {
            let (dungeon_id, generated) =
                event_dungeon_data(&gd, *quest_id, 40, &sd.quests_daily.level_scaling, 0)
                    .unwrap_or_else(|e| panic!("event quest {quest_id} cannot generate: {e}"));
            assert!(
                gd.dungeons.contains_key(&dungeon_id),
                "resolved dungeon exists"
            );
            let stages: Vec<_> = blades_lib::util::quest::event_dungeon_stage_ids(&gd, &dungeon_id)
                .unwrap()
                .into_iter()
                .map(|id| &gd.dungeons[&id].spawn_info)
                .collect();

            let expected_enemies: HashSet<_> = stages
                .iter()
                .flat_map(|s| s.enemy_spawn_groups.keys())
                .copied()
                .collect();
            let actual_enemies: HashSet<_> =
                generated.enemy_generated_data.keys().copied().collect();
            assert_eq!(actual_enemies, expected_enemies, "event quest {quest_id}");

            let expected_chests: HashSet<_> = stages
                .iter()
                .flat_map(|s| s.chest.keys())
                .copied()
                .collect();
            let actual_chests: HashSet<_> =
                generated.chest_generated_data.keys().copied().collect();
            assert_eq!(actual_chests, expected_chests, "event quest {quest_id}");

            let expected_items: HashSet<_> =
                stages.iter().flat_map(|s| s.item.keys()).copied().collect();
            let actual_items: HashSet<_> = generated.item_generated_data.keys().copied().collect();
            assert_eq!(actual_items, expected_items, "event quest {quest_id}");
        }
    }

    // ------------------------------------------------ the attempt's level

    /// Every enemy in `data`, flattened.
    fn enemies(data: &DungeonGeneratedData) -> Vec<&blades_lib::user_data::DungeonEnemyResult> {
        data.enemy_generated_data
            .values()
            .flatten()
            .flatten()
            .collect()
    }

    /// Every event enemy stands where retail stood it: `level` plus its group's
    /// APK level delta, worth the XP of that level (1,641 of 1,643 captured event
    /// enemies; #365).
    fn assert_event_levels(data: &DungeonGeneratedData, level: i64, scaling: &QuestLevelScaling) {
        for (group, spawners) in &data.enemy_generated_data {
            for (i, spawner) in spawners.iter().enumerate() {
                let want =
                    (level + blades_lib::util::dungeon::spawn_group_level_delta(group, i)).max(1);
                for e in spawner {
                    assert_eq!(
                        (e.enemy_level, e.given_xp),
                        (want, scaling.given_xp(want)),
                        "group {group} spawner {i}"
                    );
                }
            }
        }
    }

    /// #398 (HauDrauf, 2026-10-16): a level-55 character's event row, as `/quests`
    /// mints it, and its attempt, as `/enter` generates it, are the same dungeon,
    /// and neither it nor the row's rewards pay a soul gem better than Grand.
    #[test]
    fn a_level_55_event_row_and_attempt_agree_and_pay_grand_soul_gems() {
        let (sd, gd) = (static_data(), game_data());
        let scaling = &sd.quests_daily.level_scaling;
        let above_grand =
            blades_lib::features::loot_level::SOUL_GEMS_ABOVE_GRAND.map(|g| g.to_string());
        let (mut rows, mut grand) = (0, 0);
        // A year of weekly calendars, to reach events that pay soul gems.
        for week in 0..52i64 {
            for m in &crate::quest::event_quests::mint(&sd, &gd, CHAR, 55, NOW + week * 7 * 86_400)
            {
                let shown = m
                    .dungeon
                    .as_ref()
                    .expect("an event row carries dungeon data");
                let (_, attempt) = event_dungeon_data_for_run(
                    &gd,
                    m.quest.gld_quest_id,
                    m.quest.difficulty_level,
                    scaling,
                    m.quest_id,
                    0,
                    55,
                )
                .expect("generates");
                assert_eq!(
                    serde_json::to_value(&attempt).unwrap(),
                    serde_json::to_value(shown).unwrap(),
                    "event {}",
                    m.quest.gld_quest_id
                );
                // The row's milestones and final reward too, as `/quests` serves them.
                let json = serde_json::to_string(&(&attempt, &m.quest)).unwrap();
                for gem in &above_grand {
                    assert!(
                        !json.contains(gem.as_str()),
                        "event {}: {gem} at level 55",
                        m.quest.gld_quest_id
                    );
                }
                grand += json.matches("68d7941e-8c8d-47bf-9f66-becb058f1817").count();
                rows += 1;
            }
        }
        assert!(rows > 0, "the committed calendar opens events");
        assert!(
            grand > 0,
            "no event paid a Grand soul gem in {rows} rows, so this proves nothing"
        );
    }

    /// An event attempt is the dungeon the client was SHOWN.
    ///
    /// `/quests` mints the event row at the player's scaled level and sends its
    /// `dungeonGeneratedData`. `enter` then stored a second copy, generated at a
    /// flat level 1 and 100 XP, and every kill was credited from that copy: a
    /// level-89 player on prod (2026-09-26) had a row at level 73 / 258 XP per
    /// enemy and an attempt at level 1 / 100 XP, and 6 kills paid 600 XP.
    ///
    /// Identity, not "close enough": the attempt must serialise to exactly the
    /// data on the row, loot rolls included, for every event open at NOW.
    #[test]
    fn an_event_attempt_is_generated_at_the_level_the_client_was_shown() {
        let (sd, gd) = (static_data(), game_data());
        let scaling = &sd.quests_daily.level_scaling;
        let minted = crate::quest::event_quests::mint(&sd, &gd, CHAR, 89, NOW);
        assert!(
            !minted.is_empty(),
            "the committed calendar opens events at NOW"
        );

        for m in &minted {
            let shown = m
                .dungeon
                .as_ref()
                .expect("an event row carries dungeon data");
            let level = m.quest.difficulty_level;
            // The precondition that makes this discriminate: at level 1 the old
            // code and the new would agree on the level.
            assert_eq!(level, scaling.enemy_level(89));
            assert!(level > 1, "a level-89 row must not be level 1");

            let row_info = serde_json::to_value(&m.quest).unwrap();
            assert_eq!(
                quest_row_difficulty(&row_info),
                level,
                "read off the stored row"
            );

            let (_, attempt) = event_dungeon_data_for_run(
                &gd,
                m.quest.gld_quest_id,
                level,
                scaling,
                m.quest_id,
                0,
                89,
            )
            .expect("generates");
            assert_eq!(
                serde_json::to_value(&attempt).unwrap(),
                serde_json::to_value(shown).unwrap(),
                "event {}: the attempt must be the dungeon the client was shown",
                m.quest.gld_quest_id
            );
            assert_event_levels(&attempt, level, scaling);
        }
    }

    /// The worked example from prod, pinned against the shipped tables so a change
    /// to them is seen here rather than as a surprise in the PR's numbers.
    ///
    /// The row is level 73; its enemies stand at 73 plus their group's APK delta
    /// (#365): EQ15's two `[4]` pairs and its `[4]` single at 77, its `[6]` boss at
    /// 79, the rest at 73 -- as retail's EQ15 rows did.
    #[test]
    fn a_level_89_players_event_enemies_are_level_73_and_worth_258_xp() {
        let (sd, gd) = (static_data(), game_data());
        let scaling = &sd.quests_daily.level_scaling;
        assert_eq!(scaling.enemy_level(89), 73);
        assert_eq!(scaling.given_xp(73), 258);

        // "A Battle Unceasing" (EQ15), the event the prod row was on.
        let eq15 = Uuid::parse_str("e8f3614c-8672-4f77-9dad-4b400676f4b6").unwrap();
        let (_, attempt) = event_dungeon_data(&gd, eq15, 73, scaling, 0).unwrap();
        assert_eq!(enemies(&attempt).len(), 14);
        let mut levels: Vec<i64> = enemies(&attempt).iter().map(|e| e.enemy_level).collect();
        levels.sort();
        assert_eq!(levels, [vec![73; 8], vec![77; 5], vec![79]].concat());
        assert_event_levels(&attempt, 73, scaling);
        let xp: u64 = enemies(&attempt).iter().map(|e| e.given_xp).sum();
        assert_eq!(
            xp,
            8 * 258 + 5 * scaling.given_xp(77) + scaling.given_xp(79),
            "was 1400 at level 1"
        );
    }

    #[test]
    fn event_tiers_do_not_reuse_the_same_generated_loot() {
        let (sd, gd) = (static_data(), game_data());
        let scaling = &sd.quests_daily.level_scaling;
        let wrath = Uuid::parse_str("26eb6ab5-2d8c-4993-820e-ada79f6f00a8").unwrap();
        let instance = Uuid::from_u128(0x2520_0000_0000_0000_0000_0000_0000_0252);
        let level = scaling.enemy_level(89);

        let (_, tier_one) =
            event_dungeon_data_for_run(&gd, wrath, level, scaling, instance, 0, 0).unwrap();
        let (_, retry) =
            event_dungeon_data_for_run(&gd, wrath, level, scaling, instance, 0, 0).unwrap();
        assert_eq!(
            serde_json::to_value(&tier_one).unwrap(),
            serde_json::to_value(&retry).unwrap(),
            "retrying the same event tier must not move loot already shown to the client"
        );

        let mut described = Vec::new();
        for tier in 0..5 {
            let (_, generated) =
                event_dungeon_data_for_run(&gd, wrath, level, scaling, instance, tier, 0).unwrap();
            described.push(serde_json::to_value(&generated).unwrap());
        }
        assert!(
            described.iter().any(|v| v != &described[0]),
            "tiers 1-5 still describe identical loot"
        );
    }

    /// CONTROL: the ordinary quest path is untouched. A story quest's row is still
    /// generated by `generate_quest_data` at the player's scaled level, and that is
    /// the same `(enemy_level, given_xp)` pair the event attempt now uses, so the
    /// two paths cannot drift apart without one of these tests going red.
    #[test]
    fn an_ordinary_quest_is_still_generated_at_the_players_scaled_level() {
        let (sd, gd) = (static_data(), game_data());
        let scaling = &sd.quests_daily.level_scaling;
        // Deterministic pick of a SINGLE-stage story quest: HashMap order is random,
        // and a multi-stage quest's generated data merges its sibling stages (#260),
        // so comparing it with one `generate_for_dungeon` would fail by construction.
        let mut candidates: Vec<(Uuid, Uuid)> = gd
            .quests
            .iter()
            .filter(|(id, _)| !sd.event_quests.templates.contains_key(id))
            .filter_map(|(id, q)| {
                let d = q.dungeon_info.as_ref()?.dungeon_uuid;
                let single = blades_lib::util::quest::quest_dungeon_family_ids(&gd, &d)
                    .is_some_and(|family| family == vec![d]);
                (!d.is_nil() && single).then_some((*id, d))
            })
            .collect();
        candidates.sort();
        assert!(
            !candidates.is_empty(),
            "the corpus ships single-stage story quests with dungeons"
        );
        let (template_id, dungeon) = candidates[0];

        let (row, data) =
            blades_lib::util::quest::generate_quest_data(&gd, template_id, 89, scaling).unwrap();
        let data = data.expect("a dungeon quest carries generated data");
        assert_eq!(row.difficulty_level, 73);
        assert!(
            enemies(&data)
                .iter()
                .all(|e| e.enemy_level == 73 && e.given_xp == 258)
        );

        // Its loot is the level-100 character's (#398); the enemies stay at 73.
        let same = blades_lib::util::dungeon::generate_for_dungeon_with_loot_shift(
            &gd,
            &dungeon,
            None,
            blades_lib::util::dungeon::EnemyLevels::Flat {
                level: 73,
                given_xp: scaling.given_xp(73),
            },
            blades_lib::features::loot_level::dungeon_loot_shift(scaling, 89, 73),
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(&data).unwrap(),
            serde_json::to_value(&same).unwrap()
        );
    }

    // ------------------------------------------- multi-stage events (#323)

    /// "EQ24_SQ104": stage `_A` (2 enemy groups, no chest) then `_B` (18 groups,
    /// 2 chests). The template names only `_A`.
    const EQ24: &str = "816ff4c8-b56f-4645-bd2a-29bc7c1baf96";
    const EQ24_B: &str = "6988a711-96b0-46d4-9264-c1c06216d621";
    /// "EQ22_SQ102": `_A`, `_B`, `_C`.
    const EQ22: &str = "bd05e8f6-439a-4c77-919e-edf33595c044";
    /// 2026-10-03 06:00 UTC, when report #323 was played: EQ24 is open.
    const REPORT_323_NOW: i64 = 1_791_007_200;

    fn uuid(s: &str) -> Uuid {
        Uuid::parse_str(s).unwrap()
    }

    /// Report #323: in today's event (EQ24) kills showed no experience, dropped
    /// nothing, and containers were empty — every one of them in stage `_B`, for
    /// which the attempt had no data at all.
    ///
    /// Retail's generated data for an EQ24 run: 20 enemies over BOTH stages and two
    /// tier-2 chests, in all 8 distinct captured objects; EQ22: 14 enemies over its
    /// three stages and two chests, in all 5. The attempt must carry the same.
    #[test]
    fn a_multi_stage_event_attempt_covers_every_stage() {
        let (sd, gd) = (static_data(), game_data());
        let scaling = &sd.quests_daily.level_scaling;
        let instance = Uuid::from_u128(0x323);
        for (event, stages, enemy_count, chest_count) in [(EQ24, 2, 20, 2), (EQ22, 3, 14, 2)] {
            let (dungeon, attempt) =
                event_dungeon_data_for_run(&gd, uuid(event), 16, scaling, instance, 0, 0).unwrap();
            let family = blades_lib::util::quest::quest_dungeon_family_ids(&gd, &dungeon).unwrap();
            assert_eq!(family.len(), stages, "event {event}");
            for stage in &family {
                for group in gd.dungeons[stage].spawn_info.enemy_spawn_groups.keys() {
                    assert!(
                        attempt.enemy_generated_data.contains_key(group),
                        "event {event}: stage {} group {group} has no data — its kills \
                         show no XP and drop nothing",
                        gd.dungeons[stage].handle
                    );
                }
                for container in gd.dungeons[stage].spawn_info.item.keys() {
                    assert!(
                        attempt.item_generated_data.contains_key(container),
                        "event {event}: stage {} container {container} would be empty",
                        gd.dungeons[stage].handle
                    );
                }
            }
            assert_eq!(
                enemies(&attempt).len(),
                enemy_count,
                "event {event}: retail's count"
            );
            let chests: usize = attempt.chest_generated_data.values().map(Vec::len).sum();
            assert_eq!(chests, chest_count, "event {event}: retail's chests");
            assert_event_levels(&attempt, 16, scaling);

            // The plain (unseeded) path the update handler heals empty rows with
            // covers the same stages.
            let (_, plain) = event_dungeon_data(&gd, uuid(event), 16, scaling, 0).unwrap();
            assert_eq!(
                enemies(&plain).len(),
                enemy_count,
                "event {event}: unseeded path"
            );
        }
    }

    /// The row `/quests` mints — the data the client plays the FIRST run with —
    /// covers stage `_B` too, and is still exactly the first run's attempt.
    #[test]
    fn a_minted_multi_stage_event_row_covers_every_stage() {
        let (sd, gd) = (static_data(), game_data());
        let scaling = &sd.quests_daily.level_scaling;
        let minted = crate::quest::event_quests::mint(&sd, &gd, CHAR, 16, REPORT_323_NOW);
        let row = minted
            .iter()
            .find(|m| m.quest.gld_quest_id == uuid(EQ24))
            .expect("the committed calendar opens EQ24 on 2026-10-03");
        let shown = row.dungeon.as_ref().unwrap();
        for group in gd.dungeons[&uuid(EQ24_B)]
            .spawn_info
            .enemy_spawn_groups
            .keys()
        {
            assert!(
                shown.enemy_generated_data.contains_key(group),
                "stage _B group {group}"
            );
        }
        assert_eq!(enemies(shown).len(), 20);

        let (_, attempt) = event_dungeon_data_for_run(
            &gd,
            uuid(EQ24),
            row.quest.difficulty_level,
            scaling,
            row.quest_id,
            0,
            0,
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(&attempt).unwrap(),
            serde_json::to_value(shown).unwrap(),
            "the first run is the dungeon the client was shown"
        );
    }

    // ------------------------------------- a single-stage event (#329)

    /// "EQ23_SQ103", The Web Mother's Trap. Its template names `_A`; a `_B` shares
    /// the handle prefix but is the story quest SQ103's second stage, not the event's.
    const EQ23: &str = "2d1200ee-ecb8-4ea6-9892-54d1f538d83d";
    const EQ23_A: &str = "401ffa22-79ba-4c1c-aaa2-d67730d76aad";
    const EQ23_B: &str = "22d33501-f0df-4d0c-96e1-22da7f535ba8";

    /// Report #329: in The Web Mother's Trap the Wispmothers and the spider boss
    /// were already dead, their loot under them out of reach, before the player got
    /// there. Every run of it after #465 carried `_B`'s 10 enemy groups, chest and 3
    /// containers on top of `_A`'s, and the boss objective completed 53–116 s into
    /// each run against 242–535 s for all 15 runs before #465.
    ///
    /// Retail served `_A` alone: 9 of 9 captured EQ23 objects hold its 15 groups, 1
    /// chest and 3 containers and nothing of `_B`, and 243 of 243 captured update
    /// actions there name an `_A` group. Every path that builds EQ23 data must
    /// match: the mint, the attempt, and the unseeded heal.
    #[test]
    fn the_web_mothers_trap_is_its_named_dungeon_alone() {
        let (sd, gd) = (static_data(), game_data());
        let scaling = &sd.quests_daily.level_scaling;
        let a = &gd.dungeons[&uuid(EQ23_A)].spawn_info;
        let b = &gd.dungeons[&uuid(EQ23_B)].spawn_info;
        let keys = |d: &DungeonGeneratedData| {
            (
                d.enemy_generated_data
                    .keys()
                    .copied()
                    .collect::<HashSet<_>>(),
                d.chest_generated_data
                    .keys()
                    .copied()
                    .collect::<HashSet<_>>(),
                d.item_generated_data
                    .keys()
                    .copied()
                    .collect::<HashSet<_>>(),
            )
        };
        let retail = (
            a.enemy_spawn_groups.keys().copied().collect::<HashSet<_>>(),
            a.chest.keys().copied().collect::<HashSet<_>>(),
            a.item.keys().copied().collect::<HashSet<_>>(),
        );
        assert_eq!((retail.0.len(), retail.1.len(), retail.2.len()), (15, 1, 3));

        let minted = crate::quest::event_quests::mint(&sd, &gd, CHAR, 2, REPORT_323_NOW);
        let row = minted
            .iter()
            .find(|m| m.quest.gld_quest_id == uuid(EQ23))
            .expect("the committed calendar has EQ23 open on 2026-10-03");
        let (_, attempt) = event_dungeon_data_for_run(
            &gd,
            uuid(EQ23),
            row.quest.difficulty_level,
            scaling,
            row.quest_id,
            0,
            0,
        )
        .unwrap();
        let (_, plain) = event_dungeon_data(&gd, uuid(EQ23), 2, scaling, 0).unwrap();

        for (path, data) in [
            ("mint", row.dungeon.as_ref().unwrap()),
            ("attempt", &attempt),
            ("heal", &plain),
        ] {
            assert_eq!(
                keys(data),
                retail,
                "{path}: EQ23 must be `_A`, exactly as retail"
            );
            for group in b.enemy_spawn_groups.keys() {
                assert!(
                    !data.enemy_generated_data.contains_key(group),
                    "{path}: `_B` group {group} is not part of the event"
                );
            }
        }
        assert_eq!(
            blades_lib::util::quest::event_dungeon_foreign_stage_ids(&gd, &uuid(EQ23_A)),
            vec![uuid(EQ23_B)]
        );
    }

    /// CONTROL: the multi-stage events keep every stage (#323), and no other event
    /// dungeon has a stage held back.
    #[test]
    fn only_the_web_mothers_trap_has_a_stage_held_back() {
        let (sd, gd) = (static_data(), game_data());
        let held_back: Vec<Uuid> = sd
            .event_quests
            .templates
            .keys()
            .filter_map(|q| resolve_dungeon_settings_id(&gd, *q, None).ok())
            .filter(|d| {
                !blades_lib::util::quest::event_dungeon_foreign_stage_ids(&gd, d).is_empty()
            })
            .collect();
        assert_eq!(held_back, vec![uuid(EQ23_A)]);
        for (event, stages) in [(EQ24, 2), (EQ22, 3)] {
            let d = resolve_dungeon_settings_id(&gd, uuid(event), None).unwrap();
            assert_eq!(
                blades_lib::util::quest::event_dungeon_stage_ids(&gd, &d)
                    .unwrap()
                    .len(),
                stages,
                "event {event}"
            );
        }
    }

    /// A row the server never wrote without `difficultyLevel` keeps the old level 1
    /// rather than failing the request.
    #[test]
    fn a_row_without_a_difficulty_falls_back_to_level_1() {
        assert_eq!(quest_row_difficulty(&json!({"difficultyLevel": 73})), 73);
        assert_eq!(quest_row_difficulty(&json!({})), 1);
        assert_eq!(quest_row_difficulty(&json!({"difficultyLevel": 0})), 1);
    }

    // ---------------------------------------------------------------- the control

    /// Without this the fix could be "never 404", which is worse than the bug: the
    /// client would be walked into a dungeon that does not exist.
    #[test]
    fn an_unknown_quest_id_is_still_a_404() {
        let gd = game_data();
        let bogus = Uuid::from_u128(0xDEAD_BEEF_DEAD_BEEF_DEAD_BEEF_DEAD_BEEF);
        assert!(!gd.quests.contains_key(&bogus));

        // No row at all — a quest id off the street.
        let (status, msg) =
            envelope(&resolve_dungeon_settings_id(&gd, bogus, None).expect_err("must be rejected"));
        assert_eq!(status, 404);
        assert!(msg.contains("service_id: 20000"), "{msg}");
        assert!(msg.contains("error_code: 2"), "{msg}");

        // A row exists, but its gldQuestId is nothing we ship either. The fallback
        // must not become a way in.
        let row = quest_row(Uuid::from_u128(0xBAD_1DEA));
        let (status, msg) = envelope(
            &resolve_dungeon_settings_id(&gd, bogus, Some(&row)).expect_err("must be rejected"),
        );
        assert_eq!(status, 404);
        assert!(msg.contains("service_id: 20000"), "{msg}");
    }

    /// The other half of the control: an ordinary story quest, whose instance id IS
    /// its template id, must keep resolving exactly as it did.
    #[test]
    fn an_ordinary_quest_still_resolves_by_its_own_id() {
        let gd = game_data();
        let (template_id, template) = gd
            .quests
            .iter()
            .find(|(_, q)| {
                q.dungeon_info.as_ref().is_some_and(|d| {
                    !d.dungeon_uuid.is_nil() && gd.dungeons.contains_key(&d.dungeon_uuid)
                })
            })
            .expect("the corpus ships dungeon quests");
        let expected = template.dungeon_info.as_ref().unwrap().dungeon_uuid;

        // Story rows store gldQuestId == questId; pass a row that says so, and also
        // the no-row case, since both reach this handler.
        let row = quest_row(*template_id);
        assert_eq!(
            resolve_dungeon_settings_id(&gd, *template_id, Some(&row)).unwrap(),
            expected
        );
        assert_eq!(
            resolve_dungeon_settings_id(&gd, *template_id, None).unwrap(),
            expected
        );
    }

    /// Dialogue-only quests: the corpus expresses "no dungeon" as a NIL
    /// `dungeon_uuid`, not as an absent `dungeon_info` (the 400 branch above is
    /// defensive and unreachable against the shipped `parsed.json` — asserted
    /// below so it stays that way honestly). What matters is that they resolve to
    /// exactly the same nil id they always did: this handler must not start
    /// inventing a dungeon for them, and it must not start 404ing them either.
    #[test]
    fn a_dialogue_only_quest_still_resolves_to_its_nil_dungeon() {
        let gd = game_data();
        assert!(
            gd.quests.values().all(|q| q.dungeon_info.is_some()),
            "every shipped template has dungeon_info; the None branch is defensive"
        );
        let nil_quests: Vec<Uuid> = gd
            .quests
            .iter()
            .filter(|(_, q)| {
                q.dungeon_info
                    .as_ref()
                    .is_some_and(|d| d.dungeon_uuid.is_nil())
            })
            .map(|(id, _)| *id)
            .collect();
        assert!(
            !nil_quests.is_empty(),
            "the corpus ships the dialogue-only quests"
        );
        for id in nil_quests {
            assert!(
                resolve_dungeon_settings_id(&gd, id, None)
                    .expect("resolves, as before")
                    .is_nil(),
                "unchanged: a nil-dungeon quest resolves to the nil id"
            );
        }
    }

    // ---------------------------------------------------------------- town jobs

    /// The decision on jobs, pinned.
    ///
    /// A job's `gldQuestId` is a sentinel that resolves to no template, so the
    /// template path can never serve it. But its dungeon is not missing: every job
    /// is rolled from one shared reference dungeon, and that is the id the client
    /// needs. Jobs therefore enter — they do not 404.
    #[test]
    fn a_town_job_enters_the_shared_reference_dungeon() {
        let gd = game_data();
        let job_row = quest_row(jobs_gen::JOB_SENTINEL_GLD);
        // Job instance ids are rolled, so they are never templates either.
        let job_instance = Uuid::from_u128(0x0B0B_0001);
        assert!(!gd.quests.contains_key(&job_instance));

        let got = resolve_dungeon_settings_id(&gd, job_instance, Some(&job_row))
            .expect("a job must be enterable");
        assert_eq!(got, jobs_gen::JOB_SPAWN_GROUPS_REFERENCE);
        assert!(gd.dungeons.contains_key(&got), "and the client can load it");
    }

    /// …and the id we serve must describe the SAME dungeon as the `generatedData`
    /// the job row already carries. Hand the client a dungeon whose spawn groups are
    /// not the ones in its generated data and nothing spawns — the Abyss failure.
    /// This is the assertion that makes the job decision safe rather than merely
    /// non-404.
    #[test]
    fn the_job_dungeon_and_the_job_generated_data_agree() {
        let gd = game_data();
        let job = json!({
            "questId": "0b0b0001-0000-4000-8000-000000000001",
            "difficultyLevel": 20,
            "objectiveStatuses": {},
        });
        let generated =
            jobs_gen::generated_data_for_job(&gd, &job, &crate::quest::shipped_scaling(), 0)
                .expect("the reference dungeon is in the corpus");

        let settings_id = resolve_dungeon_settings_id(
            &gd,
            Uuid::from_u128(0x0B0B_0001),
            Some(&quest_row(jobs_gen::JOB_SENTINEL_GLD)),
        )
        .expect("a job must be enterable");

        let dungeon = gd
            .dungeons
            .get(&settings_id)
            .expect("served id is a dungeon");
        let served: std::collections::HashSet<Uuid> = dungeon
            .spawn_info
            .enemy_spawn_groups
            .keys()
            .copied()
            .collect();
        let carried: std::collections::HashSet<Uuid> =
            generated.enemy_generated_data.keys().copied().collect();
        assert!(!carried.is_empty(), "a job must have enemies to kill");

        // SUBSET, not equality.
        //
        // The danger is generated data naming a spawn group the dungeon does not
        // have — nothing spawns, the Abyss failure. A dungeon carrying groups the
        // data does not mention is the opposite, and it is what retail does: a job
        // with no secret room simply has no entry for the secret-room boss, and a
        // Duel carries three of the reference's six.
        //
        // This asserted equality, and only passed because the non-duel path used to
        // emit all six groups unconditionally — the very defect of report #168. The
        // Duel path has contradicted it since PR #203 and duels work; the fixture
        // here just never exercised a Duel.
        let missing: Vec<&Uuid> = carried.difference(&served).collect();
        assert!(
            missing.is_empty(),
            "generated data names spawn groups the served dungeon does not have: {missing:?}"
        );
    }
}

/// The event half of [`enter_quest_dungeon`]. `quest_id` is the TEMPLATE,
/// `instance_quest_id` the player's own quest row; the caller has already checked
/// that the session owns `character_id`.
#[allow(clippy::too_many_arguments)]
async fn handle_event_dungeon_entry(
    conn: &mut AsyncPgConnection,
    game_data: &GameData,
    event_quests: &EventQuestData,
    sd: &blades_lib::static_data::StaticData,
    character_id: Uuid,
    quest_id: Uuid,
    instance_quest_id: Uuid,
    difficulty_level: i64,
    body: EnterDungeonRequest,
    now: i64,
) -> Result<Json<EnterDungeonResponse>, BladeApiError> {
    // Get the event quest template
    let event_template = event_quests.templates.get(&quest_id).ok_or_else(|| {
        log::error!("[event_dungeon] Quest {} not found in templates", quest_id);
        BladeApiError::new(StatusCode::NOT_FOUND, 20000, 2)
    })?;

    // Get the actual event ID from the template's eventIds array
    let actual_event_id = *event_template.event_ids.get(0).ok_or_else(|| {
        log::error!("[event_dungeon] No eventIds found for quest {}", quest_id);
        BladeApiError::new(StatusCode::NOT_FOUND, 20000, 2)
    })?;

    // The event quest template points to the dungeon the client loads. The quest UUID
    // itself is only the key used by the quest and event-dungeon endpoints.
    //
    // Generated at the instance row's `difficultyLevel`, the level the client was
    // shown, not at a flat level 1 (see `event_dungeon_data`).
    let max_entries = 1;

    log::info!(
        "[event_dungeon] Processing event quest {} with event_id {}",
        quest_id,
        actual_event_id
    );

    // The completion record, with any count left over from a PREVIOUS window of this
    // event already dropped. Without that the counter is a lifetime total against
    // per-window tiers, so finishing an event locks the player out of it for ever.
    let mut completion = event_completion_in_window(conn, sd, character_id, quest_id, now).await?;
    // The character's own record of how many tiers of THIS window's instance it
    // has finished is the `completedQuests` entry the client draws its checkmarks
    // from, and it travels with the character. A counter that disagrees is not
    // this character's: another alt's, left on the shared character id (#334) —
    // refusing on it was the 403 "already completed" for an event the game showed
    // as untouched — or missing because the alt arrived without its event rows,
    // which would pay its finished tiers again. The character's record wins.
    let own_tiers = own_event_tiers(conn, character_id, instance_quest_id).await?;
    if i64::from(completion.completion_count) != own_tiers {
        completion
            .reconcile_to(conn, own_tiers.min(i64::from(i32::MAX)) as i32)
            .await?;
    }
    let completion_count = completion.completion_count as usize;
    let enemy_level = difficulty_level.max(1);
    let level = character_level(conn, character_id).await?;
    let (dungeon_uuid, dungeon_data) = event_dungeon_data_for_run(
        game_data,
        quest_id,
        enemy_level,
        &sd.quests_daily.level_scaling,
        instance_quest_id,
        completion.completion_count as u64,
        level,
    )?;

    // Has the character already completed all tiers? Only a NEW attempt is refused
    // on this: a live one (say, restarted after the last tier's `/complete`) must
    // still be resumable, or the player is stuck inside a run they cannot re-enter.
    let max_completions = event_template.rewards.len();
    let event_finished = completion_count >= max_completions;

    // When the window open now began. A kept attempt entered before it belongs to
    // an earlier window of this event and is not resumed (tracker #782).
    let window_start = event_window_start_at(sd, quest_id, now);

    let dungeon_id_clone = quest_id;
    // Same reason as `dungeon_id_clone`: inside `use event_dungeons::dsl::*` the bare
    // name `character_id` is the COLUMN, so the filter written against it compared
    // the column with itself and matched EVERY player's row. Entering a
    // Sigil event then "resumed" whichever player's live attempt came first, answered
    // 200, and never created this player's row — so their first update 404'd
    // (400-20000-2 in game, 2026-09-24, on the first spell cast).
    let owner_id = character_id;

    conn.transaction(|mut conn| {
        async move {
            let existing_entry = {
                use crate::schema::event_dungeons::dsl::*;

                event_dungeons::table()
                    .filter(character_id.eq(owner_id))
                    .filter(event_id.eq(actual_event_id))
                    .filter(dungeon_id.eq(dungeon_id_clone))
                    .select(EventDungeonEntryInfo::as_select())
                    .for_update()
                    .load(&mut conn)
                    .await?
                    .into_iter()
                    .next()
            };

            let current_entries = existing_entry.as_ref().map(|e| e.entry_count).unwrap_or(0);
            let existing_row_id = existing_entry.as_ref().map(|e| e.id);
            let stored_instance = existing_entry.as_ref().and_then(|e| e.initial_state.clone());

            // Check expiration (use None for event quests since they don't expire)
            if let Some(entry) = &existing_entry {
                if let Some(expires) = entry.expires_at {
                    if chrono::Utc::now().naive_utc() > expires {
                        return Err(BladeApiError::new(
                            StatusCode::FORBIDDEN,
                            20001,
                            2, // Event expired
                        ));
                    }
                }
            }

            // If there's an existing row with a live dungeon_state, this is a RESUME
            // (reconnect, app relaunch, retry) of the player's one active attempt —
            // not a new attempt. It must not consume an entry or be blocked by
            // max_entries: bumping entry_count here on every resume was the bug —
            // a couple of reconnects would exhaust `max_entries: 1` and permanently
            // 403 a player who never actually re-entered the dungeon fresh.
            // A stored attempt that no longer parses is not a live one: it is treated
            // as finished and a fresh attempt starts below, rather than refusing the
            // player an event they can see (#334).
            //
            // A kept attempt from an EARLIER window of the event is not live either.
            // Walking out of an unfinished run keeps it (as retail does), and nothing
            // ended it when its window closed; the event's next window, weeks later,
            // then resumed it, with that run's enemies still marked killed and their
            // corpses already looted — every kill paid nothing (#782). `entered_at`
            // moves only on a fresh attempt, so it dates the attempt.
            let live_attempt = existing_entry.as_ref().and_then(|e| {
                if window_start.is_some_and(|start| e.entered_at < start) {
                    if e.dungeon_state.is_some() {
                        log::info!(
                            "[event_dungeon] character {owner_id}: kept attempt {} of event quest \
                             {dungeon_id_clone} dates from an earlier window ({}) — starting a fresh one",
                            e.id,
                            e.entered_at
                        );
                    }
                    return None;
                }
                let parsed = e
                    .dungeon_state
                    .clone()
                    .map(serde_json::from_value::<DungeonState>)?;
                match parsed {
                    Ok(state) => Some((e.id, state)),
                    Err(err) => {
                        log::warn!(
                            "[event_dungeon] character {owner_id}: stored attempt {} of event quest \
                             {dungeon_id_clone} does not parse ({err}) — starting a fresh one",
                            e.id
                        );
                        None
                    }
                }
            });
            //
            // Existing row but no live dungeon_state — the player finished that
            // attempt and is starting the next run. Runs are unlimited by design:
            // only `completion_count >= max_completions` is allowed to block a new
            // attempt. Fall through, reusing this row's id.
            if let Some((existing_id, mut dungeon_state_actual)) = live_attempt {
                dungeon_state_actual.dungeon_status.current_state = body.current_state;
                // Heal attempts created before report #135's fix. Their stored
                // status named the event quest UUID instead of the dungeon UUID,
                // and their generated data was therefore empty.
                dungeon_state_actual.dungeon_status.dungeon_settings_ids = vec![dungeon_uuid];
                // The generated data below is rewritten at the row's level, so the
                // level chests are minted at moves with it. Attempts started while
                // this path generated everything at level 1 are healed here too.
                dungeon_state_actual.dungeon_status.level = enemy_level as u64;

                {
                    use crate::schema::event_dungeons::dsl::*;

                    let dungeon_state_json = serde_json::to_value(&dungeon_state_actual)
                        .map_err(|_| BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, 20001, 3))?;
                    let generated_data_json = serde_json::to_value(&dungeon_data)
                        .map_err(|_| BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, 20001, 3))?;

                    diesel::update(event_dungeons)
                        .filter(id.eq(existing_id))
                        .set((
                            dungeon_state.eq(Some(dungeon_state_json)),
                            generated_data.eq(generated_data_json),
                            // entry_count intentionally left unchanged — this is a resume.
                        ))
                        .execute(&mut conn)
                        .await?;
                };

                return Ok(Json(EnterDungeonResponse {
                    dungeon_status: dungeon_state_actual.dungeon_status,
                }));
            }

            if event_finished {
                return Err(BladeApiError::new(
                    StatusCode::FORBIDDEN,
                    20001,
                    1, // Already completed all event tiers
                ));
            }

            // Starting a new attempt — either no prior row at all, or the prior one
            // was finished and the player is on the next tier.
            let dungeon_instance = match body.dungeon_instance {
                Some(instance) => Some(instance),
                // A resume with nothing to resume. Retail never answered a resume
                // with an error (7/7 captured resumes 200, each after an exit that
                // kept its attempt). This server did, by clearing the attempt on every
                // exit: the owner died in "Golden Madness", restarted, and his resume
                // came back 400 with the quest spinning for good (2026-09-24). Rows
                // stranded that way still hold the dungeon they were entered with, so
                // start the run again from it.
                //
                // And with nothing stored either — an alt that arrived without
                // event state, or a row lost some other way — the run still starts
                // fresh rather than answering 400 (#334). The response is the
                // dungeon status, which names the dungeon; the stored instance is
                // only what a later resume would have restarted from.
                None => {
                    let stored = stored_instance
                        .and_then(|v| serde_json::from_value::<B64EncodedData>(v).ok());
                    log::info!(
                        "[event_dungeon] character {owner_id} resumed event quest {dungeon_id_clone} \
                         with no live attempt — starting a fresh one ({})",
                        if stored.is_some() { "from its stored dungeonInstance" } else { "nothing stored" }
                    );
                    stored
                }
            };

            // A new run of the instance starts from scratch. Retail's exit resets the
            // instance after every completed run, and so does ours now; this catches
            // rows left `completed` by the old exit, which never reset them, so that
            // the run's `/complete` is not mistaken for a replay and left unpaid.
            // The quest row's seed after any reset below: retail's dungeonStatus.seed
            // repeats it (154 of 154 captured event enters), so it is read back here.
            let mut row_seed: Option<serde_json::Number> = None;
            {
                use crate::schema::quests::dsl as q;
                let row = q::quests
                    .filter(q::id.eq(instance_quest_id).and(q::character_id.eq(owner_id)))
                    .select(QuestDbEntry::as_select())
                    .for_update()
                    .load(&mut conn)
                    .await?
                    .into_iter()
                    .next();
                if let Some(mut row) = row {
                    if row.info.0.completed {
                        reset_event_instance_for_next_run(&mut row.info.0);
                    }
                    row_seed = Some(row.info.0.seed.clone());
                    row.generated_data.0 = Some(dungeon_data.clone());
                    diesel::update(
                        q::quests.filter(q::id.eq(instance_quest_id).and(q::character_id.eq(owner_id))),
                    )
                    .set((
                        q::info.eq(row.info),
                        q::generated_data.eq(row.generated_data),
                    ))
                    .execute(&mut conn)
                    .await?;
                }
            }

            let status = DungeonStatus {
                dungeon_settings_ids: vec![dungeon_uuid],
                revive_count: 0,
                algorithm_version: 1,
                current_state: body.current_state,
                collected_chests: HashSet::default(),
                collected_item_loot: HashSet::default(),
                enemy_status: HashMap::default(),
                seed: row_seed.as_ref().map(layout_seed).unwrap_or_else(|| i64::from(rand::random::<i32>())),
                level: enemy_level as u64,
                version: 1,
            };

            let dungeon_state_json = serde_json::to_value(DungeonState {
                dungeon_status: status.clone(),
            }).map_err(|_| BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, 20001, 3))?;

            let initial_state_json = dungeon_instance
                .as_ref()
                .map(serde_json::to_value)
                .transpose()
                .map_err(|_| BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, 20001, 3))?;

            let generated_data_json = serde_json::to_value(dungeon_data)
                .map_err(|_| BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, 20001, 3))?;

            match existing_row_id {
                // Retry: reuse the existing (character_id, event_id, dungeon_id) row
                // instead of inserting a second one — this table has no dungeon_state
                // history worth keeping across attempts, and inserting a duplicate
                // would make the `existing_entry` lookup above pick between rows
                // arbitrarily on the next call.
                Some(row_id) => {
                    use crate::schema::event_dungeons::dsl::*;
                    diesel::update(event_dungeons)
                        .filter(id.eq(row_id))
                        .set((
                            dungeon_state.eq(Some(dungeon_state_json)),
                            initial_state.eq(initial_state_json),
                            generated_data.eq(generated_data_json),
                            entered_at.eq(chrono::Utc::now().naive_utc()),
                            entry_count.eq(current_entries + 1), // telemetry only, not a gate
                        ))
                        .execute(&mut conn)
                        .await?;
                }
                // Truly first attempt ever for this player/dungeon: insert fresh.
                None => {
                    let new_entry = EventDungeonDbEntry {
                        id: Uuid::new_v4(),
                        character_id,
                        event_id: actual_event_id,
                        dungeon_id: dungeon_id_clone,
                        dungeon_state: Some(dungeon_state_json),
                        initial_state: initial_state_json,
                        generated_data: generated_data_json,
                        entered_at: chrono::Utc::now().naive_utc(),
                        expires_at: None, // No expiration for event quests
                        entry_count: 1,
                        max_entries,
                    };

                    use crate::schema::event_dungeons::table as event_dungeons_table;
                    diesel::insert_into(event_dungeons_table)
                        .values(&new_entry)
                        .execute(&mut conn)
                        .await?;
                }
            }

            Ok(Json(EnterDungeonResponse {
                dungeon_status: status,
            }))
        }
        .scope_boxed()
    })
    .await
}

#[cfg(test)]
mod event_window_reset_tests {
    /// Every path that reads an event completion count must drop a previous
    /// window's count first — so there is exactly ONE way to get the counter, and it
    /// resets.
    ///
    /// A source assertion rather than a handler test, for the same reason
    /// `every_anon_login_exit_provisions_a_character` is one: the bug it guards is
    /// precisely that ONE path forgot the call. Counting them is what the compiler
    /// cannot do.
    ///
    /// `/complete` is the path that decides which tier pays and what the client's
    /// checkmarks are told, so a stale count there stops rewards, stops the counter
    /// and never ticks the box (#166). Adding a path that loads the counter directly
    /// is exactly how this regresses.
    #[test]
    fn every_completion_counter_goes_through_the_window_reset() {
        let strip = |src: &str| -> String {
            src.lines()
                .filter(|l| !l.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let dungeon = strip(include_str!("dungeon.rs"));
        let quest = strip(include_str!("quest.rs"));
        let dungeon_update = strip(include_str!("dungeon_update.rs"));

        // Spelled out at runtime so this test's own text does not match.
        let direct = format!("EventCompletion::{}(", "get_or_create");
        let direct_uses: usize = [&dungeon, &quest, &dungeon_update]
            .iter()
            .map(|s| s.matches(direct.as_str()).count())
            .sum();
        assert_eq!(
            direct_uses, 1,
            "only `event_completion_in_window` may load the counter"
        );

        let helper_at = dungeon
            .find("async fn event_completion_in_window(")
            .expect("the helper exists");
        let helper = &dungeon[helper_at..];
        let helper = &helper[..helper.find("\n}\n").expect("helper body ends")];
        assert!(
            helper.contains(direct.as_str()),
            "the one direct load is the helper's"
        );
        assert!(
            helper.contains("completion.reset_if_before(conn, window_start).await?"),
            "the helper must reset a previous window's count before handing it out"
        );

        // The readers: the enter gate, the exit, and `/complete`.
        let helper_calls = format!("{}(", "event_completion_in_window");
        let definition = format!("fn {helper_calls}");
        let calls = |src: &str| {
            src.matches(helper_calls.as_str()).count() - src.matches(definition.as_str()).count()
        };
        assert!(calls(&dungeon) >= 2, "enter and exit");
        assert!(calls(&quest) >= 1, "/complete");
    }
}

/// No dungeon may report itself as a level-1 dungeon with a fixed seed.
///
/// `enter_quest_dungeon`'s ordinary-quest branch answered `level: 1, seed: 54321`
/// for every quest any player ever entered, while the event-dungeon branch right
/// beside it derived both. Retail's captures carry the real pair — a level-40
/// dungeon with seed 578299371 — and `level` is what the client shows and scales
/// its presentation to.
///
/// Nothing caught it: the constants are on a handler path that needs a database,
/// and no test reached them. It took driving a character through a running server
/// to see a level-1 dungeon come back for a level-20 job.
#[cfg(test)]
mod dungeon_status_is_derived {
    use std::fs;
    use std::path::{Path, PathBuf};

    fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
        for e in fs::read_dir(dir).expect("read src").flatten() {
            let p = e.path();
            if p.is_dir() {
                rs_files(&p, out);
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push(p);
            }
        }
    }

    /// Every `DungeonStatus` literal must take its `seed` and `level` from
    /// something, not from a constant.
    #[test]
    fn no_dungeon_status_carries_a_literal_seed_or_level() {
        let mut files = Vec::new();
        rs_files(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut files,
        );

        // The one place a literal is honest: `dungeon_update` answers an update
        // that arrives after the event dungeon's state was already cleared. There
        // is no seed or level left to report, the response exists only so a late
        // client retry is not stranded, and the client discards it. Anything else
        // that wants an exemption needs its own line here and a reason.
        const HONEST_PLACEHOLDERS: &[&str] = &["dungeon_update.rs"];

        let mut offenders = Vec::new();
        let mut found = 0;
        for f in files {
            let src = fs::read_to_string(&f).unwrap_or_default();
            let name = f.file_name().unwrap().to_string_lossy().to_string();
            let mut rest = src.as_str();
            while let Some(i) = rest.find("DungeonStatus {") {
                rest = &rest[i + "DungeonStatus {".len()..];
                let end = rest.find("};").unwrap_or(rest.len().min(800));
                let body = &rest[..end];
                found += 1;
                if HONEST_PLACEHOLDERS.contains(&name.as_str()) {
                    continue;
                }
                for field in ["seed", "level"] {
                    let Some(j) = body.find(&format!("{field}: ")) else {
                        continue;
                    };
                    let value = body[j + field.len() + 2..]
                        .split(',')
                        .next()
                        .unwrap_or("")
                        .trim();
                    // A bare integer literal is the bug; anything derived is fine.
                    if value.parse::<i64>().is_ok() {
                        offenders.push(format!("{name}: {field}: {value}"));
                    }
                }
            }
        }
        assert!(
            found >= 2,
            "only {found} DungeonStatus literals found — the scan is broken"
        );
        assert!(
            offenders.is_empty(),
            "a dungeon's seed and level must be derived from the quest, not \
             hardcoded — the client shows `level` and scales to it:\n  {}",
            offenders.join("\n  ")
        );
    }
}

/// The exit body is read, and read leniently.
#[cfg(test)]
mod exit_request_parsing {
    use super::ExitDungeonRequest;

    #[test]
    fn the_retail_body_is_read() {
        assert!(ExitDungeonRequest::parse(br#"{"restart":true}"#).restart);
        assert!(!ExitDungeonRequest::parse(br#"{"restart":false}"#).restart);
    }

    /// A body we cannot read is an ordinary exit, never a rejection.
    #[test]
    fn a_missing_or_unreadable_body_is_an_ordinary_exit() {
        for body in [&b""[..], b"{}", b"not json", br#"{"restart":"yes"}"#] {
            assert_eq!(
                ExitDungeonRequest::parse(body),
                ExitDungeonRequest::default()
            );
        }
    }
}

/// A Sigil event run end to end against a real Postgres: enter, restart, die, leave,
/// `/complete`, replay, exit, and the next run — through the handlers' own bodies.
///
/// They SKIP without TEST_DATABASE_URL (CI provides one) rather than failing. The
/// event tables come from their real migration, not a copy.
#[cfg(test)]
mod event_run_lifecycle_db {
    use super::*;
    use actix_web::ResponseError;
    use blades_lib::static_data::StaticData;
    use blades_lib::user_data::{Backpack, CompleteInventory, CompleteWallet, Loadout, Treasury};
    use blades_lib::util::dungeon::generate_for_dungeon;
    use diesel_async::{AsyncConnection, AsyncPgConnection, SimpleAsyncConnection};
    use serde_json::{Value, json};
    use std::sync::OnceLock;

    /// 2026-05-03 00:00 UTC — inside the corpus's own event calendar.
    const NOW: i64 = 1_777_852_800;

    const TABLES: &str = "\
        CREATE TABLE characters ( \
            id UUID PRIMARY KEY, user_id UUID NOT NULL, character JSONB NOT NULL, \
            data JSONB NOT NULL, inventory JSONB NOT NULL, wallet JSONB NOT NULL, \
            town JSONB, server_state JSONB NOT NULL, source_alt_uuid UUID); \
        CREATE TABLE quests ( \
            id UUID NOT NULL, character_id UUID NOT NULL REFERENCES characters(id), \
            info JSONB NOT NULL, generated_data JSONB NOT NULL, dungeon_state JSONB, \
            initial_state JSONB, PRIMARY KEY (id, character_id));";
    const EVENT_TABLES: &str =
        include_str!("../../migrations/2026-09-04-000000-0000_add_event_quest_tables/up.sql");
    /// What an alt switch reads and writes besides the character (#334), and
    /// the match history a snapshot hands to the outgoing alt.
    const ALT_TABLES: &str = "\
        CREATE TABLE character_versions ( \
            id UUID PRIMARY KEY, character_id UUID NOT NULL, user_id UUID NOT NULL, \
            source_alt_uuid UUID, name TEXT NOT NULL DEFAULT '', \
            level INTEGER NOT NULL DEFAULT 0, character JSONB NOT NULL, \
            data JSONB NOT NULL, inventory JSONB NOT NULL, wallet JSONB NOT NULL, \
            town JSONB, server_state JSONB NOT NULL, \
            reason TEXT NOT NULL DEFAULT 'import', \
            saved_at BIGINT NOT NULL DEFAULT EXTRACT(EPOCH FROM now())::bigint); \
        CREATE TABLE device_bindings ( \
            device_id TEXT PRIMARY KEY, user_id UUID, active_alt_uuid UUID); \
        CREATE TABLE arena_match_results ( \
            id UUID PRIMARY KEY, character_id UUID NOT NULL, win BOOLEAN NOT NULL, \
            source_alt_uuid UUID);";

    struct World {
        sd: StaticData,
        gd: GameData,
        events: EventQuestData,
        dir: std::path::PathBuf,
        building_upgrades: Value,
    }

    fn world() -> &'static World {
        static WORLD: OnceLock<World> = OnceLock::new();
        WORLD.get_or_init(|| {
            let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../deploy/static");
            let read = |f: &str| std::fs::read_to_string(dir.join(f)).expect(f);
            World {
                sd: crate::static_loader::load(&dir),
                gd: serde_json::from_str(&read("parsed.json")).expect("parsed.json"),
                events: EventQuestData::from_json(
                    &serde_json::from_str(&read("event_quests.json")).expect("event_quests.json"),
                ),
                building_upgrades: serde_json::from_str(&read("building_upgrades.json"))
                    .expect("building_upgrades.json"),
                dir,
            }
        })
    }

    async fn fixture() -> Option<AsyncPgConnection> {
        let url = std::env::var("TEST_DATABASE_URL").ok()?;
        let mut conn = AsyncPgConnection::establish(&url)
            .await
            .expect("TEST_DATABASE_URL is set but unreachable");
        conn.begin_test_transaction()
            .await
            .expect("test transaction");
        let schema = format!("t{}", Uuid::new_v4().simple());
        conn.batch_execute(&format!(
            "CREATE SCHEMA {schema}; SET LOCAL search_path TO {schema};"
        ))
        .await
        .unwrap();
        conn.batch_execute(TABLES).await.unwrap();
        conn.batch_execute(EVENT_TABLES).await.unwrap();
        conn.batch_execute(ALT_TABLES).await.unwrap();
        for ddl in crate::admin::ALT_ROW_TABLE_MIGRATIONS {
            conn.batch_execute(ddl).await.unwrap();
        }
        Some(conn)
    }

    macro_rules! db {
        () => {
            match fixture().await {
                Some(c) => c,
                None => {
                    eprintln!("SKIP: TEST_DATABASE_URL unset — event run lifecycle NOT verified");
                    return;
                }
            }
        };
    }

    struct Player {
        user: Uuid,
        character: Uuid,
        instance: Uuid,
        template: Uuid,
    }

    /// A character holding one real minted event instance, stored the way `/quests`
    /// stores it.
    async fn seed(conn: &mut AsyncPgConnection) -> Player {
        let w = world();
        let (user, character) = (Uuid::new_v4(), Uuid::new_v4());
        let minted = crate::quest::event_quests::mint(&w.sd, &w.gd, character, 40, NOW)
            .into_iter()
            .next()
            .expect("the committed calendar opens an event at NOW");
        assert!(
            !minted.quest.objective_statuses.is_empty(),
            "an event instance has objectives to reset"
        );
        let inventory = CompleteInventory {
            backpack: Backpack::default(),
            loadout: Loadout::default(),
            treasury: Treasury::default(),
            overflow_treasury: Treasury::default(),
            backpack_version: 1,
            treasury_version: 0,
        };
        diesel::sql_query(
            "INSERT INTO characters (id, user_id, character, data, inventory, wallet, town, server_state) \
             VALUES ($1, $2, $3::jsonb, '{}'::jsonb, $4::jsonb, $5::jsonb, NULL, '{}'::jsonb)",
        )
        .bind::<diesel::sql_types::Uuid, _>(character)
        .bind::<diesel::sql_types::Uuid, _>(user)
        .bind::<diesel::sql_types::Text, _>(
            serde_json::to_string(&blades_lib::user_data::CompleteCharacter::default()).unwrap(),
        )
        .bind::<diesel::sql_types::Text, _>(serde_json::to_string(&inventory).unwrap())
        .bind::<diesel::sql_types::Text, _>(
            serde_json::to_string(&CompleteWallet::default()).unwrap(),
        )
        .execute(conn)
        .await
        .unwrap();
        diesel::sql_query(
            "INSERT INTO quests (id, character_id, info, generated_data) \
             VALUES ($1, $2, $3::jsonb, $4::jsonb)",
        )
        .bind::<diesel::sql_types::Uuid, _>(minted.quest_id)
        .bind::<diesel::sql_types::Uuid, _>(character)
        .bind::<diesel::sql_types::Text, _>(serde_json::to_string(&minted.quest).unwrap())
        .bind::<diesel::sql_types::Text, _>(serde_json::to_string(&minted.dungeon).unwrap())
        .execute(conn)
        .await
        .unwrap();
        Player {
            user,
            character,
            instance: minted.quest_id,
            template: minted.quest.gld_quest_id,
        }
    }

    fn b64(s: &str) -> B64EncodedData {
        B64EncodedData { b64: s.to_string() }
    }

    async fn enter(
        conn: &mut AsyncPgConnection,
        p: &Player,
        dungeon_instance: Option<&str>,
    ) -> Result<DungeonStatus, BladeApiError> {
        let w = world();
        // Read off the stored row, as `enter_quest_dungeon` does.
        let difficulty = quest_row_difficulty(&quest_info(conn, p).await);
        handle_event_dungeon_entry(
            conn,
            &w.gd,
            &w.events,
            &w.sd,
            p.character,
            p.template,
            p.instance,
            difficulty,
            EnterDungeonRequest {
                dungeon_instance: dungeon_instance.map(b64),
                current_state: b64("SAVE-AT-ENTRY"),
            },
            NOW,
        )
        .await
        .map(|r| r.0.dungeon_status)
    }

    async fn exit(conn: &mut AsyncPgConnection, p: &Player, restart: bool) -> Value {
        let r = event_dungeon_exit(
            conn,
            &world().gd,
            &world().sd,
            p.character,
            p.template,
            p.instance,
            restart,
            NOW,
        )
        .await
        .expect("exit is never refused");
        serde_json::to_value(r).unwrap()
    }

    async fn complete(conn: &mut AsyncPgConnection, p: &Player) -> Value {
        let r = crate::quest::complete_quest_in_tx(
            conn,
            &world().sd,
            &world().gd,
            &serde_json::json!({}),
            crate::town::TownStatics {
                static_data_path: &world().dir,
                building_upgrades: &world().building_upgrades,
                static_data: &world().sd,
            },
            p.user,
            p.character,
            p.instance,
            NOW,
        )
        .await
        .expect("/complete answers");
        serde_json::to_value(r).unwrap()
    }

    #[derive(diesel::QueryableByName)]
    struct JsonCol {
        #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Jsonb>)]
        v: Option<Value>,
    }

    async fn json_of(conn: &mut AsyncPgConnection, sql: &str, a: Uuid, b: Uuid) -> Option<Value> {
        diesel::sql_query(sql)
            .bind::<diesel::sql_types::Uuid, _>(a)
            .bind::<diesel::sql_types::Uuid, _>(b)
            .get_results::<JsonCol>(conn)
            .await
            .unwrap()
            .into_iter()
            .next()
            .and_then(|r| r.v)
    }

    /// The live attempt, if any.
    async fn attempt(conn: &mut AsyncPgConnection, p: &Player) -> Option<Value> {
        json_of(
            conn,
            "SELECT dungeon_state AS v FROM event_dungeons WHERE character_id = $1 AND dungeon_id = $2",
            p.character,
            p.template,
        )
        .await
    }

    /// When the stored attempt was entered, as epoch seconds. `entered_at` moves only
    /// when a fresh attempt starts, so it is what tells a new run from a resumed one.
    async fn attempt_entered_at(conn: &mut AsyncPgConnection, p: &Player) -> i64 {
        json_of(
            conn,
            "SELECT to_jsonb(extract(epoch FROM entered_at)::bigint) AS v FROM event_dungeons \
             WHERE character_id = $1 AND dungeon_id = $2",
            p.character,
            p.template,
        )
        .await
        .and_then(|v| v.as_i64())
        .expect("an attempt row")
    }

    async fn quest_info(conn: &mut AsyncPgConnection, p: &Player) -> Value {
        json_of(
            conn,
            "SELECT info AS v FROM quests WHERE id = $1 AND character_id = $2",
            p.instance,
            p.character,
        )
        .await
        .expect("the instance row")
    }

    /// `(experience, wallet)` — everything a payout could touch that matters here.
    async fn purse(conn: &mut AsyncPgConnection, p: &Player) -> (u64, Value) {
        let ch = json_of(
            conn,
            "SELECT character AS v FROM characters WHERE id = $1 AND id = $2",
            p.character,
            p.character,
        )
        .await
        .unwrap();
        let wallet = json_of(
            conn,
            "SELECT wallet AS v FROM characters WHERE id = $1 AND id = $2",
            p.character,
            p.character,
        )
        .await
        .unwrap();
        (ch["experience"].as_u64().unwrap_or(0), wallet)
    }

    async fn completions(conn: &mut AsyncPgConnection, p: &Player) -> i32 {
        #[derive(diesel::QueryableByName)]
        struct N {
            #[diesel(sql_type = diesel::sql_types::Integer)]
            n: i32,
        }
        diesel::sql_query(
            "SELECT completion_count AS n FROM event_completions WHERE character_id = $1 AND event_id = $2",
        )
        .bind::<diesel::sql_types::Uuid, _>(p.character)
        .bind::<diesel::sql_types::Uuid, _>(p.template)
        .get_results::<N>(conn)
        .await
        .unwrap()
        .into_iter().next()
        .map_or(0, |r| r.n)
    }

    /// Overwrite the live attempt's status, as a run in progress would have it.
    async fn mid_run(conn: &mut AsyncPgConnection, p: &Player, revives: u64, killed_enemy: &str) {
        let mut state = attempt(conn, p).await.expect("a live attempt");
        state["dungeonStatus"]["reviveCount"] = json!(revives);
        state["dungeonStatus"]["currentState"] = json!({"b64": "SAVE-MID-RUN"});
        let mut enemies = serde_json::Map::new();
        enemies.insert(
            format!("{killed_enemy}-2-0"),
            json!({
                "spawnGroupId": killed_enemy, "xpReward": 257, "killed": true,
                "time": 1_778_314_742_807u64,
                "loot": {"currencies": {"f8d27767-a85e-4fd6-a5bb-bf8a13d0daa2": 304}}
            }),
        );
        state["dungeonStatus"]["enemyStatus"] = Value::Object(enemies);
        diesel::sql_query(
            "UPDATE event_dungeons SET dungeon_state = $3 WHERE character_id = $1 AND dungeon_id = $2",
        )
        .bind::<diesel::sql_types::Uuid, _>(p.character)
        .bind::<diesel::sql_types::Uuid, _>(p.template)
        .bind::<diesel::sql_types::Jsonb, _>(state)
        .execute(conn)
        .await
        .unwrap();
    }

    fn keys(v: &Value) -> Vec<String> {
        let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
        k.sort();
        k
    }

    const ENEMY: &str = "045ad56d-b171-4ae5-a661-27e4b409faeb";

    /// Retail's restart: the attempt lives on, from the top, and nothing is paid.
    /// The stored attempt, which is what every kill is credited from, is the dungeon
    /// the quest row showed the client, and the dungeon reports the row's level.
    /// Before, the attempt was generated at level 1 / 100 XP whatever the row said.
    #[tokio::test]
    async fn the_attempt_is_stored_at_the_rows_level() {
        let mut conn = db!();
        let p = seed(&mut conn).await;
        let level = quest_info(&mut conn, &p).await["difficultyLevel"]
            .as_u64()
            .unwrap();
        assert!(
            level > 1,
            "a level-40 row is not level 1 — otherwise this proves nothing"
        );

        let stored_sql = "SELECT generated_data AS v FROM event_dungeons \
                          WHERE character_id = $1 AND dungeon_id = $2";
        let row_sql = "SELECT generated_data AS v FROM quests WHERE id = $1 AND character_id = $2";

        let status = enter(&mut conn, &p, Some("INSTANCE"))
            .await
            .expect("enters");
        assert_eq!(status.level, level, "the dungeon reports the row's level");
        let stored = json_of(&mut conn, stored_sql, p.character, p.template)
            .await
            .unwrap();
        let shown = json_of(&mut conn, row_sql, p.instance, p.character)
            .await
            .unwrap();
        assert_eq!(
            stored, shown,
            "the attempt is the dungeon the client was shown"
        );

        // A resume keeps it there.
        let status = enter(&mut conn, &p, None).await.expect("resumes");
        assert_eq!(status.level, level);
        let stored = json_of(&mut conn, stored_sql, p.character, p.template)
            .await
            .unwrap();
        assert_eq!(stored, shown);
    }

    /// An attempt started while entry generated everything at level 1 is healed by
    /// its next resume: data, and the level chests are minted at.
    #[tokio::test]
    async fn a_resume_heals_an_attempt_stored_at_level_1() {
        let mut conn = db!();
        let p = seed(&mut conn).await;
        let level = quest_info(&mut conn, &p).await["difficultyLevel"]
            .as_u64()
            .unwrap();
        enter(&mut conn, &p, Some("INSTANCE"))
            .await
            .expect("enters");

        // Put the row back the way the old entry left it.
        let dungeon = resolve_dungeon_settings_id(&world().gd, p.template, None).unwrap();
        let old = generate_for_dungeon(&world().gd, &dungeon, 1, 100).unwrap();
        diesel::sql_query(
            "UPDATE event_dungeons SET generated_data = $3::jsonb, \
             dungeon_state = jsonb_set(dungeon_state, '{dungeonStatus,level}', '1') \
             WHERE character_id = $1 AND dungeon_id = $2",
        )
        .bind::<diesel::sql_types::Uuid, _>(p.character)
        .bind::<diesel::sql_types::Uuid, _>(p.template)
        .bind::<diesel::sql_types::Text, _>(serde_json::to_string(&old).unwrap())
        .execute(&mut conn)
        .await
        .unwrap();

        let status = enter(&mut conn, &p, None).await.expect("resumes");
        assert_eq!(status.level, level, "healed from 1");
        let stored = json_of(
            &mut conn,
            "SELECT generated_data AS v FROM event_dungeons WHERE character_id = $1 AND dungeon_id = $2",
            p.character,
            p.template,
        )
        .await
        .unwrap();
        let shown = json_of(
            &mut conn,
            "SELECT generated_data AS v FROM quests WHERE id = $1 AND character_id = $2",
            p.instance,
            p.character,
        )
        .await
        .unwrap();
        assert_eq!(stored, shown);
    }

    #[tokio::test]
    async fn a_restart_keeps_the_attempt_resets_it_and_pays_nothing() {
        let mut conn = db!();
        let p = seed(&mut conn).await;
        let entered = enter(&mut conn, &p, Some("INSTANCE"))
            .await
            .expect("fresh enter");
        mid_run(&mut conn, &p, 2, ENEMY).await;
        // CONTROL: the run really is mid-way, so a reset below is observable.
        let before = attempt(&mut conn, &p).await.unwrap();
        assert_eq!(before["dungeonStatus"]["reviveCount"], json!(2));
        assert_eq!(
            before["dungeonStatus"]["enemyStatus"][format!("{ENEMY}-2-0")]["killed"],
            json!(true)
        );
        let paid_before = purse(&mut conn, &p).await;

        let out = exit(&mut conn, &p, true).await;

        assert_eq!(
            keys(&out),
            ["character", "dungeonStatus"],
            "retail's restart shape"
        );
        let status = &out["dungeonStatus"];
        assert_eq!(
            status["seed"],
            json!(entered.seed),
            "same run: seed unchanged"
        );
        assert_eq!(status["reviveCount"], json!(0));
        assert_eq!(
            status["enemyStatus"][format!("{ENEMY}-2-0")]["killed"],
            json!(false)
        );
        assert_eq!(status["currentState"]["b64"], json!("SAVE-MID-RUN"));
        assert!(out["character"]["currentQuestDungeon"].is_null());

        let kept = attempt(&mut conn, &p).await.expect("the attempt is KEPT");
        assert_eq!(
            kept["dungeonStatus"]["reviveCount"],
            json!(0),
            "and the reset is stored"
        );
        assert_eq!(completions(&mut conn, &p).await, 0, "no tier consumed");
        assert_eq!(purse(&mut conn, &p).await, paid_before, "nothing paid");
    }

    /// Dying and walking out — any exit with no `/complete` behind it — pays nothing,
    /// however many times it is repeated. The old exit paid a tier every time, so
    /// five walk-outs emptied the event.
    #[tokio::test]
    async fn an_exit_without_complete_pays_nothing_however_often() {
        let mut conn = db!();
        let p = seed(&mut conn).await;
        let paid_before = purse(&mut conn, &p).await;
        enter(&mut conn, &p, Some("INSTANCE"))
            .await
            .expect("fresh enter");

        for (i, restart) in [false, true, false, false, true, false]
            .into_iter()
            .enumerate()
        {
            let out = exit(&mut conn, &p, restart).await;
            assert!(
                out.get("dungeonStatus").is_some(),
                "exit {i}: the attempt is kept"
            );
            assert!(
                out.get("gameEventQuest").is_none(),
                "exit {i}: the run did not end"
            );
            enter(&mut conn, &p, None).await.expect("and resumes");
        }
        assert_eq!(completions(&mut conn, &p).await, 0);
        assert_eq!(
            purse(&mut conn, &p).await,
            paid_before,
            "six exits, nothing paid"
        );
        assert_eq!(quest_info(&mut conn, &p).await["completed"], json!(false));
    }

    /// The owner's sequence from 2026-09-24: enter, die, restart, resume. The resume
    /// arrives without `dungeonInstance` and must find the attempt.
    #[tokio::test]
    async fn enter_restart_resume_succeeds() {
        let mut conn = db!();
        let p = seed(&mut conn).await;
        let entered = enter(&mut conn, &p, Some("INSTANCE"))
            .await
            .expect("fresh enter");
        mid_run(&mut conn, &p, 1, ENEMY).await;
        exit(&mut conn, &p, true).await;

        let resumed = enter(&mut conn, &p, None)
            .await
            .expect("the resume after a restart");
        assert_eq!(resumed.seed, entered.seed, "it is the same run");
        assert_eq!(resumed.revive_count, 0);
    }

    /// Tracker #782 ("Golden Madness": enemies drop nothing). The player walked out
    /// of an unfinished run on 2026-11-07; retail keeps that attempt, and so do we.
    /// The event's next window opened four weeks later and his enter RESUMED the
    /// November attempt: its `enemyStatus` still said those enemies were killed and
    /// looted, so every kill of them paid no XP and every corpse paid nothing.
    /// An attempt kept from a previous window of the event is over — the window it
    /// belonged to is — and the enter starts a fresh run.
    #[tokio::test]
    async fn an_attempt_kept_from_a_previous_window_is_not_resumed() {
        let mut conn = db!();
        let p = seed(&mut conn).await;
        enter(&mut conn, &p, Some("INSTANCE"))
            .await
            .expect("fresh enter");
        mid_run(&mut conn, &p, 1, ENEMY).await;
        exit(&mut conn, &p, false).await;
        assert!(attempt(&mut conn, &p).await.is_some(), "walking out keeps it");

        // That attempt was entered before the window open at NOW began.
        let window_start =
            event_window_start_at(&world().sd, p.template, NOW).expect("an open window at NOW");
        let kept_entered_at = window_start - chrono::Duration::days(28);
        diesel::sql_query(
            "UPDATE event_dungeons SET entered_at = $3 WHERE character_id = $1 AND dungeon_id = $2",
        )
        .bind::<diesel::sql_types::Uuid, _>(p.character)
        .bind::<diesel::sql_types::Uuid, _>(p.template)
        .bind::<diesel::sql_types::Timestamp, _>(kept_entered_at)
        .execute(&mut conn)
        .await
        .unwrap();

        let entered = enter(&mut conn, &p, Some("INSTANCE"))
            .await
            .expect("the new window's enter");
        assert!(
            entered.enemy_status.is_empty(),
            "no enemy of the old window's run is still dead: {:?}",
            entered.enemy_status.keys().collect::<Vec<_>>()
        );
        assert_eq!(entered.revive_count, 0);
        // A fresh attempt re-dates the row; a resume leaves it alone (the control
        // below). The seed cannot tell the two apart: since S1 a first enter reports
        // the quest row's own seed, and only an exit after a COMPLETED run rolls a new
        // one — the kept run was walked out of unfinished, so its layout seed stands,
        // as retail's did. What #782 is about, the old run's dead enemies and looted
        // corpses, is pinned by the enemy-status checks.
        assert!(
            attempt_entered_at(&mut conn, &p).await > kept_entered_at.and_utc().timestamp(),
            "a new run, not the kept one"
        );
        assert_eq!(
            json!(entered.seed),
            quest_info(&mut conn, &p).await["seed"],
            "the new run reports the quest's own seed (S1)"
        );
        let stored = attempt(&mut conn, &p).await.expect("a live attempt");
        assert_eq!(
            stored["dungeonStatus"]["enemyStatus"],
            json!({}),
            "what kills are credited against is the new run"
        );
    }

    /// The control for the test above: inside the window, the kept attempt is still
    /// what a resume finds.
    #[tokio::test]
    async fn an_attempt_kept_inside_the_window_is_still_resumed() {
        let mut conn = db!();
        let p = seed(&mut conn).await;
        let first = enter(&mut conn, &p, Some("INSTANCE"))
            .await
            .expect("fresh enter");
        mid_run(&mut conn, &p, 1, ENEMY).await;
        exit(&mut conn, &p, false).await;

        let entered_at = attempt_entered_at(&mut conn, &p).await;

        let resumed = enter(&mut conn, &p, None).await.expect("resumes");
        assert_eq!(resumed.seed, first.seed, "the same run");
        assert_eq!(resumed.enemy_status.len(), 1, "its kill is kept");
        assert_eq!(
            attempt_entered_at(&mut conn, &p).await,
            entered_at,
            "a resume does not re-date the attempt"
        );
    }

    /// A resume that finds NO live attempt — rows the old exit stranded — starts the
    /// run again from the stored dungeon instead of 400ing. (With no row at all it
    /// starts fresh too since #334 — `missing_or_unreadable_event_state_starts_a_fresh_run`;
    /// it used to be refused here, which is what an alt arriving without event
    /// state would have hit.)
    #[tokio::test]
    async fn a_resume_with_no_live_attempt_starts_a_fresh_one_from_the_stored_dungeon() {
        let mut conn = db!();
        let p = seed(&mut conn).await;

        let entered = enter(&mut conn, &p, Some("INSTANCE"))
            .await
            .expect("fresh enter");
        // What the old exit left behind: dungeon_state NULL, entry_count 1.
        diesel::sql_query("UPDATE event_dungeons SET dungeon_state = NULL WHERE character_id = $1")
            .bind::<diesel::sql_types::Uuid, _>(p.character)
            .execute(&mut conn)
            .await
            .unwrap();

        let healed = enter(&mut conn, &p, None).await.expect("no longer a 400");
        assert_eq!(healed.revive_count, 0);
        assert!(
            attempt(&mut conn, &p).await.is_some(),
            "a live attempt again"
        );
        let _ = entered;
    }

    /// The whole ladder. Each real completion pays exactly its own tier, once, on
    /// `/complete`; a replayed `/complete` pays nothing; the exit that follows pays
    /// nothing and sets the instance up for its next run; the last tier ends the event.
    #[tokio::test]
    async fn complete_pays_each_tier_exactly_once_and_exit_pays_nothing() {
        let mut conn = db!();
        let p = seed(&mut conn).await;
        let tmpl = world()
            .sd
            .event_quests
            .templates
            .get(&p.template)
            .expect("template");
        let tiers = tmpl.milestone_count();
        assert!(tiers >= 2, "a ladder, or this proves nothing");
        let quest: Quest = serde_json::from_value(quest_info(&mut conn, &p).await).unwrap();

        let mut paid = Vec::new();
        for n in 0..tiers {
            enter(&mut conn, &p, Some("INSTANCE"))
                .await
                .unwrap_or_else(|e| panic!("run {n}: {e}"));

            let (xp0, _) = purse(&mut conn, &p).await;
            let first = complete(&mut conn, &p).await;
            let want = crate::quest::event_milestone_reward(&world().sd, p.instance, &quest, n)
                .expect("a tier left");
            assert_eq!(
                first["reward"],
                serde_json::to_value(&want).unwrap(),
                "run {n} pays tier {n}"
            );
            assert!(
                want.character_xp > 0,
                "tier {n} carries xp, so the xp check below bites"
            );
            let (xp1, wallet1) = purse(&mut conn, &p).await;
            assert_eq!(
                xp1,
                xp0 + want.character_xp,
                "run {n}: paid into the character"
            );
            assert_eq!(completions(&mut conn, &p).await as usize, n + 1);
            assert_eq!(
                first["character"]["completedQuests"][p.instance.to_string()],
                json!(n + 1),
                "the checkmark mirror is the tier counter"
            );

            let replay = complete(&mut conn, &p).await;
            assert_eq!(
                serde_json::from_value::<blades_lib::economy::RewardGrant>(
                    replay["reward"].clone()
                )
                .unwrap()
                .is_empty(),
                true,
                "run {n}: a replayed /complete pays nothing"
            );
            assert_eq!(completions(&mut conn, &p).await as usize, n + 1);

            let out = exit(&mut conn, &p, false).await;
            assert_eq!(
                purse(&mut conn, &p).await,
                (xp1, wallet1),
                "run {n}: exit pays nothing"
            );
            assert!(
                attempt(&mut conn, &p).await.is_none(),
                "run {n}: a completed run ends"
            );
            assert!(out.get("dungeonStatus").is_none());
            let info = quest_info(&mut conn, &p).await;
            assert_eq!(
                info["completed"],
                json!(false),
                "run {n}: reset for the next run"
            );
            assert!(
                info["objectiveStatuses"]
                    .as_object()
                    .unwrap()
                    .values()
                    .all(|s| s == &json!({"status": "Active", "progress": 0.0, "completed": false})),
                "run {n}: objectives reset"
            );
            if n + 1 < tiers {
                assert_eq!(
                    keys(&out),
                    ["character", "dungeonGeneratedDataList", "gameEventQuest"]
                );
                assert_eq!(out["gameEventQuest"]["questId"], json!(p.instance));
            } else {
                assert_eq!(
                    keys(&out),
                    ["character", "gameEventQuestFinished"],
                    "the last tier"
                );
            }
            paid.push(first["reward"].clone());
        }
        assert_ne!(paid[0], paid[1], "successive runs pay successive tiers");

        let err = enter(&mut conn, &p, Some("INSTANCE"))
            .await
            .expect_err("event finished");
        assert_eq!(err.status_code().as_u16(), 403);
    }

    /// An event tier's reward carrying `townXp` pays it into the town and answers
    /// with the town, as `/complete` does for every quest (#353); a tier without
    /// it answers with none. Client data only: no shipped event ladder carries
    /// `townXp`, so the row's tier 0 is given 40 here.
    #[tokio::test]
    async fn an_event_tier_paying_town_xp_pays_the_town() {
        let mut conn = db!();
        let p = seed(&mut conn).await;
        diesel::sql_query(
            "UPDATE quests SET info = jsonb_set(info, '{rewards,0,townXp}', '40') WHERE id = $1",
        )
        .bind::<diesel::sql_types::Uuid, _>(p.instance)
        .execute(&mut conn)
        .await
        .unwrap();
        diesel::sql_query(
            "UPDATE characters SET town = '{\"levelInfo\":{\"level\":1,\"experiencePoints\":525},\"validationFlags\":0,\"districts\":[]}'::jsonb, \
             server_state = '{\"townSitesBackfilled\":true,\"storeTownXpBackfilled\":true}'::jsonb WHERE id = $1",
        )
        .bind::<diesel::sql_types::Uuid, _>(p.character)
        .execute(&mut conn)
        .await
        .unwrap();
        let town_xp =
            |v: Option<Value>| v.expect("a town")["levelInfo"]["experiencePoints"].clone();

        enter(&mut conn, &p, Some("INSTANCE"))
            .await
            .expect("tier 0");
        let first = complete(&mut conn, &p).await;
        assert_eq!(first["reward"]["townXp"], json!(40));
        assert_eq!(first["town"]["levelInfo"]["experiencePoints"], json!(565));
        let sql = "SELECT town AS v FROM characters WHERE id = $1 AND $2 = $2";
        assert_eq!(
            town_xp(json_of(&mut conn, sql, p.character, p.character).await),
            json!(565)
        );
        exit(&mut conn, &p, false).await;

        enter(&mut conn, &p, Some("INSTANCE"))
            .await
            .expect("tier 1");
        let second = complete(&mut conn, &p).await;
        assert!(
            second["reward"].get("townXp").is_none(),
            "tier 1 carries no townXp"
        );
        assert!(second.get("town").is_none(), "no town without townXp");
        assert_eq!(
            town_xp(json_of(&mut conn, sql, p.character, p.character).await),
            json!(565)
        );
    }

    /// The old exit never reset an instance, so rows are sitting on production with
    /// `completed: true`. Left alone, every later run's `/complete` would read as a
    /// replay and pay nothing; the next fresh run resets it instead.
    #[tokio::test]
    async fn a_row_left_completed_by_the_old_exit_pays_on_its_next_run() {
        let mut conn = db!();
        let p = seed(&mut conn).await;
        diesel::sql_query(
            "UPDATE quests SET info = jsonb_set(info, '{completed}', 'true') WHERE id = $1",
        )
        .bind::<diesel::sql_types::Uuid, _>(p.instance)
        .execute(&mut conn)
        .await
        .unwrap();

        enter(&mut conn, &p, Some("INSTANCE"))
            .await
            .expect("fresh enter");
        let out = complete(&mut conn, &p).await;
        let reward: blades_lib::economy::RewardGrant =
            serde_json::from_value(out["reward"].clone()).unwrap();
        assert!(!reward.is_empty(), "the run pays its tier");
        assert_eq!(completions(&mut conn, &p).await, 1);
    }

    // ------------------------------------------------------------ ordinary quests

    /// An ordinary quest row with a live attempt, `completed` as given.
    async fn ordinary(conn: &mut AsyncPgConnection, completed: bool) -> (Uuid, Uuid) {
        let p = seed(conn).await;
        let quest_id = Uuid::new_v4();
        let mut info = quest_info(conn, &p).await;
        info["type"] = json!("NORMAL");
        info["completed"] = json!(completed);
        let mut enemies = serde_json::Map::new();
        enemies.insert(
            format!("{ENEMY}-0-0"),
            json!({"spawnGroupId": ENEMY, "xpReward": 1, "killed": true, "time": 1, "loot": {}}),
        );
        let state = json!({"dungeonStatus": {
            "dungeonSettingsIds": [Uuid::new_v4()], "reviveCount": 2, "level": 20,
            "seed": 578299371, "currentState": {"b64": "SAVE"}, "algorithmVersion": 1,
            "version": 1, "enemyStatus": Value::Object(enemies)
        }});
        diesel::sql_query(
            "INSERT INTO quests (id, character_id, info, generated_data, dungeon_state, initial_state) \
             VALUES ($1, $2, $3, 'null'::jsonb, $4, '{\"b64\":\"INSTANCE\"}'::jsonb)",
        )
        .bind::<diesel::sql_types::Uuid, _>(quest_id)
        .bind::<diesel::sql_types::Uuid, _>(p.character)
        .bind::<diesel::sql_types::Jsonb, _>(info)
        .bind::<diesel::sql_types::Jsonb, _>(state)
        .execute(conn)
        .await
        .unwrap();
        (p.character, quest_id)
    }

    async fn ordinary_state(conn: &mut AsyncPgConnection, (c, q): (Uuid, Uuid)) -> Option<Value> {
        json_of(
            conn,
            "SELECT dungeon_state AS v FROM quests WHERE id = $2 AND character_id = $1",
            c,
            q,
        )
        .await
    }

    /// The same restart gap existed on story quests and jobs.
    #[tokio::test]
    async fn an_ordinary_restart_keeps_and_resets_the_attempt() {
        let mut conn = db!();
        let row = ordinary(&mut conn, false).await;
        let out = serde_json::to_value(
            quest_dungeon_exit(&mut conn, row.0, row.1, true)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(keys(&out), ["character", "dungeonStatus"]);
        assert_eq!(out["dungeonStatus"]["seed"], json!(578299371));
        assert_eq!(out["dungeonStatus"]["reviveCount"], json!(0));
        let kept = ordinary_state(&mut conn, row).await.expect("kept");
        assert_eq!(kept["dungeonStatus"]["reviveCount"], json!(0));
        assert_eq!(
            kept["dungeonStatus"]["enemyStatus"][format!("{ENEMY}-0-0")]["killed"],
            json!(false)
        );
    }

    /// Walking out of an unfinished story dungeon keeps it (retail: 3/3), and a
    /// completed one ends — the control that the kept case is not "never clear".
    #[tokio::test]
    async fn an_ordinary_exit_ends_the_attempt_only_when_completed() {
        let mut conn = db!();
        let unfinished = ordinary(&mut conn, false).await;
        let out = serde_json::to_value(
            quest_dungeon_exit(&mut conn, unfinished.0, unfinished.1, false)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(keys(&out), ["character", "dungeonStatus"]);
        assert_eq!(
            out["dungeonStatus"]["reviveCount"],
            json!(2),
            "left, not restarted"
        );
        assert!(ordinary_state(&mut conn, unfinished).await.is_some());

        let finished = ordinary(&mut conn, true).await;
        let out = serde_json::to_value(
            quest_dungeon_exit(&mut conn, finished.0, finished.1, false)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(keys(&out), ["character"], "retail's completed-exit shape");
        assert!(ordinary_state(&mut conn, finished).await.is_none());
        assert!(out["character"]["currentQuestDungeon"].is_null());
    }

    // ---------------------------------------------------------------------
    // Report #334: an event is per ALT, not per account. Every alt of a user
    // takes turns on one live character id, so the event rows keyed by it must
    // travel with the alt the way its quest rows do (#451).
    // ---------------------------------------------------------------------

    const ALT_A: &str = "2e3e49ad-0000-4000-8000-00000000000a";
    const ALT_B: &str = "478b5406-0000-4000-8000-00000000000b";

    fn alt(s: &str) -> Uuid {
        Uuid::parse_str(s).unwrap()
    }

    /// The live row as alt A, plus a kept version of alt B: a character that has
    /// never played the event here, carrying `server_state` as given.
    async fn two_alts(conn: &mut AsyncPgConnection, b_server_state: Value) -> Player {
        let p = seed(conn).await;
        diesel::sql_query("UPDATE characters SET source_alt_uuid = $2 WHERE id = $1")
            .bind::<diesel::sql_types::Uuid, _>(p.character)
            .bind::<diesel::sql_types::Uuid, _>(alt(ALT_A))
            .execute(conn)
            .await
            .unwrap();
        diesel::sql_query(
            "INSERT INTO character_versions \
               (id, character_id, user_id, source_alt_uuid, name, level, character, data, \
                inventory, wallet, town, server_state, reason, saved_at) \
             SELECT $2, id, user_id, $3, 'newmunk', 5, $4::jsonb, data, inventory, wallet, \
                    town, $5, 'switch', 1 \
               FROM characters WHERE id = $1",
        )
        .bind::<diesel::sql_types::Uuid, _>(p.character)
        .bind::<diesel::sql_types::Uuid, _>(Uuid::new_v4())
        .bind::<diesel::sql_types::Uuid, _>(alt(ALT_B))
        .bind::<diesel::sql_types::Text, _>(
            serde_json::to_string(&blades_lib::user_data::CompleteCharacter::default()).unwrap(),
        )
        .bind::<diesel::sql_types::Jsonb, _>(b_server_state)
        .execute(conn)
        .await
        .unwrap();
        p
    }

    async fn switch_to(conn: &mut AsyncPgConnection, p: &Player, to: &str) {
        crate::admin::apply_switch_alt(
            conn,
            &crate::admin::SwitchAltRequest {
                user_id: p.user,
                alt_uuid: alt(to),
                device_id: None,
            },
        )
        .await
        .unwrap_or_else(|e| panic!("switch to {to}: {e}"));
        // `/quests` mints the event instance for whichever alt is live; its id is
        // deterministic per character id, so it is the same row id for both alts.
        diesel::sql_query(
            "INSERT INTO quests (id, character_id, info, generated_data) \
             SELECT $1, $2, info, generated_data FROM ( \
               SELECT $3::jsonb AS info, $4::jsonb AS generated_data) x \
             ON CONFLICT DO NOTHING",
        )
        .bind::<diesel::sql_types::Uuid, _>(p.instance)
        .bind::<diesel::sql_types::Uuid, _>(p.character)
        .bind::<diesel::sql_types::Text, _>({
            let m = minted(p);
            serde_json::to_string(&m.quest).unwrap()
        })
        .bind::<diesel::sql_types::Text, _>({
            let m = minted(p);
            serde_json::to_string(&m.dungeon).unwrap()
        })
        .execute(conn)
        .await
        .unwrap();
    }

    fn minted(p: &Player) -> crate::quest::event_quests::MintedEventQuest {
        let w = world();
        crate::quest::event_quests::mint(&w.sd, &w.gd, p.character, 40, NOW)
            .into_iter()
            .next()
            .unwrap()
    }

    fn tiers_of(p: &Player) -> usize {
        world()
            .sd
            .event_quests
            .templates
            .get(&p.template)
            .unwrap()
            .milestone_count()
    }

    /// One full run: enter, complete, walk out.
    async fn run_once(conn: &mut AsyncPgConnection, p: &Player, label: &str) -> Value {
        enter(conn, p, Some("INSTANCE"))
            .await
            .unwrap_or_else(|e| panic!("{label}: enter refused: {e}"));
        let done = complete(conn, p).await;
        exit(conn, p, false).await;
        done
    }

    async fn count(conn: &mut AsyncPgConnection, sql: &str, c: Uuid) -> i64 {
        #[derive(diesel::QueryableByName)]
        struct N {
            #[diesel(sql_type = diesel::sql_types::BigInt)]
            n: i64,
        }
        diesel::sql_query(sql)
            .bind::<diesel::sql_types::Uuid, _>(c)
            .get_result::<N>(conn)
            .await
            .unwrap()
            .n
    }

    /// The report, end to end. Alt A finishes every tier; alt B, switched to on
    /// the same live character id, can start the event and complete a tier of its
    /// own; switching back finds A still finished, and B's progress is kept for B.
    #[tokio::test]
    async fn an_event_finished_on_one_alt_is_fresh_on_another() {
        let mut conn = db!();
        let p = two_alts(&mut conn, json!({})).await;
        let tiers = tiers_of(&p);

        for n in 0..tiers {
            run_once(&mut conn, &p, &format!("alt A run {n}")).await;
        }
        assert_eq!(completions(&mut conn, &p).await as usize, tiers);
        let refused = enter(&mut conn, &p, Some("INSTANCE")).await.unwrap_err();
        assert_eq!(
            refused.status_code().as_u16(),
            403,
            "A has finished the event"
        );

        switch_to(&mut conn, &p, ALT_B).await;
        assert_eq!(
            completions(&mut conn, &p).await,
            0,
            "B arrives with a fresh event"
        );
        let first = run_once(&mut conn, &p, "alt B run 0").await;
        let want = crate::quest::event_milestone_reward(
            &world().sd,
            p.instance,
            &serde_json::from_value(quest_info(&mut conn, &p).await).unwrap(),
            0,
        )
        .unwrap();
        assert_eq!(
            first["reward"],
            serde_json::to_value(&want).unwrap(),
            "B is paid tier 1"
        );
        assert_eq!(completions(&mut conn, &p).await, 1);

        switch_to(&mut conn, &p, ALT_A).await;
        assert_eq!(
            completions(&mut conn, &p).await as usize,
            tiers,
            "A is still finished"
        );
        let refused = enter(&mut conn, &p, Some("INSTANCE")).await.unwrap_err();
        assert_eq!(
            refused.status_code().as_u16(),
            403,
            "and still cannot replay it"
        );

        switch_to(&mut conn, &p, ALT_B).await;
        assert_eq!(
            completions(&mut conn, &p).await,
            1,
            "B's own tier came back with B"
        );
        run_once(&mut conn, &p, "alt B run 1").await;
        assert_eq!(completions(&mut conn, &p).await, 2);
    }

    /// A version kept before events were parked (it has `parkedQuests` but no
    /// event keys) arrives with NO event state: the live rows are the outgoing
    /// alt's and leave with it. An attempt in progress — with a JSON `null` in
    /// its NOT NULL `generated_data`, as dialogue rows have in `quests` — makes
    /// the round trip intact.
    #[tokio::test]
    async fn a_version_without_parked_events_arrives_with_none() {
        let mut conn = db!();
        let p = two_alts(&mut conn, json!({"parkedQuests": []})).await;
        run_once(&mut conn, &p, "alt A run 0").await;
        enter(&mut conn, &p, Some("INSTANCE"))
            .await
            .expect("A's second run");
        diesel::sql_query(
            "UPDATE event_dungeons SET generated_data = 'null'::jsonb WHERE character_id = $1",
        )
        .bind::<diesel::sql_types::Uuid, _>(p.character)
        .execute(&mut conn)
        .await
        .unwrap();
        let a_attempt = attempt(&mut conn, &p).await.expect("A mid-run");

        switch_to(&mut conn, &p, ALT_B).await;
        let c = p.character;
        assert_eq!(
            count(
                &mut conn,
                "SELECT count(*) AS n FROM event_completions WHERE character_id = $1",
                c
            )
            .await,
            0
        );
        assert_eq!(
            count(
                &mut conn,
                "SELECT count(*) AS n FROM event_dungeons WHERE character_id = $1",
                c
            )
            .await,
            0
        );
        assert!(
            live_server_state(&mut conn, c)
                .await
                .get("parkedEventCompletions")
                .is_none(),
            "the parking keys never reach the live row"
        );

        switch_to(&mut conn, &p, ALT_A).await;
        assert_eq!(completions(&mut conn, &p).await, 1, "A's counter came back");
        assert_eq!(
            attempt(&mut conn, &p).await,
            Some(a_attempt),
            "A's attempt came back"
        );
        assert_eq!(
            json_of(
                &mut conn,
                "SELECT generated_data AS v FROM event_dungeons WHERE character_id = $1 AND dungeon_id = $2",
                p.character,
                p.template
            )
            .await,
            Some(Value::Null),
            "JSON null stays JSON null"
        );
        assert!(
            live_server_state(&mut conn, c)
                .await
                .get("parkedEventDungeons")
                .is_none()
        );
    }

    async fn live_server_state(conn: &mut AsyncPgConnection, c: Uuid) -> Value {
        json_of(
            conn,
            "SELECT server_state AS v FROM characters WHERE id = $1 AND id = $2",
            c,
            c,
        )
        .await
        .unwrap()
    }

    /// The state production is in today (#334): the counter on the live row says
    /// every tier is done — another alt's — while this character's own
    /// `completedQuests` has never seen the event. That is an inconsistency, not
    /// a finished event: the player gets a fresh run and tier 1, not a 403.
    #[tokio::test]
    async fn a_counter_ahead_of_the_characters_own_record_is_not_a_403() {
        let mut conn = db!();
        let p = seed(&mut conn).await;
        let tiers = tiers_of(&p);
        diesel::sql_query(
            "INSERT INTO event_completions (character_id, event_id, completion_count) VALUES ($1, $2, $3)",
        )
        .bind::<diesel::sql_types::Uuid, _>(p.character)
        .bind::<diesel::sql_types::Uuid, _>(p.template)
        .bind::<diesel::sql_types::Integer, _>(tiers as i32)
        .execute(&mut conn)
        .await
        .unwrap();

        let done = run_once(&mut conn, &p, "inconsistent counter").await;
        assert!(
            !serde_json::from_value::<blades_lib::economy::RewardGrant>(done["reward"].clone())
                .unwrap()
                .is_empty(),
            "the run pays its first tier"
        );
        assert_eq!(completions(&mut conn, &p).await, 1);
        assert_eq!(
            done["character"]["completedQuests"][p.instance.to_string()],
            json!(1)
        );
    }

    /// Missing event state: a resume (no `dungeonInstance`) with no attempt row at
    /// all, and a stored attempt that no longer parses. Both start a fresh run;
    /// neither is a 400.
    #[tokio::test]
    async fn missing_or_unreadable_event_state_starts_a_fresh_run() {
        let mut conn = db!();
        let p = seed(&mut conn).await;
        let fresh = enter(&mut conn, &p, None)
            .await
            .expect("a resume with nothing stored");
        assert_eq!(fresh.revive_count, 0);
        assert!(attempt(&mut conn, &p).await.is_some(), "a live attempt now");

        diesel::sql_query(
            "UPDATE event_dungeons SET dungeon_state = '{\"garbage\": true}'::jsonb WHERE character_id = $1",
        )
        .bind::<diesel::sql_types::Uuid, _>(p.character)
        .execute(&mut conn)
        .await
        .unwrap();
        let again = enter(&mut conn, &p, Some("INSTANCE"))
            .await
            .expect("an unreadable attempt");
        assert_eq!(again.revive_count, 0);
        assert!(
            attempt(&mut conn, &p)
                .await
                .unwrap()
                .get("dungeonStatus")
                .is_some(),
            "replaced by a readable one"
        );
    }

    /// Restoring a kept version brings its event rows back too, and the state it
    /// replaces keeps its own (the same rule as its quest rows).
    #[tokio::test]
    async fn restoring_a_version_brings_its_event_state_back() {
        let mut conn = db!();
        let p = two_alts(&mut conn, json!({})).await;
        run_once(&mut conn, &p, "alt A run 0").await;
        switch_to(&mut conn, &p, ALT_B).await;
        assert_eq!(completions(&mut conn, &p).await, 0);

        #[derive(diesel::QueryableByName)]
        struct V {
            #[diesel(sql_type = diesel::sql_types::Uuid)]
            id: Uuid,
        }
        let a_version = diesel::sql_query(
            "SELECT id FROM character_versions WHERE source_alt_uuid = $1 \
             ORDER BY saved_at DESC LIMIT 1",
        )
        .bind::<diesel::sql_types::Uuid, _>(alt(ALT_A))
        .get_result::<V>(&mut conn)
        .await
        .unwrap()
        .id;
        crate::admin::apply_restore(&mut conn, a_version)
            .await
            .expect("restore");
        assert_eq!(completions(&mut conn, &p).await, 1, "A's counter is back");
    }

    /// The other direction: an alt that arrived without its event rows (a version
    /// kept before they were parked) but whose own record says every tier of this
    /// window is done is still done. Fresh rows must not pay those tiers again.
    #[tokio::test]
    async fn an_alt_without_event_rows_but_a_finished_record_is_not_paid_again() {
        let mut conn = db!();
        let p = seed(&mut conn).await;
        let tiers = tiers_of(&p);
        diesel::sql_query(
            "UPDATE characters SET character = jsonb_set(character, '{completedQuests}', \
               jsonb_build_object($2::text, $3::int)) WHERE id = $1",
        )
        .bind::<diesel::sql_types::Uuid, _>(p.character)
        .bind::<diesel::sql_types::Text, _>(p.instance.to_string())
        .bind::<diesel::sql_types::Integer, _>(tiers as i32)
        .execute(&mut conn)
        .await
        .unwrap();
        let refused = enter(&mut conn, &p, Some("INSTANCE")).await.unwrap_err();
        assert_eq!(
            refused.status_code().as_u16(),
            403,
            "finished, as the game shows it"
        );
        assert_eq!(completions(&mut conn, &p).await as usize, tiers);
    }

    // ---- tracker #566: crash resume via `currentQuestDungeon` ----

    async fn pointer(conn: &mut AsyncPgConnection, c: Uuid) -> Value {
        json_of(
            conn,
            "SELECT character->'currentQuestDungeon' AS v FROM characters WHERE id = $1 AND $2 = $2",
            c,
            c,
        )
        .await
        .unwrap_or(Value::Null)
    }

    async fn boot(conn: &mut AsyncPgConnection, p: &Player, now: i64) -> Value {
        let stored = pointer(conn, p.character).await;
        crate::quest::boot_current_dungeon(
            conn,
            &world().sd,
            &world().gd,
            p.character,
            40,
            &stored,
            now,
        )
        .await
    }

    /// Retail: boot `GET character`/`/quests` named the instance while inside
    /// (2026-06-03 Flappety: auth -> `update` on the same event, no `/enter`) and every
    /// exit answered `null`. An event pointer is served only while its window is open:
    /// a rolled-over window would send the client into a quest `/quests` no longer
    /// advertises.
    #[tokio::test]
    async fn boot_names_an_open_event_run_until_exit_or_rollover() {
        let mut conn = db!();
        let p = seed(&mut conn).await;
        enter(&mut conn, &p, Some("INSTANCE"))
            .await
            .expect("fresh enter");
        mark_current_dungeon(&mut conn, p.character, p.instance)
            .await
            .unwrap();
        let id = Value::String(p.instance.to_string());
        assert_eq!(
            pointer(&mut conn, p.character).await,
            id,
            "enter stores the instance"
        );
        assert_eq!(
            boot(&mut conn, &p, NOW).await,
            id,
            "served while the window is open"
        );
        assert_eq!(
            boot(&mut conn, &p, NOW + 120 * 86_400).await,
            Value::Null,
            "a rolled-over window is never served"
        );
        let out = exit(&mut conn, &p, false).await;
        assert_eq!(out["character"]["currentQuestDungeon"], Value::Null);
        assert_eq!(
            pointer(&mut conn, p.character).await,
            Value::Null,
            "exit clears it"
        );
    }

    /// Report #590: tier 1 `/complete`d, then the app closed before `/exit`. Retail's
    /// next boot still named the instance (7ea38e1a, 2026-06-03: `completed: true`,
    /// old seed) and the client's `/exit` on it handed over the next tier. We
    /// answered `null`, so the client went to town and its next enter resumed the
    /// finished run: no containers, no chest, no completion.
    #[tokio::test]
    async fn boot_names_a_completed_unexited_event_run_and_its_exit_hands_over_the_next_tier() {
        let mut conn = db!();
        let p = seed(&mut conn).await;
        let quest: Quest = serde_json::from_value(quest_info(&mut conn, &p).await).unwrap();
        enter(&mut conn, &p, Some("INSTANCE"))
            .await
            .expect("fresh enter");
        mark_current_dungeon(&mut conn, p.character, p.instance)
            .await
            .unwrap();
        complete(&mut conn, &p).await;
        assert_eq!(completions(&mut conn, &p).await, 1);
        let old_seed = quest_info(&mut conn, &p).await["seed"].clone();
        // No `/exit`: the app dies here, and relaunches.

        assert_eq!(
            boot(&mut conn, &p, NOW).await,
            Value::String(p.instance.to_string()),
            "the relaunch is pointed at the finished run, as retail did"
        );

        let out = exit(&mut conn, &p, false).await;
        let next = &out["gameEventQuest"];
        assert_eq!(next["completed"], json!(false), "the next run: {out}");
        assert_ne!(next["seed"], old_seed, "with a fresh seed");
        assert_eq!(out["character"]["currentQuestDungeon"], Value::Null);
        assert!(
            attempt(&mut conn, &p).await.is_none(),
            "the finished attempt ended"
        );
        assert_eq!(boot(&mut conn, &p, NOW).await, Value::Null);

        enter(&mut conn, &p, Some("INSTANCE"))
            .await
            .expect("the tier-2 enter");
        let paid = complete(&mut conn, &p).await;
        let want = crate::quest::event_milestone_reward(&world().sd, p.instance, &quest, 1)
            .expect("a second tier");
        assert_eq!(
            paid["reward"],
            serde_json::to_value(&want).unwrap(),
            "the next run pays tier 2"
        );
        assert_eq!(completions(&mut conn, &p).await, 2);
    }

    #[tokio::test]
    async fn boot_never_names_a_missing_or_completed_quest() {
        let mut conn = db!();
        let p = seed(&mut conn).await;
        mark_current_dungeon(&mut conn, p.character, Uuid::new_v4())
            .await
            .unwrap();
        assert_eq!(
            boot(&mut conn, &p, NOW).await,
            Value::Null,
            "a quest it does not hold"
        );

        mark_current_dungeon(&mut conn, p.character, p.instance)
            .await
            .unwrap();
        diesel::sql_query(
            "UPDATE quests SET info = jsonb_set(info, '{completed}', 'true') WHERE id = $1 AND character_id = $2",
        )
        .bind::<diesel::sql_types::Uuid, _>(p.instance)
        .bind::<diesel::sql_types::Uuid, _>(p.character)
        .execute(&mut conn)
        .await
        .unwrap();
        assert_eq!(
            boot(&mut conn, &p, NOW).await,
            Value::Null,
            "a completed quest"
        );
    }

    /// Jobs carry the pointer too (retail capture 8874); they need only the row.
    #[tokio::test]
    async fn boot_names_an_open_job_run() {
        let mut conn = db!();
        let p = seed(&mut conn).await;
        let job = Uuid::new_v4();
        diesel::sql_query(
            "INSERT INTO quests (id, character_id, info, generated_data) \
             SELECT $1, character_id, jsonb_set(info, '{type}', '\"JOB\"'), generated_data \
             FROM quests WHERE id = $2 AND character_id = $3",
        )
        .bind::<diesel::sql_types::Uuid, _>(job)
        .bind::<diesel::sql_types::Uuid, _>(p.instance)
        .bind::<diesel::sql_types::Uuid, _>(p.character)
        .execute(&mut conn)
        .await
        .unwrap();
        mark_current_dungeon(&mut conn, p.character, job)
            .await
            .unwrap();
        assert_eq!(
            boot(&mut conn, &p, NOW).await,
            Value::String(job.to_string())
        );
    }

    /// `GET /dungeons` must list an event attempt under the instance id the pointer
    /// names (retail captures 49695, 11964), not the `event_dungeons` row's own id.
    #[tokio::test]
    async fn dungeons_lists_an_event_attempt_under_its_instance() {
        let mut conn = db!();
        let p = seed(&mut conn).await;
        enter(&mut conn, &p, Some("INSTANCE"))
            .await
            .expect("fresh enter");
        let stored_under = json_of(
            &mut conn,
            "SELECT to_jsonb(dungeon_id::text) AS v FROM event_dungeons WHERE character_id = $1 AND $2 = $2",
            p.character,
            p.character,
        )
        .await
        .unwrap();
        let tpl: Uuid = stored_under.as_str().unwrap().parse().unwrap();
        let map = event_instances_by_template(&mut conn, p.character)
            .await
            .unwrap();
        assert_eq!(map.get(&tpl), Some(&p.instance));
    }

    /// A FIRST entry into a story quest or job sets the pointer too: the emulator run
    /// of #658 showed a job not resuming because only the re-entry branch did. Drives
    /// the real ordinary path ([`enter_ordinary_dungeon`]).
    #[tokio::test]
    async fn a_first_ordinary_entry_sets_the_pointer() {
        let mut conn = db!();
        let p = seed(&mut conn).await;
        let quest_id = Uuid::new_v4();
        let mut info = quest_info(&mut conn, &p).await;
        info["type"] = json!("JOB");
        info["completed"] = json!(false);
        diesel::sql_query(
            "INSERT INTO quests (id, character_id, info, generated_data) VALUES ($1, $2, $3, 'null'::jsonb)",
        )
        .bind::<diesel::sql_types::Uuid, _>(quest_id)
        .bind::<diesel::sql_types::Uuid, _>(p.character)
        .bind::<diesel::sql_types::Jsonb, _>(info)
        .execute(&mut conn)
        .await
        .unwrap();
        assert_eq!(pointer(&mut conn, p.character).await, Value::Null);

        enter_ordinary_dungeon(
            &mut conn,
            &world().gd,
            p.character,
            quest_id,
            EnterDungeonRequest {
                dungeon_instance: Some(b64("INSTANCE")),
                current_state: b64("SAVE-AT-ENTRY"),
            },
        )
        .await
        .expect("first entry");
        let id = Value::String(quest_id.to_string());
        assert_eq!(
            pointer(&mut conn, p.character).await,
            id,
            "first entry stores the quest"
        );
        assert_eq!(boot(&mut conn, &p, NOW).await, id, "and a boot serves it");
    }

    /// An exit whose row is already pruned (404) still clears a pointer to it, and
    /// never one to another run.
    #[tokio::test]
    async fn a_pruned_exit_clears_only_its_own_pointer() {
        let mut conn = db!();
        let p = seed(&mut conn).await;
        let (gone, other) = (Uuid::new_v4(), Uuid::new_v4());
        mark_current_dungeon(&mut conn, p.character, other)
            .await
            .unwrap();
        clear_current_dungeon_if(&mut conn, p.character, gone).await;
        assert_eq!(
            pointer(&mut conn, p.character).await,
            Value::String(other.to_string())
        );
        mark_current_dungeon(&mut conn, p.character, gone)
            .await
            .unwrap();
        clear_current_dungeon_if(&mut conn, p.character, gone).await;
        assert_eq!(pointer(&mut conn, p.character).await, Value::Null);
    }
}
