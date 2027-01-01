//! Admin / management endpoints.
//!
//! Out-of-band operator endpoints that are **not** part of the Blades client
//! protocol. They're grouped in one module (rather than scattered among the
//! game services) so the management surface is easy to find and lock down:
//! every handler here is dev-token gated, never a game session.
//!
//! Auth: each endpoint requires an `Authorization: Bearer <token>` (or
//! `X-Import-Token: <token>`) header equal to the `ARENA_IMPORT_TOKEN` env var
//! captured at startup. If the env var is unset the admin surface is disabled
//! (503); a missing header is 401; a mismatched one is 403.
//!
//! Endpoints:
//!   * [`import_character`] — `POST /…/api/dev/v1/import-character` — seed a
//!     fully-formed, playable character straight into the `characters` table
//!     (and a backing `users` row if absent), bypassing the create-character
//!     flow. The capture -> server transform lives in the capture platform;
//!     this handler accepts the four `blades_lib` parts (`character`, `data`,
//!     `inventory`, `wallet`) directly.
//!   * [`set_ai_mimic`] — `POST /…/api/dev/v1/ai-mimic` — opt one isolated
//!     character copy into or out of the server-driven Arena opponent pool.
//!   * [`list_ai_mimics`] — `GET /…/api/dev/v1/ai-mimics` — report the
//!     effective roster so the capture platform can mark legacy selections.

use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
};

use actix_web::{
    HttpRequest, HttpResponse, get,
    http::StatusCode,
    post, put,
    web::{self, Json},
};
use blades_lib::{
    economy::{RewardGrant, apply_reward, grant_chest},
    server_state::{CharacterRenameAuditEntry, ServerState},
    user_data::{
        CompleteCharacter, CompleteCharacterData, CompleteInventory, CompleteWallet,
        DungeonGeneratedData, DungeonGeneratedDataWithId, InventoryChangeTracker, QuestWithId,
        UserAccount,
    },
};
use diesel::{ExpressionMethods, OptionalExtension, QueryDsl, SelectableHelper, insert_into};
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl, scoped_futures::ScopedFutureExt};
use log::warn;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

use crate::{
    BladeApiError, ServerGlobal,
    arena::arena_season::{self, SeasonConfig},
    arena::matchmaker::{RecentTicketView, query_recent_matches},
    arena::{ranking, season_rewards, season_store},
    credentials,
    json_db::JsonDbWrapper,
    models::{
        CharacterDbAlone, CharacterDbEntry, CharacterDbEntryCharacterAlone,
        CharacterDbEntryEconomy, QuestDbEntry, UserDBEntry,
    },
    schema::{
        arena_ai_mimic_control, arena_ai_mimics, arena_ranking_config, arena_seasons,
        character_versions, characters, quests, users,
    },
};

// service id used in the BladeApiError envelope for this dev endpoint. Not a
// real Blades service id (those are client-facing); picked to be obviously
// out-of-band so import failures are easy to spot in logs.
pub(crate) const IMPORT_SERVICE_ID: u64 = 9001;
/// An import whose character name contains "(" or ")": reserved for the system
/// labels (AI) and (TST) (`character_names::has_reserved_brackets`).
pub(crate) const IMPORT_NAME_RESERVED_BRACKETS: u64 = 146;

/// `bind-device` error codes inside `IMPORT_SERVICE_ID`. Named because the
/// endpoint now distinguishes four failures where it used to distinguish two,
/// and a bare integer at the call site says nothing about which.
///
/// `NO_CONNECTION` and `NO_SUCH_USER` are new; `DB_FAILED` (10) and `REFUSED`
/// (12) keep the numbers they already had on the wire, so nothing the capture
/// platform already handles changes meaning under it.
const BIND_DEVICE_DB_FAILED: u64 = 10;
const BIND_DEVICE_REFUSED: u64 = 12;
const BIND_DEVICE_NO_CONNECTION: u64 = 17;
const BIND_DEVICE_NO_SUCH_USER: u64 = 18;
/// `reassign-device` refused because the device id is not an IPv4 address. The
/// capture platform's authority here comes from having ALLOCATED the address,
/// so it extends to address-keyed rows and to nothing else.
const REASSIGN_NOT_AN_ADDRESS: u64 = 19;

/// Deserialize `quests[]` entry by entry, DROPPING any the schema cannot read
/// instead of failing the whole body.
///
/// WHY: report #59. One captured quest carried a negative `seed` where the
/// struct wanted `u64`, and serde rejected the entire `import-character`
/// request — so the player could not transfer his character at all, over one
/// field of one quest in a list that is a nicety. A quest we cannot parse
/// should cost that quest, never the character.
///
/// The strict behaviour is still right for the four `blades_lib` parts above:
/// a character whose gear or wallet will not deserialize is not importable in
/// any useful sense. It is wrong only for this list, which is additive.
///
/// Dropped entries are logged with the reason, so a schema drift shows up in
/// the log rather than silently shrinking people's quest logs.
fn quests_skipping_unparseable<'de, D>(de: D) -> Result<Vec<QuestWithId>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Vec::<Value>::deserialize(de)?;
    let total = raw.len();
    let mut out = Vec::with_capacity(total);
    for v in raw {
        match serde_json::from_value::<QuestWithId>(v) {
            Ok(q) => out.push(q),
            Err(e) => warn!("[import] skipping an unreadable quest: {e}"),
        }
    }
    if out.len() != total {
        warn!(
            "[import] kept {}/{} quests; the rest could not be read",
            out.len(),
            total
        );
    }
    Ok(out)
}

/// The four `blades_lib` parts of a character, as sent on the wire (camelCase).
/// These mirror the JSONB columns of the `characters` table 1:1.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportCharacterRequest {
    pub user_id: Uuid,
    pub character: CompleteCharacter,
    pub data: CompleteCharacterData,
    pub inventory: CompleteInventory,
    pub wallet: CompleteWallet,
    /// The character's own captured town (arbitrary JSON), served verbatim by
    /// `get_town`. Optional so older payloads / fresh imports still deserialize;
    /// when absent the existing stored town (if any) is left untouched.
    #[serde(default)]
    pub town: Option<Value>,
    /// The character's captured story quests — the `quests[]` array of a retail
    /// `/quests` response. Without these an imported character arrives with an
    /// empty quest table, so `get_quests` returns `quests: []` and the in-game
    /// quest map has nothing to draw (report #58). Job rows are not sent: those
    /// are rolled server-side per reset window.
    #[serde(default, deserialize_with = "quests_skipping_unparseable")]
    pub quests: Vec<QuestWithId>,
    /// Dungeon bodies for the quests above, matched by `questId`. A quest whose
    /// dungeon was never generated in the capture simply has no entry here.
    #[serde(default)]
    pub dungeon_generated_data_list: Vec<DungeonGeneratedDataWithId>,
    /// Which alt this payload is, so the snapshot taken before the overwrite can
    /// be grouped by alt rather than by the arena row id — that id is minted
    /// fresh on a first import and tells you nothing about which character a
    /// version belongs to. Optional: an older caller that omits it still gets
    /// its previous state snapshotted and restorable, just not grouped.
    #[serde(default)]
    pub source_alt_uuid: Option<Uuid>,
    /// This import STARTS a new alt (the website's "New level-48 character",
    /// #318), so it gets the same checks as `new-alt`: the alt must be new to
    /// this account, the account must have room for it (`MAX_ALTS_PER_USER`),
    /// and a live row with no alt of its own needs `outgoing_alt_uuid`. Absent
    /// for an ordinary transfer, which is unchanged.
    #[serde(default)]
    pub new_alt: bool,
    /// What to keep the OUTGOING character under when its row carries no alt of
    /// its own. Without it such a row is kept under `source_alt_uuid` — the alt
    /// ARRIVING — which files the old character under the new alt's id.
    #[serde(default)]
    pub outgoing_alt_uuid: Option<Uuid>,
    /// This import is an AI copy (the website's "AI mimic", under the isolated
    /// account it minted for it). The account is recorded as an AI copy BEFORE
    /// the name is settled, so the copy keeps the name it was copied with
    /// instead of being numbered against the player it copies.
    #[serde(default)]
    pub ai_copy: bool,
}

/// The alt a snapshot of an unstamped live row is filed under: the caller's
/// hint for the OUTGOING character when it gave one, else (as before the hint
/// existed) the incoming alt. A hint naming the incoming alt is ignored.
fn snapshot_fallback_alt(outgoing: Option<Uuid>, incoming: Option<Uuid>) -> Option<Uuid> {
    outgoing.filter(|o| Some(*o) != incoming).or(incoming)
}

/// Does this import stamp an unstamped live row with the SAME character's own
/// alt id?
///
/// The name registry keys a live row by `COALESCE(source_alt_uuid, id)`. A row
/// from before alt ids existed is therefore registered under its row id, and
/// the import that finally says which alt it is moves it to the alt id. Both
/// keys are one character — but only when the snapshot of the outgoing row is
/// filed under the incoming alt too. With an `outgoingAltUuid` hint naming
/// another alt, the outgoing character is kept as that alt and keeps its name.
fn import_rekeys_unstamped_row(
    created: bool,
    live_alt: Option<Uuid>,
    outgoing_hint: Option<Uuid>,
    incoming_alt: Option<Uuid>,
) -> bool {
    !created
        && live_alt.is_none()
        && incoming_alt.is_some()
        && snapshot_fallback_alt(outgoing_hint, incoming_alt) == incoming_alt
}

/// The name an imported character lands under, keyed by the alt the row will
/// hold after this write — the incoming one, else whatever the row already
/// knew, else its row id.
///
/// Tracker #607: a player re-imported "Legoless" over his own live "Legoless"
/// and got "Legoless 2". The live row predated alt ids, so its name was
/// registered under the row id; the import arrived with the alt id, looked the
/// name up under that new key, and found it held by "another" character — the
/// very row it was about to overwrite. The old key is released first when it is
/// the same character ([`import_rekeys_unstamped_row`]); the commit-time sync
/// would drop it anyway, since no alt is keyed by the row id after the write.
async fn settle_import_name(
    conn: &mut diesel_async::AsyncPgConnection,
    user_id: Uuid,
    character_id: Uuid,
    created: bool,
    outgoing_hint: Option<Uuid>,
    incoming_alt: Option<Uuid>,
    desired: &str,
) -> Result<String, diesel::result::Error> {
    use crate::schema::characters;
    let live_alt: Option<Uuid> = if created {
        None
    } else {
        characters::table
            .filter(characters::id.eq(character_id))
            .select(characters::source_alt_uuid)
            .first::<Option<Uuid>>(conn)
            .await
            .optional()?
            .flatten()
    };
    let name_alt = incoming_alt.or(live_alt).unwrap_or(character_id);
    if import_rekeys_unstamped_row(created, live_alt, outgoing_hint, incoming_alt) {
        crate::character_names::release_key(conn, user_id, character_id).await?;
    }
    crate::character_names::settle_name(conn, user_id, name_alt, desired).await
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportCharacterResponse {
    pub character_id: Uuid,
    pub user_id: Uuid,
    /// true if a brand-new character row was inserted; false if an existing
    /// row for this `userId` was overwritten.
    pub created: bool,
    /// The name the character was given — the imported one, numbered when
    /// another character holds it, or a generated one for the "Adventurer"
    /// placeholder (see `character_names`).
    pub name: String,
}

/// Put an imported/restored character on the season that is live in this database.
///
/// Season start resets every character that exists at that moment, but restores can
/// arrive later carrying retail (or an older local season's) cups. If that inherited
/// balance is allowed through, the first local result records it in
/// `arena_match_results` while the leaderboard counts only local-season wins. That is
/// how a character can appear with hundreds of cups and zero wins. Reuse the normal
/// rollover path here so late arrivals enter at zero and, when the source season id is
/// known, their old PvP block is archived rather than discarded.
fn align_import_with_active_season(
    character: &mut CompleteCharacter,
    active_season: Option<&season_store::SeasonRow>,
) -> bool {
    // An import is not a season start: the player's chosen avatar (retail's
    // one-time pick, or a saved alt's) comes in with the character. Only the
    // season lifecycle and the matchmaker's late alignment reopen the picker
    // (owner decision d222, see `roll_character_into`).
    let avatar = character.avatar_icon_id;
    let reset = active_season
        .map(|season| arena_season::roll_character_into(character, &season.config()).reset)
        .unwrap_or(false);
    character.avatar_icon_id = avatar;
    reset
}

fn copy_current_season_progress(
    character: &mut CompleteCharacter,
    saved: &CompleteCharacter,
    season: &SeasonConfig,
) -> bool {
    if saved.pvp_season_id != season.id {
        return false;
    }

    character.pvp_season_id = season.id;
    character.pvp_trophies = saved.pvp_trophies;
    character.matchmaking_pvp_trophies = saved.matchmaking_pvp_trophies;
    character.number_pvp_match_played = saved.number_pvp_match_played;
    character.pvp_winning_streak = saved.pvp_winning_streak;
    character.pvp_chest_meter = saved.pvp_chest_meter;
    character.trophy_count_modifier = saved.trophy_count_modifier;
    character.pvp_exception_easier_match_remaining = saved.pvp_exception_easier_match_remaining;
    character.pvp_exception_harder_match_remaining = saved.pvp_exception_harder_match_remaining;
    character.highest_arena_reached = saved.highest_arena_reached;
    character.highest_level_arena_reached = saved.highest_level_arena_reached;
    character.highest_level_arena_reached_time_secs = saved.highest_level_arena_reached_time_secs;
    true
}

async fn latest_saved_current_season_character(
    conn: &mut diesel_async::AsyncPgConnection,
    user_id: Uuid,
    alt_uuid: Uuid,
    season: &SeasonConfig,
) -> Result<Option<CompleteCharacter>, diesel::result::Error> {
    let rows: Vec<Value> = character_versions::table
        .filter(character_versions::user_id.eq(user_id))
        .filter(character_versions::source_alt_uuid.eq(alt_uuid))
        .select(character_versions::character)
        .order(character_versions::saved_at.desc())
        .limit(25)
        .load(conn)
        .await?;

    for row in rows {
        match serde_json::from_value::<CompleteCharacter>(row) {
            Ok(saved) if saved.pvp_season_id == season.id => return Ok(Some(saved)),
            Ok(_) => {}
            Err(e) => {
                warn!("[import] skipped unreadable saved alt while restoring season progress: {e}")
            }
        }
    }
    Ok(None)
}

/// Change one arena user's sole character's AI-mimic status.
///
/// The capture platform gives every selected archived alt its own deterministic
/// arena user, so `userId` identifies one character without exposing the arena
/// server's generated character id to the browser.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetAiMimicRequest {
    pub user_id: Uuid,
    pub enabled: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetAiMimicResponse {
    pub user_id: Uuid,
    pub character_id: Option<Uuid>,
    pub enabled: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AiMimicEntry {
    pub user_id: Uuid,
    pub character_id: Uuid,
    pub name: String,
    pub level: u16,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListAiMimicsResponse {
    pub managed: bool,
    pub mimics: Vec<AiMimicEntry>,
}

/// Pull the dev token out of the request, checking `Authorization: Bearer ...`
/// first and falling back to `X-Import-Token`.
fn extract_import_token(req: &HttpRequest) -> Option<String> {
    if let Some(value) = req.headers().get("Authorization") {
        if let Ok(value) = value.to_str() {
            if let Some(token) = value.strip_prefix("Bearer ") {
                return Some(token.trim().to_string());
            }
        }
    }
    if let Some(value) = req.headers().get("X-Import-Token") {
        if let Ok(value) = value.to_str() {
            return Some(value.trim().to_string());
        }
    }
    None
}

/// Validate the dev token against the one captured at startup. Returns the
/// appropriate `BladeApiError` on failure so the caller can `?` it.
/// Body limit for a character transfer, the one route that needs more than the
/// app-wide [`crate::DEFAULT_JSON_LIMIT`]. A transfer POSTs the whole
/// CompleteCharacter: a level-28 import measured 3,094,666 bytes (2026-08-21),
/// so 16 MiB is ~5x the largest payload seen.
pub(crate) const IMPORT_JSON_LIMIT: usize = 16 * 1024 * 1024;

/// `web::Json` with [`IMPORT_JSON_LIMIT`] instead of the app-wide limit.
///
/// The limit used to be 16 MiB for EVERY route, including the unauthenticated
/// sign-in routes (M5, security review 2026-11-24): any client could make the
/// server buffer 16 MiB per request. Only this route is allowed that much now.
pub struct ImportJson<T>(pub T);

impl<T> ImportJson<T> {
    pub fn into_inner(self) -> T {
        self.0
    }
}

impl<T: serde::de::DeserializeOwned + 'static> actix_web::FromRequest for ImportJson<T> {
    type Error = actix_web::Error;
    type Future = futures_util::future::LocalBoxFuture<'static, Result<Self, Self::Error>>;

    fn from_request(req: &HttpRequest, payload: &mut actix_web::dev::Payload) -> Self::Future {
        let req = req.clone();
        let body = web::JsonBody::<T>::new(&req, payload, None, true).limit(IMPORT_JSON_LIMIT);
        Box::pin(async move {
            match body.await {
                Ok(value) => Ok(ImportJson(value)),
                Err(err) => Err(crate::log_rejected_json_body(err, &req)),
            }
        })
    }
}

/// Constant-time token comparison for the dev/import/debug bearer tokens.
pub(crate) fn dev_token_eq(provided: &str, expected: &str) -> bool {
    use subtle::ConstantTimeEq;
    provided.as_bytes().ct_eq(expected.as_bytes()).into()
}

pub(crate) fn check_import_token(
    app_state: &ServerGlobal,
    req: &HttpRequest,
) -> Result<(), BladeApiError> {
    check_dev_token(app_state.arena_import_token.as_deref(), req)
}

/// [`check_import_token`] against an explicit expected token, for a handler that
/// needs nothing else from [`ServerGlobal`] (and can therefore be tested over
/// HTTP without a database).
pub(crate) fn check_dev_token(
    expected: Option<&str>,
    req: &HttpRequest,
) -> Result<(), BladeApiError> {
    // No token configured -> endpoint disabled.
    let expected = match expected {
        Some(token) if !token.is_empty() => token,
        _ => {
            return Err(BladeApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                IMPORT_SERVICE_ID,
                1,
            ));
        }
    };

    match extract_import_token(req) {
        // Constant time over the bytes (M4, security review 2026-11-24): `==` on
        // str returns at the first differing byte, which leaks how much of a
        // guess was right to anyone who can time the response. Only the length
        // is still observable.
        Some(provided) if dev_token_eq(&provided, expected) => Ok(()),
        Some(_) => Err(BladeApiError::new(
            StatusCode::FORBIDDEN,
            IMPORT_SERVICE_ID,
            2,
        )),
        None => Err(BladeApiError::new(
            StatusCode::UNAUTHORIZED,
            IMPORT_SERVICE_ID,
            3,
        )),
    }
}

/// Copy the live character row into `character_versions` before something
/// replaces it.
///
/// Returns the new version id. Errors are the caller's to swallow: this is an
/// archive, and failing a player's transfer because the archive is unavailable
/// would be the worse outcome.
/// Keep the character row exactly as it stands, so whatever is about to
/// overwrite it can be undone.
///
/// The copy is done in SQL, column to column, and NEVER through
/// `CompleteCharacter`. That is deliberate: this is an archive, and an archive
/// that parses what it stores can only store what today's model understands. A
/// field added to the game, a row written by an older build, a shape the
/// deserializer has since tightened — any of those would turn "keep this
/// character" into an error, at the exact moment the character is about to be
/// destroyed. The first version of this function did parse, and the tests below
/// failed on a missing `tagId`, which is that failure in miniature.
///
/// `name` and `level` are pulled out of the JSON for the picker, with defaults,
/// because a snapshot that cannot be labelled is still worth keeping.
///
/// THE ALT RECORDED IS THE LIVE ROW'S OWN — `COALESCE(c.source_alt_uuid, $4)`,
/// not the caller's argument. The version being kept is of the character being
/// REPLACED, so it belongs to the alt that was live, while the caller knows the
/// alt arriving. With one alt per user those coincide and the difference is
/// invisible; with two, taking the caller's value files every version under the
/// wrong alt — which breaks exactly the case versions exist for. The argument
/// survives as the fallback for rows imported before the column existed.
///
/// Runs inside the caller's transaction. A failure here must abort whatever
/// write it was protecting rather than let it proceed unrecorded.
const SNAPSHOT_CHARACTER_SQL: &str = r#"
INSERT INTO character_versions
    (id, character_id, user_id, source_alt_uuid, name, level,
     "character", data, inventory, wallet, town, server_state, reason)
SELECT $1, c.id, $3, COALESCE(c.source_alt_uuid, $4),
       COALESCE(c."character"->>'name', ''),
       COALESCE((c."character"->>'level')::int, 0),
       c."character", c.data, c.inventory, c.wallet, c.town, c.server_state, $5
  FROM characters c
 WHERE c.id = $2
"#;

/// Hand the outgoing occupant its own unlabelled arena history.
///
/// A match result is stamped with the live row's alt when it is recorded, so a
/// character that has never had an alt id records `NULL` — read as "the alt live
/// now" by every season reader (`leaderboards::RANKED_CTE`). That reading is only
/// true while the same occupant stays live. The moment it is kept as a version
/// and something else takes the row (a first new alt, an import of another alt),
/// "the alt live now" is somebody else, and every season win the original earned
/// silently moved to the newcomer: the parked character dropped to 0 wins on the
/// Top 100 while a fresh level-1 alt showed its hundreds.
///
/// So the label this snapshot was just filed under — the alt that played those
/// matches — is written onto them now, while it is still the right answer. This
/// is the rule the 2026-10-10 backfill already applied ("the alt that played a
/// match is the label on the first snapshot taken after it"), applied at the
/// moment it becomes true instead of once. A `NULL` label stamps nothing.
const STAMP_UNLABELLED_MATCHES_SQL: &str = r#"
UPDATE arena_match_results r
   SET source_alt_uuid = v.source_alt_uuid
  FROM character_versions v
 WHERE v.id = $1
   AND v.source_alt_uuid IS NOT NULL
   AND r.character_id = v.character_id
   AND r.source_alt_uuid IS NULL
"#;

pub(crate) async fn snapshot_character(
    conn: &mut diesel_async::AsyncPgConnection,
    character_id: Uuid,
    user_id: Uuid,
    source_alt_uuid: Option<Uuid>,
    reason: &str,
    park_quests: bool,
) -> Result<Uuid, diesel::result::Error> {
    snapshot_character_parking(
        conn,
        character_id,
        user_id,
        source_alt_uuid,
        reason,
        park_quests,
        park_quests,
    )
    .await
}

/// [`snapshot_character`], with the alt-owned rows ([`ALT_ROW_TABLES`]) parked
/// on their own condition. Only an import needs the two apart: see
/// [`import_is_another_alt`].
async fn snapshot_character_parking(
    conn: &mut diesel_async::AsyncPgConnection,
    character_id: Uuid,
    user_id: Uuid,
    source_alt_uuid: Option<Uuid>,
    reason: &str,
    park_quests: bool,
    park_alt_rows: bool,
) -> Result<Uuid, diesel::result::Error> {
    use diesel_async::RunQueryDsl as _;

    let version_id = Uuid::new_v4();
    let rows = diesel::sql_query(SNAPSHOT_CHARACTER_SQL)
        .bind::<diesel::sql_types::Uuid, _>(version_id)
        .bind::<diesel::sql_types::Uuid, _>(character_id)
        .bind::<diesel::sql_types::Uuid, _>(user_id)
        .bind::<diesel::sql_types::Nullable<diesel::sql_types::Uuid>, _>(source_alt_uuid)
        .bind::<diesel::sql_types::Text, _>(reason.to_string())
        .execute(conn)
        .await?;

    if rows == 0 {
        // No such character. Reported rather than shrugged off: the caller is
        // about to write over a row it believes exists.
        return Err(diesel::result::Error::NotFound);
    }
    diesel::sql_query(STAMP_UNLABELLED_MATCHES_SQL)
        .bind::<diesel::sql_types::Uuid, _>(version_id)
        .execute(conn)
        .await?;
    if park_quests {
        park_quests_in_version(conn, character_id, version_id).await?;
        park_events_in_version(conn, character_id, version_id).await?;
    }
    if park_alt_rows {
        park_alt_rows_in_version(conn, character_id, user_id, version_id).await?;
    }
    log::info!(
        "[versions] kept a snapshot of character {character_id} (user {user_id}, reason {reason}) as {version_id}"
    );
    Ok(version_id)
}

/// Where a version keeps the quest rows of the character it was taken of.
///
/// Inside the version's `server_state` rather than a column of its own so the
/// change needs no migration: production pulls the binary on merge, while the
/// box's `migrations/` only moves on a manual `arena.sh sync`, and a binary that
/// names a missing column fails every import. `server_state` is copied verbatim
/// into versions and is never read by a live code path from there, and the key
/// is stripped before a version is written back onto the live row.
const PARKED_QUESTS_KEY: &str = "parkedQuests";

/// Copy the character's quest rows into the version just taken of it, then
/// remove them from the live table.
///
/// WHY. `quests` is keyed by `characters.id`, and a user has ONE live row that
/// every alt takes turns occupying — so before this, the quest rows did not
/// travel with the alt. Whatever the outgoing alt had accepted stayed on the
/// board of whatever came in next. A level-48 starter clone carries a dozen
/// mid-game story quests seeded from the template's capture (prod, 26 clones,
/// 328 rows); a fresh level-1 character arriving on that row would have found
/// all of them on its quest map, with dungeons generated at the old level. Jobs
/// and event instances have deterministic ids per character id, so the insert-
/// or-keep upsert in `get_quests` would have kept the OLD level's rows too.
///
/// Every column is kept (`to_jsonb` of the whole row, minus the character id it
/// will be re-keyed to), so a dungeon in progress survives the round trip.
const PARK_QUESTS_SQL: &str = r#"
UPDATE character_versions
   SET server_state = server_state || jsonb_build_object(
         'parkedQuests',
         COALESCE((SELECT jsonb_agg(to_jsonb(q) - 'character_id')
                     FROM quests q
                    WHERE q.character_id = $2), '[]'::jsonb))
 WHERE id = $1
"#;

/// Put a version's parked quest rows back under the live character id.
/// `ON CONFLICT DO NOTHING`: a row minted on the live character since (a job or
/// event with a deterministic id) is newer than the parked copy and wins.
///
/// Columns are named and the NOT NULL ones coalesced back to JSON `null`.
/// Dialogue quests (MQ04 "Rebuild Town Hall") and older job rows store JSON
/// `null` in `generated_data` — 113 rows on 54 characters in production — and
/// `jsonb_populate_record` reads a JSON null as SQL NULL. Inserting that breaks
/// the NOT NULL constraint and fails the whole switch with a 500, stranding the
/// player on the alt they switched away to. `info` gets the same guard for the
/// same reason, though no row holds a JSON-null `info` today. The nullable
/// columns stay as read: no production row stores JSON `null` in them (counted).
const UNPARK_QUESTS_SQL: &str = r#"
INSERT INTO quests (id, character_id, info, generated_data, dungeon_state, initial_state)
SELECT r.id, $1, COALESCE(r.info, 'null'::jsonb), COALESCE(r.generated_data, 'null'::jsonb),
       r.dungeon_state, r.initial_state
  FROM jsonb_array_elements($2) e,
       LATERAL jsonb_populate_record(NULL::quests, e) r
ON CONFLICT DO NOTHING
"#;

async fn park_quests_in_version(
    conn: &mut diesel_async::AsyncPgConnection,
    character_id: Uuid,
    version_id: Uuid,
) -> Result<(), diesel::result::Error> {
    use diesel_async::RunQueryDsl as _;
    diesel::sql_query(PARK_QUESTS_SQL)
        .bind::<diesel::sql_types::Uuid, _>(version_id)
        .bind::<diesel::sql_types::Uuid, _>(character_id)
        .execute(conn)
        .await?;
    diesel::delete(quests::table.filter(quests::character_id.eq(character_id)))
        .execute(conn)
        .await?;
    Ok(())
}

/// Take the parked quest rows out of a version's `server_state`, leaving the
/// state that belongs on the live row. `None` for a version taken before quests
/// were parked: it never knew its quests, so the caller must not pretend it did.
pub(crate) fn take_parked_quests(server_state: &mut Value) -> Option<Value> {
    server_state
        .as_object_mut()?
        .remove(PARKED_QUESTS_KEY)
        .filter(Value::is_array)
}

pub(crate) async fn unpark_quests(
    conn: &mut diesel_async::AsyncPgConnection,
    character_id: Uuid,
    parked: Value,
) -> Result<(), diesel::result::Error> {
    use diesel_async::RunQueryDsl as _;
    diesel::sql_query(UNPARK_QUESTS_SQL)
        .bind::<diesel::sql_types::Uuid, _>(character_id)
        .bind::<diesel::sql_types::Jsonb, _>(parked)
        .execute(conn)
        .await?;
    Ok(())
}

/// Where a version keeps the event state of the character it was taken of:
/// the `event_completions` rows (the per-event tier counter) and the
/// `event_dungeons` rows (the attempt in progress). Same place and same reason
/// as [`PARKED_QUESTS_KEY`].
const PARKED_EVENT_COMPLETIONS_KEY: &str = "parkedEventCompletions";
const PARKED_EVENT_DUNGEONS_KEY: &str = "parkedEventDungeons";

/// Copy the character's event rows into the version just taken of it.
///
/// WHY. Both tables are keyed by `characters.id`, which every alt of a user
/// shares, so before this an event finished on one alt was finished on all of
/// them: SpaceMunk completed "Servants of the Blue God" on `spacemunk`, switched
/// to the level-5 `newmunk`, and every attempt to enter the event answered
/// 403 20001-1 "already completed all tiers" — the counter was spacemunk's
/// 5/5 (report #334). The tier checkmarks the client draws come from
/// `character.completedQuests`, which already travels with the alt, so the two
/// disagreed: the game showed newmunk a fresh event the server refused.
const PARK_EVENTS_SQL: &str = r#"
UPDATE character_versions
   SET server_state = server_state || jsonb_build_object(
         'parkedEventCompletions',
         COALESCE((SELECT jsonb_agg(to_jsonb(e) - 'character_id')
                     FROM event_completions e
                    WHERE e.character_id = $2), '[]'::jsonb),
         'parkedEventDungeons',
         COALESCE((SELECT jsonb_agg(to_jsonb(d) - 'character_id')
                     FROM event_dungeons d
                    WHERE d.character_id = $2), '[]'::jsonb))
 WHERE id = $1
"#;

/// Put a version's parked event counters back under the live character id.
///
/// Columns named and every NOT NULL one coalesced, for the reason
/// [`UNPARK_QUESTS_SQL`] gives: `jsonb_populate_record` reads a missing or JSON
/// `null` field as SQL NULL, and one bad row would fail the whole switch.
/// `ON CONFLICT DO NOTHING`: a counter started on the live character since is
/// newer than the parked copy (the unique key is `(character_id, event_id)`).
const UNPARK_EVENT_COMPLETIONS_SQL: &str = r#"
INSERT INTO event_completions
       (id, character_id, event_id, completion_count, last_completed_at, created_at)
SELECT COALESCE(r.id, gen_random_uuid()), $1, r.event_id,
       COALESCE(r.completion_count, 0),
       COALESCE(r.last_completed_at, now()),
       COALESCE(r.created_at, now())
  FROM jsonb_array_elements($2) e,
       LATERAL jsonb_populate_record(NULL::event_completions, e) r
 WHERE r.event_id IS NOT NULL
ON CONFLICT DO NOTHING
"#;

/// The same for the attempt rows. `generated_data` is NOT NULL and may hold a
/// JSON `null`; it is kept as JSON `null`, as the quest rows are.
const UNPARK_EVENT_DUNGEONS_SQL: &str = r#"
INSERT INTO event_dungeons
       (id, character_id, event_id, dungeon_id, dungeon_state, initial_state,
        generated_data, entered_at, expires_at, entry_count, max_entries)
SELECT COALESCE(r.id, gen_random_uuid()), $1, r.event_id, r.dungeon_id,
       r.dungeon_state, r.initial_state,
       COALESCE(r.generated_data, 'null'::jsonb),
       COALESCE(r.entered_at, now()), r.expires_at,
       COALESCE(r.entry_count, 0), COALESCE(r.max_entries, 0)
  FROM jsonb_array_elements($2) e,
       LATERAL jsonb_populate_record(NULL::event_dungeons, e) r
 WHERE r.event_id IS NOT NULL AND r.dungeon_id IS NOT NULL
ON CONFLICT DO NOTHING
"#;

async fn park_events_in_version(
    conn: &mut diesel_async::AsyncPgConnection,
    character_id: Uuid,
    version_id: Uuid,
) -> Result<(), diesel::result::Error> {
    use crate::schema::{event_completions, event_dungeons};
    use diesel_async::RunQueryDsl as _;
    diesel::sql_query(PARK_EVENTS_SQL)
        .bind::<diesel::sql_types::Uuid, _>(version_id)
        .bind::<diesel::sql_types::Uuid, _>(character_id)
        .execute(conn)
        .await?;
    diesel::delete(
        event_completions::table.filter(event_completions::character_id.eq(character_id)),
    )
    .execute(conn)
    .await?;
    diesel::delete(event_dungeons::table.filter(event_dungeons::character_id.eq(character_id)))
        .execute(conn)
        .await?;
    Ok(())
}

/// A version's parked event rows, taken out of its `server_state`.
///
/// Each half is `None` for a version taken before events were parked. Unlike
/// the quest rows that is not a reason to keep the live table's rows: the live
/// rows are the OUTGOING alt's and were parked with it, so the alt arrives with
/// no event state at all — a fresh event, which is what it has actually played
/// here as far as anyone can tell.
#[derive(Default)]
pub(crate) struct ParkedEvents {
    completions: Option<Value>,
    dungeons: Option<Value>,
}

pub(crate) fn take_parked_events(server_state: &mut Value) -> ParkedEvents {
    let Some(obj) = server_state.as_object_mut() else {
        return ParkedEvents::default();
    };
    ParkedEvents {
        completions: obj
            .remove(PARKED_EVENT_COMPLETIONS_KEY)
            .filter(Value::is_array),
        dungeons: obj
            .remove(PARKED_EVENT_DUNGEONS_KEY)
            .filter(Value::is_array),
    }
}

pub(crate) async fn unpark_events(
    conn: &mut diesel_async::AsyncPgConnection,
    character_id: Uuid,
    parked: ParkedEvents,
) -> Result<(), diesel::result::Error> {
    use diesel_async::RunQueryDsl as _;
    for (sql, rows) in [
        (UNPARK_EVENT_COMPLETIONS_SQL, parked.completions),
        (UNPARK_EVENT_DUNGEONS_SQL, parked.dungeons),
    ] {
        if let Some(rows) = rows {
            diesel::sql_query(sql)
                .bind::<diesel::sql_types::Uuid, _>(character_id)
                .bind::<diesel::sql_types::Jsonb, _>(rows)
                .execute(&mut *conn)
                .await?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Everything else an alt owns (owner decision 2026-10-10).
//
// "Alts are different characters entirely. They are in different guilds, have
// different gear, level etc., so nothing shared between, only the discord users
// can switch between playing them by using our web-interface."
//
// Quests (#451) and event counters (#477) already travel with the alt. These
// tables were still keyed only by the user or by the one shared `characters.id`,
// so every alt of a user was in the same guild, carried the same ban list and
// pending application, shared the same open donation requests, and could earn a
// Free for All window or a creation allowance only once between them. They are
// parked the same way: copied into the outgoing version's `server_state` under
// their own key, removed from the live table, and written back when that alt
// returns. A version without a key (every version taken before this) arrives
// with none of that state — a fresh character, exactly as #477 treats events.
//
// What is NOT here, and why, is in the PR (b3rntsen/blades-server-rewritten):
// match history, standings and season awards are stamped with their alt rather
// than parked, because other players read them; the head-to-head rating is
// rebuilt from match history by the reconcile task every few minutes, so a
// parked copy would be overwritten.
// ---------------------------------------------------------------------------

/// Which ids a table's rows are found by.
#[derive(Clone, Copy)]
enum AltRowKey {
    /// `$1` = character id (park: `$2`).
    Character,
    /// `$1` = character id, `$2` = user id (park: `$2`, `$3`). Guild rows are
    /// keyed by user, and a membership row may still carry a user id from
    /// before a re-link — `find_membership` matches either, so parking does too.
    CharacterOrUser,
    /// `$1` = user id (park: `$2`). For tables with no character column.
    User,
}

/// One table whose rows belong to the alt that made them.
struct AltRowTable {
    /// Key in the version's `server_state`.
    key: &'static str,
    by: AltRowKey,
    /// Copies the live rows into version `$1`, and removes them from the live
    /// table. `None`: the rows no longer travel (they stay live, keyed by alt),
    /// and only versions that parked them before are restored.
    park: Option<(&'static str, &'static str)>,
    /// Writes a parked array (the last parameter, after the ids `by` names)
    /// back under the live ids. Every NOT NULL column is named and coalesced, for
    /// the reason [`UNPARK_QUESTS_SQL`] gives. `ON CONFLICT DO NOTHING`: a row
    /// the live alt made since is newer than the parked copy.
    restore: &'static str,
}

/// Where versions taken before 2026-11-23 parked the alt's guild seat. Read by
/// nothing now: a seat whose alt is not played lives in `guild_alt_seats`
/// (guild.rs `park_alt_seat`; the migration moved the parked ones there). The
/// key is still stripped so it never lands on the live row.
const LEGACY_PARKED_GUILD_MEMBERS_KEY: &str = "parkedGuildMembers";

/// The guild seat itself is not here: it never leaves its guild (owner decision
/// 2026-11-23) and moves to and from `guild_alt_seats` instead — see
/// [`park_alt_rows_in_version`] and [`unpark_alt_rows`].
const ALT_ROW_TABLES: &[AltRowTable] = &[
    AltRowTable {
        key: "parkedGuildApplications",
        by: AltRowKey::CharacterOrUser,
        // Report #832: a join request stays in its guild's queue, keyed by
        // (account, alt), while the alt that sent it is not played — the
        // leaders can decide it at any time. Parking it here made it visible
        // only while that alt was played. Versions that parked one still bring
        // it back, filed under the alt being restored (already on the row).
        park: None,
        restore: r#"
INSERT INTO guild_applications (guild_id, user_id, character_id, state, creation_time, alt_key)
SELECT r.guild_id, $2, $1, COALESCE(r.state, 'APPLIED'), COALESCE(r.creation_time, 0),
       (SELECT COALESCE(c.source_alt_uuid, c.id) FROM characters c WHERE c.id = $1)
  FROM jsonb_array_elements($3) e,
       LATERAL jsonb_populate_record(NULL::guild_applications, e) r
 WHERE r.guild_id IS NOT NULL
   AND EXISTS (SELECT 1 FROM guilds g WHERE g.id = r.guild_id)
   AND NOT EXISTS (SELECT 1 FROM guild_applications o
                    WHERE o.user_id = $2 AND o.guild_id = r.guild_id
                      AND o.alt_key IS NOT DISTINCT FROM
                          (SELECT COALESCE(c.source_alt_uuid, c.id) FROM characters c WHERE c.id = $1))
ON CONFLICT DO NOTHING"#,
    },
    AltRowTable {
        // The re-join cooldown and ban list: a guild's decision about THIS alt.
        key: "parkedGuildRemovals",
        by: AltRowKey::User,
        park: Some((
            r#"
UPDATE character_versions
   SET server_state = server_state || jsonb_build_object('parkedGuildRemovals',
         COALESCE((SELECT jsonb_agg(to_jsonb(x) - 'user_id')
                     FROM guild_removals x
                    WHERE x.user_id = $2), '[]'::jsonb))
 WHERE id = $1"#,
            "DELETE FROM guild_removals WHERE user_id = $1",
        )),
        restore: r#"
INSERT INTO guild_removals (guild_id, user_id, removed_at, banned)
SELECT r.guild_id, $1, COALESCE(r.removed_at, 0), COALESCE(r.banned, false)
  FROM jsonb_array_elements($2) e,
       LATERAL jsonb_populate_record(NULL::guild_removals, e) r
 WHERE r.guild_id IS NOT NULL
ON CONFLICT DO NOTHING"#,
    },
    AltRowTable {
        // Donation requests. Until tracker #667 they travelled with the alt
        // (parked here on a switch, restored on the way back), because a
        // request was keyed only by the character row every alt shares. They
        // now stay on the guild board, keyed by alt (`requester_alt_key`):
        // guildmates can still give to a parked alt's request, and only that
        // alt collects (owner decision d125: an alt not played keeps its guild
        // life). Versions that parked requests before still bring them back;
        // they land without an alt key, which means the played alt — the one
        // being restored — and are filed under it when it is next left
        // (`guild::park_alt_seat`).
        key: "parkedGuildExchanges",
        by: AltRowKey::CharacterOrUser,
        park: None,
        restore: r#"
INSERT INTO guild_exchanges
       (id, guild_id, requester_user_id, requester_character_id, item_template_id,
        requested_amount, max_donation_amount, donations, donation_sum, creation_time, redeemed,
        redeemed_amount)
SELECT r.id, r.guild_id, $2, $1, r.item_template_id,
       COALESCE(r.requested_amount, 10), COALESCE(r.max_donation_amount, 5),
       COALESCE(r.donations, '[]'::jsonb), COALESCE(r.donation_sum, 0),
       COALESCE(r.creation_time, 0), COALESCE(r.redeemed, false),
       COALESCE(r.redeemed_amount, 0)
  FROM jsonb_array_elements($3) e,
       LATERAL jsonb_populate_record(NULL::guild_exchanges, e) r
 WHERE r.id IS NOT NULL AND r.guild_id IS NOT NULL AND r.item_template_id IS NOT NULL
   AND EXISTS (SELECT 1 FROM guilds g WHERE g.id = r.guild_id)
ON CONFLICT DO NOTHING"#,
    },
    AltRowTable {
        // A Free for All window pays once per CHARACTER; each alt is one.
        key: "parkedFreeForAllGrants",
        by: AltRowKey::Character,
        park: Some((
            r#"
UPDATE character_versions
   SET server_state = server_state || jsonb_build_object('parkedFreeForAllGrants',
         COALESCE((SELECT jsonb_agg(to_jsonb(g) - 'character_id')
                     FROM free_for_all_grants g
                    WHERE g.character_id = $2), '[]'::jsonb))
 WHERE id = $1"#,
            "DELETE FROM free_for_all_grants WHERE character_id = $1",
        )),
        // Only for a window that still exists (the grant cascades with its run).
        restore: r#"
INSERT INTO free_for_all_grants (run_id, character_id, gems, granted_at)
SELECT r.run_id, $1, COALESCE(r.gems, 0), COALESCE(r.granted_at, 0)
  FROM jsonb_array_elements($2) e,
       LATERAL jsonb_populate_record(NULL::free_for_all_grants, e) r
 WHERE EXISTS (SELECT 1 FROM free_for_all_runs f WHERE f.id = r.run_id)
ON CONFLICT DO NOTHING"#,
    },
    AltRowTable {
        // The creation-allowance ledger (#193): one row per character created.
        key: "parkedCreationAllowance",
        by: AltRowKey::Character,
        park: Some((
            r#"
UPDATE character_versions
   SET server_state = server_state || jsonb_build_object('parkedCreationAllowance',
         COALESCE((SELECT jsonb_agg(to_jsonb(a) - 'character_id')
                     FROM character_creation_allowance a
                    WHERE a.character_id = $2), '[]'::jsonb))
 WHERE id = $1"#,
            "DELETE FROM character_creation_allowance WHERE character_id = $1",
        )),
        restore: r#"
INSERT INTO character_creation_allowance (character_id, currency_id, amount, reason, granted_at)
SELECT $1, r.currency_id, COALESCE(r.amount, 0), COALESCE(r.reason, 'creation'),
       COALESCE(r.granted_at, 0)
  FROM jsonb_array_elements($2) e,
       LATERAL jsonb_populate_record(NULL::character_creation_allowance, e) r
 WHERE r.currency_id IS NOT NULL
ON CONFLICT DO NOTHING"#,
    },
];

/// The migrations that create every [`ALT_ROW_TABLES`] table, for test fixtures
/// that exercise a switch: the real DDL, not a copy that could drift.
#[cfg(test)]
pub(crate) const ALT_ROW_TABLE_MIGRATIONS: [&str; 10] = [
    include_str!("../../migrations/2026-06-20-010000-0000_add_guilds/up.sql"),
    include_str!("../../migrations/2026-11-22-000000-0000_guild_co_masters/up.sql"),
    include_str!("../../migrations/2026-11-23-000000-0000_alts_stay_in_guilds/up.sql"),
    include_str!("../../migrations/2026-06-20-020000-0000_add_guild_exchanges/up.sql"),
    include_str!("../../migrations/2026-10-26-000000-0000_guild_exchange_partial_redeem/up.sql"),
    include_str!("../../migrations/2026-11-29-000000-0000_guild_exchange_requester_alt/up.sql"),
    include_str!("../../migrations/2026-08-25-000000-0000_add_guild_applications_and_ranks/up.sql"),
    include_str!("../../migrations/2026-12-10-000002-0000_guild_applications_by_alt/up.sql"),
    include_str!("../../migrations/2026-09-18-000000-0000_add_free_for_all/up.sql"),
    include_str!("../../migrations/2026-09-20-000000-0000_add_character_creation_allowance/up.sql"),
];

/// Copy every [`ALT_ROW_TABLES`] row of the live character into the version just
/// taken of it, then remove them from the live tables.
async fn park_alt_rows_in_version(
    conn: &mut diesel_async::AsyncPgConnection,
    character_id: Uuid,
    user_id: Uuid,
    version_id: Uuid,
) -> Result<(), diesel::result::Error> {
    use diesel::sql_types::Uuid as SqlUuid;
    use diesel_async::RunQueryDsl as _;
    // The guild seat stays in its guild, as the seat of an alt not played.
    crate::guild::park_alt_seat(conn, character_id, user_id, version_id).await?;
    for t in ALT_ROW_TABLES {
        let Some((park, delete)) = t.park else {
            continue;
        };
        match t.by {
            AltRowKey::Character => {
                diesel::sql_query(park)
                    .bind::<SqlUuid, _>(version_id)
                    .bind::<SqlUuid, _>(character_id)
                    .execute(&mut *conn)
                    .await?;
                diesel::sql_query(delete)
                    .bind::<SqlUuid, _>(character_id)
                    .execute(&mut *conn)
                    .await?;
            }
            AltRowKey::User => {
                diesel::sql_query(park)
                    .bind::<SqlUuid, _>(version_id)
                    .bind::<SqlUuid, _>(user_id)
                    .execute(&mut *conn)
                    .await?;
                diesel::sql_query(delete)
                    .bind::<SqlUuid, _>(user_id)
                    .execute(&mut *conn)
                    .await?;
            }
            AltRowKey::CharacterOrUser => {
                diesel::sql_query(park)
                    .bind::<SqlUuid, _>(version_id)
                    .bind::<SqlUuid, _>(character_id)
                    .bind::<SqlUuid, _>(user_id)
                    .execute(&mut *conn)
                    .await?;
                diesel::sql_query(delete)
                    .bind::<SqlUuid, _>(character_id)
                    .bind::<SqlUuid, _>(user_id)
                    .execute(&mut *conn)
                    .await?;
            }
        }
    }
    Ok(())
}

/// A version's parked [`ALT_ROW_TABLES`] rows, taken out of its `server_state`
/// so they never land on the live row. One entry per table, `None` for a table
/// the version predates.
pub(crate) struct ParkedAltRows(Vec<Option<Value>>);

impl ParkedAltRows {
    /// Did the version carry any alt-owned rows at all (i.e. was it taken
    /// after they started travelling with the alt)?
    fn any(&self) -> bool {
        self.0.iter().any(Option::is_some)
    }
}

pub(crate) fn take_parked_alt_rows(server_state: &mut Value) -> ParkedAltRows {
    let mut obj = server_state.as_object_mut();
    if let Some(o) = obj.as_mut() {
        o.remove(LEGACY_PARKED_GUILD_MEMBERS_KEY);
    }
    ParkedAltRows(
        ALT_ROW_TABLES
            .iter()
            .map(|t| {
                obj.as_mut()
                    .and_then(|o| o.remove(t.key))
                    .filter(Value::is_array)
            })
            .collect(),
    )
}

/// Write a version's parked rows back under the live ids. A table the version
/// predates gets nothing: the live rows were the outgoing alt's and went with it.
pub(crate) async fn unpark_alt_rows(
    conn: &mut diesel_async::AsyncPgConnection,
    character_id: Uuid,
    user_id: Uuid,
    parked: ParkedAltRows,
) -> Result<(), diesel::result::Error> {
    use diesel::sql_types::{Jsonb, Uuid as SqlUuid};
    use diesel_async::RunQueryDsl as _;
    // The incoming alt's seat comes back from `guild_alt_seats` whatever the
    // version carries: membership is the alt's, not the version's.
    crate::guild::unpark_alt_seat(conn, character_id, user_id).await?;
    for (t, rows) in ALT_ROW_TABLES.iter().zip(parked.0) {
        let Some(rows) = rows else { continue };
        match t.by {
            AltRowKey::Character => {
                diesel::sql_query(t.restore)
                    .bind::<SqlUuid, _>(character_id)
                    .bind::<Jsonb, _>(rows)
                    .execute(&mut *conn)
                    .await?;
            }
            AltRowKey::User => {
                diesel::sql_query(t.restore)
                    .bind::<SqlUuid, _>(user_id)
                    .bind::<Jsonb, _>(rows)
                    .execute(&mut *conn)
                    .await?;
            }
            AltRowKey::CharacterOrUser => {
                diesel::sql_query(t.restore)
                    .bind::<SqlUuid, _>(character_id)
                    .bind::<SqlUuid, _>(user_id)
                    .bind::<Jsonb, _>(rows)
                    .execute(&mut *conn)
                    .await?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) use crate::arena::season_store::award_belongs_to_alt as award_belongs_to_alt_for_tests;

/// Is an import bringing in a DIFFERENT alt from the one live, known on both
/// sides?
///
/// Stricter than [`import_parks_quests`] on purpose. Quests come back from the
/// capture the import carries, so parking them on an unknown live alt costs
/// nothing; guild membership, ban lists and the server-state ledgers do not come
/// back from anywhere. 556 of 577 live rows carry no alt id (prod, 2026-10-10),
/// and a re-import of one of them is overwhelmingly the SAME character arriving
/// with its id — treating it as a stranger would throw it out of its guild and
/// make every gift it claimed claimable again.
fn import_is_another_alt(live_alt: Option<Uuid>, incoming_alt: Option<Uuid>) -> bool {
    matches!((live_alt, incoming_alt), (Some(live), Some(incoming)) if live != incoming)
}

/// The alt the live row is, for [`import_is_another_alt`]: its own stamp, else
/// the caller's `outgoing_alt_uuid` hint — the same hint the snapshot is filed
/// under ([`snapshot_fallback_alt`]), and ignored the same way when it names the
/// alt arriving. Without it an unstamped main replaced by another alt kept its
/// snapshot under the right alt but left its guild seat and ledgers on the row
/// for the newcomer, and came back without them (#697).
fn import_outgoing_alt(
    live_alt: Option<Uuid>,
    outgoing_hint: Option<Uuid>,
    incoming_alt: Option<Uuid>,
) -> Option<Uuid> {
    live_alt.or(outgoing_hint.filter(|o| Some(*o) != incoming_alt))
}

/// Give the live row the incoming alt's own server state and alt-owned rows:
/// from its newest kept version if it has one, fresh otherwise. The parked
/// quest and event keys are stripped and not restored — an import seeds its
/// quests from the capture, as it always has.
async fn restore_incoming_alt_state(
    conn: &mut diesel_async::AsyncPgConnection,
    character_id: Uuid,
    user_id: Uuid,
    incoming_alt: Option<Uuid>,
) -> Result<(), BladeApiError> {
    use crate::schema::character_versions::dsl as cv;
    use crate::schema::characters::dsl as ch;
    let kept: Option<Value> = match incoming_alt {
        Some(alt) => cv::character_versions
            .filter(cv::user_id.eq(user_id))
            .filter(cv::source_alt_uuid.eq(alt))
            .select(cv::server_state)
            .order(cv::saved_at.desc())
            .first(conn)
            .await
            .optional()?,
        None => None,
    };
    let (server_state, parked_rows) = match kept {
        Some(mut state) => {
            let _ = take_parked_quests(&mut state);
            let _ = take_parked_events(&mut state);
            let rows = take_parked_alt_rows(&mut state);
            (state, Some(rows))
        }
        None => (
            serde_json::to_value(ServerState::default()).map_err(|_| {
                BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 8)
            })?,
            None,
        ),
    };
    diesel::update(ch::characters.filter(ch::id.eq(character_id)))
        .set(ch::server_state.eq(server_state))
        .execute(conn)
        .await?;
    if let Some(rows) = parked_rows {
        unpark_alt_rows(conn, character_id, user_id, rows).await?;
    }
    Ok(())
}

/// Should an import park the live character's quests before writing over it?
///
/// Yes whenever the incoming character is a DIFFERENT one — the outgoing alt's
/// accepted quests are its own and must not appear on the newcomer's board.
/// No only when both sides are known to be the same alt: a re-import of the
/// character already live keeps the progress made here since, which is what the
/// `do_nothing` quest seeding below has always promised.
fn import_parks_quests(live_alt: Option<Uuid>, incoming_alt: Option<Uuid>) -> bool {
    !(live_alt.is_some() && live_alt == incoming_alt)
}

#[post("/blades.bgs.services/api/dev/v1/import-character")]
pub async fn import_character(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    body: ImportJson<ImportCharacterRequest>,
) -> Result<Json<ImportCharacterResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;

    let mut body = body.into_inner();
    let user_id = body.user_id;

    let mut conn = app_state.db_pool.get().await.unwrap();

    let response = conn
        .transaction::<_, BladeApiError, _>(|mut conn| {
            async move {
                // A season reset is a boundary for late imports too. The bulk start
                // handler can only reset rows that existed when it ran; without this,
                // a restored character's historical trophies become the baseline for
                // its first current-season match and corrupt both its card and ladder.
                let active_season: Option<season_store::SeasonRow> = arena_seasons::table
                    .filter(arena_seasons::status.eq("active"))
                    .select(season_store::SeasonRow::as_select())
                    .order(arena_seasons::starts_at.desc())
                    .first(&mut conn)
                    .await
                    .optional()?;
                let mut character = body.character;
                let inherited_trophies = character.pvp_trophies;
                let inherited_matches = character.number_pvp_match_played;
                let incoming_alt = body.source_alt_uuid;
                let saved_current_season = if let (Some(active_season), Some(alt_uuid)) =
                    (active_season.as_ref(), incoming_alt)
                {
                    let cfg = active_season.config();
                    latest_saved_current_season_character(&mut conn, user_id, alt_uuid, &cfg)
                        .await?
                        .map(|saved| (cfg, saved))
                } else {
                    None
                };
                if let Some(active_season) = active_season.as_ref() {
                    if align_import_with_active_season(&mut character, Some(active_season)) {
                        log::info!(
                            "[import] rolled user {user_id} into active arena season {} — removed inherited cups {} and matches {} from live counters",
                            active_season.id,
                            inherited_trophies,
                            inherited_matches,
                        );
                    }
                } else if inherited_trophies != 0 || inherited_matches != 0 {
                    // NO ACTIVE SEASON, AND THE CUPS STILL DO NOT COME IN.
                    //
                    // This used to be the silent path: the whole alignment hung off
                    // `if let Some(active_season)`, so with no row in `arena_seasons`
                    // an import kept whatever standing it arrived with. An alt
                    // brought in between seasons therefore entered holding a retail
                    // balance it had never earned here — which is how seven
                    // characters reached the board on 396-440 cups having never
                    // played a match.
                    //
                    // A season stamp needs a season, so that part genuinely cannot
                    // happen yet and the character keeps whatever id it arrived
                    // with. Zeroing does not: a standing earned somewhere else is
                    // never ours to honour, and the next rollover will stamp it.
                    // Between "arrives at zero" and "arrives with retail's trophies"
                    // only one is defensible when we do not know what season it is.
                    character.pvp_trophies = 0;
                    character.matchmaking_pvp_trophies = 0;
                    character.number_pvp_match_played = 0;
                    character.pvp_winning_streak = 0;
                    log::warn!(
                        "[import] no active arena season — zeroed user {user_id}'s inherited \
                         cups {} and matches {} anyway; it will be stamped by the next rollover",
                        inherited_trophies,
                        inherited_matches,
                    );
                }
                if let Some((season, saved)) = saved_current_season.as_ref() {
                    if copy_current_season_progress(&mut character, saved, season) {
                        log::info!(
                            "[import] restored user {user_id}'s current-season alt progress for season {} — cups {} and matches {}",
                            season.id,
                            character.pvp_trophies,
                            character.number_pvp_match_played,
                        );
                    }
                }

                // 1. Ensure a backing `users` row exists (characters.user_id is a
                //    NOT NULL FK -> users.id). If absent, insert a minimal user:
                //    a random secret_id and an empty UserAccount (no device ids).
                //    We never overwrite an existing user row here.
                let existing_user: i64 = users::table
                    .filter(users::id.eq(user_id))
                    .count()
                    .get_result(&mut conn)
                    .await?;

                if existing_user == 0 {
                    insert_into(users::table)
                        .values(UserDBEntry {
                            id: user_id,
                            secret_id: Uuid::new_v4(),
                            data: JsonDbWrapper(UserAccount::new_random()),
                        })
                        .execute(&mut conn)
                        .await?;
                }

                // 2. Upsert the character row. `characters` has a UNIQUE(user_id)
                //    constraint (one char per user), so look up the existing row
                //    (locking it) and either overwrite its four JSONB columns or
                //    insert a fresh row with a new id.
                let existing: Option<CharacterDbAlone> = characters::table
                    .filter(characters::user_id.eq(user_id))
                    .select(CharacterDbAlone::as_select())
                    .for_update()
                    .load(&mut conn)
                    .await?
                    .into_iter()
                    .next();
                // An alt locked to a developer's device lives on its child
                // account; importing it here would make it live twice.
                crate::dev_alt_lock::refuse_if_alt_locked(&mut conn, user_id, incoming_alt)
                    .await?;

                if body.new_alt {
                    let Some(alt_uuid) = incoming_alt else {
                        return Err(BladeApiError::new(
                            StatusCode::BAD_REQUEST,
                            IMPORT_SERVICE_ID,
                            NEW_ALT_NEEDS_ALT,
                        ));
                    };
                    let live_alt = match existing.as_ref() {
                        Some(row) => Some(
                            characters::table
                                .filter(characters::id.eq(row.id))
                                .select(characters::source_alt_uuid)
                                .first::<Option<Uuid>>(&mut conn)
                                .await?,
                        ),
                        None => None,
                    };
                    refuse_unless_new_alt(
                        &mut conn,
                        user_id,
                        live_alt,
                        alt_uuid,
                        body.outgoing_alt_uuid,
                    )
                    .await?;
                }

                let (character_id, created) = match existing {
                    Some(row) => (row.id, false),
                    None => (Uuid::new_v4(), true),
                };

                // KEEP WHAT WE ARE ABOUT TO REPLACE.
                //
                // An import overwrites the live row, which is correct for a
                // transfer and catastrophic for anything played here since the
                // last one: RonnieRaider lost four days that way, silently. The
                // snapshot goes in before the write, inside the same
                // transaction, so a failed import cannot leave a version behind
                // for a row that was never replaced.
                //
                // Best-effort on the ledger table only: if `character_versions`
                // has not been created yet the import still proceeds, because
                // refusing a transfer because the archive is missing would be a
                // worse failure than the one this prevents.
                let mut another_alt = false;
                if !created {
                    let live_alt: Option<Uuid> = characters::table
                        .filter(characters::id.eq(character_id))
                        .select(characters::source_alt_uuid)
                        .first::<Option<Uuid>>(&mut conn)
                        .await
                        .optional()?
                        .flatten();
                    // An import that does not say which alt it is would land under
                    // the live row's stamp. When that is an operator test alt, the
                    // imported (real) character would inherit the test marker: off
                    // every board, and open to the level-setter. Refused instead.
                    if incoming_alt.is_none() {
                        if let Some(live) = live_alt {
                            if crate::testchar::any_test_alt(&mut conn, &[live]).await? {
                                return Err(crate::testchar::import_into_test_alt_refusal());
                            }
                        }
                    }
                    // An unstamped live row is known by the caller's hint (#697):
                    // the website names the main it is about to replace, so an
                    // import of ANOTHER alt over it parks the main's guild seat
                    // and ledgers with it instead of handing them to the newcomer.
                    another_alt = import_is_another_alt(
                        import_outgoing_alt(live_alt, body.outgoing_alt_uuid, incoming_alt),
                        incoming_alt,
                    );
                    let _ = snapshot_character_parking(
                        &mut conn,
                        character_id,
                        user_id,
                        snapshot_fallback_alt(body.outgoing_alt_uuid, body.source_alt_uuid),
                        "import",
                        import_parks_quests(live_alt, incoming_alt),
                        another_alt,
                    )
                    .await;
                }

                // One name, one character: a name another character holds gets
                // the lowest free number, the "Adventurer" placeholder a
                // generated name.
                if body.ai_copy {
                    crate::character_names::mark_ai_copy_user(&mut conn, user_id).await?;
                } else if crate::character_names::has_reserved_brackets(&character.name) {
                    // "(" and ")" are reserved for system labels (AI) / (TST).
                    log::warn!(
                        "[import] user {user_id}: refused name {:?} — parentheses are reserved",
                        character.name
                    );
                    return Err(BladeApiError::new(
                        StatusCode::BAD_REQUEST,
                        IMPORT_SERVICE_ID,
                        IMPORT_NAME_RESERVED_BRACKETS,
                    ));
                }
                let settled = settle_import_name(
                    &mut conn,
                    user_id,
                    character_id,
                    created,
                    body.outgoing_alt_uuid,
                    incoming_alt,
                    &character.name,
                )
                .await?;
                if settled != character.name {
                    log::info!(
                        "[import] user {user_id}: name {:?} is taken or a placeholder, imported as {settled:?}",
                        character.name
                    );
                    crate::character_names::set_customization_name(
                        &mut body.data.customization,
                        &settled,
                    );
                    character.name = settled;
                }
                let imported_name = character.name.clone();

                // Levels past 100 are earned here (#425): a transfer brings the
                // capture's XP up to level 100 and banks the rest, so no import
                // can buy a level the release banked. Inert before the release.
                crate::xp_bank::bank_import(
                    &mut conn,
                    character_id,
                    user_id,
                    incoming_alt,
                    created,
                    &mut character,
                    body.ai_copy,
                )
                .await?;

                let entry = CharacterDbEntry {
                    id: character_id,
                    user_id,
                    character: JsonDbWrapper(character),
                    data: JsonDbWrapper(body.data),
                    wallet: JsonDbWrapper(body.wallet),
                    inventory: JsonDbWrapper(body.inventory),
                    town: body.town.map(JsonDbWrapper),
                };

                // Stamp the row with the alt it now holds. Without this the next
                // snapshot cannot label itself (see `snapshot_character`), and a
                // switch cannot tell which alt it is leaving.
                if created {
                    insert_into(characters::table)
                        .values(&entry)
                        .execute(&mut conn)
                        .await?;
                    if incoming_alt.is_some() {
                        diesel::update(characters::table)
                            .filter(characters::id.eq(character_id))
                            .set(characters::source_alt_uuid.eq(incoming_alt))
                            .execute(&mut conn)
                            .await?;
                    }
                } else {
                    // Overwrite all four payload columns of the existing row.
                    diesel::update(characters::table)
                        .filter(characters::id.eq(character_id))
                        .set((
                            characters::character.eq(entry.character),
                            characters::data.eq(entry.data),
                            characters::wallet.eq(entry.wallet),
                            characters::inventory.eq(entry.inventory),
                        ))
                        .execute(&mut conn)
                        .await?;
                    // Same for the alt stamp: an older caller that sends no
                    // alt must not erase one we already knew.
                    if incoming_alt.is_some() {
                        diesel::update(characters::table)
                            .filter(characters::id.eq(character_id))
                            .set(characters::source_alt_uuid.eq(incoming_alt))
                            .execute(&mut conn)
                            .await?;
                    }
                    // Town is overwritten only when the payload carries one, so a
                    // re-import without a captured town doesn't wipe a good one.
                    if let Some(town) = entry.town {
                        diesel::update(characters::table)
                            .filter(characters::id.eq(character_id))
                            .set(characters::town.eq(town))
                            .execute(&mut conn)
                            .await?;
                    }
                    // A DIFFERENT alt arriving brings its own server state, never
                    // the outgoing alt's. `server_state` holds the gift, daily
                    // reward and season-chest ledgers, the abyss run, craft jobs and
                    // shop windows; the import never wrote it, so the alt arriving
                    // inherited all of it from the alt leaving — one alt's claimed
                    // gifts showed as claimed on the other (#349). It takes its own
                    // newest kept state if it has one, and a fresh one if not.
                    if another_alt {
                        restore_incoming_alt_state(&mut conn, character_id, user_id, incoming_alt)
                            .await?;
                    }
                }

                // 3. Seed the character's captured story quests. Before this an
                //    imported character had no `quests` rows at all, so
                //    `get_quests` returned `quests: []` and the quest map was
                //    empty for every transferred player (report #58).
                //
                //    `do_nothing` on conflict: a re-import restores what the
                //    capture holds without clobbering progress the player has
                //    made on the live server since. Same reasoning as `town`
                //    above, and the same conflict target the job upsert in
                //    `quest.rs` uses.
                if !body.quests.is_empty() {
                    let mut dungeons: HashMap<Uuid, DungeonGeneratedData> = body
                        .dungeon_generated_data_list
                        .into_iter()
                        .map(|d| (d.quest_id, d.inner))
                        .collect();

                    for quest in body.quests {
                        let entry = QuestDbEntry {
                            id: quest.quest_id,
                            character_id,
                            info: JsonDbWrapper(quest.quest),
                            generated_data: JsonDbWrapper(dungeons.remove(&quest.quest_id)),
                            dungeon_state: None,
                        };
                        insert_into(quests::table)
                            .values(&entry)
                            .on_conflict((quests::id, quests::character_id))
                            .do_nothing()
                            .execute(&mut conn)
                            .await?;
                    }
                }

                Ok(ImportCharacterResponse {
                    character_id,
                    user_id,
                    created,
                    name: imported_name,
                })
            }
            .scope_boxed()
        })
        .await?;

    Ok(Json(response))
}

/// Add or remove one character from the managed Arena AI roster.
///
/// The first call also makes the database roster authoritative. Before that,
/// the matchmaker continues to honour `ARENA_BOT_USER_IDS`, which gives a safe
/// deployment window in which the web control can be shipped and the existing
/// opponent can be checked. Once managed, an empty table intentionally means
/// "no opted-in mimics"; it must not silently expose arbitrary player saves.
#[post("/blades.bgs.services/api/dev/v1/ai-mimic")]
pub async fn set_ai_mimic(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    body: web::Json<SetAiMimicRequest>,
) -> Result<Json<SetAiMimicResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;

    let body = body.into_inner();
    let legacy_bot_user_ids = app_state.arena.config.bot_user_ids.clone();
    let mut conn = app_state.db_pool.get().await.unwrap();
    let response = conn
        .transaction::<_, BladeApiError, _>(|mut conn| {
            async move {
                let character_id = apply_ai_mimic_roster(
                    &mut conn,
                    &legacy_bot_user_ids,
                    body.user_id,
                    body.enabled,
                )
                .await?;
                Ok(SetAiMimicResponse {
                    user_id: body.user_id,
                    character_id,
                    enabled: body.enabled,
                })
            }
            .scope_boxed()
        })
        .await?;

    Ok(Json(response))
}

/// The roster write behind [`set_ai_mimic`], on a caller-supplied transaction,
/// so the arena-alt mimic (`ai_mimic_alt`) can copy a character and list it in
/// one atomic step. Returns the account's character id (None when it has none
/// and `enabled` is false — disabling a missing mirror is idempotent).
pub(crate) async fn apply_ai_mimic_roster(
    mut conn: &mut diesel_async::AsyncPgConnection,
    legacy_bot_user_ids: &[Uuid],
    user_id: Uuid,
    enabled: bool,
) -> Result<Option<Uuid>, BladeApiError> {
    let character_id = characters::table
        .filter(characters::user_id.eq(user_id))
        .select(characters::id)
        .first::<Uuid>(&mut conn)
        .await
        .optional()?;

    // Preserve every opponent already selected through the legacy
    // environment list when the first checkbox turns management on.
    // Otherwise adding Yaskrava would atomically replace the old roster
    // with Yaskrava alone, contradicting the UI's additive operation.
    let was_managed = arena_ai_mimic_control::table
        .filter(arena_ai_mimic_control::singleton.eq(true))
        .select(arena_ai_mimic_control::managed)
        .first::<bool>(&mut conn)
        .await?;
    if !was_managed && !legacy_bot_user_ids.is_empty() {
        let legacy_character_ids = characters::table
            .filter(characters::user_id.eq_any(legacy_bot_user_ids))
            .select(characters::id)
            .load::<Uuid>(&mut conn)
            .await?;
        for legacy_character_id in legacy_character_ids {
            insert_into(arena_ai_mimics::table)
                .values(arena_ai_mimics::character_id.eq(legacy_character_id))
                .on_conflict(arena_ai_mimics::character_id)
                .do_nothing()
                .execute(&mut conn)
                .await?;
        }
    }

    // `managed` is flipped in the same transaction as the roster
    // change. A crash cannot leave an apparently accepted checkbox
    // write still governed by the legacy environment list.
    diesel::update(
        arena_ai_mimic_control::table.filter(arena_ai_mimic_control::singleton.eq(true)),
    )
    .set(arena_ai_mimic_control::managed.eq(true))
    .execute(&mut conn)
    .await?;

    match (enabled, character_id) {
        (true, Some(id)) => {
            insert_into(arena_ai_mimics::table)
                .values(arena_ai_mimics::character_id.eq(id))
                .on_conflict(arena_ai_mimics::character_id)
                .do_nothing()
                .execute(&mut conn)
                .await?;
        }
        (true, None) => {
            return Err(BladeApiError::new(
                StatusCode::NOT_FOUND,
                IMPORT_SERVICE_ID,
                20,
            ));
        }
        (false, Some(id)) => {
            diesel::delete(arena_ai_mimics::table.filter(arena_ai_mimics::character_id.eq(id)))
                .execute(&mut conn)
                .await?;
        }
        // Disabling a missing mirror is idempotent. This lets the web
        // repair a stale checked flag after a database restore.
        (false, None) => {}
    }

    Ok(character_id)
}

/// Return the effective explicit AI roster, including the legacy environment
/// selection before the first checkbox write. This is intentionally token-gated:
/// it exposes character/account associations that are useful to the capture
/// platform but are not part of the public game API.
#[get("/blades.bgs.services/api/dev/v1/ai-mimics")]
pub async fn list_ai_mimics(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
) -> Result<Json<ListAiMimicsResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;

    let mut conn = app_state.db_pool.get().await.unwrap();
    let managed = arena_ai_mimic_control::table
        .filter(arena_ai_mimic_control::singleton.eq(true))
        .select(arena_ai_mimic_control::managed)
        .first::<bool>(&mut conn)
        .await?;
    let rows: Vec<CharacterDbEntryCharacterAlone> = if managed {
        characters::table
            .inner_join(arena_ai_mimics::table)
            .select(CharacterDbEntryCharacterAlone::as_select())
            .load(&mut conn)
            .await?
    } else {
        characters::table
            .filter(characters::user_id.eq_any(&app_state.arena.config.bot_user_ids))
            .select(CharacterDbEntryCharacterAlone::as_select())
            .load(&mut conn)
            .await?
    };

    let mimics = rows
        .into_iter()
        .map(|row| AiMimicEntry {
            user_id: row.user_id,
            character_id: row.id,
            name: row.character.0.name,
            level: row.character.0.level,
        })
        .collect();
    Ok(Json(ListAiMimicsResponse { managed, mimics }))
}

// ------------------------------------------------------ arena ranking v2

#[derive(Serialize)]
pub struct RankingConfigResponse {
    pub version: i32,
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
    pub updated_by: Option<String>,
    pub note: Option<String>,
    pub config: ranking::RankingConfig,
    pub defaults: ranking::RankingConfig,
}

#[get("/blades.bgs.services/api/dev/v1/arena-ranking/config")]
pub async fn get_arena_ranking_config(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
) -> Result<Json<RankingConfigResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let loaded = ranking::load(&app_state.db_pool).await;
    Ok(Json(RankingConfigResponse {
        version: loaded.version,
        updated_at: loaded.updated_at,
        updated_by: loaded.updated_by,
        note: loaded.note,
        config: loaded.config,
        defaults: ranking::RankingConfig::default(),
    }))
}

#[derive(Deserialize)]
pub struct PutRankingConfigRequest {
    pub config: serde_json::Value,
    #[serde(default)]
    pub updated_by: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Serialize)]
pub struct RankingValidationErrorResponse {
    pub errors: ranking::ValidationErrors,
}

#[put("/blades.bgs.services/api/dev/v1/arena-ranking/config")]
pub async fn put_arena_ranking_config(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    body: web::Json<PutRankingConfigRequest>,
) -> Result<HttpResponse, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let body = body.into_inner();
    let config = match serde_json::from_value::<ranking::RankingConfig>(body.config) {
        Ok(config) => config,
        Err(e) => {
            let mut errors = ranking::ValidationErrors::new();
            errors.insert("config".into(), e.to_string());
            return Ok(HttpResponse::BadRequest().json(RankingValidationErrorResponse { errors }));
        }
    };
    if let Err(errors) = config.validate() {
        return Ok(HttpResponse::BadRequest().json(RankingValidationErrorResponse { errors }));
    }
    let config_value = serde_json::to_value(&config).map_err(|_| {
        BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 80)
    })?;
    let mut conn = app_state.db_pool.get().await.unwrap();
    let created: RankingConfigRow = conn
        .transaction::<_, BladeApiError, _>(|mut conn| {
            async move {
                let next_version: i32 = arena_ranking_config::table
                    .select(diesel::dsl::max(arena_ranking_config::version))
                    .first::<Option<i32>>(&mut conn)
                    .await?
                    .unwrap_or(0)
                    + 1;
                let row = diesel::insert_into(arena_ranking_config::table)
                    .values((
                        arena_ranking_config::id.eq(Uuid::new_v4()),
                        arena_ranking_config::version.eq(next_version),
                        arena_ranking_config::config.eq(config_value),
                        arena_ranking_config::updated_by.eq(body.updated_by),
                        arena_ranking_config::note.eq(body.note),
                    ))
                    .returning(RankingConfigRow::as_returning())
                    .get_result(&mut conn)
                    .await?;
                Ok(row)
            }
            .scope_boxed()
        })
        .await?;
    ranking::invalidate_cache();
    Ok(HttpResponse::Ok().json(RankingConfigResponse {
        version: created.version,
        updated_at: Some(created.updated_at),
        updated_by: created.updated_by,
        note: created.note,
        config,
        defaults: ranking::RankingConfig::default(),
    }))
}

#[derive(diesel::Queryable, diesel::Selectable)]
#[diesel(table_name = crate::schema::arena_ranking_config)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct RankingConfigRow {
    pub version: i32,
    pub updated_by: Option<String>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    pub note: Option<String>,
}

#[derive(Serialize, diesel::QueryableByName)]
pub struct RankingConfigHistoryEntry {
    #[diesel(sql_type = diesel::sql_types::Integer)]
    pub version: i32,
    #[diesel(sql_type = diesel::sql_types::Timestamptz)]
    pub updated_at: chrono::DateTime<chrono::Utc>,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    pub updated_by: Option<String>,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    pub note: Option<String>,
}

#[derive(Deserialize)]
pub struct LimitQuery {
    #[serde(default)]
    pub limit: Option<i64>,
}

#[derive(Deserialize)]
pub struct H2hTopQuery {
    #[serde(default)]
    pub limit: Option<i64>,
    #[serde(default)]
    pub season: Option<String>,
}

#[get("/blades.bgs.services/api/dev/v1/arena-ranking/config/history")]
pub async fn get_arena_ranking_config_history(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    query: web::Query<LimitQuery>,
) -> Result<Json<Vec<RankingConfigHistoryEntry>>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let limit = query.limit.unwrap_or(20).clamp(1, 100);
    let mut conn = app_state.db_pool.get().await.unwrap();
    let rows = diesel::sql_query(
        "SELECT version, updated_at, updated_by, note \
         FROM arena_ranking_config ORDER BY version DESC LIMIT $1",
    )
    .bind::<diesel::sql_types::BigInt, _>(limit)
    .get_results(&mut conn)
    .await?;
    Ok(Json(rows))
}

#[derive(Debug, Clone, Serialize, diesel::QueryableByName)]
pub struct H2hSeasonSummary {
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    pub id: Uuid,
    #[diesel(sql_type = diesel::sql_types::Text)]
    pub name: String,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    pub starts_at: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    pub ends_at: i64,
}

#[derive(Serialize, diesel::QueryableByName)]
pub struct H2hSeasonListEntry {
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    pub id: Uuid,
    #[diesel(sql_type = diesel::sql_types::Text)]
    pub name: String,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    pub starts_at: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    pub ends_at: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    pub players: i64,
}

#[derive(Serialize)]
pub struct H2hTopResponse {
    pub season: Option<H2hSeasonSummary>,
    pub rows: Vec<ranking::H2hBoardEntry>,
}

#[get("/blades.bgs.services/api/dev/v1/arena-ranking/h2h-top")]
pub async fn get_arena_h2h_top(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    query: web::Query<H2hTopQuery>,
) -> Result<Json<H2hTopResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let loaded = ranking::load(&app_state.db_pool).await;
    let min_games = loaded.config.h2h_rating.min_games_listed as i32;
    let limit = query.limit.unwrap_or(100).clamp(1, 500);
    let mut conn = app_state.db_pool.get().await.unwrap();
    let selection = ranking::parse_h2h_season_selection(query.season.as_deref())
        .map_err(|_| BladeApiError::new(StatusCode::BAD_REQUEST, IMPORT_SERVICE_ID, 81))?;
    let (season, rows) = match selection {
        ranking::H2hSeasonSelection::AllTime => {
            let rows = ranking::h2h_board(&mut conn, None, min_games, limit).await?;
            (None, rows)
        }
        ranking::H2hSeasonSelection::Current => {
            let season: Option<H2hSeasonSummary> = diesel::sql_query(
                "SELECT id, name, starts_at, ends_at \
                 FROM arena_seasons WHERE status = 'active' ORDER BY starts_at DESC LIMIT 1",
            )
            .get_result(&mut conn)
            .await
            .optional()?;
            let rows = if let Some(season) = season.as_ref() {
                ranking::h2h_board(&mut conn, Some(season.id), min_games, limit).await?
            } else {
                Vec::new()
            };
            (season, rows)
        }
        ranking::H2hSeasonSelection::Season(season_id) => {
            let season: H2hSeasonSummary = diesel::sql_query(
                "SELECT id, name, starts_at, ends_at FROM arena_seasons WHERE id = $1",
            )
            .bind::<diesel::sql_types::Uuid, _>(season_id)
            .get_result(&mut conn)
            .await
            .map_err(|_| BladeApiError::new(StatusCode::NOT_FOUND, IMPORT_SERVICE_ID, 82))?;
            let rows = ranking::h2h_board(&mut conn, Some(season.id), min_games, limit).await?;
            (Some(season), rows)
        }
    };
    Ok(Json(H2hTopResponse { season, rows }))
}

#[get("/blades.bgs.services/api/dev/v1/arena-ranking/h2h-seasons")]
pub async fn list_arena_h2h_seasons(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
) -> Result<Json<Vec<H2hSeasonListEntry>>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let mut conn = app_state.db_pool.get().await.unwrap();
    let rows = diesel::sql_query(
        "SELECT s.id, s.name, s.starts_at, s.ends_at, COUNT(r.character_id)::bigint AS players \
         FROM arena_h2h_season_ratings r \
         INNER JOIN arena_seasons s ON s.id = r.season_id \
         GROUP BY s.id, s.name, s.starts_at, s.ends_at \
         HAVING COUNT(r.character_id) > 0 \
         ORDER BY s.starts_at DESC, s.id",
    )
    .get_results(&mut conn)
    .await?;
    Ok(Json(rows))
}

#[derive(Deserialize)]
pub struct H2hRebuildRequest {
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Serialize)]
pub struct H2hRebuildResponse {
    pub characters: usize,
    pub matches: usize,
}

#[post("/blades.bgs.services/api/dev/v1/arena-ranking/h2h-rebuild")]
pub async fn rebuild_arena_h2h_ratings(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    body: Option<web::Json<H2hRebuildRequest>>,
) -> Result<Json<H2hRebuildResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let dry_run = body.map(|b| b.into_inner().dry_run).unwrap_or(true);
    let report = ranking::reconcile_h2h_ratings(&app_state.db_pool, dry_run)
        .await
        .map_err(|e| {
            warn!("arena h2h rebuild failed: {e}");
            BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 83)
        })?;
    Ok(Json(H2hRebuildResponse {
        characters: report.characters,
        matches: report.matches,
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CurrentCharacterQuery {
    user_id: Uuid,
}

#[derive(Serialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CurrentCharacterSummary {
    user_id: Uuid,
    character_id: Uuid,
    name: String,
    level: u16,
    pvp_trophies: i64,
    /// The captured character this live row was imported from (`characters.source_alt_uuid`),
    /// so the web can keep that archived alt's name in step with a rename.
    source_alt_uuid: Option<Uuid>,
    /// When the player may next rename this character from the website (unix
    /// seconds; tracker #527). `None` when no rename of theirs is on record or the
    /// limit is off. A value in the past means a rename is allowed now.
    next_rename_at_secs: Option<i64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CurrentCharacterResponse {
    character: Option<CurrentCharacterSummary>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetCurrentCharacterNameRequest {
    pub user_id: Uuid,
    pub name: String,
    /// The rename limit does not apply (tracker #527): the website sets this for
    /// an admin, and when it re-applies a name the player already chose on the
    /// alt list as that alt goes live. Defaults to a limited, player rename.
    #[serde(default)]
    pub exempt: bool,
}

/// `IMPORT_SERVICE_ID` error: the character was renamed by its player less
/// than [`rename_cooldown_secs`] ago (tracker #527). The website reads the
/// date it may be renamed again from `current-character`'s `nextRenameAtSecs`.
pub(crate) const RENAME_TOO_SOON: u64 = 122;

/// Tracker #527 (HauDrauf): a player may rename a character from the website
/// once per this many days; renames from before the rule count. Override with
/// `CHARACTER_RENAME_COOLDOWN_DAYS` in the arena env (`0` turns the limit off).
/// Admin and system renames are exempt and do not start the cooldown.
pub(crate) const DEFAULT_RENAME_COOLDOWN_DAYS: i64 = 30;

fn rename_cooldown_secs() -> i64 {
    static SECS: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *SECS.get_or_init(|| {
        let days = std::env::var("CHARACTER_RENAME_COOLDOWN_DAYS")
            .ok()
            .and_then(|v| v.trim().parse::<i64>().ok())
            .filter(|d| *d >= 0)
            .unwrap_or(DEFAULT_RENAME_COOLDOWN_DAYS);
        days * 86_400
    })
}

/// When the player may next rename, from the character's rename audit: the
/// latest non-exempt rename plus `cooldown_secs`. `None` when none is on record
/// or the limit is off.
fn next_rename_at_secs(server_state: &Value, cooldown_secs: i64) -> Option<i64> {
    if cooldown_secs <= 0 {
        return None;
    }
    server_state
        .get("currentCharacterRenames")?
        .as_array()?
        .iter()
        .filter(|e| e.get("exempt").and_then(Value::as_bool) != Some(true))
        .filter_map(|e| e.get("renamedAtSecs").and_then(Value::as_i64))
        .max()
        .map(|last| last + cooldown_secs)
}

#[derive(Serialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SetCurrentCharacterNameResponse {
    pub ok: bool,
    pub character_id: Uuid,
    pub name: String,
    pub previous_name: String,
}

/// The game's own rule for a character name (tracker #372), read out of the
/// APK: `BGS.Game.Menu.NameValidator.ValidateName` trims the name, compares its
/// `.Length` (UTF-16 units) with the `CharacterTagData` asset's
/// `_nameValidation` min/max, and tests every char against that asset's
/// code-point whitelist. The client runs it again whenever the appearance
/// screen's "Done" is pressed, and a name it refuses there never reaches us —
/// the player is just stuck ("Contains too many characters."). So a name we
/// set must be one the client would have let the player type. The web applies
/// the same rule (web/lib/alt-name.ts); retail's server answers it with
/// `Http.Error.CharacterNameTooLong` / `…TooShort` / `…InvalidCodePoint`.
const GAME_NAME_MIN_LEN: usize = 3;
const GAME_NAME_MAX_LEN: usize = 16;

/// `CharacterTagData._nameValidation`: its `_validCodePointRanges` with its 507
/// `_invalidCodePoints` removed — 253 characters, all in the BMP.
pub(crate) const GAME_NAME_CHARS: &[(u32, u32)] = &[
    (0x20, 0x20),   // space
    (0x27, 0x27),   // '
    (0x2d, 0x2d),   // -
    (0x30, 0x39),   // 0-9
    (0x41, 0x5a),   // A-Z
    (0x5f, 0x5f),   // _
    (0x61, 0x7a),   // a-z
    (0xc0, 0xd6),   // À-Ö
    (0xd8, 0xf6),   // Ø-ö
    (0xf8, 0xff),   // ø-ÿ
    (0x102, 0x109), // Ă-ĉ
    (0x10c, 0x10f), // Č-ď
    (0x118, 0x11b), // Ę-ě
    (0x11e, 0x11f), // Ğğ
    (0x130, 0x133), // İ-ĳ
    (0x141, 0x144), // Ł-ń
    (0x147, 0x148), // Ňň
    (0x14a, 0x14b), // Ŋŋ
    (0x150, 0x153), // Ő-œ
    (0x158, 0x161), // Ř-š
    (0x164, 0x165), // Ťť
    (0x16e, 0x171), // Ů-ű
    (0x178, 0x17e), // Ÿ-ž
    (0x191, 0x192), // Ƒƒ
    (0x401, 0x401), // Ё
    (0x410, 0x44f), // А-я
    (0x451, 0x451), // ё
];

fn is_game_name_char(ch: char) -> bool {
    let cp = ch as u32;
    GAME_NAME_CHARS
        .iter()
        .any(|&(lo, hi)| (lo..=hi).contains(&cp))
}

/// Whether the client would accept this (already trimmed) name. The whitelist
/// also excludes every control, zero-width and bidi character, so a name cannot
/// reorder the leaderboard row it is drawn on.
pub(crate) fn is_game_name(name: &str) -> bool {
    let len = name.encode_utf16().count();
    (GAME_NAME_MIN_LEN..=GAME_NAME_MAX_LEN).contains(&len) && name.chars().all(is_game_name_char)
}
const AI_NAME_SUFFIX: &str = "(AI)";

fn current_character_summary(
    row: CharacterDbEntryCharacterAlone,
    source_alt_uuid: Option<Uuid>,
    next_rename_at_secs: Option<i64>,
) -> CurrentCharacterSummary {
    CurrentCharacterSummary {
        user_id: row.user_id,
        character_id: row.id,
        name: row.character.0.name,
        level: row.character.0.level,
        pvp_trophies: row.character.0.pvp_trophies,
        source_alt_uuid,
        next_rename_at_secs,
    }
}

/// Return the character currently occupying one arena account.
///
/// This is token-gated and intentionally projects only the same public fields
/// used by social cards. The capture-platform profile needs to distinguish the
/// active arena character from archived captured alts; it does not need the
/// character's wallet, inventory, town, or save data.
#[get("/blades.bgs.services/api/dev/v1/current-character")]
pub async fn get_current_character(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    query: web::Query<CurrentCharacterQuery>,
) -> Result<Json<CurrentCharacterResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let mut conn = app_state.db_pool.get().await?;
    let row = characters::table
        .filter(characters::user_id.eq(query.into_inner().user_id))
        .select(CharacterDbEntryCharacterAlone::as_select())
        .first::<CharacterDbEntryCharacterAlone>(&mut conn)
        .await
        .optional()?;

    let character = match row {
        Some(row) => {
            let (source_alt_uuid, server_state): (Option<Uuid>, Value) = characters::table
                .filter(characters::id.eq(row.id))
                .select((characters::source_alt_uuid, characters::server_state))
                .first::<(Option<Uuid>, Value)>(&mut conn)
                .await?;
            let next = next_rename_at_secs(&server_state, rename_cooldown_secs());
            Some(current_character_summary(row, source_alt_uuid, next))
        }
        None => None,
    };
    Ok(Json(CurrentCharacterResponse { character }))
}

/// `POST /…/api/dev/v1/characters/{character_id}/name` — rename the current live
/// arena character for a user from the web support/account surface.
#[post("/blades.bgs.services/api/dev/v1/characters/{character_id}/name")]
pub async fn set_current_character_name(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
    body: web::Json<SetCurrentCharacterNameRequest>,
) -> Result<Json<SetCurrentCharacterNameResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let character_id = path.into_inner();
    let body = body.into_inner();
    let name = normalise_current_character_name(&body.name)
        .map_err(|_| BladeApiError::new(StatusCode::BAD_REQUEST, IMPORT_SERVICE_ID, 26))?;

    let mut conn =
        app_state.db_pool.get().await.map_err(|_| {
            BladeApiError::new(StatusCode::SERVICE_UNAVAILABLE, IMPORT_SERVICE_ID, 5)
        })?;

    conn.transaction(move |mut conn| {
        async move {
            rename_current_character_as(
                &mut conn,
                character_id,
                body.user_id,
                name,
                body.exempt,
                rename_cooldown_secs(),
            )
            .await
        }
        .scope_boxed()
    })
    .await
    .map(Json)
}

/// Owner decision d36 (tracker #482): a town name set from the website is 1-24
/// characters. The game's character-name whitelist ([`GAME_NAME_CHARS`]) is the
/// filter, so nothing the client cannot draw — controls, bidi overrides, emoji —
/// reaches a town banner. Retail's own cap is not known; the 150 named towns on
/// prod (2026-11-10) are all 4-16 long.
const TOWN_NAME_MIN_LEN: usize = 1;
const TOWN_NAME_MAX_LEN: usize = 24;

/// NFC, trim, then [`TOWN_NAME_MIN_LEN`]..=[`TOWN_NAME_MAX_LEN`] UTF-16 units of
/// game-name characters. The web applies the same rule (web/lib/town-name.ts).
fn normalise_town_name(raw: &str) -> Result<String, ()> {
    let name = raw.nfc().collect::<String>().trim().to_string();
    let len = name.encode_utf16().count();
    if !(TOWN_NAME_MIN_LEN..=TOWN_NAME_MAX_LEN).contains(&len)
        || !name.chars().all(is_game_name_char)
    {
        return Err(());
    }
    Ok(name)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetTownNameRequest {
    pub user_id: Uuid,
    pub name: String,
}

#[derive(Serialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SetTownNameResponse {
    pub ok: bool,
    pub character_id: Uuid,
    pub name: String,
    pub previous_name: String,
}

/// `POST /…/api/dev/v1/characters/{character_id}/town/name` — rename the town of
/// a user's live arena character from the website (tracker #482). The game's own
/// `POST …/towns/current/name` needs a game session; this is the same write
/// (`town::name_town`, which also sets the validated bit the client checks before
/// it opens the Arena and Guilds menus) behind the import token.
#[post("/blades.bgs.services/api/dev/v1/characters/{character_id}/town/name")]
pub async fn set_current_town_name(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
    body: web::Json<SetTownNameRequest>,
) -> Result<Json<SetTownNameResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let character_id = path.into_inner();
    let body = body.into_inner();
    let name = normalise_town_name(&body.name)
        .map_err(|_| BladeApiError::new(StatusCode::BAD_REQUEST, IMPORT_SERVICE_ID, 33))?;

    let mut conn =
        app_state.db_pool.get().await.map_err(|_| {
            BladeApiError::new(StatusCode::SERVICE_UNAVAILABLE, IMPORT_SERVICE_ID, 5)
        })?;

    conn.transaction(move |mut conn| {
        async move { rename_current_town(&mut conn, character_id, body.user_id, name).await }
            .scope_boxed()
    })
    .await
    .map(Json)
}

/// Rename a town the player has already named in game. An UNNAMED town is
/// refused (409): naming it is a step of the town-hall tutorial
/// (`Tutorial.BuildTownHall.EnterTownName`), and the client's `HasNamedTown`
/// must not flip under a player who has not reached it.
async fn rename_current_town(
    conn: &mut diesel_async::AsyncPgConnection,
    character_id: Uuid,
    user_id: Uuid,
    name: String,
) -> Result<SetTownNameResponse, BladeApiError> {
    let town: Option<Value> = characters::table
        .filter(characters::id.eq(character_id))
        .filter(characters::user_id.eq(user_id))
        .select(characters::town)
        .for_update()
        .first::<Option<Value>>(conn)
        .await
        .optional()
        .map_err(|e| {
            warn!("town rename: read failed for {character_id}: {e}");
            BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 36)
        })?
        .ok_or_else(|| BladeApiError::new(StatusCode::NOT_FOUND, IMPORT_SERVICE_ID, 34))?;

    let mut town = match town {
        Some(town) if town.is_object() => town,
        _ => {
            return Err(BladeApiError::new(
                StatusCode::CONFLICT,
                IMPORT_SERVICE_ID,
                35,
            ));
        }
    };
    let previous_name = town
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if previous_name.is_empty() {
        return Err(BladeApiError::new(
            StatusCode::CONFLICT,
            IMPORT_SERVICE_ID,
            35,
        ));
    }

    crate::town::name_town(&mut town, &name);

    diesel::update(
        characters::table
            .filter(characters::id.eq(character_id))
            .filter(characters::user_id.eq(user_id)),
    )
    .set(characters::town.eq(Some(town)))
    .execute(conn)
    .await
    .map_err(|e| {
        warn!("town rename: write failed for {character_id}: {e}");
        BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 37)
    })?;

    log::info!("town rename: {character_id} {previous_name:?} -> {name:?}");
    Ok(SetTownNameResponse {
        ok: true,
        character_id,
        name,
        previous_name,
    })
}

/// NFC, trim, then the game's rule. NFC first: a decomposed "å" is two chars,
/// and the game refuses the combining ring.
fn normalise_current_character_name(raw: &str) -> Result<String, ()> {
    let name = raw.nfc().collect::<String>().trim().to_string();
    // "(AI)" is already outside the whitelist; checked by name anyway, because
    // the reservation is a policy of ours that must not hinge on the game's
    // character set.
    if !is_game_name(&name)
        || is_reserved_ai_name(&name)
        || crate::testchar::is_test_name(&name)
        || crate::character_names::has_reserved_brackets(&name)
    {
        return Err(());
    }
    Ok(name)
}

/// The AI marker in any form ("Ravena AI", "Ravena (АІ)", "Ravena-A.I.", …):
/// reserved for server-run opponents (`character_names::is_reserved_ai_name`).
fn is_reserved_ai_name(name: &str) -> bool {
    crate::character_names::is_reserved_ai_name(name)
}

/// The label an AI copy is shown with. A character still carrying it is not
/// renamed from the website (it is how players tell it is not a real one).
fn has_ai_label(name: &str) -> bool {
    name.trim().ends_with(AI_NAME_SUFFIX)
}

/// A player's rename, under the default limit.
#[cfg(test)]
async fn rename_current_character(
    conn: &mut diesel_async::AsyncPgConnection,
    character_id: Uuid,
    user_id: Uuid,
    name: String,
) -> Result<SetCurrentCharacterNameResponse, BladeApiError> {
    rename_current_character_as(
        conn,
        character_id,
        user_id,
        name,
        false,
        DEFAULT_RENAME_COOLDOWN_DAYS * 86_400,
    )
    .await
}

async fn rename_current_character_as(
    conn: &mut diesel_async::AsyncPgConnection,
    character_id: Uuid,
    user_id: Uuid,
    name: String,
    exempt: bool,
    cooldown_secs: i64,
) -> Result<SetCurrentCharacterNameResponse, BladeApiError> {
    let (mut character, mut server_state): (Value, Value) = characters::table
        .filter(characters::id.eq(character_id))
        .filter(characters::user_id.eq(user_id))
        .select((characters::character, characters::server_state))
        .for_update()
        .first(conn)
        .await
        .optional()
        .map_err(|e| {
            warn!("current-character rename: read failed for {character_id}: {e}");
            BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 27)
        })?
        .ok_or_else(|| BladeApiError::new(StatusCode::NOT_FOUND, IMPORT_SERVICE_ID, 28))?;

    // Tracker #527: one player rename per cooldown, counted from the audit.
    let now = arena_season::now_unix();
    if !exempt && next_rename_at_secs(&server_state, cooldown_secs).is_some_and(|next| next > now) {
        return Err(BladeApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            IMPORT_SERVICE_ID,
            RENAME_TOO_SOON,
        ));
    }

    // One name, one character: refused with NAME_TAKEN when another character
    // holds it; the character's own name (in any case) is fine.
    let alt_key: Option<Uuid> = characters::table
        .filter(characters::id.eq(character_id))
        .select(characters::source_alt_uuid)
        .first::<Option<Uuid>>(conn)
        .await
        .map_err(|e| {
            warn!("current-character rename: alt read failed for {character_id}: {e}");
            BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 27)
        })?;
    crate::character_names::claim_exact(conn, user_id, alt_key.unwrap_or(character_id), &name)
        .await?;

    // NOT refused on `arena_ai_mimics`: that table also lists a player's own REAL
    // character they opted in as an AI ("mimic as AI"), and renaming it is theirs to
    // do. The server-made AI copies always carry the "(AI)" name, refused below.

    let previous_name = character
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    // An operator test character keeps its " (TST)" label: renaming would drop
    // it, and the label is how players tell it is not a real one.
    // Only the label, not the whole reserved form: a player whose name reads
    // "Ravena AI" must be able to rename it away.
    if has_ai_label(&previous_name) || crate::testchar::is_test_name(&previous_name) {
        return Err(BladeApiError::new(
            StatusCode::CONFLICT,
            IMPORT_SERVICE_ID,
            30,
        ));
    }

    let Some(character_obj) = character.as_object_mut() else {
        warn!("current-character rename: character {character_id} JSON is not an object");
        return Err(BladeApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            IMPORT_SERVICE_ID,
            31,
        ));
    };
    character_obj.insert("name".into(), Value::String(name.clone()));
    append_current_character_rename_audit(
        &mut server_state,
        CharacterRenameAuditEntry {
            previous_name: previous_name.clone(),
            new_name: name.clone(),
            renamed_at_secs: now,
            exempt,
        },
    )?;

    diesel::update(
        characters::table
            .filter(characters::id.eq(character_id))
            .filter(characters::user_id.eq(user_id)),
    )
    .set((
        characters::character.eq(character),
        characters::server_state.eq(server_state),
    ))
    .execute(conn)
    .await
    .map_err(|e| {
        warn!("current-character rename: write failed for {character_id}: {e}");
        BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 32)
    })?;

    log::info!(
        "current-character rename: {character_id} {:?} -> {:?}",
        previous_name,
        name
    );
    Ok(SetCurrentCharacterNameResponse {
        ok: true,
        character_id,
        name,
        previous_name,
    })
}

fn append_current_character_rename_audit(
    server_state: &mut Value,
    entry: CharacterRenameAuditEntry,
) -> Result<(), BladeApiError> {
    let Some(obj) = server_state.as_object_mut() else {
        warn!("current-character rename: server_state JSON is not an object");
        return Err(BladeApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            IMPORT_SERVICE_ID,
            31,
        ));
    };
    let entry = serde_json::to_value(entry).map_err(|_| {
        BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 31)
    })?;
    match obj.get_mut("currentCharacterRenames") {
        Some(Value::Array(entries)) => entries.push(entry),
        Some(_) => {
            warn!("current-character rename: currentCharacterRenames is not an array");
            return Err(BladeApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                IMPORT_SERVICE_ID,
                31,
            ));
        }
        None => {
            obj.insert("currentCharacterRenames".into(), Value::Array(vec![entry]));
        }
    }

    // Pin this key to the typed server-state model. If that model ever stops
    // accepting the ledger, a rename should fail here rather than writing audit
    // data a later server-state save would silently discard.
    serde_json::from_value::<ServerState>(server_state.clone())
        .map(|_| ())
        .map_err(|e| {
            warn!("current-character rename: server_state no longer accepts audit: {e}");
            BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 31)
        })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecentMatchesQuery {
    #[serde(default)]
    user_id: Option<Uuid>,
    #[serde(default)]
    limit: Option<usize>,
}

/// `GET /…/api/dev/v1/recent-matches?userId=<uuid>&limit=<n>` — the most recent
/// matchmaking tickets (newest first), so the web /arena page can confirm a
/// user's match request registered + show recent arena activity. Dev-token
/// gated. `userId` only sets the per-row `mine` flag (the list is server-wide).
/// Durable: backed by the `arena_matches` table, so it survives restarts (#NB-3).
#[get("/blades.bgs.services/api/dev/v1/recent-matches")]
pub async fn recent_matches(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    query: web::Query<RecentMatchesQuery>,
) -> Result<Json<Vec<RecentTicketView>>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let q = query.into_inner();
    let limit = q.limit.unwrap_or(25).min(100);
    Ok(Json(
        query_recent_matches(&app_state.db_pool, limit as i64, q.user_id).await,
    ))
}

// ---------------------------------------------------------------------------
// Per-player claim link: bind a device's anon `deviceId` to a Transfer'd
// character's user, and list recently-seen devices for the web claim UI. Both
// dev-token gated (same as import). The device_bindings table + the anon_log_in
// lookup are in migration 2026-06-08_add_device_bindings / authentification.rs.
// Raw SQL (sql_query) avoids a timestamp-typed diesel schema.
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BindDeviceRequest {
    pub device_id: String,
    pub user_id: Uuid,
    /// Every WireGuard peer IP the capture platform has allocated to the
    /// claimant, as the capture platform knows it. Optional on the wire, and
    /// the reason it is optional is deploy ordering — see `BIND_DEVICE_SQL`.
    #[serde(default)]
    pub own_wg_ips: Option<Vec<String>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BindDeviceResponse {
    pub device_id: String,
    pub user_id: Uuid,
}

/// Claim a device, but never TAKE one.
///
/// The guard is the `WHERE` on `DO UPDATE`. The upsert may create a row, adopt
/// an unclaimed one (`user_id IS NULL` — the state `anon_log_in` leaves a device
/// in the first time it is seen), or re-affirm one the same user already holds.
/// It may not move a binding that belongs to somebody else, and when it declines
/// it leaves that row exactly as it was.
///
/// This has to be ONE statement. A `SELECT` to check the owner followed by an
/// `UPDATE` is two round-trips with a gap in between, and two claims racing
/// through that gap is the bug again — so the check lives inside the write,
/// where the row is already locked. Postgres reports the decline as zero rows
/// affected, which is what `bind_device` turns into a 409.
///
/// `EXCLUDED.user_id` rather than a second `$2` so the claimant is named once;
/// the two are the same value.
///
/// WHAT THE FIRST FIX MISSED
///
/// The guard above only refuses to MOVE a binding. An UNCLAIMED row
/// (`user_id IS NULL`) it hands to whoever asks first — and that is a real
/// breach, not a theoretical one, because `anon_log_in` creates exactly that
/// row the first time it sees any device. A player launches the game, the row
/// appears unclaimed, and somebody else claims it before they do; their client
/// then logs into the claimant's account on next launch. Ten of seventy rows in
/// production got there this way, across nine victims, after the first fix
/// shipped.
///
/// The row carries the missing evidence. `source_wg_ip` (migration
/// 2026-06-21-000000-0000_device_bindings_wg_ip) is the WireGuard peer IP the
/// device was seen on, and the capture platform ALLOCATED that IP, so it knows
/// whose it is. This server does not — the allocation table lives in the
/// capture platform's SQLite, not here — so the claimant's own peer IPs arrive
/// as `$3` and the comparison happens where the row is locked.
///
/// The rule, in the `WHERE`:
///   - re-affirming a binding you already hold always works (`user_id =
///     EXCLUDED.user_id`), whatever `source_wg_ip` says. The transfer flow
///     re-binds every one of a user's peers on each import, so this runs
///     constantly, and refusing it would break imports without protecting
///     anyone — nothing is acquired.
///   - ACQUIRING an unclaimed row additionally requires that its
///     `source_wg_ip` is unrecorded, or is one of the claimant's own peer IPs.
///     A device last seen on somebody else's tunnel is refused.
///
/// `$3 IS NULL` — the caller sent no peer list at all — falls back to the old
/// rule. That is a deploy ramp, not a resting state: the arena server and the
/// capture platform's web container deploy independently and in either order,
/// so a fail-closed `$3` would 409 every claim and every auto-bind in the
/// window where this build is live and the web build is not. The web side
/// always sends the list (empty array when the claimant has no peers, which is
/// fail-closed: `= ANY('{}')` is false, so every attributable row is refused).
/// Tighten this to `NOT NULL` once both halves are in production.
pub(crate) const BIND_DEVICE_SQL: &str = "INSERT INTO device_bindings (device_id, user_id, bound_at, last_seen) \
     VALUES ($1, $2, now(), now()) \
     ON CONFLICT (device_id) DO UPDATE SET user_id = EXCLUDED.user_id, bound_at = now() \
     WHERE device_bindings.user_id = EXCLUDED.user_id \
        OR (device_bindings.user_id IS NULL \
            AND ($3::text[] IS NULL \
                 OR device_bindings.source_wg_ip IS NULL \
                 OR device_bindings.source_wg_ip = ANY($3::text[])))";

/// `POST /…/api/dev/v1/bind-device` — bind a device to a user (the per-player
/// claim link); after this the device's `auth/anon` logs in as that user.
///
/// Claiming an unbound device works, and re-claiming your own is idempotent.
/// Claiming a device that already belongs to a DIFFERENT user is refused with
/// `409 Conflict` and writes nothing — and so is claiming an UNBOUND device
/// last seen on a WireGuard peer IP that is not the claimant's. See
/// `BIND_DEVICE_SQL`.
///
/// Why refusing matters: `device_id` is the WireGuard peer IP, and `anon_log_in`
/// (authentification.rs) resolves a device to its bound user. Moving somebody
/// else's binding therefore does not merely mislabel a row — it re-points their
/// game client at the claimant's account on its next launch.
/// Turn a failure of `BIND_DEVICE_SQL` into an HTTP envelope — and say what it
/// WAS first.
///
/// The previous `.map_err(|_| …500…)` discarded the error object entirely. Nine
/// production 500s in one evening (and more across the two days before) left no
/// message, no constraint name and no offending key anywhere in this server's
/// log; the only record of the cause was Postgres's own log inside the
/// `arena-db` container, which nobody reads. Whatever else this function does,
/// it must not fail silently again.
///
/// The classification that matters is `ForeignKeyViolation`.
/// `device_bindings.user_id` references `users(id)`, so a claim naming a user
/// this server has never heard of is rejected by the DATABASE, not by the
/// guard — and that is a bad request, not a server fault. It gets `404` so the
/// caller can tell "you named a user that does not exist" apart from "we
/// broke", and so it stops paging as a 5xx.
///
/// On SQLSTATE: diesel 2.3's `DatabaseErrorInformation` does not expose the raw
/// five-character code. `DatabaseErrorKind` is diesel's own classification OF
/// that code and is logged in its place; `details()` carries Postgres's DETAIL
/// line, which for this constraint names the offending key —
/// `Key (user_id)=(…) is not present in table "users"`. That is precisely the
/// diagnostic that was missing.
pub(crate) fn map_bind_device_error(e: &diesel::result::Error) -> BladeApiError {
    use diesel::result::{DatabaseErrorKind, Error as DieselError};

    if let DieselError::DatabaseError(kind, info) = e {
        // Logged for EVERY database rejection, classified or not: the
        // unclassified ones are exactly the ones we would next be blind to.
        warn!(
            "bind-device: database rejected the bind: kind={:?} message={:?} detail={:?} table={:?} constraint={:?}",
            kind,
            info.message(),
            info.details(),
            info.table_name(),
            info.constraint_name(),
        );
        if matches!(kind, DatabaseErrorKind::ForeignKeyViolation) {
            return BladeApiError::new(
                StatusCode::NOT_FOUND,
                IMPORT_SERVICE_ID,
                BIND_DEVICE_NO_SUCH_USER,
            );
        }
    } else {
        warn!("bind-device: the bind statement failed: {e}");
    }

    BladeApiError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        IMPORT_SERVICE_ID,
        BIND_DEVICE_DB_FAILED,
    )
}

#[post("/blades.bgs.services/api/dev/v1/bind-device")]
pub async fn bind_device(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    body: web::Json<BindDeviceRequest>,
) -> Result<Json<BindDeviceResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let body = body.into_inner();
    // Was `.unwrap()`. A pool that cannot hand out a connection is a real
    // operational state — restarting database, exhausted pool — and panicking
    // on it kills the worker instead of answering the request.
    let mut conn = app_state.db_pool.get().await.map_err(|e| {
        log::error!("bind-device: could not acquire a database connection: {e}");
        BladeApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            IMPORT_SERVICE_ID,
            BIND_DEVICE_NO_CONNECTION,
        )
    })?;
    let affected = diesel::sql_query(BIND_DEVICE_SQL)
        .bind::<diesel::sql_types::Text, _>(body.device_id.clone())
        .bind::<diesel::sql_types::Uuid, _>(body.user_id)
        .bind::<diesel::sql_types::Nullable<diesel::sql_types::Array<diesel::sql_types::Text>>, _>(
            body.own_wg_ips.clone(),
        )
        .execute(&mut conn)
        .await
        .map_err(|e| map_bind_device_error(&e))?;

    if affected == 0 {
        // Either the row is held by another user, or it is unclaimed but was
        // seen on a peer IP that is not the claimant's. Nothing was written.
        // Logged because a refusal is a security-relevant event and, until
        // now, an indistinguishable one: 409s and 500s looked identical in the
        // access log and neither said who or what.
        warn!(
            "bind-device: guard declined the claim of {} by {} (nothing written)",
            crate::log_redact::device_for_log(&body.device_id),
            body.user_id
        );
        return Err(BladeApiError::new(
            StatusCode::CONFLICT,
            IMPORT_SERVICE_ID,
            BIND_DEVICE_REFUSED,
        ));
    }

    Ok(Json(BindDeviceResponse {
        device_id: body.device_id,
        user_id: body.user_id,
    }))
}

/// Re-point an ADDRESS-KEYED binding at the address's new holder.
///
/// This is the one write that may do what `BIND_DEVICE_SQL` exists to refuse,
/// and it needs to, for a reason that guard cannot see.
///
/// THE BUG (report #89)
///
/// `device_id` for a WireGuard device IS the peer address, and the capture
/// platform recycles addresses: when a peer is removed, its 10.99.0.x goes back
/// in the pool and is later handed to somebody else. The platform already tells
/// us about the new owner — `autoBindNewbladesDevice` calls `bind-device` the
/// moment it allocates — but that call goes through the guard, which sees a row
/// held by a DIFFERENT user and correctly refuses. The web app logged a warning
/// and carried on. So the row kept pointing at the PREVIOUS holder, and
/// `anon_log_in` resolved the new player's device to the old player's account:
/// they launched the game and were someone else. Twenty-three of the bindings in
/// production are in that state.
///
/// WHY THIS IS NOT A HOLE IN THE GUARD
///
/// The guard protects against a PLAYER taking a device that is not theirs. This
/// route is not reachable by a player: it is `check_import_token`-gated, so only
/// the capture platform can call it, and the platform is the authority on who
/// holds an address — it is the thing that allocated it. `bind-device` had to
/// ask "is this IP in the claimant's list?" precisely because it could not know;
/// here the caller is the allocator, and the answer is by definition yes.
///
/// The authority is therefore SCOPED TO WHAT THE PLATFORM ALLOCATES. Addresses
/// are allocated; install hashes are not — a hash-keyed row identifies a
/// physical install the platform never handed out and has no standing to
/// reassign. So a non-address `device_id` is refused, and that refusal is the
/// containment: even with the token, this route cannot take a hash-keyed device
/// from anyone. Do not relax it into "any device id" for convenience.
///
/// `source_wg_ip` is deliberately left as it is. For an address-keyed row it
/// equals the device id, and that address now belongs to the new holder, so the
/// existing value is already correct — clearing it would make the row read as
/// "seen on no tunnel", which `BIND_DEVICE_SQL` treats as PERMISSIVE and would
/// hand the row to the next claimant who asks.
pub(crate) const REASSIGN_DEVICE_SQL: &str = "INSERT INTO device_bindings (device_id, user_id, bound_at, last_seen) \
     VALUES ($1, $2, now(), now()) \
     ON CONFLICT (device_id) DO UPDATE SET user_id = EXCLUDED.user_id, bound_at = now()";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReassignDeviceRequest {
    /// Must be an IPv4 address. See `REASSIGN_DEVICE_SQL`.
    pub device_id: String,
    pub user_id: Uuid,
}

/// `POST /…/api/dev/v1/reassign-device` — the capture platform asserting that a
/// recycled peer address now belongs to a different player. See
/// `REASSIGN_DEVICE_SQL` for why this may override a binding and why it is
/// restricted to address-keyed rows.
#[post("/blades.bgs.services/api/dev/v1/reassign-device")]
pub async fn reassign_device(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    body: web::Json<ReassignDeviceRequest>,
) -> Result<Json<BindDeviceResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let body = body.into_inner();

    // The containment check, before any database work: an install hash is not
    // something the platform allocated, so it is not something this route may
    // move. Parsed, not pattern-matched — "10.99.0.250" is an address and
    // "10.99.0.250.evil" is not, and a regex would have to be right about that.
    if body.device_id.parse::<std::net::Ipv4Addr>().is_err() {
        warn!(
            "reassign-device: refusing {} — not an IPv4 address, so not an address this platform allocated",
            crate::log_redact::device_for_log(&body.device_id)
        );
        return Err(BladeApiError::new(
            StatusCode::FORBIDDEN,
            IMPORT_SERVICE_ID,
            REASSIGN_NOT_AN_ADDRESS,
        ));
    }

    let mut conn = app_state.db_pool.get().await.map_err(|e| {
        log::error!("reassign-device: could not acquire a database connection: {e}");
        BladeApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            IMPORT_SERVICE_ID,
            BIND_DEVICE_NO_CONNECTION,
        )
    })?;

    let affected = diesel::sql_query(REASSIGN_DEVICE_SQL)
        .bind::<diesel::sql_types::Text, _>(body.device_id.clone())
        .bind::<diesel::sql_types::Uuid, _>(body.user_id)
        .execute(&mut conn)
        .await
        .map_err(|e| map_bind_device_error(&e))?;

    // Logged at INFO on the success path too. A reassignment moves an account
    // binding, and the only reason nobody noticed the original bug for weeks is
    // that nothing said out loud which device pointed where.
    if affected == 0 {
        warn!(
            "reassign-device: wrote nothing for {:?} -> {} (unexpected: this statement has no WHERE)",
            body.device_id, body.user_id
        );
        return Err(BladeApiError::new(
            StatusCode::CONFLICT,
            IMPORT_SERVICE_ID,
            BIND_DEVICE_REFUSED,
        ));
    }
    log::info!(
        "reassign-device: {} now resolves to {}",
        body.device_id,
        body.user_id
    );

    Ok(Json(BindDeviceResponse {
        device_id: body.device_id,
        user_id: body.user_id,
    }))
}

/// One recently-seen device, for the claim UI (most-recent first).
#[derive(Serialize, diesel::QueryableByName)]
#[serde(rename_all = "camelCase")]
pub struct RecentDevice {
    #[diesel(sql_type = diesel::sql_types::Text)]
    pub device_id: String,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
    pub user_id: Option<Uuid>,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    pub platform: Option<String>,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    pub age_seconds: i64,
    /// The WireGuard peer IP this device was last seen on, or NULL if it was
    /// never seen over a tunnel we recorded.
    ///
    /// This server cannot say anything about who that IP belongs to — the
    /// allocation table is the capture platform's. Returning it is what lets
    /// the capture platform decide, and it is only ever returned for rows the
    /// caller may already act on (unclaimed, or already theirs), so it
    /// discloses no third party's tunnel.
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    pub source_wg_ip: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecentDevicesQuery {
    /// The arena user asking. Devices already bound to somebody ELSE are not
    /// theirs to see, so the answer is scoped to this id.
    #[serde(default)]
    user_id: Option<Uuid>,
}

/// The claim list, scoped to what the caller may act on.
///
/// A device already bound to another player is neither claimable (see
/// `BIND_DEVICE_SQL`) nor any of the caller's business, so it is not returned at
/// all. Filtering in the query rather than at the caller means the other
/// player's `user_id` never crosses the wire, which matters because the web app
/// forwards this list to a browser.
///
/// Two rows qualify:
///   - `user_id IS NULL` — unclaimed, so claimable by anyone. This is the whole
///     legitimate flow: launch the game, then claim the device you just
///     launched, which nobody owns yet. Dropping these would leave the feature
///     with nothing to show.
///   - `user_id = $1` — already the caller's, shown so the UI can say "yours".
///
/// `$1` is `NULL` when the caller sends no `userId`. `user_id = NULL` is never
/// true in SQL, so that case degrades to unclaimed-only: still useful, still
/// leaks nothing. Fail-closed on purpose — an older web build that has not
/// learned to send `userId` yet loses the "yours" rows, not its privacy.
/// `source_wg_ip` rides along because "unclaimed" is not the same as
/// "unowned". An unclaimed row created by `anon_log_in` still records the
/// tunnel the device was seen on, and that tunnel was allocated by the capture
/// platform to somebody. Only the capture platform can make that judgement, so
/// the column has to reach it — without it, its claim rule can only ever say
/// "nobody has claimed this yet", which is precisely the hole this closes.
pub(crate) const RECENT_DEVICES_SQL: &str = "SELECT device_id, user_id, platform, \
     CAST(EXTRACT(epoch FROM (now() - last_seen)) AS BIGINT) AS age_seconds, \
     source_wg_ip \
     FROM device_bindings \
     WHERE user_id IS NULL OR user_id = $1 \
     ORDER BY last_seen DESC LIMIT 50";

/// `GET /…/api/dev/v1/recent-devices?userId=<uuid>` — the devices this player
/// may claim: unclaimed ones, plus the ones already theirs. Never another
/// player's. See `RECENT_DEVICES_SQL`.
#[get("/blades.bgs.services/api/dev/v1/recent-devices")]
pub async fn recent_devices(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    query: web::Query<RecentDevicesQuery>,
) -> Result<Json<Vec<RecentDevice>>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let mut conn = app_state.db_pool.get().await.unwrap();
    let rows = diesel::sql_query(RECENT_DEVICES_SQL)
        .bind::<diesel::sql_types::Nullable<diesel::sql_types::Uuid>, _>(query.into_inner().user_id)
        .get_results::<RecentDevice>(&mut conn)
        .await
        .map_err(|_| {
            BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 11)
        })?;
    Ok(Json(rows))
}

// ------------------------------------------------------ account credentials

/// `POST /…/api/dev/v1/arena-credentials` — set (or replace) a player's login.
///
/// Called by the web app when a player sets a username and password on their
/// profile. The web app is the only thing that knows WHO is asking; this route
/// only turns "this arena user" into a credential row.
///
/// Replacing is deliberate. A player who forgets their password changes it from
/// the profile they are already signed into, so there is no reset flow to build
/// and no way for this endpoint to take over an account whose user id the
/// caller was not already given.
#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SetCredentialRequest {
    pub user_id: Uuid,
    pub username: String,
    pub password: String,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SetCredentialResponse {
    pub username: String,
    pub user_id: Uuid,
    /// True when this replaced an existing login rather than creating one.
    pub replaced: bool,
}

#[post("/blades.bgs.services/api/dev/v1/arena-credentials")]
pub async fn set_arena_credential(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    body: web::Json<SetCredentialRequest>,
) -> Result<Json<SetCredentialResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let body = body.into_inner();

    if !credentials::username_is_valid(&body.username) {
        return Err(BladeApiError::new(
            StatusCode::BAD_REQUEST,
            IMPORT_SERVICE_ID,
            40,
        ));
    }
    // The same ceiling the login applies, so no login can be SET that the
    // sign-in routes would then refuse.
    if body.password.chars().count() < credentials::MIN_PASSWORD_LEN
        || body.password.len() > credentials::MAX_PASSWORD_BYTES
    {
        return Err(BladeApiError::new(
            StatusCode::BAD_REQUEST,
            IMPORT_SERVICE_ID,
            41,
        ));
    }
    let username = credentials::normalise_username(&body.username);
    let Some(hash) = credentials::hash_password_off_the_async_workers(body.password.clone()).await
    else {
        log::error!("arena-credentials: the hashing task did not complete");
        return Err(BladeApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            IMPORT_SERVICE_ID,
            47,
        ));
    };

    let mut conn = app_state.db_pool.get().await.unwrap();
    use crate::schema::arena_credentials::dsl as c;

    // The credential's user_id is a foreign key into `users`. Check it here so
    // an unknown id is a 404 that says so, instead of the 500 the constraint
    // violation used to produce — which told the caller nothing and read as
    // "the arena server is broken" rather than "that account does not exist".
    {
        use crate::schema::users::dsl as u;
        let exists: i64 = u::users
            .filter(u::id.eq(body.user_id))
            .count()
            .get_result(&mut conn)
            .await
            .unwrap_or(0);
        if exists == 0 {
            return Err(BladeApiError::new(
                StatusCode::NOT_FOUND,
                IMPORT_SERVICE_ID,
                46,
            ));
        }
    }

    // Is this username already someone ELSE's? Checked explicitly so the answer
    // is "that name is taken" rather than a bare 500 out of the primary key.
    let existing_owner: Option<Uuid> = c::arena_credentials
        .filter(c::username.eq(&username))
        .select(c::user_id)
        .first(&mut conn)
        .await
        .optional()
        .unwrap_or(None);
    if matches!(existing_owner, Some(owner) if owner != body.user_id) {
        return Err(BladeApiError::new(
            StatusCode::CONFLICT,
            IMPORT_SERVICE_ID,
            42,
        ));
    }

    // One login per account: drop whatever this user had, then insert. That
    // order means changing your username does not leave the old one squatting.
    let replaced = diesel::delete(c::arena_credentials.filter(c::user_id.eq(body.user_id)))
        .execute(&mut conn)
        .await
        .map_err(|e| {
            warn!("credential replace failed: {e}");
            BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 43)
        })?
        > 0;

    diesel::insert_into(c::arena_credentials)
        .values((
            c::username.eq(&username),
            c::user_id.eq(body.user_id),
            c::password_hash.eq(&hash),
        ))
        .execute(&mut conn)
        .await
        .map_err(|e| {
            // Never log the password or the hash.
            warn!("credential insert failed for user {}: {e}", body.user_id);
            BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 44)
        })?;

    Ok(Json(SetCredentialResponse {
        username,
        user_id: body.user_id,
        replaced,
    }))
}

/// `GET /…/api/dev/v1/arena-credentials?user_id=…` — does this account have a
/// login, and under what name?
///
/// Read-only and deliberately thin: it answers the username, never anything
/// derived from the password. The profile page needs it so it can say "change
/// your login" instead of "set one" — and so a player who forgot which name
/// they picked can look it up instead of quietly creating a second account.
#[derive(Deserialize, Debug)]
pub struct CredentialQuery {
    pub user_id: Uuid,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct CredentialLookupResponse {
    /// `None` when this account has no login yet.
    pub username: Option<String>,
}

#[get("/blades.bgs.services/api/dev/v1/arena-credentials")]
pub async fn get_arena_credential(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    query: web::Query<CredentialQuery>,
) -> Result<Json<CredentialLookupResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let mut conn = app_state.db_pool.get().await.unwrap();
    use crate::schema::arena_credentials::dsl as c;
    let username: Option<String> = c::arena_credentials
        .filter(c::user_id.eq(query.into_inner().user_id))
        .select(c::username)
        .first(&mut conn)
        .await
        .optional()
        .map_err(|e| {
            warn!("credential lookup failed: {e}");
            BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 45)
        })?;
    Ok(Json(CredentialLookupResponse { username }))
}

// ------------------------------------------------- seasons as data (web UI)

/// `POST /…/api/dev/v1/arena-seasons` — open a season.
#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct CreateSeasonRequest {
    pub name: String,
    /// Unix seconds. Absent = 00:00 UTC on the next 1st (or now, with
    /// `activate`) — board 23: a season is exactly one calendar month.
    #[serde(default)]
    pub starts_at: Option<i64>,
    /// Unix seconds. Absent = 00:00 UTC on the 1st after the start.
    #[serde(default)]
    pub ends_at: Option<i64>,
    /// Make it the live season immediately. Defaults to false: creating and
    /// STARTING are separate so a season can be prepared and announced before
    /// anyone's counters are affected.
    #[serde(default)]
    pub activate: bool,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SeasonListResponse {
    pub seasons: Vec<season_store::SeasonRow>,
    /// The live one, if any. There can only be one — the database enforces it.
    pub active_id: Option<Uuid>,
}

/// `GET /…/api/dev/v1/arena-seasons` — every season, newest first.
#[get("/blades.bgs.services/api/dev/v1/arena-seasons")]
pub async fn list_arena_seasons(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
) -> Result<Json<SeasonListResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let mut conn = app_state.db_pool.get().await.unwrap();
    use crate::schema::arena_seasons::dsl as s;
    let seasons: Vec<season_store::SeasonRow> = s::arena_seasons
        .select(season_store::SeasonRow::as_select())
        .order(s::number.desc())
        .load(&mut conn)
        .await
        .map_err(|e| {
            warn!("season list failed: {e}");
            BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 20)
        })?;
    let active_id = seasons.iter().find(|x| x.status == "active").map(|x| x.id);
    Ok(Json(SeasonListResponse { seasons, active_id }))
}

/// `POST /…/api/dev/v1/arena-seasons` — create (and optionally start) a season.
///
/// The season id is minted here rather than taken from the caller. It becomes
/// the key in every character's `pvpSeasonHistory` forever, so letting a UI
/// choose it invites a collision with one of the 61 retail season ids that
/// transferred characters already carry.
#[post("/blades.bgs.services/api/dev/v1/arena-seasons")]
pub async fn create_arena_season(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    body: web::Json<CreateSeasonRequest>,
) -> Result<Json<season_store::SeasonRow>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let body = body.into_inner();
    let name = body.name.trim().to_string();
    if name.is_empty() {
        return Err(BladeApiError::new(
            StatusCode::BAD_REQUEST,
            IMPORT_SERVICE_ID,
            21,
        ));
    }
    // Board 23: seasons are calendar months, 00:00 UTC on the 1st to the next 1st.
    let (starts_at, ends_at) = crate::arena::season_rollover::default_window(
        body.starts_at,
        body.ends_at,
        body.activate,
        arena_season::now_unix(),
    );
    if ends_at <= starts_at {
        return Err(BladeApiError::new(
            StatusCode::BAD_REQUEST,
            IMPORT_SERVICE_ID,
            22,
        ));
    }

    let mut conn = app_state.db_pool.get().await.unwrap();
    use crate::schema::arena_seasons::dsl as s;

    // Numbering is ours, not retail's — it is only ever shown as
    // "Season {0}" — so derive it rather than making a UI invent one.
    let highest: Option<i32> = s::arena_seasons
        .select(diesel::dsl::max(s::number))
        .first(&mut conn)
        .await
        .unwrap_or(None);

    let row = season_store::NewSeason {
        id: Uuid::new_v4(),
        number: highest.unwrap_or(0) + 1,
        name,
        starts_at,
        ends_at,
        status: if body.activate { "active" } else { "scheduled" }.into(),
        scoring: "shipped".into(),
        reset_rule: "hard_reset".into(),
    };

    let created: season_store::SeasonRow = diesel::insert_into(s::arena_seasons)
        .values(&row)
        .returning(season_store::SeasonRow::as_returning())
        .get_result(&mut conn)
        .await
        .map_err(|e| {
            // The partial unique index on status='active' is what rejects a
            // second live season, so this is the expected failure for
            // "activate while one is already running" — not a server fault.
            warn!("season create failed: {e}");
            BladeApiError::new(StatusCode::CONFLICT, IMPORT_SERVICE_ID, 23)
        })?;
    Ok(Json(created))
}

/// `POST /…/api/dev/v1/arena-seasons/{id}/end` request. **Dry run by default.**
#[derive(Deserialize, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct EndSeasonRequest {
    /// Write. Absent or false = report what would happen and change nothing.
    #[serde(default)]
    pub apply: bool,
    /// Open this season immediately afterwards, so the ladder is never closed
    /// with nothing to play for. Absent = leave no season active.
    #[serde(default)]
    pub next_season_id: Option<Uuid>,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct EndSeasonResponse {
    pub applied: bool,
    pub season_id: Uuid,
    pub season_name: String,
    /// Characters that scored at all — the size of the frozen ladder.
    pub ranked_characters: usize,
    pub ranked_guilds: usize,
    pub awards: usize,
    pub top_trophies: i64,
    /// Only set when a next season was opened.
    pub next_season_id: Option<Uuid>,
    pub characters_rolled: usize,
    /// Of those, how many had their arena avatar cleared (owner decision d222).
    pub avatars_cleared: usize,
    /// Players on the season's h2h Elo board (top 100) — the ones the `rank`
    /// awards went to (board 23).
    pub h2h_ranked: usize,
    /// Set when the close created the next season itself (automatic monthly
    /// switch with nothing scheduled).
    pub next_season_created: Option<String>,
}

/// `POST /…/api/dev/v1/arena-seasons/{id}/end` — close a season.
///
/// Freezes the ladder, records awards, then rolls every character into the next
/// season (which zeroes their cups and therefore the top-100). That order is
/// load-bearing: the live standings live on the character and the roll zeroes
/// them, so a snapshot taken afterwards would record all zeros.
///
/// The applied close is one database transaction. A failure at any point leaves
/// the season active, its ladder/awards absent, and every character untouched;
/// the operator can safely retry the same request instead of repairing a
/// half-ended season by hand.
/// `POST /…/api/dev/v1/arena-seasons/{id}/start` — make a scheduled season live
/// and put every player back to zero cups.
///
/// WHY THIS EXISTS: a season created from the console was `scheduled` and had NO
/// WAY TO BECOME ACTIVE. Creating deliberately does not activate (a season gets
/// announced before anyone's counters move), but I never built the other half,
/// so the first season anyone made sat scheduled for ever and nobody's cups
/// reset. The owner's report was exactly that: "I started a season, but people
/// still have cups."
///
/// Starting resets, and that is the point rather than a side effect — a season
/// beginning IS everyone starting level. Ending a season freezes the ladder and
/// records awards; for the FIRST season there is no previous one to end, so
/// without a reset here cups could never be zeroed at all.
///
/// Dry run by default, like `end`: this rewrites every character on the server.
#[derive(Deserialize, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct StartSeasonRequest {
    #[serde(default)]
    pub apply: bool,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct StartSeasonResponse {
    pub applied: bool,
    pub season_name: String,
    pub season_number: i32,
    /// Characters whose cups this reset (or would reset).
    pub characters_reset: usize,
    /// Characters already on this season — untouched.
    pub characters_already_current: usize,
    /// Characters whose stored JSON would not parse. Never silently zero: a
    /// character we cannot read is one we must not rewrite.
    pub characters_unreadable: usize,
    /// Of the characters reset, how many had their arena avatar cleared so the
    /// lobby picker reopens (owner decision d222).
    pub avatars_cleared: usize,
}

#[post("/blades.bgs.services/api/dev/v1/arena-seasons/{season_id}/start")]
pub async fn start_arena_season(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
    body: Option<web::Json<StartSeasonRequest>>,
) -> Result<Json<StartSeasonResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let body = body.map(|b| b.into_inner()).unwrap_or_default();
    let season_id = path.into_inner();
    let mut conn = app_state.db_pool.get().await.unwrap();
    use crate::schema::arena_seasons::dsl as s;

    let season: season_store::SeasonRow = s::arena_seasons
        .filter(s::id.eq(season_id))
        .select(season_store::SeasonRow::as_select())
        .first(&mut conn)
        .await
        .map_err(|_| BladeApiError::new(StatusCode::NOT_FOUND, IMPORT_SERVICE_ID, 50))?;

    if season.status == "ended" {
        return Err(BladeApiError::new(
            StatusCode::CONFLICT,
            IMPORT_SERVICE_ID,
            51,
        ));
    }

    // One live season at a time. The partial unique index enforces it in the
    // database too, but a 409 that says so beats a constraint violation.
    let already: Option<Uuid> = s::arena_seasons
        .filter(s::status.eq("active"))
        .filter(s::id.ne(season_id))
        .select(s::id)
        .first(&mut conn)
        .await
        .optional()
        .unwrap_or(None);
    if already.is_some() {
        return Err(BladeApiError::new(
            StatusCode::CONFLICT,
            IMPORT_SERVICE_ID,
            52,
        ));
    }

    let cfg = season.config();
    let mut resp = StartSeasonResponse {
        applied: body.apply,
        season_name: season.name.clone(),
        season_number: season.number,
        characters_reset: 0,
        characters_already_current: 0,
        characters_unreadable: 0,
        avatars_cleared: 0,
    };

    // ONE TRANSACTION for the whole apply: every character's reset plus the
    // status flip. Without it, a failure on character 4,000 of 9,000 left the
    // first 4,000 at zero cups, the rest untouched, and the season still
    // 'scheduled' — half a reset ladder with nothing live. A re-run does resume
    // (roll_character_into reports reset:false for already-current characters),
    // but the intermediate state is an inconsistency players can see.
    //
    // Rows are updated one at a time INSIDE the transaction rather than
    // buffered and applied after: the character column averages ~96 kB, so
    // holding 9,000 of them would be most of a gigabyte.
    //
    // The dry run is wrapped too. It writes nothing, so a read-only transaction
    // costs nothing, and it keeps ONE code path instead of two copies of this
    // loop — which is how the two would drift apart.
    let resp = conn
        .transaction(|mut conn| {
            async move {
                for limit_sql in [
                    "SET LOCAL lock_timeout = '1s'",
                    "SET LOCAL statement_timeout = '10s'",
                    "SET LOCAL work_mem = '1MB'",
                    "SET LOCAL temp_file_limit = '4MB'",
                ] {
                    diesel::sql_query(limit_sql)
                        .execute(&mut conn)
                        .await
                        .map_err(|e| {
                            warn!("season start: could not set transaction limits: {e}");
                            BladeApiError::new(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                IMPORT_SERVICE_ID,
                                57,
                            )
                        })?;
                }

                // Same query shape the end/rollover path uses, so both walk the character
                // table identically. It runs inside the bounded transaction: character
                // JSON is the largest season-lifecycle read on the box.
                let rows: Vec<SeasonRolloverRow> =
                    diesel::sql_query("SELECT id, character FROM characters ORDER BY id")
                        .get_results(&mut conn)
                        .await
                        .map_err(|e| {
                            warn!("season start: could not read characters: {e}");
                            BladeApiError::new(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                IMPORT_SERVICE_ID,
                                53,
                            )
                        })?;

                for row in rows {
                    let mut ch: CompleteCharacter =
                        match serde_json::from_value(row.character.clone()) {
                            Ok(c) => c,
                            Err(e) => {
                                warn!(
                                    "season start: character {} does not deserialize: {e}",
                                    row.id
                                );
                                resp.characters_unreadable += 1;
                                continue;
                            }
                        };
                    let outcome = arena_season::roll_character_into(&mut ch, &cfg);
                    if !outcome.reset {
                        resp.characters_already_current += 1;
                        continue;
                    }
                    resp.characters_reset += 1;
                    if outcome.avatar_cleared {
                        resp.avatars_cleared += 1;
                    }
                    if !body.apply {
                        continue;
                    }
                    let updated = serde_json::to_value(&ch).map_err(|e| {
                        warn!("season start: character {} does not serialize: {e}", row.id);
                        BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 54)
                    })?;
                    diesel::sql_query(SEASON_CHARACTER_UPDATE_SQL)
                        .bind::<diesel::sql_types::Jsonb, _>(updated)
                        .bind::<diesel::sql_types::Uuid, _>(row.id)
                        .execute(&mut conn)
                        .await
                        .map_err(|_| {
                            BladeApiError::new(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                IMPORT_SERVICE_ID,
                                55,
                            )
                        })?;
                }

                if body.apply {
                    diesel::update(s::arena_seasons.filter(s::id.eq(season_id)))
                        .set((
                            s::status.eq("active"),
                            s::starts_at.eq(activated_starts_at(
                                season.starts_at,
                                arena_season::now_unix(),
                            )),
                        ))
                        .execute(&mut conn)
                        .await
                        .map_err(|_| {
                            BladeApiError::new(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                IMPORT_SERVICE_ID,
                                56,
                            )
                        })?;
                    log::info!(
                        "season start: '{}' (#{}) is live — {} character(s) reset to zero cups, {} avatar(s) cleared for a fresh pick",
                        resp.season_name,
                        resp.season_number,
                        resp.characters_reset,
                        resp.avatars_cleared
                    );
                }

                Ok::<_, BladeApiError>(resp)
            }
            .scope_boxed()
        })
        .await?;

    Ok(Json(resp))
}

#[post("/blades.bgs.services/api/dev/v1/arena-seasons/{season_id}/end")]
pub async fn end_arena_season(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
    body: Option<web::Json<EndSeasonRequest>>,
) -> Result<Json<EndSeasonResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let body = body.map(|b| b.into_inner()).unwrap_or_default();
    let season_id = path.into_inner();
    let mut conn = app_state.db_pool.get().await.unwrap();
    use crate::schema::arena_seasons::dsl as s;

    let season: season_store::SeasonRow = s::arena_seasons
        .filter(s::id.eq(season_id))
        .select(season_store::SeasonRow::as_select())
        .first(&mut conn)
        .await
        .map_err(|_| BladeApiError::new(StatusCode::NOT_FOUND, IMPORT_SERVICE_ID, 24))?;

    // ONLY AN ACTIVE SEASON CAN BE ENDED. `start_arena_season` guards its own
    // status; this had no guard at all, so a SCHEDULED season could be ended:
    // with season 1 live and season 2 merely scheduled, ending season 2 froze
    // standings against it, recorded its awards, rolled every character and
    // zeroed everyone's cups IN THE MIDDLE of season 1 — and burned the
    // scheduled season permanently. Ending an already-ended one would re-freeze
    // and re-award over a closed ladder.
    //
    // The console gates its buttons too, but a gate that lives only in a web
    // route is one refactor away from being bypassed, and this operation cannot
    // be undone.
    if season.status != "active" {
        warn!(
            "season end refused: {season_id} is '{}', not 'active'",
            season.status
        );
        return Err(BladeApiError::new(
            StatusCode::CONFLICT,
            IMPORT_SERVICE_ID,
            24,
        ));
    }

    // Strict: a close must not pay by a silently defaulted minimum.
    let h2h_min_games = ranking::load_strict(&app_state.db_pool)
        .await
        .map_err(|e| {
            warn!("season end: ranking config did not load: {e}");
            BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 25)
        })?
        .config
        .h2h_rating
        .min_games_listed as i32;
    let standings = season_store::freeze_standings(&mut conn, &season)
        .await
        .map_err(|e| {
            warn!("season end: could not freeze standings: {e}");
            BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 25)
        })?;
    let guilds = season_store::guild_standings_from(season_id, &standings);
    let h2h = season_store::h2h_placings(&mut conn, season_id, h2h_min_games)
        .await
        .map_err(|e| {
            warn!("season end: could not read the h2h board: {e}");
            BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 25)
        })?;
    let awards = season_store::awards_from(season_id, &standings, &guilds, &h2h);

    // Validate the hand-off during the dry run as well. Previously the preview
    // could approve a missing or already-used next season, then the apply click
    // failed only after the operator had confirmed the numbers.
    let requested_next = body.next_season_id;
    if let Some(next_id) = requested_next {
        let next: season_store::SeasonRow = s::arena_seasons
            .filter(s::id.eq(next_id))
            .select(season_store::SeasonRow::as_select())
            .first(&mut conn)
            .await
            .map_err(|_| BladeApiError::new(StatusCode::BAD_REQUEST, IMPORT_SERVICE_ID, 30))?;
        if next.id == season_id || next.status != "scheduled" {
            return Err(BladeApiError::new(
                StatusCode::CONFLICT,
                IMPORT_SERVICE_ID,
                34,
            ));
        }
    }

    if !body.apply {
        return Ok(Json(EndSeasonResponse {
            applied: false,
            season_id,
            season_name: season.name.clone(),
            ranked_characters: standings.len(),
            ranked_guilds: guilds.len(),
            awards: awards.len(),
            // `.first()` here would resolve to diesel's FirstDsl, not Vec::first,
            // because the diesel prelude is in scope. `.get(0)` is unambiguous.
            top_trophies: standings.get(0).map(|x| x.trophies).unwrap_or(0),
            // On a dry run this says which hand-off was validated.
            next_season_id: requested_next,
            characters_rolled: 0,
            avatars_cleared: 0,
            h2h_ranked: h2h.len(),
            next_season_created: None,
        }));
    }

    let next = match requested_next {
        Some(id) => NextSeason::Existing(id),
        None => NextSeason::Nothing,
    };
    let resp = close_season(&mut conn, season_id, next, h2h_min_games).await?;
    Ok(Json(resp))
}

/// What a close opens afterwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NextSeason {
    /// Leave no season active ("end" and "open the next" as two decisions).
    Nothing,
    /// Activate this `scheduled` season atomically with the close.
    Existing(Uuid),
    /// The automatic monthly switch (board 23): refuse unless
    /// [`season_rollover::may_auto_close`] allows it at `now`, then activate a due
    /// scheduled season or create one for the calendar month that is starting.
    /// `now` = `None` is the database's `now()` (production); tests pass a time.
    AutoMonthly { now: Option<i64> },
}

/// `now` for the monthly switch: the override, or the database's clock — not the
/// container's, which can drift from the one the match results are stamped with.
async fn switch_now(conn: &mut AsyncPgConnection, now: Option<i64>) -> Result<i64, BladeApiError> {
    #[derive(diesel::QueryableByName)]
    struct Now {
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        now: i64,
    }
    if let Some(t) = now {
        return Ok(t);
    }
    let row: Now = diesel::sql_query("SELECT EXTRACT(EPOCH FROM now())::bigint AS now")
        .get_result(conn)
        .await?;
    Ok(row.now)
}

/// One automatic-switch check: if the active season is [`season_rollover::
/// GRACE_SECS`] past its `ends_at`, close it and open the next month's season.
/// `Ok(None)` = nothing due. `now` = `None` uses the database clock.
///
/// A due season the switch may not close (off a month boundary, or shorter than
/// a week) is an `Err`, so the task logs it loudly and backs off; nothing is
/// written. The close re-checks everything under its row lock.
pub async fn auto_rollover_tick(
    conn: &mut AsyncPgConnection,
    now: Option<i64>,
    h2h_min_games: i32,
) -> Result<Option<EndSeasonResponse>, BladeApiError> {
    use crate::arena::season_rollover::GRACE_SECS;
    use crate::schema::arena_seasons::dsl as s;
    let now_v = switch_now(conn, now).await?;
    let due: Option<season_store::SeasonRow> = s::arena_seasons
        .filter(s::status.eq("active"))
        .filter(s::ends_at.le(now_v - GRACE_SECS))
        .select(season_store::SeasonRow::as_select())
        .first(conn)
        .await
        .optional()?;
    let Some(season) = due else {
        return Ok(None);
    };
    log::info!(
        "arena season auto-rollover: '{}' (#{}, {}) reached its end {} (now {now_v}); closing",
        season.name, season.number, season.id, season.ends_at
    );
    close_season(conn, season.id, NextSeason::AutoMonthly { now }, h2h_min_games)
        .await
        .map(Some)
}

/// Close an active season: freeze the cups ladder, record awards (`rank` from the
/// h2h Elo board, board 23), reset guild trophies, mark it ended, and optionally
/// roll every character into the next season and activate it.
///
/// One database transaction. A failure at any point leaves the season active,
/// its ladder/awards absent, and every character untouched; retrying is safe.
/// Used by the console's end button and by the automatic monthly switch, so the
/// two can never close a season differently.
pub async fn close_season(
    conn: &mut AsyncPgConnection,
    season_id: Uuid,
    next_choice: NextSeason,
    h2h_min_games: i32,
) -> Result<EndSeasonResponse, BladeApiError> {
    use crate::schema::arena_seasons::dsl as s;
    conn.transaction(move |mut conn| {
            async move {
                // Keep an operator click from monopolising the small production database.
                // Each statement either completes inside these bounds or the entire close
                // rolls back, leaving the active season and every character untouched.
                for limit_sql in [
                    "SET LOCAL lock_timeout = '1s'",
                    "SET LOCAL statement_timeout = '10s'",
                    "SET LOCAL work_mem = '1MB'",
                    "SET LOCAL temp_file_limit = '4MB'",
                ] {
                    diesel::sql_query(limit_sql)
                        .execute(&mut conn)
                        .await
                        .map_err(|e| {
                            warn!("season end: could not set transaction limits: {e}");
                            BladeApiError::new(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                IMPORT_SERVICE_ID,
                                35,
                            )
                        })?;
                }

                // Serialize competing close requests and re-check status in the transaction.
                let locked_season: season_store::SeasonRow = s::arena_seasons
                    .filter(s::id.eq(season_id))
                    .select(season_store::SeasonRow::as_select())
                    .for_update()
                    .first(&mut conn)
                    .await
                    .map_err(|_| {
                        BladeApiError::new(StatusCode::NOT_FOUND, IMPORT_SERVICE_ID, 24)
                    })?;
                if locked_season.status != "active" {
                    return Err(BladeApiError::new(
                        StatusCode::CONFLICT,
                        IMPORT_SERVICE_ID,
                        24,
                    ));
                }

                let mut resp = EndSeasonResponse {
                    applied: true,
                    season_id,
                    season_name: locked_season.name.clone(),
                    ranked_characters: 0,
                    ranked_guilds: 0,
                    awards: 0,
                    top_trophies: 0,
                    next_season_id: None,
                    characters_rolled: 0,
                    avatars_cleared: 0,
                    h2h_ranked: 0,
                    next_season_created: None,
                };

                // Validate (or, for the monthly switch, pick or create) the next
                // season BEFORE writing or ending the current one.
                let next = match next_choice {
                    NextSeason::Nothing => None,
                    NextSeason::Existing(next_id) => {
                        let row: season_store::SeasonRow = s::arena_seasons
                            .filter(s::id.eq(next_id))
                            .select(season_store::SeasonRow::as_select())
                            .first(&mut conn)
                            .await
                            .map_err(|_| {
                                BladeApiError::new(StatusCode::BAD_REQUEST, IMPORT_SERVICE_ID, 30)
                            })?;
                        if row.id == season_id || row.status != "scheduled" {
                            return Err(BladeApiError::new(
                                StatusCode::CONFLICT,
                                IMPORT_SERVICE_ID,
                                34,
                            ));
                        }
                        Some(row)
                    }
                    NextSeason::AutoMonthly { now } => {
                        use crate::arena::season_rollover::{Refusal, may_auto_close};
                        // Re-checked under the row lock, by the database clock
                        // (the transaction's `now()`).
                        let now = switch_now(&mut conn, now).await?;
                        match may_auto_close(locked_season.starts_at, locked_season.ends_at, now) {
                            Ok(()) => {}
                            Err(Refusal::NotDue) => {
                                warn!(
                                    "season auto-rollover: '{}' ends at {}, now {now} — not due yet",
                                    locked_season.name, locked_season.ends_at
                                );
                                return Err(BladeApiError::new(
                                    StatusCode::CONFLICT,
                                    IMPORT_SERVICE_ID,
                                    36,
                                ));
                            }
                            Err(why) => {
                                log::error!(
                                    "season auto-rollover REFUSED: '{}' ({season_id}) runs {}..{} — {why:?}. \
                                     Only a season ending 00:00 UTC on a 1st that ran at least a week is \
                                     switched automatically; fix its ends_at or close it from the console.",
                                    locked_season.name, locked_season.starts_at, locked_season.ends_at
                                );
                                return Err(BladeApiError::new(
                                    StatusCode::CONFLICT,
                                    IMPORT_SERVICE_ID,
                                    38,
                                ));
                            }
                        }
                        let (row, created) =
                            auto_next_season(&mut conn, &locked_season, now).await?;
                        if created {
                            resp.next_season_created = Some(row.name.clone());
                        }
                        Some(row)
                    }
                };

                // Re-freeze after taking the lifecycle lock. The first snapshot was the
                // dry-run preview and may be older than the apply click.
                let standings = season_store::freeze_standings(&mut conn, &locked_season)
                    .await
                    .map_err(|e| {
                        warn!("season end: could not freeze standings in transaction: {e}");
                        BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 25)
                    })?;
                let guilds = season_store::guild_standings_from(season_id, &standings);
                let h2h = season_store::h2h_placings(&mut conn, season_id, h2h_min_games)
                    .await
                    .map_err(|e| {
                        warn!("season end: could not read the h2h board in transaction: {e}");
                        BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 25)
                    })?;
                let awards = season_store::awards_from(season_id, &standings, &guilds, &h2h);
                resp.h2h_ranked = h2h.len();
                resp.ranked_characters = standings.len();
                resp.ranked_guilds = guilds.len();
                resp.awards = awards.len();
                resp.top_trophies = standings.get(0).map(|x| x.trophies).unwrap_or(0);

                // 1. freeze, 2. award, 3. optional roll/activation. All writes are in
                // this transaction, so none survives if a later stage fails.
                let standing_inserts: Vec<season_store::StandingInsertRow> =
                    standings.iter().map(Into::into).collect();
                for chunk in standing_inserts.chunks(500) {
                    diesel::insert_into(crate::schema::arena_season_standings::table)
                        .values(chunk)
                        .on_conflict_do_nothing()
                        .execute(&mut conn)
                        .await
                        .map_err(|e| {
                            warn!("season end: standings insert failed: {e}");
                            BladeApiError::new(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                IMPORT_SERVICE_ID,
                                26,
                            )
                        })?;
                }
                if !guilds.is_empty() {
                    diesel::insert_into(crate::schema::arena_season_guild_standings::table)
                        .values(&guilds)
                        .on_conflict_do_nothing()
                        .execute(&mut conn)
                        .await
                        .map_err(|e| {
                            warn!("season end: guild standings insert failed: {e}");
                            BladeApiError::new(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                IMPORT_SERVICE_ID,
                                27,
                            )
                        })?;
                }

                // A guild's trophies RESET with the season, exactly like a player's cups. The
                // season's final standing has just been frozen into `arena_season_guild_standings`
                // above, so the live column is cleared here and starts the next season at zero.
                //
                // Inside the same transaction as the freeze: if any later stage fails, the reset
                // rolls back with it, so a guild can never lose its total to a half-applied
                // rollover.
                diesel::sql_query("UPDATE guilds SET trophies = 0")
                    .execute(&mut conn)
                    .await
                    .map_err(|e| {
                        warn!("season end: guild trophy reset failed: {e}");
                        BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 27)
                    })?;
                for chunk in awards.chunks(500) {
                    diesel::insert_into(crate::schema::arena_season_awards::table)
                        .values(chunk)
                        .on_conflict_do_nothing()
                        .execute(&mut conn)
                        .await
                        .map_err(|e| {
                            warn!("season end: awards insert failed: {e}");
                            BladeApiError::new(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                IMPORT_SERVICE_ID,
                                28,
                            )
                        })?;
                }

                diesel::update(s::arena_seasons.filter(s::id.eq(season_id)))
                    .set((
                        s::status.eq("ended"),
                        s::ended_at.eq(Some(arena_season::now_unix())),
                    ))
                    .execute(&mut conn)
                    .await
                    .map_err(|e| {
                        warn!("season end: could not mark ended: {e}");
                        BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 29)
                    })?;

                // 3. roll everyone into the next season, which is what actually zeroes the
                // cups and the top-100. Without a next season there is nothing to roll INTO
                // and the standings simply stay as they are — deliberately, so "end the
                // season" and "open the next one" can be two decisions.
                if let Some(next) = next {
                    let next_id = next.id;
                    let cfg = next.config();

                    let rows: Vec<SeasonRolloverRow> =
                        diesel::sql_query("SELECT id, character FROM characters ORDER BY id")
                            .get_results(&mut conn)
                            .await
                            .map_err(|e| {
                                warn!("season end: could not read characters: {e}");
                                BladeApiError::new(
                                    StatusCode::INTERNAL_SERVER_ERROR,
                                    IMPORT_SERVICE_ID,
                                    31,
                                )
                            })?;
                    for row in rows {
                        let Ok(mut ch) =
                            serde_json::from_value::<CompleteCharacter>(row.character.clone())
                        else {
                            // Same tolerance as the rollover endpoint: one unreadable row
                            // must not abort everyone else's season change.
                            warn!(
                                "season end: character {} does not deserialize; skipped",
                                row.id
                            );
                            continue;
                        };
                        let outcome = arena_season::roll_character_into(&mut ch, &cfg);
                        if !outcome.reset {
                            continue;
                        }
                        let Ok(updated) = serde_json::to_value(&ch) else {
                            warn!(
                                "season end: character {} does not serialize; skipped",
                                row.id
                            );
                            continue;
                        };
                        diesel::sql_query(SEASON_CHARACTER_UPDATE_SQL)
                            .bind::<diesel::sql_types::Jsonb, _>(updated)
                            .bind::<diesel::sql_types::Uuid, _>(row.id)
                            .execute(&mut conn)
                            .await
                            .map_err(|e| {
                                warn!("season end: write failed for character {}: {e}", row.id);
                                BladeApiError::new(
                                    StatusCode::INTERNAL_SERVER_ERROR,
                                    IMPORT_SERVICE_ID,
                                    32,
                                )
                            })?;
                        resp.characters_rolled += 1;
                        if outcome.avatar_cleared {
                            resp.avatars_cleared += 1;
                        }
                    }
                    log::info!(
                        "season end: rolled {} character(s) into {next_id}, {} avatar(s) cleared for a fresh pick",
                        resp.characters_rolled,
                        resp.avatars_cleared
                    );

                    diesel::update(s::arena_seasons.filter(s::id.eq(next_id)))
                        .set((
                            s::status.eq("active"),
                            s::starts_at.eq(activated_starts_at(
                                next.starts_at,
                                arena_season::now_unix(),
                            )),
                        ))
                        .execute(&mut conn)
                        .await
                        .map_err(|e| {
                            warn!("season end: could not activate {next_id}: {e}");
                            BladeApiError::new(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                IMPORT_SERVICE_ID,
                                33,
                            )
                        })?;
                    resp.next_season_id = Some(next_id);
                }

                log::info!(
                    "season end: '{}' ({season_id}) closed — {} ranked on cups, {} on the h2h \
                     board (rank awards), {} award(s) recorded",
                    resp.season_name,
                    resp.ranked_characters,
                    resp.h2h_ranked,
                    resp.awards
                );
                Ok::<_, BladeApiError>(resp)
            }
            .scope_boxed()
        })
        .await
}

/// The season the monthly switch opens after `ending` at `now`: a `scheduled`
/// season starting within a day of the boundary being crossed (`ending.ends_at`)
/// and ending on a month boundary after `now`, closest to the boundary first
/// ([`season_rollover::pick_scheduled`]). Every other scheduled row is stale or
/// planned for later: left alone and logged. With none, a new one for the
/// calendar month starting now — `starts_at` now (activation sets it to the
/// go-live moment anyway), `ends_at` 00:00 UTC on the next 1st, named
/// [`season_rollover::default_season_name`]. Returns whether it was created.
async fn auto_next_season(
    conn: &mut AsyncPgConnection,
    ending: &season_store::SeasonRow,
    now: i64,
) -> Result<(season_store::SeasonRow, bool), BladeApiError> {
    use crate::arena::season_rollover;
    use crate::schema::arena_seasons::dsl as s;
    let scheduled: Vec<season_store::SeasonRow> = s::arena_seasons
        .filter(s::status.eq("scheduled"))
        .filter(s::id.ne(ending.id))
        .order(s::number.asc())
        .select(season_store::SeasonRow::as_select())
        .load(conn)
        .await?;
    let bounds: Vec<(i64, i64, i32)> = scheduled
        .iter()
        .map(|r| (r.starts_at, r.ends_at, r.number))
        .collect();
    let (pick, ignored) = season_rollover::pick_scheduled(ending.ends_at, now, &bounds);
    for i in ignored {
        let r = &scheduled[i];
        warn!(
            "arena season auto-rollover: ignoring scheduled '{}' (#{}, {}) {}..{} — not due at this switch",
            r.name, r.number, r.id, r.starts_at, r.ends_at
        );
    }
    if let Some(i) = pick {
        let row = scheduled[i].clone();
        log::info!(
            "arena season auto-rollover: next is the scheduled '{}' (#{}, {})",
            row.name, row.number, row.id
        );
        return Ok((row, false));
    }
    let highest: Option<i32> = s::arena_seasons
        .select(diesel::dsl::max(s::number))
        .first(conn)
        .await?;
    let number = highest.unwrap_or(0) + 1;
    let month = season_rollover::month_start(now);
    let row = season_store::NewSeason {
        id: Uuid::new_v4(),
        number,
        name: season_rollover::default_season_name(number, month),
        starts_at: now,
        ends_at: season_rollover::next_month_boundary(now),
        status: "scheduled".into(),
        scoring: "shipped".into(),
        reset_rule: "hard_reset".into(),
    };
    let created: season_store::SeasonRow = diesel::insert_into(s::arena_seasons)
        .values(&row)
        .returning(season_store::SeasonRow::as_returning())
        .get_result(conn)
        .await
        .map_err(|e| {
            warn!("season auto-rollover: could not create the next season: {e}");
            BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 37)
        })?;
    log::info!(
        "arena season auto-rollover: nothing scheduled; created '{}' (#{}, {}) ending {}",
        created.name, created.number, created.id, created.ends_at
    );
    Ok((created, true))
}

/// The `starts_at` a season carries once it goes live: the instant it went live.
///
/// Every reader of a season's matches — the leaderboard's `RANKED_CTE` and the
/// frozen standings at its end — counts `arena_match_results` from `starts_at`.
/// A season activated EARLY (NBS-2, 2026-10-04: live at 16:10, scheduled for
/// 21:14) kept its scheduled start, so the matches played in between counted for
/// no season at all — a player saw cups in game and nothing on the board. Late
/// activation is the mirror image: the matches before go-live were played on the
/// previous season's counters and must not be counted twice. Either way the
/// season begins when the counters were zeroed, which is now.
fn activated_starts_at(_scheduled: i64, now: i64) -> i64 {
    now
}

// ----------------------------------------------- arena season award granting

/// Optional reward overrides for one bounded grant pass. Normal season awards
/// use the capture-derived retail table; keys here (`<kind>:<tier>`) exist for
/// an operator to correct a future exceptional season without a rebuild.
#[derive(Deserialize, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct GrantSeasonAwardsRequest {
    /// Write. Absent or false = report what the batch would do.
    #[serde(default)]
    pub apply: bool,
    /// Explicit overrides win over the built-in retail rotation. Unknown award
    /// kinds stay pending rather than receiving an invented fallback.
    #[serde(default)]
    pub rewards: HashMap<String, RewardGrant>,
    /// Small by default for the production box. Clamped to 1..=25.
    #[serde(default = "default_award_grant_limit")]
    pub limit: i64,
}

fn default_award_grant_limit() -> i64 {
    5
}

fn award_reward_key(kind: &str, tier: &str) -> String {
    format!("{kind}:{tier}")
}

fn award_reward_is_supported(reward: &RewardGrant) -> bool {
    reward.town_xp == 0
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct GrantSeasonAwardsResponse {
    pub applied: bool,
    pub season_id: Uuid,
    pub batch_limit: i64,
    pub pending_before: i64,
    pub considered: usize,
    pub grantable: usize,
    pub granted: usize,
    pub pending_after: i64,
    pub missing_reward_keys: Vec<String>,
}

/// `POST /…/api/dev/v1/arena-seasons/{id}/grant-awards` — grant a small,
/// capture-derived batch of frozen season awards.
///
/// Safety properties:
///
/// * dry-run by default;
/// * ended seasons only;
/// * at most 25 award rows per transaction (default 5);
/// * `FOR UPDATE SKIP LOCKED`, so two operator requests cannot double-pay;
/// * `granted_at IS NULL` is rechecked in the update;
/// * unknown rows remain pending and are reported by key;
/// * an explicit caller override wins over the retail default.
#[post("/blades.bgs.services/api/dev/v1/arena-seasons/{season_id}/grant-awards")]
pub async fn grant_arena_season_awards(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
    body: Option<web::Json<GrantSeasonAwardsRequest>>,
) -> Result<Json<GrantSeasonAwardsResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let body = body.map(|b| b.into_inner()).unwrap_or_default();
    let season_id = path.into_inner();
    let limit = body.limit.clamp(1, 25);
    let mut conn = app_state.db_pool.get().await.unwrap();
    use crate::schema::arena_season_awards::dsl as a;
    use crate::schema::arena_seasons::dsl as s;

    let season: season_store::SeasonRow = s::arena_seasons
        .filter(s::id.eq(season_id))
        .select(season_store::SeasonRow::as_select())
        .first(&mut conn)
        .await
        .map_err(|_| BladeApiError::new(StatusCode::NOT_FOUND, IMPORT_SERVICE_ID, 60))?;
    if season.status != "ended" {
        return Err(BladeApiError::new(
            StatusCode::CONFLICT,
            IMPORT_SERVICE_ID,
            61,
        ));
    }
    if body
        .rewards
        .values()
        .any(|reward| !award_reward_is_supported(reward))
    {
        // Season awards do not load a town row, and the shared apply_reward
        // helper intentionally does not apply town XP. Reject instead of
        // acknowledging a catalogue entry that would be only partly granted.
        return Err(BladeApiError::new(
            StatusCode::BAD_REQUEST,
            IMPORT_SERVICE_ID,
            72,
        ));
    }

    let pending_before: i64 = a::arena_season_awards
        .filter(a::season_id.eq(season_id))
        .filter(a::granted_at.is_null())
        .count()
        .get_result(&mut conn)
        .await
        .map_err(|_| {
            BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 62)
        })?;

    // Keep this low-cardinality: payload contains the player's exact rank and
    // would defeat DISTINCT, while every supported arena number is already in
    // the tier (`arenaN_levelM`). The partial season index bounds this scan to
    // ungranted rows for one season.
    let pending_tiers: Vec<(String, String)> = a::arena_season_awards
        .filter(a::season_id.eq(season_id))
        .filter(a::granted_at.is_null())
        .select((a::kind, a::tier))
        .distinct()
        .load(&mut conn)
        .await
        .map_err(|_| {
            BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 63)
        })?;

    let apply = body.apply;
    let rewards = body.rewards;
    let season_number = season.number;
    let repair_data = app_state.repair_data.clone();
    let missing_reward_keys: Vec<String> = pending_tiers
        .iter()
        .filter_map(|(kind, tier)| {
            let key = award_reward_key(kind, tier);
            match rewards.get(&key) {
                Some(reward) if !reward.is_empty() => None,
                _ if season_rewards::reward_is_known(kind, tier, &Value::Null) => None,
                _ => Some(key),
            }
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let eligible_keys: Vec<String> = pending_tiers
        .iter()
        .filter_map(|(kind, tier)| {
            let key = award_reward_key(kind, tier);
            let overridden = rewards.get(&key).is_some_and(|reward| !reward.is_empty());
            (overridden || season_rewards::reward_is_known(kind, tier, &Value::Null)).then_some(key)
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let (considered, granted) = conn
        .transaction(move |mut conn| {
            async move {
                // These are intentionally stricter than season close: a grant pass
                // touches at most 25 rows and defaults to five. A contended or
                // unexpectedly expensive batch rolls back without partial payment.
                for limit_sql in [
                    "SET LOCAL lock_timeout = '500ms'",
                    "SET LOCAL statement_timeout = '3s'",
                    "SET LOCAL work_mem = '1MB'",
                    "SET LOCAL temp_file_limit = '4MB'",
                ] {
                    diesel::sql_query(limit_sql)
                        .execute(&mut conn)
                        .await
                        .map_err(|e| {
                            warn!("season grant: could not set transaction limits: {e}");
                            BladeApiError::new(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                IMPORT_SERVICE_ID,
                                73,
                            )
                        })?;
                }

                // Filter to catalogue keys before LIMIT. Otherwise unknown rows at
                // the head of the queue permanently starve later configured awards.
                //
                // Only awards whose alt is the one live now: the grant writes into the
                // live character row, which a user's alts take turns occupying. An
                // award of a switched-out alt stays pending — that alt claims it in
                // game, or a later pass grants it while it is live (owner decision
                // 2026-10-10, tracker #348).
                let candidates: Vec<season_store::AwardGrantCandidate> =
                    diesel::sql_query(format!(
                        "SELECT a.id, a.character_id, a.source_alt_uuid, a.kind, a.tier, a.payload \
                 FROM arena_season_awards a \
                 WHERE a.season_id = $1 AND a.granted_at IS NULL \
                   AND (a.kind || ':' || a.tier) = ANY($2) \
                   AND {} \
                 ORDER BY a.rank, a.kind, a.id LIMIT $3 FOR UPDATE OF a SKIP LOCKED",
                        season_store::AWARD_BELONGS_TO_LIVE_ALT_SQL
                    ))
                    .bind::<diesel::sql_types::Uuid, _>(season_id)
                    .bind::<diesel::sql_types::Array<diesel::sql_types::Text>, _>(eligible_keys)
                    .bind::<diesel::sql_types::BigInt, _>(limit)
                    .load(&mut conn)
                    .await
                    .map_err(|_| {
                        BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 64)
                    })?;

                let considered = candidates.len();
                let mut granted = 0usize;

                for award in candidates {
                    let key = award_reward_key(&award.kind, &award.tier);
                    // The SQL predicate was built from these exact non-empty keys.
                    let mut reward = rewards
                        .get(&key)
                        .filter(|reward| !reward.is_empty())
                        .cloned()
                        .or_else(|| {
                            season_rewards::reward_for_award(
                                season_number,
                                &award.kind,
                                &award.tier,
                                &award.payload,
                                &repair_data,
                            )
                        })
                        .ok_or_else(|| {
                            BladeApiError::new(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                IMPORT_SERVICE_ID,
                                65,
                            )
                        })?;
                    if !apply {
                        continue;
                    }

                    let mut entry = {
                        use crate::schema::characters;
                        characters::table
                            .filter(characters::id.eq(award.character_id))
                            .select(CharacterDbEntryEconomy::as_select())
                            .for_no_key_update()
                            .first(&mut conn)
                            .await
                            .map_err(|_| {
                                BladeApiError::new(StatusCode::CONFLICT, IMPORT_SERVICE_ID, 64)
                            })?
                    };
                    // The candidate filter ran before this row was locked; a switch
                    // committed in between would pay this alt's placing into the
                    // other alt's row (#348). Locked now, so the alt is stable.
                    {
                        use crate::schema::characters;
                        let live: Option<Uuid> = characters::table
                            .filter(characters::id.eq(award.character_id))
                            .select(characters::source_alt_uuid)
                            .first(&mut conn)
                            .await
                            .map_err(|_| {
                                BladeApiError::new(StatusCode::CONFLICT, IMPORT_SERVICE_ID, 64)
                            })?;
                        if !season_store::award_belongs_to_alt(award.source_alt_uuid, live) {
                            continue;
                        }
                    }

                    let mut tracker = InventoryChangeTracker::default();
                    // Catalogue item ids describe the reward template, not a
                    // globally reusable inventory instance. Mint fresh ids per
                    // recipient so two award tiers can never overwrite each other
                    // in one character's backpack.
                    for item in &mut reward.items {
                        item.id = Uuid::new_v4();
                    }
                    // Built-in season gift chests carry a zero level sentinel;
                    // treasury chests are levelled to the recipient like every
                    // other Arena chest.
                    for chest in &mut reward.chests {
                        if chest.level == 0 {
                            // The recipient's paid-as level: 100 from level 45 (#398, #432).
                            chest.level =
                                blades_lib::features::loot_level::effective_loot_level_u64(
                                    entry.character.0.level as u64,
                                );
                        }
                    }
                    apply_reward(
                        &reward,
                        &mut entry.wallet.0,
                        &mut entry.inventory.0,
                        &mut entry.character.0,
                        &mut tracker,
                    );
                    for chest in &reward.chests {
                        grant_chest(
                            &mut entry.inventory.0,
                            chest.tier,
                            chest.level,
                            &mut tracker,
                        );
                    }
                    if !reward.stackable_items.is_empty() || !reward.items.is_empty() {
                        entry.inventory.0.backpack_version += 1;
                    }
                    if !reward.chests.is_empty() {
                        entry.inventory.0.treasury_version += 1;
                    }

                    {
                        use crate::schema::characters;
                        diesel::update(
                            characters::table.filter(characters::id.eq(award.character_id)),
                        )
                        .set(entry)
                        .execute(&mut conn)
                        .await
                        .map_err(|_| {
                            BladeApiError::new(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                IMPORT_SERVICE_ID,
                                65,
                            )
                        })?;
                    }

                    let mut payload = award.payload;
                    payload["granted"] = serde_json::Value::Bool(true);
                    payload["reward"] = serde_json::to_value(&reward).map_err(|_| {
                        BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 66)
                    })?;
                    let changed = diesel::update(
                        a::arena_season_awards
                            .filter(a::id.eq(award.id))
                            .filter(a::granted_at.is_null()),
                    )
                    .set((
                        a::payload.eq(payload),
                        a::granted_at.eq(Some(arena_season::now_unix())),
                    ))
                    .execute(&mut conn)
                    .await
                    .map_err(|_| {
                        BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 67)
                    })?;
                    if changed != 1 {
                        return Err(BladeApiError::new(
                            StatusCode::CONFLICT,
                            IMPORT_SERVICE_ID,
                            68,
                        ));
                    }
                    granted += 1;
                }

                Ok::<_, BladeApiError>((considered, granted))
            }
            .scope_boxed()
        })
        .await?;

    let pending_after: i64 = a::arena_season_awards
        .filter(a::season_id.eq(season_id))
        .filter(a::granted_at.is_null())
        .count()
        .get_result(&mut conn)
        .await
        .map_err(|_| {
            BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 69)
        })?;

    Ok(Json(GrantSeasonAwardsResponse {
        applied: apply,
        season_id,
        batch_limit: limit,
        pending_before,
        considered,
        grantable: considered,
        granted,
        pending_after,
        missing_reward_keys,
    }))
}

// ------------------------------------------------------------ arena season

/// `POST /…/api/dev/v1/arena-season-rollover` request.
///
/// **Defaults to a dry run.** The rollover zeroes every player's trophies, so it
/// only writes when the caller explicitly says `"apply": true` — a missing or
/// mistyped field reports what would happen and changes nothing.
#[derive(Deserialize, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct SeasonRolloverRequest {
    /// Write the changes. Absent or false = report only.
    #[serde(default)]
    pub apply: bool,
    /// Roll into this season id instead of the one this build calls current.
    /// Only useful for re-running an older rollover; normally omitted.
    #[serde(default)]
    pub season_id: Option<Uuid>,
    /// Only roll characters that have NOT played in the target season's window.
    ///
    /// The repair scope. A character carrying another season's standing but
    /// already competing in this one has a live position on the ladder; zeroing
    /// it mid-season is a different act from tidying up an import that has never
    /// played a match here. Default false keeps the season-boundary sweep — where
    /// everybody resets — behaving exactly as before.
    #[serde(default)]
    pub only_idle_this_season: bool,
    /// After zeroing, set each character's cups to what it actually earned in
    /// this season's matches.
    ///
    /// A season start zeroes everyone; cups then accumulate from the season's own
    /// results. A character that carried a balance INTO the season has been
    /// spending and earning against that balance ever since, so simply zeroing it
    /// also discards the cups it legitimately won here. This replays them.
    ///
    /// Processes every character, including ones already stamped current — they
    /// are precisely the ones whose opening balance was never zeroed.
    #[serde(default)]
    pub recompute_cups_from_season_matches: bool,
}

/// What the rollover did (or would do).
#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SeasonRolloverResponse {
    /// False when this was a dry run.
    pub applied: bool,
    /// The season everyone was rolled into.
    pub season_id: Uuid,
    /// Its human-facing number.
    pub season_number: u32,
    /// Characters examined.
    pub characters_seen: usize,
    /// Characters whose counters were (or would be) zeroed.
    pub characters_reset: usize,
    /// Of those, how many had a previous season to file into `pvpSeasonHistory`.
    pub characters_archived: usize,
    /// Characters already in this season — left untouched.
    pub characters_already_current: usize,
    /// Characters skipped because they have played in this season's window and
    /// `onlyIdleThisSeason` was set. Zero on a season-boundary sweep.
    pub characters_played_this_season: usize,
    /// Characters whose cups differ from what this season's matches account for.
    pub characters_cups_changed: usize,
    /// Total cups removed — the size of the inherited balance being discarded.
    pub cups_removed: i64,
    /// Rows whose `character` JSONB would not deserialize; skipped, never written.
    pub characters_unreadable: usize,
    /// The largest standing that was archived, as a sanity line for the operator.
    pub highest_archived_trophies: i64,
    /// Characters whose arena avatar was (or would be) cleared so the lobby
    /// picker reopens on their next visit (owner decision d222).
    pub avatars_cleared: usize,
}

/// One match's trophy movement, oldest first.
#[derive(diesel::QueryableByName)]
struct TrophyDeltaRow {
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    trophy_delta: i64,
}

/// The cups a character earned inside `[start, end)`, starting from zero.
///
/// **Clamped per match, not summed then floored.** `arena_economy` computes
/// `(pre + delta).max(0)` on every result, so a shortfall below zero is discarded
/// as it happens and cannot be repaid by a later win. Summing the deltas and
/// applying one retroactive floor is a different number for anyone who has ever
/// bottomed out — that exact substitution is what made the old leaderboard
/// disagree with players' own screens by hundreds (8543df9), and it reads as the
/// obvious simplification, so it has its own test.
fn replay_season_cups(deltas: &[i64]) -> i64 {
    deltas.iter().fold(0i64, |cups, d| (cups + d).max(0))
}

/// `SELECT COUNT(*)` — diesel needs a named, typed row even for one number.
#[derive(diesel::QueryableByName)]
struct CountRow {
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    count: i64,
}

/// One `characters` row, narrowed to what the rollover touches.
#[derive(diesel::QueryableByName)]
struct SeasonRolloverRow {
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    id: Uuid,
    #[diesel(sql_type = diesel::sql_types::Jsonb)]
    character: Value,
}

/// A promotion threshold can pay again after the season resets its high-water
/// mark. Clear the server-only per-threshold grant ledger in the same row update
/// that installs the new season's character state; otherwise a later repair in a
/// new season could be mistaken for a duplicate from the old one.
const SEASON_CHARACTER_UPDATE_SQL: &str = "UPDATE characters SET character = $1, \
     server_state = server_state - 'arenaPromotionLootGrants' \
         - 'arenaPromotionItemRepairs' WHERE id = $2";

/// `POST /…/api/dev/v1/arena-season-rollover` — close the season every character
/// is in and open the current one.
///
/// For each character: archive its live PvP block into `pvpSeasonHistory` under
/// the season it was in, zero every live PvP counter, and stamp the new
/// `pvpSeasonId`. See `arena::arena_season` for the capture evidence behind that
/// behaviour, and `docs/arena-season-model.md` for how to run this.
///
/// Idempotent by construction: a character already stamped with the target
/// season is skipped, so re-running after a partial failure resumes rather than
/// wiping the players it already moved.
#[post("/blades.bgs.services/api/dev/v1/arena-season-rollover")]
pub async fn arena_season_rollover(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    body: Option<web::Json<SeasonRolloverRequest>>,
) -> Result<Json<SeasonRolloverResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let body = body.map(|b| b.into_inner()).unwrap_or_default();

    let mut conn = app_state.db_pool.get().await.unwrap();

    // THE SEASON COMES FROM THE DATABASE, not from `arena_season::SEASONS`.
    //
    // Those statics are a build-time constant; `arena_seasons` is what the rest
    // of the server actually runs on — `import_character` stamps from it,
    // `leaderboards` ranks from it, and the season console creates rows in it.
    // The two had drifted: the only static id is 9b3f1c74-… while production's
    // live season is 6d26822b-… . Resolving from the statics meant this endpoint
    // would stamp every character with an id that has NO arena_seasons row,
    // zeroing the 102 players who were correctly seasoned and manufacturing the
    // very phantom-season state this repairs — for 251 characters instead of 10.
    //
    // A `seasonId` is looked up in the table for the same reason, so it cannot
    // name a season the database has never heard of.
    let active_db_season: Option<season_store::SeasonRow> = {
        use crate::schema::arena_seasons::dsl as s;
        match body.season_id {
            Some(id) => s::arena_seasons
                .filter(s::id.eq(id))
                .select(season_store::SeasonRow::as_select())
                .first(&mut conn)
                .await
                .optional()?,
            None => s::arena_seasons
                .filter(s::status.eq("active"))
                .select(season_store::SeasonRow::as_select())
                .order(s::starts_at.desc())
                .first(&mut conn)
                .await
                .optional()?,
        }
    };
    let db_season = active_db_season.ok_or_else(|| {
        warn!("season rollover: no matching season row in arena_seasons — refusing");
        BladeApiError::new(StatusCode::BAD_REQUEST, IMPORT_SERVICE_ID, 12)
    })?;
    let cfg = db_season.config();
    let season: &SeasonConfig = &cfg;

    // The window the "has this character played?" scope is measured over.
    let window_start = db_season.starts_at;
    let window_end = db_season.ends_at.min(arena_season::now_unix());
    let rows: Vec<SeasonRolloverRow> =
        diesel::sql_query("SELECT id, character FROM characters ORDER BY id")
            .get_results(&mut conn)
            .await
            .map_err(|e| {
                warn!("season rollover: could not read characters: {e}");
                BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 14)
            })?;

    let mut resp = SeasonRolloverResponse {
        applied: body.apply,
        season_id: season.id,
        season_number: season.number,
        characters_seen: rows.len(),
        characters_reset: 0,
        characters_archived: 0,
        characters_already_current: 0,
        characters_played_this_season: 0,
        characters_cups_changed: 0,
        cups_removed: 0,
        characters_unreadable: 0,
        highest_archived_trophies: 0,
        avatars_cleared: 0,
    };

    for row in rows {
        let mut ch: CompleteCharacter = match serde_json::from_value(row.character.clone()) {
            Ok(c) => c,
            Err(e) => {
                warn!(
                    "season rollover: character {} does not deserialize: {e}",
                    row.id
                );
                resp.characters_unreadable += 1;
                continue;
            }
        };
        // The repair scope: skip anyone who has actually competed in this season.
        if body.only_idle_this_season {
            let played: i64 = diesel::sql_query(
                "SELECT COUNT(*) AS count FROM arena_match_results \
                 WHERE character_id = $1 AND recorded_at >= to_timestamp($2) \
                   AND recorded_at < to_timestamp($3)",
            )
            .bind::<diesel::sql_types::Uuid, _>(row.id)
            .bind::<diesel::sql_types::BigInt, _>(window_start)
            .bind::<diesel::sql_types::BigInt, _>(window_end)
            .get_result::<CountRow>(&mut conn)
            .await
            .map_err(|e| {
                warn!("season rollover: match count failed for {}: {e}", row.id);
                BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 17)
            })?
            .count;
            if played > 0 {
                resp.characters_played_this_season += 1;
                continue;
            }
        }

        let standing = ch.pvp_trophies;
        let outcome = arena_season::roll_character_into(&mut ch, season);
        if !outcome.reset && !body.recompute_cups_from_season_matches {
            resp.characters_already_current += 1;
            continue;
        }
        if !outcome.reset {
            // Already stamped, but still to be recomputed: these are exactly the
            // characters whose opening balance was never zeroed, so their live
            // counter is that balance plus this season's play. Zero it here so the
            // replay below is the whole of it.
            resp.characters_already_current += 1;
            ch.pvp_trophies = 0;
        }

        if body.recompute_cups_from_season_matches {
            let deltas: Vec<TrophyDeltaRow> = diesel::sql_query(
                "SELECT trophy_delta FROM arena_match_results \
                 WHERE character_id = $1 AND recorded_at >= to_timestamp($2) \
                   AND recorded_at < to_timestamp($3) ORDER BY recorded_at, id",
            )
            .bind::<diesel::sql_types::Uuid, _>(row.id)
            .bind::<diesel::sql_types::BigInt, _>(window_start)
            .bind::<diesel::sql_types::BigInt, _>(window_end)
            .get_results(&mut conn)
            .await
            .map_err(|e| {
                warn!("season rollover: delta read failed for {}: {e}", row.id);
                BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 18)
            })?;
            let earned =
                replay_season_cups(&deltas.iter().map(|d| d.trophy_delta).collect::<Vec<_>>());
            if earned != standing {
                resp.characters_cups_changed += 1;
            }
            ch.pvp_trophies = earned;
            resp.cups_removed += (standing - earned).max(0);
        }
        if outcome.reset {
            resp.characters_reset += 1;
        }
        if outcome.avatar_cleared {
            resp.avatars_cleared += 1;
        }
        if outcome.archived_under.is_some() {
            resp.characters_archived += 1;
            resp.highest_archived_trophies = resp.highest_archived_trophies.max(standing);
        }

        if !body.apply {
            continue;
        }
        let updated = serde_json::to_value(&ch).map_err(|e| {
            warn!(
                "season rollover: character {} does not serialize: {e}",
                row.id
            );
            BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 15)
        })?;
        diesel::sql_query(SEASON_CHARACTER_UPDATE_SQL)
            .bind::<diesel::sql_types::Jsonb, _>(updated)
            .bind::<diesel::sql_types::Uuid, _>(row.id)
            .execute(&mut conn)
            .await
            .map_err(|e| {
                warn!(
                    "season rollover: write failed for character {}: {e}",
                    row.id
                );
                BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 16)
            })?;
    }

    log::info!(
        "arena season rollover ({}) into season {} (#{}) — seen {}, reset {}, archived {}, \
         already current {}, played this season {}, unreadable {}, avatars cleared {}",
        if body.apply { "APPLIED" } else { "dry run" },
        resp.season_id,
        resp.season_number,
        resp.characters_seen,
        resp.characters_reset,
        resp.characters_archived,
        resp.characters_already_current,
        resp.characters_played_this_season,
        resp.characters_unreadable,
        resp.avatars_cleared,
    );
    Ok(Json(resp))
}

#[cfg(test)]
mod tests {
    mod current_character_projection {
        use super::super::*;

        #[test]
        fn exposes_only_public_character_fields() {
            let summary = current_character_summary(
                CharacterDbEntryCharacterAlone {
                    id: Uuid::from_u128(2),
                    user_id: Uuid::from_u128(1),
                    character: JsonDbWrapper(CompleteCharacter {
                        name: "Current Hero".into(),
                        level: 42,
                        pvp_trophies: 733,
                        global_shop_offers: serde_json::json!([{"private": "not projected"}]),
                        ..CompleteCharacter::default()
                    }),
                },
                Some(Uuid::from_u128(3)),
                Some(1_800_000_000),
            );
            let value = serde_json::to_value(summary).unwrap();
            let mut keys: Vec<&str> = value
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            keys.sort_unstable();
            assert_eq!(
                keys,
                [
                    "characterId",
                    "level",
                    "name",
                    "nextRenameAtSecs",
                    "pvpTrophies",
                    "sourceAltUuid",
                    "userId"
                ]
            );
            assert_eq!(value["sourceAltUuid"], Uuid::from_u128(3).to_string());
            assert_eq!(value["name"], "Current Hero");
            assert_eq!(value["level"], 42);
            assert_eq!(value["pvpTrophies"], 733);
        }
    }

    mod current_character_rename {
        use super::super::*;
        use actix_web::ResponseError;
        use diesel::sql_types::{Jsonb, Uuid as SqlUuid};
        use diesel::{QueryableByName, sql_query};
        use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};

        #[derive(QueryableByName)]
        struct StoredCharacter {
            #[diesel(sql_type = Jsonb)]
            character: Value,
            #[diesel(sql_type = Jsonb)]
            server_state: Value,
        }

        const SCHEMA: [&str; 2] = [
            "CREATE TABLE characters ( \
                 id UUID PRIMARY KEY, \
                 user_id UUID NOT NULL, \
                 character JSONB NOT NULL, \
                 server_state JSONB NOT NULL, \
                 town JSONB, \
                 source_alt_uuid UUID)",
            "CREATE TABLE arena_ai_mimics ( \
                 character_id UUID PRIMARY KEY REFERENCES characters(id) ON DELETE CASCADE)",
        ];

        async fn fixture() -> Option<AsyncPgConnection> {
            let url = std::env::var("TEST_DATABASE_URL").ok()?;
            let mut conn = AsyncPgConnection::establish(&url)
                .await
                .expect("TEST_DATABASE_URL is set but unreachable");
            conn.begin_test_transaction()
                .await
                .expect("could not open a test transaction");
            let schema = format!("t{}", Uuid::new_v4().simple());
            sql_query(format!("CREATE SCHEMA {schema}"))
                .execute(&mut conn)
                .await
                .unwrap();
            sql_query(format!("SET LOCAL search_path TO {schema}"))
                .execute(&mut conn)
                .await
                .unwrap();
            for stmt in SCHEMA {
                sql_query(stmt).execute(&mut conn).await.unwrap();
            }
            Some(conn)
        }

        macro_rules! db {
            () => {
                match fixture().await {
                    Some(c) => c,
                    None => {
                        eprintln!(
                            "SKIP: TEST_DATABASE_URL unset — current-character rename DB tests NOT verified"
                        );
                        return;
                    }
                }
            };
        }

        async fn seed_character(conn: &mut AsyncPgConnection, character: Value) -> (Uuid, Uuid) {
            let id = Uuid::new_v4();
            let user_id = Uuid::new_v4();
            sql_query(
                "INSERT INTO characters (id, user_id, character, server_state) \
                 VALUES ($1, $2, $3, '{}'::jsonb)",
            )
            .bind::<SqlUuid, _>(id)
            .bind::<SqlUuid, _>(user_id)
            .bind::<Jsonb, _>(character)
            .execute(conn)
            .await
            .unwrap();
            (id, user_id)
        }

        async fn stored(conn: &mut AsyncPgConnection, id: Uuid) -> StoredCharacter {
            sql_query("SELECT character, server_state FROM characters WHERE id = $1")
                .bind::<SqlUuid, _>(id)
                .get_result(conn)
                .await
                .unwrap()
        }

        #[test]
        fn validation_matches_the_web_alt_name_limits_plus_ai_reservation() {
            assert_eq!(
                normalise_current_character_name("  So\u{308}vnga\u{30a}rd  ").unwrap(),
                "Sövngård"
            );
            assert!(normalise_current_character_name("   ").is_err());
            assert!(normalise_current_character_name("Hero\nName").is_err());
            assert!(normalise_current_character_name("Hero\u{200b}Name").is_err());
            assert!(normalise_current_character_name("Fighter (AI)").is_err());
            assert!(normalise_current_character_name("(AI)").is_err());
        }

        /// Tracker #372: the client refuses a name over 16 UTF-16 units on the
        /// appearance screen's "Done", so "Tureduus Callidus" (17), set through
        /// this endpoint, locked its owner out of changing their look.
        #[test]
        fn names_follow_the_games_own_length_rule() {
            assert_eq!(
                normalise_current_character_name("Tureduus Callidu")
                    .unwrap()
                    .len(),
                16
            );
            assert_eq!(normalise_current_character_name("  Abc  ").unwrap(), "Abc");
            for long in [
                "Tureduus Callidus",
                "Arwald of Søvngård",
                "Jornicorn Fallibret",
                "Gretchen the Formidable",
            ] {
                assert!(normalise_current_character_name(long).is_err(), "{long}");
            }
            assert!(normalise_current_character_name("Ab").is_err());
        }

        #[test]
        fn names_use_only_the_games_characters() {
            for good in [
                "J'zargo-the_2nd",
                "Søvngård",
                "Мрсири",
                "AbĂ",
                "Abƒ",
                "AbЁ",
                "Abё",
                "Abÿ",
            ] {
                assert!(normalise_current_character_name(good).is_ok(), "{good}");
            }
            for bad in [
                "Мрշιрι",        // Armenian and Greek
                "\u{1f5e1}Sheo", // emoji
                "Sheo.grath",    // full stop
                "Sheo\u{101}g",  // ā: in the ranges, on the invalid list
                "Sheo\u{400}g",  // Ѐ: likewise
                "\u{202e}Sheogorath",
            ] {
                assert!(normalise_current_character_name(bad).is_err(), "{bad:?}");
            }
        }

        /// 253 characters: the asset's ranges minus its 507 invalid code points.
        /// A typo in a range changes this count.
        #[test]
        fn the_whitelist_is_exactly_the_games_253_characters() {
            let n = (0u32..=0xffff)
                .filter_map(char::from_u32)
                .filter(|&c| is_game_name_char(c))
                .count();
            assert_eq!(n, 253);
        }

        #[test]
        fn a_new_alt_name_is_held_to_the_same_rule() {
            assert_eq!(new_alt_requested_name(None), Ok(None));
            assert_eq!(new_alt_requested_name(Some("   ")), Ok(None));
            assert_eq!(
                new_alt_requested_name(Some(" Adventurer ")),
                Ok(Some("Adventurer".into()))
            );
            assert!(new_alt_requested_name(Some("Tureduus Callidus")).is_err());
            // The AI marker is reserved on new alts too (owner, 2026-11-16).
            assert!(new_alt_requested_name(Some("Ravena AI")).is_err());
            assert!(new_alt_requested_name(Some("Ravena-АІ")).is_err());
            assert!(new_alt_requested_name(Some("Kaiden")).is_ok());
        }

        #[test]
        fn a_website_rename_to_the_ai_marker_is_an_invalid_name() {
            // The prod case (2026-11-15 23:41, `…/characters/{id}/name`) and
            // look-alikes the game's own whitelist admits.
            for bad in [
                "Ravena AI",
                "Ravena Al",
                "Ravena A-I",
                "Ravena Aİ",
                "Ravena АІ",
                "AI Ravena",
            ] {
                assert!(normalise_current_character_name(bad).is_err(), "{bad:?}");
            }
            for good in ["Kaiden", "Aiwa", "Laila", "Ravena 3"] {
                assert!(normalise_current_character_name(good).is_ok(), "{good:?}");
            }
        }

        #[actix_web::test]
        async fn a_character_owned_by_someone_else_is_404() {
            let mut conn = db!();
            let (character_id, _owner) =
                seed_character(&mut conn, serde_json::json!({"name":"Hidden"})).await;
            let err =
                rename_current_character(&mut conn, character_id, Uuid::new_v4(), "Visible".into())
                    .await
                    .unwrap_err();
            assert_eq!(err.status_code(), StatusCode::NOT_FOUND);
        }

        #[actix_web::test]
        async fn a_real_character_opted_in_as_ai_can_still_be_renamed() {
            // arena_ai_mimics also lists a player's OWN character they ticked
            // "mimic as AI" for; the rename is theirs. Only "(AI)" copies are refused.
            let mut conn = db!();
            let (character_id, user_id) =
                seed_character(&mut conn, serde_json::json!({"name":"Borrowed"})).await;
            sql_query("INSERT INTO arena_ai_mimics (character_id) VALUES ($1)")
                .bind::<SqlUuid, _>(character_id)
                .execute(&mut conn)
                .await
                .unwrap();

            rename_current_character(&mut conn, character_id, user_id, "Mine".into())
                .await
                .expect("an opted-in real character renames");
        }

        #[actix_web::test]
        async fn an_existing_ai_suffixed_name_is_refused() {
            let mut conn = db!();
            let (character_id, user_id) =
                seed_character(&mut conn, serde_json::json!({"name":"Borrowed (AI)"})).await;
            let err = rename_current_character(&mut conn, character_id, user_id, "Mine".into())
                .await
                .unwrap_err();
            assert_eq!(err.status_code(), StatusCode::CONFLICT);
        }

        /// A test character keeps its label: renaming would drop " (TST)".
        #[actix_web::test]
        async fn a_test_character_cannot_be_renamed_away_from_its_label() {
            let mut conn = db!();
            let (character_id, user_id) =
                seed_character(&mut conn, serde_json::json!({"name":"HauDrauf (TST)"})).await;
            let err = rename_current_character(&mut conn, character_id, user_id, "HauDrauf".into())
                .await
                .unwrap_err();
            assert_eq!(err.status_code(), StatusCode::CONFLICT);
            assert_eq!(
                stored(&mut conn, character_id).await.character["name"],
                "HauDrauf (TST)"
            );
            assert!(
                normalise_current_character_name("Faker (TST)").is_err(),
                "nor can a player take it"
            );
        }

        #[actix_web::test]
        async fn success_updates_only_name_and_appends_reversible_audit() {
            let mut conn = db!();
            let (character_id, user_id) = seed_character(
                &mut conn,
                serde_json::json!({
                    "name": "Old Hero",
                    "level": 42,
                    "pvpTrophies": 700,
                    "futureField": {"kept": true}
                }),
            )
            .await;

            let response =
                rename_current_character(&mut conn, character_id, user_id, "New Hero".into())
                    .await
                    .unwrap();
            assert_eq!(
                response,
                SetCurrentCharacterNameResponse {
                    ok: true,
                    character_id,
                    name: "New Hero".into(),
                    previous_name: "Old Hero".into(),
                }
            );

            let row = stored(&mut conn, character_id).await;
            assert_eq!(row.character["name"], "New Hero");
            assert_eq!(row.character["level"], 42);
            assert_eq!(row.character["pvpTrophies"], 700);
            assert_eq!(
                row.character["futureField"],
                serde_json::json!({"kept": true})
            );
            assert_eq!(
                row.server_state["currentCharacterRenames"][0]["previousName"],
                "Old Hero"
            );
            assert_eq!(
                row.server_state["currentCharacterRenames"][0]["newName"],
                "New Hero"
            );
            assert!(
                row.server_state["currentCharacterRenames"][0]["renamedAtSecs"]
                    .as_i64()
                    .unwrap()
                    > 0
            );
        }
        // ---- Tracker #527: one player rename per cooldown ----

        const COOLDOWN: i64 = DEFAULT_RENAME_COOLDOWN_DAYS * 86_400;

        /// Put one rename on the audit, `days_ago` days back, in the shape rows
        /// written before the limit have (no `exempt` field).
        async fn renamed_days_ago(conn: &mut AsyncPgConnection, id: Uuid, days_ago: i64) {
            let at = arena_season::now_unix() - days_ago * 86_400;
            sql_query(
                "UPDATE characters SET server_state = jsonb_build_object( \
                   'currentCharacterRenames', jsonb_build_array(jsonb_build_object( \
                     'previousName', 'Before', 'newName', character->>'name', \
                     'renamedAtSecs', $2::bigint))) \
                 WHERE id = $1",
            )
            .bind::<SqlUuid, _>(id)
            .bind::<diesel::sql_types::BigInt, _>(at)
            .execute(conn)
            .await
            .unwrap();
        }

        #[test]
        fn the_next_rename_is_the_latest_counted_rename_plus_the_cooldown() {
            let state = serde_json::json!({"currentCharacterRenames": [
                {"previousName": "a", "newName": "b", "renamedAtSecs": 100},
                {"previousName": "b", "newName": "c", "renamedAtSecs": 300},
                {"previousName": "c", "newName": "d", "renamedAtSecs": 900, "exempt": true},
            ]});
            assert_eq!(next_rename_at_secs(&state, 1000), Some(1300));
            assert_eq!(
                next_rename_at_secs(&state, 0),
                None,
                "0 turns the limit off"
            );
            assert_eq!(next_rename_at_secs(&serde_json::json!({}), 1000), None);
            assert_eq!(DEFAULT_RENAME_COOLDOWN_DAYS, 30);
        }

        #[actix_web::test]
        async fn a_second_rename_within_the_cooldown_is_refused() {
            let mut conn = db!();
            let (id, user) = seed_character(&mut conn, serde_json::json!({"name":"First"})).await;
            rename_current_character(&mut conn, id, user, "Second".into())
                .await
                .expect("the first rename is free");
            let err = rename_current_character(&mut conn, id, user, "Yaskrava".into())
                .await
                .unwrap_err();
            assert_eq!(err.status_code(), StatusCode::TOO_MANY_REQUESTS);
            assert_eq!(err.error_code(), RENAME_TOO_SOON);
            let row = stored(&mut conn, id).await;
            assert_eq!(row.character["name"], "Second");
            assert_eq!(
                row.server_state["currentCharacterRenames"]
                    .as_array()
                    .unwrap()
                    .len(),
                1,
                "a refused rename is not audited"
            );
        }

        #[actix_web::test]
        async fn a_rename_from_before_the_rule_counts_and_expires_after_the_cooldown() {
            let mut conn = db!();
            let (id, user) = seed_character(&mut conn, serde_json::json!({"name":"Old"})).await;
            renamed_days_ago(&mut conn, id, 29).await;
            let err = rename_current_character(&mut conn, id, user, "New".into())
                .await
                .unwrap_err();
            assert_eq!(err.error_code(), RENAME_TOO_SOON);

            renamed_days_ago(&mut conn, id, 30).await;
            rename_current_character(&mut conn, id, user, "New".into())
                .await
                .expect("30 days on, the player may rename again");
            assert_eq!(stored(&mut conn, id).await.character["name"], "New");
        }

        #[actix_web::test]
        async fn an_exempt_rename_ignores_the_cooldown_and_does_not_start_one() {
            let mut conn = db!();
            let (id, user) = seed_character(&mut conn, serde_json::json!({"name":"Old"})).await;
            renamed_days_ago(&mut conn, id, 1).await;
            rename_current_character_as(&mut conn, id, user, "Admin Pick".into(), true, COOLDOWN)
                .await
                .expect("an admin is exempt");
            let row = stored(&mut conn, id).await;
            assert_eq!(
                row.server_state["currentCharacterRenames"][1]["exempt"],
                true
            );

            // A fresh character an admin renamed: the player's own rename is free.
            let (id2, user2) = seed_character(&mut conn, serde_json::json!({"name":"Fresh"})).await;
            rename_current_character_as(&mut conn, id2, user2, "Synced".into(), true, COOLDOWN)
                .await
                .unwrap();
            rename_current_character(&mut conn, id2, user2, "Players Own".into())
                .await
                .expect("an exempt rename does not start the cooldown");
        }

        #[actix_web::test]
        async fn a_zero_cooldown_turns_the_limit_off() {
            let mut conn = db!();
            let (id, user) = seed_character(&mut conn, serde_json::json!({"name":"Old"})).await;
            renamed_days_ago(&mut conn, id, 0).await;
            rename_current_character_as(&mut conn, id, user, "New".into(), false, 0)
                .await
                .expect("limit off");
        }
    }

    /// Tracker #482: renaming a town from the website.
    mod town_rename {
        use super::super::*;
        use actix_web::ResponseError;
        use diesel::sql_types::{Jsonb, Nullable, Uuid as SqlUuid};
        use diesel::{QueryableByName, sql_query};
        use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};

        #[derive(QueryableByName)]
        struct StoredTown {
            #[diesel(sql_type = Nullable<Jsonb>)]
            town: Option<Value>,
        }

        async fn fixture() -> Option<AsyncPgConnection> {
            let url = std::env::var("TEST_DATABASE_URL").ok()?;
            let mut conn = AsyncPgConnection::establish(&url)
                .await
                .expect("TEST_DATABASE_URL is set but unreachable");
            conn.begin_test_transaction().await.unwrap();
            let schema = format!("t{}", Uuid::new_v4().simple());
            sql_query(format!("CREATE SCHEMA {schema}"))
                .execute(&mut conn)
                .await
                .unwrap();
            sql_query(format!("SET LOCAL search_path TO {schema}"))
                .execute(&mut conn)
                .await
                .unwrap();
            sql_query(
                "CREATE TABLE characters (id UUID PRIMARY KEY, user_id UUID NOT NULL, \
                 character JSONB NOT NULL, server_state JSONB NOT NULL, town JSONB, \
                 source_alt_uuid UUID)",
            )
            .execute(&mut conn)
            .await
            .unwrap();
            Some(conn)
        }

        macro_rules! db {
            () => {
                match fixture().await {
                    Some(c) => c,
                    None => {
                        eprintln!(
                            "SKIP: TEST_DATABASE_URL unset — town rename DB tests NOT verified"
                        );
                        return;
                    }
                }
            };
        }

        async fn seed(conn: &mut AsyncPgConnection, town: Option<Value>) -> (Uuid, Uuid) {
            let (id, user_id) = (Uuid::new_v4(), Uuid::new_v4());
            sql_query(
                "INSERT INTO characters (id, user_id, character, server_state, town) \
                 VALUES ($1, $2, '{\"name\":\"Hero\"}'::jsonb, '{}'::jsonb, $3)",
            )
            .bind::<SqlUuid, _>(id)
            .bind::<SqlUuid, _>(user_id)
            .bind::<Nullable<Jsonb>, _>(town)
            .execute(conn)
            .await
            .unwrap();
            (id, user_id)
        }

        async fn stored(conn: &mut AsyncPgConnection, id: Uuid) -> Option<Value> {
            sql_query("SELECT town FROM characters WHERE id = $1")
                .bind::<SqlUuid, _>(id)
                .get_result::<StoredTown>(conn)
                .await
                .unwrap()
                .town
        }

        #[test]
        fn a_town_name_is_1_to_24_game_characters() {
            assert_eq!(normalise_town_name("  X  ").unwrap(), "X");
            assert_eq!(
                normalise_town_name("  So\u{308}vnga\u{30a}rd  ").unwrap(),
                "Sövngård"
            );
            let longest = "Abcdefghijklmnopqrstuvwx";
            assert_eq!(longest.len(), 24);
            assert_eq!(normalise_town_name(longest).unwrap(), longest);
            assert!(normalise_town_name("Abcdefghijklmnopqrstuvwxy").is_err());
            for bad in [
                "",
                "   ",
                "\u{1f5e1}Town",
                "Town.ville",
                "\u{202e}Town",
                "To\nwn",
            ] {
                assert!(normalise_town_name(bad).is_err(), "{bad:?}");
            }
        }

        #[actix_web::test]
        async fn another_users_town_is_404() {
            let mut conn = db!();
            let (id, _) = seed(&mut conn, Some(serde_json::json!({"name":"Old"}))).await;
            let err = rename_current_town(&mut conn, id, Uuid::new_v4(), "New".into())
                .await
                .unwrap_err();
            assert_eq!(err.status_code(), StatusCode::NOT_FOUND);
            assert_eq!(stored(&mut conn, id).await.unwrap()["name"], "Old");
        }

        #[actix_web::test]
        async fn a_town_not_yet_named_in_game_is_refused() {
            let mut conn = db!();
            for town in [
                None,
                Some(serde_json::json!({"name":"","validationFlags":0})),
            ] {
                let (id, user) = seed(&mut conn, town.clone()).await;
                let err = rename_current_town(&mut conn, id, user, "New".into())
                    .await
                    .unwrap_err();
                assert_eq!(err.status_code(), StatusCode::CONFLICT, "{town:?}");
                assert_eq!(stored(&mut conn, id).await, town);
            }
        }

        #[actix_web::test]
        async fn rename_sets_the_name_and_the_validated_bit_and_keeps_the_rest() {
            let mut conn = db!();
            let (id, user) = seed(
                &mut conn,
                Some(serde_json::json!({
                    "name": "moonbase", "validationFlags": 0, "level": 7,
                    "buildings": [{"type": 3}]
                })),
            )
            .await;
            let res = rename_current_town(&mut conn, id, user, "Søvngård Hold".into())
                .await
                .unwrap();
            assert_eq!(
                res,
                SetTownNameResponse {
                    ok: true,
                    character_id: id,
                    name: "Søvngård Hold".into(),
                    previous_name: "moonbase".into(),
                }
            );
            let town = stored(&mut conn, id).await.unwrap();
            assert_eq!(town["name"], "Søvngård Hold");
            assert_eq!(town["validationFlags"], 1, "the client re-validates a 0");
            assert_eq!(town["level"], 7);
            assert_eq!(town["buildings"], serde_json::json!([{"type": 3}]));
        }
    }

    // --- reassign-device: the containment, and what it must not touch -----
    //
    // This route may override a binding that `bind-device` refuses, so the two
    // properties that keep it safe are worth holding to account. Both are
    // asserted against the SOURCE, because the interesting failure is somebody
    // widening them later for convenience — exactly how the original guard grew
    // its hole.
    mod reassign_device_containment {
        const SRC: &str = include_str!("admin.rs");

        #[test]
        fn the_authority_is_scoped_to_addresses() {
            // An install hash is not something the capture platform allocated,
            // so it is not something this route may move — even with the token.
            let route = SRC
                .split("pub async fn reassign_device")
                .nth(1)
                .expect("reassign_device must exist");
            let body = &route[..route.find("\n}\n").unwrap_or(route.len())];
            assert!(
                body.contains("parse::<std::net::Ipv4Addr>()"),
                "reassign_device must refuse a device id that is not an IPv4 \
                 address; the platform's authority comes from having allocated \
                 the address and extends no further"
            );
            assert!(
                body.contains("REASSIGN_NOT_AN_ADDRESS"),
                "the non-address refusal must be its own error code, so a \
                 caller can tell it from a database failure"
            );
        }

        #[test]
        fn source_wg_ip_is_left_alone() {
            // Clearing it would make the row read as "seen on no tunnel", which
            // BIND_DEVICE_SQL treats as PERMISSIVE — handing the row to the next
            // claimant who asks. That is a worse bug than the one being fixed.
            assert!(
                !super::super::REASSIGN_DEVICE_SQL.contains("source_wg_ip"),
                "REASSIGN_DEVICE_SQL must not write source_wg_ip"
            );
        }

        #[test]
        fn it_reassigns_unconditionally_once_past_the_address_check() {
            // The whole point: no WHERE. If someone adds the bind-device guard
            // here, the statement silently stops fixing recycled addresses and
            // report #89 comes back with no error to show for it.
            let sql = super::super::REASSIGN_DEVICE_SQL;
            assert!(
                sql.contains("ON CONFLICT (device_id) DO UPDATE"),
                "must upsert"
            );
            assert!(
                !sql.to_ascii_uppercase().contains("WHERE"),
                "REASSIGN_DEVICE_SQL must have no WHERE — the address check in \
                 the handler is the guard, and a WHERE here would re-create the \
                 refusal this route exists to bypass"
            );
        }
    }

    // --- season rollover: the dry-run default ------------------------------
    //
    // `arena_season_rollover` zeroes every player's trophies. Its only
    // safeguard against doing that by accident is that `apply` must be
    // *explicitly* true — the handler's `if !body.apply { continue; }` sits
    // between the plan and the UPDATE. The doc comment promises that "a
    // missing or mistyped field reports what would happen and changes
    // nothing"; these tests hold that promise to account, because the cost of
    // it silently becoming false is every player's standing.
    //
    // Scope: this covers the request half — how `apply` is decoded. The
    // handler's guard itself needs a live DB and is not exercised here.
    mod season_rollover_defaults {
        use super::super::{SEASON_CHARACTER_UPDATE_SQL, SeasonRolloverRequest};

        #[test]
        fn a_real_rollover_clears_the_previous_seasons_promotion_ledger() {
            assert!(
                SEASON_CHARACTER_UPDATE_SQL
                    .contains("server_state = server_state - 'arenaPromotionLootGrants'"),
                "the threshold ledger is season-scoped and must reset with cups"
            );
            assert!(
                SEASON_CHARACTER_UPDATE_SQL.contains("- 'arenaPromotionItemRepairs'"),
                "per-item repair keys are season-scoped too"
            );
        }

        #[test]
        fn an_empty_body_is_a_dry_run() {
            let r: SeasonRolloverRequest = serde_json::from_str("{}").unwrap();
            assert!(!r.apply, "POST with `{{}}` must not write");
        }

        #[test]
        fn an_absent_body_is_a_dry_run() {
            // The handler does `body.map(..).unwrap_or_default()`, so a
            // bodyless POST lands on Default.
            assert!(
                !SeasonRolloverRequest::default().apply,
                "a bodyless POST must not write"
            );
        }

        #[test]
        fn a_mistyped_apply_field_is_a_dry_run() {
            // The exact footgun the doc comment names: someone types `aply`
            // (or `Apply`, or `apply_now`) and expects a wipe. They must get
            // a report instead. If anyone adds `deny_unknown_fields` this
            // becomes a 400 — also safe, but this test would then need
            // rewriting rather than deleting.
            for typo in [
                r#"{"aply":true}"#,
                r#"{"Apply":true}"#,
                r#"{"apply_now":true}"#,
            ] {
                let r: SeasonRolloverRequest = serde_json::from_str(typo)
                    .unwrap_or_else(|e| panic!("{typo} should parse or 400, got {e}"));
                assert!(!r.apply, "{typo} must not arm the wipe");
            }
        }

        #[test]
        fn apply_true_is_the_only_thing_that_arms_it() {
            // The positive control. Without this the three tests above would
            // still pass if `apply` were hard-wired to false, and the
            // endpoint would be silently inert rather than safe.
            let r: SeasonRolloverRequest = serde_json::from_str(r#"{"apply":true}"#).unwrap();
            assert!(r.apply, "an explicit `apply: true` must still work");
        }

        #[test]
        fn apply_is_not_coerced_from_a_truthy_string_or_number() {
            // serde is strict about this, but the assertion pins it: a config
            // templating layer that stringifies booleans must fail loudly,
            // not arm a wipe.
            for loose in [r#"{"apply":"true"}"#, r#"{"apply":1}"#] {
                assert!(
                    serde_json::from_str::<SeasonRolloverRequest>(loose).is_err(),
                    "{loose} must be rejected, never read as true"
                );
            }
        }
    }

    mod season_award_grant_defaults {
        use super::super::{
            GrantSeasonAwardsRequest, award_reward_is_supported, award_reward_key,
            default_award_grant_limit,
        };
        use blades_lib::economy::RewardGrant;

        #[test]
        fn an_empty_or_absent_body_cannot_grant() {
            let empty: GrantSeasonAwardsRequest = serde_json::from_str("{}").unwrap();
            assert!(!empty.apply);
            assert!(!GrantSeasonAwardsRequest::default().apply);
            assert!(empty.rewards.is_empty());
        }

        #[test]
        fn batches_start_small_and_keys_are_unambiguous() {
            assert_eq!(default_award_grant_limit(), 5);
            assert_eq!(
                award_reward_key("guild_rank", "top100"),
                "guild_rank:top100"
            );
            assert_eq!(
                award_reward_key("arena_reached", "arena2_level4"),
                "arena_reached:arena2_level4"
            );
        }

        #[test]
        fn town_xp_is_rejected_instead_of_partly_granted() {
            let mut reward = RewardGrant::default();
            reward.town_xp = 1;
            assert!(!award_reward_is_supported(&reward));
            reward.town_xp = 0;
            assert!(award_reward_is_supported(&reward));
        }
    }

    use super::*;
    use blades_lib::user_data::{
        CompleteCharacter, CompleteCharacterData, CompleteInventory, CompleteWallet,
    };

    /// The wire contract: a representative camelCase JSON body deserializes
    /// into `ImportCharacterRequest` with the four `blades_lib` parts intact.
    ///
    /// We build the body by serializing the library defaults (so the test
    /// stays in lockstep with the real serde shapes of each part) and only
    /// hand-write the `userId` and a couple of character fields we then assert.
    #[test]
    fn import_request_deserializes_from_wire_json() {
        let user_id = Uuid::parse_str("11111111-2222-3333-4444-555555555555").unwrap();

        let mut character = CompleteCharacter::default();
        character.name = "DevSeed".to_string();
        character.level = 42;

        let body = serde_json::json!({
            "userId": user_id,
            "character": character,
            "data": CompleteCharacterData::default(),
            "inventory": {
                "backpack": serde_json::to_value(blades_lib::user_data::Backpack::default()).unwrap(),
                "loadout": serde_json::to_value(blades_lib::user_data::Loadout::default()).unwrap(),
                "treasury": serde_json::to_value(blades_lib::user_data::Treasury::default()).unwrap(),
                "overflowTreasury": serde_json::to_value(blades_lib::user_data::Treasury::default()).unwrap(),
                "backpackVersion": 1,
                "treasuryVersion": 0,
            },
            "wallet": CompleteWallet::default(),
        });

        let parsed: ImportCharacterRequest =
            serde_json::from_value(body).expect("representative import body must deserialize");

        assert_eq!(parsed.user_id, user_id);
        assert_eq!(parsed.character.name, "DevSeed");
        assert_eq!(parsed.character.level, 42);
        // sanity: the other parts round-tripped into their concrete types.
        assert_eq!(parsed.inventory.backpack_version, 1);
        let _: CompleteInventory = parsed.inventory;
        let _: CompleteWallet = parsed.wallet;
        let _: CompleteCharacterData = parsed.data;
    }

    #[test]
    fn a_season_starts_when_it_goes_live_not_when_it_was_scheduled() {
        // NBS-2: scheduled 21:14:40, activated 16:10:04 — early.
        assert_eq!(
            activated_starts_at(1_791_148_480, 1_791_130_204),
            1_791_130_204
        );
        // Activated after its scheduled start — late.
        assert_eq!(
            activated_starts_at(1_791_148_480, 1_791_150_000),
            1_791_150_000
        );
    }

    #[test]
    fn late_import_enters_the_active_season_at_zero_cups() {
        let old_season = Uuid::parse_str("aaaaaaaa-1111-2222-3333-444444444444").unwrap();
        let live_season = Uuid::parse_str("bbbbbbbb-1111-2222-3333-444444444444").unwrap();
        let season = season_store::SeasonRow {
            id: live_season,
            number: 2,
            name: "September 2026".into(),
            starts_at: 1_788_220_800,
            ends_at: 1_790_812_800,
            status: "active".into(),
            scoring: "shipped".into(),
            reset_rule: "hard_reset".into(),
            created_at: 1_788_220_700,
            ended_at: None,
        };
        let mut character = CompleteCharacter::default();
        character.pvp_season_id = old_season;
        character.pvp_trophies = 1_432;
        character.matchmaking_pvp_trophies = 1_510;
        character.number_pvp_match_played = 27;
        character.pvp_winning_streak = 4;

        assert!(align_import_with_active_season(
            &mut character,
            Some(&season)
        ));
        assert_eq!(character.pvp_season_id, live_season);
        assert_eq!(character.pvp_trophies, 0);
        assert_eq!(character.matchmaking_pvp_trophies, 0);
        assert_eq!(character.number_pvp_match_played, 0);
        assert_eq!(character.pvp_winning_streak, 0);
        let old_season_key = old_season.to_string();
        assert!(
            character
                .pvp_season_history
                .get(old_season_key.as_str())
                .is_some(),
            "the inherited standings are archived rather than discarded"
        );
    }

    /// d222 clears the avatar when a character rolls into a new season, but an
    /// import is not a season start: the chosen avatar travels with it.
    #[test]
    fn an_import_into_the_active_season_keeps_its_avatar() {
        let season = season_store::SeasonRow {
            id: Uuid::parse_str("bbbbbbbb-1111-2222-3333-444444444444").unwrap(),
            number: 2,
            name: "September 2026".into(),
            starts_at: 1_788_220_800,
            ends_at: 1_790_812_800,
            status: "active".into(),
            scoring: "shipped".into(),
            reset_rule: "hard_reset".into(),
            created_at: 1_788_220_700,
            ended_at: None,
        };
        let avatar = Uuid::parse_str("b835baa3-ce6e-4e89-9240-fa4f37ccd977").unwrap();
        let mut character = CompleteCharacter::default();
        character.pvp_season_id = Uuid::parse_str("aaaaaaaa-1111-2222-3333-444444444444").unwrap();
        character.avatar_icon_id = Some(avatar);

        assert!(align_import_with_active_season(
            &mut character,
            Some(&season)
        ));
        assert_eq!(character.avatar_icon_id, Some(avatar));
    }

    #[test]
    fn reimport_on_the_same_season_preserves_live_progress() {
        let live_season = Uuid::parse_str("bbbbbbbb-1111-2222-3333-444444444444").unwrap();
        let season = season_store::SeasonRow {
            id: live_season,
            number: 2,
            name: "September 2026".into(),
            starts_at: 1_788_220_800,
            ends_at: 1_790_812_800,
            status: "active".into(),
            scoring: "shipped".into(),
            reset_rule: "hard_reset".into(),
            created_at: 1_788_220_700,
            ended_at: None,
        };
        let mut character = CompleteCharacter::default();
        character.pvp_season_id = live_season;
        character.pvp_trophies = 77;
        character.number_pvp_match_played = 2;

        assert!(!align_import_with_active_season(
            &mut character,
            Some(&season)
        ));
        assert_eq!(character.pvp_trophies, 77);
        assert_eq!(character.number_pvp_match_played, 2);
    }

    /// `new-flags` is renamed (dash, not camelCase). Make sure a body using the
    /// real key deserializes and round-trips through `CompleteCharacterData`.
    #[test]
    fn data_part_accepts_new_flags_dash_key() {
        let body = serde_json::json!({
            "userId": "11111111-2222-3333-4444-555555555555",
            "character": CompleteCharacter::default(),
            "data": {
                "customization": { "CharacterUID": "abc" },
                "new-flags": { "seen_intro": true },
                "dialog": {}
            },
            "inventory": {
                "backpack": serde_json::to_value(blades_lib::user_data::Backpack::default()).unwrap(),
                "loadout": serde_json::to_value(blades_lib::user_data::Loadout::default()).unwrap(),
                "treasury": serde_json::to_value(blades_lib::user_data::Treasury::default()).unwrap(),
                "overflowTreasury": serde_json::to_value(blades_lib::user_data::Treasury::default()).unwrap(),
                "backpackVersion": 1,
                "treasuryVersion": 0,
            },
            "wallet": CompleteWallet::default(),
        });

        let parsed: ImportCharacterRequest =
            serde_json::from_value(body).expect("body with new-flags must deserialize");
        assert_eq!(parsed.data.new_flags["seen_intro"], serde_json::json!(true));
    }

    /// The inert parts of an import body, so the quest tests below show only
    /// what they are about.
    fn body_without_quests() -> serde_json::Value {
        serde_json::json!({
            "userId": "11111111-2222-3333-4444-555555555555",
            "character": CompleteCharacter::default(),
            "data": CompleteCharacterData::default(),
            "inventory": {
                "backpack": serde_json::to_value(blades_lib::user_data::Backpack::default()).unwrap(),
                "loadout": serde_json::to_value(blades_lib::user_data::Loadout::default()).unwrap(),
                "treasury": serde_json::to_value(blades_lib::user_data::Treasury::default()).unwrap(),
                "overflowTreasury": serde_json::to_value(blades_lib::user_data::Treasury::default()).unwrap(),
                "backpackVersion": 1,
                "treasuryVersion": 0,
            },
            "wallet": CompleteWallet::default(),
        })
    }

    /// Report #58: transferred characters arrived with an empty `quests` table,
    /// so `get_quests` returned `quests: []` and the in-game quest map was
    /// blank. The import body must carry the captured story quests.
    ///
    /// The fixture is a verbatim entry from a real pre-shutdown capture of
    /// `GET /characters/{id}/quests` (capture 462), not an invented shape —
    /// including the `difficultyLevel: -1` that marks a story quest and the
    /// `questId == gldQuestId` identity retail used for them.
    #[test]
    fn import_request_carries_captured_story_quests() {
        let quest_id = "159bc1e7-454c-4e2a-90cf-e200c74b961a";
        let objective_id = "64b2ac8f-9500-4101-b25b-87b41df1b6d7";

        let mut body = body_without_quests();
        body["quests"] = serde_json::json!([{
            "questId": quest_id,
            "version": 2,
            "type": "NORMAL",
            "objectiveStatuses": {
                objective_id: { "status": "Active", "progress": 0.0, "completed": false }
            },
            "difficultyLevel": -1,
            "seed": 485975867u64,
            "gldQuestId": quest_id,
            "completed": false,
        }]);

        let parsed: ImportCharacterRequest =
            serde_json::from_value(body).expect("a captured quests array must deserialize");

        assert_eq!(parsed.quests.len(), 1, "the captured quest must survive");
        let q = &parsed.quests[0];
        assert_eq!(q.quest_id, Uuid::parse_str(quest_id).unwrap());
        assert_eq!(q.quest.gld_quest_id, Uuid::parse_str(quest_id).unwrap());
        assert_eq!(q.quest.seed, serde_json::Number::from(485975867));
        // -1 is what retail sends for story quests; jobs carry a real difficulty.
        assert_eq!(q.quest.difficulty_level, -1);
        assert!(!q.quest.completed);
        assert_eq!(
            q.quest.objective_statuses.len(),
            1,
            "objective progress must not be dropped — it is what the map draws"
        );
    }

    /// Report #59: ONE quest with a value the schema could not read rejected the
    /// entire `import-character` body, and the player could not transfer his
    /// character at all. A quest we cannot parse must cost that quest only.
    ///
    /// The bad entry here is the real shape that caused it — a quest whose
    /// `seed` is not representable — alongside two good ones.
    #[test]
    fn an_unreadable_quest_does_not_reject_the_character() {
        let good = |id: &str| {
            serde_json::json!({
                "questId": id, "version": 2, "type": "NORMAL",
                "objectiveStatuses": {}, "difficultyLevel": -1, "seed": 485975867,
                "gldQuestId": id, "completed": false,
            })
        };
        let mut body = body_without_quests();
        body["quests"] = serde_json::json!([
            good("159bc1e7-454c-4e2a-90cf-e200c74b961a"),
            // unreadable: `seed` is a string, not a number
            {
                "questId": "334e582f-95ba-4263-b381-ac6d91eabe92",
                "version": 2, "type": "NORMAL", "objectiveStatuses": {},
                "difficultyLevel": -1, "seed": "not-a-number",
                "gldQuestId": "334e582f-95ba-4263-b381-ac6d91eabe92",
                "completed": false,
            },
            good("378307c6-0a23-41f8-b721-5282fa0a8a2b"),
        ]);

        let parsed: ImportCharacterRequest = serde_json::from_value(body)
            .expect("one unreadable quest must not reject the whole character");
        assert_eq!(parsed.quests.len(), 2, "the two readable quests survive");
        // And the character itself is intact — the point of the whole change.
        assert_eq!(
            parsed.user_id.to_string(),
            "11111111-2222-3333-4444-555555555555"
        );
    }

    /// A quest missing a required field is dropped, not defaulted into
    /// something wrong.
    #[test]
    fn a_quest_missing_a_required_field_is_dropped() {
        let mut body = body_without_quests();
        body["quests"] = serde_json::json!([{ "questId": "159bc1e7-454c-4e2a-90cf-e200c74b961a" }]);
        let parsed: ImportCharacterRequest = serde_json::from_value(body).unwrap();
        assert!(parsed.quests.is_empty());
    }

    /// Leniency applies ONLY to the quest list. A character whose own parts are
    /// unreadable is not importable, and must still be refused.
    #[test]
    fn a_broken_character_part_is_still_refused() {
        let mut body = body_without_quests();
        body["wallet"] = serde_json::json!("not a wallet");
        let r: Result<ImportCharacterRequest, _> = serde_json::from_value(body);
        assert!(r.is_err(), "a malformed wallet must still fail the import");
    }

    /// Older capture-side callers send no `quests` key at all. They must keep
    /// working and simply seed nothing, rather than failing the whole import.
    #[test]
    fn import_request_without_quests_still_deserializes() {
        let parsed: ImportCharacterRequest = serde_json::from_value(body_without_quests())
            .expect("a body predating the quests field must still deserialize");
        assert!(parsed.quests.is_empty());
        assert!(parsed.dungeon_generated_data_list.is_empty());
    }

    /// Captures `log` records so a test can assert that something was
    /// REPORTED, not merely that it returned the right status.
    ///
    /// Only one logger may be installed per process, so this installs once and
    /// hands out an exclusive lease; `start()` returns `None` if some other
    /// logger got there first, which the caller must treat as a skip rather
    /// than a pass. The lease serialises capturing tests against each other so
    /// one cannot drain another's records.
    mod log_capture {
        use std::sync::{Mutex, MutexGuard, Once, OnceLock};

        static RECORDS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
        static LEASE: Mutex<()> = Mutex::new(());
        static INSTALL: Once = Once::new();

        fn records() -> &'static Mutex<Vec<String>> {
            RECORDS.get_or_init(|| Mutex::new(Vec::new()))
        }

        struct Capture;
        impl log::Log for Capture {
            fn enabled(&self, _: &log::Metadata<'_>) -> bool {
                true
            }
            fn log(&self, r: &log::Record<'_>) {
                records()
                    .lock()
                    .unwrap()
                    .push(format!("{} {}", r.level(), r.args()));
            }
            fn flush(&self) {}
        }

        pub struct Lease(#[allow(dead_code)] MutexGuard<'static, ()>);

        impl Lease {
            /// Everything logged since the lease began.
            pub fn take(&self) -> Vec<String> {
                std::mem::take(&mut *records().lock().unwrap())
            }
        }

        /// Install the capturing logger and clear the buffer, or `None` if this
        /// process's logger is not ours.
        ///
        /// The control probe matters: `set_boxed_logger` failing is not the only
        /// way to end up capturing nothing, so we prove the pipe works by
        /// pushing a record through it before letting the test rely on it.
        /// Without that, "no records" and "logger not installed" are the same
        /// observation, and the test would report a defect that is not there.
        pub fn start() -> Option<Lease> {
            let guard = LEASE.lock().unwrap_or_else(|e| e.into_inner());
            INSTALL.call_once(|| {
                if log::set_boxed_logger(Box::new(Capture)).is_ok() {
                    log::set_max_level(log::LevelFilter::Trace);
                }
            });
            records().lock().unwrap().clear();
            log::warn!("log-capture control probe");
            let works = records()
                .lock()
                .unwrap()
                .iter()
                .any(|l| l.contains("log-capture control probe"));
            records().lock().unwrap().clear();
            works.then_some(Lease(guard))
        }
    }

    // --- device claims: who may bind, and who may see -----------------------
    //
    // These run the REAL statements — `BIND_DEVICE_SQL` and
    // `RECENT_DEVICES_SQL`, imported from the handlers rather than retyped —
    // against a real Postgres. That is deliberate. The whole guard is a SQL
    // `WHERE` clause and a rows-affected count; a test that re-implemented the
    // rule in Rust would pass just as happily with the guard deleted from the
    // statement the server actually sends, which is the failure mode this
    // repo has shipped before.
    //
    // Each test runs inside its own throwaway schema, in a transaction that is
    // never committed, so they leave nothing behind and can run concurrently.
    //
    // They need a database. CI provides one (see .github/workflows/ci.yml);
    // locally, set TEST_DATABASE_URL. Without it they SKIP rather than fail —
    // and `bind_sql_still_carries_its_guard` below is the backstop that fails
    // loudly if someone strips the guard while the DB tests are skipped.
    /// Character versioning: the snapshot an import takes before it overwrites,
    /// and the restore that puts one back.
    ///
    /// These are DB tests for the same reason the device-claim ones are: the
    /// thing that can break is the SQL and the column mapping, and a mock of
    /// either would be a mock of the part being tested. They SKIP without
    /// TEST_DATABASE_URL (CI provides one) rather than failing.
    mod character_versions {
        use super::super::{
            MAX_ALTS_PER_USER, NewAltRequest, SwitchAltRequest, apply_new_alt, apply_restore,
            apply_switch_alt, import_parks_quests, refuse_unless_new_alt, snapshot_character,
            snapshot_fallback_alt,
        };
        use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
        use uuid::Uuid;

        /// `characters` and `character_versions` as the migrations define them.
        /// One statement per entry: Postgres refuses to prepare several at once.
        const SCHEMA: [&str; 5] = [
            "CREATE TABLE users ( \
                 id UUID PRIMARY KEY, \
                 secret_id UUID UNIQUE NOT NULL, \
                 data JSONB NOT NULL)",
            "CREATE TABLE characters ( \
                 id UUID PRIMARY KEY, \
                 user_id UUID NOT NULL, \
                 character JSONB NOT NULL, \
                 data JSONB NOT NULL, \
                 inventory JSONB NOT NULL, \
                 wallet JSONB NOT NULL, \
                 town JSONB, \
                 server_state JSONB NOT NULL DEFAULT '{}'::jsonb, \
                 source_alt_uuid UUID)",
            // As production has it: the quest-table migration plus the
            // dungeon_state / initial_state columns added after it.
            "CREATE TABLE quests ( \
                 id UUID NOT NULL, \
                 character_id UUID NOT NULL REFERENCES characters(id), \
                 info JSONB NOT NULL, \
                 generated_data JSONB NOT NULL, \
                 dungeon_state JSONB, \
                 initial_state JSONB, \
                 PRIMARY KEY (id, character_id))",
            "CREATE TABLE character_versions ( \
                 id UUID PRIMARY KEY, \
                 character_id UUID NOT NULL, \
                 user_id UUID NOT NULL, \
                 source_alt_uuid UUID, \
                 name TEXT NOT NULL DEFAULT '', \
                 level INTEGER NOT NULL DEFAULT 0, \
                 character JSONB NOT NULL, \
                 data JSONB NOT NULL, \
                 inventory JSONB NOT NULL, \
                 wallet JSONB NOT NULL, \
                 town JSONB, \
                 server_state JSONB NOT NULL, \
                 reason TEXT NOT NULL DEFAULT 'import', \
                 saved_at BIGINT NOT NULL DEFAULT EXTRACT(EPOCH FROM now())::bigint)",
            "CREATE TABLE device_bindings ( \
                 device_id TEXT PRIMARY KEY, \
                 user_id UUID, \
                 last_seen TIMESTAMPTZ NOT NULL DEFAULT now(), \
                 bound_at TIMESTAMPTZ, \
                 active_alt_uuid UUID)",
        ];

        /// The unique-character-names migration (registry + commit-time check).
        const NAMES_MIGRATION: &str = concat!(
            include_str!("../../migrations/2026-11-16-000000-0000_unique_character_names/up.sql"),
            "\n",
            include_str!(
                "../../migrations/2026-11-16-000001-0000_unique_names_holder_check/up.sql"
            ),
            "\n",
            include_str!("../../migrations/2026-11-16-000002-0000_ai_copy_users/up.sql"),
            "\n",
            // Lock children out of the registry; "(TST)" exempt (2026-11-24). The
            // table it reads comes from `testchar::apply_migration_for_tests`.
            include_str!("../../migrations/2026-11-24-000001-0000_dev_alt_locks_names/up.sql"),
        );

        async fn fixture() -> Option<AsyncPgConnection> {
            let mut conn = fixture_without_names().await?;
            diesel_async::SimpleAsyncConnection::batch_execute(&mut conn, NAMES_MIGRATION)
                .await
                .unwrap();
            Some(conn)
        }

        async fn fixture_without_names() -> Option<AsyncPgConnection> {
            let url = std::env::var("TEST_DATABASE_URL").ok()?;
            let mut conn = AsyncPgConnection::establish(&url)
                .await
                .expect("TEST_DATABASE_URL is set but unreachable");
            conn.begin_test_transaction()
                .await
                .expect("could not open a test transaction");
            let schema = format!("t{}", Uuid::new_v4().simple());
            diesel::sql_query(format!("CREATE SCHEMA {schema}"))
                .execute(&mut conn)
                .await
                .unwrap();
            diesel::sql_query(format!("SET LOCAL search_path TO {schema}"))
                .execute(&mut conn)
                .await
                .unwrap();
            for stmt in SCHEMA {
                diesel::sql_query(stmt).execute(&mut conn).await.unwrap();
            }
            // The event tables, as their migration creates them: a switch parks
            // their rows with the outgoing alt (#334).
            diesel_async::SimpleAsyncConnection::batch_execute(
                &mut conn,
                include_str!(
                    "../../migrations/2026-09-04-000000-0000_add_event_quest_tables/up.sql"
                ),
            )
            .await
            .unwrap();
            // Everything else an alt owns (owner decision 2026-10-10), and the
            // arena history that is stamped with its alt — real migrations, in
            // order, ending with the one that adds the alt columns.
            for ddl in super::super::ALT_ROW_TABLE_MIGRATIONS.into_iter().chain([
                include_str!("../../migrations/2026-06-16-000000-0000_add_arena_matches/up.sql"),
                include_str!("../../migrations/2026-07-25-000000-0000_add_arena_match_results/up.sql"),
                include_str!(
                    "../../migrations/2026-09-28-000000-0000_add_arena_match_results_h2h_flag/up.sql"
                ),
                include_str!("../../migrations/2026-09-05-000000-0000_add_arena_seasons/up.sql"),
                include_str!(
                    "../../migrations/2026-10-10-000000-0000_alts_own_arena_history/up.sql"
                ),
            ]) {
                diesel_async::SimpleAsyncConnection::batch_execute(&mut conn, ddl)
                    .await
                    .unwrap();
            }
            crate::testchar::apply_migration_for_tests(&mut conn).await;
            Some(conn)
        }

        macro_rules! db {
            () => {
                match fixture().await {
                    Some(c) => c,
                    None => {
                        eprintln!(
                            "SKIP: TEST_DATABASE_URL unset — character versioning NOT verified"
                        );
                        return;
                    }
                }
            };
        }

        /// A live character row. `server_state` carries a claimed gift so the
        /// tests can tell a real copy from a default one.
        async fn seed_character(
            conn: &mut AsyncPgConnection,
            name: &str,
            level: i64,
            gold: i64,
        ) -> (Uuid, Uuid) {
            seed_character_on_alt(conn, name, level, gold, None).await
        }

        /// Same, but the live row knows which alt it is — the state after an
        /// import that sent `sourceAltUuid`.
        async fn seed_character_on_alt(
            conn: &mut AsyncPgConnection,
            name: &str,
            level: i64,
            gold: i64,
            alt: Option<Uuid>,
        ) -> (Uuid, Uuid) {
            let (id, user_id) = (Uuid::new_v4(), Uuid::new_v4());
            diesel::sql_query(
                "INSERT INTO characters \
                   (id, user_id, character, data, inventory, wallet, town, server_state) \
                 VALUES ($1, $2, $3::jsonb, '{\"marker\":\"data\"}'::jsonb, \
                         '{\"backpackVersion\":7}'::jsonb, $4::jsonb, \
                         '{\"marker\":\"town\"}'::jsonb, \
                         '{\"claimedGifts\":[\"ebony-mail\"]}'::jsonb)",
            )
            .bind::<diesel::sql_types::Uuid, _>(id)
            .bind::<diesel::sql_types::Uuid, _>(user_id)
            .bind::<diesel::sql_types::Text, _>(
                serde_json::json!({"name": name, "level": level}).to_string(),
            )
            .bind::<diesel::sql_types::Text, _>(serde_json::json!({"gold": gold}).to_string())
            .execute(conn)
            .await
            .unwrap();
            if alt.is_some() {
                diesel::sql_query("UPDATE characters SET source_alt_uuid = $2 WHERE id = $1")
                    .bind::<diesel::sql_types::Uuid, _>(id)
                    .bind::<diesel::sql_types::Nullable<diesel::sql_types::Uuid>, _>(alt)
                    .execute(conn)
                    .await
                    .unwrap();
            }
            (id, user_id)
        }

        #[derive(diesel::QueryableByName)]
        struct VersionRow {
            #[diesel(sql_type = diesel::sql_types::Text)]
            name: String,
            #[diesel(sql_type = diesel::sql_types::Integer)]
            level: i32,
            #[diesel(sql_type = diesel::sql_types::Text)]
            reason: String,
            #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
            source_alt_uuid: Option<Uuid>,
            #[diesel(sql_type = diesel::sql_types::Jsonb)]
            server_state: serde_json::Value,
            #[diesel(sql_type = diesel::sql_types::Jsonb)]
            inventory: serde_json::Value,
            #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Jsonb>)]
            town: Option<serde_json::Value>,
        }

        async fn version(conn: &mut AsyncPgConnection, id: Uuid) -> VersionRow {
            diesel::sql_query(
                "SELECT name, level, reason, source_alt_uuid, server_state, inventory, town \
                   FROM character_versions WHERE id = $1",
            )
            .bind::<diesel::sql_types::Uuid, _>(id)
            .get_result(conn)
            .await
            .unwrap()
        }

        #[derive(diesel::QueryableByName)]
        struct LiveRow {
            #[diesel(sql_type = diesel::sql_types::Jsonb)]
            character: serde_json::Value,
            #[diesel(sql_type = diesel::sql_types::Jsonb)]
            wallet: serde_json::Value,
            #[diesel(sql_type = diesel::sql_types::Jsonb)]
            server_state: serde_json::Value,
        }

        async fn live(conn: &mut AsyncPgConnection, id: Uuid) -> LiveRow {
            diesel::sql_query(
                "SELECT character, wallet, server_state FROM characters WHERE id = $1",
            )
            .bind::<diesel::sql_types::Uuid, _>(id)
            .get_result(conn)
            .await
            .unwrap()
        }

        /// The whole point: what the import is about to destroy is kept, blob
        /// for blob, with the picker's name and level filled in.
        #[tokio::test]
        async fn a_snapshot_is_the_row_kept_verbatim() {
            let mut c = db!();
            let (cid, uid) = seed_character(&mut c, "Taheen", 72, 4200).await;
            let alt = Uuid::new_v4();

            let vid = snapshot_character(&mut c, cid, uid, Some(alt), "import", false)
                .await
                .unwrap();
            let v = version(&mut c, vid).await;

            assert_eq!(v.name, "Taheen");
            assert_eq!(v.level, 72);
            assert_eq!(v.reason, "import");
            assert_eq!(v.source_alt_uuid, Some(alt));
            assert_eq!(v.inventory["backpackVersion"], 7);
            assert_eq!(v.town, Some(serde_json::json!({"marker": "town"})));
        }

        /// CONTROL for the trap this helper was written around: `server_state`
        /// is read with its own SELECT rather than reconstructed from the
        /// model, because a default would archive an EMPTY one and silently
        /// lose every gift claim and shop purchase count in the snapshot.
        ///
        /// Without this assertion the feature would look like it worked right
        /// up until somebody restored and found their gifts claimable again.
        #[tokio::test]
        async fn a_snapshot_keeps_server_state_rather_than_a_default() {
            let mut c = db!();
            let (cid, uid) = seed_character(&mut c, "Flappety", 30, 10).await;

            let vid = snapshot_character(&mut c, cid, uid, None, "import", false)
                .await
                .unwrap();

            assert_eq!(
                version(&mut c, vid).await.server_state,
                serde_json::json!({"claimedGifts": ["ebony-mail"]}),
                "server_state must be the live one, not an empty default"
            );
        }

        /// A caller that does not know the alt still gets its version kept —
        /// only the grouping is lost, never the data.
        #[tokio::test]
        async fn a_version_without_an_alt_id_is_still_kept() {
            let mut c = db!();
            let (cid, uid) = seed_character(&mut c, "Swanne", 100, 0).await;
            let vid = snapshot_character(&mut c, cid, uid, None, "import", false)
                .await
                .unwrap();
            assert_eq!(version(&mut c, vid).await.source_alt_uuid, None);
        }

        /// Versions accumulate. Two imports on consecutive days must leave two
        /// recoverable points, not one — RonnieRaider's case exactly.
        #[tokio::test]
        async fn every_import_adds_a_version_it_does_not_replace_one() {
            let mut c = db!();
            let (cid, uid) = seed_character(&mut c, "Ronnie", 40, 100).await;

            let first = snapshot_character(&mut c, cid, uid, None, "import", false)
                .await
                .unwrap();
            // Whatever the day of play did, here a level-up.
            diesel::sql_query(
                "UPDATE characters SET character = '{\"name\":\"Ronnie\",\"level\":41}'::jsonb \
                 WHERE id = $1",
            )
            .bind::<diesel::sql_types::Uuid, _>(cid)
            .execute(&mut c)
            .await
            .unwrap();
            let second = snapshot_character(&mut c, cid, uid, None, "import", false)
                .await
                .unwrap();

            assert_ne!(first, second);
            assert_eq!(version(&mut c, first).await.level, 40);
            assert_eq!(version(&mut c, second).await.level, 41);
        }

        /// Going back to an alt restores it — and the level it is restored at
        /// is the one it was kept at, not the one that was live.
        #[tokio::test]
        async fn restoring_puts_the_kept_row_back() {
            let mut c = db!();
            let (cid, uid) = seed_character(&mut c, "Taheen", 72, 4200).await;
            let kept = snapshot_character(&mut c, cid, uid, None, "import", false)
                .await
                .unwrap();

            // A transfer overwrites the live row with something older/other.
            diesel::sql_query(
                "UPDATE characters SET character = '{\"name\":\"Taheen\",\"level\":5}'::jsonb, \
                        wallet = '{\"gold\":0}'::jsonb, server_state = '{}'::jsonb WHERE id = $1",
            )
            .bind::<diesel::sql_types::Uuid, _>(cid)
            .execute(&mut c)
            .await
            .unwrap();

            let out = apply_restore(&mut c, kept).await.unwrap();
            assert_eq!(out.character_id, cid);

            let row = live(&mut c, cid).await;
            assert_eq!(row.character["level"], 72);
            assert_eq!(row.wallet["gold"], 4200);
            assert_eq!(row.server_state["claimedGifts"][0], "ebony-mail");
        }

        /// A restore is itself undoable. If it were not, the feature would be
        /// one misclick away from being the same data loss it exists to fix.
        #[tokio::test]
        async fn restoring_first_keeps_what_it_is_about_to_replace() {
            let mut c = db!();
            let (cid, uid) = seed_character(&mut c, "Viventus", 60, 1).await;
            let kept = snapshot_character(&mut c, cid, uid, None, "import", false)
                .await
                .unwrap();
            diesel::sql_query(
                "UPDATE characters SET character = '{\"name\":\"Viventus\",\"level\":66}'::jsonb \
                 WHERE id = $1",
            )
            .bind::<diesel::sql_types::Uuid, _>(cid)
            .execute(&mut c)
            .await
            .unwrap();

            let out = apply_restore(&mut c, kept).await.unwrap();

            let undo = out
                .replaced_saved_as
                .expect("the restore must keep what it replaced");
            let v = version(&mut c, undo).await;
            assert_eq!(v.reason, "restore");
            assert_eq!(v.level, 66, "the undo point is the state that was live");

            // And it really is a restore point: going back to it works.
            apply_restore(&mut c, undo).await.unwrap();
            assert_eq!(live(&mut c, cid).await.character["level"], 66);
        }

        /// CONTROL for the reason the copy is SQL and not the typed model.
        ///
        /// This row holds a `character` blob today's `CompleteCharacter` cannot
        /// deserialize — a missing required field and an unknown extra one,
        /// which is what an older row or a newer game build looks like. The
        /// archive must keep it anyway. The first implementation parsed, and
        /// every test in this module failed on `missing field tagId`; that is
        /// exactly the character this feature would have failed to save.
        #[tokio::test]
        async fn a_row_the_model_cannot_parse_is_still_kept() {
            let mut c = db!();
            let (cid, uid) = seed_character(&mut c, "Ancient", 12, 0).await;
            diesel::sql_query(
                "UPDATE characters SET character = \
                 '{\"name\":\"Ancient\",\"level\":12,\"somethingWeHaveNeverSeen\":true}'::jsonb \
                 WHERE id = $1",
            )
            .bind::<diesel::sql_types::Uuid, _>(cid)
            .execute(&mut c)
            .await
            .unwrap();

            let vid = snapshot_character(&mut c, cid, uid, None, "import", false)
                .await
                .expect("an unparseable row must still be archivable");
            let v = version(&mut c, vid).await;
            assert_eq!(v.name, "Ancient");
            assert_eq!(v.level, 12);
        }

        /// Snapshotting a character that is not there fails, so a caller about
        /// to overwrite a row it believes exists finds out rather than
        /// proceeding.
        #[tokio::test]
        async fn snapshotting_a_missing_character_fails_rather_than_no_ops() {
            let mut c = db!();
            assert!(
                snapshot_character(
                    &mut c,
                    Uuid::new_v4(),
                    Uuid::new_v4(),
                    None,
                    "import",
                    false
                )
                .await
                .is_err()
            );
        }

        // --- alt selection ------------------------------------------------

        async fn bind_device(conn: &mut AsyncPgConnection, device: &str, user: Uuid) {
            diesel::sql_query("INSERT INTO device_bindings (device_id, user_id) VALUES ($1, $2)")
                .bind::<diesel::sql_types::Text, _>(device.to_string())
                .bind::<diesel::sql_types::Uuid, _>(user)
                .execute(conn)
                .await
                .unwrap();
        }

        #[derive(diesel::QueryableByName)]
        struct DeviceRow {
            #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
            active_alt_uuid: Option<Uuid>,
        }

        async fn device_alt(conn: &mut AsyncPgConnection, device: &str) -> Option<Uuid> {
            let r: DeviceRow = diesel::sql_query(
                "SELECT active_alt_uuid FROM device_bindings WHERE device_id = $1",
            )
            .bind::<diesel::sql_types::Text, _>(device.to_string())
            .get_result(conn)
            .await
            .unwrap();
            r.active_alt_uuid
        }

        #[derive(diesel::QueryableByName)]
        struct LiveAltRow {
            #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
            source_alt_uuid: Option<Uuid>,
        }

        async fn live_alt(conn: &mut AsyncPgConnection, id: Uuid) -> Option<Uuid> {
            let r: LiveAltRow =
                diesel::sql_query("SELECT source_alt_uuid FROM characters WHERE id = $1")
                    .bind::<diesel::sql_types::Uuid, _>(id)
                    .get_result(conn)
                    .await
                    .unwrap();
            r.source_alt_uuid
        }

        fn switch(user_id: Uuid, alt_uuid: Uuid, device_id: Option<&str>) -> SwitchAltRequest {
            SwitchAltRequest {
                user_id,
                alt_uuid,
                device_id: device_id.map(str::to_string),
            }
        }

        /// THE BUG THE `source_alt_uuid` COLUMN EXISTS TO FIX.
        ///
        /// A snapshot is of the character being REPLACED, so it belongs to the
        /// alt that was live — not to the alt the caller is bringing in. With
        /// one alt per user the two coincide and nothing shows; with two, using
        /// the caller's value files every version under the wrong alt, so
        /// switching back hands you the other character.
        #[tokio::test]
        async fn a_snapshot_is_labelled_with_the_alt_it_is_leaving() {
            let mut c = db!();
            let (leaving, arriving) = (Uuid::new_v4(), Uuid::new_v4());
            let (cid, uid) = seed_character_on_alt(&mut c, "Taheen", 72, 10, Some(leaving)).await;

            // The caller passes the INCOMING alt, as import_character does.
            let vid = snapshot_character(&mut c, cid, uid, Some(arriving), "import", false)
                .await
                .unwrap();

            assert_eq!(
                version(&mut c, vid).await.source_alt_uuid,
                Some(leaving),
                "the kept version is of the outgoing alt, not the incoming one"
            );
        }

        /// CONTROL for the above: with no alt on the live row the caller's
        /// value is still used, so older rows keep working.
        #[tokio::test]
        async fn an_unstamped_row_falls_back_to_the_callers_alt() {
            let mut c = db!();
            let alt = Uuid::new_v4();
            let (cid, uid) = seed_character(&mut c, "Legacy", 5, 0).await;
            let vid = snapshot_character(&mut c, cid, uid, Some(alt), "import", false)
                .await
                .unwrap();
            assert_eq!(version(&mut c, vid).await.source_alt_uuid, Some(alt));
        }

        fn xp_table() -> blades_lib::features::level_up::LevelUpData {
            blades_lib::features::level_up::LevelUpData::from_json(
                &serde_json::from_str(include_str!("../../deploy/static/level_rewards.json"))
                    .unwrap(),
            )
        }

        async fn set_xp(c: &mut AsyncPgConnection, cid: Uuid, level: i64, xp: i64) {
            diesel::sql_query(
                "UPDATE characters SET character = character \
                   || jsonb_build_object('level', $2::bigint, 'experience', $3::bigint) \
                 WHERE id = $1",
            )
            .bind::<diesel::sql_types::Uuid, _>(cid)
            .bind::<diesel::sql_types::BigInt, _>(level)
            .bind::<diesel::sql_types::BigInt, _>(xp)
            .execute(c)
            .await
            .unwrap();
        }

        /// #425: restoring a version kept before levels past 100 were released
        /// brings back its banked XP as banked — the client sees 0, not the
        /// 30M it held then, so it cannot offer the level-up the server would
        /// refuse.
        #[tokio::test]
        async fn restoring_a_pre_release_version_does_not_bring_back_banked_xp() {
            let mut c = db!();
            let alt = Uuid::new_v4();
            let (cid, uid) = seed_character_on_alt(&mut c, "Swanne", 100, 1, Some(alt)).await;
            let release_at = chrono_now_secs() + 100;
            crate::xp_bank::apply_release(&mut c, &xp_table(), 150, release_at)
                .await
                .unwrap();
            // A copy from before the release that the release did not see (the
            // release banks every version in place; this is the belt to that).
            set_xp(&mut c, cid, 100, 30_000_000).await;
            let kept = snapshot_character(&mut c, cid, uid, Some(alt), "manual", false)
                .await
                .unwrap();
            diesel::sql_query("UPDATE character_versions SET saved_at = $2 WHERE id = $1")
                .bind::<diesel::sql_types::Uuid, _>(kept)
                .bind::<diesel::sql_types::BigInt, _>(release_at - 86_400)
                .execute(&mut c)
                .await
                .unwrap();
            // Played here since: 5,000 earned.
            set_xp(&mut c, cid, 100, 5_000).await;

            apply_restore(&mut c, kept).await.unwrap();
            assert_eq!(live(&mut c, cid).await.character["experience"], 0);
        }

        /// #425: the same through switch-alt, for a version the release never
        /// saw (written with an old timestamp after it): banked at write time.
        #[tokio::test]
        async fn switching_to_a_pre_release_version_banks_its_excess() {
            let mut c = db!();
            let (alt_a, alt_b) = (Uuid::new_v4(), Uuid::new_v4());
            let (cid, uid) = seed_character_on_alt(&mut c, "Aran", 50, 1, Some(alt_b)).await;
            set_xp(&mut c, cid, 100, 40_000_000).await;
            let release_at = chrono_now_secs() + 100;
            crate::xp_bank::apply_release(&mut c, &xp_table(), 150, release_at)
                .await
                .unwrap();
            // B's pre-release copy arrives after the release ran.
            set_xp(&mut c, cid, 100, 40_000_000).await;
            let v = snapshot_character(&mut c, cid, uid, Some(alt_b), "import", false)
                .await
                .unwrap();
            diesel::sql_query("UPDATE character_versions SET saved_at = $2 WHERE id = $1")
                .bind::<diesel::sql_types::Uuid, _>(v)
                .bind::<diesel::sql_types::BigInt, _>(release_at - 86_400)
                .execute(&mut c)
                .await
                .unwrap();
            diesel::sql_query(
                "UPDATE characters SET source_alt_uuid = $2, \
                   character = '{\"name\":\"Aran\",\"level\":50,\"experience\":0}'::jsonb \
                 WHERE id = $1",
            )
            .bind::<diesel::sql_types::Uuid, _>(cid)
            .bind::<diesel::sql_types::Uuid, _>(alt_a)
            .execute(&mut c)
            .await
            .unwrap();

            apply_switch_alt(&mut c, &switch(uid, alt_b, None))
                .await
                .unwrap();
            assert_eq!(live(&mut c, cid).await.character["experience"], 0);
            assert_eq!(live(&mut c, cid).await.character["level"], 100);
            let banked = crate::xp_bank::banked_by_alt(&mut c, uid).await.unwrap();
            assert_eq!(banked.get(&alt_b), Some(&40_000_000));
        }

        /// #425: an import after the release banks the capture's excess under
        /// the alt the row holds — here the live row's own, since the import
        /// names none.
        #[tokio::test]
        async fn an_import_after_the_release_banks_under_the_live_alt() {
            let mut c = db!();
            let alt = Uuid::new_v4();
            let (cid, uid) = seed_character_on_alt(&mut c, "Retail", 100, 1, Some(alt)).await;
            crate::xp_bank::apply_release(&mut c, &xp_table(), 150, chrono_now_secs())
                .await
                .unwrap();
            let mut ch = blades_lib::user_data::CompleteCharacter::default();
            ch.name = "Retail".into();
            ch.level = 100;
            ch.experience = 33_000_000;
            let n = crate::xp_bank::bank_import(&mut c, cid, uid, None, false, &mut ch, false)
                .await
                .unwrap();
            assert_eq!((n, ch.experience), (33_000_000, 0));
            let banked = crate::xp_bank::banked_by_alt(&mut c, uid).await.unwrap();
            assert_eq!(banked.get(&alt), Some(&33_000_000));
        }

        fn chrono_now_secs() -> i64 {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64
        }

        /// The owner's sentence, as a test: switch away, and going back gives
        /// you the alt as you LEFT it, not as it was last transferred.
        #[tokio::test]
        async fn going_back_to_an_alt_returns_the_newest_state_of_it() {
            let mut c = db!();
            let (alt_a, alt_b) = (Uuid::new_v4(), Uuid::new_v4());
            let (cid, uid) = seed_character_on_alt(&mut c, "Aran", 40, 100, Some(alt_a)).await;

            // Alt B exists as a kept version (an earlier transfer of it).
            diesel::sql_query(
                "UPDATE characters SET character = '{\"name\":\"Bryn\",\"level\":12}'::jsonb, \
                        source_alt_uuid = $2 WHERE id = $1",
            )
            .bind::<diesel::sql_types::Uuid, _>(cid)
            .bind::<diesel::sql_types::Uuid, _>(alt_b)
            .execute(&mut c)
            .await
            .unwrap();
            snapshot_character(&mut c, cid, uid, None, "import", false)
                .await
                .unwrap();

            // Back on A, and A is played up to level 41.
            diesel::sql_query(
                "UPDATE characters SET character = '{\"name\":\"Aran\",\"level\":41}'::jsonb, \
                        source_alt_uuid = $2 WHERE id = $1",
            )
            .bind::<diesel::sql_types::Uuid, _>(cid)
            .bind::<diesel::sql_types::Uuid, _>(alt_a)
            .execute(&mut c)
            .await
            .unwrap();

            // Switch to B: A must be kept at 41, and B comes back at 12.
            let out = apply_switch_alt(&mut c, &switch(uid, alt_b, None))
                .await
                .unwrap();
            assert_eq!(out.was_playing, Some(alt_a));
            assert!(!out.noop);
            assert_eq!(live(&mut c, cid).await.character["level"], 12);
            assert_eq!(live_alt(&mut c, cid).await, Some(alt_b));
            let kept = version(&mut c, out.left_behind_saved_as.unwrap()).await;
            assert_eq!(kept.level, 41);
            assert_eq!(kept.reason, "switch");
            assert_eq!(kept.source_alt_uuid, Some(alt_a));

            // And back again: A returns at 41, the level it was left at.
            let back = apply_switch_alt(&mut c, &switch(uid, alt_a, None))
                .await
                .unwrap();
            assert_eq!(back.was_playing, Some(alt_b));
            assert_eq!(live(&mut c, cid).await.character["level"], 41);
        }

        /// Fight AI (owner, 2026-11-15) is set per ALT: switching away parks the
        /// alt with its setting, the arriving alt brings its own, and switching back
        /// finds it again — nothing has to be copied through the version.
        #[tokio::test]
        async fn the_fight_ai_setting_stays_with_its_alt_across_switch_alt() {
            let mut c = db!();
            diesel_async::SimpleAsyncConnection::batch_execute(
                &mut c,
                include_str!("../../migrations/2026-11-15-000000-0000_arena_alt_fight_ai/up.sql"),
            )
            .await
            .unwrap();
            use crate::arena::fight_ai::{live_alt_fights_ai, set_fight_ai};
            let (alt_a, alt_b) = (Uuid::new_v4(), Uuid::new_v4());
            let (cid, uid) = seed_character_on_alt(&mut c, "Aran", 40, 100, Some(alt_b)).await;
            // B exists as a kept version; then A goes live.
            snapshot_character(&mut c, cid, uid, None, "import", false)
                .await
                .unwrap();
            diesel::sql_query("UPDATE characters SET source_alt_uuid = $2 WHERE id = $1")
                .bind::<diesel::sql_types::Uuid, _>(cid)
                .bind::<diesel::sql_types::Uuid, _>(alt_a)
                .execute(&mut c)
                .await
                .unwrap();

            assert_eq!(
                live_alt_fights_ai(&mut c, uid).await.unwrap(),
                Some((alt_a, true)),
                "no row = Fight AI on"
            );
            set_fight_ai(&mut c, uid, alt_a, false).await.unwrap();
            assert_eq!(
                live_alt_fights_ai(&mut c, uid).await.unwrap(),
                Some((alt_a, false))
            );

            apply_switch_alt(&mut c, &switch(uid, alt_b, None))
                .await
                .unwrap();
            assert_eq!(
                live_alt_fights_ai(&mut c, uid).await.unwrap(),
                Some((alt_b, true)),
                "the arriving alt has its own setting, not the parked one's"
            );

            apply_switch_alt(&mut c, &switch(uid, alt_a, None))
                .await
                .unwrap();
            assert_eq!(
                live_alt_fights_ai(&mut c, uid).await.unwrap(),
                Some((alt_a, false)),
                "back on A, its Fight AI = off survived being parked"
            );
        }

        /// #387: alts share the live row's id, so a loot or purchase roll
        /// seeded by it alone dealt two alts one sequence. Only a LATER alt is
        /// folded into the roll; the original — unstamped at first, then kept
        /// under the alt it left as — rolls as it always did, before and after
        /// the round trip.
        #[tokio::test]
        async fn only_a_later_alt_rolls_apart_from_the_original() {
            use crate::alt_roll::for_character;
            let mut c = db!();
            let (original, level1) = (Uuid::new_v4(), Uuid::new_v4());
            let (cid, uid) = seed_character(&mut c, "Sephoris", 47, 0).await;
            add_user_row(&mut c, uid).await;
            assert_eq!(
                for_character(&mut c, cid).await,
                None,
                "the unstamped original"
            );

            let mut start = new_alt(uid, level1);
            start.outgoing_alt_uuid = Some(original);
            apply_new_alt(&mut c, &start, &appearance_cost())
                .await
                .unwrap();
            assert_eq!(
                for_character(&mut c, cid).await,
                Some(level1),
                "the new alt rolls its own"
            );
            // The original was kept first; make that unambiguous at one-second
            // resolution before the next snapshot lands.
            diesel::sql_query(
                "UPDATE character_versions SET saved_at = saved_at - 60 WHERE character_id = $1",
            )
            .bind::<diesel::sql_types::Uuid, _>(cid)
            .execute(&mut c)
            .await
            .unwrap();

            apply_switch_alt(&mut c, &switch(uid, original, None))
                .await
                .unwrap();
            assert_eq!(live_alt(&mut c, cid).await, Some(original));
            assert_eq!(
                for_character(&mut c, cid).await,
                None,
                "the original, back, rolls as before"
            );

            apply_switch_alt(&mut c, &switch(uid, level1, None))
                .await
                .unwrap();
            assert_eq!(
                for_character(&mut c, cid).await,
                Some(level1),
                "and the alt, back, its own again"
            );
        }

        /// CONTROL: a row stamped at import (Sephoris on prod) that never set a
        /// character aside is its own original — its rolls do not move.
        #[tokio::test]
        async fn a_stamped_row_with_no_other_alt_rolls_as_before() {
            let mut c = db!();
            let (cid, _) =
                seed_character_on_alt(&mut c, "Sephoris", 47, 0, Some(Uuid::new_v4())).await;
            assert_eq!(crate::alt_roll::for_character(&mut c, cid).await, None);
        }

        /// Each phone remembers its own choice, and a switch on one must not
        /// rewrite the other's row.
        #[tokio::test]
        async fn a_switch_records_only_the_calling_devices_choice() {
            let mut c = db!();
            let (alt_a, alt_b) = (Uuid::new_v4(), Uuid::new_v4());
            let (cid, uid) = seed_character_on_alt(&mut c, "Aran", 40, 0, Some(alt_a)).await;
            snapshot_character(&mut c, cid, uid, Some(alt_b), "import", false)
                .await
                .unwrap();
            // Give alt_b a version of its own to switch to.
            diesel::sql_query(
                "UPDATE character_versions SET source_alt_uuid = $1 WHERE user_id = $2",
            )
            .bind::<diesel::sql_types::Uuid, _>(alt_b)
            .bind::<diesel::sql_types::Uuid, _>(uid)
            .execute(&mut c)
            .await
            .unwrap();

            bind_device(&mut c, "phone-a", uid).await;
            bind_device(&mut c, "phone-b", uid).await;

            apply_switch_alt(&mut c, &switch(uid, alt_b, Some("phone-b")))
                .await
                .unwrap();

            assert_eq!(device_alt(&mut c, "phone-b").await, Some(alt_b));
            assert_eq!(
                device_alt(&mut c, "phone-a").await,
                None,
                "the other phone's choice must be untouched"
            );
        }

        /// Pressing switch on the alt you are already playing is a no-op that
        /// SUCCEEDS and still records the device.
        ///
        /// It returned a conflict at first, which rolled the transaction back
        /// and silently discarded the device row written moments earlier — the
        /// one thing the call was still supposed to do.
        #[tokio::test]
        async fn switching_to_the_alt_already_live_keeps_the_device_choice() {
            let mut c = db!();
            let alt = Uuid::new_v4();
            let (_cid, uid) = seed_character_on_alt(&mut c, "Aran", 40, 0, Some(alt)).await;
            bind_device(&mut c, "phone-a", uid).await;

            let out = apply_switch_alt(&mut c, &switch(uid, alt, Some("phone-a")))
                .await
                .unwrap();

            assert!(out.noop);
            assert!(
                out.left_behind_saved_as.is_none(),
                "a no-op must not add a version"
            );
            assert!(out.restored_from.is_none());
            assert_eq!(device_alt(&mut c, "phone-a").await, Some(alt));
        }

        /// An alt with no kept version is a 404, and — the part that matters —
        /// the live character is left exactly as it was. A switch that half
        /// happened would leave a character made of two alts.
        #[tokio::test]
        async fn switching_to_an_unknown_alt_changes_nothing() {
            let mut c = db!();
            let alt_a = Uuid::new_v4();
            let (cid, uid) = seed_character_on_alt(&mut c, "Aran", 40, 100, Some(alt_a)).await;

            let err = apply_switch_alt(&mut c, &switch(uid, Uuid::new_v4(), None))
                .await
                .unwrap_err();
            assert_eq!(
                actix_web::ResponseError::status_code(&err),
                actix_web::http::StatusCode::NOT_FOUND
            );
            assert_eq!(live(&mut c, cid).await.character["level"], 40);
            assert_eq!(live_alt(&mut c, cid).await, Some(alt_a));
            let n: i64 = diesel::sql_query(
                "SELECT count(*) AS count FROM character_versions WHERE user_id = $1",
            )
            .bind::<diesel::sql_types::Uuid, _>(uid)
            .get_result::<CountRow>(&mut c)
            .await
            .unwrap()
            .count;
            assert_eq!(n, 0, "a refused switch must not leave a snapshot behind");
        }

        #[derive(diesel::QueryableByName)]
        struct CountRow {
            #[diesel(sql_type = diesel::sql_types::BigInt)]
            count: i64,
        }

        /// A version id nobody has is a 404, not a panic and not a write.
        #[tokio::test]
        async fn restoring_an_unknown_version_is_a_not_found() {
            let mut c = db!();
            let err = apply_restore(&mut c, Uuid::new_v4()).await.unwrap_err();
            assert_eq!(
                actix_web::ResponseError::status_code(&err),
                actix_web::http::StatusCode::NOT_FOUND
            );
        }

        /// A version whose owner no longer has a live character row is a
        /// conflict, not a resurrection: restoring writes over a row, and
        /// inventing one here would hand a character to a user the rest of the
        /// server does not think has one.
        #[tokio::test]
        async fn restoring_with_no_live_character_is_a_conflict() {
            let mut c = db!();
            let (cid, uid) = seed_character(&mut c, "Gone", 10, 0).await;
            let kept = snapshot_character(&mut c, cid, uid, None, "import", false)
                .await
                .unwrap();
            diesel::sql_query("DELETE FROM characters WHERE id = $1")
                .bind::<diesel::sql_types::Uuid, _>(cid)
                .execute(&mut c)
                .await
                .unwrap();

            let err = apply_restore(&mut c, kept).await.unwrap_err();
            assert_eq!(
                actix_web::ResponseError::status_code(&err),
                actix_web::http::StatusCode::CONFLICT
            );
        }

        // --- quests travel with their alt; a fresh level-1 alt ------------

        /// One quest row on `character_id`, with a dungeon in progress so the
        /// round trip has to carry every column, not just the id.
        async fn seed_quest(conn: &mut AsyncPgConnection, character_id: Uuid, label: &str) -> Uuid {
            let id = Uuid::new_v4();
            diesel::sql_query(
                "INSERT INTO quests (id, character_id, info, generated_data, dungeon_state) \
                 VALUES ($1, $2, $3::jsonb, '{\"level\":48}'::jsonb, '{\"room\":3}'::jsonb)",
            )
            .bind::<diesel::sql_types::Uuid, _>(id)
            .bind::<diesel::sql_types::Uuid, _>(character_id)
            .bind::<diesel::sql_types::Text, _>(serde_json::json!({ "label": label }).to_string())
            .execute(conn)
            .await
            .unwrap();
            id
        }

        #[derive(diesel::QueryableByName)]
        struct QuestRow {
            #[diesel(sql_type = diesel::sql_types::Uuid)]
            id: Uuid,
            #[diesel(sql_type = diesel::sql_types::Jsonb)]
            info: serde_json::Value,
            #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Jsonb>)]
            dungeon_state: Option<serde_json::Value>,
        }

        async fn quests_of(conn: &mut AsyncPgConnection, character_id: Uuid) -> Vec<QuestRow> {
            diesel::sql_query(
                "SELECT id, info, dungeon_state FROM quests WHERE character_id = $1 ORDER BY id",
            )
            .bind::<diesel::sql_types::Uuid, _>(character_id)
            .get_results(conn)
            .await
            .unwrap()
        }

        #[derive(diesel::QueryableByName)]
        struct FreshLiveRow {
            #[diesel(sql_type = diesel::sql_types::Jsonb)]
            character: serde_json::Value,
            #[diesel(sql_type = diesel::sql_types::Jsonb)]
            data: serde_json::Value,
            #[diesel(sql_type = diesel::sql_types::Jsonb)]
            inventory: serde_json::Value,
            #[diesel(sql_type = diesel::sql_types::Jsonb)]
            wallet: serde_json::Value,
            #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Jsonb>)]
            town: Option<serde_json::Value>,
            #[diesel(sql_type = diesel::sql_types::Jsonb)]
            server_state: serde_json::Value,
            #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
            source_alt_uuid: Option<Uuid>,
        }

        async fn fresh_live(conn: &mut AsyncPgConnection, user_id: Uuid) -> FreshLiveRow {
            diesel::sql_query(
                "SELECT character, data, inventory, wallet, town, server_state, source_alt_uuid \
                   FROM characters WHERE user_id = $1",
            )
            .bind::<diesel::sql_types::Uuid, _>(user_id)
            .get_result(conn)
            .await
            .unwrap()
        }

        /// The shipped cost table: 50 Gems for a look change.
        fn appearance_cost() -> serde_json::Value {
            serde_json::from_str(include_str!(
                "../../deploy/static/appearance_change_cost.json"
            ))
            .unwrap()
        }

        fn new_alt(user_id: Uuid, alt_uuid: Uuid) -> NewAltRequest {
            NewAltRequest {
                user_id,
                alt_uuid,
                name: Some("Adventurer".into()),
                tag_id: Some("0427".into()),
                customization: None,
                outgoing_alt_uuid: None,
                device_id: None,
            }
        }

        async fn add_user_row(conn: &mut AsyncPgConnection, id: Uuid) {
            diesel::sql_query(
                "INSERT INTO users (id, secret_id, data) VALUES ($1, $2, '{}'::jsonb)",
            )
            .bind::<diesel::sql_types::Uuid, _>(id)
            .bind::<diesel::sql_types::Uuid, _>(Uuid::new_v4())
            .execute(conn)
            .await
            .unwrap();
        }

        fn status(err: &crate::BladeApiError) -> actix_web::http::StatusCode {
            actix_web::ResponseError::status_code(err)
        }

        /// The /play "start a level-1 character" path end to end on the row:
        /// the character it replaces is KEPT under its own alt with its quests,
        /// and what is live is a genuinely fresh character — level 1, retail
        /// starter loadout, no abilities, the creation allowance, the default
        /// town, empty server state and an empty quest board.
        #[tokio::test]
        async fn a_new_alt_replaces_the_live_character_and_keeps_it() {
            let mut c = db!();
            let (starter, level1) = (Uuid::new_v4(), Uuid::new_v4());
            let (cid, uid) =
                seed_character_on_alt(&mut c, "Adventurer", 48, 1_000_000, Some(starter)).await;
            add_user_row(&mut c, uid).await;
            seed_quest(&mut c, cid, "mid-game story").await;
            seed_quest(&mut c, cid, "level-48 job").await;

            let out = apply_new_alt(&mut c, &new_alt(uid, level1), &appearance_cost())
                .await
                .unwrap();

            assert_eq!(out.character_id, cid, "the user's one live row is reused");
            assert_eq!(out.was_playing, Some(starter));
            assert!(!out.created);
            // The placeholder is replaced by a generated, unique name.
            assert_eq!(out.level, 1);
            assert!(
                !crate::character_names::is_default_name(&out.name),
                "{}",
                out.name
            );
            assert_eq!(out.name, crate::character_names::combo_candidate(level1, 0));

            let live = fresh_live(&mut c, uid).await;
            assert_eq!(live.source_alt_uuid, Some(level1));
            assert_eq!(live.character["level"], 1);
            assert_eq!(live.character["tagId"], "0427");
            assert!(
                live.character.get("abilities").is_none()
                    && live.character.get("equippedAbilities").is_none(),
                "retail level-1 characters carry no abilities (0 of 53)"
            );
            let equipped = &live.inventory["loadout"]["equippedItems"];
            assert_eq!(
                equipped
                    .as_array()
                    .map(Vec::len)
                    .or_else(|| equipped.as_object().map(|o| o.len())),
                Some(4),
                "retail's four-piece starter loadout, got {equipped}"
            );
            assert_eq!(
                live.wallet,
                serde_json::json!([
                    { "currencyId": "470c8f58-a8dd-4c07-8c92-843b785e1139", "balance": 50 }
                ]),
                "exactly the creation allowance, not the starter's million gold"
            );
            assert!(
                live.data["customization"]
                    .as_object()
                    .is_some_and(|o| !o.is_empty()),
                "an empty customization is the unloadable character of report #191"
            );
            assert_eq!(
                live.town, None,
                "no town of its own: get_town serves the level-0 default"
            );
            assert_eq!(
                live.server_state,
                serde_json::to_value(blades_lib::server_state::ServerState::default()).unwrap(),
                "no server-side history: the old alt's gift claims stay with it"
            );
            assert!(
                quests_of(&mut c, cid).await.is_empty(),
                "the old alt's quests left with it"
            );

            let kept = version(&mut c, out.left_behind_saved_as.unwrap()).await;
            assert_eq!((kept.name.as_str(), kept.level), ("Adventurer", 48));
            assert_eq!(kept.reason, "new-alt");
            assert_eq!(
                kept.source_alt_uuid,
                Some(starter),
                "filed under the alt it was"
            );
            assert_eq!(
                kept.server_state["claimedGifts"],
                serde_json::json!(["ebony-mail"])
            );
            assert_eq!(
                kept.server_state["parkedQuests"].as_array().map(Vec::len),
                Some(2),
                "both quest rows are kept with the version"
            );
        }

        /// And back: switching to the old alt brings its quests back under the
        /// live character id — dungeon state included — while the level-1 alt's
        /// own quests go with ITS version.
        #[tokio::test]
        async fn switching_back_from_a_new_alt_brings_its_quests_back() {
            let mut c = db!();
            let (starter, level1) = (Uuid::new_v4(), Uuid::new_v4());
            let (cid, uid) =
                seed_character_on_alt(&mut c, "Adventurer", 48, 10, Some(starter)).await;
            add_user_row(&mut c, uid).await;
            let story = seed_quest(&mut c, cid, "mid-game story").await;

            apply_new_alt(&mut c, &new_alt(uid, level1), &appearance_cost())
                .await
                .unwrap();
            let first = seed_quest(&mut c, cid, "level-1 first quest").await;

            let out = apply_switch_alt(&mut c, &switch(uid, starter, None))
                .await
                .unwrap();
            assert_eq!(out.was_playing, Some(level1));
            assert_eq!(live(&mut c, cid).await.character["level"], 48);
            assert!(
                live(&mut c, cid)
                    .await
                    .server_state
                    .get("parkedQuests")
                    .is_none(),
                "the parking key never reaches the live row"
            );
            let back = quests_of(&mut c, cid).await;
            assert_eq!(back.len(), 1);
            assert_eq!(back[0].id, story);
            assert_eq!(back[0].info["label"], "mid-game story");
            assert_eq!(back[0].dungeon_state, Some(serde_json::json!({"room": 3})));

            // The level-1 alt is a real alt now: it can be switched back to,
            // with its own quest.
            apply_switch_alt(&mut c, &switch(uid, level1, None))
                .await
                .unwrap();
            assert_eq!(live(&mut c, cid).await.character["level"], 1);
            let mine = quests_of(&mut c, cid).await;
            assert_eq!(mine.iter().map(|q| q.id).collect::<Vec<_>>(), vec![first]);
        }

        /// Dialogue quests (MQ04 "Rebuild Town Hall", 3b478dfa…) and older job
        /// rows store JSON `null` in the NOT NULL `generated_data` column — 113
        /// rows on 54 characters in production. The round trip must keep that
        /// JSON null, not turn it into SQL NULL: that INSERT fails the
        /// constraint, and every switch back to the alt would 500.
        #[tokio::test]
        async fn a_quest_with_json_null_generated_data_survives_the_round_trip() {
            let mut c = db!();
            let (starter, level1) = (Uuid::new_v4(), Uuid::new_v4());
            let (cid, uid) =
                seed_character_on_alt(&mut c, "Adventurer", 48, 10, Some(starter)).await;
            add_user_row(&mut c, uid).await;
            let dialogue = Uuid::parse_str("3b478dfa-0000-4000-8000-000000000001").unwrap();
            diesel::sql_query(
                "INSERT INTO quests (id, character_id, info, generated_data) \
                 VALUES ($1, $2, '{\"label\":\"MQ04\"}'::jsonb, 'null'::jsonb)",
            )
            .bind::<diesel::sql_types::Uuid, _>(dialogue)
            .bind::<diesel::sql_types::Uuid, _>(cid)
            .execute(&mut c)
            .await
            .unwrap();

            apply_new_alt(&mut c, &new_alt(uid, level1), &appearance_cost())
                .await
                .unwrap();
            apply_switch_alt(&mut c, &switch(uid, starter, None))
                .await
                .expect("switching back must not fail on a JSON-null generated_data");

            #[derive(diesel::QueryableByName)]
            struct Gd {
                #[diesel(sql_type = diesel::sql_types::Text)]
                kind: String,
            }
            let r: Gd = diesel::sql_query(
                "SELECT jsonb_typeof(generated_data) AS kind FROM quests \
                  WHERE id = $1 AND character_id = $2",
            )
            .bind::<diesel::sql_types::Uuid, _>(dialogue)
            .bind::<diesel::sql_types::Uuid, _>(cid)
            .get_result(&mut c)
            .await
            .unwrap();
            assert_eq!(r.kind, "null", "still JSON null, as it was stored");
        }

        /// "New" must never overwrite an alt that already exists: not the live
        /// one, and not one with kept versions. Both refuse and change nothing —
        /// the website switches to it instead.
        #[tokio::test]
        async fn a_new_alt_never_restarts_an_existing_one() {
            let mut c = db!();
            let level1 = Uuid::new_v4();
            let (cid, uid) = seed_character_on_alt(&mut c, "Kirill", 3, 10, Some(level1)).await;
            add_user_row(&mut c, uid).await;

            let err = apply_new_alt(&mut c, &new_alt(uid, level1), &appearance_cost())
                .await
                .unwrap_err();
            assert_eq!(status(&err), actix_web::http::StatusCode::CONFLICT);
            assert_eq!(live(&mut c, cid).await.character["level"], 3);

            // Now level1 is a kept version and another alt is live.
            snapshot_character(&mut c, cid, uid, None, "import", false)
                .await
                .unwrap();
            diesel::sql_query("UPDATE characters SET source_alt_uuid = $2 WHERE id = $1")
                .bind::<diesel::sql_types::Uuid, _>(cid)
                .bind::<diesel::sql_types::Uuid, _>(Uuid::new_v4())
                .execute(&mut c)
                .await
                .unwrap();
            let err = apply_new_alt(&mut c, &new_alt(uid, level1), &appearance_cost())
                .await
                .unwrap_err();
            assert_eq!(status(&err), actix_web::http::StatusCode::CONFLICT);
            assert_eq!(live(&mut c, cid).await.character["level"], 3);
        }

        /// A live row with no alt id, and no hint to keep it under, is refused —
        /// kept under no alt it could never be switched back to. Nothing moves.
        /// And a hint naming the new alt itself is refused outright.
        #[tokio::test]
        async fn a_new_alt_refuses_to_strand_an_unidentified_character() {
            let mut c = db!();
            let (cid, uid) = seed_character(&mut c, "Arwald", 61, 10).await;
            add_user_row(&mut c, uid).await;
            let q = seed_quest(&mut c, cid, "his").await;
            let level1 = Uuid::new_v4();

            let err = apply_new_alt(&mut c, &new_alt(uid, level1), &appearance_cost())
                .await
                .unwrap_err();
            assert_eq!(status(&err), actix_web::http::StatusCode::CONFLICT);
            assert!(format!("{err:?}").contains("error_code: 92"), "{err:?}");
            assert_eq!(live(&mut c, cid).await.character["level"], 61);
            assert_eq!(quests_of(&mut c, cid).await.len(), 1);
            assert_eq!(quests_of(&mut c, cid).await[0].id, q);

            let req = NewAltRequest {
                outgoing_alt_uuid: Some(level1),
                ..new_alt(uid, level1)
            };
            let err = apply_new_alt(&mut c, &req, &appearance_cost())
                .await
                .unwrap_err();
            assert_eq!(status(&err), actix_web::http::StatusCode::BAD_REQUEST);
            assert_eq!(live(&mut c, cid).await.character["level"], 61);
        }

        /// An account with no character row at all (and no user row: the first
        /// import is what creates one) gets both.
        #[tokio::test]
        async fn a_new_alt_on_an_empty_account_creates_the_character() {
            let mut c = db!();
            let (uid, level1) = (Uuid::new_v4(), Uuid::new_v4());

            let out = apply_new_alt(&mut c, &new_alt(uid, level1), &appearance_cost())
                .await
                .unwrap();

            assert!(out.created);
            assert_eq!(out.was_playing, None);
            assert_eq!(out.left_behind_saved_as, None);
            let live = fresh_live(&mut c, uid).await;
            assert_eq!(live.source_alt_uuid, Some(level1));
            assert_eq!(live.character["level"], 1);
        }

        /// A row with no alt of its own (a starter clone, or anything imported
        /// before alt tracking) is filed under the caller's hint — and the hint
        /// is ignored when the row knows its alt.
        #[tokio::test]
        async fn an_unstamped_row_is_kept_under_the_outgoing_hint() {
            let mut c = db!();
            let hint = Uuid::new_v4();
            let (_cid, uid) = seed_character(&mut c, "Adventurer", 48, 10).await;
            add_user_row(&mut c, uid).await;
            let req = NewAltRequest {
                outgoing_alt_uuid: Some(hint),
                ..new_alt(uid, Uuid::new_v4())
            };
            let out = apply_new_alt(&mut c, &req, &appearance_cost())
                .await
                .unwrap();
            assert_eq!(
                version(&mut c, out.left_behind_saved_as.unwrap())
                    .await
                    .source_alt_uuid,
                Some(hint)
            );

            let own = Uuid::new_v4();
            let (_cid, uid) = seed_character_on_alt(&mut c, "Taheen", 72, 10, Some(own)).await;
            add_user_row(&mut c, uid).await;
            let req = NewAltRequest {
                outgoing_alt_uuid: Some(hint),
                ..new_alt(uid, Uuid::new_v4())
            };
            let out = apply_new_alt(&mut c, &req, &appearance_cost())
                .await
                .unwrap();
            assert_eq!(
                version(&mut c, out.left_behind_saved_as.unwrap())
                    .await
                    .source_alt_uuid,
                Some(own),
                "a row that knows its alt is filed under it"
            );
        }

        /// Top 100 "all matches": a player's season wins only ever go up.
        ///
        /// A character that never had an alt id records its match results with
        /// no alt (`NULL` = "the alt live now"). Before the fix, starting its
        /// first new alt moved every one of those wins to the fresh level-1
        /// character and left the parked original at 0 — on prod that is
        /// Yaskrava's 400 or Flappety's 101 the moment either taps "new alt".
        /// The wins must stay with the character that earned them, through the
        /// new alt AND the switch back.
        #[tokio::test]
        async fn season_wins_stay_with_the_character_that_earned_them_across_alts() {
            let mut c = db!();
            let (season, hint, level1) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
            let (cid, uid) = seed_character(&mut c, "Yaskrava", 60, 10).await;
            add_user_row(&mut c, uid).await;
            let now = chrono::Utc::now().timestamp();
            let mut sql = format!(
                "INSERT INTO arena_seasons (id, number, name, starts_at, ends_at, status) \
                     VALUES ('{season}', 3, 'S', {}, {}, 'active'); \
                 UPDATE characters SET character = character || \
                     '{{\"pvpTrophies\":400,\"pvpSeasonId\":\"{season}\"}}'::jsonb \
                   WHERE id = '{cid}'; ",
                now - 86_400,
                now + 86_400,
            );
            // Three wins and a loss this season, recorded before any alt existed;
            // one win from before the season, which must never count.
            for (win, ago) in [
                (true, 600),
                (true, 500),
                (false, 400),
                (true, 300),
                (true, 90_000),
            ] {
                sql += &format!(
                    "INSERT INTO arena_match_results (id, character_id, win, recorded_at) \
                     VALUES ('{}', '{cid}', {win}, to_timestamp({})); ",
                    Uuid::new_v4(),
                    now - ago,
                );
            }
            diesel_async::SimpleAsyncConnection::batch_execute(&mut c, &sql)
                .await
                .unwrap();

            async fn board(c: &mut AsyncPgConnection) -> Vec<(String, i64)> {
                crate::arena::leaderboards::ranked_entries(c, 100, 0)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|e| (e.character_name, e.number_of_matches_won))
                    .collect()
            }
            assert_eq!(board(&mut c).await, vec![("Yaskrava".to_string(), 3)]);

            // First new alt; the original is kept under the device's hint.
            let req = NewAltRequest {
                outgoing_alt_uuid: Some(hint),
                name: Some("Newbie".into()),
                ..new_alt(uid, level1)
            };
            apply_new_alt(&mut c, &req, &appearance_cost())
                .await
                .unwrap();
            // The newcomer earns cups of its own (so it is on the board too)...
            diesel_async::SimpleAsyncConnection::batch_execute(
                &mut c,
                &format!(
                    "UPDATE characters SET character = character || \
                       '{{\"pvpTrophies\":5,\"pvpSeasonId\":\"{season}\"}}'::jsonb \
                     WHERE id = '{cid}'"
                ),
            )
            .await
            .unwrap();
            let mut after_new_alt = board(&mut c).await;
            after_new_alt.sort();
            assert_eq!(
                after_new_alt,
                vec![("Newbie".to_string(), 0), ("Yaskrava".to_string(), 3)],
                "the parked original keeps its 3 wins; the level-1 alt has none"
            );

            // ...and switching back brings the original home with all three.
            apply_switch_alt(&mut c, &switch(uid, hint, None))
                .await
                .unwrap();
            let mut back = board(&mut c).await;
            back.sort();
            assert_eq!(
                back,
                vec![("Newbie".to_string(), 0), ("Yaskrava".to_string(), 3)]
            );
        }

        /// Tracker #677: "juniormunk" was on the Top 100 twice — the player in
        /// their guild, and the AI copy the website's "Mimic as AI" made of them
        /// (an `arena_ai_copy_users` account, stored under the bare name and
        /// holding the cups it was copied with). An AI copy is an opponent, not
        /// a player: it is on no board, in no season standing (so it is never
        /// awarded) and adds nothing to a guild's score — while the real player
        /// of the same name keeps their place.
        #[tokio::test]
        async fn an_ai_copy_never_ranks_and_its_namesake_player_still_does() {
            use diesel::sql_types::{BigInt, Uuid as SqlUuid};
            let mut c = db!();
            let season = Uuid::new_v4();
            let now = chrono::Utc::now().timestamp();
            let (starts, ends) = (now - 86_400, now + 86_400);
            let (player, player_user) = seed_character(&mut c, "juniormunk", 50, 0).await;
            let (copy, copy_user) = seed_character(&mut c, "juniormunk", 50, 0).await;
            // A kept version under the copy's account too: the board's saved-alt
            // branch must leave it out as well.
            let copy_alt = Uuid::new_v4();
            let mut sql = format!(
                "INSERT INTO arena_seasons (id, number, name, starts_at, ends_at, status) \
                     VALUES ('{season}', 3, 'S', {starts}, {ends}, 'active'); \
                 INSERT INTO guilds (id, name, tag_id) VALUES ('g1', 'New Bladers', '1234'); \
                 INSERT INTO guild_members (guild_id, user_id, character_id) VALUES \
                     ('g1', '{player_user}', '{player}'), ('g1', '{copy_user}', '{copy}'); \
                 INSERT INTO character_versions (id, character_id, user_id, source_alt_uuid, \
                     name, level, character, data, inventory, wallet, server_state, saved_at) \
                   VALUES ('{}', '{copy}', '{copy_user}', '{copy_alt}', 'juniormunk', 50, \
                     '{{\"name\":\"juniormunk\",\"pvpTrophies\":900,\"pvpSeasonId\":\"{season}\"}}', \
                     '{{}}', '{{}}', '{{}}', '{{}}', {now}); ",
                Uuid::new_v4(),
            );
            for (cid, cups) in [(player, 120), (copy, 2670)] {
                sql += &format!(
                    "UPDATE characters SET character = character || \
                         '{{\"pvpTrophies\":{cups},\"pvpSeasonId\":\"{season}\"}}'::jsonb \
                       WHERE id = '{cid}'; \
                     INSERT INTO arena_match_results (id, character_id, win, trophy_delta, recorded_at) \
                       VALUES ('{}', '{cid}', true, {cups}, to_timestamp({})); ",
                    Uuid::new_v4(),
                    now - 600,
                );
            }
            diesel_async::SimpleAsyncConnection::batch_execute(&mut c, &sql)
                .await
                .unwrap();

            async fn board(c: &mut AsyncPgConnection) -> Vec<(Uuid, String, i64)> {
                crate::arena::leaderboards::ranked_entries(c, 100, 0)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|e| (e.user_id, e.character_name, e.score))
                    .collect()
            }
            #[derive(diesel::QueryableByName)]
            struct Standing {
                #[diesel(sql_type = SqlUuid)]
                character_id: Uuid,
                #[diesel(sql_type = BigInt)]
                trophies: i64,
            }
            async fn standings(c: &mut AsyncPgConnection, s: i64, e: i64) -> Vec<(Uuid, i64)> {
                diesel::sql_query(crate::arena::season_store::FREEZE_STANDINGS_SQL)
                    .bind::<BigInt, _>(s)
                    .bind::<BigInt, _>(e)
                    .load::<Standing>(c)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|r| (r.character_id, r.trophies))
                    .collect()
            }
            #[derive(diesel::QueryableByName)]
            struct GuildCups {
                #[diesel(sql_type = BigInt)]
                trophies: i64,
            }
            async fn guild_cups(c: &mut AsyncPgConnection) -> i64 {
                crate::guild::recompute_guild_trophies_for_tests(c).await;
                diesel::sql_query("SELECT trophies FROM guilds WHERE id = 'g1'")
                    .get_result::<GuildCups>(c)
                    .await
                    .unwrap()
                    .trophies
            }

            // The control: until its account is known to be an AI copy's, the
            // copy ranks like anyone — so every assertion below is down to the
            // marker alone.
            let before = board(&mut c).await;
            assert_eq!(
                before.len(),
                3,
                "player, copy and the copy's kept version: {before:?}"
            );
            assert_eq!(standings(&mut c, starts, ends).await.len(), 2);
            let guild_before = guild_cups(&mut c).await;

            crate::character_names::mark_ai_copy_user(&mut c, copy_user)
                .await
                .unwrap();

            assert_eq!(
                board(&mut c).await,
                vec![(player_user, "juniormunk".to_string(), 120)],
                "the in-game board and the website's Top 100 list the player only"
            );
            assert_eq!(
                crate::arena::leaderboards::count_entries(&mut c)
                    .await
                    .unwrap(),
                1
            );
            assert_eq!(
                standings(&mut c, starts, ends).await,
                vec![(player, 120)],
                "the season standings (awards, guild ladder) hold the player only"
            );
            let guild_after = guild_cups(&mut c).await;
            assert_eq!(
                guild_after,
                crate::arena::season_store::guild_weighted_score(vec![120]),
                "the guild keeps its player's share and loses the copy's (was {guild_before})"
            );
            assert!(guild_after < guild_before);
        }

        fn error_code(err: &crate::BladeApiError) -> String {
            format!("{err:?}")
        }

        /// #318: a player may start fresh alts again and again — each one a new
        /// alt, each previous one kept under its own id — until the account
        /// holds MAX_ALTS_PER_USER. The next is refused with 94 and nothing
        /// moves; switching between the alts it already has still works.
        #[tokio::test]
        async fn new_alts_can_be_started_repeatedly_up_to_the_cap() {
            let mut c = db!();
            let uid = Uuid::new_v4();
            let alts: Vec<Uuid> = (0..MAX_ALTS_PER_USER).map(|_| Uuid::new_v4()).collect();
            for (i, alt) in alts.iter().enumerate() {
                let req = NewAltRequest {
                    name: Some(format!("Adventurer {}", i + 1)),
                    ..new_alt(uid, *alt)
                };
                let out = apply_new_alt(&mut c, &req, &appearance_cost())
                    .await
                    .unwrap();
                assert_eq!(out.now_playing, *alt);
                // "Adventurer N" is the website's placeholder: a generated name.
                assert_eq!(out.name, crate::character_names::combo_candidate(*alt, 0));
                if i > 0 {
                    assert_eq!(out.was_playing, Some(alts[i - 1]));
                    assert_eq!(
                        version(&mut c, out.left_behind_saved_as.unwrap())
                            .await
                            .source_alt_uuid,
                        Some(alts[i - 1]),
                        "the alt it replaced is kept under its own id"
                    );
                }
            }
            let kept: i64 = diesel::sql_query(
                "SELECT count(DISTINCT source_alt_uuid) AS count FROM character_versions WHERE user_id = $1",
            )
            .bind::<diesel::sql_types::Uuid, _>(uid)
            .get_result::<CountRow>(&mut c)
            .await
            .unwrap()
            .count;
            assert_eq!(
                kept as usize,
                MAX_ALTS_PER_USER - 1,
                "one kept alt per earlier start"
            );

            let err = apply_new_alt(&mut c, &new_alt(uid, Uuid::new_v4()), &appearance_cost())
                .await
                .unwrap_err();
            assert_eq!(status(&err), actix_web::http::StatusCode::CONFLICT);
            assert!(error_code(&err).contains("error_code: 94"), "{err:?}");
            assert_eq!(
                fresh_live(&mut c, uid).await.source_alt_uuid,
                alts.last().copied()
            );

            // At the cap, moving between existing alts is untouched.
            let back = apply_switch_alt(
                &mut c,
                &SwitchAltRequest {
                    user_id: uid,
                    alt_uuid: alts[0],
                    device_id: None,
                },
            )
            .await
            .unwrap();
            assert_eq!(back.now_playing, alts[0]);
        }

        // ---------------------------------------------------------------
        // One name, one character (owner decision 2026-11-15). The check
        // is a DEFERRED trigger, so it fires at COMMIT; these tests never
        // commit, and force it with `SET CONSTRAINTS ALL IMMEDIATE`.
        // ---------------------------------------------------------------

        async fn flush(c: &mut AsyncPgConnection) -> Result<(), diesel::result::Error> {
            diesel::sql_query("SET CONSTRAINTS ALL IMMEDIATE")
                .execute(c)
                .await
                .map(|_| ())
        }

        /// Run `f` in a savepoint and report whether the commit-time check
        /// passed; a failure is rolled back so the test can carry on.
        async fn passes_check(c: &mut AsyncPgConnection, sql: &str) -> bool {
            use diesel_async::AsyncConnection;
            let sql = sql.to_string();
            c.transaction::<_, diesel::result::Error, _>(|c| {
                Box::pin(async move {
                    diesel_async::SimpleAsyncConnection::batch_execute(c, &sql).await?;
                    flush(c).await
                })
            })
            .await
            .is_ok()
        }

        async fn registry(c: &mut AsyncPgConnection) -> Vec<(String, bool)> {
            #[derive(diesel::QueryableByName)]
            struct R {
                #[diesel(sql_type = diesel::sql_types::Text)]
                name: String,
                #[diesel(sql_type = diesel::sql_types::Bool)]
                grandfathered: bool,
            }
            let rows: Vec<R> =
                diesel::sql_query("SELECT name, grandfathered FROM character_names ORDER BY name")
                    .load(c)
                    .await
                    .unwrap();
            // Sorted here, not by ORDER BY: collation order differs between
            // databases (CI vs local), byte order does not.
            let mut out: Vec<(String, bool)> = rows
                .into_iter()
                .map(|r| (r.name, r.grandfathered))
                .collect();
            out.sort();
            out
        }

        async fn live_name(c: &mut AsyncPgConnection, id: Uuid) -> String {
            live(c, id).await.character["name"]
                .as_str()
                .unwrap()
                .to_string()
        }

        #[tokio::test]
        async fn renaming_to_a_taken_name_is_refused_case_insensitively() {
            let mut c = db!();
            seed_character(&mut c, "Ravena", 89, 0).await;
            let (cid, uid) = seed_character(&mut c, "Huge Goober", 74, 0).await;
            flush(&mut c).await.unwrap();

            let err = super::super::rename_current_character(&mut c, cid, uid, "rAVENA".into())
                .await
                .unwrap_err();
            assert_eq!(status(&err), actix_web::http::StatusCode::CONFLICT);
            assert!(error_code(&err).contains("error_code: 120"), "{err:?}");
            assert_eq!(live_name(&mut c, cid).await, "Huge Goober");
            // Normalised, too: surrounding and doubled spaces do not make it new.
            let err = super::super::rename_current_character(&mut c, cid, uid, " Ravena ".into())
                .await
                .unwrap_err();
            assert!(error_code(&err).contains("error_code: 120"), "{err:?}");
        }

        #[tokio::test]
        async fn renaming_to_its_own_name_in_another_case_is_fine() {
            let mut c = db!();
            let (cid, uid) = seed_character(&mut c, "Ravena", 89, 0).await;
            flush(&mut c).await.unwrap();
            super::super::rename_current_character(&mut c, cid, uid, "RAVENA".into())
                .await
                .unwrap();
            flush(&mut c).await.unwrap();
            assert_eq!(live_name(&mut c, cid).await, "RAVENA");
            assert_eq!(registry(&mut c).await, vec![("RAVENA".to_string(), false)]);
        }

        #[tokio::test]
        async fn switching_alts_and_parking_never_trip_the_rule() {
            let mut c = db!();
            let (main_alt, level1) = (Uuid::new_v4(), Uuid::new_v4());
            let (_cid, uid) = seed_character_on_alt(&mut c, "Taheen", 72, 0, Some(main_alt)).await;
            add_user_row(&mut c, uid).await;
            flush(&mut c).await.unwrap();

            // Park Taheen behind a new alt, then go back: the name moves from
            // `characters` to `character_versions` and back.
            apply_new_alt(&mut c, &new_alt(uid, level1), &appearance_cost())
                .await
                .unwrap();
            flush(&mut c).await.unwrap();
            apply_switch_alt(&mut c, &switch(uid, main_alt, None))
                .await
                .unwrap();
            flush(&mut c).await.unwrap();
            apply_switch_alt(&mut c, &switch(uid, level1, None))
                .await
                .unwrap();
            flush(&mut c).await.unwrap();

            let names = registry(&mut c).await;
            assert_eq!(names.len(), 2, "{names:?}");
            assert!(names.contains(&("Taheen".to_string(), false)));
        }

        #[tokio::test]
        async fn a_second_users_parked_alt_cannot_take_a_parked_name() {
            let mut c = db!();
            let insert = |user: Uuid, alt: Uuid, name: &str| {
                format!(
                    "INSERT INTO character_versions \
                       (id, character_id, user_id, source_alt_uuid, name, level, \
                        character, data, inventory, wallet, server_state) \
                     VALUES ('{}', '{}', '{user}', '{alt}', '{name}', 10, \
                             '{{\"name\":\"{name}\"}}', '{{}}', '{{}}', '{{}}', '{{}}')",
                    Uuid::new_v4(),
                    Uuid::new_v4(),
                )
            };
            let (u1, u2) = (Uuid::new_v4(), Uuid::new_v4());
            assert!(passes_check(&mut c, &insert(u1, Uuid::new_v4(), "Vyrthur")).await);
            assert!(
                !passes_check(&mut c, &insert(u2, Uuid::new_v4(), "vyrthur")).await,
                "a second character took a parked character's name"
            );
            // A newer version of the SAME alt keeps its name: not a second claim.
            #[derive(diesel::QueryableByName)]
            struct A {
                #[diesel(sql_type = diesel::sql_types::Uuid)]
                source_alt_uuid: Uuid,
            }
            let a: A = diesel::sql_query("SELECT source_alt_uuid FROM character_versions LIMIT 1")
                .get_result(&mut c)
                .await
                .unwrap();
            assert!(passes_check(&mut c, &insert(u1, a.source_alt_uuid, "Vyrthur")).await);
        }

        #[tokio::test]
        async fn ai_copies_and_test_characters_are_exempt() {
            let mut c = db!();
            seed_character(&mut c, "Ravena (AI)", 89, 0).await;
            seed_character(&mut c, "Ravena (AI)", 89, 0).await;
            seed_character(&mut c, "Ravena (TST)", 89, 0).await;
            seed_character(&mut c, "Ravena (TST)", 89, 0).await;
            flush(&mut c).await.unwrap();
            assert!(registry(&mut c).await.is_empty());
        }

        #[tokio::test]
        async fn a_new_starter_gets_a_generated_name_and_two_never_collide() {
            let mut c = db!();
            let mut names = Vec::new();
            for _ in 0..3 {
                let (uid, alt) = (Uuid::new_v4(), Uuid::new_v4());
                let req = NewAltRequest {
                    name: None,
                    ..new_alt(uid, alt)
                };
                let out = apply_new_alt(&mut c, &req, &appearance_cost())
                    .await
                    .unwrap();
                assert!(crate::admin::is_game_name(&out.name), "{}", out.name);
                assert!(!crate::character_names::is_default_name(&out.name));
                let live = live(&mut c, out.character_id).await;
                assert_eq!(live.character["name"], out.name.as_str());
                names.push(out.name);
            }
            flush(&mut c).await.unwrap();
            names.sort();
            names.dedup();
            assert_eq!(names.len(), 3);
        }

        /// Tracker #607: re-importing a character over its own live row, which
        /// predates alt ids, must not number it against itself.
        #[tokio::test]
        async fn a_reimport_over_its_own_unstamped_row_keeps_its_name() {
            let mut c = db!();
            let (cid, uid) = seed_character(&mut c, "Legoless", 41, 0).await;
            flush(&mut c).await.unwrap();
            let alt = Uuid::new_v4();
            let got = crate::admin::settle_import_name(
                &mut c,
                uid,
                cid,
                false,
                None,
                Some(alt),
                "Legoless",
            )
            .await
            .unwrap();
            assert_eq!(got, "Legoless", "the row being overwritten is not a rival");

            // Control: somebody ELSE's "Legoless" still numbers the import.
            let (other_cid, other_uid) = seed_character(&mut c, "Thorn", 10, 0).await;
            flush(&mut c).await.unwrap();
            let got = crate::admin::settle_import_name(
                &mut c,
                other_uid,
                other_cid,
                false,
                None,
                Some(Uuid::new_v4()),
                "Legoless",
            )
            .await
            .unwrap();
            assert_eq!(got, "Legoless 2");
        }

        /// The outgoing character is kept as ANOTHER alt (the website said so):
        /// it keeps its name, and a same-named import is numbered.
        #[tokio::test]
        async fn an_import_over_a_different_unstamped_alt_does_not_take_its_name() {
            let mut c = db!();
            let (cid, uid) = seed_character(&mut c, "Legoless", 41, 0).await;
            flush(&mut c).await.unwrap();
            let (outgoing, incoming) = (Uuid::new_v4(), Uuid::new_v4());
            let got = crate::admin::settle_import_name(
                &mut c,
                uid,
                cid,
                false,
                Some(outgoing),
                Some(incoming),
                "Legoless",
            )
            .await
            .unwrap();
            assert_eq!(got, "Legoless 2");
        }

        #[test]
        fn only_a_same_character_restamp_releases_the_row_id_key() {
            let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
            assert!(crate::admin::import_rekeys_unstamped_row(
                false,
                None,
                None,
                Some(a)
            ));
            assert!(crate::admin::import_rekeys_unstamped_row(
                false,
                None,
                Some(a),
                Some(a)
            ));
            assert!(!crate::admin::import_rekeys_unstamped_row(
                false,
                None,
                Some(b),
                Some(a)
            ));
            assert!(!crate::admin::import_rekeys_unstamped_row(
                false,
                Some(a),
                None,
                Some(a)
            ));
            assert!(!crate::admin::import_rekeys_unstamped_row(
                false, None, None, None
            ));
            assert!(!crate::admin::import_rekeys_unstamped_row(
                true,
                None,
                None,
                Some(a)
            ));
        }

        #[tokio::test]
        async fn a_generated_name_skips_candidates_other_characters_hold() {
            let mut c = db!();
            let (uid, alt) = (Uuid::new_v4(), Uuid::new_v4());
            // Someone else already holds this character's first three candidates.
            for attempt in 0..3 {
                let name = crate::character_names::combo_candidate(alt, attempt);
                seed_character(&mut c, &name, 5, 0).await;
            }
            flush(&mut c).await.unwrap();
            let got = crate::character_names::settle_name(&mut c, uid, alt, "Adventurer")
                .await
                .unwrap();
            assert_eq!(got, crate::character_names::combo_candidate(alt, 3));
        }

        #[tokio::test]
        async fn an_imported_or_created_taken_name_gets_the_lowest_free_number() {
            let mut c = db!();
            seed_character(&mut c, "Markus Valerius", 30, 0).await;
            seed_character(&mut c, "Ravena", 30, 0).await;
            seed_character(&mut c, "Ravena 2", 30, 0).await;
            flush(&mut c).await.unwrap();
            let (u, a) = (Uuid::new_v4(), Uuid::new_v4());
            assert_eq!(
                crate::character_names::settle_name(&mut c, u, a, "ravena")
                    .await
                    .unwrap(),
                "ravena 3"
            );
            let (u, a) = (Uuid::new_v4(), Uuid::new_v4());
            assert_eq!(
                crate::character_names::settle_name(&mut c, u, a, "Markus Valerius")
                    .await
                    .unwrap(),
                "Markus Valeriu 2",
                "numbered within the client's 16-character limit"
            );
            let (u, a) = (Uuid::new_v4(), Uuid::new_v4());
            assert_eq!(
                crate::character_names::settle_name(&mut c, u, a, "Free Name")
                    .await
                    .unwrap(),
                "Free Name"
            );
        }

        #[tokio::test]
        async fn an_imported_or_created_name_never_keeps_the_ai_marker() {
            let mut c = db!();
            seed_character(&mut c, "Ravena", 30, 0).await;
            flush(&mut c).await.unwrap();
            let settle = |name: &'static str| {
                let (u, a) = (Uuid::new_v4(), Uuid::new_v4());
                (u, a, name)
            };
            for (u, a, name) in [settle("Ravena AI"), settle("Ravena (AI)")] {
                assert_eq!(
                    crate::character_names::settle_name(&mut c, u, a, name)
                        .await
                        .unwrap(),
                    "Ravena 2",
                    "{name:?}: the marker goes, the taken base is numbered"
                );
                diesel::sql_query("DELETE FROM character_names WHERE user_id = $1")
                    .bind::<diesel::sql_types::Uuid, _>(u)
                    .execute(&mut c)
                    .await
                    .unwrap();
            }
            let (u, a) = (Uuid::new_v4(), Uuid::new_v4());
            assert_eq!(
                crate::character_names::settle_name(&mut c, u, a, "Thorn AI")
                    .await
                    .unwrap(),
                "Thorn"
            );
            let (u, a) = (Uuid::new_v4(), Uuid::new_v4());
            assert_eq!(
                crate::character_names::settle_name(&mut c, u, a, "(AI)")
                    .await
                    .unwrap(),
                crate::character_names::combo_candidate(a, 0),
                "nothing left: a generated name"
            );
            // The starter path: a new alt that asks for no name still gets a
            // generated one, never the marker.
            let (uid, alt) = (Uuid::new_v4(), Uuid::new_v4());
            let out = apply_new_alt(
                &mut c,
                &NewAltRequest {
                    name: None,
                    ..new_alt(uid, alt)
                },
                &appearance_cost(),
            )
            .await
            .unwrap();
            assert!(!crate::character_names::is_reserved_ai_name(&out.name));
        }

        #[tokio::test]
        async fn a_player_can_rename_away_from_a_reserved_name_but_not_to_one() {
            let mut c = db!();
            let (cid, uid) = seed_character(&mut c, "Ravena AI", 85, 0).await;
            flush(&mut c).await.unwrap();
            super::super::rename_current_character(&mut c, cid, uid, "Ravena Dawn".into())
                .await
                .expect("the old name only blocks the \"(AI)\" label, not the reserved form");
            flush(&mut c).await.unwrap();
            assert_eq!(live_name(&mut c, cid).await, "Ravena Dawn");
        }

        /// Tracker #527: the rename limit is the PLAYER's. The uniqueness
        /// backfill renames a duplicate even inside its cooldown, and does not
        /// count against the player.
        #[tokio::test]
        async fn the_backfill_renames_through_a_players_rename_cooldown() {
            let mut c = match fixture_without_names().await {
                Some(c) => c,
                None => return eprintln!("SKIP: TEST_DATABASE_URL unset"),
            };
            let (c1, _u1) = seed_character(&mut c, "Twinned", 60, 0).await;
            let (c2, _u2) = seed_character(&mut c, "Twinned", 61, 0).await;
            let now = crate::arena::arena_season::now_unix();
            for cid in [c1, c2] {
                diesel::sql_query(
                    "UPDATE characters SET server_state = jsonb_build_object( \
                       'currentCharacterRenames', jsonb_build_array(jsonb_build_object( \
                         'previousName', 'Before', 'newName', 'Twinned', \
                         'renamedAtSecs', $2::bigint))) WHERE id = $1",
                )
                .bind::<diesel::sql_types::Uuid, _>(cid)
                .bind::<diesel::sql_types::BigInt, _>(now)
                .execute(&mut c)
                .await
                .map(|_: usize| ())
                .unwrap();
            }
            diesel_async::SimpleAsyncConnection::batch_execute(&mut c, NAMES_MIGRATION)
                .await
                .unwrap();
            flush(&mut c).await.unwrap();
            crate::character_names::run_backfill(&mut c, false)
                .await
                .unwrap();
            flush(&mut c).await.unwrap();
            let mut names = vec![live_name(&mut c, c1).await, live_name(&mut c, c2).await];
            names.sort();
            assert_eq!(names, vec!["Twinned".to_string(), "Twinned 2".to_string()]);
            for cid in [c1, c2] {
                let audit: i32 = diesel::sql_query(
                    "SELECT jsonb_array_length(server_state->'currentCharacterRenames') AS n \
                     FROM characters WHERE id = $1",
                )
                .bind::<diesel::sql_types::Uuid, _>(cid)
                .get_result::<AuditLen>(&mut c)
                .await
                .unwrap()
                .n;
                assert_eq!(audit, 1, "the backfill adds no player rename");
            }
        }

        #[derive(diesel::QueryableByName)]
        struct AuditLen {
            #[diesel(sql_type = diesel::sql_types::Integer)]
            n: i32,
        }

        #[tokio::test]
        async fn an_ai_copy_is_recognised_by_its_account_not_its_name() {
            let mut c = db!();
            let (_holder, _) = seed_character(&mut c, "Ravena", 89, 0).await;
            flush(&mut c).await.unwrap();
            // The website's mimic: an isolated account, the bare name.
            let copy_user = Uuid::new_v4();
            crate::character_names::mark_ai_copy_user(&mut c, copy_user)
                .await
                .unwrap();
            let got =
                crate::character_names::settle_name(&mut c, copy_user, Uuid::new_v4(), "Ravena")
                    .await
                    .unwrap();
            assert_eq!(got, "Ravena", "an AI copy keeps the name it copies");
            // `flush` left the check immediate: this insert is checked now.
            diesel::sql_query(
                "INSERT INTO characters (id, user_id, character, data, inventory, wallet, \
                                         server_state) \
                 VALUES ($1, $2, '{\"name\":\"Ravena\",\"level\":89}', '{}', '{}', '{}', '{}')",
            )
            .bind::<diesel::sql_types::Uuid, _>(Uuid::new_v4())
            .bind::<diesel::sql_types::Uuid, _>(copy_user)
            .execute(&mut c)
            .await
            .expect("the copy is outside the registry");
            assert_eq!(registry(&mut c).await, vec![("Ravena".to_string(), false)]);
            // A backfill leaves it alone.
            let plan = crate::character_names::run_backfill(&mut c, true)
                .await
                .unwrap();
            assert!(plan.changes.is_empty(), "{:?}", plan.changes);
        }

        /// The second prod case (2026-11-16): the REAL Yaskrava renamed his main
        /// "Yaskrava AI"; the only other "Yaskrava" is his AI copy (numbered
        /// "Yaskrava 2" by the backfill). Copies do not hold names, so the
        /// player gets the BARE name back — on the repair and on the import path.
        #[tokio::test]
        async fn a_stripped_name_is_bare_when_only_an_ai_copy_holds_it() {
            let mut c = match fixture_without_names().await {
                Some(c) => c,
                None => return eprintln!("SKIP: TEST_DATABASE_URL unset"),
            };
            let (copy_cid, copy_user) = seed_character(&mut c, "Yaskrava", 100, 0).await;
            add_user_row(&mut c, copy_user).await;
            diesel_async::SimpleAsyncConnection::batch_execute(&mut c, NAMES_MIGRATION)
                .await
                .unwrap();
            flush(&mut c).await.unwrap();
            let (pcid, _) = seed_character(&mut c, "Yaskrava AI", 100, 0).await;
            flush(&mut c).await.unwrap();

            let dry = crate::character_names::run_ai_fix(&mut c, true, &[copy_user])
                .await
                .unwrap();
            assert_eq!(dry.renames.len(), 1, "{:?}", dry.renames);
            assert_eq!(
                dry.renames[0].new_name, "Yaskrava",
                "bare: only the copy has it"
            );
            let out = crate::character_names::run_ai_fix(&mut c, false, &[copy_user])
                .await
                .unwrap();
            flush(&mut c).await.expect("commit-time check passes");
            assert_eq!(out.renames, dry.renames);
            assert_eq!(live_name(&mut c, pcid).await, "Yaskrava");
            assert_eq!(
                live_name(&mut c, copy_cid).await,
                "Yaskrava",
                "the copy keeps its name"
            );

            // Import/starter path: the bare name is free of players -> bare;
            // once a player holds it -> numbered.
            let (u, a) = (Uuid::new_v4(), Uuid::new_v4());
            assert_eq!(
                crate::character_names::settle_name(&mut c, u, a, "Thorn (AI)")
                    .await
                    .unwrap(),
                "Thorn"
            );
            let (u, a) = (Uuid::new_v4(), Uuid::new_v4());
            assert_eq!(
                crate::character_names::settle_name(&mut c, u, a, "Yaskrava AI")
                    .await
                    .unwrap(),
                "Yaskrava 2",
                "the player who now holds it keeps it"
            );
        }

        /// The 2026-11-16 repair, on the prod shape: a holder "Ravena", an AI
        /// copy the backfill numbered "Ravena 2", and a player who then took
        /// "Ravena AI".
        #[tokio::test]
        async fn the_ai_fix_restores_copies_and_renames_reserved_names_and_undoes() {
            let mut c = match fixture_without_names().await {
                Some(c) => c,
                None => return eprintln!("SKIP: TEST_DATABASE_URL unset"),
            };
            let (_h, holder) = seed_character(&mut c, "Ravena", 89, 0).await;
            let (copy_cid, copy_user) = seed_character(&mut c, "Ravena", 89, 0).await;
            add_user_row(&mut c, copy_user).await;
            for (device, user, days) in [("h", holder, 30), ("x", Uuid::new_v4(), 1)] {
                diesel::sql_query(format!(
                    "INSERT INTO device_bindings (device_id, user_id, bound_at) \
                     VALUES ('{device}', '{user}', now() - interval '{days} days')"
                ))
                .execute(&mut c)
                .await
                .unwrap();
            }
            diesel_async::SimpleAsyncConnection::batch_execute(&mut c, NAMES_MIGRATION)
                .await
                .unwrap();
            flush(&mut c).await.unwrap();
            // What run b3e053c2 did: the copy, unrecognised, lost the name.
            let backfill = crate::character_names::run_backfill(&mut c, false)
                .await
                .unwrap();
            flush(&mut c).await.unwrap();
            assert_eq!(live_name(&mut c, copy_cid).await, "Ravena 2");
            // Then a player took the marker.
            let (pcid, puid) = seed_character(&mut c, "Ravena AI", 85, 0).await;
            flush(&mut c).await.unwrap();

            let dry =
                crate::character_names::run_ai_fix(&mut c, true, &[copy_user, Uuid::new_v4()])
                    .await
                    .unwrap();
            assert!(dry.run_id.is_none());
            assert_eq!(
                dry.marked,
                vec![copy_user],
                "only existing accounts are marked"
            );
            assert_eq!(dry.restores.len(), 1);
            assert_eq!(
                (
                    dry.restores[0].old_name.as_str(),
                    dry.restores[0].new_name.as_str()
                ),
                ("Ravena 2", "Ravena")
            );
            assert_eq!(dry.renames.len(), 1);
            assert_eq!(dry.renames[0].user_id, puid);
            assert_eq!(
                dry.renames[0].new_name, "Ravena 2",
                "the copy's number is free for players"
            );
            assert_eq!(
                live_name(&mut c, copy_cid).await,
                "Ravena 2",
                "dry run writes nothing"
            );

            let out = crate::character_names::run_ai_fix(&mut c, false, &[copy_user])
                .await
                .unwrap();
            flush(&mut c).await.expect("commit-time check passes");
            assert_eq!(
                out.restores, dry.restores,
                "the dry run names exactly as the run"
            );
            assert_eq!(out.renames, dry.renames);
            assert_eq!(live_name(&mut c, copy_cid).await, "Ravena");
            assert_eq!(live_name(&mut c, pcid).await, "Ravena 2");
            assert_eq!(
                registry(&mut c).await,
                vec![
                    ("Ravena".to_string(), false),
                    ("Ravena 2".to_string(), false)
                ],
                "holder + player; the copy is out"
            );
            let again = crate::character_names::run_ai_fix(&mut c, false, &[copy_user])
                .await
                .unwrap();
            assert!(
                again.run_id.is_none() && again.restores.is_empty() && again.renames.is_empty()
            );
            // The original backfill can no longer re-number the copy.
            let re = crate::character_names::run_backfill(&mut c, true)
                .await
                .unwrap();
            assert!(re.changes.is_empty(), "{:?}", re.changes);
            // The backfill's own undo skips the restored copy (renamed since).
            let _ = backfill;

            let undo = crate::character_names::run_undo(&mut c, out.run_id.unwrap())
                .await
                .unwrap();
            assert_eq!(undo.restored, 2);
            flush(&mut c).await.expect("undo passes the check");
            assert_eq!(live_name(&mut c, copy_cid).await, "Ravena 2");
            assert_eq!(live_name(&mut c, pcid).await, "Ravena AI");
        }

        #[tokio::test]
        async fn existing_duplicates_are_grandfathered_and_keep_working() {
            let mut c = match fixture_without_names().await {
                Some(c) => c,
                None => return eprintln!("SKIP: TEST_DATABASE_URL unset"),
            };
            let older = Uuid::new_v4();
            let (_c1, u1) = seed_character_on_alt(&mut c, "Ísdís", 73, 0, Some(older)).await;
            let alt2 = Uuid::new_v4();
            let (_c2, u2) = seed_character_on_alt(&mut c, "ísdís", 72, 0, Some(alt2)).await;
            add_user_row(&mut c, u2).await;
            diesel::sql_query(
                "INSERT INTO device_bindings (device_id, user_id, bound_at) \
                 VALUES ('old-phone', $1, now() - interval '30 days')",
            )
            .bind::<diesel::sql_types::Uuid, _>(u1)
            .execute(&mut c)
            .await
            .unwrap();
            diesel_async::SimpleAsyncConnection::batch_execute(&mut c, NAMES_MIGRATION)
                .await
                .unwrap();
            assert_eq!(
                registry(&mut c).await,
                vec![("Ísdís".to_string(), false), ("ísdís".to_string(), true)],
                "the oldest (first-bound account) holds the name"
            );
            // The grandfathered one can still park and come back.
            let fresh = Uuid::new_v4();
            apply_new_alt(&mut c, &new_alt(u2, fresh), &appearance_cost())
                .await
                .unwrap();
            flush(&mut c).await.unwrap();
            apply_switch_alt(&mut c, &switch(u2, alt2, None))
                .await
                .unwrap();
            flush(&mut c).await.unwrap();
            // But no third character may join them.
            let (u3, a3) = (Uuid::new_v4(), Uuid::new_v4());
            assert_eq!(
                crate::character_names::settle_name(&mut c, u3, a3, "ÍSDÍS")
                    .await
                    .unwrap(),
                "ÍSDÍS 2"
            );
        }

        /// Prod 2026-11-15: apply failed with "character name Taheen is already
        /// taken". Taheen's HOLDER also had an alt renamed in the same run, in a
        /// group sorted earlier, so its sync ran at commit while the duplicate's
        /// registry row still said "taheen" (grandfathered) — and the holder's own,
        /// unchanged claim was refused against it.
        #[tokio::test]
        async fn the_backfill_survives_a_holder_with_another_renamed_alt() {
            let mut c = match fixture_without_names().await {
                Some(c) => c,
                None => return eprintln!("SKIP: TEST_DATABASE_URL unset"),
            };
            let bind = |user: Uuid, days: i32| {
                format!(
                    "INSERT INTO device_bindings (device_id, user_id, bound_at) \
                     VALUES ('{}', '{user}', now() - interval '{days} days')",
                    Uuid::new_v4()
                )
            };
            // u_holder holds "Taheen" (bound before u_dup) and has a parked "Bob";
            // u_bob is older still, so u_holder's Bob is the one renamed — and
            // "bob" sorts before "taheen".
            let (_ch, u_holder) = seed_character(&mut c, "Taheen", 72, 0).await;
            let (c_dup, u_dup) = seed_character(&mut c, "Taheen", 72, 0).await;
            let (_cb, u_bob) = seed_character(&mut c, "Bob", 10, 0).await;
            let parked = Uuid::new_v4();
            diesel::sql_query(
                "INSERT INTO character_versions \
                   (id, character_id, user_id, source_alt_uuid, name, level, character, data, \
                    inventory, wallet, server_state) \
                 VALUES ($1, $2, $3, $4, 'Bob', 5, '{\"name\":\"Bob\"}', '{}', '{}', '{}', '{}')",
            )
            .bind::<diesel::sql_types::Uuid, _>(Uuid::new_v4())
            .bind::<diesel::sql_types::Uuid, _>(Uuid::new_v4())
            .bind::<diesel::sql_types::Uuid, _>(u_holder)
            .bind::<diesel::sql_types::Uuid, _>(parked)
            .execute(&mut c)
            .await
            .unwrap();
            let binds = [bind(u_bob, 30), bind(u_holder, 20), bind(u_dup, 10)].join(";");
            diesel_async::SimpleAsyncConnection::batch_execute(&mut c, &binds)
                .await
                .unwrap();
            diesel_async::SimpleAsyncConnection::batch_execute(&mut c, NAMES_MIGRATION)
                .await
                .unwrap();
            flush(&mut c).await.unwrap();

            let out = crate::character_names::run_backfill(&mut c, false)
                .await
                .unwrap();
            assert_eq!(out.changes.len(), 2, "{:?}", out.changes);
            flush(&mut c)
                .await
                .expect("the holder's unchanged claim must not be refused mid-commit");
            assert_eq!(live_name(&mut c, c_dup).await, "Taheen 2");
            assert!(registry(&mut c).await.iter().all(|(_, gf)| !gf));
            assert!(
                crate::character_names::run_backfill(&mut c, false)
                    .await
                    .unwrap()
                    .changes
                    .is_empty()
            );
        }

        /// Replays the backfill on a snapshot of prod's names (ids, names, levels,
        /// alt ids, device bindings) when `NAMES_PROD_SNAPSHOT` points at one.
        /// Skips otherwise — the snapshot is player data and is not committed.
        #[tokio::test]
        async fn the_backfill_applies_cleanly_to_a_prod_snapshot() {
            let Ok(path) = std::env::var("NAMES_PROD_SNAPSHOT") else {
                return eprintln!("SKIP: NAMES_PROD_SNAPSHOT unset");
            };
            let mut c = match fixture_without_names().await {
                Some(c) => c,
                None => return eprintln!("SKIP: TEST_DATABASE_URL unset"),
            };
            let dump = std::fs::read_to_string(path).unwrap();
            diesel_async::SimpleAsyncConnection::batch_execute(&mut c, &dump)
                .await
                .unwrap();
            diesel_async::SimpleAsyncConnection::batch_execute(&mut c, NAMES_MIGRATION)
                .await
                .unwrap();
            flush(&mut c).await.unwrap();
            let dry = crate::character_names::run_backfill(&mut c, true)
                .await
                .unwrap();
            let out = crate::character_names::run_backfill(&mut c, false)
                .await
                .unwrap();
            assert_eq!(dry.changes, out.changes);
            flush(&mut c).await.expect("commit-time check passes");
            eprintln!("prod snapshot: {} renames applied", out.changes.len());
            assert!(registry(&mut c).await.iter().all(|(_, gf)| !gf));
            let again = crate::character_names::run_backfill(&mut c, false)
                .await
                .unwrap();
            assert!(again.changes.is_empty(), "{:?}", again.changes);
            let undo = crate::character_names::run_undo(&mut c, out.run_id.unwrap())
                .await
                .unwrap();
            assert_eq!(undo.restored, out.changes.len());
            flush(&mut c).await.expect("undo passes the check");
        }

        #[tokio::test]
        async fn the_backfill_renames_oldest_wins_is_idempotent_and_undoes() {
            let mut c = match fixture_without_names().await {
                Some(c) => c,
                None => return eprintln!("SKIP: TEST_DATABASE_URL unset"),
            };
            let (c_old, u_old) = seed_character(&mut c, "Markus Valerius", 50, 0).await;
            let (c_new, _u_new) = seed_character(&mut c, "markus valerius", 50, 0).await;
            let (c_adv, _) = seed_character(&mut c, "Adventurer", 1, 0).await;
            let (c_ai, _) = seed_character(&mut c, "Markus Valerius (AI)", 1, 0).await;
            diesel::sql_query(
                "INSERT INTO device_bindings (device_id, user_id, bound_at) \
                 VALUES ('p', $1, now() - interval '9 days')",
            )
            .bind::<diesel::sql_types::Uuid, _>(u_old)
            .execute(&mut c)
            .await
            .unwrap();
            // A parked "Adventurer 2" behind a live character of one user, with
            // the customization name the client reads, base64.
            let (c_zed, u_zed) = seed_character(&mut c, "Zed", 9, 0).await;
            let parked_alt = Uuid::new_v4();
            diesel::sql_query(
                "INSERT INTO character_versions \
                   (id, character_id, user_id, source_alt_uuid, name, level, character, data, \
                    inventory, wallet, server_state) \
                 VALUES ($1, $2, $3, $4, 'Adventurer 2', 1, '{\"name\":\"Adventurer 2\"}', \
                   '{\"customization\":{\"Name\":{\"_t\":\"String\",\"_v\":\"QWR2ZW50dXJlciAy\"},\
                     \"NameVersion\":{\"_t\":\"String\",\"_v\":\"base64\"}}}', '{}', '{}', '{}')",
            )
            .bind::<diesel::sql_types::Uuid, _>(Uuid::new_v4())
            .bind::<diesel::sql_types::Uuid, _>(c_zed)
            .bind::<diesel::sql_types::Uuid, _>(u_zed)
            .bind::<diesel::sql_types::Uuid, _>(parked_alt)
            .execute(&mut c)
            .await
            .unwrap();
            diesel_async::SimpleAsyncConnection::batch_execute(&mut c, NAMES_MIGRATION)
                .await
                .unwrap();
            flush(&mut c).await.unwrap();

            // Dry run: a plan, no writes.
            let plan = crate::character_names::run_backfill(&mut c, true)
                .await
                .unwrap();
            assert_eq!(plan.changes.len(), 3, "{:?}", plan.changes);
            assert!(plan.run_id.is_none());
            assert_eq!(live_name(&mut c, c_new).await, "markus valerius");

            let applied = crate::character_names::run_backfill(&mut c, false)
                .await
                .unwrap();
            assert_eq!(
                applied.changes, plan.changes,
                "the dry run names exactly as the run"
            );
            flush(&mut c).await.unwrap();
            assert_eq!(
                live_name(&mut c, c_old).await,
                "Markus Valerius",
                "oldest keeps it"
            );
            assert_eq!(live_name(&mut c, c_new).await, "markus valeriu 2");
            assert_eq!(
                live_name(&mut c, c_ai).await,
                "Markus Valerius (AI)",
                "AI untouched"
            );
            let adv = live_name(&mut c, c_adv).await;
            assert_eq!(adv, crate::character_names::combo_candidate(c_adv, 0));
            let parked: VersionRow = diesel::sql_query(
                "SELECT name, level, reason, source_alt_uuid, server_state, inventory, town \
                   FROM character_versions WHERE source_alt_uuid = $1",
            )
            .bind::<diesel::sql_types::Uuid, _>(parked_alt)
            .get_result(&mut c)
            .await
            .unwrap();
            assert_eq!(
                parked.name,
                crate::character_names::combo_candidate(parked_alt, 0)
            );
            #[derive(diesel::QueryableByName)]
            struct D {
                #[diesel(sql_type = diesel::sql_types::Jsonb)]
                data: serde_json::Value,
            }
            let d: D =
                diesel::sql_query("SELECT data FROM character_versions WHERE source_alt_uuid = $1")
                    .bind::<diesel::sql_types::Uuid, _>(parked_alt)
                    .get_result(&mut c)
                    .await
                    .unwrap();
            let mut expect = serde_json::json!({"Name": {"_t": "String", "_v": ""},
                "NameVersion": {"_t": "String", "_v": "base64"}});
            crate::character_names::set_customization_name(&mut expect, &parked.name);
            assert_eq!(
                d.data["customization"]["Name"], expect["Name"],
                "client-side name too"
            );
            assert!(
                registry(&mut c).await.iter().all(|(_, gf)| !gf),
                "nothing grandfathered"
            );

            // Idempotent.
            let again = crate::character_names::run_backfill(&mut c, false)
                .await
                .unwrap();
            assert!(again.changes.is_empty(), "{:?}", again.changes);

            // Undo restores every old name, and the restored duplicates pass.
            let undo = crate::character_names::run_undo(&mut c, applied.run_id.unwrap())
                .await
                .unwrap();
            assert_eq!(undo.restored, 3);
            flush(&mut c).await.unwrap();
            assert_eq!(live_name(&mut c, c_new).await, "markus valerius");
            assert_eq!(live_name(&mut c, c_adv).await, "Adventurer");
            #[derive(diesel::QueryableByName)]
            struct I {
                #[diesel(sql_type = diesel::sql_types::Uuid)]
                id: Uuid,
            }
            let i: I =
                diesel::sql_query("SELECT id FROM character_versions WHERE source_alt_uuid = $1")
                    .bind::<diesel::sql_types::Uuid, _>(parked_alt)
                    .get_result(&mut c)
                    .await
                    .unwrap();
            assert_eq!(version(&mut c, i.id).await.name, "Adventurer 2");
        }

        /// The cap counts what the account holds: every kept alt, plus the live
        /// character under its own id or, unstamped, under the hint it is about
        /// to be filed under — a hint naming a kept alt is not a second one.
        /// This is the check an import flagged `newAlt` (a level-48 clone) runs.
        #[tokio::test]
        async fn the_alt_cap_counts_the_live_character_once() {
            let mut c = db!();
            let (cid, uid) = seed_character(&mut c, "Adventurer", 48, 10).await;
            let kept: Vec<Uuid> = (0..MAX_ALTS_PER_USER - 2).map(|_| Uuid::new_v4()).collect();
            for alt in &kept {
                snapshot_character(&mut c, cid, uid, Some(*alt), "import", false)
                    .await
                    .unwrap();
            }
            let live_unstamped = Some(None);
            // 8 kept + the live one under a new hint = 9: room for a tenth.
            refuse_unless_new_alt(
                &mut c,
                uid,
                live_unstamped,
                Uuid::new_v4(),
                Some(Uuid::new_v4()),
            )
            .await
            .unwrap();
            // Under a hint that is already kept: still 8.
            refuse_unless_new_alt(&mut c, uid, live_unstamped, Uuid::new_v4(), Some(kept[0]))
                .await
                .unwrap();

            snapshot_character(&mut c, cid, uid, Some(Uuid::new_v4()), "import", false)
                .await
                .unwrap();
            // 9 kept + the live one under a new hint = 10: full.
            let err = refuse_unless_new_alt(
                &mut c,
                uid,
                live_unstamped,
                Uuid::new_v4(),
                Some(Uuid::new_v4()),
            )
            .await
            .unwrap_err();
            assert!(error_code(&err).contains("error_code: 94"), "{err:?}");
            // 9 kept, live filed under one of them: room for one more.
            refuse_unless_new_alt(&mut c, uid, live_unstamped, Uuid::new_v4(), Some(kept[1]))
                .await
                .unwrap();
            // Starting an alt that is already kept is refused as before (91).
            let err = refuse_unless_new_alt(&mut c, uid, live_unstamped, kept[2], Some(kept[1]))
                .await
                .unwrap_err();
            assert!(error_code(&err).contains("error_code: 91"), "{err:?}");
        }

        /// An import's snapshot of an unstamped row goes under the outgoing
        /// hint when there is one, never under the alt arriving.
        #[test]
        fn an_import_files_an_unstamped_row_under_the_outgoing_hint() {
            let (incoming, hint) = (Some(Uuid::new_v4()), Some(Uuid::new_v4()));
            assert_eq!(snapshot_fallback_alt(hint, incoming), hint);
            assert_eq!(
                snapshot_fallback_alt(None, incoming),
                incoming,
                "unchanged without a hint"
            );
            assert_eq!(snapshot_fallback_alt(incoming, incoming), incoming);
            assert_eq!(snapshot_fallback_alt(None, None), None);
        }

        /// CONTROL: restoring a version taken before quests were kept leaves
        /// the quest table exactly as it was. Such a version has nothing to put
        /// in their place, so emptying the board would only lose rows.
        #[tokio::test]
        async fn restoring_a_version_without_kept_quests_leaves_quests_alone() {
            let mut c = db!();
            let (cid, uid) = seed_character(&mut c, "Swanne", 100, 0).await;
            let kept = snapshot_character(&mut c, cid, uid, None, "import", false)
                .await
                .unwrap();
            let q = seed_quest(&mut c, cid, "still here").await;

            apply_restore(&mut c, kept).await.unwrap();

            let rows = quests_of(&mut c, cid).await;
            assert_eq!(rows.iter().map(|r| r.id).collect::<Vec<_>>(), vec![q]);
        }

        /// The import rule: park unless both sides are known to be one alt.
        #[test]
        fn an_import_parks_quests_unless_it_is_the_same_alt() {
            let (a, b) = (Some(Uuid::new_v4()), Some(Uuid::new_v4()));
            assert!(
                !import_parks_quests(a, a),
                "re-import of the live alt keeps progress"
            );
            assert!(import_parks_quests(a, b));
            assert!(import_parks_quests(None, a));
            assert!(import_parks_quests(a, None));
            assert!(import_parks_quests(None, None), "unknown is not 'the same'");
        }

        /// Owner decision 2026-10-10: "Alts are different characters entirely.
        /// They are in different guilds, have different gear, level etc., so
        /// nothing shared between." Guild membership, ban lists, open donation
        /// requests, the Free for All and creation-allowance ledgers, arena
        /// standings and season rewards all follow the alt that made them.
        /// Board 23 (HauDrauf): rank rewards by the h2h Elo board, and the season
        /// switching itself at 00:00 UTC on the 1st — through the one close.
        mod board23_elo_awards_and_monthly_switch {
            use super::super::super::{NextSeason, auto_rollover_tick, close_season};
            use super::*;
            use crate::arena::season_rollover::next_month_boundary;
            use diesel_async::SimpleAsyncConnection;

            /// 2027-02-01 00:00 UTC and 2027-03-01 00:00 UTC.
            const FEB_1: i64 = 1_801_440_000;
            const MAR_1: i64 = 1_803_859_200;

            async fn db() -> Option<AsyncPgConnection> {
                let mut c = fixture().await?;
                for ddl in [
                    include_str!(
                        "../../migrations/2026-09-27-000000-0000_add_arena_ranking_v2/up.sql"
                    ),
                    include_str!(
                        "../../migrations/2026-09-27-010000-0000_add_arena_h2h_season_ratings/up.sql"
                    ),
                    include_str!("../../migrations/2026-10-11-000000-0000_h2h_ratings_per_alt/up.sql"),
                ] {
                    c.batch_execute(ddl).await.unwrap();
                }
                Some(c)
            }

            macro_rules! db2 {
                () => {
                    match db().await {
                        Some(c) => c,
                        None => {
                            eprintln!("SKIP: TEST_DATABASE_URL unset — board 23 NOT verified");
                            return;
                        }
                    }
                };
            }

            async fn sql(c: &mut AsyncPgConnection, s: &str) {
                c.batch_execute(s).await.unwrap();
            }

            #[derive(diesel::QueryableByName, Debug, PartialEq)]
            struct Award {
                #[diesel(sql_type = diesel::sql_types::Uuid)]
                character_id: Uuid,
                #[diesel(sql_type = diesel::sql_types::Text)]
                tier: String,
                #[diesel(sql_type = diesel::sql_types::Integer)]
                rank: i32,
                #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
                source_alt_uuid: Option<Uuid>,
            }

            async fn awards(c: &mut AsyncPgConnection, season: Uuid, kind: &str) -> Vec<Award> {
                diesel::sql_query(format!(
                    "SELECT character_id, tier, rank, source_alt_uuid FROM arena_season_awards \
                      WHERE season_id = '{season}' AND kind = '{kind}' ORDER BY rank"
                ))
                .get_results(c)
                .await
                .unwrap()
            }

            #[derive(diesel::QueryableByName, Debug)]
            struct Season {
                #[diesel(sql_type = diesel::sql_types::Uuid)]
                id: Uuid,
                #[diesel(sql_type = diesel::sql_types::Integer)]
                number: i32,
                #[diesel(sql_type = diesel::sql_types::Text)]
                name: String,
                #[diesel(sql_type = diesel::sql_types::BigInt)]
                ends_at: i64,
                #[diesel(sql_type = diesel::sql_types::Text)]
                status: String,
            }

            async fn seasons(c: &mut AsyncPgConnection) -> Vec<Season> {
                diesel::sql_query(
                    "SELECT id, number, name, ends_at, status FROM arena_seasons ORDER BY number",
                )
                .get_results(c)
                .await
                .unwrap()
            }

            async fn season(c: &mut AsyncPgConnection, number: i32, starts: i64, ends: i64, status: &str) -> Uuid {
                let id = Uuid::new_v4();
                sql(c, &format!(
                    "INSERT INTO arena_seasons (id, number, name, starts_at, ends_at, status) \
                     VALUES ('{id}', {number}, 'S{number}', {starts}, {ends}, '{status}')"
                ))
                .await;
                id
            }

            async fn cups(c: &mut AsyncPgConnection, cid: Uuid, delta: i64) {
                sql(c, &format!(
                    "INSERT INTO arena_match_results (id, character_id, win, trophy_delta, recorded_at) \
                     VALUES ('{}', '{cid}', true, {delta}, to_timestamp(2000))",
                    Uuid::new_v4()
                ))
                .await;
            }

            async fn elo(c: &mut AsyncPgConnection, season: Uuid, cid: Uuid, alt: Uuid, rating: i32, matches: i32, last: i64) {
                sql(c, &format!(
                    "INSERT INTO arena_h2h_season_ratings \
                       (season_id, character_id, alt_key, rating, wins, losses, ties, matches, last_match_at) \
                     VALUES ('{season}', '{cid}', '{alt}', {rating}, {matches}, 0, 0, {matches}, to_timestamp({last}))"
                ))
                .await;
            }

            /// Ravena's case: 11th on cups, top 10 on Elo. The cups leader with
            /// too few h2h matches gets only the top100 floor; ties on rating go to the
            /// player with more h2h matches. arena_reached still follows cups.
            #[tokio::test]
            async fn the_close_pays_rank_rewards_by_the_h2h_board() {
                let mut c = db2!();
                let s = season(&mut c, 4, 1_000, 4_000_000_000, "active").await;
                let (cups_leader, _) = seed_character_on_alt(&mut c, "Leader", 50, 0, None).await;
                let (ravena, _) = seed_character_on_alt(&mut c, "Ravena", 50, 0, None).await;
                let alt = Uuid::new_v4();
                let (tie_more, _) = seed_character_on_alt(&mut c, "TieMore", 50, 0, Some(alt)).await;
                let (tie_fewer, _) = seed_character_on_alt(&mut c, "TieFewer", 50, 0, None).await;
                cups(&mut c, cups_leader, 900).await;
                cups(&mut c, ravena, 100).await;
                cups(&mut c, tie_more, 50).await;
                cups(&mut c, tie_fewer, 40).await;
                elo(&mut c, s, cups_leader, cups_leader, 1_400, 2, 3_000).await; // below min 3
                elo(&mut c, s, ravena, ravena, 1_250, 9, 3_000).await;
                elo(&mut c, s, tie_fewer, tie_fewer, 1_100, 4, 3_000).await;
                elo(&mut c, s, tie_more, alt, 1_100, 6, 3_000).await;

                let r = close_season(&mut c, s, NextSeason::Nothing, 3).await.unwrap();
                assert_eq!((r.ranked_characters, r.h2h_ranked), (4, 3));

                let mut got: Vec<_> = awards(&mut c, s, "rank")
                    .await
                    .into_iter()
                    .map(|a| (a.character_id, a.tier, a.rank, a.source_alt_uuid))
                    .collect();
                got.sort();
                let mut want = vec![
                    (ravena, "top10".to_string(), 1, None),
                    (tie_more, "top10".to_string(), 2, Some(alt)),
                    (tie_fewer, "top10".to_string(), 3, None),
                    // Board-23 floor: on the cups ladder (1st), not on the Elo board.
                    (cups_leader, "top100".to_string(), 1, None),
                ];
                want.sort();
                assert_eq!(got, want);
                let reached = awards(&mut c, s, "arena_reached").await;
                assert_eq!(reached.len(), 4, "participation is still paid from the cups ladder");
                assert_eq!(reached[0].character_id, cups_leader);
                assert_eq!(seasons(&mut c).await[0].status, "ended");
            }

            /// Board-23 floor through the real close: every alt the cups freeze
            /// lists gets one rank award; an AI copy and an operator test alt with
            /// cups are not listed, so get none; an Elo award is not doubled.
            #[tokio::test]
            async fn the_close_gives_every_ladder_alt_at_least_top100() {
                let mut c = db2!();
                let s = season(&mut c, 4, 1_000, 4_000_000_000, "active").await;
                let (elo_player, _) = seed_character_on_alt(&mut c, "Elo", 50, 0, None).await;
                let alt = Uuid::new_v4();
                let (visitor, _) = seed_character_on_alt(&mut c, "Visitor", 20, 0, Some(alt)).await;
                let (zero, _) = seed_character_on_alt(&mut c, "Zero", 10, 0, None).await;
                let (ai, ai_user) = seed_character_on_alt(&mut c, "Copy", 50, 0, None).await;
                let tst_alt = Uuid::new_v4();
                let (tst, tst_user) = seed_character_on_alt(&mut c, "T (TST)", 50, 0, Some(tst_alt)).await;
                sql(&mut c, &format!("INSERT INTO arena_ai_copy_users (user_id) VALUES ('{ai_user}')")).await;
                sql(&mut c, &format!(
                    "INSERT INTO test_characters (alt_uuid, user_id, marked_by) VALUES ('{tst_alt}', '{tst_user}', 't')"
                ))
                .await;
                cups(&mut c, elo_player, 300).await;
                cups(&mut c, visitor, 30).await;
                cups(&mut c, zero, -10).await; // listed with 0 cups
                cups(&mut c, ai, 500).await;
                cups(&mut c, tst, 500).await;
                elo(&mut c, s, elo_player, elo_player, 1_200, 5, 3_000).await;

                let r = close_season(&mut c, s, NextSeason::Nothing, 3).await.unwrap();
                assert_eq!((r.ranked_characters, r.h2h_ranked), (3, 1));
                let mut got: Vec<_> = awards(&mut c, s, "rank")
                    .await
                    .into_iter()
                    .map(|a| (a.character_id, a.tier, a.source_alt_uuid))
                    .collect();
                got.sort();
                let mut want = vec![
                    (elo_player, "top10".to_string(), None),
                    (visitor, "top100".to_string(), Some(alt)),
                    (zero, "top100".to_string(), None),
                ];
                want.sort();
                assert_eq!(got, want);
            }

            /// The monthly switch: nothing before `ends_at` + grace, then exactly
            /// one close that creates the calendar-month season; a second tick
            /// and a restart find nothing to do.
            #[tokio::test]
            async fn the_switch_waits_for_midnight_then_opens_the_calendar_month() {
                let mut c = db2!();
                let s5 = season(&mut c, 5, 1_000, FEB_1, "active").await;

                assert!(auto_rollover_tick(&mut c, Some(FEB_1 - 1), 3).await.unwrap().is_none());
                assert!(
                    close_season(&mut c, s5, NextSeason::AutoMonthly { now: Some(FEB_1 - 1) }, 3)
                        .await
                        .is_err(),
                    "the close itself refuses a season that has not reached its end"
                );
                assert_eq!(seasons(&mut c).await[0].status, "active");

                let r = auto_rollover_tick(&mut c, Some(FEB_1 + 150), 3).await.unwrap().unwrap();
                assert_eq!(r.season_id, s5);
                assert_eq!(r.next_season_created.as_deref(), Some("Season 6 · February 2027"));
                let all = seasons(&mut c).await;
                assert_eq!(all.len(), 2);
                assert_eq!(all[0].status, "ended");
                assert_eq!(
                    (all[1].number, all[1].name.as_str(), all[1].ends_at, all[1].status.as_str()),
                    (6, "Season 6 · February 2027", MAR_1, "active")
                );
                assert_eq!(r.next_season_id, Some(all[1].id));
                assert_eq!(next_month_boundary(FEB_1 + 150), MAR_1);

                assert!(auto_rollover_tick(&mut c, Some(FEB_1 + 300), 3).await.unwrap().is_none());
                assert_eq!(seasons(&mut c).await.len(), 2, "idempotent: no second season");
            }

            /// Grace: results of fights still running at midnight land first.
            /// 119 s after the boundary nothing happens; at 120 s it switches.
            #[tokio::test]
            async fn the_switch_waits_two_minutes_past_the_boundary() {
                let mut c = db2!();
                let s5 = season(&mut c, 5, 1_000, FEB_1, "active").await;
                assert!(auto_rollover_tick(&mut c, Some(FEB_1 + 119), 3).await.unwrap().is_none());
                assert!(
                    close_season(&mut c, s5, NextSeason::AutoMonthly { now: Some(FEB_1 + 119) }, 3)
                        .await
                        .is_err()
                );
                assert_eq!(seasons(&mut c).await.len(), 1);
                let r = auto_rollover_tick(&mut c, Some(FEB_1 + 120), 3).await.unwrap().unwrap();
                assert_eq!(r.season_id, s5);
            }

            /// With no override the switch reads the DATABASE clock: a season
            /// that ended on a past boundary is closed, one ending in 2030 is not.
            #[tokio::test]
            async fn the_switch_uses_the_database_clock() {
                let mut c = db2!();
                const JAN_1_2030: i64 = 1_893_456_000;
                let future = season(&mut c, 5, 1_000, JAN_1_2030, "active").await;
                assert!(auto_rollover_tick(&mut c, None, 3).await.unwrap().is_none());
                sql(&mut c, &format!("UPDATE arena_seasons SET status = 'ended' WHERE id = '{future}'")).await;

                // 2026-11-01 .. 2026-12-01, long past by the database's now().
                let (nov1, dec1) = (1_793_491_200, 1_796_083_200);
                let past = season(&mut c, 6, nov1, dec1, "active").await;
                let r = auto_rollover_tick(&mut c, None, 3).await.unwrap().unwrap();
                assert_eq!(r.season_id, past);
                assert!(r.next_season_created.is_some());
            }

            /// An active row whose end is not 00:00 UTC on a 1st (Season 5 as it
            /// stood at 07:00), or a stub shorter than a week, is refused: an
            /// error for the task to report, and nothing written.
            #[tokio::test]
            async fn the_switch_refuses_off_boundary_and_stub_seasons() {
                let mut c = db2!();
                let odd = season(&mut c, 5, 1_000, FEB_1 + 7 * 3_600, "active").await;
                assert!(auto_rollover_tick(&mut c, Some(FEB_1 + 86_400), 3).await.is_err());
                let all = seasons(&mut c).await;
                assert_eq!((all.len(), all[0].status.as_str()), (1, "active"), "nothing written");
                sql(&mut c, &format!("UPDATE arena_seasons SET status = 'ended' WHERE id = '{odd}'")).await;

                let stub = season(&mut c, 6, FEB_1 - 3 * 86_400, FEB_1, "active").await;
                assert!(auto_rollover_tick(&mut c, Some(FEB_1 + 86_400), 3).await.is_err());
                let all = seasons(&mut c).await;
                assert_eq!(all.len(), 2, "no season created");
                assert_eq!(all.iter().find(|x| x.id == stub).unwrap().status, "active");
                assert_eq!(
                    n_awards(&mut c).await,
                    0,
                    "no awards recorded for a refused season"
                );
            }

            async fn n_awards(c: &mut AsyncPgConnection) -> usize {
                #[derive(diesel::QueryableByName)]
                struct N {
                    #[diesel(sql_type = diesel::sql_types::BigInt)]
                    n: i64,
                }
                diesel::sql_query("SELECT count(*) AS n FROM arena_season_awards")
                    .get_result::<N>(c)
                    .await
                    .unwrap()
                    .n as usize
            }

            /// The scheduled season starting closest to the boundary is opened;
            /// a stale one (planned weeks ago), one for later in the month and
            /// one ending off a boundary are left alone.
            #[tokio::test]
            async fn the_switch_opens_only_a_scheduled_season_due_at_the_boundary() {
                let mut c = db2!();
                let s5 = season(&mut c, 5, 1_000, FEB_1, "active").await;
                let stale = season(&mut c, 6, FEB_1 - 20 * 86_400, MAR_1, "scheduled").await;
                let near = season(&mut c, 7, FEB_1 + 3_600, MAR_1, "scheduled").await;
                let due = season(&mut c, 8, FEB_1, MAR_1, "scheduled").await;
                let later = season(&mut c, 9, FEB_1 + 20 * 86_400, MAR_1, "scheduled").await;
                let odd_end = season(&mut c, 10, FEB_1, MAR_1 + 3_600, "scheduled").await;

                let r = auto_rollover_tick(&mut c, Some(FEB_1 + 150), 3).await.unwrap().unwrap();
                assert_eq!((r.season_id, r.next_season_id), (s5, Some(due)));
                assert_eq!(r.next_season_created, None);
                let status: Vec<_> = seasons(&mut c)
                    .await
                    .into_iter()
                    .map(|x| (x.id, x.status))
                    .collect();
                let sched = "scheduled".to_string();
                assert_eq!(
                    status,
                    vec![
                        (s5, "ended".to_string()),
                        (stale, sched.clone()),
                        (near, sched.clone()),
                        (due, "active".to_string()),
                        (later, sched.clone()),
                        (odd_end, sched),
                    ]
                );
            }

            /// Only stale scheduled rows: they are ignored and the calendar month
            /// is created.
            #[tokio::test]
            async fn stale_scheduled_rows_do_not_become_the_next_season() {
                let mut c = db2!();
                season(&mut c, 5, 1_000, FEB_1, "active").await;
                let stale = season(&mut c, 6, FEB_1 - 20 * 86_400, MAR_1, "scheduled").await;
                let r = auto_rollover_tick(&mut c, Some(FEB_1 + 150), 3).await.unwrap().unwrap();
                assert_eq!(r.next_season_created.as_deref(), Some("Season 7 · February 2027"));
                let all = seasons(&mut c).await;
                assert_eq!(all.iter().find(|x| x.id == stale).unwrap().status, "scheduled");
                assert_eq!(all.last().unwrap().status, "active");
            }
        }

        mod alts_are_separate_characters {
            use super::super::super::{
                apply_restore, award_belongs_to_alt_for_tests, import_is_another_alt, import_outgoing_alt,
                restore_incoming_alt_state, snapshot_character_parking,
            };
            use super::*;
            use crate::arena::season_store;
            use diesel_async::SimpleAsyncConnection;

            async fn sql(c: &mut AsyncPgConnection, statements: &str) {
                c.batch_execute(statements).await.unwrap();
            }

            #[derive(diesel::QueryableByName)]
            struct N {
                #[diesel(sql_type = diesel::sql_types::BigInt)]
                n: i64,
            }

            async fn n(c: &mut AsyncPgConnection, query: &str) -> i64 {
                diesel::sql_query(query).get_result::<N>(c).await.unwrap().n
            }

            #[derive(diesel::QueryableByName, Debug, PartialEq)]
            struct Membership {
                #[diesel(sql_type = diesel::sql_types::Text)]
                guild_id: String,
                #[diesel(sql_type = diesel::sql_types::Text)]
                rank: String,
            }

            async fn guild_of(c: &mut AsyncPgConnection, uid: Uuid) -> Option<(String, String)> {
                diesel::sql_query(format!(
                    "SELECT guild_id, rank FROM guild_members WHERE user_id = '{uid}'"
                ))
                .get_results::<Membership>(c)
                .await
                .unwrap()
                .into_iter()
                .next()
                .map(|m| (m.guild_id, m.rank))
            }

            /// Give `alt` a kept version from BEFORE this change — no parked
            /// keys at all — then put the live row back on `back_to`.
            async fn legacy_version(
                c: &mut AsyncPgConnection,
                cid: Uuid,
                uid: Uuid,
                alt: Uuid,
                back_to: Uuid,
            ) {
                sql(
                    c,
                    &format!("UPDATE characters SET source_alt_uuid = '{alt}' WHERE id = '{cid}'"),
                )
                .await;
                snapshot_character(c, cid, uid, None, "import", false)
                    .await
                    .unwrap();
                // Older than anything the test does next: `saved_at` has
                // one-second resolution and `now()` is frozen in a transaction,
                // so without this "newest version" would be a coin toss.
                sql(c, &format!(
                    "UPDATE character_versions SET saved_at = saved_at - 100 WHERE source_alt_uuid = '{alt}'; \
                     UPDATE characters SET source_alt_uuid = '{back_to}' WHERE id = '{cid}'"
                ))
                .await;
            }

            /// Put `alt` on the live row with `character` JSON and keep a
            /// version of it the way a real switch does (rows parked), then hand
            /// the live row to `back_to`.
            async fn parked_version(
                c: &mut AsyncPgConnection,
                cid: Uuid,
                uid: Uuid,
                alt: Uuid,
                character: &str,
                back_to: Uuid,
            ) {
                sql(c, &format!(
                    "UPDATE characters SET source_alt_uuid = '{alt}', character = '{character}'::jsonb \
                     WHERE id = '{cid}'"
                ))
                .await;
                snapshot_character(c, cid, uid, None, "switch", true)
                    .await
                    .unwrap();
                sql(
                    c,
                    &format!(
                        "UPDATE characters SET source_alt_uuid = '{back_to}' WHERE id = '{cid}'"
                    ),
                )
                .await;
            }

            async fn guilds(c: &mut AsyncPgConnection) {
                sql(
                    c,
                    "INSERT INTO guilds (id, name, tag_id) VALUES \
                        ('ga', 'Guild A', '0001'), ('gb', 'Guild B', '0002'), \
                        ('gx', 'Banned From', '0003')",
                )
                .await;
            }

            /// Report #832: a join request belongs to the alt that sent it and
            /// stays in the guild's queue while another alt is played. It used
            /// to be parked in the version, so the leaders saw it only while
            /// that alt was played (Wuuthrad's Anevar -> SØVNGÅRD).
            #[tokio::test]
            async fn a_join_request_stays_queued_while_its_alt_is_not_played() {
                let mut c = db!();
                let (alt_a, alt_b) = (Uuid::new_v4(), Uuid::new_v4());
                let (cid, uid) = seed_character_on_alt(&mut c, "Anevar", 55, 0, Some(alt_a)).await;
                legacy_version(&mut c, cid, uid, alt_b, alt_a).await;
                guilds(&mut c).await;
                sql(&mut c, &format!(
                    "INSERT INTO guild_applications (guild_id, user_id, character_id, state, \
                         creation_time, alt_key) VALUES ('ga', '{uid}', '{cid}', 'APPLIED', 10, '{alt_a}')"
                ))
                .await;
                let queued = format!(
                    "SELECT count(*) AS n FROM guild_applications \
                      WHERE guild_id = 'ga' AND user_id = '{uid}' AND alt_key = '{alt_a}'"
                );
                assert_eq!(n(&mut c, &queued).await, 1, "control: A asked");

                apply_switch_alt(&mut c, &switch(uid, alt_b, None))
                    .await
                    .unwrap();
                assert_eq!(
                    n(&mut c, &queued).await,
                    1,
                    "B is played: A's request must stay where the leaders can decide it"
                );

                // B may ask a guild of its own meanwhile; both requests coexist.
                sql(&mut c, &format!(
                    "INSERT INTO guild_applications (guild_id, user_id, character_id, state, \
                         creation_time, alt_key) VALUES ('gb', '{uid}', '{cid}', 'APPLIED', 20, '{alt_b}')"
                ))
                .await;

                apply_switch_alt(&mut c, &switch(uid, alt_a, None))
                    .await
                    .unwrap();
                assert_eq!(
                    n(&mut c, &queued).await,
                    1,
                    "back on A: one request, not two"
                );
                assert_eq!(
                    n(&mut c, "SELECT count(*) AS n FROM guild_applications").await,
                    2,
                    "and B's is still B's"
                );
            }

            /// A version that parked a request the old way brings it back when its
            /// alt is next played, filed under that alt.
            #[tokio::test]
            async fn a_request_parked_the_old_way_comes_back_under_its_alt() {
                let mut c = db!();
                let (alt_a, alt_b) = (Uuid::new_v4(), Uuid::new_v4());
                let (cid, uid) = seed_character_on_alt(&mut c, "Odin", 89, 0, Some(alt_a)).await;
                legacy_version(&mut c, cid, uid, alt_b, alt_a).await;
                guilds(&mut c).await;
                sql(&mut c, &format!(
                    "UPDATE character_versions SET server_state = server_state || \
                         '{{\"parkedGuildApplications\":[{{\"guild_id\":\"gb\",\"state\":\"APPLIED\",\"creation_time\":1796427224}}]}}'::jsonb \
                      WHERE source_alt_uuid = '{alt_b}'"
                ))
                .await;

                apply_switch_alt(&mut c, &switch(uid, alt_b, None))
                    .await
                    .unwrap();
                assert_eq!(
                    n(
                        &mut c,
                        &format!(
                            "SELECT count(*) AS n FROM guild_applications WHERE guild_id = 'gb' \
                           AND user_id = '{uid}' AND alt_key = '{alt_b}' \
                           AND creation_time = 1796427224"
                        )
                    )
                    .await,
                    1
                );
                apply_switch_alt(&mut c, &switch(uid, alt_a, None))
                    .await
                    .unwrap();
                assert_eq!(
                    n(&mut c, "SELECT count(*) AS n FROM guild_applications").await,
                    1,
                    "leaving B no longer parks it"
                );
            }

            /// The full round trip A -> B -> A -> B, B's only version from before
            /// this change.
            #[tokio::test]
            async fn guild_and_ledgers_follow_their_alt() {
                let mut c = db!();
                let (alt_a, alt_b) = (Uuid::new_v4(), Uuid::new_v4());
                let (cid, uid) = seed_character_on_alt(&mut c, "Aran", 40, 0, Some(alt_a)).await;
                legacy_version(&mut c, cid, uid, alt_b, alt_a).await;
                guilds(&mut c).await;
                let (run, currency, item) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
                sql(&mut c, &format!(
                    "INSERT INTO guild_members (guild_id, user_id, character_id, rank, join_date) \
                         VALUES ('ga', '{uid}', '{cid}', 'GRANDMASTER', 100); \
                     INSERT INTO guild_removals (guild_id, user_id, removed_at, banned) \
                         VALUES ('gx', '{uid}', 5, true); \
                     INSERT INTO guild_exchanges (id, guild_id, requester_user_id, \
                         requester_character_id, item_template_id, donation_sum) \
                         VALUES ('open', 'ga', '{uid}', '{cid}', '{item}', 3); \
                     INSERT INTO guild_exchanges (id, guild_id, requester_user_id, \
                         requester_character_id, item_template_id, donation_sum, redeemed, \
                         redeemed_amount) \
                         VALUES ('done', 'ga', '{uid}', '{cid}', '{item}', 4, true, 4); \
                     INSERT INTO free_for_all_runs (id, opens_at, closes_at, gems) \
                         VALUES ('{run}', 1, 2, 100); \
                     INSERT INTO free_for_all_grants (run_id, character_id, gems, granted_at) \
                         VALUES ('{run}', '{cid}', 100, 7); \
                     INSERT INTO character_creation_allowance (character_id, currency_id, amount) \
                         VALUES ('{cid}', '{currency}', 50);"
                ))
                .await;
                let a_rows = format!(
                    "SELECT (SELECT count(*) FROM guild_members WHERE user_id = '{uid}') \
                          + (SELECT count(*) FROM guild_removals WHERE user_id = '{uid}') \
                          + (SELECT count(*) FROM free_for_all_grants WHERE character_id = '{cid}') \
                          + (SELECT count(*) FROM character_creation_allowance \
                              WHERE character_id = '{cid}') AS n"
                );
                assert_eq!(n(&mut c, &a_rows).await, 4, "control: A holds all four");
                // A's open request is the guild's to see and give to whoever is
                // played (#667): it stays live, filed under A.
                let a_request = format!(
                    "SELECT count(*) AS n FROM guild_exchanges WHERE id = 'open' \
                       AND donation_sum = 3 AND requester_character_id = '{cid}' \
                       AND requester_user_id = '{uid}' AND NOT redeemed \
                       AND requester_alt_key = '{alt_a}'"
                );

                // A -> B. B's version predates this, so B arrives with none of it.
                let out = apply_switch_alt(&mut c, &switch(uid, alt_b, None))
                    .await
                    .unwrap();
                assert_eq!(
                    n(&mut c, &a_rows).await,
                    0,
                    "nothing of A's may stay live on B"
                );
                assert_eq!(
                    n(&mut c, &a_request).await,
                    1,
                    "A's open request stays on the board, as A's"
                );
                assert_eq!(
                    n(
                        &mut c,
                        "SELECT count(*) AS n FROM guild_exchanges WHERE id = 'done'"
                    )
                    .await,
                    1,
                    "a redeemed request is guild history, not the alt's"
                );
                // A's seat never left its guild: it is A's alt seat now.
                let _ = out;
                assert_eq!(
                    n(
                        &mut c,
                        &format!(
                            "SELECT count(*) AS n FROM guild_alt_seats WHERE alt_key = '{alt_a}' \
                             AND guild_id = 'ga' AND rank = 'GRANDMASTER' AND join_date = 100"
                        )
                    )
                    .await,
                    1
                );

                // B makes its own: another guild, its own Free for All payout.
                sql(&mut c, &format!(
                    "INSERT INTO guild_members (guild_id, user_id, character_id, rank, join_date) \
                         VALUES ('gb', '{uid}', '{cid}', 'MEMBER', 200); \
                     INSERT INTO free_for_all_grants (run_id, character_id, gems, granted_at) \
                         VALUES ('{run}', '{cid}', 100, 9);"
                ))
                .await;

                // B -> A: everything of A's is back, exactly; B's went with B.
                apply_switch_alt(&mut c, &switch(uid, alt_a, None))
                    .await
                    .unwrap();
                assert_eq!(
                    guild_of(&mut c, uid).await,
                    Some(("ga".into(), "GRANDMASTER".into()))
                );
                assert_eq!(n(&mut c, &a_rows).await, 4);
                assert_eq!(
                    n(&mut c, &a_request).await,
                    1,
                    "the open request is still A's, with the donations it had"
                );
                assert_eq!(
                    n(
                        &mut c,
                        &format!(
                            "SELECT count(*) AS n FROM free_for_all_grants WHERE granted_at = 7 \
                           AND character_id = '{cid}'"
                        )
                    )
                    .await,
                    1,
                    "A's own payout, not B's"
                );
                assert_eq!(
                    n(
                        &mut c,
                        "SELECT count(*) AS n FROM guild_removals WHERE guild_id = 'gx' AND banned"
                    )
                    .await,
                    1
                );

                // A -> B again: B is in its own guild.
                apply_switch_alt(&mut c, &switch(uid, alt_b, None))
                    .await
                    .unwrap();
                assert_eq!(
                    guild_of(&mut c, uid).await,
                    Some(("gb".into(), "MEMBER".into()))
                );
                assert_eq!(
                    n(&mut c, "SELECT count(*) AS n FROM guild_removals").await,
                    0,
                    "A's ban list is not B's"
                );
                assert_eq!(
                    n(
                        &mut c,
                        "SELECT count(*) AS n FROM free_for_all_grants WHERE granted_at = 9"
                    )
                    .await,
                    1
                );
            }

            /// Tracker #667 / d125: an alt's guild requests are its own. Alt A's
            /// request stays on the board while B is played, under A's member
            /// id (B's client must not take it for B's); B posting does not
            /// close it; what guildmates give A is collected only by A; and a
            /// request from before alt keys belongs to the alt that was played.
            /// A donation within the account stays refused (d167 pending).
            #[tokio::test]
            async fn exchange_requests_belong_to_their_alt() {
                use crate::guild::{
                    collect_for_tests as collect, donate_for_tests as donate,
                    exchange_board_for_tests as board, member_id_for_tests,
                    post_exchange_for_tests as post,
                };
                let mut c = db!();
                let (alt_a, alt_b) = (Uuid::new_v4(), Uuid::new_v4());
                let (cid, uid) = seed_character_on_alt(&mut c, "Aran", 40, 0, Some(alt_a)).await;
                legacy_version(&mut c, cid, uid, alt_b, alt_a).await;
                guilds(&mut c).await;
                let (mate_u, mate_c) = (Uuid::new_v4(), Uuid::new_v4());
                let (salts, gems) = (Uuid::new_v4(), Uuid::new_v4());
                sql(&mut c, &format!(
                    "INSERT INTO guild_members (guild_id, user_id, character_id, rank, join_date) VALUES \
                         ('ga', '{uid}', '{cid}', 'MEMBER', 100), \
                         ('ga', '{mate_u}', '{mate_c}', 'MEMBER', 200)"
                ))
                .await;

                // A plays: one request of its own, and one from before alt keys.
                let a_req = post(&mut c, "ga", uid, cid, salts).await;
                sql(
                    &mut c,
                    &format!(
                        "INSERT INTO guild_exchanges (id, guild_id, requester_user_id, \
                         requester_character_id, item_template_id, requested_amount, \
                         max_donation_amount, creation_time) \
                         VALUES ('legacy', 'ga', '{uid}', '{cid}', '{gems}', 10, 5, 1)"
                    ),
                )
                .await;
                let mut seen = board(&mut c, "ga", mate_u).await;
                seen.sort();
                assert_eq!(seen, vec![(uid, 0), (uid, 0)], "both are the played alt's");
                // A no-alt-key request answers to the played alt, as before.
                assert_eq!(
                    donate(&mut c, "ga", uid, cid, gems, mate_u, mate_c).await,
                    Ok("legacy".to_string())
                );
                assert_eq!(
                    donate(&mut c, "ga", uid, cid, salts, mate_u, mate_c).await,
                    Ok(a_req.clone())
                );

                // A -> B. A's requests stay up, under A's member id.
                apply_switch_alt(&mut c, &switch(uid, alt_b, None))
                    .await
                    .unwrap();
                let member_a = member_id_for_tests(&mut c, uid, alt_a).await;
                assert_ne!(member_a, uid);
                assert_eq!(
                    board(&mut c, "ga", uid).await,
                    vec![(member_a, 5), (member_a, 5)],
                    "B's client must not see A's requests as its own"
                );
                assert_eq!(
                    collect(&mut c, cid).await,
                    vec![],
                    "B collects nothing of A's"
                );

                // B posts its own: A's stays open.
                let b_req = post(&mut c, "ga", uid, cid, salts).await;
                let mut seen = board(&mut c, "ga", mate_u).await;
                seen.sort();
                let mut want = vec![(member_a, 5), (member_a, 5), (uid, 0)];
                want.sort();
                assert_eq!(seen, want, "B's request does not close A's");

                // A guildmate gives to each by the id the board lists.
                assert_eq!(
                    donate(&mut c, "ga", uid, cid, salts, mate_u, mate_c).await,
                    Ok(b_req.clone()),
                    "the account id is the played alt's request, not A's older one"
                );
                // Owner decision d167: B may fund its own other alt A (by A's
                // member id); alts are separate characters.
                assert_eq!(
                    donate(&mut c, "ga", member_a, cid, salts, uid, cid).await,
                    Ok(a_req.clone()),
                    "B funds A's request"
                );
                // The played alt still may not fund its own request.
                let refused = donate(&mut c, "ga", uid, cid, salts, uid, cid).await;
                assert_eq!(refused.map_err(|e| e.1), Err(14), "self donation via {uid}");
                assert_eq!(
                    collect(&mut c, cid).await,
                    vec![(salts, 5)],
                    "B's own 5 only"
                );

                // B -> A: A collects what was given to it, and B's request is B's.
                apply_switch_alt(&mut c, &switch(uid, alt_a, None))
                    .await
                    .unwrap();
                let member_b = member_id_for_tests(&mut c, uid, alt_b).await;
                let mut seen = board(&mut c, "ga", uid).await;
                seen.sort();
                let mut want = vec![(uid, 10), (uid, 5), (member_b, 5)];
                want.sort();
                assert_eq!(seen, want);
                let mut paid = collect(&mut c, cid).await;
                paid.sort();
                let mut want = vec![(salts, 10), (gems, 5)];
                want.sort();
                assert_eq!(paid, want);
                assert_eq!(collect(&mut c, cid).await, vec![], "paid once");
            }

            /// A request posted while the row had no alt label stays the played
            /// alt's when the row gets its label without a switch (an import of
            /// the same character arriving with its alt id): it is not filed
            /// under the bare row id, which nothing would answer to afterwards.
            #[tokio::test]
            async fn a_request_from_an_unlabelled_row_survives_the_label_arriving() {
                use crate::guild::{collect_for_tests, post_exchange_for_tests};
                let mut c = db!();
                let (cid, uid) = seed_character_on_alt(&mut c, "Aran", 40, 0, None).await;
                guilds(&mut c).await;
                let item = Uuid::new_v4();
                let id = post_exchange_for_tests(&mut c, "ga", uid, cid, item).await;
                sql(
                    &mut c,
                    &format!(
                        "UPDATE guild_exchanges SET donation_sum = 5 WHERE id = '{id}'; \
                         UPDATE characters SET source_alt_uuid = '{}' WHERE id = '{cid}'",
                        Uuid::new_v4()
                    ),
                )
                .await;
                assert_eq!(collect_for_tests(&mut c, cid).await, vec![(item, 5)]);
            }

            /// A version that parked its requests before #667 still brings them
            /// back, and they are filed under that alt when it is next left.
            #[tokio::test]
            async fn requests_parked_before_667_come_back_with_their_alt() {
                use crate::guild::member_id_for_tests;
                let mut c = db!();
                let (alt_a, alt_b) = (Uuid::new_v4(), Uuid::new_v4());
                let (cid, uid) = seed_character_on_alt(&mut c, "Aran", 40, 0, Some(alt_b)).await;
                guilds(&mut c).await;
                let item = Uuid::new_v4();
                // A's version, taken the old way: the request rode in server_state.
                legacy_version(&mut c, cid, uid, alt_a, alt_b).await;
                sql(
                    &mut c,
                    &format!(
                        "UPDATE character_versions SET server_state = server_state || \
                         jsonb_build_object('parkedGuildExchanges', jsonb_build_array( \
                           jsonb_build_object('id', 'old', 'guild_id', 'ga', \
                             'item_template_id', '{item}', 'requested_amount', 10, \
                             'max_donation_amount', 5, 'donation_sum', 5, 'redeemed', false, \
                             'redeemed_amount', 0, 'creation_time', 1))) \
                      WHERE source_alt_uuid = '{alt_a}'"
                    ),
                )
                .await;
                apply_switch_alt(&mut c, &switch(uid, alt_a, None))
                    .await
                    .unwrap();
                let open_as = |key: &str| {
                    format!(
                        "SELECT count(*) AS n FROM guild_exchanges WHERE id = 'old' \
                           AND requester_character_id = '{cid}' AND NOT redeemed AND {key}"
                    )
                };
                assert_eq!(n(&mut c, &open_as("requester_alt_key IS NULL")).await, 1);
                apply_switch_alt(&mut c, &switch(uid, alt_b, None))
                    .await
                    .unwrap();
                assert_eq!(
                    n(&mut c, &open_as(&format!("requester_alt_key = '{alt_a}'"))).await,
                    1,
                    "left on the board as A's"
                );
                assert_ne!(member_id_for_tests(&mut c, uid, alt_a).await, uid);
            }

            /// Owner decision 2026-11-23: "There should be no such things as being
            /// away. If I play another alt, everything in guilds stay the same."
            /// A Grand Master switching alt stays Grand Master, the guild keeps
            /// its member count and stays joinable, and nothing is posted — no
            /// LEAVE, no PROMOTE, no JOIN (the device check of 2026-11-23 showed
            /// each of those misread by an open game).
            #[tokio::test]
            async fn a_switch_keeps_every_seat_and_posts_nothing() {
                let mut c = db!();
                let (alt_a, alt_b) = (Uuid::new_v4(), Uuid::new_v4());
                let (cid, uid) = seed_character_on_alt(&mut c, "Aran", 40, 0, Some(alt_a)).await;
                legacy_version(&mut c, cid, uid, alt_b, alt_a).await;
                guilds(&mut c).await;
                let (mate_u, mate_c) = (Uuid::new_v4(), Uuid::new_v4());
                sql(&mut c, &format!(
                    "INSERT INTO guild_members (guild_id, user_id, character_id, rank, join_date) VALUES \
                         ('ga', '{uid}', '{cid}', 'GRANDMASTER', 100), \
                         ('ga', '{mate_u}', '{mate_c}', 'MEMBER', 200)"
                ))
                .await;
                let messages = "SELECT count(*) AS n FROM guild_messages";
                let gms = "SELECT (SELECT count(*) FROM guild_members WHERE guild_id = 'ga' \
                               AND rank = 'GRANDMASTER') \
                          + (SELECT count(*) FROM guild_alt_seats WHERE guild_id = 'ga' \
                               AND rank = 'GRANDMASTER') AS n";

                apply_switch_alt(&mut c, &switch(uid, alt_b, None))
                    .await
                    .unwrap();
                assert_eq!(n(&mut c, messages).await, 0, "a switch posts nothing");
                assert_eq!(
                    guild_of(&mut c, mate_u).await,
                    Some(("ga".into(), "MEMBER".into())),
                    "no succession: the Grand Master never left"
                );
                assert_eq!(n(&mut c, gms).await, 1, "exactly one Grand Master");
                let ma = crate::guild::member_id_for_tests(&mut c, uid, alt_a).await;
                assert_ne!(ma, uid);
                assert_ne!(ma, alt_a, "a member id is never the shareable alt label");
                let (_, members) = crate::guild::board_and_members_for_tests(&mut c, "ga").await;
                assert_eq!(
                    members,
                    vec![
                        (ma, "GRANDMASTER".to_string()),
                        (mate_u, "MEMBER".to_string())
                    ],
                    "the game lists A, under its member id, with its own rank"
                );
                assert_eq!(guild_of(&mut c, uid).await, None, "B is in no guild");

                apply_switch_alt(&mut c, &switch(uid, alt_a, None))
                    .await
                    .unwrap();
                assert_eq!(
                    guild_of(&mut c, uid).await,
                    Some(("ga".into(), "GRANDMASTER".into())),
                    "A is Grand Master as it was"
                );
                assert_eq!(n(&mut c, messages).await, 0, "coming back posts nothing");
                assert_eq!(
                    n(&mut c, "SELECT count(*) AS n FROM guild_alt_seats").await,
                    0
                );
                let (_, members) = crate::guild::board_and_members_for_tests(&mut c, "ga").await;
                assert_eq!(members[0], (uid, "GRANDMASTER".to_string()));
            }

            /// Two alts of one account in one guild are two members, each under
            /// its own id, each named as itself by `/social/characters`.
            #[tokio::test]
            async fn two_alts_of_one_account_are_two_members_named_as_themselves() {
                let mut c = db!();
                let (alt_a, alt_b) = (Uuid::new_v4(), Uuid::new_v4());
                let (cid, uid) = seed_character_on_alt(&mut c, "Aran", 40, 0, Some(alt_a)).await;
                legacy_version(&mut c, cid, uid, alt_b, alt_a).await;
                guilds(&mut c).await;
                sql(&mut c, &format!(
                    "INSERT INTO guild_members (guild_id, user_id, character_id, rank, join_date) \
                         VALUES ('ga', '{uid}', '{cid}', 'GRANDMASTER', 100)"
                ))
                .await;
                apply_switch_alt(&mut c, &switch(uid, alt_b, None))
                    .await
                    .unwrap();
                // B joins the same guild as itself.
                sql(
                    &mut c,
                    &format!(
                        "UPDATE characters SET character = '{{\"name\":\"Bryn\",\"level\":9}}' \
                       WHERE id = '{cid}'; \
                     INSERT INTO guild_members (guild_id, user_id, character_id, rank, join_date) \
                         VALUES ('ga', '{uid}', '{cid}', 'MEMBER', 300)"
                    ),
                )
                .await;
                let ma = crate::guild::member_id_for_tests(&mut c, uid, alt_a).await;
                let (_, members) = crate::guild::board_and_members_for_tests(&mut c, "ga").await;
                assert_eq!(
                    members,
                    vec![(ma, "GRANDMASTER".to_string()), (uid, "MEMBER".to_string())]
                );
                assert_ne!(ma, uid, "two ids, never the same member twice");
                // The played alt's id is the account's (the client finds "me"
                // by it); A's member id resolves to A's own newest version.
                let cards = crate::social::versions_of_members(&mut c, &[ma, uid])
                    .await
                    .unwrap();
                assert_eq!(cards.len(), 1, "an account id is not a member id");
                assert_eq!(cards[0].member_id, ma);
                assert_eq!(cards[0].character["name"], "Aran");
            }

            /// Every id the board names — as author or as the member an entry is
            /// about — is a member or has a LEAVE/KICK/BAN on the board: the
            /// invariant retail's boards always kept and #439's broke. Checked on
            /// the board AS THE GAME RECEIVES IT (re-addressed).
            async fn board_names_only_members_or_leavers(c: &mut AsyncPgConnection, gid: &str) {
                let (board, members) = crate::guild::board_and_members_for_tests(c, gid).await;
                let member_ids: Vec<String> = members.iter().map(|m| m.0.to_string()).collect();
                let gone: Vec<String> = board
                    .iter()
                    .filter(|m| ["LEAVE", "KICK", "BAN"].contains(&m["type"].as_str().unwrap()))
                    .flat_map(|m| {
                        let tsd = &m["typeSpecificData"];
                        [
                            m["userId"].as_str().map(str::to_owned),
                            tsd["kickedUserId"].as_str().map(str::to_owned),
                            tsd["bannedUserId"].as_str().map(str::to_owned),
                        ]
                    })
                    .flatten()
                    .collect();
                for m in &board {
                    let tsd = &m["typeSpecificData"];
                    let named = [
                        m["userId"].as_str(),
                        tsd["requesterUserId"].as_str(),
                        tsd["promotedUserId"].as_str(),
                    ];
                    for id in named.into_iter().flatten() {
                        assert!(
                            member_ids.iter().any(|x| x == id) || gone.iter().any(|x| x == id),
                            "the board names {id}, neither a member nor gone: {m}"
                        );
                    }
                }
            }

            /// Tracker #439, the path that broke New Bladers: a member starts a
            /// level-1 alt. Its seat stays (as the alt seat of the old alt) and
            /// its entries are re-addressed to it, so the board still names only
            /// members — with no LEAVE posted.
            #[tokio::test]
            async fn a_new_alt_leaves_its_old_alt_in_the_guild_and_the_board_whole() {
                let mut c = db!();
                let (sephoris, hd1) = (Uuid::new_v4(), Uuid::new_v4());
                let (cid, uid) =
                    seed_character_on_alt(&mut c, "Sephoris", 52, 1_000_000, Some(sephoris)).await;
                add_user_row(&mut c, uid).await;
                guilds(&mut c).await;
                let (mate_u, mate_c) = (Uuid::new_v4(), Uuid::new_v4());
                sql(&mut c, &format!(
                    "INSERT INTO guild_members (guild_id, user_id, character_id, rank, join_date) VALUES \
                         ('ga', '{mate_u}', '{mate_c}', 'GRANDMASTER', 50), \
                         ('ga', '{uid}', '{cid}', 'MEMBER', 100); \
                     INSERT INTO guild_messages (message_id, guild_id, user_id, character_id, \
                         message_type, type_specific_data, creation_time) VALUES \
                         ('1::a', 'ga', '{uid}', '{cid}', 'CLIENT', '{{\"text\":\"hello\"}}', 1), \
                         ('2::b', 'ga', '{mate_u}', '{mate_c}', 'DONATE', \
                          '{{\"type\":\"DONATE\",\"requesterUserId\":\"{uid}\",\"requesterCharacterId\":\"{cid}\"}}', 2);"
                ))
                .await;
                board_names_only_members_or_leavers(&mut c, "ga").await; // control

                apply_new_alt(&mut c, &new_alt(uid, hd1), &appearance_cost())
                    .await
                    .unwrap();

                assert_eq!(guild_of(&mut c, uid).await, None, "HD1 is in no guild");
                board_names_only_members_or_leavers(&mut c, "ga").await;
                assert_eq!(
                    n(
                        &mut c,
                        "SELECT count(*) AS n FROM guild_messages WHERE guild_id = 'ga'"
                    )
                    .await,
                    2,
                    "nothing posted; the guild's history stays"
                );
                let (board, members) =
                    crate::guild::board_and_members_for_tests(&mut c, "ga").await;
                let ms = crate::guild::member_id_for_tests(&mut c, uid, sephoris).await;
                assert!(members.contains(&(ms, "MEMBER".to_string())));
                let hello = board.iter().find(|m| m["type"] == "CLIENT").unwrap();
                assert_eq!(hello["userId"], ms.to_string(), "Sephoris's own line");
                assert_eq!(hello["characterId"], ms.to_string());
                let donate = board.iter().find(|m| m["type"] == "DONATE").unwrap();
                assert_eq!(
                    donate["typeSpecificData"]["requesterUserId"],
                    ms.to_string()
                );
                assert_eq!(
                    donate["userId"],
                    mate_u.to_string(),
                    "the mate's entry is the mate's"
                );
            }

            /// An entry written while an alt is played names the account; once
            /// another alt is played it names the alt; back again, the account.
            #[tokio::test]
            async fn the_board_follows_which_alt_is_played() {
                let mut c = db!();
                let (alt_a, alt_b) = (Uuid::new_v4(), Uuid::new_v4());
                let (cid, uid) = seed_character_on_alt(&mut c, "Aran", 40, 0, Some(alt_a)).await;
                legacy_version(&mut c, cid, uid, alt_b, alt_a).await;
                guilds(&mut c).await;
                let (gm_u, gm_c) = (Uuid::new_v4(), Uuid::new_v4());
                sql(&mut c, &format!(
                    "INSERT INTO characters (id, user_id, character, data, inventory, wallet, \
                         server_state) VALUES ('{gm_c}', '{gm_u}', '{{}}', '{{}}', '{{}}', '{{}}', '{{}}'); \
                     INSERT INTO guild_members (guild_id, user_id, character_id, rank, join_date) VALUES \
                         ('ga', '{gm_u}', '{gm_c}', 'GRANDMASTER', 50), \
                         ('ga', '{uid}', '{cid}', 'MEMBER', 100)"
                ))
                .await;
                crate::guild::append_message_for_tests(&mut c, "ga", uid, cid, "CLIENT").await;
                let author = |board: &[serde_json::Value]| {
                    board
                        .iter()
                        .find(|m| m["type"] == "CLIENT")
                        .map(|m| (m["userId"].clone(), m["characterId"].clone()))
                        .unwrap()
                };
                let (board, _) = crate::guild::board_and_members_for_tests(&mut c, "ga").await;
                assert_eq!(
                    author(&board),
                    (serde_json::json!(uid), serde_json::json!(cid))
                );

                apply_switch_alt(&mut c, &switch(uid, alt_b, None))
                    .await
                    .unwrap();
                let ma = crate::guild::member_id_for_tests(&mut c, uid, alt_a).await;
                let (board, _) = crate::guild::board_and_members_for_tests(&mut c, "ga").await;
                assert_eq!(
                    author(&board),
                    (serde_json::json!(ma), serde_json::json!(ma))
                );
                board_names_only_members_or_leavers(&mut c, "ga").await;

                apply_switch_alt(&mut c, &switch(uid, alt_a, None))
                    .await
                    .unwrap();
                let (board, _) = crate::guild::board_and_members_for_tests(&mut c, "ga").await;
                assert_eq!(
                    author(&board),
                    (serde_json::json!(uid), serde_json::json!(cid))
                );
            }

            /// The Grand Master kicks, in the game, the seat of an alt that is not
            /// played (listed under its alt key): the seat goes, the KICK names the
            /// alt, and the account's played alt is untouched.
            #[tokio::test]
            async fn a_grand_master_kicks_an_alt_that_is_not_played() {
                let mut c = db!();
                let (alt_a, alt_b) = (Uuid::new_v4(), Uuid::new_v4());
                let (cid, uid) = seed_character_on_alt(&mut c, "Aran", 40, 0, Some(alt_a)).await;
                legacy_version(&mut c, cid, uid, alt_b, alt_a).await;
                guilds(&mut c).await;
                let (gm_u, gm_c) = (Uuid::new_v4(), Uuid::new_v4());
                sql(&mut c, &format!(
                    "INSERT INTO characters (id, user_id, character, data, inventory, wallet, \
                         server_state) VALUES ('{gm_c}', '{gm_u}', '{{}}', '{{}}', '{{}}', '{{}}', '{{}}'); \
                     INSERT INTO guild_members (guild_id, user_id, character_id, rank, join_date) VALUES \
                         ('ga', '{gm_u}', '{gm_c}', 'GRANDMASTER', 50), \
                         ('ga', '{uid}', '{cid}', 'MEMBER', 100)"
                ))
                .await;
                apply_switch_alt(&mut c, &switch(uid, alt_b, None))
                    .await
                    .unwrap();
                sql(&mut c, &format!(
                    "INSERT INTO guild_members (guild_id, user_id, character_id, rank, join_date) \
                         VALUES ('gb', '{uid}', '{cid}', 'MEMBER', 300)"
                ))
                .await;
                let ma = crate::guild::member_id_for_tests(&mut c, uid, alt_a).await;
                crate::guild::remove_other_member_for_tests(&mut c, gm_u, gm_c, ma, false)
                    .await
                    .unwrap();
                assert!(
                    crate::guild::remove_other_member_for_tests(&mut c, gm_u, gm_c, ma, false)
                        .await
                        .is_err(),
                    "a seat already gone is not kicked twice"
                );
                assert_eq!(
                    n(&mut c, "SELECT count(*) AS n FROM guild_alt_seats").await,
                    0
                );
                assert_eq!(
                    guild_of(&mut c, uid).await,
                    Some(("gb".into(), "MEMBER".into())),
                    "B keeps its own guild"
                );
                assert_eq!(
                    n(
                        &mut c,
                        &format!(
                            "SELECT count(*) AS n FROM guild_messages WHERE message_type = 'KICK' \
                               AND type_specific_data->>'kickedUserId' = '{ma}' \
                               AND target_account = '{uid}' AND target_alt_key = '{alt_a}'"
                        )
                    )
                    .await,
                    1
                );
                assert_eq!(
                    n(&mut c, "SELECT count(*) AS n FROM guild_removals").await,
                    0,
                    "the cooldown is A's, not the account's played alt's"
                );
                board_names_only_members_or_leavers(&mut c, "ga").await;
            }

            /// The 2026-11-23 migration brings every seat parked the old way back
            /// into its guild, once: the shapes production holds (9 seats, 6
            /// accounts, 2026-11-23) — a member, three alts of one account in one
            /// guild, a Grand Master whose guild got a successor, a Grand Master
            /// whose guild has nobody live — plus the cases it must skip.
            #[tokio::test]
            async fn the_migration_seats_every_parked_alt_once() {
                let mut c = db!();
                guilds(&mut c).await;
                sql(
                    &mut c,
                    "INSERT INTO guilds (id, name, tag_id) VALUES ('gz', 'Empty', '0009')",
                )
                .await;
                let (alt_live, alt_m1, alt_m2, alt_gm, alt_gm2, alt_old) = (
                    Uuid::new_v4(),
                    Uuid::new_v4(),
                    Uuid::new_v4(),
                    Uuid::new_v4(),
                    Uuid::new_v4(),
                    Uuid::new_v4(),
                );
                let (cid, uid) = seed_character_on_alt(&mut c, "Live", 40, 0, Some(alt_live)).await;
                let (heir_u, heir_c) = (Uuid::new_v4(), Uuid::new_v4());
                let seat = |g: &str, r: &str, j: i64| {
                    format!(
                        r#"{{"parkedGuildMembers":[{{"guild_id":"{g}","rank":"{r}","join_date":{j}}}]}}"#
                    )
                };
                let version = |alt: Uuid, state: String, at: i64| {
                    format!(
                        "INSERT INTO character_versions (id, character_id, user_id, source_alt_uuid, \
                             name, \"character\", data, inventory, wallet, server_state, saved_at) \
                         VALUES ('{}', '{cid}', '{uid}', '{alt}', 'x', '{{}}', '{{}}', '{{}}', '{{}}', \
                             '{state}', {at});",
                        Uuid::new_v4()
                    )
                };
                let mut seed = format!(
                    "INSERT INTO guild_members (guild_id, user_id, character_id, rank, join_date) VALUES \
                         ('ga', '{heir_u}', '{heir_c}', 'GRANDMASTER', 5);"
                );
                // Two members of A, one parked twice (the newest version wins).
                seed += &version(alt_m1, seat("ga", "MEMBER", 10), 100);
                seed += &version(alt_m1, seat("ga", "MEMBER", 11), 200);
                seed += &version(alt_m2, seat("ga", "MEMBER", 12), 100);
                // A parked Grand Master of A, which has a successor now.
                seed += &version(alt_gm, seat("ga", "GRANDMASTER", 1), 100);
                // A parked Grand Master of an empty guild.
                seed += &version(alt_gm2, seat("gz", "GRANDMASTER", 3), 100);
                // The live alt's own old version: it is not parked anywhere.
                seed += &version(alt_live, seat("gb", "MEMBER", 4), 100);
                // A deleted guild, and a version from before parking existed.
                seed += &version(alt_old, seat("gone", "MEMBER", 6), 100);
                seed += &version(alt_old, "{}".to_string(), 300);
                // Another account whose copy shares alt_m1's label (review F1),
                // parked in another guild: both are seated, neither is skipped.
                let (cid2, uid2) =
                    seed_character_on_alt(&mut c, "Copy 2", 40, 0, Some(Uuid::new_v4())).await;
                seed += &format!(
                    "INSERT INTO character_versions (id, character_id, user_id, source_alt_uuid, \
                         name, \"character\", data, inventory, wallet, server_state, saved_at) \
                     VALUES ('{}', '{cid2}', '{uid2}', '{alt_m1}', 'x', '{{}}', '{{}}', '{{}}', '{{}}', \
                         '{}', 400);",
                    Uuid::new_v4(),
                    seat("gb", "MEMBER", 13)
                );
                sql(&mut c, &seed).await;

                let migration = include_str!(
                    "../../migrations/2026-11-23-000000-0000_alts_stay_in_guilds/up.sql"
                );
                sql(&mut c, migration).await;
                sql(&mut c, migration).await; // idempotent

                #[derive(diesel::QueryableByName, Debug, PartialEq)]
                struct S {
                    #[diesel(sql_type = diesel::sql_types::Uuid)]
                    alt_key: Uuid,
                    #[diesel(sql_type = diesel::sql_types::Text)]
                    guild_id: String,
                    #[diesel(sql_type = diesel::sql_types::Text)]
                    rank: String,
                    #[diesel(sql_type = diesel::sql_types::BigInt)]
                    join_date: i64,
                }
                let mut got: Vec<S> = diesel::sql_query(format!(
                    "SELECT alt_key, guild_id, rank, join_date FROM guild_alt_seats WHERE user_id = '{uid}'"
                ))
                .get_results(&mut c)
                .await
                .unwrap();
                got.sort_by_key(|s| s.join_date);
                let want = |alt, g: &str, r: &str, j| S {
                    alt_key: alt,
                    guild_id: g.into(),
                    rank: r.into(),
                    join_date: j,
                };
                assert_eq!(
                    got,
                    vec![
                        want(alt_gm, "ga", "MEMBER", 1),
                        want(alt_gm2, "gz", "GRANDMASTER", 3),
                        want(alt_m1, "ga", "MEMBER", 11),
                        want(alt_m2, "ga", "MEMBER", 12),
                    ],
                    "each parked alt once; a successor keeps the title; the empty guild gets its \
                     Grand Master back; live alt, deleted guild and pre-parking version skipped"
                );
                assert_eq!(
                    guild_of(&mut c, heir_u).await,
                    Some(("ga".into(), "GRANDMASTER".into()))
                );
                let mgm2 = crate::guild::member_id_for_tests(&mut c, uid, alt_gm2).await;
                let (_, members) = crate::guild::board_and_members_for_tests(&mut c, "gz").await;
                assert_eq!(
                    members,
                    vec![(mgm2, "GRANDMASTER".to_string())],
                    "a guild with nobody live lists its Grand Master again (joinable)"
                );
                assert_eq!(
                    n(
                        &mut c,
                        &format!(
                            "SELECT count(*) AS n FROM guild_alt_seats \
                          WHERE user_id = '{uid2}' AND alt_key = '{alt_m1}' AND guild_id = 'gb'"
                        )
                    )
                    .await,
                    1,
                    "the copy's own seat, keyed by its own account"
                );
                assert_eq!(
                    n(
                        &mut c,
                        "SELECT count(DISTINCT member_id) AS n FROM guild_alt_seats"
                    )
                    .await,
                    5,
                    "every seat its own member id"
                );
            }

            /// Review F1: an alt label is NOT unique — a numbered copy ("Taheen 2")
            /// carries its original's label (17 labels on production belong to
            /// two accounts). Everything keyed by an alt label must also be keyed
            /// by the account: the board, `/social/characters`, the seats, the
            /// guild score.
            #[tokio::test]
            async fn two_accounts_sharing_one_alt_label_never_cross() {
                let mut c = db!();
                let shared = Uuid::new_v4();
                let (b1, b2) = (Uuid::new_v4(), Uuid::new_v4());
                guilds(&mut c).await;
                let (c1, u1) = seed_character_on_alt(&mut c, "Taheen", 40, 0, Some(shared)).await;
                let (c2, u2) = seed_character_on_alt(&mut c, "Taheen 2", 41, 0, Some(shared)).await;
                legacy_version(&mut c, c1, u1, b1, shared).await;
                legacy_version(&mut c, c2, u2, b2, shared).await;
                let (gm_u, gm_c) = (Uuid::new_v4(), Uuid::new_v4());
                sql(&mut c, &format!(
                    "INSERT INTO characters (id, user_id, character, data, inventory, wallet, \
                         server_state) VALUES ('{gm_c}', '{gm_u}', '{{}}', '{{}}', '{{}}', '{{}}', '{{}}'); \
                     INSERT INTO guild_members (guild_id, user_id, character_id, rank, join_date) VALUES \
                         ('ga', '{gm_u}', '{gm_c}', 'GRANDMASTER', 1), \
                         ('ga', '{u1}', '{c1}', 'MEMBER', 10), \
                         ('gb', '{u2}', '{c2}', 'GRANDMASTER', 20)"
                ))
                .await;
                crate::guild::append_message_for_tests(&mut c, "ga", u1, c1, "CLIENT").await;

                // Taheen switches away while the copy still PLAYS its
                // `shared`-labelled alt — the production shape that made an
                // unscoped lookup name the copy's account.
                apply_switch_alt(&mut c, &switch(u1, b1, None))
                    .await
                    .unwrap();
                let m1 = crate::guild::member_id_for_tests(&mut c, u1, shared).await;
                let (board, members) =
                    crate::guild::board_and_members_for_tests(&mut c, "ga").await;
                assert_eq!(
                    board[0]["userId"],
                    m1.to_string(),
                    "Taheen, not the copy's account"
                );
                assert!(members.iter().any(|m| m.0 == m1));
                board_names_only_members_or_leavers(&mut c, "ga").await;

                apply_switch_alt(&mut c, &switch(u2, b2, None))
                    .await
                    .unwrap();
                assert_eq!(
                    n(
                        &mut c,
                        &format!(
                            "SELECT count(*) AS n FROM guild_alt_seats WHERE alt_key = '{shared}'"
                        )
                    )
                    .await,
                    2,
                    "one seat per (account, alt): neither overwrote the other"
                );
                let m2 = crate::guild::member_id_for_tests(&mut c, u2, shared).await;
                assert!(m1 != m2 && m1 != u1 && m1 != u2 && m1 != shared);

                // The board names Taheen by Taheen's member id — never the copy's
                // account, which is no member of `ga` (the #439 stall).
                let (board, members) =
                    crate::guild::board_and_members_for_tests(&mut c, "ga").await;
                assert_eq!(board[0]["userId"], m1.to_string());
                assert!(members.iter().any(|m| m.0 == m1));
                board_names_only_members_or_leavers(&mut c, "ga").await;

                // The card is Taheen's own version, not the copy's.
                let cards = crate::social::versions_of_members(&mut c, &[m1, m2])
                    .await
                    .unwrap();
                let name = |m: Uuid| {
                    cards
                        .iter()
                        .find(|v| v.member_id == m)
                        .map(|v| v.character["name"].clone())
                };
                assert_eq!(name(m1), Some(serde_json::json!("Taheen")));
                assert_eq!(name(m2), Some(serde_json::json!("Taheen 2")));

                // The guild score credits each alt to its own guild.
                result(&mut c, c1, Some(shared), 2_000, 30).await;
                result(&mut c, c2, Some(shared), 2_001, 20).await;
                let standings =
                    season_store::freeze_standings(&mut c, &season(Uuid::new_v4(), "active"))
                        .await
                        .unwrap();
                let guild_of_char = |cid: Uuid| {
                    standings
                        .iter()
                        .find(|s| s.character_id == cid)
                        .and_then(|s| s.guild_id.clone())
                };
                assert_eq!(guild_of_char(c1).as_deref(), Some("ga"));
                assert_eq!(guild_of_char(c2).as_deref(), Some("gb"));

                // And each comes back to its own guild, with its own rank.
                apply_switch_alt(&mut c, &switch(u1, shared, None))
                    .await
                    .unwrap();
                apply_switch_alt(&mut c, &switch(u2, shared, None))
                    .await
                    .unwrap();
                assert_eq!(
                    guild_of(&mut c, u1).await,
                    Some(("ga".into(), "MEMBER".into()))
                );
                assert_eq!(
                    guild_of(&mut c, u2).await,
                    Some(("gb".into(), "GRANDMASTER".into()))
                );
                assert_eq!(
                    n(&mut c, "SELECT count(*) AS n FROM guild_alt_seats").await,
                    0
                );
            }

            /// A guild deleted while the alt was away is not resurrected, and the
            /// switch back still succeeds.
            #[tokio::test]
            async fn an_alt_does_not_rejoin_a_guild_that_is_gone() {
                let mut c = db!();
                let (alt_a, alt_b) = (Uuid::new_v4(), Uuid::new_v4());
                let (cid, uid) = seed_character_on_alt(&mut c, "Aran", 40, 0, Some(alt_a)).await;
                legacy_version(&mut c, cid, uid, alt_b, alt_a).await;
                guilds(&mut c).await;
                sql(&mut c, &format!(
                    "INSERT INTO guild_members (guild_id, user_id, character_id, rank, join_date) \
                         VALUES ('ga', '{uid}', '{cid}', 'MEMBER', 100)"
                ))
                .await;
                apply_switch_alt(&mut c, &switch(uid, alt_b, None))
                    .await
                    .unwrap();
                sql(&mut c, "DELETE FROM guilds WHERE id = 'ga'").await;
                apply_switch_alt(&mut c, &switch(uid, alt_a, None))
                    .await
                    .unwrap();
                assert_eq!(guild_of(&mut c, uid).await, None);
            }

            /// Undoing to an older version of the SAME alt (the RonnieRaider
            /// path) from before this change must not throw the character out
            /// of its guild: that version has nothing to put in its place.
            /// Restoring ANOTHER alt's version relabels the row with that alt.
            #[tokio::test]
            async fn a_restore_keeps_what_it_cannot_replace_and_relabels_the_row() {
                let mut c = db!();
                let (alt_a, alt_b) = (Uuid::new_v4(), Uuid::new_v4());
                let (cid, uid) = seed_character_on_alt(&mut c, "Aran", 40, 0, Some(alt_a)).await;
                guilds(&mut c).await;
                sql(&mut c, &format!(
                    "INSERT INTO guild_members (guild_id, user_id, character_id, rank, join_date) \
                         VALUES ('ga', '{uid}', '{cid}', 'GRANDMASTER', 1)"
                ))
                .await;
                // A pre-change version of A: quests parked, no alt-row keys.
                let old = snapshot_character_parking(&mut c, cid, uid, None, "import", true, false)
                    .await
                    .unwrap();
                apply_restore(&mut c, old).await.unwrap();
                assert_eq!(
                    guild_of(&mut c, uid).await,
                    Some(("ga".into(), "GRANDMASTER".into()))
                );
                // Older than what follows (one-second `saved_at`, frozen `now()`).
                sql(
                    &mut c,
                    "UPDATE character_versions SET saved_at = saved_at - 200",
                )
                .await;

                // B's version restored while A is live: A's guild goes with A,
                // and the row now says B.
                legacy_version(&mut c, cid, uid, alt_b, alt_a).await;
                let b_version: Uuid = {
                    #[derive(diesel::QueryableByName)]
                    struct Id {
                        #[diesel(sql_type = diesel::sql_types::Uuid)]
                        id: Uuid,
                    }
                    diesel::sql_query(format!(
                        "SELECT id FROM character_versions WHERE source_alt_uuid = '{alt_b}'"
                    ))
                    .get_result::<Id>(&mut c)
                    .await
                    .unwrap()
                    .id
                };
                apply_restore(&mut c, b_version).await.unwrap();
                assert_eq!(live_alt(&mut c, cid).await, Some(alt_b));
                assert_eq!(guild_of(&mut c, uid).await, None);
                apply_switch_alt(&mut c, &switch(uid, alt_a, None))
                    .await
                    .unwrap();
                assert_eq!(
                    guild_of(&mut c, uid).await,
                    Some(("ga".into(), "GRANDMASTER".into()))
                );
            }

            /// Only a KNOWN different alt counts as another character on import:
            /// most live rows carry no alt id, and their re-import is the same
            /// character arriving with one.
            #[test]
            fn an_import_is_another_alt_only_when_both_sides_are_known() {
                let (a, b) = (Some(Uuid::new_v4()), Some(Uuid::new_v4()));
                assert!(import_is_another_alt(a, b));
                assert!(!import_is_another_alt(a, a));
                assert!(
                    !import_is_another_alt(None, a),
                    "unknown live alt: keep its state"
                );
                assert!(!import_is_another_alt(a, None));
                assert!(!import_is_another_alt(None, None));
            }

            /// #697: an unstamped main is known by the website's outgoing hint, so
            /// an import of another alt over it counts as another character; a
            /// hint naming the alt arriving is a re-import and does not.
            #[test]
            fn an_unstamped_main_named_by_the_hint_is_another_alt() {
                let (main, other) = (Some(Uuid::new_v4()), Some(Uuid::new_v4()));
                assert!(import_is_another_alt(import_outgoing_alt(None, main, other), other));
                assert!(
                    !import_is_another_alt(import_outgoing_alt(None, other, other), other),
                    "a hint naming the incoming alt is the same character"
                );
                assert!(
                    !import_is_another_alt(import_outgoing_alt(None, None, other), other),
                    "no hint: unknown, keep its state as before"
                );
                assert_eq!(
                    import_outgoing_alt(main, other, other),
                    main,
                    "the row's own stamp wins over any hint"
                );
            }

            /// #349: the import never wrote `server_state`, so an alt arriving by
            /// import inherited the outgoing alt's gift claims (and its guild).
            #[tokio::test]
            async fn an_import_of_another_alt_brings_its_own_state() {
                let mut c = db!();
                let (alt_a, alt_b, alt_c) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
                let (cid, uid) = seed_character_on_alt(&mut c, "Bryn", 30, 0, Some(alt_b)).await;
                guilds(&mut c).await;
                // B: a Halloween claim and a guild, kept the way a switch keeps it.
                sql(&mut c, &format!(
                    "UPDATE characters SET server_state = '{{\"giftClaims\":{{\"halloween\":1}}}}' \
                       WHERE id = '{cid}'; \
                     INSERT INTO guild_members (guild_id, user_id, character_id, rank, join_date) \
                         VALUES ('gb', '{uid}', '{cid}', 'MEMBER', 1);"
                ))
                .await;
                parked_version(
                    &mut c,
                    cid,
                    uid,
                    alt_b,
                    r#"{"name":"Bryn","level":30}"#,
                    alt_a,
                )
                .await;
                // A is live with its own claim and guild.
                sql(&mut c, &format!(
                    "UPDATE characters SET server_state = '{{\"giftClaims\":{{\"sunset\":1}}}}' \
                       WHERE id = '{cid}'; \
                     INSERT INTO guild_members (guild_id, user_id, character_id, rank, join_date) \
                         VALUES ('ga', '{uid}', '{cid}', 'MEMBER', 2);"
                ))
                .await;

                // What the import does for a known different alt: keep A, label
                // the row with B, then bring in B's own state.
                assert!(import_is_another_alt(Some(alt_a), Some(alt_b)));
                snapshot_character_parking(&mut c, cid, uid, Some(alt_b), "import", true, true)
                    .await
                    .unwrap();
                sql(
                    &mut c,
                    &format!(
                        "UPDATE characters SET source_alt_uuid = '{alt_b}' WHERE id = '{cid}'"
                    ),
                )
                .await;
                restore_incoming_alt_state(&mut c, cid, uid, Some(alt_b))
                    .await
                    .unwrap();
                assert_eq!(
                    live(&mut c, cid).await.server_state,
                    serde_json::json!({"giftClaims": {"halloween": 1}}),
                    "B's own claims, no parked keys, nothing of A's"
                );
                assert_eq!(
                    guild_of(&mut c, uid).await,
                    Some(("gb".into(), "MEMBER".into()))
                );

                // An alt the server has never kept arrives fresh.
                snapshot_character_parking(&mut c, cid, uid, Some(alt_c), "import", true, true)
                    .await
                    .unwrap();
                sql(
                    &mut c,
                    &format!(
                        "UPDATE characters SET source_alt_uuid = '{alt_c}' WHERE id = '{cid}'"
                    ),
                )
                .await;
                restore_incoming_alt_state(&mut c, cid, uid, Some(alt_c))
                    .await
                    .unwrap();
                assert_eq!(
                    live(&mut c, cid).await.server_state,
                    serde_json::to_value(blades_lib::server_state::ServerState::default()).unwrap()
                );
                assert_eq!(guild_of(&mut c, uid).await, None);
            }

            async fn result(
                c: &mut AsyncPgConnection,
                cid: Uuid,
                alt: Option<Uuid>,
                at: i64,
                delta: i64,
            ) {
                let alt = alt.map_or("NULL".to_string(), |a| format!("'{a}'"));
                sql(
                    c,
                    &format!(
                        "INSERT INTO arena_match_results \
                         (id, character_id, win, trophy_delta, recorded_at, source_alt_uuid) \
                     VALUES ('{}', '{cid}', {}, {delta}, to_timestamp({at}), {alt})",
                        Uuid::new_v4(),
                        delta > 0,
                    ),
                )
                .await;
            }

            fn season(id: Uuid, status: &str) -> season_store::SeasonRow {
                season_store::SeasonRow {
                    id,
                    number: 9,
                    name: "test".into(),
                    starts_at: 1_000,
                    ends_at: 4_000_000_000,
                    status: status.into(),
                    scoring: "shipped".into(),
                    reset_rule: "hard_reset".into(),
                    created_at: 0,
                    ended_at: None,
                }
            }

            /// #348: NBS-1's ladder summed every alt's matches into one placing,
            /// and the reward went to whichever alt was live at the claim.
            #[tokio::test]
            async fn season_standings_and_awards_are_per_alt() {
                let mut c = db!();
                let (alt_a, alt_b) = (Uuid::new_v4(), Uuid::new_v4());
                let (cid, uid) = seed_character_on_alt(&mut c, "Aran", 40, 0, Some(alt_a)).await;
                guilds(&mut c).await;
                sql(&mut c, &format!(
                    "INSERT INTO guild_members (guild_id, user_id, character_id, rank, join_date) \
                         VALUES ('gb', '{uid}', '{cid}', 'MEMBER', 1)"
                ))
                .await;
                parked_version(
                    &mut c,
                    cid,
                    uid,
                    alt_b,
                    r#"{"name":"Bryn","level":30}"#,
                    alt_a,
                )
                .await;
                sql(&mut c, &format!(
                    "INSERT INTO guild_members (guild_id, user_id, character_id, rank, join_date) \
                         VALUES ('ga', '{uid}', '{cid}', 'MEMBER', 2)"
                ))
                .await;
                result(&mut c, cid, Some(alt_a), 2_000, 30).await;
                result(&mut c, cid, Some(alt_a), 2_001, 30).await;
                result(&mut c, cid, Some(alt_b), 2_002, 20).await;
                // Recorded before alts were tracked: counts for the alt live now.
                result(&mut c, cid, None, 2_003, -10).await;

                let s = season(Uuid::new_v4(), "active");
                sql(
                    &mut c,
                    &format!(
                        "INSERT INTO arena_seasons (id, number, name, starts_at, ends_at, status) \
                     VALUES ('{}', 9, 'test', 1000, 4000000000, 'active')",
                        s.id
                    ),
                )
                .await;
                let standings = season_store::freeze_standings(&mut c, &s).await.unwrap();
                let got: Vec<_> = standings
                    .iter()
                    .map(|r| {
                        (
                            r.source_alt_uuid,
                            r.trophies,
                            r.matches,
                            r.wins,
                            r.guild_id.clone(),
                        )
                    })
                    .collect();
                assert_eq!(
                    got,
                    vec![
                        (Some(alt_a), 50, 3, 2, Some("ga".to_string())),
                        (Some(alt_b), 20, 1, 1, Some("gb".to_string())),
                    ],
                    "one placing per alt, each in its own guild"
                );

                // Both alts' awards fit the table (the unique key is per alt now).
                let guilds = season_store::guild_standings_from(s.id, &standings);
                // Rank awards come from the h2h board now (board 23); give each
                // alt the placing it has on the cups ladder so both kinds land.
                let h2h: Vec<season_store::H2hPlacing> = standings
                    .iter()
                    .map(|r| season_store::H2hPlacing {
                        character_id: r.character_id,
                        alt_key: r.source_alt_uuid.unwrap(),
                        rank: r.rank,
                        rating: 1000,
                        matches: 3,
                    })
                    .collect();
                let awards = season_store::awards_from(s.id, &standings, &guilds, &h2h);
                let inserts: Vec<season_store::StandingInsertRow> =
                    standings.iter().map(Into::into).collect();
                diesel::insert_into(crate::schema::arena_season_standings::table)
                    .values(&inserts)
                    .execute(&mut c)
                    .await
                    .unwrap();
                diesel::insert_into(crate::schema::arena_season_awards::table)
                    .values(&awards)
                    .execute(&mut c)
                    .await
                    .unwrap();
                assert_eq!(
                    n(
                        &mut c,
                        "SELECT count(*) AS n FROM arena_season_awards WHERE kind = 'rank'"
                    )
                    .await,
                    2
                );

                // Only the live alt sees (and can claim) its own.
                let claimable = format!(
                    "SELECT count(*) AS n FROM arena_season_awards a \
                      WHERE a.character_id = '{cid}' AND {}",
                    season_store::AWARD_BELONGS_TO_LIVE_ALT_SQL
                );
                let per_alt = (awards.len() / 2) as i64;
                assert_eq!(n(&mut c, &claimable).await, per_alt);
                assert_eq!(
                    n(
                        &mut c,
                        &format!("{claimable} AND a.source_alt_uuid = '{alt_b}'")
                    )
                    .await,
                    0,
                    "B's placing must not be offered to A"
                );
                sql(
                    &mut c,
                    &format!(
                        "UPDATE characters SET source_alt_uuid = '{alt_b}' WHERE id = '{cid}'"
                    ),
                )
                .await;
                assert_eq!(
                    n(
                        &mut c,
                        &format!("{claimable} AND a.source_alt_uuid = '{alt_b}'")
                    )
                    .await,
                    per_alt
                );
                assert!(award_belongs_to_alt_for_tests(Some(alt_b), Some(alt_b)));
            }

            #[derive(diesel::QueryableByName, Debug, PartialEq)]
            struct BoardRow {
                #[diesel(sql_type = diesel::sql_types::Text)]
                name: String,
                #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
                guild_name: Option<String>,
                #[diesel(sql_type = diesel::sql_types::BigInt)]
                score: i64,
                #[diesel(sql_type = diesel::sql_types::BigInt)]
                wins: i64,
            }

            /// #331: each alt is its own leaderboard entry, with its own wins and
            /// its own guild.
            #[tokio::test]
            async fn the_leaderboard_ranks_each_alt_with_its_own_wins_and_guild() {
                let mut c = db!();
                let (alt_a, alt_b) = (Uuid::new_v4(), Uuid::new_v4());
                let (cid, uid) = seed_character_on_alt(&mut c, "Aran", 40, 0, Some(alt_a)).await;
                guilds(&mut c).await;
                sql(&mut c, &format!(
                    "INSERT INTO guild_members (guild_id, user_id, character_id, rank, join_date) \
                         VALUES ('gb', '{uid}', '{cid}', 'MEMBER', 1)"
                ))
                .await;
                parked_version(
                    &mut c,
                    cid,
                    uid,
                    alt_b,
                    r#"{"name":"Bryn","pvpTrophies":20}"#,
                    alt_a,
                )
                .await;
                sql(&mut c, &format!(
                    "UPDATE characters SET character = '{{\"name\":\"Aran\",\"pvpTrophies\":60}}' \
                       WHERE id = '{cid}'; \
                     INSERT INTO guild_members (guild_id, user_id, character_id, rank, join_date) \
                         VALUES ('ga', '{uid}', '{cid}', 'MEMBER', 2); \
                     INSERT INTO arena_seasons (id, number, name, starts_at, ends_at, status) \
                         VALUES ('{}', 9, 'test', 1000, 4000000000, 'active');",
                    Uuid::new_v4()
                ))
                .await;
                result(&mut c, cid, Some(alt_a), 2_000, 30).await;
                result(&mut c, cid, Some(alt_a), 2_001, 30).await;
                result(&mut c, cid, Some(alt_b), 2_002, 20).await;
                result(&mut c, cid, None, 2_003, 5).await;

                let board: Vec<BoardRow> = diesel::sql_query(format!(
                    "{} SELECT name, guild_name, score, wins FROM ranked ORDER BY rank",
                    crate::arena::leaderboards::RANKED_CTE
                ))
                .get_results(&mut c)
                .await
                .unwrap();
                assert_eq!(
                    board,
                    vec![
                        BoardRow {
                            name: "Aran".into(),
                            guild_name: Some("Guild A".into()),
                            score: 60,
                            wins: 3
                        },
                        BoardRow {
                            name: "Bryn".into(),
                            guild_name: Some("Guild B".into()),
                            score: 20,
                            wins: 1
                        },
                    ]
                );
            }

            /// An operator test alt (`crate::testchar`) is never on the
            /// leaderboard — switched out (newest saved version) or live.
            #[tokio::test]
            async fn a_test_alt_is_not_on_the_leaderboard() {
                let mut c = db!();
                let (alt_a, alt_b) = (Uuid::new_v4(), Uuid::new_v4());
                let (cid, uid) = seed_character_on_alt(&mut c, "Aran", 40, 0, Some(alt_a)).await;
                parked_version(
                    &mut c,
                    cid,
                    uid,
                    alt_b,
                    r#"{"name":"Bryn (TST)","pvpTrophies":900}"#,
                    alt_a,
                )
                .await;
                sql(&mut c, &format!(
                    "UPDATE characters SET character = '{{\"name\":\"Aran\",\"pvpTrophies\":60}}' \
                       WHERE id = '{cid}'; \
                     INSERT INTO arena_seasons (id, number, name, starts_at, ends_at, status) \
                         VALUES ('{}', 9, 'test', 1000, 4000000000, 'active');",
                    Uuid::new_v4()
                ))
                .await;
                result(&mut c, cid, Some(alt_b), 2_000, 30).await;
                async fn board(c: &mut AsyncPgConnection) -> Vec<String> {
                    diesel::sql_query(format!(
                        "{} SELECT name, guild_name, score, wins FROM ranked ORDER BY rank",
                        crate::arena::leaderboards::RANKED_CTE
                    ))
                    .get_results::<BoardRow>(c)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|r| r.name)
                    .collect()
                }
                // The control: unmarked, the parked alt outranks the live one.
                assert_eq!(board(&mut c).await, ["Bryn (TST)", "Aran"]);

                sql(&mut c, &format!(
                    "INSERT INTO test_characters (alt_uuid, user_id, marked_by) VALUES ('{alt_b}', '{uid}', 't')"
                ))
                .await;
                assert_eq!(
                    board(&mut c).await,
                    ["Aran"],
                    "the saved test alt is off the board"
                );

                // Live: switch the test alt in.
                sql(&mut c, &format!(
                    "UPDATE characters SET source_alt_uuid = '{alt_b}', \
                         character = '{{\"name\":\"Bryn (TST)\",\"pvpTrophies\":900}}' WHERE id = '{cid}'"
                ))
                .await;
                assert!(
                    board(&mut c).await.is_empty(),
                    "the live test alt is off the board"
                );
            }

            /// …and has no season standing: no placing, no award, no guild share.
            #[tokio::test]
            async fn a_test_alt_has_no_season_standing_award_or_guild_share() {
                let mut c = db!();
                let (alt_a, alt_b) = (Uuid::new_v4(), Uuid::new_v4());
                let (cid, uid) = seed_character_on_alt(&mut c, "Aran", 40, 0, Some(alt_a)).await;
                guilds(&mut c).await;
                sql(&mut c, &format!(
                    "INSERT INTO guild_members (guild_id, user_id, character_id, rank, join_date) \
                         VALUES ('gb', '{uid}', '{cid}', 'MEMBER', 1)"
                ))
                .await;
                parked_version(
                    &mut c,
                    cid,
                    uid,
                    alt_b,
                    r#"{"name":"Bryn (TST)","level":90}"#,
                    alt_a,
                )
                .await;
                sql(&mut c, &format!(
                    "INSERT INTO guild_members (guild_id, user_id, character_id, rank, join_date) \
                         VALUES ('ga', '{uid}', '{cid}', 'MEMBER', 2)"
                ))
                .await;
                result(&mut c, cid, Some(alt_a), 2_000, 30).await;
                result(&mut c, cid, Some(alt_b), 2_001, 300).await;
                let s = season(Uuid::new_v4(), "active");
                let alts = |rows: &[season_store::StandingRow]| {
                    rows.iter().map(|r| r.source_alt_uuid).collect::<Vec<_>>()
                };
                let before = season_store::freeze_standings(&mut c, &s).await.unwrap();
                assert_eq!(alts(&before), [Some(alt_b), Some(alt_a)], "the control");

                sql(&mut c, &format!(
                    "INSERT INTO test_characters (alt_uuid, user_id, marked_by) VALUES ('{alt_b}', '{uid}', 't')"
                ))
                .await;
                let standings = season_store::freeze_standings(&mut c, &s).await.unwrap();
                assert_eq!(alts(&standings), [Some(alt_a)]);
                assert_eq!(standings[0].rank, 1, "the real alt moves up into first");
                let guilds = season_store::guild_standings_from(s.id, &standings);
                assert_eq!(
                    guilds
                        .iter()
                        .map(|g| g.guild_id.as_str())
                        .collect::<Vec<_>>(),
                    ["ga"],
                    "the test alt's guild gets no share"
                );
                let awards = season_store::awards_from(s.id, &standings, &guilds, &[]);
                assert!(awards.iter().all(|a| a.source_alt_uuid == Some(alt_a)));
            }

            /// The migration's backfill: the alt that played a match is the label
            /// on the first snapshot taken after it, or the live alt if none was.
            #[tokio::test]
            async fn the_migration_backfills_which_alt_played_each_match() {
                let mut c = db!();
                let (alt_a, alt_b, alt_live, other) = (
                    Uuid::new_v4(),
                    Uuid::new_v4(),
                    Uuid::new_v4(),
                    Uuid::new_v4(),
                );
                let (cid, uid) = seed_character_on_alt(&mut c, "Aran", 40, 0, Some(alt_live)).await;
                let (lone, _) = seed_character_on_alt(&mut c, "Solo", 5, 0, Some(other)).await;
                let version = |alt: &str, at: i64| {
                    format!(
                        "INSERT INTO character_versions (id, character_id, user_id, source_alt_uuid, \
                             character, data, inventory, wallet, server_state, saved_at) \
                         VALUES ('{}', '{cid}', '{uid}', {alt}, '{{}}', '{{}}', '{{}}', '{{}}', '{{}}', {at});",
                        Uuid::new_v4()
                    )
                };
                sql(
                    &mut c,
                    &format!(
                        "{}{}{}",
                        version(&format!("'{alt_a}'"), 1_000),
                        version(&format!("'{alt_b}'"), 2_000),
                        version("NULL", 3_000)
                    ),
                )
                .await;
                let pre_stamped = Uuid::new_v4();
                for (at, alt) in [
                    (500, None),
                    (600, Some(pre_stamped)),
                    (1_500, None),
                    (2_500, None),
                    (3_500, None),
                ] {
                    result(&mut c, cid, alt, at, 1).await;
                }
                result(&mut c, lone, None, 500, 1).await;

                // The names check is deferred to commit, which this never-committed
                // test does not reach; Postgres refuses CREATE INDEX on a table with
                // pending trigger events, so run them now (prod applies each
                // migration in its own autocommit session).
                sql(&mut c, "SET CONSTRAINTS ALL IMMEDIATE").await;
                sql(
                    &mut c,
                    include_str!(
                        "../../migrations/2026-10-10-000000-0000_alts_own_arena_history/up.sql"
                    ),
                )
                .await;

                #[derive(diesel::QueryableByName)]
                struct Stamp {
                    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
                    source_alt_uuid: Option<Uuid>,
                }
                let stamps: Vec<Option<Uuid>> = diesel::sql_query(format!(
                    "SELECT source_alt_uuid FROM arena_match_results \
                      WHERE character_id = '{cid}' ORDER BY recorded_at"
                ))
                .get_results::<Stamp>(&mut c)
                .await
                .unwrap()
                .into_iter()
                .map(|s| s.source_alt_uuid)
                .collect();
                assert_eq!(
                    stamps,
                    vec![
                        Some(alt_a),
                        Some(pre_stamped),
                        Some(alt_b),
                        None,
                        Some(alt_live)
                    ],
                    "A before its snapshot, B before its, unknown under an unlabelled \
                     snapshot, the live alt after the last; an existing stamp is kept"
                );
                assert_eq!(
                    n(
                        &mut c,
                        &format!(
                            "SELECT count(*) AS n FROM arena_match_results \
                          WHERE character_id = '{lone}' AND source_alt_uuid IS NULL"
                        )
                    )
                    .await,
                    1,
                    "a character never snapshotted is left alone"
                );
            }
        }
    }

    mod device_claims {
        use super::super::{
            BIND_DEVICE_NO_SUCH_USER, BIND_DEVICE_SQL, RECENT_DEVICES_SQL, map_bind_device_error,
        };
        use actix_web::{ResponseError, http::StatusCode};
        use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
        use uuid::Uuid;

        /// The migration's shape, minus the columns these tests do not touch.
        /// Mirrors migrations/2026-06-08-120000-0000_add_device_bindings and
        /// 2026-06-21-000000-0000_device_bindings_wg_ip.
        /// One statement per entry: Postgres refuses to prepare several at once.
        const SCHEMA: [&str; 2] = [
            "CREATE TABLE users (id UUID PRIMARY KEY)",
            "CREATE TABLE device_bindings ( \
                 device_id TEXT PRIMARY KEY, \
                 user_id UUID REFERENCES users(id), \
                 platform TEXT, \
                 last_seen TIMESTAMPTZ NOT NULL DEFAULT now(), \
                 bound_at TIMESTAMPTZ, \
                 source_wg_ip TEXT)",
        ];

        /// A connection in a private schema inside an uncommitted transaction,
        /// or `None` when no test database is configured.
        async fn fixture() -> Option<AsyncPgConnection> {
            let url = std::env::var("TEST_DATABASE_URL").ok()?;
            let mut conn = AsyncPgConnection::establish(&url)
                .await
                .expect("TEST_DATABASE_URL is set but unreachable");
            conn.begin_test_transaction()
                .await
                .expect("could not open a test transaction");
            let schema = format!("t{}", Uuid::new_v4().simple());
            diesel::sql_query(format!("CREATE SCHEMA {schema}"))
                .execute(&mut conn)
                .await
                .unwrap();
            diesel::sql_query(format!("SET LOCAL search_path TO {schema}"))
                .execute(&mut conn)
                .await
                .unwrap();
            for stmt in SCHEMA {
                diesel::sql_query(stmt).execute(&mut conn).await.unwrap();
            }
            Some(conn)
        }

        /// Two players, both known to the arena `users` table.
        async fn two_users(conn: &mut AsyncPgConnection) -> (Uuid, Uuid) {
            let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
            for id in [a, b] {
                diesel::sql_query("INSERT INTO users (id) VALUES ($1)")
                    .bind::<diesel::sql_types::Uuid, _>(id)
                    .execute(conn)
                    .await
                    .unwrap();
            }
            (a, b)
        }

        /// Run the production bind statement. Returns rows affected — zero is
        /// how Postgres reports the guard declining, and what the handler
        /// turns into a 409.
        ///
        /// `own_wg_ips` is the claimant's WireGuard peers as the capture
        /// platform reports them; `None` is the pre-upgrade web build that
        /// sends no list at all.
        async fn bind_with(
            conn: &mut AsyncPgConnection,
            device: &str,
            user: Uuid,
            own_wg_ips: Option<Vec<String>>,
        ) -> usize {
            diesel::sql_query(BIND_DEVICE_SQL)
                .bind::<diesel::sql_types::Text, _>(device.to_string())
                .bind::<diesel::sql_types::Uuid, _>(user)
                .bind::<diesel::sql_types::Nullable<
                    diesel::sql_types::Array<diesel::sql_types::Text>,
                >, _>(own_wg_ips)
                .execute(conn)
                .await
                .expect("the bind statement must be valid SQL")
        }

        /// A claimant with no WireGuard peers at all — the strictest caller,
        /// and the shape most of the pre-existing tests want.
        async fn bind(conn: &mut AsyncPgConnection, device: &str, user: Uuid) -> usize {
            bind_with(conn, device, user, Some(vec![])).await
        }

        /// Seed an unclaimed row the way `anon_log_in` leaves one: nobody owns
        /// it yet, but it remembers the tunnel it was seen on.
        async fn seen_on(conn: &mut AsyncPgConnection, device: &str, wg_ip: Option<&str>) {
            diesel::sql_query(
                "INSERT INTO device_bindings (device_id, user_id, source_wg_ip) \
                 VALUES ($1, NULL, $2)",
            )
            .bind::<diesel::sql_types::Text, _>(device.to_string())
            .bind::<diesel::sql_types::Nullable<diesel::sql_types::Text>, _>(
                wg_ip.map(|s| s.to_string()),
            )
            .execute(conn)
            .await
            .unwrap();
        }

        #[derive(diesel::QueryableByName)]
        struct OwnerRow {
            #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
            user_id: Option<Uuid>,
        }

        async fn owner_of(conn: &mut AsyncPgConnection, device: &str) -> Option<Uuid> {
            let rows: Vec<OwnerRow> =
                diesel::sql_query("SELECT user_id FROM device_bindings WHERE device_id = $1")
                    .bind::<diesel::sql_types::Text, _>(device.to_string())
                    .get_results(conn)
                    .await
                    .unwrap();
            rows.into_iter().next().and_then(|r| r.user_id)
        }

        #[derive(diesel::QueryableByName)]
        struct ListedDevice {
            #[diesel(sql_type = diesel::sql_types::Text)]
            device_id: String,
            #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
            user_id: Option<Uuid>,
            #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
            #[allow(dead_code)]
            platform: Option<String>,
            #[diesel(sql_type = diesel::sql_types::BigInt)]
            #[allow(dead_code)]
            age_seconds: i64,
            #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
            source_wg_ip: Option<String>,
        }

        /// Run the production list statement as `asker` would see it.
        async fn list_for(conn: &mut AsyncPgConnection, asker: Option<Uuid>) -> Vec<ListedDevice> {
            diesel::sql_query(RECENT_DEVICES_SQL)
                .bind::<diesel::sql_types::Nullable<diesel::sql_types::Uuid>, _>(asker)
                .get_results(conn)
                .await
                .expect("the recent-devices statement must be valid SQL")
        }

        /// Skip-with-a-shout, so a skipped run is visible in the CI log rather
        /// than looking like a pass.
        macro_rules! db {
            () => {
                match fixture().await {
                    Some(c) => c,
                    None => {
                        eprintln!(
                            "SKIP: TEST_DATABASE_URL unset — device-claim guard NOT verified"
                        );
                        return;
                    }
                }
            };
        }

        // -- binding ---------------------------------------------------------

        /// The legitimate flow: launch the game (which leaves an unclaimed row)
        /// then claim it. If this breaks, the feature is gone.
        #[tokio::test]
        async fn claiming_an_unclaimed_device_works() {
            let mut c = db!();
            let (alice, _bob) = two_users(&mut c).await;
            diesel::sql_query(
                "INSERT INTO device_bindings (device_id, user_id) VALUES ('10.9.0.5', NULL)",
            )
            .execute(&mut c)
            .await
            .unwrap();

            assert_eq!(
                bind(&mut c, "10.9.0.5", alice).await,
                1,
                "an unclaimed device must be claimable"
            );
            assert_eq!(owner_of(&mut c, "10.9.0.5").await, Some(alice));
        }

        /// A device nobody has ever seen: the INSERT half of the upsert.
        #[tokio::test]
        async fn claiming_a_brand_new_device_works() {
            let mut c = db!();
            let (alice, _bob) = two_users(&mut c).await;

            assert_eq!(
                bind(&mut c, "10.9.0.77", alice).await,
                1,
                "a first-seen device must bind"
            );
            assert_eq!(owner_of(&mut c, "10.9.0.77").await, Some(alice));
        }

        /// Re-claiming your own device is a no-op, not an error. The transfer
        /// flow re-binds every one of a user's peers on each import, so this
        /// path runs constantly.
        #[tokio::test]
        async fn reclaiming_your_own_device_is_idempotent() {
            let mut c = db!();
            let (alice, _bob) = two_users(&mut c).await;
            bind(&mut c, "10.9.0.5", alice).await;

            for attempt in 0..3 {
                assert_eq!(
                    bind(&mut c, "10.9.0.5", alice).await,
                    1,
                    "re-claim #{attempt} of your own device must succeed"
                );
            }
            assert_eq!(owner_of(&mut c, "10.9.0.5").await, Some(alice));
        }

        /// THE BUG. Alice may not take a device bound to Bob — and Bob's row
        /// must be exactly as it was, because `anon_log_in` reads it to decide
        /// whose character Bob's client loads.
        #[tokio::test]
        async fn claiming_another_players_device_is_refused_and_changes_nothing() {
            let mut c = db!();
            let (alice, bob) = two_users(&mut c).await;
            bind(&mut c, "10.9.0.5", bob).await;
            let before = owner_of(&mut c, "10.9.0.5").await;

            assert_eq!(
                bind(&mut c, "10.9.0.5", alice).await,
                0,
                "stealing Bob's device must affect zero rows (the handler's 409)"
            );
            assert_eq!(
                owner_of(&mut c, "10.9.0.5").await,
                before,
                "Bob's binding must survive the attempt untouched"
            );
            assert_eq!(owner_of(&mut c, "10.9.0.5").await, Some(bob));
        }

        /// The refusal must not be a blanket "no". Alice being denied Bob's
        /// device must not stop her claiming a free one — otherwise a passing
        /// suite could mean the endpoint is simply dead.
        #[tokio::test]
        async fn a_refusal_does_not_disable_legitimate_claims() {
            let mut c = db!();
            let (alice, bob) = two_users(&mut c).await;
            bind(&mut c, "10.9.0.5", bob).await;

            assert_eq!(bind(&mut c, "10.9.0.5", alice).await, 0);
            assert_eq!(
                bind(&mut c, "10.9.0.6", alice).await,
                1,
                "a free device must still bind"
            );
            assert_eq!(owner_of(&mut c, "10.9.0.6").await, Some(alice));
        }

        // -- the unclaimed-but-attributable hole -----------------------------

        /// THE REMAINING BUG, at the layer that has the row.
        ///
        /// `anon_log_in` leaves an unclaimed row the moment Bob launches the
        /// game. Before this change every guard in this file said yes to it,
        /// because none of them looked at whose tunnel it came from.
        #[tokio::test]
        async fn claiming_an_unclaimed_device_seen_on_another_players_tunnel_is_refused() {
            let mut c = db!();
            let (alice, _bob) = two_users(&mut c).await;
            // A stable-hash deviceId — the shape rule 1 in the web layer
            // cannot attribute, which is why the ten production rows got past
            // the first fix.
            seen_on(
                &mut c,
                "7d46ac1bf926f22120c2ce82fb834052",
                Some("10.99.0.37"),
            )
            .await;

            assert_eq!(
                bind_with(
                    &mut c,
                    "7d46ac1bf926f22120c2ce82fb834052",
                    alice,
                    Some(vec!["10.99.0.24".into()]),
                )
                .await,
                0,
                "a device seen on somebody else's peer IP must not be claimable"
            );
            assert_eq!(
                owner_of(&mut c, "7d46ac1bf926f22120c2ce82fb834052").await,
                None,
                "the refusal must leave the row unclaimed, not half-written"
            );
        }

        /// The positive control: the SAME row, claimed by the peer it was seen
        /// on. Without this a `WHERE false` would pass the test above.
        #[tokio::test]
        async fn claiming_an_unclaimed_device_seen_on_your_own_tunnel_works() {
            let mut c = db!();
            let (alice, _bob) = two_users(&mut c).await;
            seen_on(
                &mut c,
                "7d46ac1bf926f22120c2ce82fb834052",
                Some("10.99.0.24"),
            )
            .await;

            assert_eq!(
                bind_with(
                    &mut c,
                    "7d46ac1bf926f22120c2ce82fb834052",
                    alice,
                    Some(vec!["10.99.0.9".into(), "10.99.0.24".into()]),
                )
                .await,
                1,
                "your own tunnel must still claim your own device"
            );
            assert_eq!(
                owner_of(&mut c, "7d46ac1bf926f22120c2ce82fb834052").await,
                Some(alice)
            );
        }

        /// First launch through a path that recorded no tunnel at all. Refusing
        /// this would break the feature for everyone the rigged APK reaches
        /// outside a captured tunnel, so it must stay open.
        #[tokio::test]
        async fn claiming_an_unclaimed_device_with_no_recorded_tunnel_works() {
            let mut c = db!();
            let (alice, _bob) = two_users(&mut c).await;
            seen_on(&mut c, "unattributable-hash", None).await;

            assert_eq!(
                bind_with(&mut c, "unattributable-hash", alice, Some(vec![])).await,
                1,
                "a device with no source_wg_ip is nobody's, so first launch must work"
            );
            assert_eq!(owner_of(&mut c, "unattributable-hash").await, Some(alice));
        }

        /// Re-affirming a binding you already hold is exempt from the tunnel
        /// check. The transfer flow re-binds every peer on each import, and a
        /// row whose `source_wg_ip` drifted must not start failing imports —
        /// nothing is acquired, so there is nobody to protect.
        #[tokio::test]
        async fn reaffirming_your_own_binding_ignores_the_tunnel() {
            let mut c = db!();
            let (alice, _bob) = two_users(&mut c).await;
            seen_on(&mut c, "alices-device", Some("10.99.0.24")).await;
            assert_eq!(
                bind_with(
                    &mut c,
                    "alices-device",
                    alice,
                    Some(vec!["10.99.0.24".into()])
                )
                .await,
                1
            );

            assert_eq!(
                bind_with(&mut c, "alices-device", alice, Some(vec![])).await,
                1,
                "a re-bind of a row already yours must succeed regardless of $3"
            );
            assert_eq!(owner_of(&mut c, "alices-device").await, Some(alice));
        }

        /// A claimant with no peers at all sends `[]`, and `= ANY('{}')` is
        /// false — so every attributable row is refused. Fail-closed, not
        /// fail-open, which is the difference between an empty list and a
        /// missing one.
        #[tokio::test]
        async fn an_empty_peer_list_claims_nothing_attributable() {
            let mut c = db!();
            let (alice, _bob) = two_users(&mut c).await;
            seen_on(&mut c, "somebodys-device", Some("10.99.0.37")).await;

            assert_eq!(
                bind_with(&mut c, "somebodys-device", alice, Some(vec![])).await,
                0,
                "an empty peer list must not match an attributable row"
            );
        }

        /// A pre-upgrade web build sends no list. It falls back to the old rule
        /// rather than 409-ing every claim in the deploy window. This test
        /// exists so the ramp is a deliberate, visible decision — delete it
        /// when `$3` is tightened to NOT NULL.
        #[tokio::test]
        async fn a_caller_that_sends_no_peer_list_falls_back_to_the_old_rule() {
            let mut c = db!();
            let (alice, bob) = two_users(&mut c).await;
            seen_on(&mut c, "unclaimed-elsewhere", Some("10.99.0.37")).await;
            bind(&mut c, "bobs-device", bob).await;

            assert_eq!(
                bind_with(&mut c, "unclaimed-elsewhere", alice, None).await,
                1,
                "no list = old rule = unclaimed rows still bind"
            );
            assert_eq!(
                bind_with(&mut c, "bobs-device", alice, None).await,
                0,
                "the ramp must not also give away the ownership guard"
            );
            assert_eq!(owner_of(&mut c, "bobs-device").await, Some(bob));
        }

        // -- listing ---------------------------------------------------------

        /// Alice must not be shown Bob's device — not the row, and above all
        /// not Bob's `user_id`, which the web app forwards to a browser.
        #[tokio::test]
        async fn the_list_hides_another_players_device() {
            let mut c = db!();
            let (alice, bob) = two_users(&mut c).await;
            bind(&mut c, "10.9.0.bob", bob).await;

            let seen = list_for(&mut c, Some(alice)).await;
            assert!(
                !seen.iter().any(|d| d.device_id == "10.9.0.bob"),
                "Bob's device must not appear in Alice's claim list"
            );
            assert!(
                !seen.iter().any(|d| d.user_id == Some(bob)),
                "Bob's user_id must never cross the wire to Alice"
            );
        }

        /// The positive control for the test above. Without it, a `WHERE false`
        /// would look like perfect security while breaking the feature.
        #[tokio::test]
        async fn the_list_shows_unclaimed_and_own_devices() {
            let mut c = db!();
            let (alice, bob) = two_users(&mut c).await;
            diesel::sql_query(
                "INSERT INTO device_bindings (device_id, user_id) VALUES ('10.9.0.free', NULL)",
            )
            .execute(&mut c)
            .await
            .unwrap();
            bind(&mut c, "10.9.0.alice", alice).await;
            bind(&mut c, "10.9.0.bob", bob).await;

            let seen = list_for(&mut c, Some(alice)).await;
            assert!(
                seen.iter().any(|d| d.device_id == "10.9.0.free"),
                "an unclaimed device must be listed, or nobody can ever claim anything"
            );
            assert!(
                seen.iter().any(|d| d.device_id == "10.9.0.alice"),
                "Alice's own device must be listed so the UI can mark it hers"
            );
            assert_eq!(seen.len(), 2, "exactly the free one and Alice's own");
        }

        /// A caller that sends no `userId` degrades to unclaimed-only. It must
        /// not fall back to listing everything, which is the original defect.
        #[tokio::test]
        async fn an_anonymous_list_leaks_nothing() {
            let mut c = db!();
            let (alice, bob) = two_users(&mut c).await;
            diesel::sql_query(
                "INSERT INTO device_bindings (device_id, user_id) VALUES ('10.9.0.free', NULL)",
            )
            .execute(&mut c)
            .await
            .unwrap();
            bind(&mut c, "10.9.0.alice", alice).await;
            bind(&mut c, "10.9.0.bob", bob).await;

            let seen = list_for(&mut c, None).await;
            assert!(
                seen.iter().all(|d| d.user_id.is_none()),
                "a userId-less call must return only unclaimed rows, never a bound one"
            );
            assert!(seen.iter().any(|d| d.device_id == "10.9.0.free"));
        }

        /// The list must carry `source_wg_ip`, or the capture platform has no
        /// evidence to judge an unclaimed row with and its own rule degrades to
        /// "nobody has claimed this yet" — the hole.
        // -- reporting the failure -------------------------------------------
        //
        // Nine production 500s on 2026-08-30 came out of this endpoint with no
        // diagnostic at all, because the handler mapped the diesel error with
        // `.map_err(|_| …)`. Postgres's own log had the answer the whole time:
        // `device_bindings_user_id_fkey` — the claim named a user with no row
        // in `users`. Two of the three offending ids had still never existed
        // days later, so this is not a creation race that retrying would fix;
        // it is a caller naming a user that is not there.
        //
        // These two tests pin the two halves of that: the failure must be
        // CLASSIFIED (so the caller gets 404, not 500) and it must be LOGGED
        // (so the next unclassified one is not invisible).

        /// Provoke the REAL production failure: run the real statement against
        /// a real Postgres with a `user_id` that has no `users` row, and take
        /// the error diesel actually produces. Nothing here is synthetic, so
        /// it cannot drift from what the server hits.
        async fn real_fk_violation(conn: &mut AsyncPgConnection) -> diesel::result::Error {
            let ghost = Uuid::new_v4(); // deliberately never inserted into `users`
            diesel::sql_query(BIND_DEVICE_SQL)
                .bind::<diesel::sql_types::Text, _>("10.9.0.201".to_string())
                .bind::<diesel::sql_types::Uuid, _>(ghost)
                .bind::<diesel::sql_types::Nullable<
                    diesel::sql_types::Array<diesel::sql_types::Text>,
                >, _>(Some(Vec::<String>::new()))
                .execute(conn)
                .await
                .expect_err("binding a user with no `users` row must be refused by the FK")
        }

        /// A claim naming a user this server has never heard of is the
        /// CALLER's mistake. It must not come back as a 500.
        #[tokio::test]
        async fn claiming_for_a_user_that_does_not_exist_is_a_404_not_a_500() {
            let mut c = db!();
            let err = real_fk_violation(&mut c).await;

            let mapped = map_bind_device_error(&err);
            assert_eq!(
                mapped.status_code(),
                StatusCode::NOT_FOUND,
                "a claim for a nonexistent arena user must be reported as such, \
                 not as a server fault — got {}",
                mapped.status_code()
            );
            assert_eq!(
                mapped.error_code(),
                BIND_DEVICE_NO_SUCH_USER,
                "the envelope must carry the no-such-user code so the capture \
                 platform can say something useful"
            );
        }

        /// The regression that hid the outage: the diesel error was thrown
        /// away. Whatever the status, the cause must reach the log.
        #[tokio::test]
        async fn a_database_rejection_is_logged_not_swallowed() {
            let mut c = db!();
            let err = real_fk_violation(&mut c).await;

            let Some(captured) = super::log_capture::start() else {
                eprintln!(
                    "SKIP: another logger owns this process — silent-failure regression NOT verified"
                );
                return;
            };

            let _ = map_bind_device_error(&err);

            let lines = captured.take();
            let found = lines
                .iter()
                .find(|l| l.contains("bind-device"))
                .unwrap_or_else(|| {
                    panic!(
                        "mapping a database failure logged NOTHING about bind-device; \
                         that is the defect that hid nine production 500s. Captured: {lines:?}"
                    )
                });
            assert!(
                found.contains("device_bindings_user_id_fkey"),
                "the log line must name the constraint that rejected the write, \
                 or it is not a diagnostic. Got: {found}"
            );
            assert!(
                found.contains("ForeignKeyViolation"),
                "the log line must carry diesel's classification of the SQLSTATE. Got: {found}"
            );
        }

        #[tokio::test]
        async fn the_list_carries_the_tunnel_each_device_was_seen_on() {
            let mut c = db!();
            let (alice, _bob) = two_users(&mut c).await;
            seen_on(&mut c, "seen-somewhere", Some("10.99.0.37")).await;
            seen_on(&mut c, "seen-nowhere", None).await;

            let seen = list_for(&mut c, Some(alice)).await;
            let ip = |id: &str| {
                seen.iter()
                    .find(|d| d.device_id == id)
                    .map(|d| d.source_wg_ip.clone())
            };
            assert_eq!(
                ip("seen-somewhere"),
                Some(Some("10.99.0.37".to_string())),
                "the recorded tunnel must reach the caller"
            );
            assert_eq!(
                ip("seen-nowhere"),
                Some(None),
                "and an unrecorded one must arrive as NULL, not be dropped"
            );
        }

        // -- backstop --------------------------------------------------------

        /// Runs with no database, so the guards cannot be quietly deleted
        /// during a run where the DB tests all skipped. This asserts on the
        /// same constants the handlers execute.
        #[test]
        fn the_statements_still_carry_their_guards() {
            assert!(
                BIND_DEVICE_SQL.contains("device_bindings.user_id IS NULL")
                    && BIND_DEVICE_SQL.contains("device_bindings.user_id = EXCLUDED.user_id"),
                "bind-device lost its ownership guard: {BIND_DEVICE_SQL}"
            );
            assert!(
                BIND_DEVICE_SQL.contains("device_bindings.source_wg_ip = ANY($3::text[])"),
                "bind-device lost its source_wg_ip guard — an unclaimed row seen on \
                 another player's tunnel is claimable again: {BIND_DEVICE_SQL}"
            );
            assert!(
                RECENT_DEVICES_SQL.contains("WHERE user_id IS NULL OR user_id = $1"),
                "recent-devices lost its user filter: {RECENT_DEVICES_SQL}"
            );
            // A whole-token check, not `contains`: `NULL::text AS
            // not_the_source_wg_ip` satisfies a substring match while
            // returning nothing, and that is exactly the kind of green-against-
            // broken-code this suite exists to prevent.
            assert!(
                RECENT_DEVICES_SQL
                    .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                    .any(|t| t == "source_wg_ip"),
                "recent-devices stopped returning source_wg_ip, so the capture \
                 platform cannot attribute an unclaimed device: {RECENT_DEVICES_SQL}"
            );
        }
    }
}

/// Seasons: where the rollover takes its target from, and what an import may keep.
///
/// Both halves of one rule — a character's cups belong to the season it is
/// stamped with — and both had a hole that reached production.
#[cfg(test)]
mod seasons_are_what_the_database_says {
    use super::{
        CompleteCharacter, align_import_with_active_season, copy_current_season_progress,
        season_store,
    };
    use uuid::Uuid;

    /// The rollover must resolve its season from `arena_seasons`, not from the
    /// build-time `arena_season::SEASONS`.
    ///
    /// The two had drifted: the only static id is `9b3f1c74-…`, while
    /// production's live season is `6d26822b-…`. Resolving from the statics
    /// meant this endpoint would stamp all 251 characters with an id that has no
    /// row in `arena_seasons` — zeroing the 102 who were correctly seasoned, and
    /// manufacturing the exact phantom-season state it exists to repair, at 25
    /// times the scale. Nothing would have failed; it would simply have been run.
    /// The handler's CODE, with comments stripped — the fix is explained in a
    /// comment that names the thing it removed, and a scan that cannot tell the
    /// two apart finds the warning instead of the bug.
    fn handler_code(name: &str) -> String {
        let src = include_str!("admin.rs");
        src.split(name)
            .nth(1)
            .expect("the handler")
            .split("\n#[")
            .next()
            .unwrap()
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn the_rollover_takes_its_season_from_the_seasons_table() {
        let body = handler_code("pub async fn arena_season_rollover(");
        let body = body.as_str();

        assert!(
            body.contains("arena_seasons") && body.contains("season_store::SeasonRow"),
            "the target season must be read from the arena_seasons table"
        );
        assert!(
            !body.contains("arena_season::SEASONS"),
            "the build-time season list must not decide who gets zeroed — it \
             drifted from the database and would have reset every player"
        );
        assert!(
            body.contains("db_season.config()"),
            "the SeasonConfig must be derived from the row that was read"
        );
    }

    /// An explicit `seasonId` is looked up too, so it cannot name a season the
    /// database has never heard of.
    #[test]
    fn an_explicit_season_id_is_still_checked_against_the_table() {
        let body = handler_code("pub async fn arena_season_rollover(");
        let body = body.as_str();
        assert!(
            body.contains("s::id.eq(id)"),
            "a caller-supplied season id must be resolved against arena_seasons"
        );
    }

    /// The repair scope skips anyone competing in this season — zeroing a live
    /// ladder position mid-season is a different act from tidying up an import
    /// that has never played a match here.
    #[test]
    fn the_idle_scope_is_opt_in_and_measures_the_seasons_own_window() {
        let body = handler_code("pub async fn arena_season_rollover(");
        let body = body.as_str();
        assert!(
            body.contains("only_idle_this_season"),
            "the scope must exist"
        );
        assert!(
            body.contains("arena_match_results"),
            "it must count real matches"
        );
        // BOTH bounds, on `recorded_at`. Binding the window and then not comparing
        // against it counts a character's whole history, which would skip anyone
        // who ever played — including every player this repair exists for.
        assert!(
            body.contains("recorded_at >= to_timestamp(")
                && body.contains("recorded_at < to_timestamp("),
            "\"played this season\" must be bounded on recorded_at at both ends, \
             not measured over all time"
        );
        assert!(
            body.contains("window_start") && body.contains("window_end"),
            "…and the bounds must be the season's own window"
        );
        // Opt-in: the season-boundary sweep, where everybody resets, is the default.
        let src = include_str!("admin.rs");
        assert!(
            src.contains("pub only_idle_this_season: bool,")
                && src.contains("#[serde(default)]\n    pub only_idle_this_season"),
            "the scope must default to false so the boundary sweep is unchanged"
        );
    }

    /// An import must never keep a standing it earned somewhere else — including
    /// when there is no active season to roll it into.
    ///
    /// The alignment used to hang entirely off `if let Some(active_season)`, so an
    /// alt brought in between seasons kept its retail cups. That is how seven
    /// characters reached the leaderboard on 396–440 cups having never played a
    /// match here.
    /// #425: an import banks the capture's XP past the level-100 threshold
    /// BEFORE the row is written, so a transfer cannot bring back what the
    /// release banked.
    #[test]
    fn an_import_banks_xp_past_100_before_writing() {
        let body = handler_code("pub async fn import_character(");
        let bank = body
            .find("crate::xp_bank::bank_import(")
            .expect("the import must call the XP bank");
        let write = body.find("let entry = CharacterDbEntry {").unwrap();
        assert!(bank < write, "banked before the entry is built");
        assert!(body[bank..write].contains("&mut character,"));
    }

    #[test]
    fn an_import_between_seasons_still_arrives_at_zero() {
        let body = handler_code("pub async fn import_character(");
        let body = body.as_str();

        let (_, no_season) = body
            .split_once("} else if inherited_trophies != 0")
            .expect("the no-active-season branch must exist");
        for field in [
            "character.pvp_trophies = 0",
            "character.matchmaking_pvp_trophies = 0",
            "character.number_pvp_match_played = 0",
        ] {
            assert!(
                no_season.contains(field),
                "with no active season the import must still zero `{field}`"
            );
        }
    }

    fn test_season_row(id: Uuid) -> season_store::SeasonRow {
        season_store::SeasonRow {
            id,
            number: 6,
            name: "Test Season".into(),
            starts_at: 1_788_220_800,
            ends_at: 1_790_812_800,
            status: "active".into(),
            scoring: "shipped".into(),
            reset_rule: "hard_reset".into(),
            created_at: 1_788_220_000,
            ended_at: None,
        }
    }

    /// Control: a first-time import with only retail/foreign cups still enters
    /// the local active season at zero.
    #[test]
    fn first_time_import_still_strips_retail_cups() {
        let retail = Uuid::parse_str("7a3985ae-1111-4222-8333-444444444444").unwrap();
        let active = Uuid::parse_str("6d26822b-1111-4222-8333-444444444444").unwrap();
        let season = test_season_row(active);
        let mut ch = CompleteCharacter {
            pvp_season_id: retail,
            pvp_trophies: 1222,
            matchmaking_pvp_trophies: 1300,
            number_pvp_match_played: 173,
            pvp_winning_streak: 4,
            ..CompleteCharacter::default()
        };

        assert!(align_import_with_active_season(&mut ch, Some(&season)));
        assert_eq!(ch.pvp_season_id, active);
        assert_eq!(ch.pvp_trophies, 0);
        assert_eq!(ch.matchmaking_pvp_trophies, 0);
        assert_eq!(ch.number_pvp_match_played, 0);
        assert_eq!(ch.pvp_winning_streak, 0);
    }

    /// Negative control for the alt-switch bug: a web re-import may carry retail
    /// counters, but if this alt has a saved current-season snapshot, those local
    /// counters must be put back after the retail baseline is stripped.
    #[test]
    fn returning_alt_import_restores_saved_current_season_cups_after_roll_in() {
        let retail = Uuid::parse_str("7a3985ae-1111-4222-8333-444444444444").unwrap();
        let active = Uuid::parse_str("6d26822b-1111-4222-8333-444444444444").unwrap();
        let season = test_season_row(active);
        let cfg = season.config();

        let mut imported = CompleteCharacter {
            pvp_season_id: retail,
            pvp_trophies: 1222,
            matchmaking_pvp_trophies: 1300,
            number_pvp_match_played: 173,
            pvp_winning_streak: 3,
            ..CompleteCharacter::default()
        };
        let saved = CompleteCharacter {
            pvp_season_id: active,
            pvp_trophies: 500,
            matchmaking_pvp_trophies: 540,
            number_pvp_match_played: 31,
            pvp_winning_streak: -2,
            pvp_chest_meter: 6,
            highest_arena_reached: 2,
            highest_level_arena_reached: 4,
            highest_level_arena_reached_time_secs: 1_789_000_000,
            ..CompleteCharacter::default()
        };

        assert!(align_import_with_active_season(
            &mut imported,
            Some(&season)
        ));
        assert_eq!(imported.pvp_trophies, 0, "retail cups are stripped first");
        assert!(copy_current_season_progress(&mut imported, &saved, &cfg));

        assert_eq!(imported.pvp_season_id, active);
        assert_eq!(imported.pvp_trophies, 500);
        assert_eq!(imported.matchmaking_pvp_trophies, 540);
        assert_eq!(imported.number_pvp_match_played, 31);
        assert_eq!(imported.pvp_winning_streak, -2);
        assert_eq!(imported.pvp_chest_meter, 6);
        assert_eq!(imported.highest_arena_reached, 2);
        assert_eq!(imported.highest_level_arena_reached, 4);
    }
}

/// Recomputing a season's cups from the season's own matches.
#[cfg(test)]
mod only_cups_earned_this_season_count {
    use super::replay_season_cups;

    /// THE RULE, and the substitution that looks identical and is not.
    ///
    /// `arena_economy` clamps on EVERY result — `(pre + delta).max(0)` — so a
    /// shortfall below zero is discarded as it happens and a later win cannot
    /// repay it. Summing the deltas and flooring once is a different number for
    /// anyone who has ever bottomed out, and swapping one for the other is what
    /// made the old leaderboard disagree with players' own screens by hundreds.
    #[test]
    fn a_shortfall_is_discarded_as_it_happens_not_repaid_later() {
        // Down 50 from zero, then up 40. Clamped: 0 then 40. Summed: -10 -> 0.
        assert_eq!(replay_season_cups(&[-50, 40]), 40);
        assert_eq!(
            [-50i64, 40].iter().sum::<i64>().max(0),
            0,
            "the control: summing first gives a different answer"
        );

        // A longer run where the two diverge badly.
        let run = [10, -100, 5, 5, 5];
        assert_eq!(replay_season_cups(&run), 15);
        assert_eq!(run.iter().sum::<i64>().max(0), 0);
    }

    /// Never negative, and a character with no matches this season holds nothing.
    #[test]
    fn a_character_who_has_not_played_this_season_has_no_cups() {
        assert_eq!(replay_season_cups(&[]), 0);
        assert_eq!(replay_season_cups(&[-10]), 0);
        assert_eq!(replay_season_cups(&[-10, -10, -10]), 0);
    }

    /// An unbroken winning run is just the sum — the clamp only ever bites below
    /// zero, so this must not "fix" anything that was already right.
    #[test]
    fn an_unbroken_run_is_unchanged_by_the_clamp() {
        let run = [7, 5, 9, 5, 7];
        assert_eq!(replay_season_cups(&run), run.iter().sum::<i64>());
    }

    /// Measured on production, 2026-09-18. These are the three shapes the repair
    /// has to get right, and the numbers it must produce.
    #[test]
    fn the_production_cases_replay_to_their_measured_values() {
        // The Trickster: 1061 cups held, 3 matches this season worth +1 each.
        // 1058 of that balance belongs to a season that does not exist here.
        assert_eq!(replay_season_cups(&[1, 1, 1]), 3);

        // The seven imported alts: 396-440 cups, not one match ever played.
        assert_eq!(replay_season_cups(&[]), 0);

        // A player who opened the season holding a balance and then lost heavily.
        // Replayed from zero the early losses hit the floor instead of the
        // balance, so the result is HIGHER than the live counter — which is the
        // rule working, not a bug: those losses were taken against cups that were
        // never earned here.
        assert!(replay_season_cups(&[-200, 60, 60, 60]) > replay_season_cups(&[60, 60, 60]) - 200);
    }

    /// The flag is opt-in: a plain season-boundary sweep still just zeroes.
    #[test]
    fn the_recompute_is_opt_in() {
        let src = include_str!("admin.rs");
        assert!(
            src.contains("#[serde(default)]\n    pub recompute_cups_from_season_matches: bool,"),
            "the recompute must default to off, so the boundary sweep is unchanged"
        );
        let body = src
            .split("pub async fn arena_season_rollover(")
            .nth(1)
            .unwrap()
            .split("\n#[")
            .next()
            .unwrap();
        assert!(
            body.contains("ORDER BY recorded_at, id"),
            "the replay is path-dependent, so the matches must be read in order"
        );
        assert!(
            body.contains("replay_season_cups("),
            "the handler must use the clamped fold, not an inline sum"
        );
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CharacterVersionSummary {
    pub id: Uuid,
    pub character_id: Uuid,
    pub source_alt_uuid: Option<Uuid>,
    pub name: String,
    pub level: i32,
    pub reason: String,
    pub saved_at: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CharacterVersionsResponse {
    pub versions: Vec<CharacterVersionSummary>,
}

/// `GET /…/dev/v1/character-versions?userId=…` — what this user can go back to.
///
/// Summaries only. The blobs are large and nobody picking a version needs them;
/// the restore reads them server-side by id.
#[get("/blades.bgs.services/api/dev/v1/character-versions")]
pub async fn list_character_versions(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    query: web::Query<std::collections::HashMap<String, String>>,
) -> Result<Json<CharacterVersionsResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let user_id = query
        .get("userId")
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(|| BladeApiError::new(StatusCode::BAD_REQUEST, IMPORT_SERVICE_ID, 4))?;

    use crate::schema::character_versions::dsl as cv;
    let mut conn =
        app_state.db_pool.get().await.map_err(|_| {
            BladeApiError::new(StatusCode::SERVICE_UNAVAILABLE, IMPORT_SERVICE_ID, 5)
        })?;

    let rows: Vec<(Uuid, Uuid, Option<Uuid>, String, i32, String, i64)> = cv::character_versions
        .filter(cv::user_id.eq(user_id))
        .select((
            cv::id,
            cv::character_id,
            cv::source_alt_uuid,
            cv::name,
            cv::level,
            cv::reason,
            cv::saved_at,
        ))
        .order(cv::saved_at.desc())
        .limit(100)
        .load(&mut conn)
        .await
        .unwrap_or_default();

    Ok(Json(CharacterVersionsResponse {
        versions: rows
            .into_iter()
            .map(
                |(id, character_id, source_alt_uuid, name, level, reason, saved_at)| {
                    CharacterVersionSummary {
                        id,
                        character_id,
                        source_alt_uuid,
                        name,
                        level,
                        reason,
                        saved_at,
                    }
                },
            )
            .collect(),
    }))
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreVersionResponse {
    pub restored: Uuid,
    pub character_id: Uuid,
    /// The snapshot taken of what was live before this restore, so the restore
    /// is itself undoable.
    pub replaced_saved_as: Option<Uuid>,
}

/// `POST /…/dev/v1/character-versions/{id}/restore` — put a kept version back.
///
/// Writes the stored blobs over the user's live character row, having first
/// snapshotted what was there. A restore that cannot be undone would repeat the
/// mistake this whole table exists to fix.
#[post("/blades.bgs.services/api/dev/v1/character-versions/{version_id}/restore")]
pub async fn restore_character_version(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
) -> Result<Json<RestoreVersionResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let version_id = path.into_inner();

    let mut conn =
        app_state.db_pool.get().await.map_err(|_| {
            BladeApiError::new(StatusCode::SERVICE_UNAVAILABLE, IMPORT_SERVICE_ID, 5)
        })?;

    conn.transaction(move |mut conn| {
        async move { apply_restore(&mut conn, version_id).await }.scope_boxed()
    })
    .await
    .map(Json)
}

/// The restore itself, separated from the handler so it can be tested against a
/// real database without an HTTP stack.
///
/// Caller supplies the transaction: a restore that snapshotted and then failed
/// to write would leave a version nobody asked for.
pub(crate) async fn apply_restore(
    conn: &mut diesel_async::AsyncPgConnection,
    version_id: Uuid,
) -> Result<RestoreVersionResponse, BladeApiError> {
    use crate::schema::character_versions::dsl as cv;
    use crate::schema::characters::dsl as ch;

    let (
        user_id,
        source_alt_uuid,
        mut character,
        data,
        inventory,
        wallet,
        town,
        mut server_state,
        saved_at,
    ): (
        Uuid,
        Option<Uuid>,
        serde_json::Value,
        serde_json::Value,
        serde_json::Value,
        serde_json::Value,
        Option<serde_json::Value>,
        serde_json::Value,
        i64,
    ) = cv::character_versions
        .filter(cv::id.eq(version_id))
        .select((
            cv::user_id,
            cv::source_alt_uuid,
            cv::character,
            cv::data,
            cv::inventory,
            cv::wallet,
            cv::town,
            cv::server_state,
            cv::saved_at,
        ))
        .first(conn)
        .await
        .map_err(|_| BladeApiError::new(StatusCode::NOT_FOUND, IMPORT_SERVICE_ID, 6))?;

    let (character_id, live_alt): (Uuid, Option<Uuid>) = ch::characters
        .filter(ch::user_id.eq(user_id))
        .select((ch::id, ch::source_alt_uuid))
        .for_update()
        .first(conn)
        .await
        .map_err(|_| BladeApiError::new(StatusCode::CONFLICT, IMPORT_SERVICE_ID, 7))?;
    // A version of an alt locked to a developer's device would put it live twice.
    crate::dev_alt_lock::refuse_if_alt_locked(conn, user_id, source_alt_uuid).await?;

    // A version that kept its quests brings them back, and the state being
    // replaced keeps its own. A version from before quests were kept leaves the
    // quest table exactly as it was — it has nothing to put in their place.
    let parked = take_parked_quests(&mut server_state);
    // Event rows follow the quest rows' rule for whether the live ones are
    // parked at all (see `take_parked_events` for a version without them).
    let parked_events = take_parked_events(&mut server_state);
    let parked_rows = take_parked_alt_rows(&mut server_state);
    // The live guild membership and ledgers are set aside only when there is
    // something to put in their place, or the version is of another alt. An
    // undo of the same alt from a version older than this change (the
    // RonnieRaider path) must not throw the character out of its guild or make a
    // Free for All window payable twice.
    let park_alt_rows = parked_rows.any() || import_is_another_alt(live_alt, source_alt_uuid);

    // Undoable, for the same reason the table exists at all.
    let replaced_saved_as = snapshot_character_parking(
        conn,
        character_id,
        user_id,
        source_alt_uuid,
        "restore",
        parked.is_some(),
        park_alt_rows,
    )
    .await
    .map_err(|_| BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 8))?;

    // A version kept before levels past 100 were released carries XP that was
    // banked at the release (#425); it comes back banked, never spendable.
    crate::xp_bank::bank_on_write(
        conn,
        crate::xp_bank::BankOwner::new(character_id, user_id, source_alt_uuid.or(live_alt)),
        &mut character,
        "restore",
        Some(saved_at),
    )
    .await
    .map_err(|_| BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 8))?;

    diesel::update(ch::characters.filter(ch::id.eq(character_id)))
        .set((
            ch::character.eq(character),
            ch::data.eq(data),
            ch::inventory.eq(inventory),
            ch::wallet.eq(wallet),
            ch::town.eq(town),
            ch::server_state.eq(server_state),
            // The row now holds the version's alt. Left on the old label, the
            // live alt would be wrong for every per-alt check (season awards,
            // the next snapshot's filing). A version with no alt keeps the label.
            ch::source_alt_uuid.eq(source_alt_uuid.or(live_alt)),
        ))
        .execute(conn)
        .await
        .map_err(|_| BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 8))?;
    if let Some(parked) = parked {
        unpark_quests(conn, character_id, parked)
            .await
            .map_err(|_| {
                BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 8)
            })?;
        unpark_events(conn, character_id, parked_events)
            .await
            .map_err(|_| {
                BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 8)
            })?;
    }
    if park_alt_rows {
        unpark_alt_rows(conn, character_id, user_id, parked_rows)
            .await
            .map_err(|_| {
                BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 8)
            })?;
    }

    log::info!(
        "[versions] restored version {version_id} onto character {character_id} \
         (user {user_id}); previous state kept as {replaced_saved_as:?}"
    );
    Ok(RestoreVersionResponse {
        restored: version_id,
        character_id,
        replaced_saved_as: Some(replaced_saved_as),
    })
}

// ---------------------------------------------------------------------------
// Alt selection: switching which character a device plays.
//
// The owner's ask: "if a user switches to another alt, we store a new version
// of the alt they are leaving, so when they go back, it will be the most
// modern version of it — and they may have different alts on different phones."
//
// HOW IT WORKS. There is one live `characters` row per user, enforced by
// `uq_characters_user_id`. A switch is therefore a SWAP of that row: snapshot
// what is live (labelled with its own alt), then write the newest kept version
// of the requested alt over it. Both halves are in one transaction, so a switch
// either happens completely or not at all — a half-swap would be a character
// made of two alts.
//
// WHAT IT IS NOT. Two phones cannot play two different alts at the same time.
// They share the one row, so the second to switch wins and the first is left on
// a character it no longer holds. `device_bindings.active_alt_uuid` records
// each device's choice so the disagreement is visible rather than silent, and
// `/alts` reports it. Making it genuinely concurrent means dropping the unique
// constraint and giving each of the 27 `characters::user_id` lookups a
// character id — a much larger change, deliberately not bundled in here.
// ---------------------------------------------------------------------------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AltSummary {
    pub alt_uuid: Uuid,
    /// Name and level of the NEWEST kept version of this alt — what you would
    /// get back by switching to it.
    pub name: String,
    pub level: i32,
    pub versions: i64,
    pub newest_saved_at: i64,
    /// True for the alt currently in the live character row.
    pub live: bool,
    /// The device this alt is locked to (`crate::dev_alt_lock`), if any. A
    /// locked alt cannot be switched to; unlock it first.
    pub locked_to_device: Option<String>,
    /// Pre-release XP held in the bank for this alt (#425). Absent when none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub banked_xp: Option<i64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AltsResponse {
    pub live_alt_uuid: Option<Uuid>,
    pub alts: Vec<AltSummary>,
    /// Which alt each of this user's devices last chose. More than one distinct
    /// value here means two phones disagree, which is the limit described above.
    pub devices: Vec<DeviceAlt>,
}

pub use crate::dev_alt_lock::DeviceAlt;

#[derive(diesel::QueryableByName)]
struct AltRow {
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    alt_uuid: Uuid,
    #[diesel(sql_type = diesel::sql_types::Text)]
    name: String,
    #[diesel(sql_type = diesel::sql_types::Integer)]
    level: i32,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    versions: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    newest_saved_at: i64,
}

/// One row per alt, carrying the newest version's name and level.
///
/// `DISTINCT ON` rather than a group-by plus a join back: the picker wants the
/// newest version's label, and grouping would give it the max of each column
/// independently — a name from one save and a level from another.
const ALTS_SQL: &str = r#"
SELECT DISTINCT ON (source_alt_uuid)
       source_alt_uuid AS alt_uuid,
       name,
       level,
       count(*)    OVER (PARTITION BY source_alt_uuid) AS versions,
       max(saved_at) OVER (PARTITION BY source_alt_uuid) AS newest_saved_at
  FROM character_versions
 WHERE user_id = $1 AND source_alt_uuid IS NOT NULL
 ORDER BY source_alt_uuid, saved_at DESC
"#;

/// `GET /…/dev/v1/characters/alts?userId=` — what this user can switch between.
#[get("/blades.bgs.services/api/dev/v1/characters/alts")]
pub async fn list_alts(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    query: web::Query<std::collections::HashMap<String, String>>,
) -> Result<Json<AltsResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let user_id = query
        .get("userId")
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(|| BladeApiError::new(StatusCode::BAD_REQUEST, IMPORT_SERVICE_ID, 4))?;

    let mut conn =
        app_state.db_pool.get().await.map_err(|_| {
            BladeApiError::new(StatusCode::SERVICE_UNAVAILABLE, IMPORT_SERVICE_ID, 5)
        })?;

    use crate::schema::characters::dsl as ch;

    let live_alt_uuid: Option<Uuid> = ch::characters
        .filter(ch::user_id.eq(user_id))
        .select(ch::source_alt_uuid)
        .first(&mut conn)
        .await
        .optional()?
        .flatten();

    let rows: Vec<AltRow> = diesel::sql_query(ALTS_SQL)
        .bind::<diesel::sql_types::Uuid, _>(user_id)
        .get_results(&mut conn)
        .await
        .unwrap_or_default();

    let banked = crate::xp_bank::banked_by_alt(&mut conn, user_id)
        .await
        .unwrap_or_default();

    // The user's devices, including the ones locked to one of its alts.
    let devices = crate::dev_alt_lock::devices_with_locks(&mut conn, user_id)
        .await
        .unwrap_or_default();

    Ok(Json(AltsResponse {
        live_alt_uuid,
        alts: rows
            .into_iter()
            .map(|r| AltSummary {
                live: Some(r.alt_uuid) == live_alt_uuid,
                locked_to_device: devices
                    .iter()
                    .find(|d| d.locked_alt_uuid == Some(r.alt_uuid))
                    .map(|d| d.device_id.clone()),
                banked_xp: banked.get(&r.alt_uuid).copied(),
                alt_uuid: r.alt_uuid,
                name: r.name,
                level: r.level,
                versions: r.versions,
                newest_saved_at: r.newest_saved_at,
            })
            .collect(),
        devices,
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwitchAltRequest {
    pub user_id: Uuid,
    /// The alt to switch TO. Must already have a kept version.
    pub alt_uuid: Uuid,
    /// The phone making the choice, so it can be remembered per device.
    #[serde(default)]
    pub device_id: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SwitchAltResponse {
    pub character_id: Uuid,
    pub now_playing: Uuid,
    pub was_playing: Option<Uuid>,
    /// The version the outgoing character was kept as, so the switch is
    /// reversible by switching back.
    pub left_behind_saved_as: Option<Uuid>,
    /// The version restored onto the live row. `None` when nothing moved.
    pub restored_from: Option<Uuid>,
    /// True when the device was already on this alt and nothing was swapped.
    pub noop: bool,
}

/// `POST /…/dev/v1/characters/switch-alt` — play a different alt on this device.
///
/// Explicit rather than inferred from traffic. An implicit swap keyed off
/// whatever alt a request seemed to be for would thrash the single live row
/// between two phones, snapshotting on every flip; a player choosing an alt is
/// a decision, and it should take one call.
#[post("/blades.bgs.services/api/dev/v1/characters/switch-alt")]
pub async fn switch_alt(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    body: web::Json<SwitchAltRequest>,
) -> Result<Json<SwitchAltResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let body = body.into_inner();

    let mut conn =
        app_state.db_pool.get().await.map_err(|_| {
            BladeApiError::new(StatusCode::SERVICE_UNAVAILABLE, IMPORT_SERVICE_ID, 5)
        })?;

    let user_id = body.user_id;
    let out = conn
        .transaction(move |mut conn| {
            async move { apply_switch_alt(&mut conn, &body).await }.scope_boxed()
        })
        .await?;
    // After the commit, never before: a client that reloads must find the new
    // alt on the row. A no-op moved nothing, so a running game is not disturbed.
    if !out.noop {
        crate::session::release_account_after_alt_switch(
            &app_state.session_store,
            &app_state.db_pool,
            user_id,
        )
        .await;
    }
    Ok(Json(out))
}

/// The swap itself, separated from the handler so it can be tested against a
/// real database without an HTTP stack. Caller supplies the transaction.
pub(crate) async fn apply_switch_alt(
    conn: &mut diesel_async::AsyncPgConnection,
    body: &SwitchAltRequest,
) -> Result<SwitchAltResponse, BladeApiError> {
    use crate::schema::character_versions::dsl as cv;
    use crate::schema::characters::dsl as ch;
    use crate::schema::device_bindings::dsl as db;

    // Lock the live row first: the whole operation is a read-modify-write of
    // this one row, and two phones switching at once must queue, not interleave.
    let (character_id, was_playing): (Uuid, Option<Uuid>) = ch::characters
        .filter(ch::user_id.eq(body.user_id))
        .select((ch::id, ch::source_alt_uuid))
        .for_update()
        .first(conn)
        .await
        .map_err(|_| BladeApiError::new(StatusCode::CONFLICT, IMPORT_SERVICE_ID, 7))?;

    // Locked to a developer's device: the alt is live on its child account.
    crate::dev_alt_lock::refuse_if_alt_locked(conn, body.user_id, Some(body.alt_uuid)).await?;

    if was_playing == Some(body.alt_uuid) {
        // Already there. Record the device's choice and change nothing else —
        // snapshotting here would add a version per button press.
        //
        // Deliberately a SUCCESS, not a conflict: an error rolls the
        // transaction back, which would throw away the device row we just
        // wrote. "You are already playing this" is also not a failure from the
        // caller's side; `noop` says so without making them parse an error.
        remember_device_alt(conn, body).await?;
        return Ok(SwitchAltResponse {
            character_id,
            now_playing: body.alt_uuid,
            was_playing,
            left_behind_saved_as: None,
            restored_from: None,
            noop: true,
        });
    }

    // The newest kept version of the alt being switched TO.
    let target: (
        Uuid,
        serde_json::Value,
        serde_json::Value,
        serde_json::Value,
        serde_json::Value,
        Option<serde_json::Value>,
        serde_json::Value,
        i64,
    ) = cv::character_versions
        .filter(cv::user_id.eq(body.user_id))
        .filter(cv::source_alt_uuid.eq(body.alt_uuid))
        .select((
            cv::id,
            cv::character,
            cv::data,
            cv::inventory,
            cv::wallet,
            cv::town,
            cv::server_state,
            cv::saved_at,
        ))
        .order(cv::saved_at.desc())
        .first(conn)
        .await
        // No version of that alt is not an error in the switch — it is a
        // request to play a character this server has never been given.
        .map_err(|_| BladeApiError::new(StatusCode::NOT_FOUND, IMPORT_SERVICE_ID, 6))?;

    // KEEP WHAT WE ARE LEAVING, before anything is overwritten. This is the
    // half the owner actually asked for: going back must find the alt as it was
    // left, not as it was last transferred.
    //
    // Its quest rows go with it (see `park_quests_in_version`): they are the
    // outgoing alt's, and the alt arriving brings its own.
    let left_behind_saved_as = snapshot_character(
        conn,
        character_id,
        body.user_id,
        was_playing,
        "switch",
        true,
    )
    .await
    .map_err(|_| BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 8))?;

    let (restored_from, mut character, data, inventory, wallet, town, mut server_state, saved_at) =
        target;
    // Same rule as a restore (#425): a version kept before the release comes
    // back with its pre-release excess banked.
    crate::xp_bank::bank_on_write(
        conn,
        crate::xp_bank::BankOwner::new(character_id, body.user_id, Some(body.alt_uuid)),
        &mut character,
        "switch-alt",
        Some(saved_at),
    )
    .await
    .map_err(|_| BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 8))?;
    let parked = take_parked_quests(&mut server_state);
    let parked_events = take_parked_events(&mut server_state);
    let parked_rows = take_parked_alt_rows(&mut server_state);
    diesel::update(ch::characters.filter(ch::id.eq(character_id)))
        .set((
            ch::character.eq(character),
            ch::data.eq(data),
            ch::inventory.eq(inventory),
            ch::wallet.eq(wallet),
            ch::town.eq(town),
            ch::server_state.eq(server_state),
            ch::source_alt_uuid.eq(Some(body.alt_uuid)),
        ))
        .execute(conn)
        .await
        .map_err(|_| BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 8))?;
    if let Some(parked) = parked {
        unpark_quests(conn, character_id, parked)
            .await
            .map_err(|_| {
                BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 8)
            })?;
    }
    // Independently of the quests: the outgoing alt's event rows were parked
    // with it above, so a version without parked events arrives with none.
    unpark_events(conn, character_id, parked_events)
        .await
        .map_err(|_| BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 8))?;
    // Same rule for guild membership, donation requests and the per-character
    // ledgers: the outgoing alt took its own, the incoming one brings its own
    // or — for a version from before this — arrives with none.
    unpark_alt_rows(conn, character_id, body.user_id, parked_rows)
        .await
        .map_err(|_| BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 8))?;

    remember_device_alt(conn, body).await?;

    log::info!(
        "[versions] user {} switched character {character_id} from alt {was_playing:?} to {} \
         (kept the old one as {left_behind_saved_as}, restored from {restored_from})",
        body.user_id,
        body.alt_uuid,
    );

    // Two phones on different alts is the documented limit, so say it in the
    // log when it actually happens rather than leaving it to be discovered.
    let disagreeing: i64 = db::device_bindings
        .filter(db::user_id.eq(body.user_id))
        .filter(db::active_alt_uuid.is_not_null())
        .filter(db::active_alt_uuid.ne(body.alt_uuid))
        .count()
        .get_result(conn)
        .await
        .unwrap_or(0);
    if disagreeing > 0 {
        log::warn!(
            "[versions] user {} has {disagreeing} other device(s) still set to a different alt — \
             they share one live character row, so those devices are now on {}",
            body.user_id,
            body.alt_uuid,
        );
    }

    Ok(SwitchAltResponse {
        character_id,
        now_playing: body.alt_uuid,
        was_playing,
        left_behind_saved_as: Some(left_behind_saved_as),
        restored_from: Some(restored_from),
        noop: false,
    })
}

/// Remember which alt this phone chose. Only ever narrows to the calling
/// device: a switch made on one phone must not rewrite another phone's row.
async fn remember_device_alt(
    conn: &mut diesel_async::AsyncPgConnection,
    body: &SwitchAltRequest,
) -> Result<(), BladeApiError> {
    use crate::schema::device_bindings::dsl as db;
    let Some(device_id) = body.device_id.as_ref() else {
        return Ok(());
    };
    diesel::update(
        db::device_bindings
            .filter(db::device_id.eq(device_id))
            .filter(db::user_id.eq(body.user_id)),
    )
    .set(db::active_alt_uuid.eq(Some(body.alt_uuid)))
    .execute(conn)
    .await
    .map_err(|_| BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 8))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// A brand-new level-1 alt, started from the website (/play).
//
// Players asked to play from level 1 with the character saved to their account
// (reports #273, #285, #298). The server already mints a fresh level-1
// character for a device it does not recognise, but that one belongs to a
// throwaway account: it is lost on reinstall and set aside on the next account
// link. This puts the SAME fresh character (`character::fresh_character`) on the
// player's own account, as an alt like any other: the character it replaces is
// kept as a version under its own alt, and going back is a `switch-alt`.
// ---------------------------------------------------------------------------

/// The live row is already this alt — switch to it, do not restart it.
const NEW_ALT_ALREADY_LIVE: u64 = 90;
/// This alt already has kept versions — it exists, so `switch-alt` to it.
const NEW_ALT_EXISTS: u64 = 91;
/// The live character carries no alt id and the caller named none to keep it
/// under. Keeping it under NO alt makes it unreachable by `switch-alt`: its own
/// button on /play would 404 and fall through to re-importing its capture over
/// it, which throws away everything it earned here. Refuse instead. (517 of 533
/// live rows had no alt id when this was written.)
const NEW_ALT_OUTGOING_UNKNOWN: u64 = 92;
/// `outgoingAltUuid` names the new alt itself — the misfiling
/// `SNAPSHOT_CHARACTER_SQL` exists to prevent.
const NEW_ALT_OUTGOING_IS_NEW: u64 = 93;
/// The account already holds `MAX_ALTS_PER_USER` alts (#318).
const NEW_ALT_LIMIT_REACHED: u64 = 94;
/// An import flagged `newAlt` that does not say which alt it is.
const NEW_ALT_NEEDS_ALT: u64 = 95;

/// The most alts one account may hold before starting another is refused (#318).
///
/// The owner's call (2026-10-10) is that players may start as many level-1 and
/// level-48 characters as they like. Each one is a full character row in
/// `character_versions` every time it is left, and each starts with an empty
/// gift-claim history, so "as many as they like" is bounded here rather than
/// left open to a script pressing the button. Counts every alt the account
/// holds — captured mains included — and applies only when STARTING one: an
/// import of a player's own capture and a switch between existing alts are
/// never refused by it. Production's largest account held 3 when this was set.
pub const MAX_ALTS_PER_USER: usize = 10;

/// Refuse a request to START an alt that is not new, or that the account has no
/// room for. Shared by `new-alt` (level 1) and an import flagged `newAlt` (the
/// level-48 starter clones) so the two creation paths cannot drift apart.
///
/// `live_alt` is the live row's own alt: `None` when there is no live row,
/// `Some(None)` for a row with no alt id.
async fn refuse_unless_new_alt(
    conn: &mut diesel_async::AsyncPgConnection,
    user_id: Uuid,
    live_alt: Option<Option<Uuid>>,
    alt_uuid: Uuid,
    outgoing_alt_uuid: Option<Uuid>,
) -> Result<(), BladeApiError> {
    use crate::schema::character_versions::dsl as cv;

    let refuse = |status, code| Err(BladeApiError::new(status, IMPORT_SERVICE_ID, code));
    if outgoing_alt_uuid == Some(alt_uuid) {
        return refuse(StatusCode::BAD_REQUEST, NEW_ALT_OUTGOING_IS_NEW);
    }
    if live_alt == Some(None) && outgoing_alt_uuid.is_none() {
        return refuse(StatusCode::CONFLICT, NEW_ALT_OUTGOING_UNKNOWN);
    }
    if live_alt == Some(Some(alt_uuid)) {
        return refuse(StatusCode::CONFLICT, NEW_ALT_ALREADY_LIVE);
    }
    let mut alts: Vec<Uuid> = cv::character_versions
        .filter(cv::user_id.eq(user_id))
        .filter(cv::source_alt_uuid.is_not_null())
        .select(cv::source_alt_uuid)
        .distinct()
        .load::<Option<Uuid>>(conn)
        .await?
        .into_iter()
        .flatten()
        .collect();
    if alts.contains(&alt_uuid) {
        return refuse(StatusCode::CONFLICT, NEW_ALT_EXISTS);
    }
    // The live character is an alt too, kept under its own id or — with none —
    // under the hint it is about to be filed under.
    if let Some(live) = live_alt.and_then(|a| a.or(outgoing_alt_uuid)) {
        if !alts.contains(&live) {
            alts.push(live);
        }
    }
    if alts.len() >= MAX_ALTS_PER_USER {
        return refuse(StatusCode::CONFLICT, NEW_ALT_LIMIT_REACHED);
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewAltRequest {
    pub user_id: Uuid,
    /// The identity the new character is an alt OF. Must be new to this user:
    /// "new" never overwrites an alt that has history.
    pub alt_uuid: Uuid,
    /// Display name; blank or absent falls back to the server's starter name.
    #[serde(default)]
    pub name: Option<String>,
    /// The game's 4-digit name discriminator. Absent keeps the default.
    #[serde(default)]
    pub tag_id: Option<String>,
    /// `data.customization` (race, sex, face). Absent or empty gets the same
    /// default look a server-provisioned starter gets.
    #[serde(default)]
    pub customization: Option<Value>,
    /// What to file the OUTGOING character under when its row carries no alt of
    /// its own (rows from before alt tracking, and starter clones). Never used
    /// when the row knows its alt. Never the new alt: that is the misfiling
    /// `SNAPSHOT_CHARACTER_SQL` warns about.
    #[serde(default)]
    pub outgoing_alt_uuid: Option<Uuid>,
    #[serde(default)]
    pub device_id: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NewAltResponse {
    pub character_id: Uuid,
    pub now_playing: Uuid,
    pub was_playing: Option<Uuid>,
    /// The version the character it replaced was kept as.
    pub left_behind_saved_as: Option<Uuid>,
    /// True when the account had no character row at all.
    pub created: bool,
    pub name: String,
    pub level: i32,
}

/// `POST /…/dev/v1/characters/new-alt` — start a fresh level-1 alt and make it
/// the live character.
#[post("/blades.bgs.services/api/dev/v1/characters/new-alt")]
pub async fn new_alt(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    body: web::Json<NewAltRequest>,
) -> Result<Json<NewAltResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let mut body = body.into_inner();
    // A name the caller supplies is held to the game's rule, like a rename;
    // blank still means the starter name.
    body.name = new_alt_requested_name(body.name.as_deref())
        .map_err(|_| BladeApiError::new(StatusCode::BAD_REQUEST, IMPORT_SERVICE_ID, 26))?;
    let appearance_cost = app_state.appearance_change_cost.clone();

    let mut conn =
        app_state.db_pool.get().await.map_err(|_| {
            BladeApiError::new(StatusCode::SERVICE_UNAVAILABLE, IMPORT_SERVICE_ID, 5)
        })?;

    conn.transaction(move |mut conn| {
        async move { apply_new_alt(&mut conn, &body, &appearance_cost).await }.scope_boxed()
    })
    .await
    .map(Json)
}

/// The caller's name for a new alt, normalised and checked against the game's
/// rule; `None` when blank or absent (the starter name applies).
fn new_alt_requested_name(name: Option<&str>) -> Result<Option<String>, ()> {
    match name.map(str::trim) {
        None | Some("") => Ok(None),
        Some(n) => normalise_current_character_name(n).map(Some),
    }
}

/// The display name a new alt gets: the caller's, trimmed and bounded, or the
/// server's starter name.
fn new_alt_name(name: Option<&str>) -> String {
    let trimmed = name.map(str::trim).unwrap_or("");
    if trimmed.is_empty() {
        crate::character::STARTER_NAME.to_string()
    } else {
        trimmed.chars().take(64).collect()
    }
}

/// The work of [`new_alt`], separated so it can be tested against a real
/// database without an HTTP stack. Caller supplies the transaction: a snapshot
/// without the write it protected, or a write without its snapshot, must not be
/// possible.
async fn apply_new_alt(
    conn: &mut diesel_async::AsyncPgConnection,
    body: &NewAltRequest,
    appearance_cost: &Value,
) -> Result<NewAltResponse, BladeApiError> {
    use crate::schema::characters::dsl as ch;

    let internal = |_| BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 8);

    // A user row first: an account with no character has none until its first
    // import, and characters.user_id is a foreign key to it.
    let existing_user: i64 = users::table
        .filter(users::id.eq(body.user_id))
        .count()
        .get_result(conn)
        .await?;
    if existing_user == 0 {
        insert_into(users::table)
            .values(UserDBEntry {
                id: body.user_id,
                secret_id: Uuid::new_v4(),
                data: JsonDbWrapper(UserAccount::new_random()),
            })
            .execute(conn)
            .await?;
    }

    // Lock the live row: this is the same read-modify-write `switch-alt` does.
    let live: Option<(Uuid, Option<Uuid>)> = ch::characters
        .filter(ch::user_id.eq(body.user_id))
        .select((ch::id, ch::source_alt_uuid))
        .for_update()
        .first(conn)
        .await
        .optional()?;

    refuse_unless_new_alt(
        conn,
        body.user_id,
        live.map(|(_, alt)| alt),
        body.alt_uuid,
        body.outgoing_alt_uuid,
    )
    .await?;

    // One name, one character: the placeholder becomes a generated name, a
    // taken one gets the lowest free number.
    let name = crate::character_names::settle_name(
        conn,
        body.user_id,
        body.alt_uuid,
        &new_alt_name(body.name.as_deref()),
    )
    .await?;
    let mut customization = body
        .customization
        .clone()
        .filter(Value::is_object)
        .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
    crate::character_names::set_customization_name(&mut customization, &name);
    let crate::character::FreshCharacter {
        mut character,
        data,
        inventory,
        wallet,
    } = crate::character::fresh_character(appearance_cost, name, customization);
    if let Some(tag) = body
        .tag_id
        .as_deref()
        .filter(|t| t.len() == 4 && t.chars().all(|c| c.is_ascii_digit()))
    {
        character.tag_id = tag.to_string();
    }
    let level = character.level as i32;
    let name = character.name.clone();

    let (character_id, was_playing, left_behind_saved_as, created) = match live {
        Some((character_id, was_playing)) => {
            // KEEP WHAT WE ARE LEAVING, filed under its own alt, with its quests.
            let saved = snapshot_character(
                conn,
                character_id,
                body.user_id,
                body.outgoing_alt_uuid,
                "new-alt",
                true,
            )
            .await
            .map_err(internal)?;
            // Everything that belongs to the character is replaced, not merged:
            // a fresh character has no town of its own (get_town serves the
            // level-0 default) and no server-side history — gift claims, craft
            // jobs, abyss run and the rest start empty, as they do for one the
            // server provisions itself.
            diesel::update(ch::characters.filter(ch::id.eq(character_id)))
                .set((
                    ch::character.eq(JsonDbWrapper(character)),
                    ch::data.eq(JsonDbWrapper(data)),
                    ch::inventory.eq(JsonDbWrapper(inventory)),
                    ch::wallet.eq(JsonDbWrapper(wallet)),
                    ch::town.eq(None::<Value>),
                    ch::server_state.eq(JsonDbWrapper(ServerState::default())),
                    ch::source_alt_uuid.eq(Some(body.alt_uuid)),
                ))
                .execute(conn)
                .await
                .map_err(internal)?;
            (character_id, was_playing, Some(saved), false)
        }
        None => {
            let character_id = Uuid::new_v4();
            insert_into(characters::table)
                .values(CharacterDbEntry {
                    id: character_id,
                    user_id: body.user_id,
                    character: JsonDbWrapper(character),
                    data: JsonDbWrapper(data),
                    wallet: JsonDbWrapper(wallet),
                    inventory: JsonDbWrapper(inventory),
                    town: None,
                })
                .execute(conn)
                .await?;
            diesel::update(ch::characters.filter(ch::id.eq(character_id)))
                .set(ch::source_alt_uuid.eq(Some(body.alt_uuid)))
                .execute(conn)
                .await?;
            (character_id, None, None, true)
        }
    };

    // The creation allowance is already in the wallet; the ledger only records
    // it. In a savepoint, so a ledger problem cannot abort the creation.
    if let Some((currency, amount)) = crate::character_data::parse_appearance_cost(appearance_cost)
    {
        let _ = conn
            .transaction::<_, diesel::result::Error, _>(|c| {
                async move {
                    crate::character::record_creation_allowance(
                        c,
                        character_id,
                        currency,
                        amount,
                        "new-alt",
                    )
                    .await
                }
                .scope_boxed()
            })
            .await;
    }

    remember_device_alt(
        conn,
        &SwitchAltRequest {
            user_id: body.user_id,
            alt_uuid: body.alt_uuid,
            device_id: body.device_id.clone(),
        },
    )
    .await?;

    log::info!(
        "[versions] user {} started a new level-1 alt {} on character {character_id} \
         (left {was_playing:?}, kept as {left_behind_saved_as:?})",
        body.user_id,
        body.alt_uuid,
    );

    Ok(NewAltResponse {
        character_id,
        now_playing: body.alt_uuid,
        was_playing,
        left_behind_saved_as,
        created,
        name,
        level,
    })
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use actix_web::{App, http::StatusCode as S, test as atest, web as aweb};

    #[test]
    fn dev_token_eq_accepts_only_the_exact_token() {
        assert!(dev_token_eq("s3cret-token", "s3cret-token"));
        assert!(!dev_token_eq("s3cret-tokeN", "s3cret-token"));
        assert!(!dev_token_eq("s3cret", "s3cret-token"));
        assert!(!dev_token_eq("", "s3cret-token"));
        assert!(!dev_token_eq("s3cret-token-and-more", "s3cret-token"));
    }

    async fn echo_import(body: ImportJson<Value>) -> HttpResponse {
        HttpResponse::Ok().body(body.into_inner().to_string().len().to_string())
    }

    async fn echo_default(body: aweb::Json<Value>) -> HttpResponse {
        HttpResponse::Ok().body(body.into_inner().to_string().len().to_string())
    }

    fn big_json(bytes: usize) -> String {
        format!("{{\"pad\":\"{}\"}}", "x".repeat(bytes))
    }

    /// The failing case first: a 3 MiB body (the size of a real transfer) is
    /// refused by the app-wide limit but accepted by the import extractor.
    #[actix_web::test]
    async fn import_extractor_takes_a_body_the_default_limit_refuses() {
        let app = atest::init_service(
            App::new()
                .app_data(aweb::JsonConfig::default().limit(crate::DEFAULT_JSON_LIMIT))
                .route("/import", aweb::post().to(echo_import))
                .route("/other", aweb::post().to(echo_default)),
        )
        .await;
        let body = big_json(3 * 1024 * 1024);
        for (path, want) in [("/other", S::PAYLOAD_TOO_LARGE), ("/import", S::OK)] {
            let req = atest::TestRequest::post()
                .uri(path)
                .insert_header(("content-type", "application/json"))
                .set_payload(body.clone())
                .to_request();
            let res = atest::call_service(&app, req).await;
            assert_eq!(res.status(), want, "{path}");
        }
        // And the import route still has a ceiling.
        let req = atest::TestRequest::post()
            .uri("/import")
            .insert_header(("content-type", "application/json"))
            .set_payload(big_json(IMPORT_JSON_LIMIT + 1))
            .to_request();
        assert_eq!(
            atest::call_service(&app, req).await.status(),
            S::PAYLOAD_TOO_LARGE
        );
    }
}
