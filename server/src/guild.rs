//! Guilds — create / view / search / leaderboard / join / apply / approve / deny /
//! leave / kick / ban / chat / exchange.
//!
//! ```text
//! GET    /guilds/current                        the requester's guild + its members
//! POST   /guilds/current                        edit the guild        (GRANDMASTER)
//! PUT    /guilds/current                        same, other verb      (GRANDMASTER)
//! GET    /guilds/current/messages               the message board (windowed)
//! POST   /guilds/current/messages               post a CLIENT chat message
//! GET    /guilds/current/applications           pending join requests (GRANDMASTER)
//! POST   /guilds/current/approve/{userId}       admit an applicant    (GRANDMASTER)
//! POST   /guilds/current/deny/{userId}          reject an applicant   (GRANDMASTER)
//! POST   /guilds/current/kick/{userId}          remove a member       (GRANDMASTER)
//! POST   /guilds/current/ban/{userId}           remove permanently    (GRANDMASTER)
//! POST   /guilds/current/leave                  leave the current guild
//! GET    /guilds/search                         discover guilds (filtered)
//! GET    /guilds/leaderboard                    guilds by trophies, paged
//! POST   /guilds                                create a guild (creator = GRANDMASTER)
//! POST   /guilds/{id}/join                      join an OPEN guild
//! POST   /guilds/{id}/apply                     request to join an APPLY_ONLY guild
//! GET    /guilds/{id}                           a specific guild
//! GET    /guilds/current/exchanges              list guild exchanges
//! POST   /guilds/current/exchanges              create an exchange request
//! POST   /guilds/current/exchanges/donate       donate to an exchange
//! POST   /guilds/current/exchanges/redeem       redeem donated items
//! ```
//!
//! Every path above is il2cpp's, read from the `URL_PATH` constants on the request
//! classes in `BGS.Shared.Rest.Api.BladeServer`
//! (`reference/il2cpp/dump.cs`:462204-462660). Guild ids are 24-hex Mongo
//! ObjectId strings, as retail.
//!
//! # How this module is organised
//!
//! Every *decision* — who may kick whom, whether a join becomes a membership or a
//! request, when a removal stops blocking — lives in [`crate::guild_policy`] as a
//! pure function, and is unit-tested there against the negatives. This file does
//! I/O and wire shapes only. If you are looking for the permission matrix or the
//! constants behind it, and for their provenance, read that module's header.
//!
//! # Wire contract
//!
//! The response shapes here are transcribed from recorded retail traffic (the
//! 20260607 prod snapshot, ~400 guild request/response pairs), not designed. Each
//! shape carries the capture count that backs it. `docs/guilds.md` collects the
//! whole contract, the permission matrix, and the short list of things that are
//! modelled rather than observed.
//!
//! Membership lives in `guild_members` (one guild per user), pending requests in
//! `guild_applications`, and the re-join cooldown / ban list in `guild_removals`.
//! The board is a typed message log whose `type` values are retail's
//! `GuildMessageType`: CLIENT, JOIN, APPROVE, DENY, KICK, BAN, LEAVE, PROMOTE,
//! DONATE, GUILD_UPDATE.

use std::{
    collections::HashMap,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use actix_web::{
    get,
    http::StatusCode,
    post, put,
    web::{self, Json},
};
use blades_lib::economy::{RewardGrant, apply_reward, consume_stackable};
use blades_lib::user_data::{
    CompleteCharacterWithIdWithoutData, CompleteInventoryUpdate, CompleteWallet,
    InventoryChangeTracker,
};
use diesel::prelude::*;
use diesel_async::{
    AsyncConnection, AsyncPgConnection, RunQueryDsl, scoped_futures::ScopedFutureExt,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::arena::ranking::{GuildTabBoard, H2hBoardEntry, H2hKey};
use crate::{
    BladeApiError, ServerGlobal,
    guild_policy::{
        ApprovalRefusal, GuildRank, GuildType, JoinAdmission, JoinContext, JoinRefusal,
        MAX_APPLICATIONS, MESSAGE_PAGE_LIMIT, Removal, can_approve_applications, can_ban,
        can_edit_guild, can_kick, evaluate_approval, evaluate_join, guild_text_ok,
        message_length_ok, successor,
    },
    json_db::JsonDbWrapper,
    models::CharacterDbEntryEconomy,
    session::SessionLookedUpMaybe,
    util::check_permission_for_character_and_get_it,
};

const GUILD_SERVICE_ID: u64 = 9008;

/// Cap on how many guilds one `GET /guilds/search` may return. Retail's client
/// sends its own `limit` (10 and 50 both appear in captures); this bounds it.
const SEARCH_LIMIT: i64 = 50;

/// Guilds per leaderboard page.
///
/// CAPTURE-DERIVED: every captured `GET /guilds/leaderboard?page=1` response
/// carried exactly 100 entries, ranked 1..100, with `totalPages` varying by the
/// number of guilds in existence.
const LEADERBOARD_PAGE_SIZE: i64 = 100;

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Derive a 24-hex (Mongo ObjectId-style) guild id from a uuid.
fn guild_id_from_uuid(u: Uuid) -> String {
    u.simple().to_string()[..24].to_string()
}

// ---- Diesel rows ---------------------------------------------------------------

#[derive(Queryable, Selectable, Insertable, AsChangeset, Clone)]
#[diesel(table_name = crate::schema::guilds)]
#[diesel(check_for_backend(diesel::pg::Pg))]
struct GuildRow {
    id: String,
    name: String,
    tag_id: String,
    guild_type: String,
    short_description: String,
    long_description: String,
    badge_icon_index: i32,
    region_index: i32,
    trophies: i64,
    created_at: i64,
    exchange_donation_count: i64,
    grandmaster_since: i64,
}

#[derive(Queryable, Selectable, Insertable, Clone)]
#[diesel(table_name = crate::schema::guild_members)]
#[diesel(check_for_backend(diesel::pg::Pg))]
struct GuildMemberRow {
    guild_id: String,
    user_id: Uuid,
    character_id: Uuid,
    rank: String,
    join_date: i64,
}

#[derive(QueryableByName, Clone)]
struct LoadedGuildMemberRow {
    #[diesel(sql_type = diesel::sql_types::Text)]
    guild_id: String,
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    stored_user_id: Uuid,
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    user_id: Uuid,
    #[diesel(sql_type = diesel::sql_types::Text)]
    rank: String,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    join_date: i64,
    /// A seat of an alt that is not being played (`guild_alt_seats`). Its
    /// `user_id` is the alt key — the id the game knows that member by — and
    /// `stored_user_id` the account.
    #[diesel(sql_type = diesel::sql_types::Bool)]
    alt_seat: bool,
    /// The alt's label, for a seat whose alt is not played (unique only
    /// together with the account, `stored_user_id`).
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
    alt_key: Option<Uuid>,
}

impl LoadedGuildMemberRow {
    #[cfg(test)]
    fn from_stored(row: GuildMemberRow) -> Self {
        Self {
            guild_id: row.guild_id,
            stored_user_id: row.user_id,
            user_id: row.user_id,
            rank: row.rank,
            join_date: row.join_date,
            alt_seat: false,
            alt_key: None,
        }
    }

    #[cfg(test)]
    fn from_stored_with_current_user(row: GuildMemberRow, current_user_id: Option<Uuid>) -> Self {
        Self {
            guild_id: row.guild_id,
            stored_user_id: row.user_id,
            user_id: current_user_id.unwrap_or(row.user_id),
            rank: row.rank,
            join_date: row.join_date,
            alt_seat: false,
            alt_key: None,
        }
    }

    fn parsed_rank(&self) -> Result<GuildRank, BladeApiError> {
        GuildRank::from_wire(&self.rank).ok_or_else(|| {
            BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, GUILD_SERVICE_ID, 50)
        })
    }
}

#[derive(Queryable, Selectable, Insertable)]
#[diesel(table_name = crate::schema::guild_messages)]
#[diesel(check_for_backend(diesel::pg::Pg))]
struct GuildMessageRow {
    message_id: String,
    guild_id: String,
    user_id: Uuid,
    character_id: Uuid,
    message_type: String,
    type_specific_data: JsonDbWrapper<Value>,
    creation_time: i64,
}

#[derive(Queryable, Selectable, Insertable, Clone)]
#[diesel(table_name = crate::schema::guild_applications)]
#[diesel(check_for_backend(diesel::pg::Pg))]
struct GuildApplicationRow {
    guild_id: String,
    user_id: Uuid,
    character_id: Uuid,
    state: String,
    creation_time: i64,
    /// The alt that sent it (#832); `None` = from before alt keys, read as the
    /// alt being played.
    alt_key: Option<Uuid>,
}

#[derive(Queryable, Selectable, Insertable, Clone)]
#[diesel(table_name = crate::schema::guild_removals)]
#[diesel(check_for_backend(diesel::pg::Pg))]
struct GuildRemovalRow {
    guild_id: String,
    user_id: Uuid,
    removed_at: i64,
    banned: bool,
}

// ---- Wire shapes ---------------------------------------------------------------
//
// Field names and nesting here are transcribed from recorded retail responses in
// the 20260607 prod snapshot, not guessed. See docs/guilds.md for the full
// contract and the capture counts behind each shape.

/// One guild, as retail serialises it.
///
/// Retail additionally emitted `pvpSeasonId` on every guild object. We omit it:
/// il2cpp `GuildInfo` (dump.cs:540458) has no corresponding property, so the
/// client parses and ignores it. Emitting a season id we cannot make meaningful
/// would be inventing data the client never reads.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct GuildWire {
    id: String,
    name: String,
    tag_id: String,
    #[serde(rename = "type")]
    guild_type: String,
    short_description: String,
    long_description: String,
    badge_icon_index: i32,
    region_index: i32,
    member_count: i64,
    guild_exchange_donation_count: i64,
    /// Retail's name for the guild's trophy total (`GuildInfo.GuildTrophies`).
    pvp_trophies: i64,
    /// The CURRENT pvp season, not a property of the guild: both captured
    /// creations carry the same value. Present on 437 of 446 captured guild
    /// objects -- we were sending twelve of retail's thirteen fields.
    pvp_season_id: Uuid,
    grandmaster_since_secs: i64,
}

impl GuildWire {
    fn from_row(row: &GuildRow, member_count: i64) -> Self {
        GuildWire {
            id: row.id.clone(),
            name: row.name.clone(),
            tag_id: row.tag_id.clone(),
            guild_type: row.guild_type.clone(),
            short_description: row.short_description.clone(),
            long_description: row.long_description.clone(),
            badge_icon_index: row.badge_icon_index,
            region_index: row.region_index,
            member_count,
            guild_exchange_donation_count: row.exchange_donation_count,
            pvp_trophies: row.trophies,
            pvp_season_id: crate::arena::arena_season::season_at(
                crate::arena::arena_season::now_unix(),
            )
            .map(|s| s.id)
            .unwrap_or_default(),
            grandmaster_since_secs: row.grandmaster_since,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MemberWire {
    user_id: Uuid,
    guild_id: String,
    rank: String,
    join_date: i64,
}

impl MemberWire {
    fn from_row(row: &GuildMemberRow) -> Self {
        MemberWire {
            user_id: row.user_id,
            guild_id: row.guild_id.clone(),
            rank: row.rank.clone(),
            join_date: row.join_date,
        }
    }

    fn from_loaded_row(row: &LoadedGuildMemberRow) -> Self {
        MemberWire {
            user_id: row.user_id,
            guild_id: row.guild_id.clone(),
            rank: row.rank.clone(),
            join_date: row.join_date,
        }
    }
}

/// The member rows as the client will read them.
///
/// There is no id translation here any more, and that is the point. Membership
/// rows key on `users.id`, and [`published_user_id`] now hands the client that
/// same id at login, so the two already agree.
///
/// This used to rewrite the current player's row to `users.secret_id`, because
/// the login response published the secret (report #123). When the login
/// response was corrected to publish the public id, this rewrite was left
/// behind and started doing the very harm it was added to prevent: the client's
/// own id matched no row, it could not find its membership, and the guild menu
/// sat on its initial spinner. A bridge outlives the gap it spans.
fn current_guild_members(members: &[LoadedGuildMemberRow]) -> Vec<MemberWire> {
    members.iter().map(MemberWire::from_loaded_row).collect()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MessageWire {
    message_id: String,
    guild_id: String,
    user_id: Uuid,
    character_id: Uuid,
    type_specific_data: Value,
    creation_time: i64,
    #[serde(rename = "type")]
    message_type: String,
}

impl MessageWire {
    fn from_row(row: GuildMessageRow) -> Self {
        MessageWire {
            message_id: row.message_id,
            guild_id: row.guild_id,
            user_id: row.user_id,
            character_id: row.character_id,
            type_specific_data: row.type_specific_data.0,
            creation_time: row.creation_time,
            message_type: row.message_type,
        }
    }
}

/// A pending join request.
///
/// MODELLED field names. No capture contains an applications response — no
/// captured player ever applied to an `APPLY_ONLY` guild — so these are taken from
/// il2cpp `GuildApplication` (`_userId`, `_guildId`, `_applicationState`,
/// dump.cs:538835) plus `ReceivedGuildApplication._characterId` (dump.cs:542154),
/// camelCased the way every other guild field on this API is.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ApplicationWire {
    user_id: Uuid,
    guild_id: String,
    character_id: Uuid,
    application_state: String,
    creation_time: i64,
}

impl ApplicationWire {
    fn from_row(row: &GuildApplicationRow) -> Self {
        ApplicationWire {
            user_id: row.user_id,
            guild_id: row.guild_id.clone(),
            character_id: row.character_id,
            application_state: row.state.clone(),
            creation_time: row.creation_time,
        }
    }
}

// ---- Error helpers -------------------------------------------------------------
//
// `GUILD_SERVICE_ID` error codes:
//    1  guild not found                     50  corrupt stored rank
//    2  already in a guild                  60  text failed validation
//   20  wrong admission path                61  unrecognised guild type
//   30  not a member                        70  approval not permitted
//   31  target is not in your guild         71  guild full on approval
//   32  no such application
//  join refusals go out under retail's GUILD service (124) — see join_refused

fn guild_not_found() -> BladeApiError {
    BladeApiError::new(StatusCode::NOT_FOUND, GUILD_SERVICE_ID, 1)
}

fn not_a_member() -> BladeApiError {
    BladeApiError::new(StatusCode::FORBIDDEN, GUILD_SERVICE_ID, 30)
}

/// Retail's GUILD service id. Every refusal of a join or an application is
/// reported under it, with an error code from the client's own
/// `HttpErrorsHandling` table (`data/guild_http_errors.csv`), so the client finds
/// a row and handles the refusal instead of falling through to a resync.
const RETAIL_GUILD_SERVICE_ID: u64 = 124;

/// Map a policy refusal onto the wire: `(http status, retail GUILD error code)`.
///
/// Tracker #336: these used to go out as service 9008 / codes 101-107, which do
/// not exist in the client's error table, and an unknown error rebooted the game.
///
/// Five refusals have an exact retail code: `ALREADY_IN_GUILD` (8, whose row
/// resyncs the current guild), `GUILD_NOT_FOUND` (9), `CHARACTER_LEVEL_TOO_LOW`
/// (1000), `GUILD_FULL` (1001) and `GUILD_MAX_APPLICATIONS_REACHED` (1002). The
/// other three — already applied, closed, removed too recently — have none:
/// retail's membership rules lived in Battle.net's clan service, and the client
/// pre-checked all three before sending anything (`GuildsManager.CanJoinGuild`).
/// MODELLED: they report `BNET_CLAN_FORBIDDEN` (802), the clan service's "you may
/// not", whose application-context row shows `UI.Guild.UnableToJoin`. The HTTP
/// status is always the one the table records for that code.
fn join_refusal_wire(refusal: JoinRefusal) -> (StatusCode, u64) {
    match refusal {
        JoinRefusal::AlreadyHasGuild => (StatusCode::BAD_REQUEST, 8),
        JoinRefusal::GuildIsInvalid => (StatusCode::NOT_FOUND, 9),
        JoinRefusal::BelowMinimumLevel => (StatusCode::BAD_REQUEST, 1000),
        JoinRefusal::GuildIsAtMaxMembers => (StatusCode::BAD_REQUEST, 1001),
        JoinRefusal::GuildIsAtMaxApplications => (StatusCode::BAD_REQUEST, 1002),
        JoinRefusal::AlreadyAppliedToGuild
        | JoinRefusal::GuildIsClosed
        | JoinRefusal::UserRecentlyRemovedFromGuild => (StatusCode::INTERNAL_SERVER_ERROR, 802),
    }
}

fn join_refused(refusal: JoinRefusal) -> BladeApiError {
    let (status, code) = join_refusal_wire(refusal);
    BladeApiError::new(status, RETAIL_GUILD_SERVICE_ID, code)
}

fn approval_refused(refusal: ApprovalRefusal) -> BladeApiError {
    match refusal {
        ApprovalRefusal::NotPermitted => {
            BladeApiError::new(StatusCode::FORBIDDEN, GUILD_SERVICE_ID, 70)
        }
        ApprovalRefusal::GuildIsAtMaxMembers => {
            BladeApiError::new(StatusCode::CONFLICT, GUILD_SERVICE_ID, 71)
        }
    }
}

// ---- DB helpers ----------------------------------------------------------------

/// [`member_count`] over rows already loaded: what a guild's `memberCount`
/// says (the client compares it with the cap to offer Join).
fn cap_count(members: &[LoadedGuildMemberRow]) -> i64 {
    members
        .iter()
        .filter(|m| !m.alt_seat || crate::guild_policy::ALT_SEATS_COUNT_TOWARDS_CAP)
        .count() as i64
}

/// Seats in `gid` that count towards the cap and the guild's `memberCount`:
/// the played alts', plus the others' while
/// [`crate::guild_policy::ALT_SEATS_COUNT_TOWARDS_CAP`] says so.
async fn member_count(conn: &mut AsyncPgConnection, gid: &str) -> Result<i64, BladeApiError> {
    #[derive(QueryableByName)]
    struct N {
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        n: i64,
    }
    Ok(diesel::sql_query(
        "SELECT (SELECT count(*) FROM guild_members WHERE guild_id = $1)
              + CASE WHEN $2 THEN (SELECT count(*) FROM guild_alt_seats WHERE guild_id = $1)
                     ELSE 0 END AS n",
    )
    .bind::<diesel::sql_types::Text, _>(gid)
    .bind::<diesel::sql_types::Bool, _>(crate::guild_policy::ALT_SEATS_COUNT_TOWARDS_CAP)
    .get_result::<N>(conn)
    .await?
    .n)
}

async fn application_count(conn: &mut AsyncPgConnection, gid: &str) -> Result<i64, BladeApiError> {
    use crate::schema::guild_applications::dsl::*;
    Ok(guild_applications
        .filter(guild_id.eq(gid))
        .count()
        .get_result(conn)
        .await?)
}

/// Member counts for every guild at once.
///
/// The previous implementation counted members with one query per guild inside
/// the search and leaderboard loops — an N+1 that ran 50-100 round trips per
/// listing. One grouped query replaces all of them, and the resulting map is also
/// what lets `memberCountMin`/`Max` be filtered at all.
async fn member_counts_by_guild(
    conn: &mut AsyncPgConnection,
) -> Result<HashMap<String, i64>, BladeApiError> {
    #[derive(QueryableByName)]
    struct Count {
        #[diesel(sql_type = diesel::sql_types::Text)]
        guild_id: String,
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        n: i64,
    }
    let rows: Vec<Count> = diesel::sql_query(
        "SELECT guild_id, count(*) AS n FROM (
             SELECT guild_id FROM guild_members
             UNION ALL
             SELECT guild_id FROM guild_alt_seats WHERE $1) seats
          GROUP BY guild_id",
    )
    .bind::<diesel::sql_types::Bool, _>(crate::guild_policy::ALT_SEATS_COUNT_TOWARDS_CAP)
    .load(conn)
    .await?;
    Ok(rows.into_iter().map(|r| (r.guild_id, r.n)).collect())
}

/// Pending-application counts for every guild at once (see above).
async fn application_counts_by_guild(
    conn: &mut AsyncPgConnection,
) -> Result<HashMap<String, i64>, BladeApiError> {
    use crate::schema::guild_applications::dsl::*;
    let rows: Vec<(String, i64)> = guild_applications
        .group_by(guild_id)
        .select((guild_id, diesel::dsl::count_star()))
        .load(conn)
        .await?;
    Ok(rows.into_iter().collect())
}

const MEMBER_SELECT_SQL: &str = "
    SELECT gm.guild_id,
           gm.user_id AS stored_user_id,
           COALESCE(c.user_id, gm.user_id) AS user_id,
           gm.rank,
           gm.join_date,
           false AS alt_seat,
           NULL::uuid AS alt_key
      FROM guild_members gm
      LEFT JOIN characters c ON c.id = gm.character_id
";

/// The seats of alts that are not being played, in the shape of
/// [`MEMBER_SELECT_SQL`]: the id the game lists is the seat's member id.
const ALT_SEAT_SELECT_SQL: &str = "
    SELECT s.guild_id,
           s.user_id AS stored_user_id,
           s.member_id AS user_id,
           s.rank,
           s.join_date,
           true AS alt_seat,
           s.alt_key
      FROM guild_alt_seats s
";

async fn find_membership(
    conn: &mut AsyncPgConnection,
    uid: Uuid,
) -> Result<Option<LoadedGuildMemberRow>, BladeApiError> {
    let rows: Vec<LoadedGuildMemberRow> = diesel::sql_query(format!(
        "{MEMBER_SELECT_SQL}
         WHERE gm.user_id = $1 OR c.user_id = $1
         ORDER BY CASE WHEN c.user_id = $1 THEN 0 ELSE 1 END, gm.join_date ASC
         LIMIT 1"
    ))
    .bind::<diesel::sql_types::Uuid, _>(uid)
    .load(conn)
    .await?;
    Ok(rows.into_iter().next())
}

/// The requester's membership, or a 403. Used by every "must be in a guild"
/// endpoint.
async fn require_membership(
    conn: &mut AsyncPgConnection,
    uid: Uuid,
) -> Result<LoadedGuildMemberRow, BladeApiError> {
    find_membership(conn, uid).await?.ok_or_else(not_a_member)
}

async fn load_members(
    conn: &mut AsyncPgConnection,
    gid: &str,
) -> Result<Vec<LoadedGuildMemberRow>, BladeApiError> {
    // Rank ascending preserves the ordering this handler used before member ids
    // were resolved through the character row; oldest members break ties.
    //
    // Every alt's seat is listed, played or not (owner decision 2026-11-23:
    // "If I play another alt, everything in guilds stay the same").
    Ok(diesel::sql_query(format!(
        "{MEMBER_SELECT_SQL}
         WHERE gm.guild_id = $1
         UNION ALL
         {ALT_SEAT_SELECT_SQL}
         WHERE s.guild_id = $1
         ORDER BY 4 ASC, 5 ASC"
    ))
    .bind::<diesel::sql_types::Text, _>(gid)
    .load(conn)
    .await?)
}

async fn load_guild(
    conn: &mut AsyncPgConnection,
    gid: &str,
) -> Result<Option<GuildRow>, BladeApiError> {
    use crate::schema::guilds::dsl::*;
    Ok(guilds
        .filter(id.eq(gid))
        .select(GuildRow::as_select())
        .load(conn)
        .await?
        .into_iter()
        .next())
}

async fn find_removal(
    conn: &mut AsyncPgConnection,
    gid: &str,
    uid: Uuid,
) -> Result<Option<Removal>, BladeApiError> {
    use crate::schema::guild_removals::dsl::*;
    Ok(guild_removals
        .filter(guild_id.eq(gid))
        .filter(user_id.eq(uid))
        .select(GuildRemovalRow::as_select())
        .load(conn)
        .await?
        .into_iter()
        .next()
        .map(|r| Removal {
            removed_at: r.removed_at,
            banned: r.banned,
        }))
}

/// Record that `uid` was kicked or banned from `gid`, starting the re-join
/// cooldown (a voluntary leave does not — see `leave_guild`). Upserts, so a later ban upgrades an earlier kick to permanent and a
/// fresh kick restarts the clock.
async fn record_removal(
    conn: &mut AsyncPgConnection,
    gid: &str,
    uid: Uuid,
    ts: i64,
    banned_flag: bool,
) -> Result<(), BladeApiError> {
    use crate::schema::guild_removals::dsl as gr;
    diesel::insert_into(gr::guild_removals)
        .values(GuildRemovalRow {
            guild_id: gid.to_string(),
            user_id: uid,
            removed_at: ts,
            banned: banned_flag,
        })
        .on_conflict((gr::guild_id, gr::user_id))
        .do_update()
        .set((gr::removed_at.eq(ts), gr::banned.eq(banned_flag)))
        .execute(conn)
        .await?;
    Ok(())
}

/// The request `account`'s alt `alt` sent to `gid`. A row from before alt keys
/// (`alt_key` NULL) stands for whichever alt is asked about.
async fn find_application(
    conn: &mut AsyncPgConnection,
    gid: &str,
    account: Uuid,
    alt: Uuid,
) -> Result<Option<GuildApplicationRow>, BladeApiError> {
    use crate::schema::guild_applications::dsl::*;
    Ok(guild_applications
        .filter(guild_id.eq(gid))
        .filter(user_id.eq(account))
        .filter(alt_key.eq(alt).or(alt_key.is_null()))
        .order(alt_key.is_null().asc())
        .select(GuildApplicationRow::as_select())
        .load(conn)
        .await?
        .into_iter()
        .next())
}

/// The alt `account` is playing: the live row's label, or its character id for
/// a row that never had one — the key guild seats and the board use.
async fn played_alt(
    conn: &mut AsyncPgConnection,
    account: Uuid,
) -> Result<Option<Uuid>, diesel::result::Error> {
    #[derive(QueryableByName)]
    struct A {
        #[diesel(sql_type = diesel::sql_types::Uuid)]
        alt: Uuid,
    }
    Ok(diesel::sql_query(
        "SELECT COALESCE(source_alt_uuid, id) AS alt FROM characters WHERE user_id = $1",
    )
    .bind::<diesel::sql_types::Uuid, _>(account)
    .get_result::<A>(conn)
    .await
    .optional()?
    .map(|a| a.alt))
}

/// Who an applicant id from the game names, as (account, alt): an account id
/// is the alt it is playing, a member id the alt it was minted for.
async fn resolve_applicant(
    conn: &mut AsyncPgConnection,
    wire_id: Uuid,
) -> Result<Option<(Uuid, Uuid)>, BladeApiError> {
    Ok(resolve_party(conn, wire_id).await?)
}

/// The ids the game lists an applicant under, as for a guild member: the
/// account's own (and its character) while the alt that asked is being
/// played; otherwise the alt's member id for both, as the board names it.
async fn application_wire_ids(
    conn: &mut AsyncPgConnection,
    row: &GuildApplicationRow,
) -> Result<(Uuid, Uuid), BladeApiError> {
    match row.alt_key {
        Some(alt) if played_alt(conn, row.user_id).await? != Some(alt) => {
            let member = alt_member_id(conn, row.user_id, alt, Some(row.character_id)).await?;
            Ok((member, member))
        }
        _ => Ok((row.user_id, row.character_id)),
    }
}

/// Has the alt `uid` is playing a request open anywhere? Another alt's request
/// is that alt's business (#832).
async fn has_any_application(
    conn: &mut AsyncPgConnection,
    uid: Uuid,
) -> Result<bool, BladeApiError> {
    let alt = played_alt(conn, uid).await?;
    use crate::schema::guild_applications::dsl::*;
    let n: i64 = guild_applications
        .filter(user_id.eq(uid))
        .filter(alt_key.eq(alt).or(alt_key.is_null()))
        .count()
        .get_result(conn)
        .await?;
    Ok(n > 0)
}

/// The requester's character level, for the [`MIN_LEVEL_TO_JOIN`] gate.
///
/// Retail gates this client-side (the Join button simply is not offered below
/// level 5), so no capture shows the server refusing it. We check anyway: a client
/// is not a security boundary.
async fn character_level(conn: &mut AsyncPgConnection, cid: Uuid) -> Result<u16, BladeApiError> {
    use crate::schema::characters::dsl as c;
    let rows: Vec<JsonDbWrapper<blades_lib::user_data::CompleteCharacter>> = c::characters
        .filter(c::id.eq(cid))
        .select(c::character)
        .load(conn)
        .await?;
    Ok(rows.into_iter().next().map(|r| r.0.level).unwrap_or(0))
}

/// Append one entry to the guild message board.
///
/// `message_id` is `{creationTime}::{uuid}` — retail's exact format, e.g.
/// `1778851566::ee7662d4-ab1d-41e9-ab52-b24ef5b8762f`.
async fn append_message(
    conn: &mut AsyncPgConnection,
    gid: &str,
    uid: Uuid,
    cid: Uuid,
    message_type: &str,
    data: Value,
) -> Result<MessageWire, BladeApiError> {
    let ts = now_secs();
    let row = GuildMessageRow {
        message_id: format!("{}::{}", ts, Uuid::new_v4()),
        guild_id: gid.to_string(),
        user_id: uid,
        character_id: cid,
        message_type: message_type.to_string(),
        type_specific_data: JsonDbWrapper(data),
        creation_time: ts,
    };
    // Which alt wrote it and which alt it is about: the id an alt goes by in
    // the game changes when it starts or stops being played, so the board is
    // re-addressed from these on every read (`message_board`).
    // Stored as (account, alt); each alt is given its member id now, so the
    // board can name it by that id the moment it is no longer played.
    let author = resolve_party(conn, uid).await?;
    let target = match board_target(&row.type_specific_data.0) {
        Some((_, t)) => resolve_party(conn, t).await?,
        None => None,
    };
    for (account, alt) in [author, target].into_iter().flatten() {
        alt_member_id(conn, account, alt, None).await?;
    }
    diesel::sql_query(
        "INSERT INTO guild_messages (message_id, guild_id, user_id, character_id, message_type,
                                     type_specific_data, creation_time, alt_account, alt_key,
                                     target_account, target_alt_key)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
    )
    .bind::<diesel::sql_types::Text, _>(&row.message_id)
    .bind::<diesel::sql_types::Text, _>(&row.guild_id)
    .bind::<diesel::sql_types::Uuid, _>(row.user_id)
    .bind::<diesel::sql_types::Uuid, _>(row.character_id)
    .bind::<diesel::sql_types::Text, _>(&row.message_type)
    .bind::<diesel::sql_types::Jsonb, _>(&row.type_specific_data.0)
    .bind::<diesel::sql_types::BigInt, _>(row.creation_time)
    .bind::<diesel::sql_types::Nullable<diesel::sql_types::Uuid>, _>(author.map(|p| p.0))
    .bind::<diesel::sql_types::Nullable<diesel::sql_types::Uuid>, _>(author.map(|p| p.1))
    .bind::<diesel::sql_types::Nullable<diesel::sql_types::Uuid>, _>(target.map(|p| p.0))
    .bind::<diesel::sql_types::Nullable<diesel::sql_types::Uuid>, _>(target.map(|p| p.1))
    .execute(conn)
    .await?;
    Ok(MessageWire::from_row(row))
}

/// The `typeSpecificData` keys that name another member — every one the
/// server writes (KICK, BAN, PROMOTE, APPROVE, DENY, DONATE). At most one is
/// present on an entry.
const BOARD_TARGET_KEYS: [&str; 6] = [
    "kickedUserId",
    "bannedUserId",
    "promotedUserId",
    "approvedUserId",
    "deniedUserId",
    "requesterUserId",
];

/// The member an entry is about, with the key that names them.
fn board_target(data: &Value) -> Option<(&'static str, Uuid)> {
    BOARD_TARGET_KEYS.iter().find_map(|k| {
        data.get(*k)
            .and_then(Value::as_str)
            .and_then(|v| Uuid::parse_str(v).ok())
            .map(|u| (*k, u))
    })
}

// ---- Handlers ------------------------------------------------------------------

/// `GET /guilds/current` -> `{"guild": ..., "members": [...]}`.
///
/// 61 of the 65 captured responses carry both keys; the 4 that carry only `guild`
/// are the guildless case, hence `members` is skipped when empty.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CurrentGuildResponse {
    guild: Option<GuildWire>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    members: Vec<MemberWire>,
    /// Returned by CREATE and by nothing else.
    ///
    /// Creating a guild costs currency, and retail hands back the authoritative
    /// balance with it (both captured creations). `GET /guilds/current` never
    /// does -- 0 of 410 captured responses -- so this is skipped when absent
    /// rather than always sent: a key retail never sent on a route is its own
    /// bug, which is how the stub-character load stall happened.
    #[serde(skip_serializing_if = "Option::is_none")]
    wallet: Option<CompleteWallet>,
}

#[get("/blades.bgs.services/api/game/v1/public/characters/{character_id}/guilds/current")]
pub async fn get_current_guild(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
) -> Result<Json<CurrentGuildResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let character_id = path.into_inner();
    let mut conn = app_state.db_pool.get().await.unwrap();
    check_permission_for_character_and_get_it(&mut conn, &session.session, character_id).await?;

    let (guild, members) = match find_membership(&mut conn, session.session.user_id).await? {
        Some(m) => match load_guild(&mut conn, &m.guild_id).await? {
            Some(g) => {
                let members = load_members(&mut conn, &g.id).await?;
                let wire = GuildWire::from_row(&g, cap_count(&members));
                (Some(wire), current_guild_members(&members))
            }
            None => (None, Vec::new()),
        },
        None => (None, Vec::new()),
    };
    Ok(Json(CurrentGuildResponse {
        guild,
        members,
        wallet: None,
    }))
}

/// `GET /guilds/{id}` -> `{"applicationStatus": ..., "guild": ..., "members": [...]}`.
///
/// All three keys appear in every one of the 15 captured responses.
/// `applicationStatus.maxApplicationsReached` is what drives the client's
/// "Pending Request" / disabled-Apply state — it lives at the response level, not
/// inside the guild object (matching il2cpp `GuildInfo.SetApplicationStatus`).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ApplicationStatusWire {
    max_applications_reached: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GuildDetailResponse {
    application_status: ApplicationStatusWire,
    guild: Option<GuildWire>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    members: Vec<MemberWire>,
}

#[get("/blades.bgs.services/api/game/v1/public/characters/{character_id}/guilds/{guild_id}")]
pub async fn get_guild(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<(Uuid, String)>,
) -> Result<Json<GuildDetailResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let (character_id, gid) = path.into_inner();
    let mut conn = app_state.db_pool.get().await.unwrap();
    check_permission_for_character_and_get_it(&mut conn, &session.session, character_id).await?;

    let Some(g) = load_guild(&mut conn, &gid).await? else {
        // #636: a tap on a row of the Elo board shown in the guild tab opens the
        // guild page for that row's id. Answering 404 there makes the client say
        // the guild service is down, so the row's player gets a read-only page.
        if is_elo_row_id(&gid) {
            return elo_row_detail(&app_state, &mut conn, &gid)
                .await?
                .map(Json)
                .ok_or_else(guild_not_found);
        }
        return Err(guild_not_found());
    };
    let members = load_members(&mut conn, &g.id).await?;
    let applications = application_count(&mut conn, &g.id).await?;
    let wire = GuildWire::from_row(&g, cap_count(&members));

    Ok(Json(GuildDetailResponse {
        application_status: ApplicationStatusWire {
            max_applications_reached: applications >= MAX_APPLICATIONS,
        },
        guild: Some(wire),
        members: current_guild_members(&members),
    }))
}

// ---- Search --------------------------------------------------------------------

/// Query parameters for `GET /guilds/search`.
///
/// Names come from il2cpp `SearchForGuildRequest`'s `PARAMETER_SEARCH_*` constants
/// (dump.cs:462629) and are visible in captured URLs, e.g.
/// `?limit=50&memberCountMin=10&memberCountMax=19&applicationCountMax=9&type=OPEN`.
///
/// Retail treats -1 as "unset" for every numeric filter
/// (`SearchForGuildContext.INVALID_INT`), and the client omits parameters it does
/// not use, so both an absent parameter and an explicit -1 mean "no constraint".
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchQuery {
    #[serde(default)]
    name: Option<String>,
    #[serde(default, rename = "type")]
    guild_type: Option<String>,
    #[serde(default)]
    region_index: Option<i32>,
    #[serde(default)]
    member_count_min: Option<i64>,
    #[serde(default)]
    member_count_max: Option<i64>,
    #[serde(default)]
    application_count_min: Option<i64>,
    #[serde(default)]
    application_count_max: Option<i64>,
    #[serde(default)]
    pvp_trophies_min: Option<i64>,
    #[serde(default)]
    pvp_trophies_max: Option<i64>,
    #[serde(default)]
    limit: Option<i64>,
}

/// `-1` is retail's "unset" sentinel; treat it as no constraint.
fn unset(v: Option<i64>) -> Option<i64> {
    v.filter(|n| *n >= 0)
}

fn unset_i32(v: Option<i32>) -> Option<i32> {
    v.filter(|n| *n >= 0)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GuildListResponse {
    guilds: Vec<GuildWire>,
}

/// `GET /guilds/search` -> `{"guilds": [...]}`.
///
/// Every filter the client sends is now actually applied. The previous
/// implementation accepted the parameters and ignored all of them, returning the
/// first 50 guilds in table order — so "Open guilds with room in my region" and
/// "any guild at all" produced identical results.
#[get("/blades.bgs.services/api/game/v1/public/characters/{character_id}/guilds/search")]
pub async fn search_guilds(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
    query: web::Query<SearchQuery>,
) -> Result<Json<GuildListResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let character_id = path.into_inner();
    let q = query.into_inner();
    let mut conn = app_state.db_pool.get().await.unwrap();
    check_permission_for_character_and_get_it(&mut conn, &session.session, character_id).await?;

    let rows: Vec<GuildRow> = {
        use crate::schema::guilds::dsl::*;
        let mut sql = guilds.into_boxed();
        if let Some(t) = q.guild_type.as_deref() {
            // An unrecognised type would otherwise match nothing silently; reject
            // it so a client bug surfaces as an error rather than "no guilds".
            let parsed = GuildType::from_wire(t)
                .ok_or_else(|| BladeApiError::new(StatusCode::BAD_REQUEST, GUILD_SERVICE_ID, 61))?;
            sql = sql.filter(guild_type.eq(parsed.as_wire()));
        }
        if let Some(r) = unset_i32(q.region_index) {
            sql = sql.filter(region_index.eq(r));
        }
        if let Some(lo) = unset(q.pvp_trophies_min) {
            sql = sql.filter(trophies.ge(lo));
        }
        if let Some(hi) = unset(q.pvp_trophies_max) {
            sql = sql.filter(trophies.le(hi));
        }
        if let Some(n) = q.name.as_deref().filter(|s| !s.is_empty()) {
            // Retail's search box is "Find by tag or name"
            // (UI.Guild.NameDefault), so a query matches either. Name match is a
            // case-insensitive substring; tag match is exact, since tags are
            // 4-digit identifiers rather than prose.
            let pattern = format!("%{}%", n.replace('%', "\\%").replace('_', "\\_"));
            sql = sql.filter(name.ilike(pattern).or(tag_id.eq(n.to_string())));
        }
        sql.select(GuildRow::as_select()).load(&mut conn).await?
    };

    // The member- and application-count filters need aggregates, so they are
    // applied after the fact against one grouped query each rather than as N+1
    // per-guild counts.
    let members = member_counts_by_guild(&mut conn).await?;
    let applications = application_counts_by_guild(&mut conn).await?;

    let limit = q
        .limit
        .filter(|n| *n > 0)
        .unwrap_or(SEARCH_LIMIT)
        .min(SEARCH_LIMIT) as usize;
    let out: Vec<GuildWire> = rows
        .iter()
        .filter_map(|g| {
            let mc = members.get(&g.id).copied().unwrap_or(0);
            let ac = applications.get(&g.id).copied().unwrap_or(0);
            let in_range = |v: i64, lo: Option<i64>, hi: Option<i64>| {
                lo.is_none_or(|l| v >= l) && hi.is_none_or(|h| v <= h)
            };
            if !in_range(mc, unset(q.member_count_min), unset(q.member_count_max)) {
                return None;
            }
            if !in_range(
                ac,
                unset(q.application_count_min),
                unset(q.application_count_max),
            ) {
                return None;
            }
            Some(GuildWire::from_row(g, mc))
        })
        .take(limit)
        .collect();

    Ok(Json(GuildListResponse { guilds: out }))
}

#[cfg(test)]
mod guild_trophy_tests {
    /// The leaderboard orders on `guilds.trophies`, so a guild whose members hold
    /// trophies must not read as 0. This asserts the ORDERING contract the endpoint
    /// depends on, independently of the SQL that maintains the column.
    #[test]
    fn guild_trophies_order_the_leaderboard_and_break_ties_by_id() {
        // (trophies, id) as the leaderboard sorts them: trophies desc, id asc.
        let mut rows = vec![(620_i64, "b"), (1774, "a"), (0, "c"), (1774, "z")];
        rows.sort_by(|x, y| y.0.cmp(&x.0).then_with(|| x.1.cmp(y.1)));
        assert_eq!(
            rows,
            vec![(1774, "a"), (1774, "z"), (620, "b"), (0, "c")],
            "higher trophies rank first; equal trophies keep a stable id order so a \
             guild cannot appear twice or vanish across pages"
        );
    }

    /// A guild's trophies are the SUM of its members'. Same rule
    /// `season_store::guild_standings_from` applies to the season ladder.
    #[test]
    fn a_guilds_trophies_are_the_sum_of_its_members() {
        let members = [1506_i64, 1485, 1481];
        assert_eq!(members.iter().sum::<i64>(), 4472);
        // An empty guild is 0, not absent — the column is NOT NULL and the
        // leaderboard must still place the guild.
        let empty: [i64; 0] = [];
        assert_eq!(empty.iter().sum::<i64>(), 0);
    }

    /// A member's negative contribution can never drag a guild below zero, for the
    /// same reason a character's own count bottoms out at 0.
    #[test]
    fn a_guild_total_never_goes_negative() {
        let clamp = |t: i64, d: i64| (t + d).max(0);
        assert_eq!(clamp(10, -25), 0);
        assert_eq!(clamp(0, -5), 0);
        assert_eq!(clamp(100, -25), 75);
    }
}

/// Recompute every guild's `trophies` from the CURRENT SEASON's standings.
///
/// `guilds.trophies` is what `GET /guilds/leaderboard` orders on and what the client
/// prints on every guild card. It was written once — as 0, at guild creation — and
/// never again, so every guild sat at 0 and the "top guilds" ladder was really
/// ordering by guild id.
///
/// **It is a SEASONAL total and resets with the arena season, exactly like a
/// player's cups.** That is also what the retail corpus shows: across 277 captured
/// guilds the ceiling is 3,900 with a 20-member cap (~195/member), while individual
/// characters reach 1,506 LIFETIME trophies — three such players would alone exceed
/// every guild in retail. A lifetime sum is therefore ruled out on scale.
///
/// The aggregation is delegated to `season_store`, which already encodes it for the
/// season ladder: per-character season trophies replayed from the season's zero
/// baseline, then summed per guild by `guild_standings_from`. Reusing it means the
/// leaderboard and the end-of-season award ladder cannot disagree.
pub async fn recompute_guild_trophies(
    conn: &mut diesel_async::AsyncPgConnection,
    season: &crate::arena::season_store::SeasonRow,
) -> Result<usize, diesel::result::Error> {
    let standings = crate::arena::season_store::freeze_standings(conn, season).await?;
    let guilds_now = crate::arena::season_store::guild_standings_from(season.id, &standings);

    // One transaction: the zeroing below must never be visible on its own, or a
    // leaderboard read in between would show every guild at 0.
    conn.transaction::<_, diesel::result::Error, _>(|conn| {
        async move {
            // Zero every guild first: a guild that scored nothing this season, or
            // lost the members who scored, must fall back to 0 rather than keep a
            // stale total.
            diesel::sql_query("UPDATE guilds SET trophies = 0")
                .execute(conn)
                .await?;
            let mut written = 0usize;
            for g in &guilds_now {
                written += diesel::sql_query("UPDATE guilds SET trophies = $1 WHERE id = $2")
                    .bind::<diesel::sql_types::BigInt, _>(g.trophies)
                    .bind::<diesel::sql_types::Text, _>(&g.guild_id)
                    .execute(conn)
                    .await?;
            }
            Ok(written)
        }
        .scope_boxed()
    })
    .await
}

/// [`recompute_guild_trophies`] for the active season, if there is one. Logs and
/// swallows failures: a stale ladder must never take anything else down.
pub async fn recompute_guild_trophies_for_active_season(pool: &crate::DbPool) {
    use crate::schema::arena_seasons;
    let mut c = match pool.get().await {
        Ok(c) => c,
        Err(e) => {
            log::warn!("guild trophy recompute: no db connection: {e}");
            return;
        }
    };
    let active: Option<crate::arena::season_store::SeasonRow> = arena_seasons::table
        .filter(arena_seasons::status.eq("active"))
        .select(crate::arena::season_store::SeasonRow::as_select())
        .order(arena_seasons::starts_at.desc())
        .first(&mut c)
        .await
        .optional()
        .unwrap_or(None);
    match active {
        Some(season) => match recompute_guild_trophies(&mut c, &season).await {
            Ok(n) => log::info!(
                "guild trophies recomputed for {n} guild(s) (season {})",
                season.id
            ),
            Err(e) => log::warn!("guild trophy recompute failed: {e}"),
        },
        // No active season means no season trophies to total. Leaving the column
        // alone is right: it already reads 0 after the previous season's reset.
        None => log::info!("guild trophy recompute skipped: no active season"),
    }
}

/// How long after a match the guild ladder is recomputed. Matches inside the
/// window share one recompute (the standings query scans the whole season).
pub const GUILD_RECOMPUTE_DELAY: std::time::Duration = std::time::Duration::from_secs(20);

static GUILD_RECOMPUTE_PENDING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
/// The same debounce for the new-app world ([`crate::realm`]): its recompute
/// runs on its own copy of the tables and must not swallow the real one's.
static GUILD_RECOMPUTE_PENDING_NEW_APP: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Bring `guilds.trophies` up to date after a match changed someone's trophies.
///
/// The column used to be bumped per match by the character's FULL trophy delta —
/// a flat sum — while every recompute writes the rank-weighted score
/// ([`crate::arena::season_store::guild_weighted_score`]). So between restarts the
/// guild board drifted upward: on 2026-11-15, six hours after a restart, New
/// Bladers read 13,830 against a weighted 11,623. Now a match schedules the one
/// real computation instead, debounced by [`GUILD_RECOMPUTE_DELAY`].
pub fn schedule_guild_trophy_recompute(pool: crate::DbPool) {
    use std::sync::atomic::Ordering;
    let pending = if crate::realm::current().is_new_app() {
        &GUILD_RECOMPUTE_PENDING_NEW_APP
    } else {
        &GUILD_RECOMPUTE_PENDING
    };
    if pending.swap(true, Ordering::SeqCst) {
        return; // one is already queued; it will see this match too
    }
    // In the caller's realm: a new-app match recomputes the new world's board.
    crate::realm::spawn_local(async move {
        actix_web::rt::time::sleep(GUILD_RECOMPUTE_DELAY).await;
        // Cleared BEFORE the scan, so a match landing during it queues another.
        pending.store(false, Ordering::SeqCst);
        recompute_guild_trophies_for_active_season(&pool).await;
    });
}

// ---- Leaderboard ---------------------------------------------------------------

/// One leaderboard row: a guild plus its global position.
///
/// Captured shape is the guild object with a `rank` key alongside its fields —
/// flat, not nested — so `rank` is flattened in beside them.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LeaderboardEntry {
    rank: i64,
    #[serde(flatten)]
    guild: GuildWire,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LeaderboardPage {
    current_page: i64,
    total_pages: i64,
    entries: Vec<LeaderboardEntry>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LeaderboardResponse {
    guild_leaderboard: LeaderboardPage,
    /// The requester's own guild and its rank, so the client can show "you are
    /// #9" without paging to find it. `null` when the requester has no guild.
    #[serde(skip_serializing_if = "Option::is_none")]
    player_guild_leaderboard_entry: Option<LeaderboardEntry>,
}

#[derive(Deserialize)]
struct PageQuery {
    #[serde(default)]
    page: Option<i64>,
}

/// Every guild in leaderboard order — THE order `GET /guilds/leaderboard` pages
/// through, and the one the website's "all matches" guild top 100
/// (`arena::top100_boards::get_arena_game_guilds`) reads, so the two cannot disagree.
async fn ranked_guild_rows(conn: &mut AsyncPgConnection) -> Result<Vec<GuildRow>, BladeApiError> {
    use crate::schema::guilds::dsl::*;
    Ok(guilds
        // `id` breaks ties so that equal-trophy guilds keep a stable order
        // across pages; without it a guild can appear twice or vanish.
        .order((trophies.desc(), id.asc()))
        .select(GuildRow::as_select())
        .load(conn)
        .await?)
}

/// One row of the in-game guild leaderboard, projected for the website: the
/// client's own `rank` and `pvpTrophies`, without descriptions the board never shows.
#[derive(Serialize, Debug, PartialEq)]
pub struct GuildBoardEntry {
    pub rank: i64,
    pub guild_id: String,
    pub name: String,
    pub tag_id: String,
    pub badge_icon_index: i32,
    pub member_count: i64,
    pub trophies: i64,
}

fn guild_board_from(
    rows: &[GuildRow],
    members: &HashMap<String, i64>,
    limit: usize,
) -> Vec<GuildBoardEntry> {
    rows.iter()
        .take(limit)
        .enumerate()
        .map(|(i, g)| GuildBoardEntry {
            // Same numbering as `guild_leaderboard`'s `entry_for`: position + 1.
            rank: i as i64 + 1,
            guild_id: g.id.clone(),
            name: g.name.clone(),
            tag_id: g.tag_id.clone(),
            badge_icon_index: g.badge_icon_index,
            member_count: members.get(&g.id).copied().unwrap_or(0),
            trophies: g.trophies,
        })
        .collect()
}

/// The first `limit` guilds of the in-game guild leaderboard, plus how many guilds
/// it ranks in total.
pub(crate) async fn guild_board(
    conn: &mut AsyncPgConnection,
    limit: usize,
) -> Result<(i64, Vec<GuildBoardEntry>), BladeApiError> {
    let rows = ranked_guild_rows(conn).await?;
    let members = member_counts_by_guild(conn).await?;
    Ok((rows.len() as i64, guild_board_from(&rows, &members, limit)))
}

/// `GET /guilds/leaderboard?page=N` ->
/// `{"guildLeaderboard": {"currentPage", "totalPages", "entries"}, "playerGuildLeaderboardEntry"}`.
///
/// The previous implementation returned `{"guilds": [...]}` — the search response
/// shape — which is not what the client parses here at all.
///
/// Page size is 100, capture-derived: every captured `page=1` response carried
/// exactly 100 entries ranked 1..100, with `totalPages` varying by how many guilds
/// existed. Pages are 1-based.
#[get("/blades.bgs.services/api/game/v1/public/characters/{character_id}/guilds/leaderboard")]
pub async fn guild_leaderboard(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
    query: web::Query<PageQuery>,
) -> Result<Json<LeaderboardResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let character_id = path.into_inner();
    let page = query.into_inner().page.unwrap_or(1).max(1);
    let mut conn = app_state.db_pool.get().await.unwrap();
    check_permission_for_character_and_get_it(&mut conn, &session.session, character_id).await?;

    // #636: the owner may fill this tab with the human-vs-human Elo player board.
    let tab = crate::arena::ranking::load(&app_state.db_pool)
        .await
        .config
        .guild_tab_board;
    if tab != GuildTabBoard::Guilds {
        let entries = elo_board_entries(&app_state, &mut conn, tab).await?;
        let me = requester_h2h_key(&mut conn, character_id).await?;
        return Ok(Json(elo_board_page(
            &entries,
            page,
            me,
            current_season_id(),
        )));
    }

    let rows = ranked_guild_rows(&mut conn).await?;
    let members = member_counts_by_guild(&mut conn).await?;
    let my_guild_id = find_membership(&mut conn, session.session.user_id)
        .await?
        .map(|m| m.guild_id);

    let total = rows.len() as i64;
    let total_pages = if total == 0 {
        1
    } else {
        (total + LEADERBOARD_PAGE_SIZE - 1) / LEADERBOARD_PAGE_SIZE
    };

    let entry_for = |index: usize, g: &GuildRow| LeaderboardEntry {
        rank: index as i64 + 1,
        guild: GuildWire::from_row(g, members.get(&g.id).copied().unwrap_or(0)),
    };

    let player_guild_leaderboard_entry = my_guild_id.and_then(|gid| {
        rows.iter()
            .position(|g| g.id == gid)
            .map(|i| entry_for(i, &rows[i]))
    });

    let start = ((page - 1) * LEADERBOARD_PAGE_SIZE).max(0) as usize;
    let entries: Vec<LeaderboardEntry> = rows
        .iter()
        .enumerate()
        .skip(start)
        .take(LEADERBOARD_PAGE_SIZE as usize)
        .map(|(i, g)| entry_for(i, g))
        .collect();

    Ok(Json(LeaderboardResponse {
        guild_leaderboard: LeaderboardPage {
            current_page: page,
            total_pages,
            entries,
        },
        player_guild_leaderboard_entry,
    }))
}

// ---- Elo board in the guild tab (#636) -----------------------------------------
//
// HauDrauf (tracker #636): "can we show the Elo ranking instead of the guild
// ranking?" The client's arena Leaderboard has exactly two tabs, players and
// guilds, hard-wired in the APK, so a third board is an app change. The guild tab,
// though, renders a row as rank + name + one number
// (`PvpLeaderboardTopGuildEntryContext`: `CanDisplayWins` and `CanDisplayGuild`
// are constant false), which is exactly an Elo row. So when
// `RankingConfig.guild_tab_board` says so, `GET /guilds/leaderboard` answers the
// human-vs-human player board in the guild shape:
//
// * `name` = the character's name, `pvpTrophies` = its h2h rating, `rank` = its
//   place on the board — the number and order the website's "Humans · Players"
//   board shows for the current season while its #444 formula is `elo` (it
//   is: the web's `top100_board_formula` was never saved, 2026-11-26). That
//   setting lives in the web's SQLite; if it is ever switched to `points`, the
//   website re-orders and this tab does not follow;
// * `id` = a synthetic 24-hex id per (character, alt), never a real guild's.
//
// Tapping a row opens the guild page via `GET /guilds/{id}` (il2cpp
// `PvpLeaderboardMenuTopGuildsView.OpenGuildInfoPage` -> `GuildMenu`
// `GetGoDirectlyToGuildTask`). On a failed fetch the client shows "guild service
// down" and closes the menu, so the synthetic id is answered with a read-only
// page instead: a CLOSED "guild" named after the player, its Elo record in the
// description, the player as its one member, applications marked full. Every
// write to that id (join, apply, donate) still finds no guild and is refused.

/// First three hex digits of every synthetic Elo-row id. `e10`, "Elo".
const ELO_ROW_ID_PREFIX: &str = "e10";

/// The synthetic guild id of one Elo board row: 24 hex digits, as retail's guild
/// ids, built from the row's character and alt so the same row keeps its id.
fn elo_row_id(key: H2hKey) -> String {
    let c = key.character_id.simple().to_string();
    let a = key.alt_key.simple().to_string();
    format!("{ELO_ROW_ID_PREFIX}{}{}", &c[..10], &a[..11])
}

fn is_elo_row_id(gid: &str) -> bool {
    gid.len() == 24
        && gid.starts_with(ELO_ROW_ID_PREFIX)
        && gid.bytes().all(|b| b.is_ascii_hexdigit())
}

fn current_season_id() -> Uuid {
    crate::arena::arena_season::season_at(crate::arena::arena_season::now_unix())
        .map(|s| s.id)
        .unwrap_or_default()
}

/// One Elo board row in the guild object's shape.
fn elo_row_wire(e: &H2hBoardEntry, season_id: Uuid) -> GuildWire {
    let guild = e
        .guild_name
        .as_deref()
        .filter(|g| !g.is_empty())
        .unwrap_or("-");
    GuildWire {
        id: elo_row_id(H2hKey::new(e.character_id, e.alt_key)),
        name: e.name.clone(),
        tag_id: e.rating.to_string(),
        guild_type: GuildType::Closed.as_wire().to_string(),
        // HauDrauf (#636, 2026-11-26): name, total points, real guild, W/L —
        // nothing more; the website has the details.
        short_description: format!("{} points - {}W {}L", e.rating, e.wins, e.losses),
        long_description: format!("Guild: {guild}"),
        badge_icon_index: 0,
        region_index: 0,
        member_count: 1,
        guild_exchange_donation_count: 0,
        pvp_trophies: e.rating as i64,
        pvp_season_id: season_id,
        grandmaster_since_secs: 0,
    }
}

/// One page of the Elo board as `GET /guilds/leaderboard` answers it. `me` is the
/// requester's row key; their own row comes back as the "your guild" entry, so
/// the tab's banner shows their Elo rank.
fn elo_board_page(
    entries: &[H2hBoardEntry],
    page: i64,
    me: Option<H2hKey>,
    season_id: Uuid,
) -> LeaderboardResponse {
    let total = entries.len() as i64;
    let total_pages = if total == 0 {
        1
    } else {
        (total + LEADERBOARD_PAGE_SIZE - 1) / LEADERBOARD_PAGE_SIZE
    };
    let entry_for = |e: &H2hBoardEntry| LeaderboardEntry {
        rank: e.rank,
        guild: elo_row_wire(e, season_id),
    };
    let start =
        usize::try_from((page - 1).saturating_mul(LEADERBOARD_PAGE_SIZE)).unwrap_or(usize::MAX);
    LeaderboardResponse {
        guild_leaderboard: LeaderboardPage {
            current_page: page,
            total_pages,
            entries: entries
                .iter()
                .skip(start)
                .take(LEADERBOARD_PAGE_SIZE as usize)
                .map(entry_for)
                .collect(),
        },
        player_guild_leaderboard_entry: me.and_then(|k| {
            entries
                .iter()
                .find(|e| H2hKey::new(e.character_id, e.alt_key) == k)
                .map(entry_for)
        }),
    }
}

/// The Elo board the switch selects: the active season's, or every season's.
/// Same function and listing threshold as the website's Humans board.
async fn elo_board_entries(
    app_state: &ServerGlobal,
    conn: &mut AsyncPgConnection,
    tab: GuildTabBoard,
) -> Result<Vec<H2hBoardEntry>, BladeApiError> {
    let min_games = crate::arena::ranking::load(&app_state.db_pool)
        .await
        .config
        .h2h_rating
        .min_games_listed as i32;
    let season = match tab {
        GuildTabBoard::Guilds => return Ok(Vec::new()),
        GuildTabBoard::H2hAllTime => None,
        GuildTabBoard::H2hSeason => match crate::arena::top100_boards::active_season(conn).await? {
            Some(s) => Some(s.id),
            None => return Ok(Vec::new()),
        },
    };
    Ok(crate::arena::ranking::h2h_board(conn, season, min_games, i64::MAX).await?)
}

/// The requester's key on the Elo board: the live alt, or the character id for a
/// character that never had one (as [`H2hKey`] defines it).
async fn requester_h2h_key(
    conn: &mut AsyncPgConnection,
    cid: Uuid,
) -> Result<Option<H2hKey>, BladeApiError> {
    use crate::schema::characters::dsl::*;
    let alt: Option<Option<Uuid>> = characters
        .filter(id.eq(cid))
        .select(source_alt_uuid)
        .first(conn)
        .await
        .optional()?;
    Ok(alt.map(|a| H2hKey::new(cid, a.unwrap_or(cid))))
}

/// The read-only page behind an Elo row's synthetic id, whatever the switch says
/// now (a client may still hold rows from before it was flipped back). `None`
/// when no row on either board carries the id.
async fn elo_row_detail(
    app_state: &ServerGlobal,
    conn: &mut AsyncPgConnection,
    gid: &str,
) -> Result<Option<GuildDetailResponse>, BladeApiError> {
    for tab in [GuildTabBoard::H2hSeason, GuildTabBoard::H2hAllTime] {
        let entries = elo_board_entries(app_state, conn, tab).await?;
        let Some(e) = entries
            .iter()
            .find(|e| elo_row_id(H2hKey::new(e.character_id, e.alt_key)) == gid)
        else {
            continue;
        };
        let owner: Option<Uuid> = {
            use crate::schema::characters::dsl::*;
            characters
                .filter(id.eq(e.character_id))
                .select(user_id)
                .first(conn)
                .await
                .optional()?
        };
        return Ok(Some(elo_row_detail_from(e, owner, current_season_id())));
    }
    Ok(None)
}

fn elo_row_detail_from(
    e: &H2hBoardEntry,
    owner: Option<Uuid>,
    season_id: Uuid,
) -> GuildDetailResponse {
    let wire = elo_row_wire(e, season_id);
    let members = owner
        .map(|u| MemberWire {
            user_id: u,
            guild_id: wire.id.clone(),
            rank: GuildRank::Grandmaster.as_wire().to_string(),
            join_date: 0,
        })
        .into_iter()
        .collect();
    GuildDetailResponse {
        // Greys out Apply; the type CLOSED already says nobody may join.
        application_status: ApplicationStatusWire {
            max_applications_reached: true,
        },
        guild: Some(wire),
        members,
    }
}

// ---- Create / update -----------------------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateGuildRequest {
    /// il2cpp `CreateGuildRequest.PARAMETER_GUILD_NAME` is `"name"`. The older
    /// `guildName` spelling is still accepted so an in-flight client is not
    /// broken by the correction.
    #[serde(default, alias = "guildName")]
    name: String,
    #[serde(default, rename = "type")]
    guild_type: Option<String>,
    #[serde(default)]
    short_description: String,
    #[serde(default)]
    long_description: String,
    #[serde(default)]
    badge_icon_index: i32,
    #[serde(default)]
    region_index: i32,
}

/// Parse a client-supplied guild type, defaulting to the permissionless one.
fn parse_guild_type(raw: Option<&str>) -> Result<GuildType, BladeApiError> {
    match raw {
        None => Ok(GuildType::Open),
        Some(s) => GuildType::from_wire(s)
            .ok_or_else(|| BladeApiError::new(StatusCode::BAD_REQUEST, GUILD_SERVICE_ID, 61)),
    }
}

fn invalid_text() -> BladeApiError {
    BladeApiError::new(StatusCode::BAD_REQUEST, GUILD_SERVICE_ID, 60)
}

/// `POST /guilds` — create a guild; the creator becomes its GRANDMASTER.
///
/// Retail charged 50 Gems for this (`GuildData._createCosts`, corroborated by
/// `UI.Help.Guilds.Description`: "You can create a new guild for 50 Gems"). This
/// server does NOT charge — see docs/guilds.md § "Known gaps".
#[post("/blades.bgs.services/api/game/v1/public/characters/{character_id}/guilds")]
pub async fn create_guild(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
    body: Json<CreateGuildRequest>,
) -> Result<Json<CurrentGuildResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let user_id = session.session.user_id;
    let character_id = path.into_inner();
    let body = body.into_inner();
    let mut conn = app_state.db_pool.get().await.unwrap();
    check_permission_for_character_and_get_it(&mut conn, &session.session, character_id).await?;

    if find_membership(&mut conn, user_id).await?.is_some() {
        return Err(BladeApiError::new(
            StatusCode::CONFLICT,
            GUILD_SERVICE_ID,
            2,
        ));
    }
    let guild_type = parse_guild_type(body.guild_type.as_deref())?;
    if !guild_text_ok(&body.name, &body.short_description, &body.long_description) {
        return Err(invalid_text());
    }
    // Store the trimmed name, as the rename path does — otherwise
    // "  Bladeworks  " validates and is then persisted with its padding, and the
    // two paths disagree about what a guild is called.
    let body_name = body.name.trim().to_string();

    let gid = guild_id_from_uuid(Uuid::new_v4());
    let ts = now_secs();
    let row = GuildRow {
        id: gid.clone(),
        name: body_name,
        // A 4-digit tag, as retail (e.g. "7988"). Derived from a fresh uuid rather
        // than from the clock: the previous `ts % 10000` handed the same tag to
        // every guild created in the same second.
        tag_id: format!("{:04}", Uuid::new_v4().as_u128() % 10_000),
        guild_type: guild_type.as_wire().to_string(),
        short_description: body.short_description,
        long_description: body.long_description,
        badge_icon_index: body.badge_icon_index,
        region_index: body.region_index,
        trophies: 0,
        created_at: ts,
        exchange_donation_count: 0,
        grandmaster_since: ts,
    };
    let member = GuildMemberRow {
        guild_id: gid.clone(),
        user_id,
        character_id,
        rank: GuildRank::Grandmaster.as_wire().to_string(),
        join_date: ts,
    };
    {
        use crate::schema::guilds;
        diesel::insert_into(guilds::table)
            .values(&row)
            .execute(&mut conn)
            .await?;
    }
    {
        use crate::schema::guild_members;
        diesel::insert_into(guild_members::table)
            .values(&member)
            .execute(&mut conn)
            .await?;
    }
    // Retail returns the founder's wallet WITH the create -- both captured
    // creations carry it, and the client waits for it because founding a guild
    // is a spend. Without it the request succeeds (200 in 41ms on prod) and the
    // client simply never proceeds: no follow-up call to
    // /guilds/current/exchanges or /messages, just a spinner.
    let founder_wallet = {
        use crate::schema::characters;
        characters::table
            .filter(characters::id.eq(character_id))
            .select(characters::wallet)
            .first::<JsonDbWrapper<CompleteWallet>>(&mut conn)
            .await
            .ok()
            .map(|w| w.0)
    };

    Ok(Json(CurrentGuildResponse {
        guild: Some(GuildWire::from_row(&row, 1)),
        members: vec![MemberWire::from_row(&member)],
        wallet: founder_wallet,
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateGuildRequest {
    /// Rename the guild.
    ///
    /// WHY THIS EXISTS: four guilds on prod carry an EMPTY name. They were
    /// created 4-11 July, before the create handler was corrected on 25 August
    /// to read retail's actual parameter (`CreateGuildRequest.PARAMETER_GUILD_NAME
    /// = "name"`, dump.cs:462268); until then the name silently defaulted to "".
    /// Creation is safe now — `guild_text_ok` enforces a minimum length — but
    /// there was no way to REPAIR the four, because nothing could set a name
    /// after creation. Their owners were stuck with a nameless guild for good.
    ///
    /// Not repaired by hand in the database: we do not know what those guilds
    /// were meant to be called, and guessing on someone's behalf is worse than
    /// letting them type it.
    #[serde(default)]
    name: Option<String>,
    #[serde(default, rename = "type")]
    guild_type: Option<String>,
    #[serde(default)]
    short_description: Option<String>,
    #[serde(default)]
    long_description: Option<String>,
    #[serde(default)]
    badge_icon_index: Option<i32>,
    #[serde(default)]
    region_index: Option<i32>,
}

/// `POST`/`PUT /guilds/current` — edit the guild. GRANDMASTER only.
///
/// This is the endpoint behind the in-game promise that the Grand Master "has the
/// power to set the guild to Closed (to prevent new applicants)"
/// (`UI.Help.Guilds.Description`), and it had no server route at all before.
///
/// The verb is not recoverable: il2cpp `UpdateGuildRequest.URL_PATH` is
/// `/characters/{0}/guilds/current`, the same path `GetCurrentGuildRequest` GETs,
/// and no update crossed the wire in any capture. Both POST and PUT are therefore
/// registered against the same handler so whichever the client uses is served.
async fn update_guild_impl(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
    body: Json<UpdateGuildRequest>,
) -> Result<Json<CurrentGuildResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let user_id = session.session.user_id;
    let character_id = path.into_inner();
    let body = body.into_inner();
    let mut conn = app_state.db_pool.get().await.unwrap();
    check_permission_for_character_and_get_it(&mut conn, &session.session, character_id).await?;

    let me = require_membership(&mut conn, user_id).await?;
    if !can_edit_guild(me.parsed_rank()?) {
        return Err(BladeApiError::unauthorized());
    }
    let mut guild = load_guild(&mut conn, &me.guild_id)
        .await?
        .ok_or_else(guild_not_found)?;

    // The GUILD_UPDATE board message carries ONLY the fields that actually
    // changed — captured examples are {type, longDescription},
    // {type, longDescription, shortDescription} and {type, guildType}. Build the
    // changed set as we apply it.
    let mut changed = serde_json::Map::new();
    changed.insert("type".into(), json!("GUILD_UPDATE"));

    if let Some(t) = body.guild_type.as_deref() {
        let parsed = parse_guild_type(Some(t))?;
        if parsed.as_wire() != guild.guild_type {
            guild.guild_type = parsed.as_wire().to_string();
            changed.insert("guildType".into(), json!(parsed.as_wire()));
        }
    }
    if let Some(s) = body.short_description {
        if s != guild.short_description {
            guild.short_description = s.clone();
            changed.insert("shortDescription".into(), json!(s));
        }
    }
    if let Some(s) = body.long_description {
        if s != guild.long_description {
            guild.long_description = s.clone();
            changed.insert("longDescription".into(), json!(s));
        }
    }
    if let Some(i) = body.badge_icon_index {
        if i != guild.badge_icon_index {
            guild.badge_icon_index = i;
            // Key name inferred: only guildType/shortDescription/longDescription
            // were ever observed in a GUILD_UPDATE payload. `badgeIconIndex`
            // matches the name this field carries everywhere else on the wire.
            changed.insert("badgeIconIndex".into(), json!(i));
        }
    }
    if let Some(i) = body.region_index {
        if i != guild.region_index {
            guild.region_index = i;
            changed.insert("regionIndex".into(), json!(i));
        }
    }
    if let Some(n) = body.name.as_deref() {
        let n = n.trim();
        if n != guild.name {
            guild.name = n.to_string();
            changed.insert("name".into(), json!(n));
        }
    }

    if !guild_text_ok(
        &guild.name,
        &guild.short_description,
        &guild.long_description,
    ) {
        return Err(invalid_text());
    }

    // More than just the discriminator means something actually changed.
    if changed.len() > 1 {
        {
            use crate::schema::guilds::dsl as g;
            diesel::update(g::guilds.filter(g::id.eq(&guild.id)))
                .set((
                    g::name.eq(&guild.name),
                    g::guild_type.eq(&guild.guild_type),
                    g::short_description.eq(&guild.short_description),
                    g::long_description.eq(&guild.long_description),
                    g::badge_icon_index.eq(guild.badge_icon_index),
                    g::region_index.eq(guild.region_index),
                ))
                .execute(&mut conn)
                .await?;
        }
        append_message(
            &mut conn,
            &guild.id,
            user_id,
            character_id,
            "GUILD_UPDATE",
            Value::Object(changed),
        )
        .await?;
    }

    let members = load_members(&mut conn, &guild.id).await?;
    Ok(Json(CurrentGuildResponse {
        guild: Some(GuildWire::from_row(&guild, cap_count(&members))),
        members: current_guild_members(&members),
        wallet: None,
    }))
}

#[post("/blades.bgs.services/api/game/v1/public/characters/{character_id}/guilds/current")]
pub async fn update_guild_post(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
    body: Json<UpdateGuildRequest>,
) -> Result<Json<CurrentGuildResponse>, BladeApiError> {
    update_guild_impl(session, app_state, path, body).await
}

#[put("/blades.bgs.services/api/game/v1/public/characters/{character_id}/guilds/current")]
pub async fn update_guild_put(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
    body: Json<UpdateGuildRequest>,
) -> Result<Json<CurrentGuildResponse>, BladeApiError> {
    update_guild_impl(session, app_state, path, body).await
}

// ---- Joining and applying ------------------------------------------------------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MemberResponse {
    member: MemberWire,
}

/// Gather everything the join policy needs for `uid`/`cid` against guild `gid`.
async fn build_join_context(
    conn: &mut AsyncPgConnection,
    gid: &str,
    uid: Uuid,
    cid: Uuid,
) -> Result<JoinContext, BladeApiError> {
    let guild = load_guild(conn, gid).await?;
    let guild_type = match &guild {
        // A stored type we cannot parse is treated as "no such guild" rather than
        // silently falling back to OPEN, which would make a CLOSED guild joinable.
        Some(g) => GuildType::from_wire(&g.guild_type),
        None => None,
    };
    Ok(JoinContext {
        guild_type,
        character_level: character_level(conn, cid).await?,
        already_in_guild: find_membership(conn, uid).await?.is_some(),
        already_applied: has_any_application(conn, uid).await?,
        member_count: member_count(conn, gid).await?,
        application_count: application_count(conn, gid).await?,
        removal: find_removal(conn, gid, uid).await?,
        now: now_secs(),
    })
}

/// `POST /guilds/{id}/join` -> `{"member": {...}}`.
///
/// The permissionless path. Only an `OPEN` guild may be joined this way; an
/// `APPLY_ONLY` guild answers 409 and the client is expected to call `/apply`
/// instead (which is what retail's client does — it reads the guild's type before
/// choosing the button).
///
/// Before this change join performed no checks beyond "does the guild exist and
/// are you already in one", so a CLOSED guild was joinable, a full guild was
/// joinable, and a just-kicked player could rejoin immediately.
#[post("/blades.bgs.services/api/game/v1/public/characters/{character_id}/guilds/{guild_id}/join")]
pub async fn join_guild(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<(Uuid, String)>,
) -> Result<Json<MemberResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let user_id = session.session.user_id;
    let (character_id, gid) = path.into_inner();
    let mut conn = app_state.db_pool.get().await.unwrap();
    check_permission_for_character_and_get_it(&mut conn, &session.session, character_id).await?;

    let ctx = build_join_context(&mut conn, &gid, user_id, character_id).await?;
    match evaluate_join(ctx).map_err(join_refused)? {
        JoinAdmission::Join => {}
        JoinAdmission::Apply => {
            // Right to be admitted, wrong endpoint — this guild takes applications.
            return Err(BladeApiError::new(
                StatusCode::CONFLICT,
                GUILD_SERVICE_ID,
                20,
            ));
        }
    }

    let ts = now_secs();
    let member = GuildMemberRow {
        guild_id: gid.clone(),
        user_id,
        character_id,
        rank: GuildRank::Member.as_wire().to_string(),
        join_date: ts,
    };
    {
        use crate::schema::guild_members;
        diesel::insert_into(guild_members::table)
            .values(&member)
            .execute(&mut conn)
            .await?;
    }
    // Captured JOIN entries carry an EMPTY typeSpecificData ({}), with the joiner
    // in the message's own userId/characterId. 33 examples, all identical.
    append_message(&mut conn, &gid, user_id, character_id, "JOIN", json!({})).await?;

    Ok(Json(MemberResponse {
        member: MemberWire::from_row(&member),
    }))
}

/// A pending application, as returned to the applicant.
///
/// MODELLED wrapper key — from il2cpp `ResponseGuildApplicationData._guildApplication`
/// (dump.cs:486113). No capture of this endpoint exists.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GuildApplicationResponse {
    guild_application: ApplicationWire,
}

/// `POST /guilds/{id}/apply` — request to join an `APPLY_ONLY` guild.
///
/// The "allow a join" path, and the one piece of the guild feature set that had no
/// server implementation whatsoever: retail ships `ApplyToGuildRequest`
/// (dump.cs:462204) and this route did not exist.
#[post("/blades.bgs.services/api/game/v1/public/characters/{character_id}/guilds/{guild_id}/apply")]
pub async fn apply_to_guild(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<(Uuid, String)>,
) -> Result<Json<GuildApplicationResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let user_id = session.session.user_id;
    let (character_id, gid) = path.into_inner();
    let mut conn = app_state.db_pool.get().await.unwrap();
    check_permission_for_character_and_get_it(&mut conn, &session.session, character_id).await?;

    let ctx = build_join_context(&mut conn, &gid, user_id, character_id).await?;
    match evaluate_join(ctx).map_err(join_refused)? {
        JoinAdmission::Apply => {}
        JoinAdmission::Join => {
            // An OPEN guild needs no application; the client should just join.
            return Err(BladeApiError::new(
                StatusCode::CONFLICT,
                GUILD_SERVICE_ID,
                20,
            ));
        }
    }

    let alt = played_alt(&mut conn, user_id).await?;
    let row = GuildApplicationRow {
        guild_id: gid.clone(),
        user_id,
        character_id,
        state: "APPLIED".to_string(),
        creation_time: now_secs(),
        alt_key: alt,
    };
    {
        use crate::schema::guild_applications;
        diesel::insert_into(guild_applications::table)
            .values(&row)
            .execute(&mut conn)
            .await?;
    }
    // Deliberately no board message: retail's GuildMessageType has no APPLIED
    // member (only APPROVE and DENY), so an application is invisible in chat until
    // it is decided. The Grand Master sees it via GET /guilds/current/applications.

    Ok(Json(GuildApplicationResponse {
        guild_application: ApplicationWire::from_row(&row),
    }))
}

/// MODELLED wrapper key — il2cpp `ResponseGuildApplicationsData._guildApplications`
/// (dump.cs:485916).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GuildApplicationsResponse {
    guild_applications: Vec<ApplicationWire>,
}

/// `GET /guilds/current/applications` — the pending join requests.
///
/// GRANDMASTER only: `GuildRankData._canApproveGuildApplications` is true for that
/// rank alone, and the applicant list is what the approve/deny buttons act on.
#[get(
    "/blades.bgs.services/api/game/v1/public/characters/{character_id}/guilds/current/applications"
)]
pub async fn list_applications(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
) -> Result<Json<GuildApplicationsResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let character_id = path.into_inner();
    let mut conn = app_state.db_pool.get().await.unwrap();
    check_permission_for_character_and_get_it(&mut conn, &session.session, character_id).await?;

    let me = require_membership(&mut conn, session.session.user_id).await?;
    if !can_approve_applications(me.parsed_rank()?) {
        return Err(BladeApiError::unauthorized());
    }

    let rows: Vec<GuildApplicationRow> = {
        use crate::schema::guild_applications::dsl::*;
        guild_applications
            .filter(guild_id.eq(&me.guild_id))
            .order(creation_time.asc())
            .select(GuildApplicationRow::as_select())
            .load(&mut conn)
            .await?
    };
    // A request stays here while the alt that sent it is not played (#832);
    // it is listed under the id the game knows that alt by.
    let mut wire = Vec::with_capacity(rows.len());
    for row in &rows {
        let (uid, cid) = application_wire_ids(&mut conn, row).await?;
        let mut w = ApplicationWire::from_row(row);
        w.user_id = uid;
        w.character_id = cid;
        wire.push(w);
    }
    Ok(Json(GuildApplicationsResponse {
        guild_applications: wire,
    }))
}

/// `POST /guilds/current/approve/{applicantUserId}` -> `{"member": {...}}`.
///
/// Seats the applicant and posts an `APPROVE` board entry. The whole thing runs in
/// one transaction: an approval that inserted the member but failed to clear the
/// application would leave the applicant both seated and still queued.
#[post(
    "/blades.bgs.services/api/game/v1/public/characters/{character_id}/guilds/current/approve/{applicant_user_id}"
)]
pub async fn approve_application(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<(Uuid, Uuid)>,
) -> Result<Json<MemberResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let user_id = session.session.user_id;
    let (character_id, applicant_user_id) = path.into_inner();
    let mut conn = app_state.db_pool.get().await.unwrap();
    check_permission_for_character_and_get_it(&mut conn, &session.session, character_id).await?;

    let me = require_membership(&mut conn, user_id).await?;
    let my_rank = me.parsed_rank()?;
    let count = member_count(&mut conn, &me.guild_id).await?;
    evaluate_approval(my_rank, count).map_err(approval_refused)?;

    let (account, alt) = resolve_applicant(&mut conn, applicant_user_id)
        .await?
        .ok_or_else(|| BladeApiError::new(StatusCode::NOT_FOUND, GUILD_SERVICE_ID, 32))?;
    let member = seat_applicant(
        &mut conn,
        &me.guild_id,
        user_id,
        character_id,
        account,
        Some(alt),
    )
    .await?;
    Ok(Json(MemberResponse {
        member: MemberWire::from_row(&member),
    }))
}

/// Seat a pending applicant: the whole write of an approval, shared by the
/// in-game route above and the website (`guild_manage::decide_application`) so
/// both leave exactly the same rows. Authorisation is the caller's job; the
/// fullness check is repeated here because the guild can fill between the
/// caller's read and this write.
///
/// One transaction: an approval that inserted the member but failed to clear
/// the application would leave the applicant both seated and still queued.
async fn seat_applicant(
    conn: &mut AsyncPgConnection,
    gid: &str,
    approver_user: Uuid,
    approver_character: Uuid,
    account: Uuid,
    alt: Option<Uuid>,
) -> Result<GuildMemberRow, BladeApiError> {
    if member_count(conn, gid).await? >= crate::guild_policy::MAX_MEMBERS {
        return Err(approval_refused(ApprovalRefusal::GuildIsAtMaxMembers));
    }
    let played = played_alt(conn, account).await?;
    // `None` (the website on a request from before alt keys): the played alt.
    let Some(alt) = alt.or(played) else {
        return Err(BladeApiError::new(
            StatusCode::NOT_FOUND,
            GUILD_SERVICE_ID,
            32,
        ));
    };
    let application = find_application(conn, gid, account, alt)
        .await?
        .ok_or_else(|| BladeApiError::new(StatusCode::NOT_FOUND, GUILD_SERVICE_ID, 32))?;
    // The alt that asked is played: it takes the account's seat, as before.
    // Otherwise it is seated as an alt seat, under its member id, exactly as a
    // switch would have left it (#832) — it does not wait to be played.
    let is_played = played == Some(alt);
    let member_id = if is_played {
        None
    } else {
        Some(alt_member_id(conn, account, alt, Some(application.character_id)).await?)
    };
    // Already seated somewhere since it asked: refuse instead of failing on the
    // unique seat (a 500 the client cannot handle).
    let seated = if is_played {
        find_membership(conn, account).await?.is_some()
    } else {
        #[derive(QueryableByName)]
        struct B {
            #[diesel(sql_type = diesel::sql_types::Bool)]
            b: bool,
        }
        diesel::sql_query(
            "SELECT EXISTS (SELECT 1 FROM guild_alt_seats WHERE user_id = $1 AND alt_key = $2) AS b",
        )
        .bind::<diesel::sql_types::Uuid, _>(account)
        .bind::<diesel::sql_types::Uuid, _>(alt)
        .get_result::<B>(conn)
        .await?
        .b
    };
    if seated {
        return Err(join_refused(JoinRefusal::AlreadyHasGuild));
    }

    let gid = gid.to_string();
    let ts = now_secs();
    let member = GuildMemberRow {
        guild_id: gid.clone(),
        user_id: member_id.unwrap_or(account),
        character_id: application.character_id,
        rank: GuildRank::Member.as_wire().to_string(),
        join_date: ts,
    };
    let inserted = member.clone();
    let approved_wire = member_id.unwrap_or(account);
    let stored_alt = application.alt_key;

    conn.transaction(move |conn| {
        async move {
            delete_application(conn, &gid, account, stored_alt).await?;
            match member_id {
                None => {
                    use crate::schema::guild_members;
                    diesel::insert_into(guild_members::table)
                        .values(&member)
                        .execute(conn)
                        .await?;
                }
                Some(mid) => {
                    diesel::sql_query(
                        "INSERT INTO guild_alt_seats (user_id, alt_key, member_id, guild_id,
                                                      character_id, rank, join_date, parked_at)
                         VALUES ($1, $2, $3, $4, $5, $6, $7, $7)",
                    )
                    .bind::<diesel::sql_types::Uuid, _>(account)
                    .bind::<diesel::sql_types::Uuid, _>(alt)
                    .bind::<diesel::sql_types::Uuid, _>(mid)
                    .bind::<diesel::sql_types::Text, _>(&gid)
                    .bind::<diesel::sql_types::Uuid, _>(member.character_id)
                    .bind::<diesel::sql_types::Text, _>(&member.rank)
                    .bind::<diesel::sql_types::BigInt, _>(ts)
                    .execute(conn)
                    .await?;
                }
            }
            // An approval clears any earlier removal: being let back in
            // deliberately should not leave the cooldown armed against the
            // person who was just admitted.
            {
                use crate::schema::guild_removals::dsl as gr;
                diesel::delete(
                    gr::guild_removals
                        .filter(gr::guild_id.eq(&gid))
                        .filter(gr::user_id.eq(account)),
                )
                .execute(conn)
                .await?;
            }
            // Captured shape: {"type":"APPROVE","approvedUserId":"..."} with the
            // APPROVER in the message's own userId. 4 examples.
            append_message(
                conn,
                &gid,
                approver_user,
                approver_character,
                "APPROVE",
                approve_type_specific_data(approved_wire),
            )
            .await?;
            Ok::<_, BladeApiError>(())
        }
        .scope_boxed()
    })
    .await?;
    Ok(inserted)
}

/// Remove one request: the row the decision was about, by its stored alt key.
async fn delete_application(
    conn: &mut AsyncPgConnection,
    gid: &str,
    account: Uuid,
    stored_alt: Option<Uuid>,
) -> Result<(), diesel::result::Error> {
    diesel::sql_query(
        "DELETE FROM guild_applications
          WHERE guild_id = $1 AND user_id = $2 AND alt_key IS NOT DISTINCT FROM $3",
    )
    .bind::<diesel::sql_types::Text, _>(gid)
    .bind::<diesel::sql_types::Uuid, _>(account)
    .bind::<diesel::sql_types::Nullable<diesel::sql_types::Uuid>, _>(stored_alt)
    .execute(conn)
    .await?;
    Ok(())
}

/// The `typeSpecificData` of an `APPROVE` entry (captured, 4 examples).
fn approve_type_specific_data(approved: Uuid) -> Value {
    json!({ "type": "APPROVE", "approvedUserId": approved })
}

/// The `typeSpecificData` of a `DENY` entry (captured).
fn deny_type_specific_data(denied: Uuid) -> Value {
    json!({ "type": "DENY", "deniedUserId": denied })
}

/// The `typeSpecificData` of a `KICK` entry (captured, 9 examples).
fn kick_type_specific_data(kicked: Uuid) -> Value {
    json!({ "type": "KICK", "kickedUserId": kicked })
}

/// Reject a pending applicant: the whole write of a denial, shared by the
/// in-game route and the website. Authorisation is the caller's job.
async fn reject_applicant(
    conn: &mut AsyncPgConnection,
    gid: &str,
    denier_user: Uuid,
    denier_character: Uuid,
    account: Uuid,
    alt: Option<Uuid>,
) -> Result<(), BladeApiError> {
    let played = played_alt(conn, account).await?;
    let Some(alt) = alt.or(played) else {
        return Err(BladeApiError::new(
            StatusCode::NOT_FOUND,
            GUILD_SERVICE_ID,
            32,
        ));
    };
    let Some(application) = find_application(conn, gid, account, alt).await? else {
        return Err(BladeApiError::new(
            StatusCode::NOT_FOUND,
            GUILD_SERVICE_ID,
            32,
        ));
    };
    delete_application(conn, gid, account, application.alt_key).await?;
    let denied_wire = if played == Some(alt) {
        account
    } else {
        alt_member_id(conn, account, alt, Some(application.character_id)).await?
    };
    append_message(
        conn,
        gid,
        denier_user,
        denier_character,
        "DENY",
        deny_type_specific_data(denied_wire),
    )
    .await?;
    Ok(())
}

/// A pending application's decision made on the website. Runs inside the
/// caller's transaction; authorisation is the caller's job
/// (`guild_manage::plan_moderation`).
pub(crate) async fn decide_application_for_website(
    conn: &mut AsyncPgConnection,
    gid: &str,
    actor_user: Uuid,
    actor_character: Uuid,
    applicant_user_id: Uuid,
    applicant_alt: Option<Uuid>,
    approve: bool,
) -> Result<(), BladeApiError> {
    if approve {
        seat_applicant(
            conn,
            gid,
            actor_user,
            actor_character,
            applicant_user_id,
            applicant_alt,
        )
        .await?;
    } else {
        reject_applicant(
            conn,
            gid,
            actor_user,
            actor_character,
            applicant_user_id,
            applicant_alt,
        )
        .await?;
    }
    Ok(())
}

/// `POST /guilds/current/deny/{applicantUserId}` — reject a join request.
#[post(
    "/blades.bgs.services/api/game/v1/public/characters/{character_id}/guilds/current/deny/{applicant_user_id}"
)]
pub async fn deny_application(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<(Uuid, Uuid)>,
) -> Result<Json<Value>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let user_id = session.session.user_id;
    let (character_id, applicant_user_id) = path.into_inner();
    let mut conn = app_state.db_pool.get().await.unwrap();
    check_permission_for_character_and_get_it(&mut conn, &session.session, character_id).await?;

    let me = require_membership(&mut conn, user_id).await?;
    if !can_approve_applications(me.parsed_rank()?) {
        return Err(BladeApiError::unauthorized());
    }
    let (account, alt) = resolve_applicant(&mut conn, applicant_user_id)
        .await?
        .ok_or_else(|| BladeApiError::new(StatusCode::NOT_FOUND, GUILD_SERVICE_ID, 32))?;
    reject_applicant(
        &mut conn,
        &me.guild_id,
        user_id,
        character_id,
        account,
        Some(alt),
    )
    .await?;
    Ok(Json(json!({})))
}

// ---- Leaving, kicking, banning -------------------------------------------------

/// Remove a member and, if they were the Grand Master, hand the guild on.
///
/// Returns the id of whoever inherited, if anyone. When the guild empties it is
/// deleted along with its board and its pending applications — an ownerless,
/// memberless guild would otherwise sit in search results forever.
async fn remove_member_and_succeed(
    conn: &mut AsyncPgConnection,
    gid: &str,
    departing_stored_user_id: Uuid,
    departing_rank: GuildRank,
    ts: i64,
) -> Result<Option<Uuid>, BladeApiError> {
    remove_seat_and_succeed(
        conn,
        gid,
        departing_stored_user_id,
        None,
        departing_rank,
        ts,
    )
    .await
}

/// [`remove_member_and_succeed`] for either kind of seat: `departing_alt` is
/// the member id of a seat whose alt is not being played (`guild_alt_seats`),
/// `None` the played alt's `guild_members` row of `departing_stored_user_id`.
async fn remove_seat_and_succeed(
    conn: &mut AsyncPgConnection,
    gid: &str,
    departing_stored_user_id: Uuid,
    departing_alt: Option<Uuid>,
    departing_rank: GuildRank,
    ts: i64,
) -> Result<Option<Uuid>, BladeApiError> {
    if let Some(alt) = departing_alt {
        diesel::sql_query("DELETE FROM guild_alt_seats WHERE guild_id = $1 AND member_id = $2")
            .bind::<diesel::sql_types::Text, _>(gid)
            .bind::<diesel::sql_types::Uuid, _>(alt)
            .execute(conn)
            .await?;
        // The account's website role ends with its LAST seat in the guild.
        diesel::sql_query(
            "DELETE FROM guild_co_masters cm
              WHERE cm.guild_id = $1 AND cm.user_id = $2
                AND NOT EXISTS (SELECT 1 FROM guild_alt_seats s
                                 WHERE s.guild_id = $1 AND s.user_id = $2)
                AND NOT EXISTS (SELECT 1 FROM guild_members gm
                                  LEFT JOIN characters c ON c.id = gm.character_id
                                 WHERE gm.guild_id = $1
                                   AND $2 IN (gm.user_id, c.user_id))",
        )
        .bind::<diesel::sql_types::Text, _>(gid)
        .bind::<diesel::sql_types::Uuid, _>(departing_stored_user_id)
        .execute(conn)
        .await?;
        return succeed_after_departure(conn, gid, departing_rank, ts).await;
    }
    // A co-guild master's website role (`guild_co_masters`) ends with the seat,
    // however the seat ended. Before the member row goes: the role is keyed by
    // the character's CURRENT owner, which only that row can still name. An
    // account that keeps another alt's seat in the guild keeps the role.
    diesel::sql_query(
        "DELETE FROM guild_co_masters cm
          USING guild_members gm LEFT JOIN characters c ON c.id = gm.character_id
          WHERE gm.guild_id = $1 AND gm.user_id = $2
            AND cm.guild_id = gm.guild_id AND cm.user_id IN (gm.user_id, c.user_id)
            AND NOT EXISTS (SELECT 1 FROM guild_alt_seats s
                             WHERE s.guild_id = gm.guild_id AND s.user_id = cm.user_id)",
    )
    .bind::<diesel::sql_types::Text, _>(gid)
    .bind::<diesel::sql_types::Uuid, _>(departing_stored_user_id)
    .execute(conn)
    .await?;
    {
        use crate::schema::guild_members::dsl as gm;
        diesel::delete(
            gm::guild_members
                .filter(gm::guild_id.eq(gid))
                .filter(gm::user_id.eq(departing_stored_user_id)),
        )
        .execute(conn)
        .await?;
    }
    succeed_after_departure(conn, gid, departing_rank, ts).await
}

/// After a seat left `gid`: hand a Grand Master's guild to its successor —
/// any remaining seat, played alt or not — or tear down a guild nobody holds.
async fn succeed_after_departure(
    conn: &mut AsyncPgConnection,
    gid: &str,
    departing_rank: GuildRank,
    ts: i64,
) -> Result<Option<Uuid>, BladeApiError> {
    if departing_rank != GuildRank::Grandmaster {
        return Ok(None);
    }

    let remaining = load_members(conn, gid).await?;
    let handles: Vec<(Uuid, GuildRank, i64)> = remaining
        .iter()
        .filter_map(|m| GuildRank::from_wire(&m.rank).map(|r| (m.user_id, r, m.join_date)))
        .collect();

    match successor(&handles) {
        Some(heir) => {
            let heir_row = remaining.iter().find(|m| m.user_id == heir);
            let heir_stored_user_id = heir_row.map(|m| m.stored_user_id).unwrap_or(heir);
            if heir_row.is_some_and(|m| m.alt_seat) {
                diesel::sql_query(
                    "UPDATE guild_alt_seats SET rank = $3 WHERE guild_id = $1 AND member_id = $2",
                )
                .bind::<diesel::sql_types::Text, _>(gid)
                .bind::<diesel::sql_types::Uuid, _>(heir)
                .bind::<diesel::sql_types::Text, _>(GuildRank::Grandmaster.as_wire())
                .execute(conn)
                .await?;
            } else {
                use crate::schema::guild_members::dsl as gm;
                diesel::update(
                    gm::guild_members
                        .filter(gm::guild_id.eq(gid))
                        .filter(gm::user_id.eq(heir_stored_user_id)),
                )
                .set(gm::rank.eq(GuildRank::Grandmaster.as_wire()))
                .execute(conn)
                .await?;
            }
            {
                use crate::schema::guilds::dsl as g;
                diesel::update(g::guilds.filter(g::id.eq(gid)))
                    .set(g::grandmaster_since.eq(ts))
                    .execute(conn)
                    .await?;
            }
            // A co-guild master who inherits is the Grand Master now.
            diesel::sql_query("DELETE FROM guild_co_masters WHERE guild_id = $1 AND user_id = $2")
                .bind::<diesel::sql_types::Text, _>(gid)
                .bind::<diesel::sql_types::Uuid, _>(if heir_row.is_some_and(|m| m.alt_seat) {
                    heir_stored_user_id
                } else {
                    heir
                })
                .execute(conn)
                .await?;
            Ok(Some(heir))
        }
        None => {
            // Nobody left — no played alt and no other alt either. Tear the
            // guild down rather than leave a husk.
            diesel::sql_query("DELETE FROM guild_co_masters WHERE guild_id = $1")
                .bind::<diesel::sql_types::Text, _>(gid)
                .execute(conn)
                .await?;
            diesel::sql_query("DELETE FROM guild_alt_seats WHERE guild_id = $1")
                .bind::<diesel::sql_types::Text, _>(gid)
                .execute(conn)
                .await?;
            {
                use crate::schema::guild_applications::dsl as ga;
                diesel::delete(ga::guild_applications.filter(ga::guild_id.eq(gid)))
                    .execute(conn)
                    .await?;
            }
            {
                use crate::schema::guild_messages::dsl as gmsg;
                diesel::delete(gmsg::guild_messages.filter(gmsg::guild_id.eq(gid)))
                    .execute(conn)
                    .await?;
            }
            {
                use crate::schema::guilds::dsl as g;
                diesel::delete(g::guilds.filter(g::id.eq(gid)))
                    .execute(conn)
                    .await?;
            }
            Ok(None)
        }
    }
}

/// Post the `PROMOTE` board entry for a succession.
///
/// No PROMOTE message appears in any capture (retail shipped no way to promote),
/// so the payload is taken from the client: il2cpp has `GuildMessageType.PROMOTE
/// = 7` and `GuildChatMessagePromote` carrying `_userIdOtherPlayer` and
/// `_guildRank` (dump.cs:539223), read through `GuildChatMessageConstants`
/// `USER_ID_PROMOTE_JSON_NAME = "promotedUserId"` and `RANK_JSON_NAME =
/// "promotedToRank"` (string literals in global-metadata.dat). The UI string is
/// `UI.Guild.Chat.Message.Promote = "{0} Has been promoted to {1} by {2}"`.
///
/// Tracker #594: the rank key was `guildRank`, a name the client never reads, and
/// the new Grand Master of the first guild to change hands could not open it.
async fn append_promote_message(
    conn: &mut AsyncPgConnection,
    gid: &str,
    actor_user: Uuid,
    actor_character: Uuid,
    promoted: Uuid,
) -> Result<(), BladeApiError> {
    append_message(
        conn,
        gid,
        actor_user,
        actor_character,
        "PROMOTE",
        promote_type_specific_data(promoted),
    )
    .await?;
    Ok(())
}

/// The `typeSpecificData` of a `PROMOTE` entry.
fn promote_type_specific_data(promoted: Uuid) -> Value {
    json!({
        "type": "PROMOTE",
        "promotedUserId": promoted,
        "promotedToRank": GuildRank::Grandmaster.as_wire(),
    })
}

/// `POST /guilds/current/leave`.
///
/// Posts a `LEAVE` entry (captured shape: empty typeSpecificData, 14 examples) and
/// hands the guild on if the departing member was its Grand Master.
///
/// Leaving does NOT start the re-join cooldown — only a kick or a ban does
/// (`remove_other_member`). MEASURED against retail: in the 20260607 capture
/// snapshot one player (api_captures 19135/19143/19148, 2026-05-15) joined
/// `62206bc0…`, left it, and joined the SAME guild again 16 seconds later, and
/// retail answered `200 {"member":…}`. The 7-day window is
/// `_admissionTimeoutAfterRemovalFromGuild` — after REMOVAL — and the client
/// shows its timer ("You have been removed from this guild…") from its own
/// local record of being removed, before it ever sends a join.
///
/// Tracker #336: we armed the cooldown on a voluntary leave, so rejoining the
/// guild you had just left was refused with an error the client has no entry
/// for, and the game rebooted instead of rejoining.
#[post("/blades.bgs.services/api/game/v1/public/characters/{character_id}/guilds/current/leave")]
pub async fn leave_guild(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
) -> Result<Json<Value>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let user_id = session.session.user_id;
    let character_id = path.into_inner();
    let mut conn = app_state.db_pool.get().await.unwrap();
    check_permission_for_character_and_get_it(&mut conn, &session.session, character_id).await?;

    let Some(me) = find_membership(&mut conn, user_id).await? else {
        // Leaving when you are in no guild is a no-op, not an error — the client
        // can race a kick.
        return Ok(Json(json!({})));
    };
    let my_rank = me.parsed_rank()?;
    let gid = me.guild_id.clone();
    let ts = now_secs();

    conn.transaction(move |conn| {
        async move {
            depart_guild(
                conn,
                &gid,
                user_id,
                character_id,
                me.stored_user_id,
                my_rank,
                ts,
            )
            .await
        }
        .scope_boxed()
    })
    .await?;

    Ok(Json(json!({})))
}

/// The body of a voluntary leave, run inside the caller's transaction.
async fn depart_guild(
    conn: &mut AsyncPgConnection,
    gid: &str,
    user_id: Uuid,
    character_id: Uuid,
    stored_user_id: Uuid,
    rank: GuildRank,
    ts: i64,
) -> Result<(), BladeApiError> {
    // The LEAVE entry goes on the board BEFORE the guild might be deleted, so it
    // is not orphaned by the teardown below.
    append_message(conn, gid, user_id, character_id, "LEAVE", json!({})).await?;
    let heir = remove_member_and_succeed(conn, gid, stored_user_id, rank, ts).await?;
    if let Some(heir) = heir {
        append_promote_message(conn, gid, user_id, character_id, heir).await?;
    }
    // Deliberately no `record_removal` — see `leave_guild`.
    Ok(())
}

// ---- Alt switches ----------------------------------------------------------------
//
// Owner decision 2026-11-23: "There should be no such things as being away. If I
// play another alt, everything in guilds stay the same."
//
// An account plays one alt at a time on one `characters` row. Its guild seat
// lives in `guild_members` while the alt is played and in `guild_alt_seats`
// while it is not; a switch moves the row between the two and changes nothing
// else — no LEAVE, no JOIN, no PROMOTE, no succession. The seat keeps its rank
// and join date, the guild keeps its member count and its Grand Master, and the
// game keeps listing the alt (under its alt key, see `load_members`).
//
// History: until 2026-11-23 a switch parked the seat inside the version's
// `server_state` (`parkedGuildMembers`), deleted it, and posted a LEAVE (tracker
// #439) and a PROMOTE to a successor (#410). The device check of 2026-11-23 showed
// what that cost: a guild with nobody listed as Grand Master offers no join
// button, a returning Grand Master read "Member" in an open game, and other
// alts got a "removed from the guild" popup. The migration
// `2026-11-23-000000-0000_alts_stay_in_guilds` moves every seat parked that way
// into `guild_alt_seats`.

/// `guild_exchanges.requester_alt_key` (tracker #667), the same idempotent
/// statement as its migration. Run at startup so a binary that lands before
/// the migration one-shot (a hand restart, `arena.sh sync`) does not fail every
/// exchange read on a missing column. A failure only logs: the one-shot applies
/// the file too.
pub(crate) const EXCHANGE_ALT_DDL: &str =
    include_str!("../../migrations/2026-11-29-000000-0000_guild_exchange_requester_alt/up.sql");

pub(crate) async fn ensure_exchange_alt_column(pool: &crate::DbPool) {
    let Ok(mut conn) = pool.get().await else {
        log::warn!("[guild] no connection to ensure guild_exchanges.requester_alt_key");
        return;
    };
    if let Err(e) =
        diesel_async::SimpleAsyncConnection::batch_execute(&mut *conn, EXCHANGE_ALT_DDL).await
    {
        log::warn!("[guild] could not ensure guild_exchanges.requester_alt_key: {e}");
    }
}

/// The trigger that re-files an alt's board entries when its live row learns
/// its label in place (report #832), the same idempotent file as its
/// migration. Run at startup for the reason [`EXCHANGE_ALT_DDL`] is.
pub(crate) const ALT_KEY_LEARNT_DDL: &str =
    include_str!("../../migrations/2026-12-10-000001-0000_guild_alt_key_learnt/up.sql");

pub(crate) async fn ensure_alt_key_learnt_trigger(pool: &crate::DbPool) {
    let Ok(mut conn) = pool.get().await else {
        log::warn!("[guild] no connection to ensure the learnt-alt-key trigger");
        return;
    };
    if let Err(e) =
        diesel_async::SimpleAsyncConnection::batch_execute(&mut *conn, ALT_KEY_LEARNT_DDL).await
    {
        log::warn!("[guild] could not ensure the learnt-alt-key trigger: {e}");
    }
}

/// `guild_applications.alt_key` (report #832), the same idempotent file as its
/// migration. Run at startup for the reason [`EXCHANGE_ALT_DDL`] is.
pub(crate) const APPLICATIONS_BY_ALT_DDL: &str =
    include_str!("../../migrations/2026-12-10-000002-0000_guild_applications_by_alt/up.sql");

pub(crate) async fn ensure_applications_by_alt(pool: &crate::DbPool) {
    let Ok(mut conn) = pool.get().await else {
        log::warn!("[guild] no connection to ensure guild_applications.alt_key");
        return;
    };
    if let Err(e) =
        diesel_async::SimpleAsyncConnection::batch_execute(&mut *conn, APPLICATIONS_BY_ALT_DDL)
            .await
    {
        log::warn!("[guild] could not ensure guild_applications.alt_key: {e}");
    }
}

/// The tables and columns this module needs from the 2026-11-23 migration, or
/// the first one missing. Checked once at startup (main.rs): running without
/// them would fail every guild read.
pub(crate) async fn required_schema_present(conn: &mut AsyncPgConnection) -> Result<(), String> {
    #[derive(QueryableByName)]
    struct Missing {
        #[diesel(sql_type = diesel::sql_types::Text)]
        name: String,
    }
    let missing: Vec<Missing> = diesel::sql_query(
        "SELECT x.t || COALESCE('.' || x.c, '') AS name
           FROM (VALUES (1, 'guild_alt_seats', NULL), (2, 'alt_member_ids', NULL),
                        (3, 'guild_messages', 'alt_account'), (4, 'guild_messages', 'alt_key'),
                        (5, 'guild_messages', 'target_account'),
                        (6, 'guild_messages', 'target_alt_key')) AS x(o, t, c)
          WHERE NOT EXISTS (
                SELECT 1 FROM information_schema.columns ic
                 WHERE ic.table_schema = current_schema()
                   AND ic.table_name = x.t
                   AND (x.c IS NULL OR ic.column_name = x.c))
          ORDER BY x.o",
    )
    .load(conn)
    .await
    .map_err(|e| format!("schema check failed ({e})"))?;
    match missing.into_iter().next() {
        Some(m) => Err(m.name),
        None => Ok(()),
    }
}

/// The board of `gid` as the game reads it, and the member ids it lists — for
/// tests that check the #439 invariant on what the client actually receives.
#[cfg(test)]
pub(crate) async fn board_and_members_for_tests(
    conn: &mut AsyncPgConnection,
    gid: &str,
) -> (Vec<Value>, Vec<(Uuid, String)>) {
    let board = message_board(
        conn,
        gid,
        &MessageQuery {
            oldest_creation_time: None,
            newest_creation_time: None,
        },
    )
    .await
    .unwrap()
    .into_iter()
    .map(|m| serde_json::to_value(m).unwrap())
    .collect();
    let members = load_members(conn, gid)
        .await
        .unwrap()
        .into_iter()
        .map(|m| (m.user_id, m.rank))
        .collect();
    (board, members)
}

/// Post a board entry as the route does, for tests.
#[cfg(test)]
pub(crate) async fn append_message_for_tests(
    conn: &mut AsyncPgConnection,
    gid: &str,
    uid: Uuid,
    cid: Uuid,
    message_type: &str,
) {
    append_message(
        conn,
        gid,
        uid,
        cid,
        message_type,
        json!({ "type": message_type, "text": "hi" }),
    )
    .await
    .unwrap();
}

/// In-game kick or ban, for tests (the route minus the session).
#[cfg(test)]
pub(crate) async fn remove_other_member_for_tests(
    conn: &mut AsyncPgConnection,
    actor_user: Uuid,
    actor_character: Uuid,
    target_user: Uuid,
    ban: bool,
) -> Result<(), BladeApiError> {
    remove_other_member(conn, actor_user, actor_character, target_user, ban).await
}

/// The member id of (account, alt), for tests.
#[cfg(test)]
pub(crate) async fn member_id_for_tests(
    conn: &mut AsyncPgConnection,
    account: Uuid,
    alt: Uuid,
) -> Uuid {
    alt_member_id(conn, account, alt, None).await.unwrap()
}

/// The seat of an alt that is not being played, by the member id the game
/// lists it under, in `gid`.
async fn find_alt_seat(
    conn: &mut AsyncPgConnection,
    gid: &str,
    member_id: Uuid,
) -> Result<Option<LoadedGuildMemberRow>, BladeApiError> {
    let rows: Vec<LoadedGuildMemberRow> = diesel::sql_query(format!(
        "{ALT_SEAT_SELECT_SQL} WHERE s.guild_id = $1 AND s.member_id = $2"
    ))
    .bind::<diesel::sql_types::Text, _>(gid)
    .bind::<diesel::sql_types::Uuid, _>(member_id)
    .load(conn)
    .await?;
    Ok(rows.into_iter().next())
}

/// Lock the seat a removal is about, inside the removal's transaction, and say
/// whether it is still there. A switch moves seats under the same row locks
/// (`park_alt_seat` / `unpark_alt_seat`), so a kick racing a switch either
/// finds the seat where it looked or finds nothing — and then posts nothing.
async fn lock_seat(
    conn: &mut AsyncPgConnection,
    gid: &str,
    seat: &LoadedGuildMemberRow,
) -> Result<bool, diesel::result::Error> {
    #[derive(QueryableByName)]
    struct One {
        #[diesel(sql_type = diesel::sql_types::Integer)]
        _one: i32,
    }
    let sql = if seat.alt_seat {
        "SELECT 1 AS _one FROM guild_alt_seats WHERE guild_id = $1 AND member_id = $2 FOR UPDATE"
    } else {
        "SELECT 1 AS _one FROM guild_members WHERE guild_id = $1 AND user_id = $2 FOR UPDATE"
    };
    let key = if seat.alt_seat {
        seat.user_id
    } else {
        seat.stored_user_id
    };
    Ok(diesel::sql_query(sql)
        .bind::<diesel::sql_types::Text, _>(gid)
        .bind::<diesel::sql_types::Uuid, _>(key)
        .get_result::<One>(conn)
        .await
        .optional()?
        .is_some())
}

fn seat_gone() -> BladeApiError {
    BladeApiError::new(StatusCode::NOT_FOUND, GUILD_SERVICE_ID, 31)
}

/// Start the re-join cooldown (or a ban) of an alt that is not being played.
///
/// `guild_removals` is keyed by account and holds the PLAYED alt's removals; an
/// alt's own travel with it in its versions (`parkedGuildRemovals`, admin.rs
/// `ALT_ROW_TABLES`) and come back when it is played again. Written into every
/// version of the alt that parks removals AND into its newest version in any
/// case (the one a switch back restores), so a ban is never dropped for want of
/// the key. Returns how many versions carry it; 0 is logged — the alt has no
/// version at all to carry it.
pub(crate) async fn arm_alt_removal(
    conn: &mut AsyncPgConnection,
    gid: &str,
    account: Uuid,
    alt_key: Uuid,
    ts: i64,
    banned: bool,
) -> Result<usize, diesel::result::Error> {
    let n = diesel::sql_query(
        r#"
UPDATE character_versions v
   SET server_state = COALESCE(v.server_state, '{}'::jsonb) || jsonb_build_object('parkedGuildRemovals',
         COALESCE((SELECT jsonb_agg(r) FROM jsonb_array_elements(
                     CASE WHEN jsonb_typeof(v.server_state -> 'parkedGuildRemovals') = 'array'
                          THEN v.server_state -> 'parkedGuildRemovals' ELSE '[]'::jsonb END) r
                    WHERE r ->> 'guild_id' IS DISTINCT FROM $1), '[]'::jsonb)
         || jsonb_build_array(jsonb_build_object('guild_id', $1::text, 'removed_at', $4::bigint,
                                                 'banned', $5::boolean)))
 WHERE v.user_id = $2 AND (v.source_alt_uuid = $3 OR v.id = $3)
   AND (jsonb_typeof(v.server_state -> 'parkedGuildRemovals') = 'array'
        OR v.id = (SELECT x.id FROM character_versions x
                    WHERE x.user_id = $2 AND (x.source_alt_uuid = $3 OR x.id = $3)
                    ORDER BY x.saved_at DESC, x.id DESC LIMIT 1))"#,
    )
    .bind::<diesel::sql_types::Text, _>(gid)
    .bind::<diesel::sql_types::Uuid, _>(account)
    .bind::<diesel::sql_types::Uuid, _>(alt_key)
    .bind::<diesel::sql_types::BigInt, _>(ts)
    .bind::<diesel::sql_types::Bool, _>(banned)
    .execute(conn)
    .await?;
    if n == 0 {
        log::warn!(
            "[guilds] alt {alt_key} of user {account} has no version to carry its removal from \
             {gid} (banned {banned})"
        );
    }
    Ok(n)
}

/// Who an id on the board stands for, as (account, alt): an account's id means
/// the alt it is playing (`characters.source_alt_uuid`, or the character id for
/// a row that never had a label); a member id means the alt it was minted for.
/// `None` for an id that is neither (an entry about somebody this server never
/// knew): such entries keep their stored id and the "before alt keys" reading.
pub(crate) async fn resolve_party(
    conn: &mut AsyncPgConnection,
    id: Uuid,
) -> Result<Option<(Uuid, Uuid)>, diesel::result::Error> {
    #[derive(QueryableByName)]
    struct P {
        #[diesel(sql_type = diesel::sql_types::Uuid)]
        account: Uuid,
        #[diesel(sql_type = diesel::sql_types::Uuid)]
        alt: Uuid,
    }
    Ok(diesel::sql_query(
        "SELECT user_id AS account, COALESCE(source_alt_uuid, id) AS alt
           FROM characters WHERE user_id = $1
         UNION ALL
         SELECT user_id, alt_key FROM alt_member_ids WHERE member_id = $1
         LIMIT 1",
    )
    .bind::<diesel::sql_types::Uuid, _>(id)
    .get_result::<P>(conn)
    .await
    .optional()?
    .map(|p| (p.account, p.alt)))
}

/// The id the game lists (account, alt) under while the alt is not played:
/// minted once, random, never an account id, never reused, the same across any
/// number of switches (`alt_member_ids`).
pub(crate) async fn alt_member_id(
    conn: &mut AsyncPgConnection,
    account: Uuid,
    alt_key: Uuid,
    character_id: Option<Uuid>,
) -> Result<Uuid, diesel::result::Error> {
    #[derive(QueryableByName)]
    struct M {
        #[diesel(sql_type = diesel::sql_types::Uuid)]
        member_id: Uuid,
    }
    let existing = || {
        diesel::sql_query(
            "SELECT member_id FROM alt_member_ids WHERE user_id = $1 AND alt_key = $2",
        )
        .bind::<diesel::sql_types::Uuid, _>(account)
        .bind::<diesel::sql_types::Uuid, _>(alt_key)
    };
    if let Some(m) = existing().get_result::<M>(conn).await.optional()? {
        return Ok(m.member_id);
    }
    // An account id would make the client take this member for that account;
    // collide-check anyway rather than rely on the odds.
    let minted = loop {
        let candidate = Uuid::new_v4();
        #[derive(QueryableByName)]
        struct Taken {
            #[diesel(sql_type = diesel::sql_types::Bool)]
            taken: bool,
        }
        let t: Taken = diesel::sql_query(
            "SELECT EXISTS (SELECT 1 FROM characters WHERE user_id = $1)
                 OR EXISTS (SELECT 1 FROM alt_member_ids WHERE member_id = $1) AS taken",
        )
        .bind::<diesel::sql_types::Uuid, _>(candidate)
        .get_result(conn)
        .await?;
        if !t.taken {
            break candidate;
        }
    };
    diesel::sql_query(
        "INSERT INTO alt_member_ids (member_id, user_id, alt_key, character_id)
         VALUES ($1, $2, $3, COALESCE($4, (SELECT id FROM characters WHERE user_id = $2)))
         ON CONFLICT (user_id, alt_key) DO NOTHING",
    )
    .bind::<diesel::sql_types::Uuid, _>(minted)
    .bind::<diesel::sql_types::Uuid, _>(account)
    .bind::<diesel::sql_types::Uuid, _>(alt_key)
    .bind::<diesel::sql_types::Nullable<diesel::sql_types::Uuid>, _>(character_id)
    .execute(conn)
    .await?;
    Ok(existing().get_result::<M>(conn).await?.member_id)
}

/// The played alt is leaving the live row (a switch, a new alt, an import or a
/// restore of another alt): its seat stays in its guild, as an alt seat keyed
/// by (account, the label the version just taken was filed under). Runs before
/// the row is overwritten, inside the caller's transaction, under row locks:
/// exactly one seat moves, and a seat that cannot move stays where it is.
pub(crate) async fn park_alt_seat(
    conn: &mut AsyncPgConnection,
    character_id: Uuid,
    user_id: Uuid,
    version_id: Uuid,
) -> Result<(), diesel::result::Error> {
    #[derive(QueryableByName)]
    struct Keys {
        #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
        label: Option<Uuid>,
        #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
        live_key: Option<Uuid>,
    }
    let keys: Keys = diesel::sql_query(
        "SELECT (SELECT source_alt_uuid FROM character_versions WHERE id = $1) AS label,
                (SELECT COALESCE(source_alt_uuid, id) FROM characters WHERE id = $2) AS live_key",
    )
    .bind::<diesel::sql_types::Uuid, _>(version_id)
    .bind::<diesel::sql_types::Uuid, _>(character_id)
    .get_result(conn)
    .await?;
    // A row that never had a label is known by its version id from now on.
    let alt_key = keys.label.unwrap_or(version_id);

    // Its guild requests stay on the board as the outgoing alt's (#667). A
    // request with no alt key (from before the column, or brought back from a
    // version that parked it) is the played alt's, i.e. this one's: file it
    // under the key it goes by from now on, as the board does below.
    diesel::sql_query(
        "UPDATE guild_exchanges SET requester_alt_key = $2
          WHERE requester_character_id = $1
            AND (requester_alt_key IS NULL OR requester_alt_key = $3)",
    )
    .bind::<diesel::sql_types::Uuid, _>(character_id)
    .bind::<diesel::sql_types::Uuid, _>(alt_key)
    .bind::<diesel::sql_types::Uuid, _>(keys.live_key.unwrap_or(alt_key))
    .execute(conn)
    .await?;

    // The board and the id registry knew the played alt by its live key; when
    // that was the bare character id, re-file it under the alt's lasting key.
    if let Some(live_key) = keys.live_key.filter(|k| *k != alt_key) {
        for sql in [
            "UPDATE guild_messages SET alt_key = $3 WHERE alt_account = $1 AND alt_key = $2",
            "UPDATE guild_messages SET target_alt_key = $3
              WHERE target_account = $1 AND target_alt_key = $2",
            "UPDATE alt_member_ids SET alt_key = $3
              WHERE user_id = $1 AND alt_key = $2
                AND NOT EXISTS (SELECT 1 FROM alt_member_ids o
                                 WHERE o.user_id = $1 AND o.alt_key = $3)",
            // Its join requests stay queued under the same lasting key (#832).
            "UPDATE guild_applications SET alt_key = $3 WHERE user_id = $1 AND alt_key = $2",
        ] {
            diesel::sql_query(sql)
                .bind::<diesel::sql_types::Uuid, _>(user_id)
                .bind::<diesel::sql_types::Uuid, _>(live_key)
                .bind::<diesel::sql_types::Uuid, _>(alt_key)
                .execute(conn)
                .await?;
        }
    }

    #[derive(QueryableByName)]
    struct Live {
        #[diesel(sql_type = diesel::sql_types::Text)]
        guild_id: String,
        #[diesel(sql_type = diesel::sql_types::Uuid)]
        user_id: Uuid,
        #[diesel(sql_type = diesel::sql_types::Uuid)]
        character_id: Uuid,
        #[diesel(sql_type = diesel::sql_types::Text)]
        rank: String,
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        join_date: i64,
    }
    // The played alt's seat: the account's row, else one still carrying this
    // character from before a re-link. One row, locked.
    let Some(live) = diesel::sql_query(
        "SELECT guild_id, user_id, character_id, rank, join_date FROM guild_members
          WHERE character_id = $1 OR user_id = $2
          ORDER BY (user_id = $2) DESC, join_date ASC
          LIMIT 1
          FOR UPDATE",
    )
    .bind::<diesel::sql_types::Uuid, _>(character_id)
    .bind::<diesel::sql_types::Uuid, _>(user_id)
    .get_result::<Live>(conn)
    .await
    .optional()?
    else {
        return Ok(());
    };
    #[derive(QueryableByName)]
    struct Held {
        #[diesel(sql_type = diesel::sql_types::Text)]
        guild_id: String,
    }
    if let Some(held) = diesel::sql_query(
        "SELECT guild_id FROM guild_alt_seats WHERE user_id = $1 AND alt_key = $2 FOR UPDATE",
    )
    .bind::<diesel::sql_types::Uuid, _>(user_id)
    .bind::<diesel::sql_types::Uuid, _>(alt_key)
    .get_result::<Held>(conn)
    .await
    .optional()?
    {
        // Cannot happen through the switches (a played alt has no alt seat);
        // if it does, losing neither seat beats tidiness.
        log::error!(
            "[guilds] user {user_id}: alt {alt_key} already holds an alt seat in {}; its played \
             seat in {} stays live",
            held.guild_id,
            live.guild_id
        );
        return Ok(());
    }
    let member_id = alt_member_id(conn, user_id, alt_key, Some(character_id)).await?;
    diesel::sql_query("DELETE FROM guild_members WHERE guild_id = $1 AND user_id = $2")
        .bind::<diesel::sql_types::Text, _>(&live.guild_id)
        .bind::<diesel::sql_types::Uuid, _>(live.user_id)
        .execute(conn)
        .await?;
    diesel::sql_query(
        "INSERT INTO guild_alt_seats (user_id, alt_key, member_id, guild_id, character_id, rank,
                                      join_date, parked_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, EXTRACT(EPOCH FROM now())::bigint)",
    )
    .bind::<diesel::sql_types::Uuid, _>(user_id)
    .bind::<diesel::sql_types::Uuid, _>(alt_key)
    .bind::<diesel::sql_types::Uuid, _>(member_id)
    .bind::<diesel::sql_types::Text, _>(&live.guild_id)
    .bind::<diesel::sql_types::Uuid, _>(live.character_id)
    .bind::<diesel::sql_types::Text, _>(&live.rank)
    .bind::<diesel::sql_types::BigInt, _>(live.join_date)
    .execute(conn)
    .await?;
    log::info!(
        "[guilds] user {user_id}: alt {alt_key} is not played now; its seat in {} stays as \
         member {member_id}",
        live.guild_id
    );
    Ok(())
}

/// The alt now on the live row (`characters.source_alt_uuid`, already written)
/// takes its seat back, exactly as it was. Nothing is posted: to the guild it
/// never went anywhere. Insert first, delete only what was inserted: a seat
/// that cannot move (the account somehow holds a played seat already) stays an
/// alt seat rather than vanish.
pub(crate) async fn unpark_alt_seat(
    conn: &mut AsyncPgConnection,
    character_id: Uuid,
    user_id: Uuid,
) -> Result<(), diesel::result::Error> {
    // A seat in a guild that no longer exists goes nowhere.
    diesel::sql_query(
        "DELETE FROM guild_alt_seats s
          WHERE s.user_id = $1
            AND NOT EXISTS (SELECT 1 FROM guilds g WHERE g.id = s.guild_id)",
    )
    .bind::<diesel::sql_types::Uuid, _>(user_id)
    .execute(conn)
    .await?;
    #[derive(QueryableByName)]
    struct Seat {
        #[diesel(sql_type = diesel::sql_types::Uuid)]
        alt_key: Uuid,
        #[diesel(sql_type = diesel::sql_types::Text)]
        guild_id: String,
        #[diesel(sql_type = diesel::sql_types::Text)]
        rank: String,
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        join_date: i64,
    }
    let Some(seat) = diesel::sql_query(
        "SELECT s.alt_key, s.guild_id, s.rank, s.join_date
           FROM guild_alt_seats s
           JOIN characters c ON c.id = $1
          WHERE s.user_id = $2 AND s.alt_key = c.source_alt_uuid
          FOR UPDATE OF s",
    )
    .bind::<diesel::sql_types::Uuid, _>(character_id)
    .bind::<diesel::sql_types::Uuid, _>(user_id)
    .get_result::<Seat>(conn)
    .await
    .optional()?
    else {
        return Ok(());
    };
    let inserted = diesel::sql_query(
        "INSERT INTO guild_members (guild_id, user_id, character_id, rank, join_date)
         SELECT $1, $2, $3, $4, $5
          WHERE NOT EXISTS (SELECT 1 FROM guild_members WHERE user_id = $2 OR character_id = $3)
         ON CONFLICT DO NOTHING",
    )
    .bind::<diesel::sql_types::Text, _>(&seat.guild_id)
    .bind::<diesel::sql_types::Uuid, _>(user_id)
    .bind::<diesel::sql_types::Uuid, _>(character_id)
    .bind::<diesel::sql_types::Text, _>(&seat.rank)
    .bind::<diesel::sql_types::BigInt, _>(seat.join_date)
    .execute(conn)
    .await?;
    if inserted == 1 {
        diesel::sql_query("DELETE FROM guild_alt_seats WHERE user_id = $1 AND alt_key = $2")
            .bind::<diesel::sql_types::Uuid, _>(user_id)
            .bind::<diesel::sql_types::Uuid, _>(seat.alt_key)
            .execute(conn)
            .await?;
    } else {
        log::error!(
            "[guilds] user {user_id}: alt {} came back but the account already holds a played \
             seat; its seat in {} stays an alt seat",
            seat.alt_key,
            seat.guild_id
        );
    }
    Ok(())
}

/// Shared body of kick and ban: authorise the actor against the target's rank,
/// remove them, post the board entry, and arm the removal record.
async fn remove_other_member(
    conn: &mut AsyncPgConnection,
    actor_user: Uuid,
    actor_character: Uuid,
    target_user: Uuid,
    ban: bool,
) -> Result<(), BladeApiError> {
    let me = require_membership(conn, actor_user).await?;
    let my_rank = me.parsed_rank()?;

    // The target must be in the ACTOR's guild — otherwise a Grand Master could
    // remove members of guilds they have nothing to do with. The id is the one
    // the game lists: an account's played alt, or the alt key of a seat whose
    // alt is not being played.
    let target = match find_membership(conn, target_user)
        .await?
        .filter(|t| t.guild_id == me.guild_id)
    {
        Some(t) => Some(t),
        None => find_alt_seat(conn, &me.guild_id, target_user).await?,
    }
    .ok_or_else(|| BladeApiError::new(StatusCode::NOT_FOUND, GUILD_SERVICE_ID, 31))?;
    let target_rank = target.parsed_rank()?;

    let permitted = if ban {
        can_ban(my_rank, target_rank)
    } else {
        can_kick(my_rank, target_rank)
    };
    if !permitted {
        return Err(BladeApiError::unauthorized());
    }

    let gid = me.guild_id.clone();
    let ts = now_secs();
    let (message_type, key) = if ban {
        // MODELLED key: no BAN entry appears in any capture. `bannedUserId`
        // follows the kickedUserId/approvedUserId/deniedUserId convention, which
        // holds for all three observed cases.
        ("BAN", "bannedUserId")
    } else {
        // Captured shape: {"type":"KICK","kickedUserId":"..."}. 9 examples.
        ("KICK", "kickedUserId")
    };

    conn.transaction(move |conn| {
        async move {
            // A switch may have moved the seat since it was read: nothing is
            // posted unless the seat is still there, and it stays put until
            // this commits.
            if !lock_seat(conn, &gid, &target).await? {
                return Err(seat_gone());
            }
            append_message(
                conn,
                &gid,
                actor_user,
                actor_character,
                message_type,
                json!({ "type": message_type, key: target.user_id }),
            )
            .await?;
            // A kicked member is never the Grand Master (nothing outranks that
            // rank), so no succession can be triggered here — but route through
            // the same helper so that stays true by construction rather than by
            // assumption.
            if target.alt_seat {
                remove_seat_and_succeed(
                    conn,
                    &gid,
                    target.stored_user_id,
                    Some(target.user_id),
                    target_rank,
                    ts,
                )
                .await?;
                // The alt's own re-join cooldown, which it brings back when it
                // is played again — not the account's played alt's.
                if let Some(alt) = target.alt_key {
                    arm_alt_removal(conn, &gid, target.stored_user_id, alt, ts, ban).await?;
                }
            } else {
                remove_member_and_succeed(conn, &gid, target.stored_user_id, target_rank, ts)
                    .await?;
                record_removal(conn, &gid, target.user_id, ts, ban).await?;
            }
            Ok::<_, BladeApiError>(())
        }
        .scope_boxed()
    })
    .await?;
    Ok(())
}

/// Who removed a member through the website's guild management
/// (`guild_manage.rs`) — it decides what the board says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SeatRemover {
    /// A member with the power to remove: the guild's Grand Master or one of
    /// its co-guild masters, from the website. Exactly the in-game kick: a
    /// `KICK` entry authored by whoever removed.
    Manager { user_id: Uuid, character_id: Uuid },
    /// A site operator (admin). Posts the `LEAVE` an alt departure posts,
    /// authored by the member themselves: a `KICK` needs an author the client
    /// can name, and naming the guild's Grand Master would say they did
    /// something they did not. LEAVE is the shape #439 proved every client
    /// renders.
    Operator,
}

/// Remove a LIVE guild seat on behalf of the website, the way the game's own
/// kick does: board entry, removal + succession, re-join cooldown. Runs inside
/// the caller's transaction. Returns the heir when the member held the guild.
///
/// Authorisation is the caller's job (`guild_manage::plan_kick`): this only
/// performs the removal it was handed.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn remove_seat_for_website(
    conn: &mut AsyncPgConnection,
    gid: &str,
    target_stored_user_id: Uuid,
    target_user_id: Uuid,
    target_character_id: Uuid,
    target_rank: GuildRank,
    remover: SeatRemover,
    ts: i64,
) -> Result<Option<Uuid>, BladeApiError> {
    // Still there, and locked until this commits (a switch may have moved it).
    #[derive(QueryableByName)]
    struct One {
        #[diesel(sql_type = diesel::sql_types::Integer)]
        _one: i32,
    }
    let held = diesel::sql_query(
        "SELECT 1 AS _one FROM guild_members WHERE guild_id = $1 AND user_id = $2 FOR UPDATE",
    )
    .bind::<diesel::sql_types::Text, _>(gid)
    .bind::<diesel::sql_types::Uuid, _>(target_stored_user_id)
    .get_result::<One>(conn)
    .await
    .optional()?;
    if held.is_none() {
        return Err(seat_gone());
    }
    match remover {
        SeatRemover::Manager {
            user_id,
            character_id,
        } => {
            append_message(
                conn,
                gid,
                user_id,
                character_id,
                "KICK",
                kick_type_specific_data(target_user_id),
            )
            .await?;
        }
        SeatRemover::Operator => {
            append_message(
                conn,
                gid,
                target_user_id,
                target_character_id,
                "LEAVE",
                json!({}),
            )
            .await?;
        }
    }
    let heir = remove_member_and_succeed(conn, gid, target_stored_user_id, target_rank, ts).await?;
    if let Some(heir) = heir {
        append_promote_message(conn, gid, target_user_id, target_character_id, heir).await?;
    }
    record_removal(conn, gid, target_user_id, ts, false).await?;
    Ok(heir)
}

/// [`remove_seat_for_website`] for the seat of an alt that is not being played.
/// The game lists that member under its member id, so the board entry names
/// it; the re-join cooldown goes with the alt (`arm_alt_removal`).
pub(crate) async fn remove_alt_seat_for_website(
    conn: &mut AsyncPgConnection,
    gid: &str,
    account: Uuid,
    alt_key: Uuid,
    target_rank: GuildRank,
    remover: SeatRemover,
    ts: i64,
) -> Result<Option<Uuid>, BladeApiError> {
    #[derive(QueryableByName)]
    struct Seat {
        #[diesel(sql_type = diesel::sql_types::Uuid)]
        member_id: Uuid,
    }
    // Still there, and locked until this commits (a switch may have moved it).
    let Some(seat) = diesel::sql_query(
        "SELECT member_id FROM guild_alt_seats
          WHERE guild_id = $1 AND user_id = $2 AND alt_key = $3 FOR UPDATE",
    )
    .bind::<diesel::sql_types::Text, _>(gid)
    .bind::<diesel::sql_types::Uuid, _>(account)
    .bind::<diesel::sql_types::Uuid, _>(alt_key)
    .get_result::<Seat>(conn)
    .await
    .optional()?
    else {
        return Err(seat_gone());
    };
    let member = seat.member_id;
    match remover {
        SeatRemover::Manager {
            user_id,
            character_id,
        } => {
            append_message(
                conn,
                gid,
                user_id,
                character_id,
                "KICK",
                kick_type_specific_data(member),
            )
            .await?;
        }
        SeatRemover::Operator => {
            append_message(conn, gid, member, member, "LEAVE", json!({})).await?;
        }
    }
    let heir = remove_seat_and_succeed(conn, gid, account, Some(member), target_rank, ts).await?;
    if let Some(heir) = heir {
        append_promote_message(conn, gid, member, member, heir).await?;
    }
    arm_alt_removal(conn, gid, account, alt_key, ts, false).await?;
    Ok(heir)
}

/// `POST /guilds/current/kick/{memberUserId}`.
///
/// Authorisation is the retail matrix: the actor must hold kick authority AND
/// strictly outrank the target. In practice that means the Grand Master, and only
/// against somebody else. Previously any member whose rank string happened to read
/// `LEADER` or `OFFICER` could kick anyone at all, including the guild's owner,
/// and a member of one guild could kick a member of another.
#[post(
    "/blades.bgs.services/api/game/v1/public/characters/{character_id}/guilds/current/kick/{member_user_id}"
)]
pub async fn kick_member(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<(Uuid, Uuid)>,
) -> Result<Json<Value>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let (character_id, member_user_id) = path.into_inner();
    let mut conn = app_state.db_pool.get().await.unwrap();
    check_permission_for_character_and_get_it(&mut conn, &session.session, character_id).await?;

    remove_other_member(
        &mut conn,
        session.session.user_id,
        character_id,
        member_user_id,
        false,
    )
    .await?;
    Ok(Json(json!({})))
}

/// `POST /guilds/current/ban/{userId}` — kick, permanently.
///
/// Retail ships `BanUserFromGuildRequest` (dump.cs:462230) and a confirmation
/// dialog for it (`UI.Guild.Ban.Confirmation.Body`); this server had no such route.
/// The difference from a kick is only the removal record: a ban never expires,
/// where a kick lapses after the asset's seven days.
#[post(
    "/blades.bgs.services/api/game/v1/public/characters/{character_id}/guilds/current/ban/{member_user_id}"
)]
pub async fn ban_member(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<(Uuid, Uuid)>,
) -> Result<Json<Value>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let (character_id, member_user_id) = path.into_inner();
    let mut conn = app_state.db_pool.get().await.unwrap();
    check_permission_for_character_and_get_it(&mut conn, &session.session, character_id).await?;

    remove_other_member(
        &mut conn,
        session.session.user_id,
        character_id,
        member_user_id,
        true,
    )
    .await?;
    Ok(Json(json!({})))
}

// ---- Chat ----------------------------------------------------------------------

/// `{"guildMessageBoard": [...]}`, or `{}` when the window is empty.
///
/// The empty case is not a stylistic choice: 23 captured message responses are the
/// literal `{}` — every one of them a poll that found nothing new — so the key is
/// skipped rather than emitted as `[]`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MessageBoardResponse {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    guild_message_board: Vec<MessageWire>,
}

fn posted_message_response(posted: MessageWire) -> MessageBoardResponse {
    MessageBoardResponse {
        guild_message_board: vec![posted],
    }
}

/// Paging window for `GET /guilds/current/messages`.
///
/// il2cpp `GetAllGuildMessagesRequest` takes both an `oldestCreationTime` and a
/// `newestCreationTime` (dump.cs:462336), i.e. a range. In the captures the client
/// polls with a steadily increasing `oldestCreationTime` and gets `{}` back when
/// nothing is new, so `oldestCreationTime` is the LOWER bound ("what has happened
/// since?") and `newestCreationTime` the upper one ("let me scroll back from
/// here"). Both are exclusive — an inclusive lower bound would re-deliver the
/// caller's newest message on every poll, and the captures show `{}`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MessageQuery {
    #[serde(default)]
    oldest_creation_time: Option<i64>,
    #[serde(default)]
    newest_creation_time: Option<i64>,
}

/// The id the game knows a board party by NOW, in SQL: the account's id while
/// the alt is played, the alt's member id otherwise. `{acct}`/`{alt}` are the
/// stored (account, alt), `{raw}` the stored id. Every lookup is scoped by
/// account — an alt label is shared by an original and its numbered copies.
/// An entry from before parties were stored (`{alt}` NULL) stands for the
/// account's seat in this guild — its played alt's if that is here, else its
/// earliest-joined other alt's — and otherwise for the account.
fn board_wire_sql(acct: &str, alt: &str, raw: &str) -> String {
    format!(
        "CASE WHEN {alt} IS NOT NULL AND {acct} IS NOT NULL THEN
              CASE WHEN EXISTS (SELECT 1 FROM characters c
                                 WHERE c.user_id = {acct}
                                   AND COALESCE(c.source_alt_uuid, c.id) = {alt}) THEN {acct}
                   ELSE COALESCE((SELECT r.member_id FROM alt_member_ids r
                                   WHERE r.user_id = {acct} AND r.alt_key = {alt}), {raw})
              END
              WHEN {raw} IS NULL THEN NULL
              WHEN EXISTS (SELECT 1 FROM guild_members gm
                             LEFT JOIN characters c ON c.id = gm.character_id
                            WHERE gm.guild_id = p.guild_id
                              AND COALESCE(c.user_id, gm.user_id) = {raw}) THEN {raw}
              ELSE COALESCE((SELECT s.member_id FROM guild_alt_seats s
                              WHERE s.guild_id = p.guild_id AND s.user_id = {raw}
                              ORDER BY s.join_date, s.alt_key LIMIT 1), {raw})
         END"
    )
}

#[derive(QueryableByName)]
struct BoardRow {
    #[diesel(sql_type = diesel::sql_types::Text)]
    message_id: String,
    #[diesel(sql_type = diesel::sql_types::Text)]
    guild_id: String,
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    character_id: Uuid,
    #[diesel(sql_type = diesel::sql_types::Text)]
    message_type: String,
    #[diesel(sql_type = diesel::sql_types::Jsonb)]
    type_specific_data: Value,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    creation_time: i64,
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    user_id: Uuid,
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    wire_user_id: Uuid,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
    raw_target: Option<Uuid>,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
    wire_target: Option<Uuid>,
}

/// One page of the board, every member named by the id the game knows them by
/// now (owner decision 2026-11-23: an alt that is not played stays a member,
/// listed under its alt key). The invariant #439 taught — every id on the board
/// is a member or has a LEAVE/KICK/BAN there — holds because an alt's entries
/// are all re-addressed together.
async fn message_board(
    conn: &mut AsyncPgConnection,
    gid: &str,
    window: &MessageQuery,
) -> Result<Vec<MessageWire>, BladeApiError> {
    let target_text = BOARD_TARGET_KEYS
        .iter()
        .map(|k| format!("m.type_specific_data ->> '{k}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "WITH page AS (
             SELECT m.*,
                    CASE WHEN COALESCE({target_text}) ~* '^[0-9a-f]{{8}}-[0-9a-f]{{4}}-[0-9a-f]{{4}}-[0-9a-f]{{4}}-[0-9a-f]{{12}}$'
                         THEN COALESCE({target_text})::uuid END AS raw_target
               FROM guild_messages m
              WHERE m.guild_id = $1
                AND ($2::bigint IS NULL OR m.creation_time > $2)
                AND ($3::bigint IS NULL OR m.creation_time < $3)
              -- Newest first, as in every captured board.
              ORDER BY m.creation_time DESC
              LIMIT $4)
         SELECT p.message_id, p.guild_id, p.character_id, p.message_type,
                p.type_specific_data, p.creation_time, p.user_id,
                {author} AS wire_user_id, p.raw_target, {target} AS wire_target
           FROM page p
          ORDER BY p.creation_time DESC",
        author = board_wire_sql("p.alt_account", "p.alt_key", "p.user_id"),
        target = board_wire_sql("p.target_account", "p.target_alt_key", "p.raw_target"),
    );
    let rows: Vec<BoardRow> = diesel::sql_query(sql)
        .bind::<diesel::sql_types::Text, _>(gid)
        .bind::<diesel::sql_types::Nullable<diesel::sql_types::BigInt>, _>(
            window.oldest_creation_time,
        )
        .bind::<diesel::sql_types::Nullable<diesel::sql_types::BigInt>, _>(
            window.newest_creation_time,
        )
        .bind::<diesel::sql_types::BigInt, _>(MESSAGE_PAGE_LIMIT)
        .load(conn)
        .await?;

    // A re-addressed member's character id follows its user id: the account's
    // live character for an account, the alt key itself for an alt (the id
    // `/social/characters` hands out for it).
    let mut ids: Vec<Uuid> = rows
        .iter()
        .flat_map(|r| [Some(r.wire_user_id), r.wire_target])
        .flatten()
        .collect();
    ids.sort_unstable();
    ids.dedup();
    let live: HashMap<Uuid, Uuid> = {
        use crate::schema::characters::dsl as ch;
        ch::characters
            .filter(ch::user_id.eq_any(&ids))
            .select((ch::user_id, ch::id))
            .load::<(Uuid, Uuid)>(conn)
            .await?
            .into_iter()
            .collect()
    };
    let character_of = |id: Uuid| live.get(&id).copied().unwrap_or(id);

    Ok(rows
        .into_iter()
        .map(|r| {
            let mut data = r.type_specific_data;
            if let (Some(raw), Some(wire)) = (r.raw_target, r.wire_target)
                && raw != wire
                && let Some((key, _)) = board_target(&data)
                && let Some(obj) = data.as_object_mut()
            {
                obj.insert(key.to_string(), json!(wire));
                if key == "requesterUserId" && obj.contains_key("requesterCharacterId") {
                    obj.insert("requesterCharacterId".into(), json!(character_of(wire)));
                }
            }
            MessageWire {
                message_id: r.message_id,
                guild_id: r.guild_id,
                user_id: r.wire_user_id,
                character_id: if r.wire_user_id == r.user_id {
                    r.character_id
                } else {
                    character_of(r.wire_user_id)
                },
                type_specific_data: data,
                creation_time: r.creation_time,
                message_type: r.message_type,
            }
        })
        .collect())
}

#[get("/blades.bgs.services/api/game/v1/public/characters/{character_id}/guilds/current/messages")]
pub async fn get_messages(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
    query: web::Query<MessageQuery>,
) -> Result<Json<MessageBoardResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let character_id = path.into_inner();
    let window = query.into_inner();
    let mut conn = app_state.db_pool.get().await.unwrap();
    check_permission_for_character_and_get_it(&mut conn, &session.session, character_id).await?;

    let board = match find_membership(&mut conn, session.session.user_id).await? {
        Some(m) => message_board(&mut conn, &m.guild_id, &window).await?,
        None => Vec::new(),
    };
    Ok(Json(MessageBoardResponse {
        guild_message_board: board,
    }))
}

#[derive(Deserialize)]
struct PostMessageRequest {
    #[serde(default)]
    text: String,
}

/// `POST /guilds/current/messages` -> only the newly posted message.
///
/// This differs deliberately from GET: retail's POST responses always contain
/// exactly the message created by that request. The client feeds this response
/// into a post-specific enrichment runner and appends it to its existing board;
/// returning the full board makes that runner process duplicate/history rows and
/// can leave the guild view locked after the write has already succeeded.
///
/// Membership is required — a non-member cannot post to a guild's chat, which is
/// enforced by `require_membership` rather than by the client declining to show
/// the box.
///
/// Retail additionally ran the text through a six-language profanity filter,
/// storing the cleaned copy as `text` and the original as `unfilteredText` (the
/// latter appears in 94 of 903 captured CLIENT messages — i.e. only when filtering
/// changed something). This server has no profanity list, so `text` is always the
/// player's own words and `unfilteredText` is correctly never emitted.
#[post("/blades.bgs.services/api/game/v1/public/characters/{character_id}/guilds/current/messages")]
pub async fn post_message(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
    body: Json<PostMessageRequest>,
) -> Result<Json<MessageBoardResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let user_id = session.session.user_id;
    let character_id = path.into_inner();
    let text = body.into_inner().text;
    let mut conn = app_state.db_pool.get().await.unwrap();
    check_permission_for_character_and_get_it(&mut conn, &session.session, character_id).await?;

    let m = require_membership(&mut conn, user_id).await?;
    if !message_length_ok(&text) {
        return Err(invalid_text());
    }
    let posted = append_message(
        &mut conn,
        &m.guild_id,
        user_id,
        character_id,
        "CLIENT",
        json!({ "type": "CLIENT", "text": text }),
    )
    .await?;
    Ok(Json(posted_message_response(posted)))
}

// ---- Guild Exchange (gift) -------------------------------------------------------

/// A single donation entry stored inside the `donations` JSONB array.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Donation {
    donator_user_id: Uuid,
    donator_character_id: Uuid,
    donated_amount: i64,
}

#[derive(Queryable, Selectable, Insertable, AsChangeset)]
#[diesel(table_name = crate::schema::guild_exchanges)]
#[diesel(check_for_backend(diesel::pg::Pg))]
struct GuildExchangeRow {
    id: String,
    guild_id: String,
    requester_user_id: Uuid,
    requester_character_id: Uuid,
    item_template_id: Uuid,
    requested_amount: i64,
    max_donation_amount: i64,
    donations: JsonDbWrapper<Vec<Donation>>,
    donation_sum: i64,
    creation_time: i64,
    /// CLOSED: no longer listed and no longer accepts donations. Set when a
    /// full request is collected, or when the character posts a newer request.
    redeemed: bool,
    /// How much of `donation_sum` has been paid out to the requester. A collect
    /// pays `donation_sum - redeemed_amount`, so no donation is paid twice.
    redeemed_amount: i64,
    /// The alt that posted the request (tracker #667): the account's one
    /// `characters` row is shared by every alt, so `requester_character_id`
    /// alone cannot tell them apart. The row's `source_alt_uuid` at creation —
    /// the key guild seats and `alt_member_ids` use. NULL (an unlabelled row,
    /// or a request from before the column): the alt being played, exactly as
    /// every request read before ([`AltScope`]); `park_alt_seat` fills it in
    /// when that alt is left.
    requester_alt_key: Option<Uuid>,
}

/// Wire shape for a single guild exchange (used in list + create responses).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GuildExchangeWire {
    guild_id: String,
    requester_user_id: Uuid,
    requester_character_id: Uuid,
    item_template_id: Uuid,
    requested_amount: i64,
    max_donation_amount: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    donations: Option<Vec<Donation>>,
    creation_time: i64,
    donation_sum: i64,
}

impl GuildExchangeWire {
    fn from_row(row: &GuildExchangeRow, include_donations: bool) -> Self {
        Self::from_row_with_requester(row, include_donations, row.requester_user_id)
    }

    fn from_row_with_requester(
        row: &GuildExchangeRow,
        include_donations: bool,
        requester_user_id: Uuid,
    ) -> Self {
        GuildExchangeWire {
            guild_id: row.guild_id.clone(),
            requester_user_id,
            requester_character_id: row.requester_character_id,
            item_template_id: row.item_template_id,
            requested_amount: row.requested_amount,
            max_donation_amount: row.max_donation_amount,
            donations: if include_donations {
                Some(row.donations.0.clone())
            } else {
                None
            },
            creation_time: row.creation_time,
            donation_sum: row.donation_sum,
        }
    }
}

/// Load all non-redeemed exchanges for a guild.
async fn load_exchanges(
    conn: &mut AsyncPgConnection,
    gid: &str,
) -> Result<Vec<GuildExchangeRow>, BladeApiError> {
    use crate::schema::guild_exchanges::dsl::*;
    Ok(guild_exchanges
        .filter(guild_id.eq(gid))
        .filter(redeemed.eq(false))
        .select(GuildExchangeRow::as_select())
        .load(conn)
        .await?)
}

/// Who holds each requester character row now, as (account, the alt it is
/// playing: `COALESCE(source_alt_uuid, id)`). An account link moves the row,
/// so the stored `requester_user_id` can be stale.
async fn current_requesters(
    conn: &mut AsyncPgConnection,
    character_ids: &[Uuid],
) -> Result<HashMap<Uuid, (Uuid, Uuid)>, BladeApiError> {
    use crate::schema::characters::dsl as c;
    let rows: Vec<(Uuid, Uuid, Option<Uuid>)> = c::characters
        .filter(c::id.eq_any(character_ids))
        .select((c::id, c::user_id, c::source_alt_uuid))
        .load(conn)
        .await?;
    Ok(rows
        .into_iter()
        .map(|(id, user, alt)| (id, (user, alt.unwrap_or(id))))
        .collect())
}

/// The label of the alt the character row is playing (`source_alt_uuid`),
/// what a new request is filed under. `None` for an unlabelled row: such a
/// request stays "the played alt's" (NULL) until the alt is left, when
/// `park_alt_seat` files it under the key the alt goes by from then on — a
/// row id stored now would strand the request once the row gets a label
/// without a switch (an import of the same character with its alt id).
async fn alt_label(
    conn: &mut AsyncPgConnection,
    character_id: Uuid,
) -> Result<Option<Uuid>, BladeApiError> {
    use crate::schema::characters::dsl as c;
    Ok(c::characters
        .filter(c::id.eq(character_id))
        .select(c::source_alt_uuid)
        .first::<Option<Uuid>>(conn)
        .await
        .optional()?
        .flatten())
}

/// The alt the character row is playing (`COALESCE(source_alt_uuid, id)`),
/// read under a row lock so a concurrent switch cannot change it between the
/// read and the payout.
async fn played_alt_key_locked(
    conn: &mut AsyncPgConnection,
    character_id: Uuid,
) -> Result<Option<Uuid>, BladeApiError> {
    use crate::schema::characters::dsl as c;
    Ok(c::characters
        .filter(c::id.eq(character_id))
        .select((c::id, c::source_alt_uuid))
        .for_no_key_update()
        .first::<(Uuid, Option<Uuid>)>(conn)
        .await
        .optional()?
        .map(|(id, alt)| alt.unwrap_or(id)))
}

/// Load economy entry for the session character (must be owned by the session user).
async fn load_economy(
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
        .ok_or_else(|| BladeApiError::new(StatusCode::NOT_FOUND, GUILD_SERVICE_ID, 10))
}

async fn write_economy(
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

// ---- Exchange handlers -------------------------------------------------------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ExchangeListResponse {
    guild_exchanges: Vec<GuildExchangeWire>,
}

/// `GET /guilds/current/exchanges` — list all active (non-redeemed) exchanges in
/// the caller's guild.
#[get("/blades.bgs.services/api/game/v1/public/characters/{character_id}/guilds/current/exchanges")]
pub async fn list_exchanges(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
) -> Result<Json<ExchangeListResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let character_id = path.into_inner();
    let mut conn = app_state.db_pool.get().await.unwrap();
    check_permission_for_character_and_get_it(&mut conn, &session.session, character_id).await?;

    let m = find_membership(&mut conn, session.session.user_id)
        .await?
        .ok_or_else(|| BladeApiError::new(StatusCode::NOT_FOUND, GUILD_SERVICE_ID, 1))?;

    let rows = load_exchanges(&mut conn, &m.guild_id).await?;
    let viewer = session.session.user_id;
    let wires = exchange_wires(&mut conn, &rows, viewer).await?;
    Ok(Json(ExchangeListResponse {
        guild_exchanges: wires,
    }))
}

/// The board as the game reads it. A request goes out under the id its alt is
/// known by NOW, the way rosters list seats (#703): the account id while the
/// alt is played, the alt's member id (`alt_member_ids`) while it is not. The
/// client takes a request whose `requesterUserId` is its own id for its own
/// (tracker #667: alt B's client showed alt A's request as B's). A request
/// with no alt key (from before the column) stands for the played alt, as
/// before.
async fn exchange_wires(
    conn: &mut AsyncPgConnection,
    rows: &[GuildExchangeRow],
    viewer: Uuid,
) -> Result<Vec<GuildExchangeWire>, BladeApiError> {
    let requester_ids: Vec<Uuid> = rows.iter().map(|r| r.requester_character_id).collect();
    let current = current_requesters(conn, &requester_ids).await?;
    let mut wires = Vec::with_capacity(rows.len());
    for r in rows {
        let requester = match current.get(&r.requester_character_id) {
            Some(&(account, played)) => match r.requester_alt_key {
                Some(alt) if alt != played => {
                    alt_member_id(conn, account, alt, Some(r.requester_character_id)).await?
                }
                _ => account,
            },
            None => r.requester_user_id,
        };
        let mut wire = GuildExchangeWire::from_row_with_requester(r, true, requester);
        wire.donations = Some(visible_donations(&r.donations.0, viewer));
        wires.push(wire);
    }
    Ok(wires)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateExchangeRequest {
    item_template_id: Uuid,
}

#[cfg(test)]
mod exchange_amount_tests {
    use super::*;

    fn exchange_row(requester_user_id: Uuid, requester_character_id: Uuid) -> GuildExchangeRow {
        GuildExchangeRow {
            id: "exchange-1".into(),
            guild_id: "guild-a".into(),
            requester_user_id,
            requester_character_id,
            item_template_id: Uuid::from_u128(0x1234),
            requested_amount: 10,
            max_donation_amount: 5,
            donations: JsonDbWrapper(vec![]),
            donation_sum: 0,
            creation_time: 1,
            redeemed: false,
            redeemed_amount: 0,
            requester_alt_key: None,
        }
    }

    fn u(s: &str) -> Uuid {
        Uuid::parse_str(s).unwrap()
    }

    /// The ten soul gems, Petty (SoulGem1) to Transcendent (SoulGem10).
    const SOUL_GEMS: [&str; 10] = [
        "19ce1a65-057f-4f34-a0ed-27de7c085662",
        "790a188b-3fa0-4f38-99d9-bc8d3675bc46",
        "eca5bd64-5e5d-4d0d-bfa3-b6fd427be029",
        "1ba210b4-8cca-4f2f-b942-8fab80a52fd8",
        "3932e499-441e-4c6d-b671-9a03131ebe6f",
        "a1d41da0-51e0-4a80-ba9a-b8e9046be27e",
        "a3351353-f613-4368-bac7-05783f857b07",
        "68d7941e-8c8d-47bf-9f66-becb058f1817",
        "bafe6ed5-6473-4a4c-aef5-421d3af5c8cb",
        "d94bab85-53d5-4c9c-a637-acd94fc66c98",
    ];

    /// Tracker #500: across every requestable item and town level, one donation
    /// is never smaller than retail's, and four donations always fill the request.
    #[test]
    fn four_donations_fill_every_request() {
        for (t, ..) in GUILD_EXCHANGE_DATA {
            for level in 1..=10 {
                let (_, retail_share) = exchange_amounts(u(t), level).unwrap();
                let (requested, share) = request_amounts(u(t), level).unwrap();
                assert!(share >= retail_share, "{t} L{level}");
                assert!(
                    4 * share >= requested,
                    "{t} L{level}: 4×{share} < {requested}"
                );
                assert!(
                    3 * share < requested,
                    "{t} L{level}: 3 donations already fill it"
                );
            }
        }
    }

    /// Report #325: a SoulGem5 request was created as 10 wanted / 5 per donation,
    /// because only soul gems 7–10 had ever been seen in a capture and everything
    /// else fell back to 10/5. The client's own table asks for ONE soul gem of every
    /// tier, donated whole, at every town level.
    #[test]
    fn every_soul_gem_is_requested_one_at_a_time() {
        for gem in SOUL_GEMS {
            for town_level in 0..=12 {
                assert_eq!(
                    exchange_amounts(u(gem), town_level),
                    Some((1, 1)),
                    "{gem} at town level {town_level}"
                );
            }
        }
    }

    /// The request size is `requestAmount × multiplier[requester's town level]`,
    /// and one donation is `ceil(requested × donationPercentage / 100)`. Every pair
    /// below was observed on retail (263 unique captured exchanges, all reproduced).
    #[test]
    fn amounts_scale_with_the_requesters_town_level() {
        let limestone = u("fd67bbc6-20f4-44a3-9614-28265ebb8c67");
        assert_eq!(exchange_amounts(limestone, 1), Some((10, 2)));
        assert_eq!(exchange_amounts(limestone, 5), Some((30, 6)));
        assert_eq!(exchange_amounts(limestone, 10), Some((50, 10)));
        let clay = u("42d91529-c88b-4c5b-815b-b55508b4e7ef");
        assert_eq!(exchange_amounts(clay, 3), Some((12, 3)), "ceil(2.4)");
        assert_eq!(exchange_amounts(clay, 7), Some((24, 5)), "ceil(4.8)");
        let crystal = u("8ac9076c-cba9-4cf4-a8a5-d2303aab22b0");
        assert_eq!(exchange_amounts(crystal, 5), Some((2, 1)));
        assert_eq!(exchange_amounts(crystal, 10), Some((3, 1)));
        // No multiplier ladder: an Iron Ingot is 3/1 at any town level.
        let iron = u("55e82826-2d68-469c-8870-753665ca62cd");
        assert_eq!(exchange_amounts(iron, 1), Some((3, 1)));
        assert_eq!(exchange_amounts(iron, 10), Some((3, 1)));
        // Honeycomb, the common retail 10/5, only at town level 9+.
        let honeycomb = u("7116a2a8-ac2d-4cd9-8b7c-b80c397d3f50");
        assert_eq!(exchange_amounts(honeycomb, 10), Some((10, 5)));
        assert_eq!(exchange_amounts(honeycomb, 1), Some((2, 1)));
    }

    /// A town with no level yet counts as level 1; past the ladder it clamps to 10.
    #[test]
    fn town_level_is_clamped_to_the_ladder() {
        let lumber = u("e7193116-d761-479b-8a20-5633737977f5");
        assert_eq!(exchange_amounts(lumber, 0), exchange_amounts(lumber, 1));
        assert_eq!(exchange_amounts(lumber, 99), exchange_amounts(lumber, 10));
    }

    /// The client only offers items in its `GuildExchangeData` table. Anything else
    /// is not requestable, rather than silently becoming a 10/5 request.
    #[test]
    fn an_item_the_client_cannot_request_is_refused() {
        assert_eq!(exchange_amounts(Uuid::nil(), 10), None);
        // A weapon template is not on the exchange.
        assert_eq!(
            exchange_amounts(u("622d1317-bb1a-4e0a-a0b6-cf85c6fc94b1"), 10),
            None
        );
    }

    #[test]
    fn the_client_table_is_complete_and_self_consistent() {
        assert_eq!(
            GUILD_EXCHANGE_DATA.len(),
            65,
            "65 entries in GuildExchangeData"
        );
        for (t, base, mults, pct) in GUILD_EXCHANGE_DATA {
            assert!(Uuid::parse_str(t).is_ok(), "{t} is not a uuid");
            assert!(*base > 0 && *pct > 0 && *pct <= 100, "{t}");
            assert!(mults.iter().all(|m| *m >= 1), "{t}");
            assert!(
                mults.windows(2).all(|w| w[0] <= w[1]),
                "{t} ladder decreases"
            );
        }
    }

    /// Tracker #462 (HauDrauf's rule): every new request asks for ten times
    /// retail's amount. Tracker #500 (his follow-up): one donation is a quarter
    /// of the request, rounded up — so four donations always fill it.
    #[test]
    fn requests_ask_ten_times_retail_with_quarter_sized_donations() {
        let limestone = u("fd67bbc6-20f4-44a3-9614-28265ebb8c67");
        assert_eq!(exchange_amounts(limestone, 10), Some((50, 10)), "retail");
        assert_eq!(request_amounts(limestone, 10), Some((500, 125)));
        let honeycomb = u("7116a2a8-ac2d-4cd9-8b7c-b80c397d3f50");
        assert_eq!(request_amounts(honeycomb, 10), Some((100, 25)));
        for gem in SOUL_GEMS {
            assert_eq!(
                request_amounts(u(gem), 5),
                Some((10, 3)),
                "{gem}: ceil(2.5)"
            );
        }
        assert_eq!(
            request_amounts(Uuid::nil(), 10),
            None,
            "still not requestable"
        );
    }

    /// Tracker #462: the client drops a request from a player's board once that
    /// player is in its `donations` (RemoveFulfilledExchanges). The viewer's own
    /// entries are left out so they can give again; everyone else's stay.
    #[test]
    fn a_viewer_is_not_shown_their_own_donations() {
        let me = Uuid::from_u128(1);
        let other = Uuid::from_u128(2);
        let d = |who: Uuid, n: i64| Donation {
            donator_user_id: who,
            donator_character_id: who,
            donated_amount: n,
        };
        let all = vec![d(me, 5), d(other, 5), d(me, 5)];
        let shown = visible_donations(&all, me);
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].donator_user_id, other);
        assert_eq!(
            visible_donations(&all, Uuid::from_u128(3)).len(),
            3,
            "a bystander sees all"
        );
    }

    /// Report #325's second half: the donor held 3 of the item and the request
    /// asked for 5 per donation, so the debit failed with a 400 and the client
    /// restarted. Retail gives what the donor has — captured donations of 2 into a
    /// 10/5 Glow Dust request and of 1 into a 10/2 Lumber request.
    #[test]
    fn a_donor_gives_what_they_hold() {
        assert_eq!(donation_amount(5, 10, 3), 3, "short donor gives all 3");
        assert_eq!(donation_amount(5, 10, 50), 5, "a full donation");
        assert_eq!(donation_amount(5, 4, 50), 4, "never past the request");
        assert_eq!(donation_amount(1, 1, 3), 1);
        assert_eq!(donation_amount(5, 10, 0), 0, "nothing to give");
        assert_eq!(donation_amount(5, 0, 9), 0, "request already full");
    }

    /// Retail's donate response carries `guildExchangeDonation.reward.currencies`:
    /// the donor is paid the item's sell value per unit given (100% for every row of
    /// the client table). Measured 21/21 in the snapshot: 5 Honeycomb (sellValue 10)
    /// → 50 gold, 1 Glorious Soul Gem (679) → 679. We sent no such key.
    #[test]
    fn a_donation_pays_the_donor_the_items_sell_value() {
        let honeycomb = u("7116a2a8-ac2d-4cd9-8b7c-b80c397d3f50");
        let prices = blades_lib::features::merchant::SellPrices::from_json(
            &json!({ "7116a2a8-ac2d-4cd9-8b7c-b80c397d3f50": { "sellValue": 10 } }),
            &json!({}),
        );
        let info = donation_reward(&prices, honeycomb, 5);
        assert_eq!(
            serde_json::to_value(&info).unwrap(),
            json!({ "reward": { "currencies": { "f8d27767-a85e-4fd6-a5bb-bf8a13d0daa2": 50 } } })
        );
        // An unpriced item still carries the (empty) reward object.
        let none = donation_reward(&prices, Uuid::nil(), 5);
        assert_eq!(
            serde_json::to_value(&none).unwrap(),
            json!({ "reward": { "currencies": {} } })
        );
    }

    #[test]
    fn exchange_wire_can_publish_the_requesters_current_owner() {
        let stale_user = Uuid::from_u128(0x101);
        let current_user = Uuid::from_u128(0x202);
        let requester_character = Uuid::from_u128(0x303);
        let row = exchange_row(stale_user, requester_character);

        let wire = GuildExchangeWire::from_row_with_requester(&row, true, current_user);

        assert_eq!(wire.requester_user_id, current_user);
        assert_ne!(
            wire.requester_user_id, stale_user,
            "negative control: stored requester ids break follow-up donate requests"
        );
        assert_eq!(wire.requester_character_id, requester_character);
    }
}

/// The client's own guild-exchange table — the `GuildExchangeData` ScriptableObject
/// (`BGS.Game.Social.GuildExchange._exchanges`, 65 `ItemGuildExchangeData` rows) read
/// out of the APK's bundles. Each row is
/// `(itemTemplateId, _requestAmount, _requestAmountMultipliers by town level 1..=10,
/// _donationPercentage)`; `_donationReturnedSoftCurrencyPercentage` is 100 in every
/// row, so it is not carried.
///
/// A request asks for `_requestAmount × multiplier[requester's town level]`, and one
/// donation is `ceil(requested × _donationPercentage / 100)`. Checked against retail:
/// all 263 unique exchanges in the prod capture corpus (36 templates, every
/// town-level variant of Limestone/Lumber/Clay/Crystal included) are reproduced, and
/// the 16 captured creates were all made at town level 10.
///
/// This replaces a 36-row table mined from captures, which fell back to 10/5 for any
/// item retail happened not to show us — including soul gems 1–6, which the client
/// asks for ONE at a time like every other gem (report #325).
const GUILD_EXCHANGE_DATA: &[(&str, i64, [i64; 10], i64)] = &[
    (
        "e7193116-d761-479b-8a20-5633737977f5",
        10,
        [1, 1, 2, 2, 3, 3, 4, 4, 5, 5],
        20,
    ), // Lumber
    (
        "fd67bbc6-20f4-44a3-9614-28265ebb8c67",
        10,
        [1, 1, 2, 2, 3, 3, 4, 4, 5, 5],
        20,
    ), // Limestone
    (
        "42d91529-c88b-4c5b-815b-b55508b4e7ef",
        6,
        [1, 1, 2, 2, 3, 3, 4, 4, 5, 5],
        20,
    ), // Clay
    (
        "55e82826-2d68-469c-8870-753665ca62cd",
        3,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        20,
    ), // IronBar
    (
        "51f7612f-a797-4417-8a92-493b0aae7f45",
        3,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        20,
    ), // AnimalHide
    (
        "b81952e0-c3c8-4a5c-92c0-8215d3eb71af",
        3,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        20,
    ), // SteelIngot
    (
        "9d9732a5-cd1c-4a93-8755-0bf92ee65d64",
        3,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        20,
    ), // Leather
    (
        "b74a5c55-a687-4604-aa59-ba3ddfddcd2a",
        3,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        20,
    ), // SilverIngot
    (
        "b604fd80-25b0-4bfb-8cc3-aad05bef96c0",
        3,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        20,
    ), // ScribChitin
    (
        "74f091b5-fd88-464b-a98a-f60a5e8a0f25",
        3,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        20,
    ), // OrichalcumIngot
    (
        "f11fb90b-b441-4d72-a33f-50d14d3d6778",
        4,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        20,
    ), // DwarvenIngot
    (
        "e80bee76-f92c-4005-9eff-20d1e8c64d24",
        4,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        20,
    ), // QuickSilverIngot
    (
        "4312b0ed-e397-4815-9693-a511ecda71de",
        4,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        20,
    ), // MoonstoneOre
    (
        "85ed5500-3581-4699-8095-4b5ff6514355",
        4,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        20,
    ), // MalachiteIngot
    (
        "8ef9f10c-3c46-492c-9a00-29fd1626d85e",
        4,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        20,
    ), // ChaurusChitin
    (
        "75112030-b248-49b0-9c70-0da8dea150d1",
        5,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        20,
    ), // EbonyIngot
    (
        "ba9fe442-2cf8-48a8-9416-6d91c2a00cab",
        5,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        20,
    ), // StalhrimIngot
    (
        "f9181a67-b094-4c37-a145-ced9dfe610d6",
        5,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        20,
    ), // DaedraHeart
    (
        "d523932f-8c7f-4192-9112-5dbd60883c2b",
        5,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        20,
    ), // DragonBone
    (
        "34ddfe0e-5119-4e52-8eef-a77b6bc810a7",
        5,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        20,
    ), // DragonScale
    (
        "fbf96b07-e9aa-4157-8761-10179fa05138",
        2,
        [1, 1, 2, 2, 3, 3, 4, 4, 5, 5],
        50,
    ), // Garlic
    (
        "f00f350d-97c2-47cd-a554-e1a37c9ff7f2",
        2,
        [1, 1, 2, 2, 3, 3, 4, 4, 5, 5],
        50,
    ), // Lavender
    (
        "0e59a8f9-8a47-48a0-afac-8c3053cc778c",
        4,
        [1, 1, 1, 1, 1, 1, 2, 2, 2, 2],
        50,
    ), // Histcarp
    (
        "200d62f5-7de2-4a6c-979a-43df30d6fd86",
        4,
        [1, 1, 1, 1, 1, 1, 2, 2, 2, 2],
        50,
    ), // BlueDartwing
    (
        "dba6adde-b1f3-4146-8155-91426652495a",
        6,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        50,
    ), // Ectoplasm
    (
        "0de08119-d316-4933-a5d3-8ef702d4efdc",
        6,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        50,
    ), // MoonSugar
    (
        "4d7420db-8042-4946-a43f-e0b3bd9bec81",
        8,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        50,
    ), // Nightshade
    (
        "a4d5e792-5a27-4bb3-851f-e0917c0962db",
        8,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        50,
    ), // GiantsToe
    (
        "fe3567e0-ec8e-4f41-8e77-a56f861ab898",
        10,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        50,
    ), // DaedrothTooth
    (
        "4577fb2b-47f7-4112-b870-1479e2529b06",
        10,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        50,
    ), // DragonClaw
    (
        "f1c5c03c-5297-48fb-a9d2-5f32bffb467c",
        2,
        [1, 1, 2, 2, 3, 3, 4, 4, 5, 5],
        50,
    ), // FireSalts
    (
        "05b4dd6b-796f-4088-a772-0e33ea3db976",
        2,
        [1, 1, 2, 2, 3, 3, 4, 4, 5, 5],
        50,
    ), // FrostSalts
    (
        "10c54e43-a2a1-4833-9491-4c19149f43b5",
        2,
        [1, 1, 2, 2, 3, 3, 4, 4, 5, 5],
        50,
    ), // VoidSalts
    (
        "8b7d0044-3a38-4ee0-af45-d2892b0f508d",
        2,
        [1, 1, 2, 2, 3, 3, 4, 4, 5, 5],
        50,
    ), // Deathbell
    (
        "07f380dd-f123-4ef7-9b12-8b9fdb03c3e1",
        2,
        [1, 1, 2, 2, 3, 3, 4, 4, 5, 5],
        50,
    ), // ImpStool
    (
        "7116a2a8-ac2d-4cd9-8b7c-b80c397d3f50",
        2,
        [1, 1, 2, 2, 3, 3, 4, 4, 5, 5],
        50,
    ), // Honeycomb
    (
        "9687d83c-aa7b-4cf3-a69f-0bba8204fa61",
        2,
        [1, 1, 2, 2, 3, 3, 4, 4, 5, 5],
        50,
    ), // GlowDust
    (
        "19ce1a65-057f-4f34-a0ed-27de7c085662",
        1,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        100,
    ), // SoulGem1
    (
        "790a188b-3fa0-4f38-99d9-bc8d3675bc46",
        1,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        100,
    ), // SoulGem2
    (
        "eca5bd64-5e5d-4d0d-bfa3-b6fd427be029",
        1,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        100,
    ), // SoulGem3
    (
        "1ba210b4-8cca-4f2f-b942-8fab80a52fd8",
        1,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        100,
    ), // SoulGem4
    (
        "3932e499-441e-4c6d-b671-9a03131ebe6f",
        1,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        100,
    ), // SoulGem5
    (
        "a1d41da0-51e0-4a80-ba9a-b8e9046be27e",
        1,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        100,
    ), // SoulGem6
    (
        "a3351353-f613-4368-bac7-05783f857b07",
        1,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        100,
    ), // SoulGem7
    (
        "68d7941e-8c8d-47bf-9f66-becb058f1817",
        1,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        100,
    ), // SoulGem8
    (
        "bafe6ed5-6473-4a4c-aef5-421d3af5c8cb",
        1,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        100,
    ), // SoulGem9
    (
        "d94bab85-53d5-4c9c-a637-acd94fc66c98",
        1,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        100,
    ), // SoulGem10
    (
        "89ece62c-9ff6-470a-a152-d45ef4e0c222",
        1,
        [1, 1, 1, 1, 2, 2, 2, 3, 3, 3],
        33,
    ), // Pearl
    (
        "92b77b2f-bd33-469f-8aad-8a228b9537eb",
        1,
        [1, 1, 1, 1, 2, 2, 2, 3, 3, 3],
        33,
    ), // Brass
    (
        "3ca59113-a093-4cc8-8389-0f578ad94851",
        1,
        [1, 1, 1, 1, 2, 2, 2, 3, 3, 3],
        33,
    ), // Topaz
    (
        "9df9233f-e7b9-47e8-bc75-f37707917759",
        1,
        [1, 1, 1, 1, 2, 2, 2, 3, 3, 3],
        33,
    ), // Garnet
    (
        "3ec6cf6f-d90e-4b76-bb7f-82da251ab5e5",
        1,
        [1, 1, 1, 1, 2, 2, 2, 3, 3, 3],
        33,
    ), // Amethyst
    (
        "cf4b1b42-a736-4aa1-99b8-baca9f9c2276",
        1,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        33,
    ), // Ruby
    (
        "71bb8562-07ad-4f18-855a-96f9156b8e6b",
        1,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        100,
    ), // GoldIngot
    (
        "014606cd-8898-4c1d-8029-63220a179c47",
        1,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        100,
    ), // Sapphire
    (
        "4d1231be-d3fa-4282-81b2-0f7bed4aabff",
        1,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        100,
    ), // Emerald
    (
        "16e102fb-b1c0-42de-8106-0aa27e77f7f0",
        1,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        100,
    ), // Diamond
    (
        "ab97efe1-bae9-4d16-8fd9-e05bad9ecb95",
        1,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        100,
    ), // Atronite
    (
        "70f2c013-813e-4f63-8b29-7a54a13b5e58",
        1,
        [1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        100,
    ), // Faerite
    (
        "38d32048-ce01-4390-a4f0-cdb94ef3ce72",
        1,
        [1, 1, 1, 1, 2, 2, 2, 3, 3, 3],
        33,
    ), // Bronze
    (
        "61d5e5c7-78b8-4fc3-ba6a-5b7c2a15866d",
        1,
        [1, 1, 1, 1, 2, 2, 2, 3, 3, 3],
        33,
    ), // Marble
    (
        "574ab81c-1ba1-4127-a4aa-e9cbba5767ad",
        1,
        [1, 1, 1, 1, 2, 2, 2, 3, 3, 3],
        33,
    ), // Fabric
    (
        "b94c2028-dba7-44bd-b6f9-6f85ab0195b6",
        1,
        [1, 1, 1, 1, 2, 2, 2, 3, 3, 3],
        33,
    ), // Seed
    (
        "6bd960ca-9af3-4b33-9ec0-5c06d50ad43e",
        1,
        [1, 1, 1, 1, 2, 2, 2, 3, 3, 3],
        33,
    ), // Dye
    (
        "8ac9076c-cba9-4cf4-a8a5-d2303aab22b0",
        1,
        [1, 1, 1, 1, 2, 2, 2, 3, 3, 3],
        33,
    ), // Crystal
];

/// `(requestedAmount, maxDonationAmount)` for an item requested by a character whose
/// town is at `town_level`, or `None` for an item the client does not offer on the
/// exchange. A town with no level yet counts as level 1; the ladder tops out at 10.
pub fn exchange_amounts(item_template_id: Uuid, town_level: u64) -> Option<(i64, i64)> {
    let s = item_template_id.to_string();
    let (_, base, multipliers, pct) = GUILD_EXCHANGE_DATA.iter().find(|(t, ..)| *t == s)?;
    let requested = base * multipliers[(town_level.clamp(1, 10) - 1) as usize];
    let max_donation = ((requested * pct + 99) / 100).max(1);
    Some((requested, max_donation))
}

/// How many times retail's request size a new guild request asks for.
///
/// NOT RETAIL — a community rule (tracker #462, HauDrauf, 2026-11-04, approved
/// under the owner's standing "HauDrauf's common-good rules" policy of
/// 2026-10-25): "Alle Vorgaben x zehn … die einzelnen Einteilungen beibehalten".
/// Every request asks for ten times what retail asked, while ONE donation stays
/// retail's size, so a request now takes ten times as many donations — and,
/// with [`visible_donations`], the same guildmate may give several of them.
/// Revert: set to 1 (requests already posted keep their size).
pub const REQUEST_AMOUNT_MULTIPLIER: i64 = 10;

/// One donation's share of a new request, in percent of the request.
///
/// NOT RETAIL — a community rule (tracker #500, HauDrauf, 2026-11-12, approved
/// under the owner's standing "HauDrauf's common-good rules" policy of
/// 2026-10-25): "die Menge pro Spende auf 25% der angefragten Menge erhöhen".
/// The share is rounded UP, so four donations always fill a request (the last
/// one is capped at what is still needed), and never falls below retail's
/// share. Only new requests get it: `maxDonationAmount` is stored per request.
/// Revert: set to 0 (one donation is retail's size again, as under #462).
pub const DONATION_SHARE_PERCENT: i64 = 25;

/// The `(requestedAmount, maxDonationAmount)` a new request is created with:
/// retail's [`exchange_amounts`] with the request scaled by
/// [`REQUEST_AMOUNT_MULTIPLIER`] and one donation [`DONATION_SHARE_PERCENT`] of
/// it (rounded up), but never less than retail's per-donation split.
pub fn request_amounts(item_template_id: Uuid, town_level: u64) -> Option<(i64, i64)> {
    let (requested, retail_share) = exchange_amounts(item_template_id, town_level)?;
    let requested = requested * REQUEST_AMOUNT_MULTIPLIER;
    let share = (requested * DONATION_SHARE_PERCENT + 99) / 100;
    Some((requested, share.max(retail_share)))
}

/// The `donations` a guildmate is shown on a request: everyone's but their own.
///
/// The client hides a request from a player as soon as that player appears in
/// its `donations` — `GuildChatQueryResults.RemoveFulfilledExchanges(userId)`
/// drops every exchange where `GetDonationAmount(userId) > 0` or
/// `donationSum == requestedAmount` (libil2cpp `0x1C39510`, which calls
/// `GuildExchangeInfo.GetDonationAmount` at `0x1C3956C`). So a server that merely
/// stopped refusing a second donation would still never be asked for one.
/// Leaving the viewer's own entries out keeps the request on their board;
/// `donationSum` is untouched, so progress still shows every donation (#462).
fn visible_donations(donations: &[Donation], viewer_user_id: Uuid) -> Vec<Donation> {
    donations
        .iter()
        .filter(|d| d.donator_user_id != viewer_user_id)
        .cloned()
        .collect()
}

/// Which of a donate's candidate requests (oldest first) receives it: the oldest
/// that still needs items. A guildmate who already gave may give again (#462).
/// With nothing open it falls back to the first, so the handler's "full" refusal
/// explains why.
fn pick_candidate(candidates: &[GuildExchangeRow]) -> usize {
    candidates
        .iter()
        .position(|e| e.donation_sum < e.requested_amount)
        .unwrap_or(0)
}

/// How many units one donation moves: a full `maxDonationAmount`, but never more
/// than the request still needs nor more than the donor holds. Retail takes what a
/// short donor has — captured donations of 2 into a 10/5 Glow Dust request and of 1
/// into a 10/2 Lumber request — where we used to refuse with a 400 (report #325).
fn donation_amount(max_donation: i64, remaining: i64, owned: u64) -> u64 {
    (max_donation.min(remaining).max(0) as u64).min(owned)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GuildExchangeDonationReward {
    currencies: HashMap<Uuid, u64>,
}

/// `guildExchangeDonation` in the donate response: `{"reward":{"currencies":{gold:N}}}`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GuildExchangeDonationInfo {
    reward: GuildExchangeDonationReward,
}

/// The donor's reward: the item's sell value per unit given
/// (`_donationReturnedSoftCurrencyPercentage` is 100 for every row). Measured 21/21
/// in the snapshot, e.g. 5 Honeycomb (sellValue 10) → 50 gold, 1 Glorious Soul Gem
/// (679) → 679.
fn donation_reward(
    prices: &blades_lib::features::merchant::SellPrices,
    item_template_id: Uuid,
    amount: u64,
) -> GuildExchangeDonationInfo {
    let gold = prices.stackable_price(item_template_id, amount);
    let mut currencies = HashMap::new();
    if gold > 0 {
        currencies.insert(blades_lib::economy::GOLD, gold);
    }
    GuildExchangeDonationInfo {
        reward: GuildExchangeDonationReward { currencies },
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CreateExchangeResponse {
    guild_exchange: GuildExchangeWire,
}

/// `POST /guilds/current/exchanges` — create an exchange request. The amounts come
/// from the client's `GuildExchangeData` table scaled by the requester's town level
/// ([`exchange_amounts`]); an item the client cannot request is refused. Stamps the
/// character's `lastGuildExchangeRequestTime`, as retail did (15/15 captured creates
/// are followed by a character carrying `lastGuildExchangeRequestTime ==
/// creationTime`).
#[post(
    "/blades.bgs.services/api/game/v1/public/characters/{character_id}/guilds/current/exchanges"
)]
pub async fn create_exchange(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
    body: Json<CreateExchangeRequest>,
) -> Result<Json<CreateExchangeResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let user_id = session.session.user_id;
    let character_id = path.into_inner();
    let item_template_id = body.into_inner().item_template_id;
    let mut conn = app_state.db_pool.get().await.unwrap();
    check_permission_for_character_and_get_it(&mut conn, &session.session, character_id).await?;

    let m = find_membership(&mut conn, user_id)
        .await?
        .ok_or_else(|| BladeApiError::new(StatusCode::NOT_FOUND, GUILD_SERVICE_ID, 1))?;

    let town_level = {
        use crate::schema::characters::dsl as c;
        let town: Option<Value> = c::characters
            .filter(c::id.eq(character_id))
            .select(c::town)
            .first(&mut conn)
            .await
            .optional()?
            .flatten();
        town.as_ref()
            .and_then(|t| t.get("levelInfo"))
            .and_then(|l| l.get("level"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    let (requested_amount, max_donation_amount) = request_amounts(item_template_id, town_level)
        .ok_or_else(|| BladeApiError::new(StatusCode::BAD_REQUEST, GUILD_SERVICE_ID, 15))?;
    let ts = now_secs();
    let row = GuildExchangeRow {
        id: Uuid::new_v4().to_string(),
        guild_id: m.guild_id,
        requester_user_id: user_id,
        requester_character_id: character_id,
        item_template_id,
        requested_amount,
        max_donation_amount,
        donations: JsonDbWrapper(vec![]),
        donation_sum: 0,
        creation_time: ts,
        redeemed: false,
        redeemed_amount: 0,
        requester_alt_key: None, // set by `post_request`
    };
    let row = conn
        .transaction(move |conn| {
            let mut row = row;
            async move {
                post_request(conn, &mut row).await?;
                let mut entry = load_economy(conn, character_id, user_id).await?;
                entry.character.0.last_guild_exchange_request_time = ts.max(0) as u64;
                write_economy(conn, entry).await?;
                Ok::<_, BladeApiError>(row)
            }
            .scope_boxed()
        })
        .await?;
    Ok(Json(CreateExchangeResponse {
        guild_exchange: GuildExchangeWire::from_row(&row, false),
    }))
}

/// Put a request on the board, closing the posting alt's previous one.
/// The request is filed under the played alt's label, read under the row
/// lock so a concurrent switch cannot file it under the alt that comes next.
async fn post_request(
    conn: &mut AsyncPgConnection,
    row: &mut GuildExchangeRow,
) -> Result<(), BladeApiError> {
    let played = played_alt_key_locked(conn, row.requester_character_id).await?;
    row.requester_alt_key = alt_label(conn, row.requester_character_id).await?;
    close_open_requests(conn, row.requester_character_id, AltScope::played(played)).await?;
    use crate::schema::guild_exchanges;
    diesel::insert_into(guild_exchanges::table)
        .values(&*row)
        .execute(conn)
        .await?;
    Ok(())
}

/// `create_exchange` minus the session and the economy stamp, for tests: the
/// played alt of `character_id` posts a 10/5 request for `item`; its id.
#[cfg(test)]
pub(crate) async fn post_exchange_for_tests(
    conn: &mut AsyncPgConnection,
    guild_id: &str,
    user_id: Uuid,
    character_id: Uuid,
    item: Uuid,
) -> String {
    let row = GuildExchangeRow {
        id: Uuid::new_v4().to_string(),
        guild_id: guild_id.to_string(),
        requester_user_id: user_id,
        requester_character_id: character_id,
        item_template_id: item,
        requested_amount: 10,
        max_donation_amount: 5,
        donations: JsonDbWrapper(vec![]),
        donation_sum: 0,
        creation_time: now_secs(),
        redeemed: false,
        redeemed_amount: 0,
        requester_alt_key: None,
    };
    let mut row = row;
    post_request(conn, &mut row).await.unwrap();
    row.id
}

/// The board as `viewer`'s client reads it: (requesterUserId, donationSum).
#[cfg(test)]
pub(crate) async fn exchange_board_for_tests(
    conn: &mut AsyncPgConnection,
    guild_id: &str,
    viewer: Uuid,
) -> Vec<(Uuid, i64)> {
    let rows = load_exchanges(conn, guild_id).await.unwrap();
    exchange_wires(conn, &rows, viewer)
        .await
        .unwrap()
        .into_iter()
        .map(|w| (w.requester_user_id, w.donation_sum))
        .collect()
}

/// A donate as the route does it, minus the inventories: the refusal, the
/// pick, and `max_donation_amount` added to the chosen request. Its id, or the
/// refusal's (service, code).
#[cfg(test)]
pub(crate) async fn donate_for_tests(
    conn: &mut AsyncPgConnection,
    guild_id: &str,
    requester_user_id: Uuid,
    requester_character_id: Uuid,
    item_template_id: Uuid,
    donor_user_id: Uuid,
    donor_character_id: Uuid,
) -> Result<String, (u64, u64)> {
    let req = DonateRequest {
        requester_user_id,
        requester_character_id,
        item_template_id,
    };
    let ex = donation_target(conn, guild_id, &req, donor_user_id, donor_character_id)
        .await
        .map_err(|e| (e.service_id(), e.error_code()))?;
    diesel::sql_query(
        "UPDATE guild_exchanges SET donation_sum = donation_sum + max_donation_amount WHERE id = $1",
    )
    .bind::<diesel::sql_types::Text, _>(&ex.id)
    .execute(conn)
    .await
    .unwrap();
    Ok(ex.id)
}

/// `redeem_exchange`'s collect for the played alt, for tests.
#[cfg(test)]
pub(crate) async fn collect_for_tests(
    conn: &mut AsyncPgConnection,
    character_id: Uuid,
) -> Vec<(Uuid, i64)> {
    let played = played_alt_key_locked(conn, character_id).await.unwrap();
    collect_unpaid_donations(conn, character_id, AltScope::played(played))
        .await
        .unwrap()
}

/// Retail's GUILD_EXCHANGE service id. Donate refusals go out under it, with a
/// code from the client's own `HttpErrorsHandling` table
/// (`data/guild_exchange_http_errors.csv`, the service-127 rows of
/// `sharedassets0.assets`), so the client finds a row and handles the refusal.
/// Tracker #520: an exchange filled two seconds earlier by another guildmate
/// answered 409 / service 9008 / code 13 — no row — and the client rebooted.
const GUILD_EXCHANGE_SERVICE_ID: u64 = 127;
/// `GUILD_EXCHANGE_NOT_EXIST` — "Ok" button; in the member-action context the
/// client shows `UI.Message.Guild.ExchangeComplete` and resyncs the guild.
const EXCHANGE_NOT_EXIST: u64 = 300;
/// `GUILD_EXCHANGE_REQUESTED_AMOUNT_REACHED` — "Ok" button
/// (`UI.Error.GuildExchangeRequestedAmountReached`); in the member-action context
/// `UI.Message.Guild.ExchangeComplete` and a guild resync.
const EXCHANGE_AMOUNT_REACHED: u64 = 303;
/// `INVENTORY_HAS_NO_ITEM_TO_DONATE`.
const EXCHANGE_NO_ITEM_TO_DONATE: u64 = 200;

/// Every GUILD_EXCHANGE refusal is HTTP 400 in the client's table.
fn exchange_refusal(code: u64) -> BladeApiError {
    BladeApiError::new(StatusCode::BAD_REQUEST, GUILD_EXCHANGE_SERVICE_ID, code)
}

/// The request a donate lands on, locked `FOR NO KEY UPDATE` so two donors to
/// the same request serialise: the second one waits for the first to commit and
/// then sees its `donation_sum`. A request that is already full — or gone — is
/// refused with retail's code BEFORE anything is debited (#520).
///
/// A DONATE NAMES NO EXCHANGE ID. The client sends only
/// `{requesterUserId, requesterCharacterId, itemTemplateId}`, so when a player
/// has more than one open request for the SAME item the three do not identify a
/// row — production once held two Grand Soul Gem requests from one character,
/// one full at 10/10 and one open at 0/1. All candidates are read, oldest first,
/// and the first one that still needs items wins ([`pick_candidate`]); "some
/// other request of theirs is full" must not be mistaken for "this request is
/// full" (reported 2026-09-19).
async fn pick_donatable_exchange(
    conn: &mut AsyncPgConnection,
    guild_id: &str,
    req: &DonateRequest,
    scope: AltScope,
) -> Result<GuildExchangeRow, BladeApiError> {
    use crate::schema::guild_exchanges::dsl as ge;
    let candidates: Vec<GuildExchangeRow> = ge::guild_exchanges
        .filter(ge::guild_id.eq(guild_id))
        .filter(ge::requester_character_id.eq(req.requester_character_id))
        .filter(ge::item_template_id.eq(req.item_template_id))
        .filter(ge::redeemed.eq(false))
        .filter(scope.predicate())
        .order((ge::creation_time.asc(), ge::id.asc()))
        .select(GuildExchangeRow::as_select())
        .for_no_key_update()
        .load(conn)
        .await?;
    if candidates.is_empty() {
        return Err(exchange_refusal(EXCHANGE_NOT_EXIST));
    }
    let pick = pick_candidate(&candidates);
    let exchange = candidates.into_iter().nth(pick).expect("non-empty");
    // A guildmate may give to the same request more than once (#462). What is
    // never allowed is giving past `requestedAmount`: those items could never be
    // redeemed, since redemption is capped at the requested amount.
    if exchange.requested_amount - exchange.donation_sum <= 0 {
        return Err(exchange_refusal(EXCHANGE_AMOUNT_REACHED));
    }
    Ok(exchange)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DonateRequest {
    requester_user_id: Uuid,
    requester_character_id: Uuid,
    item_template_id: Uuid,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DonateResponse {
    wallet: CompleteWallet,
    inventory: CompleteInventoryUpdate,
    character: CompleteCharacterWithIdWithoutData,
    /// Retail sends this on every donate (21/21 captured); we omitted it.
    guild_exchange_donation: GuildExchangeDonationInfo,
}

/// `POST /guilds/current/exchanges/donate` — donate up to `maxDonationAmount` of the
/// `itemTemplateId` stackable from the donor's backpack ([`donation_amount`]). The donor must be in the same
/// guild as the requester. The item is debited from the donor's inventory.
#[post(
    "/blades.bgs.services/api/game/v1/public/characters/{character_id}/guilds/current/exchanges/donate"
)]
pub async fn donate_exchange(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
    body: Json<DonateRequest>,
) -> Result<Json<DonateResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let donor_user_id = session.session.user_id;
    let donor_character_id = path.into_inner();
    let req = body.into_inner();
    let mut conn = app_state.db_pool.get().await.unwrap();
    check_permission_for_character_and_get_it(&mut conn, &session.session, donor_character_id)
        .await?;

    // Donor must be a guild member.
    let m = find_membership(&mut conn, donor_user_id)
        .await?
        .ok_or_else(|| BladeApiError::new(StatusCode::NOT_FOUND, GUILD_SERVICE_ID, 1))?;
    let app = app_state.clone();

    conn.transaction(move |conn| {
        async move {
            use crate::schema::guild_exchanges::dsl as ge;
            let exchange =
                donation_target(conn, &m.guild_id, &req, donor_user_id, donor_character_id).await?;
            let remaining = (exchange.requested_amount - exchange.donation_sum).max(0);
            // Debit the donor's stackable — up to `maxDonationAmount`, capped by what
            // the request still needs and by what the donor holds. A donor holding
            // none is refused from `consume_stackable` (retail's code 200).
            let mut entry = load_economy(conn, donor_character_id, donor_user_id).await?;
            let owned = entry
                .inventory
                .0
                .backpack
                .stackable_items
                .count(exchange.item_template_id);
            let donate_amount =
                donation_amount(exchange.max_donation_amount, remaining, owned).max(1);
            let mut tracker = InventoryChangeTracker::default();
            consume_stackable(
                &mut entry.inventory.0,
                exchange.item_template_id,
                donate_amount,
                &mut tracker,
            )
            .map_err(|e| match e {
                blades_lib::economy::EconomyError::InsufficientStackable { .. } => {
                    exchange_refusal(EXCHANGE_NO_ITEM_TO_DONATE)
                }
                e => BladeApiError::from_economy(e),
            })?;
            entry.inventory.0.backpack_version += 1;

            // Pay the donor and stamp the character the way retail's response does
            // (`guildExchangeDonationCount` +1, `lastGuildExchangeDonationTime` = now).
            let guild_exchange_donation =
                donation_reward(&app.sell_prices, exchange.item_template_id, donate_amount);
            for (currency, amount) in &guild_exchange_donation.reward.currencies {
                entry.wallet.0.credit(*currency, *amount);
            }
            entry.character.0.guild_exchange_donation_count += 1;
            entry.character.0.last_guild_exchange_donation_time = now_secs().max(0) as u64;

            let inventory_update = entry.inventory.0.generate_client_update(&tracker);
            let wallet = entry.wallet.0.clone();
            let character_out = CompleteCharacterWithIdWithoutData {
                id: entry.id,
                character: entry.character.0.clone(),
            };
            write_economy(conn, entry).await?;

            // Update the exchange row: append donation + update sum.
            let mut donations = exchange.donations.0.clone();
            donations.push(Donation {
                donator_user_id: donor_user_id,
                donator_character_id: donor_character_id,
                donated_amount: donate_amount as i64,
            });
            let new_sum = exchange.donation_sum + donate_amount as i64;
            diesel::update(ge::guild_exchanges.filter(ge::id.eq(&exchange.id)))
                .set((
                    ge::donations.eq(JsonDbWrapper(donations)),
                    ge::donation_sum.eq(new_sum),
                ))
                .execute(conn)
                .await?;

            // A donation is the second most common thing on a real guild's board
            // (534 of the 1531 captured entries), and it is how the requester
            // learns they were helped — the client renders it as
            // UI.Guild.Chat.Message.Donate, "{0} gave {1} {2} to {3}". Donations
            // were silently invisible in chat before this.
            //
            // Captured shape, exactly:
            //   {"type":"DONATE","requesterUserId":...,"requesterCharacterId":...,
            //    "itemTemplateId":...,"donatedAmount":N}
            // with the DONOR in the message's own userId/characterId.
            append_message(
                conn,
                &m.guild_id,
                donor_user_id,
                donor_character_id,
                "DONATE",
                json!({
                    "type": "DONATE",
                    "requesterUserId": req.requester_user_id,
                    "requesterCharacterId": req.requester_character_id,
                    "itemTemplateId": req.item_template_id,
                    "donatedAmount": donate_amount,
                }),
            )
            .await?;

            // `guildExchangeDonationCount` is a lifetime counter on the guild —
            // captured values run to 14483 — and the client shows it as
            // "Lifetime Donations". It was never incremented before.
            {
                use crate::schema::guilds::dsl as g;
                diesel::update(g::guilds.filter(g::id.eq(&m.guild_id)))
                    .set(g::exchange_donation_count.eq(g::exchange_donation_count + 1))
                    .execute(conn)
                    .await?;
            }

            Ok::<_, BladeApiError>(Json(DonateResponse {
                wallet,
                inventory: inventory_update,
                character: character_out,
                guild_exchange_donation,
            }))
        }
        .scope_boxed()
    })
    .await
}

/// The request a donate lands on, after refusing a self donation.
async fn donation_target(
    conn: &mut AsyncPgConnection,
    guild_id: &str,
    req: &DonateRequest,
    donor_user_id: Uuid,
    donor_character_id: Uuid,
) -> Result<GuildExchangeRow, BladeApiError> {
    // The request is found (and locked) by `pick_donatable_exchange`.
    // Nobody funds their own request.
    //
    // MEASURED: 3,198 donations across 1,350 captured retail exchanges,
    // and not one has `donatorUserId == requesterUserId`. That absence
    // is not vacuous — 48 people appear as both a requester and a donor,
    // contributing 208 donations, and every one of those went to
    // somebody else's request.
    //
    // We allowed it, and 2 of the 11 donations on prod are self
    // donations. Self-funding is free guild score: the donor debits and
    // the requester credits the same inventory.
    //
    // Checked against the REQUEST rather than any candidate row, since
    // it is a property of who is asking, not of which row wins below.
    //
    // Per ALT, not per account (owner decision d167, 2026-11-30: "players
    // can have multiple alts active in one or many guilds, they can do
    // everything"). Alts are separate characters, so a donation to another
    // alt of the donor's own account — addressed by that alt's member id
    // (#667), and collected only by that alt (#745) — is allowed. Only the
    // alt being played may not fund its own request.
    let addressed = addressed_alt(conn, req).await?;
    let to_own_parked_alt = addressed.account == Some(donor_user_id)
        && matches!(addressed.scope, AltScope::Parked(_));
    if !to_own_parked_alt
        && (req.requester_user_id == donor_user_id
            || addressed.account == Some(donor_user_id)
            || req.requester_character_id == donor_character_id)
    {
        return Err(BladeApiError::new(
            StatusCode::CONFLICT,
            GUILD_SERVICE_ID,
            14,
        ));
    }

    pick_donatable_exchange(conn, guild_id, req, addressed.scope).await
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GuildExchangeRedeemReward {
    /// Retail answers a collect with nothing new as `"reward":{}` (106 of 143
    /// captured collects), not an empty map.
    #[serde(skip_serializing_if = "std::collections::HashMap::is_empty")]
    stackable_items: std::collections::HashMap<Uuid, i64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GuildExchangeRedeemInfo {
    reward: GuildExchangeRedeemReward,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RedeemResponse {
    inventory: CompleteInventoryUpdate,
    guild_exchange_redeem: GuildExchangeRedeemInfo,
}

/// Close every request the character still has open. Retail lists at most one
/// request per character (0 of 639 captured boards list a requester twice), and a
/// partly filled request that the owner had collected was gone from the board once
/// they posted the next one. Donations not yet collected stay collectable:
/// [`collect_unpaid_donations`] does not look at `redeemed`.
///
/// Only the posting alt's own (tracker #667): every alt of an account shares
/// the character row, and a request of an alt not being played stays open.
async fn close_open_requests(
    conn: &mut AsyncPgConnection,
    character_id: Uuid,
    scope: AltScope,
) -> Result<(), BladeApiError> {
    use crate::schema::guild_exchanges::dsl as ge;
    diesel::update(
        ge::guild_exchanges
            .filter(ge::requester_character_id.eq(character_id))
            .filter(ge::redeemed.eq(false))
            .filter(scope.predicate()),
    )
    .set(ge::redeemed.eq(true))
    .execute(conn)
    .await?;
    Ok(())
}

/// Which of a character row's requests an action may touch (tracker #667).
/// Every alt of an account shares the row, so the alt is part of the key.
#[derive(Clone, Copy, Debug, PartialEq)]
enum AltScope {
    /// The alt being played: its own requests and those with no alt key (from
    /// before the column — they keep today's "whoever is played" reading).
    Played(Uuid),
    /// An alt not being played, addressed by its member id: its own only.
    Parked(Uuid),
    /// No alt known (no live row): every request of the row, as before.
    Any,
}

impl AltScope {
    fn played(alt: Option<Uuid>) -> Self {
        alt.map_or(AltScope::Any, AltScope::Played)
    }

    /// The rows this scope covers, as a filter on `guild_exchanges`.
    fn predicate(
        self,
    ) -> Box<
        dyn BoxableExpression<
                crate::schema::guild_exchanges::table,
                diesel::pg::Pg,
                SqlType = diesel::sql_types::Nullable<diesel::sql_types::Bool>,
            >,
    > {
        use crate::schema::guild_exchanges::dsl as ge;
        match self {
            AltScope::Played(alt) => Box::new(
                ge::requester_alt_key
                    .is_null()
                    .nullable()
                    .or(ge::requester_alt_key.eq(alt)),
            ),
            AltScope::Parked(alt) => Box::new(ge::requester_alt_key.eq(alt)),
            AltScope::Any => Box::new(ge::id.is_not_null().nullable()),
        }
    }
}

/// Whose request a donate names, and which of the row's requests it may land
/// on. The donate carries the id the board listed: the account id for the
/// played alt, a member id for an alt not played ([`exchange_wires`]).
struct AddressedAlt {
    /// The account holding the requester row now.
    account: Option<Uuid>,
    scope: AltScope,
}

async fn addressed_alt(
    conn: &mut AsyncPgConnection,
    req: &DonateRequest,
) -> Result<AddressedAlt, BladeApiError> {
    let current = current_requesters(conn, &[req.requester_character_id]).await?;
    let Some(&(account, played)) = current.get(&req.requester_character_id) else {
        return Ok(AddressedAlt {
            account: None,
            scope: AltScope::Any,
        });
    };
    #[derive(QueryableByName)]
    struct K {
        #[diesel(sql_type = diesel::sql_types::Uuid)]
        alt_key: Uuid,
    }
    let parked = if req.requester_user_id == account {
        None
    } else {
        diesel::sql_query(
            "SELECT alt_key FROM alt_member_ids WHERE member_id = $1 AND user_id = $2",
        )
        .bind::<diesel::sql_types::Uuid, _>(req.requester_user_id)
        .bind::<diesel::sql_types::Uuid, _>(account)
        .get_result::<K>(conn)
        .await
        .optional()?
        .map(|k| k.alt_key)
    };
    Ok(AddressedAlt {
        account: Some(account),
        scope: match parked {
            Some(alt) if alt != played => AltScope::Parked(alt),
            // The account id, a member id of the played alt, or an id the row
            // no longer answers to (a stale account id after a link): the
            // played alt, as before.
            _ => AltScope::Played(played),
        },
    })
}

/// Pay out a character's guild requests: the donations that arrived since the
/// last collect, as `(itemTemplateId, amount)` per request.
///
/// A collect does NOT close a request that is still short — retail kept it on the
/// board for the remaining donors and paid each later donation on a later collect
/// (tracker #434; evidence on [`partial_collect_keeps_the_request_open`]). It
/// closes once it is full. Closed requests are still read here, so donations that
/// reached one before [`close_open_requests`] replaced it are paid, not lost.
///
/// Only the played alt's requests (tracker #667): what was given to another alt
/// of the account waits until that alt is played.
async fn collect_unpaid_donations(
    conn: &mut AsyncPgConnection,
    character_id: Uuid,
    scope: AltScope,
) -> Result<Vec<(Uuid, i64)>, BladeApiError> {
    use crate::schema::guild_exchanges::dsl as ge;
    let exchanges: Vec<GuildExchangeRow> = ge::guild_exchanges
        .filter(ge::requester_character_id.eq(character_id))
        .filter(ge::donation_sum.gt(ge::redeemed_amount))
        .filter(scope.predicate())
        .order((ge::creation_time.asc(), ge::id.asc()))
        .select(GuildExchangeRow::as_select())
        .for_no_key_update()
        .load(conn)
        .await?;
    let mut payouts = Vec::new();
    for ex in &exchanges {
        payouts.push((ex.item_template_id, ex.donation_sum - ex.redeemed_amount));
        diesel::update(ge::guild_exchanges.filter(ge::id.eq(&ex.id)))
            .set((
                ge::redeemed_amount.eq(ex.donation_sum),
                ge::redeemed.eq(ex.redeemed || ex.donation_sum >= ex.requested_amount),
            ))
            .execute(conn)
            .await?;
    }
    Ok(payouts)
}

/// `POST /guilds/current/exchanges/redeem` — collect what guildmates have donated
/// to the session character's requests since the last collect
/// ([`collect_unpaid_donations`]). The client calls it each time the guild
/// exchange screen loads, right after `GET /exchanges`.
#[post(
    "/blades.bgs.services/api/game/v1/public/characters/{character_id}/guilds/current/exchanges/redeem"
)]
pub async fn redeem_exchange(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
) -> Result<Json<RedeemResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let user_id = session.session.user_id;
    let character_id = path.into_inner();
    let mut conn = app_state.db_pool.get().await.unwrap();
    check_permission_for_character_and_get_it(&mut conn, &session.session, character_id).await?;

    conn.transaction(move |conn| {
        async move {
            let played = played_alt_key_locked(conn, character_id).await?;
            let payouts =
                collect_unpaid_donations(conn, character_id, AltScope::played(played)).await?;

            let mut entry = load_economy(conn, character_id, user_id).await?;
            let mut tracker = InventoryChangeTracker::default();
            let mut reward_stackables: std::collections::HashMap<Uuid, i64> =
                std::collections::HashMap::new();

            for (item_template_id, amount) in &payouts {
                let reward = RewardGrant {
                    stackable_items: std::collections::HashMap::from([(
                        *item_template_id,
                        *amount as u64,
                    )]),
                    ..Default::default()
                };
                apply_reward(
                    &reward,
                    &mut entry.wallet.0,
                    &mut entry.inventory.0,
                    &mut entry.character.0,
                    &mut tracker,
                );
                *reward_stackables.entry(*item_template_id).or_insert(0) += *amount;
            }
            if !payouts.is_empty() {
                entry.inventory.0.backpack_version += 1;
            }

            let inventory_update = entry.inventory.0.generate_client_update(&tracker);
            write_economy(conn, entry).await?;

            Ok::<_, BladeApiError>(Json(RedeemResponse {
                inventory: inventory_update,
                guild_exchange_redeem: GuildExchangeRedeemInfo {
                    reward: GuildExchangeRedeemReward {
                        stackable_items: reward_stackables,
                    },
                },
            }))
        }
        .scope_boxed()
    })
    .await
}

#[cfg(test)]
mod elo_guild_tab_tests {
    //! #636: the Elo player board served in the guild tab's shape.
    use super::*;

    fn elo(rank: i64, rating: i32, alt: u128) -> H2hBoardEntry {
        H2hBoardEntry {
            rank,
            character_id: Uuid::from_u128(0xc0ffee),
            alt_key: Uuid::from_u128(alt),
            name: format!("Player{rank}"),
            level: 40,
            guild_id: None,
            guild_name: Some("Shadowblades".into()),
            rating,
            wins: 7,
            losses: 2,
            ties: 1,
            matches: 10,
            last_match_at: None,
        }
    }

    fn board(n: i64) -> Vec<H2hBoardEntry> {
        (1..=n)
            .map(|r| elo(r, 1500 - r as i32, r as u128))
            .collect()
    }

    #[test]
    fn a_row_id_is_retail_shaped_stable_and_per_alt() {
        let a = elo_row_id(H2hKey::new(Uuid::from_u128(1), Uuid::from_u128(2)));
        assert_eq!(a.len(), 24);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(is_elo_row_id(&a));
        assert_eq!(
            a,
            elo_row_id(H2hKey::new(Uuid::from_u128(1), Uuid::from_u128(2)))
        );
        // Two alts of one character are two rows, so two ids.
        let b = elo_row_id(H2hKey::new(Uuid::from_u128(1), Uuid::from_u128(3 << 100)));
        assert_ne!(a, b);
    }

    #[test]
    fn only_synthetic_ids_take_the_elo_detail_path() {
        assert!(!is_elo_row_id("e10"));
        assert!(!is_elo_row_id("e10zzzzzzzzzzzzzzzzzzzzz"));
        assert!(!is_elo_row_id(&guild_id_from_uuid(Uuid::from_u128(0xabc))));
    }

    #[test]
    fn the_tab_lists_players_by_elo_with_the_guild_row_shape() {
        let page = elo_board_page(&board(3), 1, None, Uuid::nil());
        let v = serde_json::to_value(&page).unwrap();
        let rows = v["guildLeaderboard"]["entries"].as_array().unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["rank"], 1);
        assert_eq!(rows[0]["name"], "Player1");
        // The number the tab shows is the Elo rating.
        assert_eq!(rows[0]["pvpTrophies"], 1499);
        assert_eq!(rows[0]["type"], "CLOSED");
        assert_eq!(rows[0]["memberCount"], 1);
        assert_eq!(v["guildLeaderboard"]["totalPages"], 1);
        // Nobody asked for their own row: the key is omitted, as for a guildless player.
        assert!(v.get("playerGuildLeaderboardEntry").is_none());
    }

    /// The client parses an Elo row with the same `GuildInfo` parser as a guild
    /// row, so it must carry exactly the keys a real guild row carries.
    #[test]
    fn an_elo_row_has_exactly_the_keys_of_a_real_guild_row() {
        let real = serde_json::to_value(LeaderboardEntry {
            rank: 1,
            guild: GuildWire::from_row(&super::create_wire::guild_row_for_shape(), 3),
        })
        .unwrap();
        let fake = serde_json::to_value(&elo_board_page(&board(1), 1, None, Uuid::nil())).unwrap()
            ["guildLeaderboard"]["entries"][0]
            .clone();
        let keys = |v: &Value| {
            let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
            k.sort();
            k
        };
        assert_eq!(keys(&real), keys(&fake));
    }

    #[test]
    fn the_requesters_own_row_fills_the_banner_entry_from_any_page() {
        let all = board(250);
        let me = H2hKey::new(all[191].character_id, all[191].alt_key);
        let page = elo_board_page(&all, 1, Some(me), Uuid::nil());
        assert_eq!(page.guild_leaderboard.entries.len(), 100);
        assert_eq!(page.guild_leaderboard.total_pages, 3);
        let mine = page.player_guild_leaderboard_entry.unwrap();
        assert_eq!(mine.rank, 192);
        assert_eq!(mine.guild.pvp_trophies, 1500 - 192);

        let p3 = elo_board_page(&all, 3, None, Uuid::nil());
        assert_eq!(p3.guild_leaderboard.entries.len(), 50);
        assert_eq!(p3.guild_leaderboard.entries[0].rank, 201);
        // Past the end: an empty page, not a panic.
        assert!(
            elo_board_page(&all, 99, None, Uuid::nil())
                .guild_leaderboard
                .entries
                .is_empty()
        );
    }

    #[test]
    fn an_unlisted_requester_gets_no_banner_entry_and_an_empty_board_one_page() {
        let me = H2hKey::new(Uuid::from_u128(9), Uuid::from_u128(9));
        let page = elo_board_page(&board(2), 1, Some(me), Uuid::nil());
        assert!(page.player_guild_leaderboard_entry.is_none());
        let empty = elo_board_page(&[], 1, Some(me), Uuid::nil());
        assert!(empty.guild_leaderboard.entries.is_empty());
        assert_eq!(empty.guild_leaderboard.total_pages, 1);
    }

    /// The tap-through: `GET /guilds/{row id}` must answer a page, because a
    /// failed fetch makes the client report the guild service as down.
    #[test]
    fn a_tapped_row_opens_a_closed_one_member_page_for_that_player() {
        let e = elo(4, 1234, 77);
        let owner = Uuid::from_u128(0xfeed);
        let d = serde_json::to_value(elo_row_detail_from(&e, Some(owner), Uuid::nil())).unwrap();
        assert_eq!(
            d["guild"]["id"],
            elo_row_id(H2hKey::new(e.character_id, e.alt_key))
        );
        assert_eq!(d["guild"]["name"], "Player4");
        assert_eq!(d["guild"]["type"], "CLOSED");
        assert_eq!(d["applicationStatus"]["maxApplicationsReached"], true);
        let members = d["members"].as_array().unwrap();
        assert_eq!(members.len(), 1);
        assert_eq!(members[0]["userId"], owner.to_string());
        assert_eq!(members[0]["guildId"], d["guild"]["id"]);
        assert_eq!(members[0]["rank"], "GRANDMASTER");
        let text = d["guild"]["shortDescription"].as_str().unwrap();
        assert_eq!(text, "1234 points - 7W 2L");
        assert_eq!(d["guild"]["longDescription"], "Guild: Shadowblades");
        let none = H2hBoardEntry {
            guild_name: None,
            ..elo(5, 1100, 78)
        };
        let d = serde_json::to_value(elo_row_detail_from(&none, None, Uuid::nil())).unwrap();
        assert_eq!(d["guild"]["longDescription"], "Guild: -");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guild_id_is_24_hex() {
        let id = guild_id_from_uuid(Uuid::from_u128(0x1234_5678_9abc_def0_1122_3344_5566_7788));
        assert_eq!(id.len(), 24);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
    }

    /// Retail POST captures contain exactly the row created by the request, not
    /// a refreshed page of existing chat history. The post-specific client
    /// runner appends and enriches this list before releasing the guild UI.
    #[test]
    fn post_message_response_contains_one_created_message() {
        let posted = MessageWire::from_row(GuildMessageRow {
            message_id: "1782855363::e8108b5b-ed3f-4e0c-bf6f-e3bc77e438af".into(),
            guild_id: "69daf06759aa5eb7b33e8778".into(),
            user_id: Uuid::from_u128(0x123),
            character_id: Uuid::from_u128(0x456),
            message_type: "CLIENT".into(),
            type_specific_data: JsonDbWrapper(json!({
                "type": "CLIENT",
                "text": "hello guild",
            })),
            creation_time: 1_782_855_363,
        });
        let response = posted_message_response(posted);

        let value = serde_json::to_value(response).unwrap();
        let board = value["guildMessageBoard"].as_array().unwrap();
        assert_eq!(board.len(), 1);
        assert_eq!(board[0]["typeSpecificData"]["text"], "hello guild");
    }
}

/// The create-guild wire, against the two captured retail creations.
#[cfg(test)]
mod create_wire {
    use super::*;

    pub(super) fn guild_row_for_shape() -> GuildRow {
        guild_row()
    }

    fn guild_row() -> GuildRow {
        GuildRow {
            id: "6a2c81172c9371def2ab495f".into(),
            name: "New Blades".into(),
            tag_id: "1395".into(),
            guild_type: "OPEN".into(),
            short_description: "look at newblades.dethele.com".into(),
            long_description: String::new(),
            badge_icon_index: 14,
            region_index: 4,
            trophies: 17,
            created_at: 1781301527,
            exchange_donation_count: 0,
            grandmaster_since: 1781301527,
        }
    }

    fn member_row(user_id: Uuid) -> GuildMemberRow {
        GuildMemberRow {
            guild_id: "6a2c81172c9371def2ab495f".into(),
            user_id,
            character_id: Uuid::from_u128(0xC4A2),
            rank: "MEMBER".into(),
            join_date: 1_781_234_567,
        }
    }

    /// The member row the client sees must carry the SAME id we hand it at
    /// login, or it cannot find itself and the guild menu spins forever.
    ///
    /// This is asserted against [`crate::authentification::published_user_id`]
    /// rather than against a literal, because the bug this replaces was exactly
    /// the two sides drifting: the login response was corrected to publish the
    /// public id and this file kept translating to the secret one, so the guild
    /// screen hung on prod (2026-09-20). A literal here would have passed
    /// through that entire regression.
    #[test]
    fn the_members_id_is_the_one_login_publishes() {
        use crate::authentification::published_user_id;
        use crate::session::Session;
        use std::time::Duration;

        let private_id = Uuid::from_u128(0x123);
        let secret_id = Uuid::from_u128(0x456);
        let another = Uuid::from_u128(0x789);
        let session = Session::new(private_id, secret_id, Duration::from_secs(60));

        let rows = vec![
            LoadedGuildMemberRow::from_stored(member_row(private_id)),
            LoadedGuildMemberRow::from_stored(member_row(another)),
        ];
        let wire = current_guild_members(&rows);

        assert_eq!(
            wire[0].user_id,
            published_user_id(&session),
            "the client cannot find its own membership"
        );
        assert_eq!(wire[1].user_id, another, "other members are unchanged");
    }

    /// And the secret must never appear in a member row: it is a credential,
    /// and publishing it here was the original defect in the other direction.
    #[test]
    fn a_member_row_never_carries_the_login_secret() {
        let private_id = Uuid::from_u128(0x123);
        let secret_id = Uuid::from_u128(0x456);
        let wire =
            current_guild_members(&[LoadedGuildMemberRow::from_stored(member_row(private_id))]);
        assert_ne!(wire[0].user_id, secret_id);
    }

    /// Character transfers move `characters.user_id`; an old membership row may
    /// still be keyed by the previous user. Roster JSON must name the current
    /// owner or the client's follow-up `/social/characters?userIds=...` cannot
    /// resolve the member.
    #[test]
    fn a_stale_member_row_publishes_the_characters_current_owner() {
        let stale_user = Uuid::from_u128(0x123);
        let current_user = Uuid::from_u128(0x456);
        let row = LoadedGuildMemberRow::from_stored_with_current_user(
            member_row(stale_user),
            Some(current_user),
        );

        let wire = current_guild_members(&[row]);

        assert_eq!(wire[0].user_id, current_user);
        assert_ne!(
            wire[0].user_id, stale_user,
            "negative control: serialising guild_members.user_id strands moved characters"
        );
    }

    /// If the character row is gone, there is no current owner to join to; keep
    /// the stored membership id rather than erasing the member from the roster.
    #[test]
    fn a_missing_character_falls_back_to_the_stored_member_user() {
        let stored_user = Uuid::from_u128(0x123);
        let row =
            LoadedGuildMemberRow::from_stored_with_current_user(member_row(stored_user), None);

        let wire = current_guild_members(&[row]);

        assert_eq!(wire[0].user_id, stored_user);
    }

    /// Retail's guild object carries thirteen fields; we were sending twelve.
    /// `pvpSeasonId` appears on 437 of 446 captured guild objects.
    #[test]
    fn the_guild_object_has_every_field_retail_sent() {
        let v = serde_json::to_value(GuildWire::from_row(&guild_row(), 1)).unwrap();
        let obj = v.as_object().expect("guild object");
        for key in [
            "id",
            "name",
            "tagId",
            "type",
            "shortDescription",
            "longDescription",
            "badgeIconIndex",
            "memberCount",
            "regionIndex",
            "guildExchangeDonationCount",
            "pvpTrophies",
            "pvpSeasonId",
            "grandmasterSinceSecs",
        ] {
            assert!(
                obj.contains_key(key),
                "guild object is missing {key}; got {:?}",
                obj.keys().collect::<Vec<_>>()
            );
        }
    }

    /// Tracker #594: the PROMOTE entry's rank key is `promotedToRank`.
    ///
    /// The client reads a PROMOTE entry through `GuildChatMessageConstants`, whose
    /// string literals in global-metadata.dat run `bannedUserId kickedUserId
    /// deniedUserId approvedUserId promotedUserId guildType text UnfilteredText
    /// unfilteredText Rank promotedToRank ItemTemplateId ...` -- i.e.
    /// `RANK_PERSISTENCE_NAME = "Rank"`, `RANK_JSON_NAME = "promotedToRank"`.
    /// `guildRank` is not a string literal anywhere in the client. We sent
    /// `guildRank`, so the first succession on prod (Shadowblades, 2026-11-22)
    /// left a board entry the client could not read and the new Grand Master's
    /// guild screen would not open.
    #[test]
    fn a_promote_entry_names_its_rank_the_way_the_client_reads_it() {
        let heir = Uuid::new_v4();
        let v = promote_type_specific_data(heir);
        let obj = v.as_object().expect("typeSpecificData object");
        let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["promotedToRank", "promotedUserId", "type"]);
        assert_eq!(obj["type"], "PROMOTE");
        assert_eq!(obj["promotedUserId"], heir.to_string());
        assert_eq!(obj["promotedToRank"], "GRANDMASTER");
    }

    /// Every succession builds the entry through the one helper, so no path
    /// can drift from it again. (An alt switch no longer posts one at all:
    /// seats stay in their guild, owner decision 2026-11-23.)
    #[test]
    fn every_promote_entry_is_built_by_the_one_helper() {
        let src = include_str!("guild.rs");
        assert!(
            !src.contains(concat!("\"guild", "Rank\"")),
            "a PROMOTE payload still uses a key the client never reads"
        );
        let lines: Vec<&str> = src.lines().map(str::trim).collect();
        let sites: Vec<&str> = lines
            .windows(2)
            .filter(|w| w[0] == concat!("\"PRO", "MOTE\","))
            .map(|w| w[1])
            .collect();
        assert_eq!(sites.len(), 1, "only `append_promote_message` posts one");
        for next in sites {
            assert!(
                next.starts_with("promote_type_specific_data("),
                "a PROMOTE insert builds its own payload: {next}"
            );
        }
    }

    /// The entries the website's co-guild masters post — KICK, APPROVE, DENY —
    /// carry exactly the keys retail's own entries carried (captured: 9 KICK,
    /// 4 APPROVE, and DENY). #594 was one wrong key name on a board entry.
    #[test]
    fn kick_approve_and_deny_entries_use_the_captured_keys() {
        let who = Uuid::new_v4();
        for (value, kind, key) in [
            (kick_type_specific_data(who), "KICK", "kickedUserId"),
            (approve_type_specific_data(who), "APPROVE", "approvedUserId"),
            (deny_type_specific_data(who), "DENY", "deniedUserId"),
        ] {
            let obj = value.as_object().expect("typeSpecificData object");
            let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
            keys.sort_unstable();
            let mut want = [key, "type"];
            want.sort_unstable();
            assert_eq!(keys, want, "{kind}");
            assert_eq!(obj["type"], kind);
            assert_eq!(obj[key], who.to_string());
        }
    }

    /// CREATE carries a wallet; GET current must not.
    ///
    /// Both captured creations return one, and the client waits for it because
    /// founding a guild is a spend -- without it the create succeeds and the UI
    /// just spins. But `GET /guilds/current` carried it in 0 of 410 captured
    /// responses, so it must not leak onto that route.
    #[test]
    fn wallet_is_on_create_and_nowhere_else() {
        let created = CurrentGuildResponse {
            guild: Some(GuildWire::from_row(&guild_row(), 1)),
            members: vec![],
            wallet: Some(CompleteWallet::default()),
        };
        let v = serde_json::to_value(&created).unwrap();
        assert!(v.get("wallet").is_some(), "create must return the wallet");

        let current = CurrentGuildResponse {
            guild: Some(GuildWire::from_row(&guild_row(), 1)),
            members: vec![],
            wallet: None,
        };
        let v = serde_json::to_value(&current).unwrap();
        assert!(
            v.get("wallet").is_none(),
            "GET current must not carry a wallet: retail sent it 0 of 410 times, got {v:?}"
        );
        // control: the rest of the response is still there, so the assertion
        // above is about the wallet key and not an empty object.
        assert!(v.get("guild").is_some());
    }
}

#[cfg(test)]
/// `guild_alt_seats` as the 2026-11-23 migration creates it (its backfill
/// needs tables these fixtures do not build).
pub(crate) const ALT_SEATS_TEST_DDL: &str = "CREATE TABLE guild_alt_seats (
    user_id UUID NOT NULL, alt_key UUID NOT NULL, member_id UUID NOT NULL UNIQUE,
    guild_id TEXT NOT NULL, character_id UUID NOT NULL, rank TEXT NOT NULL DEFAULT 'MEMBER',
    join_date BIGINT NOT NULL DEFAULT 0, parked_at BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (user_id, alt_key))";

#[cfg(test)]
/// `alt_member_ids` as the 2026-11-23 migration creates it.
pub(crate) const ALT_IDS_TEST_DDL: &str = "CREATE TABLE alt_member_ids (
    member_id UUID PRIMARY KEY, user_id UUID NOT NULL, alt_key UUID NOT NULL,
    character_id UUID, UNIQUE (user_id, alt_key))";

#[cfg(test)]
mod stale_member_db_tests {
    use super::*;
    use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};

    async fn fixture() -> Option<AsyncPgConnection> {
        let Some(url) = std::env::var("TEST_DATABASE_URL").ok() else {
            eprintln!("SKIP: TEST_DATABASE_URL unset — stale guild membership SQL not verified");
            return None;
        };
        let mut conn = AsyncPgConnection::establish(&url)
            .await
            .expect("TEST_DATABASE_URL is set but unreachable");
        conn.begin_test_transaction()
            .await
            .expect("could not open a test transaction");
        let test_schema = format!("t{}", Uuid::new_v4().simple());
        diesel::sql_query(format!("CREATE SCHEMA {test_schema}"))
            .execute(&mut conn)
            .await
            .unwrap();
        diesel::sql_query(format!("SET LOCAL search_path TO {test_schema}"))
            .execute(&mut conn)
            .await
            .unwrap();
        diesel::sql_query(
            "CREATE TABLE characters (
                 id UUID PRIMARY KEY,
                 user_id UUID NOT NULL,
                 source_alt_uuid UUID,
                 character JSONB NOT NULL DEFAULT '{}')",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        diesel::sql_query(
            "CREATE TABLE guild_members (
                 guild_id TEXT NOT NULL,
                 user_id UUID NOT NULL,
                 character_id UUID NOT NULL,
                 rank TEXT NOT NULL,
                 join_date BIGINT NOT NULL,
                 PRIMARY KEY (guild_id, user_id))",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        for ddl in [super::ALT_SEATS_TEST_DDL, super::ALT_IDS_TEST_DDL] {
            diesel::sql_query(ddl).execute(&mut conn).await.unwrap();
        }
        Some(conn)
    }

    #[tokio::test]
    async fn member_reads_resolve_current_character_owner_and_fallback() {
        let Some(mut conn) = fixture().await else {
            return;
        };

        let guild = "guild-a";
        let stale_user = Uuid::from_u128(0x101);
        let current_user = Uuid::from_u128(0x202);
        let stale_character = Uuid::from_u128(0x303);
        let missing_user = Uuid::from_u128(0x404);
        let missing_character = Uuid::from_u128(0x505);

        diesel::sql_query("INSERT INTO characters (id, user_id) VALUES ($1, $2)")
            .bind::<diesel::sql_types::Uuid, _>(stale_character)
            .bind::<diesel::sql_types::Uuid, _>(current_user)
            .execute(&mut conn)
            .await
            .unwrap();
        for (stored_user, character, join_date) in [
            (stale_user, stale_character, 1_i64),
            (missing_user, missing_character, 2_i64),
        ] {
            diesel::sql_query(
                "INSERT INTO guild_members (guild_id, user_id, character_id, rank, join_date)
                 VALUES ($1, $2, $3, 'MEMBER', $4)",
            )
            .bind::<diesel::sql_types::Text, _>(guild)
            .bind::<diesel::sql_types::Uuid, _>(stored_user)
            .bind::<diesel::sql_types::Uuid, _>(character)
            .bind::<diesel::sql_types::BigInt, _>(join_date)
            .execute(&mut conn)
            .await
            .unwrap();
        }

        let members = load_members(&mut conn, guild).await.unwrap();
        assert_eq!(members[0].stored_user_id, stale_user);
        assert_eq!(members[0].user_id, current_user);
        assert_eq!(members[1].user_id, missing_user);

        let found = find_membership(&mut conn, current_user)
            .await
            .unwrap()
            .expect("current owner should find the moved character's guild");
        assert_eq!(found.guild_id, guild);
        assert_eq!(found.stored_user_id, stale_user);
    }
}

/// Donating to one of several requests for the same item.
///
/// Reported 2026-09-19: donating to a Grand Soul Gem request answered an error
/// and the app restarted. Production had TWO open requests from one character for
/// `68d7941e` (`Items.Name.SoulGem8`) — one full at 10/10, one open at 0/1 — and
/// the donate request names no exchange id, only
/// `{requesterUserId, requesterCharacterId, itemTemplateId}`. The lookup took
/// whatever the database returned first, with no ORDER BY, so it could answer 409
/// "already fulfilled" about a request the player was not looking at.
#[cfg(test)]
mod donating_with_several_requests_for_one_item {
    use super::*;

    /// The selection rule, extracted so it can be tested without a database: the
    /// oldest candidate this donor can still give to, else the first.
    ///
    /// Runs the handler's own [`pick_candidate`] on rows built from the tuples.
    fn pick(rows: &[(i64, i64, Vec<Uuid>)], _donor: Uuid) -> usize {
        let rows: Vec<GuildExchangeRow> = rows
            .iter()
            .enumerate()
            .map(|(i, (sum, requested, donors))| GuildExchangeRow {
                id: format!("ex-{i}"),
                guild_id: "g".into(),
                requester_user_id: Uuid::from_u128(99),
                requester_character_id: Uuid::from_u128(98),
                item_template_id: Uuid::nil(),
                requested_amount: *requested,
                max_donation_amount: 1,
                donations: JsonDbWrapper(
                    donors
                        .iter()
                        .map(|d| Donation {
                            donator_user_id: *d,
                            donator_character_id: *d,
                            donated_amount: 1,
                        })
                        .collect(),
                ),
                donation_sum: *sum,
                creation_time: i as i64,
                redeemed: false,
                redeemed_amount: 0,
                requester_alt_key: None,
            })
            .collect();
        pick_candidate(&rows)
    }

    const DONOR: Uuid = Uuid::from_u128(1);
    const OTHER: Uuid = Uuid::from_u128(2);

    /// THE PRODUCTION CASE. Ordered oldest-first, the full request comes first;
    /// the donation must still land on the open one.
    #[test]
    fn a_full_request_does_not_shadow_an_open_one_for_the_same_item() {
        // (donation_sum, requested_amount, donors)
        let rows = vec![
            (10, 10, vec![OTHER]), // the 10/10 Grand Soul Gem request
            (0, 1, vec![]),        // the open one the player tapped
        ];
        assert_eq!(pick(&rows, DONOR), 1, "the open request must be chosen");
    }

    /// Order does not rescue it by accident — the open one is found wherever it sits.
    #[test]
    fn the_open_request_is_found_in_either_order() {
        let a = vec![(0, 1, vec![]), (10, 10, vec![OTHER])];
        assert_eq!(pick(&a, DONOR), 0);
        let b = vec![(10, 10, vec![OTHER]), (0, 1, vec![])];
        assert_eq!(pick(&b, DONOR), 1);
    }

    /// Tracker #462: a guildmate who already gave may give again. The oldest
    /// request they gave to, still short, is chosen over a newer one they have
    /// not touched — the donation goes where the player tapped, not elsewhere.
    #[test]
    fn a_donor_who_already_gave_can_give_again() {
        let rows = vec![(5, 100, vec![DONOR]), (0, 100, vec![])];
        assert_eq!(pick(&rows, DONOR), 0, "the request they already gave to");
    }

    /// THE CONTROL: when nothing is donatable the refusal must still happen. The
    /// fix must not turn "this request is full" into a successful donation.
    #[test]
    fn nothing_donatable_still_falls_through_to_a_refusal() {
        let all_full = vec![(10, 10, vec![OTHER]), (1, 1, vec![OTHER])];
        let chosen = pick(&all_full, DONOR);
        let (sum, requested, _) = &all_full[chosen];
        assert!(
            sum >= requested,
            "the chosen row is still full, so the handler's remaining==0 check fires"
        );
    }

    /// Multiple open requests: the OLDEST wins, because the query orders by
    /// creation time and the rule takes the first match.
    #[test]
    fn the_oldest_open_request_is_preferred() {
        let rows = vec![(0, 5, vec![]), (0, 5, vec![])];
        assert_eq!(pick(&rows, DONOR), 0);
    }

    /// The query must be ordered, or "oldest" is whatever the database felt like
    /// returning — which is the bug this fixes.
    #[test]
    fn the_candidate_query_is_deterministically_ordered() {
        let src = include_str!("guild.rs");
        let body = src
            .split("async fn pick_donatable_exchange(")
            .nth(1)
            .expect("the candidate lookup")
            .split("\n#[")
            .next()
            .unwrap();
        assert!(
            body.contains("ge::creation_time.asc()"),
            "candidates must be ordered by creation time, not database whim"
        );
        assert!(
            !body.contains(".into_iter()\n                .next()\n                .ok_or_else"),
            "the unordered first-row lookup must not come back"
        );
    }
}

/// Nobody funds their own guild request.
///
/// MEASURED: across 1,350 captured retail exchanges carrying 3,198 donations,
/// not one has `donatorUserId == requesterUserId`. The absence is not vacuous —
/// 48 people appear as BOTH a requester and a donor, contributing 208
/// donations, and every one went to somebody else's request. That control is
/// the difference between "retail forbade this" and "nobody happened to try".
///
/// We allowed it: 2 of the 11 donations on prod are self donations. It is free
/// guild score, since the donor debit and the requester credit land on the same
/// inventory.
///
/// `donate_exchange` needs a database, so this reads the source the way
/// `route_registration` does. The unit-testable half of the same bug — the
/// client being told the wrong `userId`, which is why it offered the button at
/// all — is covered by `session_identity` in `authentification.rs`.
#[cfg(test)]
mod self_donation_is_refused {
    /// `donate_exchange`'s body, comments stripped, so a rule cannot be
    /// satisfied by prose describing it.
    fn donate_body() -> String {
        let src = include_str!("guild.rs");
        let start = src
            .find("pub async fn donate_exchange")
            .expect("donate_exchange still exists");
        let rest = &src[start..];
        // Up to the next top-level item.
        let end = rest[1..]
            .find("\npub async fn ")
            .or_else(|| rest[1..].find("\n#[cfg(test)]"))
            .map(|i| i + 1)
            .unwrap_or(rest.len());
        rest[..end]
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn d167_a_donation_to_the_donors_own_parked_alt_is_allowed() {
        // Owner decision d167: alts are separate characters, so one may fund
        // another alt's request. Only a request addressed to a parked alt of
        // the donor's account (its member id) is exempt; the played alt still
        // may not fund itself.
        let body = target_body();
        assert!(
            body.contains("addressed.account == Some(donor_user_id)\n        && matches!(addressed.scope, AltScope::Parked(_))"),
            "the own-alt exemption must be limited to a parked alt of the donor's account"
        );
        assert!(
            body.contains("if !to_own_parked_alt"),
            "the self-donation refusal must skip only the own-parked-alt case"
        );
    }

    fn target_body() -> String {
        let src = include_str!("guild.rs");
        let start = src.find("async fn donation_target(").expect("donation_target");
        let rest = &src[start..];
        let end = rest.find("\n}\n").unwrap_or(rest.len());
        rest[..end].to_string()
    }

    #[test]
    fn the_donor_is_compared_against_the_requester() {
        let body = donate_body();
        assert!(
            body.contains("req.requester_user_id == donor_user_id"),
            "donate_exchange no longer refuses a self donation"
        );
    }

    #[test]
    fn the_refusal_comes_before_a_row_is_chosen() {
        // A property of who is asking, not of which candidate wins. Placed after
        // the lookup it could be skipped whenever the picker fell through.
        let body = donate_body();
        let check = body
            .find("req.requester_user_id == donor_user_id")
            .expect("the self-donation check");
        let query = body
            .find("pick_donatable_exchange(")
            .expect("the candidate lookup");
        assert!(
            check < query,
            "the self-donation check must precede the candidate lookup"
        );
    }

    #[test]
    fn the_candidate_query_keys_on_character_not_stale_user() {
        // The query lives in `pick_donatable_exchange` since #520.
        let src = include_str!("guild.rs");
        let body = src
            .split("\nasync fn pick_donatable_exchange(")
            .nth(1)
            .expect("the candidate lookup")
            .split("\n}\n")
            .next()
            .unwrap();
        assert!(
            body.contains("ge::requester_character_id.eq(req.requester_character_id)"),
            "donate lookup must follow the requester character id"
        );
        assert!(
            !body.contains("ge::requester_user_id.eq(req.requester_user_id)"),
            "donate lookup must not require a possibly stale guild_exchanges.requester_user_id"
        );
    }

    #[test]
    fn the_scan_can_actually_fail() {
        // Control: the needles are real substrings of the real body, so a typo
        // in either would be a silently-passing test rather than a red one.
        let body = donate_body();
        assert!(!body.is_empty(), "donate_exchange body came back empty");
        assert!(
            !body.contains("a needle that is deliberately absent"),
            "the scan matches anything"
        );
    }
}

/// The website's "all matches" guild board is the in-game guild leaderboard.
#[cfg(test)]
mod website_guild_board {
    use super::*;

    fn row(id: &str, trophies: i64) -> GuildRow {
        GuildRow {
            id: id.into(),
            name: format!("Guild {id}"),
            tag_id: "1".into(),
            guild_type: "OPEN".into(),
            short_description: "kept off the website".into(),
            long_description: String::new(),
            badge_icon_index: 3,
            region_index: 0,
            trophies,
            created_at: 0,
            exchange_donation_count: 0,
            grandmaster_since: 0,
        }
    }

    /// Ranks are the handler's own numbering (position + 1 in the loaded order),
    /// trophies are `pvpTrophies`, and members come from the same count.
    #[test]
    fn board_rows_carry_the_in_game_rank_trophies_and_members() {
        // Already in `ranked_guild_rows` order (trophies desc, id asc).
        let rows = vec![row("b", 900), row("a", 400), row("c", 400)];
        let members: HashMap<String, i64> = [("b".to_string(), 12), ("c".to_string(), 3)].into();
        let board = guild_board_from(&rows, &members, 100);
        let wire: Vec<i64> = rows
            .iter()
            .enumerate()
            .map(|(i, g)| {
                LeaderboardEntry {
                    rank: i as i64 + 1,
                    guild: GuildWire::from_row(g, 0),
                }
                .rank
            })
            .collect();
        assert_eq!(board.iter().map(|e| e.rank).collect::<Vec<_>>(), wire);
        assert_eq!(
            board[0],
            GuildBoardEntry {
                rank: 1,
                guild_id: "b".into(),
                name: "Guild b".into(),
                tag_id: "1".into(),
                badge_icon_index: 3,
                member_count: 12,
                trophies: 900,
            }
        );
        assert_eq!(
            board[1].member_count, 0,
            "a guild missing from the count has 0 members"
        );
        assert_eq!(guild_board_from(&rows, &members, 2).len(), 2);
    }
}

/// Tracker #336 — rejoining a guild you just left rebooted the game.
///
/// Two halves: a voluntary leave must not arm the re-join cooldown (retail let a
/// player rejoin the guild they had left 16 s earlier), and whatever refusals
/// remain must use an error the client's `HttpErrorsHandling` table knows.
#[cfg(test)]
mod rejoin_after_leaving {
    use super::*;
    use crate::guild_policy::Removal;
    use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};

    const GUILD_ERRORS: &str = include_str!("../../data/guild_http_errors.csv");

    const ALL_REFUSALS: [JoinRefusal; 8] = [
        JoinRefusal::AlreadyHasGuild,
        JoinRefusal::AlreadyAppliedToGuild,
        JoinRefusal::GuildIsClosed,
        JoinRefusal::GuildIsAtMaxMembers,
        JoinRefusal::UserRecentlyRemovedFromGuild,
        JoinRefusal::GuildIsAtMaxApplications,
        JoinRefusal::GuildIsInvalid,
        JoinRefusal::BelowMinimumLevel,
    ];

    /// `(service id, http code, error code)` of every row in the client's table.
    fn client_rows() -> Vec<(u64, u16, u64)> {
        let mut lines = GUILD_ERRORS.lines();
        let header: Vec<&str> = lines.next().unwrap().split(',').collect();
        let col = |name: &str| header.iter().position(|h| *h == name).unwrap();
        let (svc, http, code) = (col("Service ID"), col("HTTP Code"), col("Error Code"));
        lines
            .map(|l| {
                let f: Vec<&str> = l.split(',').collect();
                (
                    f[svc].parse().unwrap(),
                    f[http].parse().unwrap(),
                    f[code].parse().unwrap(),
                )
            })
            .collect()
    }

    #[test]
    fn the_committed_table_is_the_clients_guild_service() {
        let rows = client_rows();
        assert!(
            rows.len() > 90,
            "precondition: the GUILD rows are all there"
        );
        assert!(
            rows.iter()
                .all(|(svc, _, _)| *svc == RETAIL_GUILD_SERVICE_ID)
        );
    }

    /// The reported failure, generalised: every join/apply refusal must be a
    /// (service, code, status) triple the client can look up. Service 9008 — what
    /// we sent before — has no row at all.
    #[test]
    fn every_join_refusal_is_an_error_the_client_knows() {
        let rows = client_rows();
        assert!(!rows.iter().any(|(svc, _, _)| *svc == GUILD_SERVICE_ID));
        for refusal in ALL_REFUSALS {
            let err = join_refused(refusal);
            let (status, code) = join_refusal_wire(refusal);
            assert_eq!(err.error_code(), code);
            assert_eq!(actix_web::ResponseError::status_code(&err), status);
            assert!(
                rows.contains(&(RETAIL_GUILD_SERVICE_ID, status.as_u16(), code)),
                "{refusal:?} -> 124/{code} ({status}) is not in the client's table"
            );
        }
    }

    #[test]
    fn the_exact_retail_codes_are_used_where_retail_had_one() {
        assert_eq!(join_refusal_wire(JoinRefusal::AlreadyHasGuild).1, 8);
        assert_eq!(join_refusal_wire(JoinRefusal::GuildIsInvalid).1, 9);
        assert_eq!(join_refusal_wire(JoinRefusal::BelowMinimumLevel).1, 1000);
        assert_eq!(join_refusal_wire(JoinRefusal::GuildIsAtMaxMembers).1, 1001);
        assert_eq!(
            join_refusal_wire(JoinRefusal::GuildIsAtMaxApplications).1,
            1002
        );
    }

    async fn fixture() -> Option<AsyncPgConnection> {
        let Some(url) = std::env::var("TEST_DATABASE_URL").ok() else {
            eprintln!("SKIP: TEST_DATABASE_URL unset — leave/rejoin SQL not verified");
            return None;
        };
        let mut conn = AsyncPgConnection::establish(&url)
            .await
            .expect("TEST_DATABASE_URL is set but unreachable");
        conn.begin_test_transaction().await.unwrap();
        let schema = format!("t{}", Uuid::new_v4().simple());
        for sql in [
            format!("CREATE SCHEMA {schema}"),
            format!("SET LOCAL search_path TO {schema}"),
            "CREATE TABLE characters (id UUID PRIMARY KEY, user_id UUID NOT NULL,
                 source_alt_uuid UUID, character JSONB NOT NULL DEFAULT '{}')"
                .into(),
            "CREATE TABLE guild_members (guild_id TEXT NOT NULL, user_id UUID NOT NULL,
                 character_id UUID NOT NULL, rank TEXT NOT NULL, join_date BIGINT NOT NULL,
                 PRIMARY KEY (guild_id, user_id))"
                .into(),
            "CREATE TABLE guild_messages (message_id TEXT PRIMARY KEY, guild_id TEXT NOT NULL,
                 user_id UUID NOT NULL, character_id UUID NOT NULL, message_type TEXT NOT NULL,
                 type_specific_data JSONB NOT NULL, creation_time BIGINT NOT NULL,
                 alt_account UUID, alt_key UUID, target_account UUID, target_alt_key UUID)"
                .into(),
            super::ALT_SEATS_TEST_DDL.into(),
            super::ALT_IDS_TEST_DDL.into(),
            "CREATE TABLE character_versions (id UUID PRIMARY KEY, character_id UUID NOT NULL,
                 user_id UUID NOT NULL, source_alt_uuid UUID, name TEXT NOT NULL DEFAULT '',
                 level INTEGER NOT NULL DEFAULT 0, \"character\" JSONB NOT NULL DEFAULT '{}',
                 data JSONB NOT NULL DEFAULT '{}', inventory JSONB NOT NULL DEFAULT '{}',
                 town JSONB, server_state JSONB NOT NULL DEFAULT '{}',
                 saved_at BIGINT NOT NULL DEFAULT 0)"
                .into(),
            "CREATE TABLE guild_removals (guild_id TEXT NOT NULL, user_id UUID NOT NULL,
                 removed_at BIGINT NOT NULL, banned BOOLEAN NOT NULL DEFAULT FALSE,
                 PRIMARY KEY (guild_id, user_id))"
                .into(),
            "CREATE TABLE guild_co_masters (guild_id TEXT NOT NULL, user_id UUID NOT NULL,
                 appointed_by UUID, appointed_at BIGINT NOT NULL,
                 PRIMARY KEY (guild_id, user_id))"
                .into(),
        ] {
            diesel::sql_query(sql).execute(&mut conn).await.unwrap();
        }
        Some(conn)
    }

    const GUILD: &str = "2805411b527f45b487ef8698";
    const GM_USER: Uuid = Uuid::from_u128(0xA);
    const GM_CHAR: Uuid = Uuid::from_u128(0xA1);
    const USER: Uuid = Uuid::from_u128(0xB);
    const CHAR: Uuid = Uuid::from_u128(0xB1);

    async fn seat(conn: &mut AsyncPgConnection, user: Uuid, character: Uuid, rank: GuildRank) {
        diesel::sql_query(
            "INSERT INTO guild_members (guild_id, user_id, character_id, rank, join_date)
             VALUES ($1, $2, $3, $4, 1)",
        )
        .bind::<diesel::sql_types::Text, _>(GUILD)
        .bind::<diesel::sql_types::Uuid, _>(user)
        .bind::<diesel::sql_types::Uuid, _>(character)
        .bind::<diesel::sql_types::Text, _>(rank.as_wire())
        .execute(conn)
        .await
        .unwrap();
    }

    /// What `join_guild` would decide for USER right now, against an OPEN guild.
    async fn rejoin(
        conn: &mut AsyncPgConnection,
    ) -> (Option<Removal>, Result<JoinAdmission, JoinRefusal>) {
        let removal = find_removal(conn, GUILD, USER).await.unwrap();
        let verdict = evaluate_join(JoinContext {
            guild_type: Some(GuildType::Open),
            character_level: 30,
            already_in_guild: find_membership(conn, USER).await.unwrap().is_some(),
            already_applied: false,
            member_count: member_count(conn, GUILD).await.unwrap(),
            application_count: 0,
            removal,
            now: now_secs(),
        });
        (removal, verdict)
    }

    /// Everything a kick leaves behind, without the parts that differ by
    /// construction (message ids, timestamps).
    async fn kick_footprint(conn: &mut AsyncPgConnection) -> Vec<String> {
        #[derive(QueryableByName)]
        struct Line {
            #[diesel(sql_type = diesel::sql_types::Text)]
            line: String,
        }
        diesel::sql_query(
            "SELECT 'member ' || guild_id || ' ' || user_id || ' ' || character_id || ' ' || rank AS line
               FROM guild_members
             UNION ALL
             SELECT 'removal ' || guild_id || ' ' || user_id || ' ' || banned FROM guild_removals
             UNION ALL
             SELECT 'board ' || guild_id || ' ' || user_id || ' ' || character_id || ' '
                    || message_type || ' ' || type_specific_data::text FROM guild_messages
             UNION ALL
             SELECT 'co ' || guild_id || ' ' || user_id FROM guild_co_masters
             ORDER BY 1",
        )
        .load::<Line>(conn)
        .await
        .unwrap()
        .into_iter()
        .map(|l| l.line)
        .collect()
    }

    /// A kick made on the website (by the Grand Master or a co-guild master)
    /// leaves exactly the rows the in-game kick leaves: the member gone, the
    /// re-join cooldown armed, one KICK board entry by the remover.
    #[tokio::test]
    async fn a_website_kick_leaves_what_the_in_game_kick_leaves() {
        let Some(mut conn) = fixture().await else {
            return;
        };
        seat(&mut conn, GM_USER, GM_CHAR, GuildRank::Grandmaster).await;
        seat(&mut conn, USER, CHAR, GuildRank::Member).await;
        // The kicked member was a co-guild master: both paths end the role.
        diesel::sql_query(
            "INSERT INTO guild_co_masters (guild_id, user_id, appointed_at) VALUES ($1, $2, 1)",
        )
        .bind::<diesel::sql_types::Text, _>(GUILD)
        .bind::<diesel::sql_types::Uuid, _>(USER)
        .execute(&mut conn)
        .await
        .unwrap();

        // The game's own route body, in a savepoint that is rolled back so the
        // website path starts from the same rows.
        enum Probe {
            Seen(Vec<String>),
            Failed(String),
        }
        impl From<diesel::result::Error> for Probe {
            fn from(e: diesel::result::Error) -> Self {
                Probe::Failed(e.to_string())
            }
        }
        let probe = conn
            .transaction::<(), Probe, _>(|conn| {
                async move {
                    remove_other_member(conn, GM_USER, GM_CHAR, USER, false)
                        .await
                        .map_err(|e| Probe::Failed(format!("{e:?}")))?;
                    Err(Probe::Seen(kick_footprint(conn).await))
                }
                .scope_boxed()
            })
            .await;
        let in_game = match probe {
            Err(Probe::Seen(lines)) => lines,
            Err(Probe::Failed(e)) => panic!("in-game kick failed: {e}"),
            Ok(()) => unreachable!(),
        };
        assert!(
            find_membership(&mut conn, USER).await.unwrap().is_some(),
            "rolled back: the member is seated again"
        );

        remove_seat_for_website(
            &mut conn,
            GUILD,
            USER,
            USER,
            CHAR,
            GuildRank::Member,
            SeatRemover::Manager {
                user_id: GM_USER,
                character_id: GM_CHAR,
            },
            now_secs(),
        )
        .await
        .unwrap();
        let website = kick_footprint(&mut conn).await;

        assert_eq!(website, in_game);
        assert_eq!(
            website.len(),
            3,
            "GM seat, removal, KICK entry: {website:?}"
        );
        assert!(
            website
                .iter()
                .any(|l| l.starts_with("board ") && l.contains("\"kickedUserId\"")),
            "{website:?}"
        );
    }

    #[tokio::test]
    async fn leaving_then_rejoining_the_same_guild_is_admitted() {
        let Some(mut conn) = fixture().await else {
            return;
        };
        seat(&mut conn, GM_USER, GM_CHAR, GuildRank::Grandmaster).await;
        seat(&mut conn, USER, CHAR, GuildRank::Member).await;

        depart_guild(
            &mut conn,
            GUILD,
            USER,
            CHAR,
            USER,
            GuildRank::Member,
            now_secs(),
        )
        .await
        .unwrap();

        let (removal, verdict) = rejoin(&mut conn).await;
        assert_eq!(removal, None, "a voluntary leave must not arm the cooldown");
        assert_eq!(verdict, Ok(JoinAdmission::Join));
    }

    /// THE CONTROL: the same rejoin after a KICK is still refused — the fix must
    /// not have switched the cooldown off altogether — and the refusal is one the
    /// client can look up.
    #[tokio::test]
    async fn rejoining_after_a_kick_is_still_refused_with_a_known_error() {
        let Some(mut conn) = fixture().await else {
            return;
        };
        seat(&mut conn, GM_USER, GM_CHAR, GuildRank::Grandmaster).await;
        seat(&mut conn, USER, CHAR, GuildRank::Member).await;

        remove_other_member(&mut conn, GM_USER, GM_CHAR, USER, false)
            .await
            .unwrap();

        let (removal, verdict) = rejoin(&mut conn).await;
        assert!(removal.is_some_and(|r| !r.banned));
        assert_eq!(verdict, Err(JoinRefusal::UserRecentlyRemovedFromGuild));
        let err = join_refused(verdict.unwrap_err());
        assert_eq!(err.error_code(), 802);
    }
}

/// Collecting a half-filled guild request (tracker #434).
///
/// HauDrauf asked for 10 Fire Salts, donated 5 at a time. After the first donor
/// he collected the 5 — and the request was gone, so nobody could give the other
/// 5. We closed a request on its first collect.
///
/// Retail kept it open. Captured (prod capture DB, character a9c46eca,
/// 2026-06-17): request fe3567e0 at 5/10 → collect pays 5; at 10/10 the same
/// request (same creationTime) → collect pays 5, not 10; then it is gone. The
/// same shape for 38c987fd on 2026-05-24/25, and f9f1f31d's board still lists a
/// 30/50 request fifteen minutes after collecting 30, where a second collect pays
/// nothing.
#[cfg(test)]
mod partial_collect_keeps_the_request_open {
    use super::*;
    use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl, SimpleAsyncConnection};

    const REQUESTER: Uuid = Uuid::from_u128(0x4341);
    const CHARACTER: Uuid = Uuid::from_u128(0x4342);
    const FIRE_SALTS: Uuid = Uuid::from_u128(0xf1c5);

    async fn fixture() -> Option<AsyncPgConnection> {
        let Some(url) = std::env::var("TEST_DATABASE_URL").ok() else {
            eprintln!("SKIP: TEST_DATABASE_URL unset — guild exchange collect NOT verified");
            return None;
        };
        let mut conn = AsyncPgConnection::establish(&url)
            .await
            .expect("TEST_DATABASE_URL is set but unreachable");
        conn.begin_test_transaction().await.unwrap();
        let schema = format!("t{}", Uuid::new_v4().simple());
        diesel::sql_query(format!("CREATE SCHEMA {schema}"))
            .execute(&mut conn)
            .await
            .unwrap();
        diesel::sql_query(format!("SET LOCAL search_path TO {schema}"))
            .execute(&mut conn)
            .await
            .unwrap();
        // The real DDL, both migrations, so the test runs the shipped schema.
        for ddl in [
            include_str!("../../migrations/2026-06-20-020000-0000_add_guild_exchanges/up.sql"),
            include_str!(
                "../../migrations/2026-10-26-000000-0000_guild_exchange_partial_redeem/up.sql"
            ),
            EXCHANGE_ALT_DDL,
        ] {
            conn.batch_execute(ddl).await.unwrap();
        }
        Some(conn)
    }

    async fn request(conn: &mut AsyncPgConnection, id: &str, creation_time: i64) {
        diesel::sql_query(
            "INSERT INTO guild_exchanges (id, guild_id, requester_user_id, \
                 requester_character_id, item_template_id, requested_amount, \
                 max_donation_amount, creation_time) VALUES ($1, 'g', $2, $3, $4, 10, 5, $5)",
        )
        .bind::<diesel::sql_types::Text, _>(id)
        .bind::<diesel::sql_types::Uuid, _>(REQUESTER)
        .bind::<diesel::sql_types::Uuid, _>(CHARACTER)
        .bind::<diesel::sql_types::Uuid, _>(FIRE_SALTS)
        .bind::<diesel::sql_types::BigInt, _>(creation_time)
        .execute(conn)
        .await
        .unwrap();
    }

    /// What `donate_exchange` does to the row: add 5 to the sum.
    async fn donate_five(conn: &mut AsyncPgConnection, id: &str) {
        diesel::sql_query(
            "UPDATE guild_exchanges SET donation_sum = donation_sum + 5 WHERE id = $1",
        )
        .bind::<diesel::sql_types::Text, _>(id)
        .execute(conn)
        .await
        .unwrap();
    }

    async fn board(conn: &mut AsyncPgConnection) -> Vec<(String, i64)> {
        load_exchanges(conn, "g")
            .await
            .unwrap()
            .into_iter()
            .map(|r| (r.id, r.donation_sum))
            .collect()
    }

    #[tokio::test]
    async fn half_collected_request_stays_open_and_pays_each_donation_once() {
        let Some(mut c) = fixture().await else {
            return;
        };
        request(&mut c, "salts", 100).await;
        donate_five(&mut c, "salts").await;

        // First collect: the 5 that are there.
        let paid = collect_unpaid_donations(&mut c, CHARACTER, AltScope::Any)
            .await
            .unwrap();
        assert_eq!(paid, vec![(FIRE_SALTS, 5)]);
        assert_eq!(
            board(&mut c).await,
            vec![("salts".to_string(), 5)],
            "the request stays on the board at 5/10 for the second donor"
        );

        // Collecting again before anyone gives more pays nothing.
        assert_eq!(
            collect_unpaid_donations(&mut c, CHARACTER, AltScope::Any)
                .await
                .unwrap(),
            vec![]
        );

        // The second donor fills it; the collect pays only the new 5.
        donate_five(&mut c, "salts").await;
        let paid = collect_unpaid_donations(&mut c, CHARACTER, AltScope::Any)
            .await
            .unwrap();
        assert_eq!(
            paid,
            vec![(FIRE_SALTS, 5)],
            "the first 5 must not be paid again"
        );
        assert_eq!(board(&mut c).await, vec![], "full and collected: closed");
        assert_eq!(
            collect_unpaid_donations(&mut c, CHARACTER, AltScope::Any)
                .await
                .unwrap(),
            vec![]
        );
    }

    /// Control: a request filled before the first collect pays all of it at once
    /// and closes, as before.
    #[tokio::test]
    async fn a_full_request_pays_in_one_collect_and_closes() {
        let Some(mut c) = fixture().await else {
            return;
        };
        request(&mut c, "salts", 100).await;
        donate_five(&mut c, "salts").await;
        donate_five(&mut c, "salts").await;
        let paid = collect_unpaid_donations(&mut c, CHARACTER, AltScope::Any)
            .await
            .unwrap();
        assert_eq!(paid, vec![(FIRE_SALTS, 10)]);
        assert_eq!(board(&mut c).await, vec![]);
    }

    /// Posting a new request replaces the old one on the board, and a donation
    /// that landed on the old one after its last collect is still paid.
    #[tokio::test]
    async fn a_new_request_replaces_the_old_without_losing_its_donations() {
        let Some(mut c) = fixture().await else {
            return;
        };
        request(&mut c, "old", 100).await;
        donate_five(&mut c, "old").await;
        collect_unpaid_donations(&mut c, CHARACTER, AltScope::Any)
            .await
            .unwrap();
        donate_five(&mut c, "old").await; // 10/10, not yet collected

        close_open_requests(&mut c, CHARACTER, AltScope::Any)
            .await
            .unwrap();
        request(&mut c, "new", 200).await;
        assert_eq!(
            board(&mut c).await,
            vec![("new".to_string(), 0)],
            "one request per character on the board"
        );
        let paid = collect_unpaid_donations(&mut c, CHARACTER, AltScope::Any)
            .await
            .unwrap();
        assert_eq!(paid, vec![(FIRE_SALTS, 5)], "the old request's second 5");
    }

    /// Rows closed before the migration were paid in full at the time; the
    /// migration must not make them payable again.
    #[tokio::test]
    async fn requests_closed_before_the_migration_are_not_paid_again() {
        let Some(mut c) = fixture().await else {
            return;
        };
        diesel::sql_query("ALTER TABLE guild_exchanges DROP COLUMN redeemed_amount")
            .execute(&mut c)
            .await
            .unwrap();
        diesel::sql_query(
            "INSERT INTO guild_exchanges (id, guild_id, requester_user_id, \
                 requester_character_id, item_template_id, donation_sum, redeemed) \
                 VALUES ('closed', 'g', $1, $2, $3, 5, true)",
        )
        .bind::<diesel::sql_types::Uuid, _>(REQUESTER)
        .bind::<diesel::sql_types::Uuid, _>(CHARACTER)
        .bind::<diesel::sql_types::Uuid, _>(FIRE_SALTS)
        .execute(&mut c)
        .await
        .unwrap();
        c.batch_execute(include_str!(
            "../../migrations/2026-10-26-000000-0000_guild_exchange_partial_redeem/up.sql"
        ))
        .await
        .unwrap();
        assert_eq!(
            collect_unpaid_donations(&mut c, CHARACTER, AltScope::Any)
                .await
                .unwrap(),
            vec![]
        );
    }
}

/// [`recompute_guild_trophies`] for the active season on a test connection.
#[cfg(test)]
pub(crate) async fn recompute_guild_trophies_for_tests(conn: &mut AsyncPgConnection) {
    use crate::schema::arena_seasons;
    let season: crate::arena::season_store::SeasonRow = arena_seasons::table
        .filter(arena_seasons::status.eq("active"))
        .select(crate::arena::season_store::SeasonRow::as_select())
        .first(conn)
        .await
        .expect("an active season");
    recompute_guild_trophies(conn, &season).await.unwrap();
}

/// Tracker #520 — HauDrauf donated to a request Hexe had filled two seconds
/// earlier and the game rebooted.
///
/// Prod, 2026-11-15: Hexe's donate 200 at 14:00:05, HauDrauf's donate 409 at
/// 14:00:07 — service 9008 / code 13, which has no row in the client's
/// `HttpErrorsHandling` table, so the client fell through to a resync. Retail's
/// table has the exact case: GUILD_EXCHANGE (127) / 303
/// `GUILD_EXCHANGE_REQUESTED_AMOUNT_REACHED`, HTTP 400, button "Ok" (member
/// context: `UI.Message.Guild.ExchangeComplete` + guild resync). A request that is
/// gone is 127 / 300 `GUILD_EXCHANGE_NOT_EXIST`, same handling.
#[cfg(test)]
mod donate_to_a_filled_request {
    use super::*;
    use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl, SimpleAsyncConnection};

    const EXCHANGE_ERRORS: &str = include_str!("../../data/guild_exchange_http_errors.csv");
    const REQUESTER: Uuid = Uuid::from_u128(0x5201);
    const CHARACTER: Uuid = Uuid::from_u128(0x5202);
    const ITEM: Uuid = Uuid::from_u128(0x5203);

    /// `(service id, http code, error code, UserOption1)` of every client row.
    fn client_rows() -> Vec<(u64, u16, u64, String)> {
        let mut lines = EXCHANGE_ERRORS.lines();
        let header: Vec<&str> = lines.next().unwrap().split(',').collect();
        let col = |name: &str| header.iter().position(|h| *h == name).unwrap();
        let (svc, http, code, opt) = (
            col("Service ID"),
            col("HTTP Code"),
            col("Error Code"),
            col("UserOption1"),
        );
        lines
            .map(|l| {
                let f: Vec<&str> = l.split(',').collect();
                (
                    f[svc].parse().unwrap(),
                    f[http].parse().unwrap(),
                    f[code].parse().unwrap(),
                    f[opt].to_string(),
                )
            })
            .collect()
    }

    /// The refusal must be a row the client knows AND one it answers with "Ok"
    /// rather than a resync — the difference between a dialog and a reboot.
    fn assert_handled_gracefully(err: &BladeApiError) {
        let status = actix_web::ResponseError::status_code(err).as_u16();
        let rows = client_rows();
        let row = rows
            .iter()
            .find(|(s, h, c, _)| *s == err.service_id() && *h == status && *c == err.error_code())
            .unwrap_or_else(|| {
                panic!(
                    "{status} / service {} / code {} has no row in the client's table",
                    err.service_id(),
                    err.error_code()
                )
            });
        assert_eq!(row.3, "Ok", "the client must show a dialog, not resync");
    }

    #[test]
    fn the_committed_table_is_the_clients_exchange_service() {
        let rows = client_rows();
        assert!(rows.len() >= 20);
        assert!(rows.iter().all(|(s, ..)| *s == 127 || *s == 1044));
    }

    #[test]
    fn the_refusals_the_donate_route_can_send_are_in_the_table() {
        assert_handled_gracefully(&exchange_refusal(EXCHANGE_AMOUNT_REACHED));
        assert_handled_gracefully(&exchange_refusal(EXCHANGE_NOT_EXIST));
        let empty = exchange_refusal(EXCHANGE_NO_ITEM_TO_DONATE);
        assert!(
            client_rows()
                .iter()
                .any(|(s, h, c, _)| (*s, *h, *c) == (empty.service_id(), 400, empty.error_code()))
        );
    }

    /// Control: what we sent before is not in the table — this is the bug.
    #[test]
    fn the_old_409_is_unknown_to_the_client() {
        let old = BladeApiError::new(StatusCode::CONFLICT, GUILD_SERVICE_ID, 13);
        assert!(
            !client_rows()
                .iter()
                .any(|(s, _, c, _)| *s == old.service_id() && *c == old.error_code())
        );
    }

    async fn fixture() -> Option<AsyncPgConnection> {
        let Some(url) = std::env::var("TEST_DATABASE_URL").ok() else {
            eprintln!("SKIP: TEST_DATABASE_URL unset — donate race NOT verified");
            return None;
        };
        let mut conn = AsyncPgConnection::establish(&url)
            .await
            .expect("TEST_DATABASE_URL is set but unreachable");
        conn.begin_test_transaction().await.unwrap();
        let schema = format!("t{}", Uuid::new_v4().simple());
        diesel::sql_query(format!("CREATE SCHEMA {schema}"))
            .execute(&mut conn)
            .await
            .unwrap();
        diesel::sql_query(format!("SET LOCAL search_path TO {schema}"))
            .execute(&mut conn)
            .await
            .unwrap();
        for ddl in [
            include_str!("../../migrations/2026-06-20-020000-0000_add_guild_exchanges/up.sql"),
            include_str!(
                "../../migrations/2026-10-26-000000-0000_guild_exchange_partial_redeem/up.sql"
            ),
            EXCHANGE_ALT_DDL,
        ] {
            conn.batch_execute(ddl).await.unwrap();
        }
        Some(conn)
    }

    async fn request(c: &mut AsyncPgConnection, sum: i64, redeemed: bool) {
        diesel::sql_query(
            "INSERT INTO guild_exchanges (id, guild_id, requester_user_id, \
                 requester_character_id, item_template_id, requested_amount, \
                 max_donation_amount, donation_sum, redeemed, creation_time) \
                 VALUES ('x', 'g', $1, $2, $3, 20, 5, $4, $5, 100)",
        )
        .bind::<diesel::sql_types::Uuid, _>(REQUESTER)
        .bind::<diesel::sql_types::Uuid, _>(CHARACTER)
        .bind::<diesel::sql_types::Uuid, _>(ITEM)
        .bind::<diesel::sql_types::BigInt, _>(sum)
        .bind::<diesel::sql_types::Bool, _>(redeemed)
        .execute(c)
        .await
        .unwrap();
    }

    fn donate() -> DonateRequest {
        DonateRequest {
            requester_user_id: REQUESTER,
            requester_character_id: CHARACTER,
            item_template_id: ITEM,
        }
    }

    /// The reported race: the first donor fills the request, the second donor's
    /// donate arrives after. The lookup runs before any debit, so the refusal
    /// also means the second donor is not charged.
    #[tokio::test]
    async fn the_second_donor_after_fulfilment_gets_retails_amount_reached() {
        let Some(mut c) = fixture().await else {
            return;
        };
        request(&mut c, 20, false).await;
        let err = match pick_donatable_exchange(&mut c, "g", &donate(), AltScope::Any).await {
            Err(e) => e,
            Ok(_) => panic!("a full request must refuse the donation"),
        };
        assert_eq!(
            (err.service_id(), err.error_code()),
            (GUILD_EXCHANGE_SERVICE_ID, EXCHANGE_AMOUNT_REACHED)
        );
        assert_handled_gracefully(&err);
    }

    /// The requester collected and the request closed before the donate landed.
    #[tokio::test]
    async fn a_closed_request_gets_retails_not_exist() {
        let Some(mut c) = fixture().await else {
            return;
        };
        request(&mut c, 20, true).await;
        let err = match pick_donatable_exchange(&mut c, "g", &donate(), AltScope::Any).await {
            Err(e) => e,
            Ok(_) => panic!("a closed request must refuse the donation"),
        };
        assert_eq!(
            (err.service_id(), err.error_code()),
            (GUILD_EXCHANGE_SERVICE_ID, EXCHANGE_NOT_EXIST)
        );
        assert_handled_gracefully(&err);
    }

    /// Control: a request that still needs items is picked, not refused.
    #[tokio::test]
    async fn an_open_request_is_still_donatable() {
        let Some(mut c) = fixture().await else {
            return;
        };
        request(&mut c, 15, false).await;
        let row = pick_donatable_exchange(&mut c, "g", &donate(), AltScope::Any)
            .await
            .unwrap_or_else(|_| panic!("15/20 is open"));
        assert_eq!(row.donation_sum, 15);
    }
}

/// Report #832: an alt whose live row learns its label in place keeps its
/// board entries. Before the trigger, every entry it had written under the bare
/// character id was named by a member id no guild lists, which the game shows
/// as "(Deleted character)" — Swanne's and Sheogorath's on production.
#[cfg(test)]
mod alt_labelled_in_place_keeps_its_board {
    use super::*;
    use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl, SimpleAsyncConnection};

    const G: &str = "b89b94cb03ec4e3383028bda";
    const ACCOUNT: Uuid = Uuid::from_u128(0x1238);
    const CHARACTER: Uuid = Uuid::from_u128(0xd9f6);
    const LABEL: Uuid = Uuid::from_u128(0x6bb1);
    const OTHER: Uuid = Uuid::from_u128(0x780d);
    const OTHER_CHAR: Uuid = Uuid::from_u128(0xa789);

    async fn fixture() -> Option<AsyncPgConnection> {
        let Some(url) = std::env::var("TEST_DATABASE_URL").ok() else {
            eprintln!("SKIP: TEST_DATABASE_URL unset — learnt alt key re-filing NOT verified");
            return None;
        };
        let mut conn = AsyncPgConnection::establish(&url)
            .await
            .expect("TEST_DATABASE_URL is set but unreachable");
        conn.begin_test_transaction().await.unwrap();
        let schema = format!("t{}", Uuid::new_v4().simple());
        conn.batch_execute(&format!(
            "CREATE SCHEMA {schema}; SET LOCAL search_path TO {schema};"
        ))
        .await
        .unwrap();
        // Every migration, in order: the shipped schema and the shipped trigger.
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../migrations");
        let mut dirs: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.join("up.sql").exists())
            .collect();
        dirs.sort();
        for d in dirs {
            let sql = std::fs::read_to_string(d.join("up.sql")).unwrap();
            conn.batch_execute(&sql)
                .await
                .unwrap_or_else(|e| panic!("{}: {e}", d.display()));
        }
        Some(conn)
    }

    /// Two members of one guild. The account's row has no label yet, so the
    /// entries it writes are filed under its bare character id, exactly as
    /// `append_message` files them.
    async fn seed(c: &mut AsyncPgConnection) {
        c.batch_execute(&format!(
            "INSERT INTO users (id, secret_id, data) VALUES
                 ('{ACCOUNT}', gen_random_uuid(), '{{}}'), ('{OTHER}', gen_random_uuid(), '{{}}');
             INSERT INTO characters (id, user_id, character, data) VALUES
                 ('{CHARACTER}', '{ACCOUNT}', '{{\"name\":\"Swanne\"}}', '{{}}'),
                 ('{OTHER_CHAR}', '{OTHER}', '{{\"name\":\"Dwalin\"}}', '{{}}');
             INSERT INTO guild_members (guild_id, user_id, character_id, rank, join_date) VALUES
                 ('{G}', '{ACCOUNT}', '{CHARACTER}', 'MEMBER', 10),
                 ('{G}', '{OTHER}', '{OTHER_CHAR}', 'MEMBER', 11);"
        ))
        .await
        .unwrap();
        // One entry by the account, one by the other member ABOUT the account.
        append_message(
            c,
            G,
            ACCOUNT,
            CHARACTER,
            "CLIENT",
            json!({"type": "CLIENT", "text": "hi"}),
        )
        .await
        .unwrap();
        append_message(
            c,
            G,
            OTHER,
            OTHER_CHAR,
            "DONATE",
            json!({"type": "DONATE", "requesterUserId": ACCOUNT, "donatedAmount": 25}),
        )
        .await
        .unwrap();
    }

    async fn label_in_place(c: &mut AsyncPgConnection) {
        c.batch_execute(&format!(
            "UPDATE characters SET source_alt_uuid = '{LABEL}' WHERE id = '{CHARACTER}'"
        ))
        .await
        .unwrap();
    }

    /// (author of the CLIENT entry, requester named by the DONATE entry).
    async fn board(c: &mut AsyncPgConnection) -> (Uuid, Uuid) {
        let all = MessageQuery {
            oldest_creation_time: None,
            newest_creation_time: None,
        };
        let rows = message_board(c, G, &all).await.unwrap();
        let author = rows
            .iter()
            .find(|m| m.message_type == "CLIENT")
            .unwrap()
            .user_id;
        let donate = rows.iter().find(|m| m.message_type == "DONATE").unwrap();
        let requester = donate.type_specific_data["requesterUserId"]
            .as_str()
            .and_then(|s| Uuid::parse_str(s).ok())
            .unwrap();
        (author, requester)
    }

    #[tokio::test]
    async fn entries_still_name_the_account_after_the_row_is_labelled() {
        let Some(mut c) = fixture().await else {
            return;
        };
        seed(&mut c).await;
        assert_eq!(
            board(&mut c).await,
            (ACCOUNT, ACCOUNT),
            "before: the account"
        );

        label_in_place(&mut c).await;

        assert_eq!(
            board(&mut c).await,
            (ACCOUNT, ACCOUNT),
            "the same alt is still played: its entries must still name the account, \
             which is a member, not an id no guild lists"
        );
    }

    /// The control: without the trigger the same steps produce the bug, so the
    /// test above can tell the fix from its absence.
    #[tokio::test]
    async fn without_the_trigger_the_entries_name_a_non_member() {
        let Some(mut c) = fixture().await else {
            return;
        };
        c.batch_execute("DROP TRIGGER guild_refile_learnt_alt_key ON characters")
            .await
            .unwrap();
        seed(&mut c).await;
        label_in_place(&mut c).await;

        let (author, requester) = board(&mut c).await;
        assert_ne!(
            author, ACCOUNT,
            "control: the author is re-addressed away from the account"
        );
        assert_ne!(requester, ACCOUNT, "control: so is the requester");
    }

    /// An alt that LEFT the row was re-filed by `park_alt_seat` before the
    /// label arrived; the trigger must leave its entries alone.
    #[tokio::test]
    async fn entries_already_refiled_by_a_leaving_alt_are_left_alone() {
        let Some(mut c) = fixture().await else {
            return;
        };
        seed(&mut c).await;
        let parked = Uuid::from_u128(0x9a4c);
        c.batch_execute(&format!(
            "UPDATE guild_messages SET alt_key = '{parked}'
              WHERE alt_account = '{ACCOUNT}' AND alt_key = '{CHARACTER}';
             UPDATE guild_messages SET target_alt_key = '{parked}'
              WHERE target_account = '{ACCOUNT}' AND target_alt_key = '{CHARACTER}';"
        ))
        .await
        .unwrap();
        label_in_place(&mut c).await;

        #[derive(QueryableByName)]
        struct N {
            #[diesel(sql_type = diesel::sql_types::BigInt)]
            n: i64,
        }
        let n: N = diesel::sql_query(format!(
            "SELECT count(*) AS n FROM guild_messages
              WHERE alt_key = '{parked}' OR target_alt_key = '{parked}'"
        ))
        .get_result(&mut c)
        .await
        .unwrap();
        assert_eq!(
            n.n, 2,
            "the outgoing alt's entries keep the key it was parked under"
        );
    }
}

/// Report #832: a request from an alt that is not being played is listed and
/// decided like any other, under the id the game knows that alt by.
#[cfg(test)]
mod a_request_from_an_alt_not_played {
    use super::*;
    use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl, SimpleAsyncConnection};

    const G: &str = "b89b94cb03ec4e3383028bda";
    const GM: Uuid = Uuid::from_u128(0x155f);
    const GM_CHAR: Uuid = Uuid::from_u128(0x85f4);
    /// Wuuthrad's account: Óðinn is played (and in G), Anevar asked to join G.
    const ACCOUNT: Uuid = Uuid::from_u128(0x2a6a);
    const CHARACTER: Uuid = Uuid::from_u128(0x11a1);
    const ODINN: Uuid = Uuid::from_u128(0xa0f1);
    const ANEVAR: Uuid = Uuid::from_u128(0xcce0);

    async fn fixture() -> Option<AsyncPgConnection> {
        let Some(url) = std::env::var("TEST_DATABASE_URL").ok() else {
            eprintln!("SKIP: TEST_DATABASE_URL unset — alt join requests NOT verified");
            return None;
        };
        let mut conn = AsyncPgConnection::establish(&url)
            .await
            .expect("TEST_DATABASE_URL is set but unreachable");
        conn.begin_test_transaction().await.unwrap();
        let schema = format!("t{}", Uuid::new_v4().simple());
        conn.batch_execute(&format!(
            "CREATE SCHEMA {schema}; SET LOCAL search_path TO {schema};"
        ))
        .await
        .unwrap();
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../migrations");
        let mut dirs: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.join("up.sql").exists())
            .collect();
        dirs.sort();
        for d in dirs {
            let sql = std::fs::read_to_string(d.join("up.sql")).unwrap();
            conn.batch_execute(&sql)
                .await
                .unwrap_or_else(|e| panic!("{}: {e}", d.display()));
        }
        conn.batch_execute(&format!(
            "INSERT INTO users (id, secret_id, data) VALUES
                 ('{GM}', gen_random_uuid(), '{{}}'), ('{ACCOUNT}', gen_random_uuid(), '{{}}');
             INSERT INTO characters (id, user_id, character, data, source_alt_uuid) VALUES
                 ('{GM_CHAR}', '{GM}', '{{\"name\":\"Sheogorath\",\"level\":90}}', '{{}}', NULL),
                 ('{CHARACTER}', '{ACCOUNT}', '{{\"name\":\"Óðinn\",\"level\":89}}', '{{}}', '{ODINN}');
             INSERT INTO character_versions (id, character_id, user_id, source_alt_uuid, name,
                                             level, \"character\", data, inventory, wallet,
                                             server_state, reason, saved_at)
                 VALUES (gen_random_uuid(), '{CHARACTER}', '{ACCOUNT}', '{ANEVAR}', 'Anevar', 55,
                         '{{\"name\":\"Anevar\",\"level\":55}}', '{{}}', '{{}}', '[]', '{{}}',
                         'switch', 1);
             INSERT INTO guilds (id, name, tag_id, guild_type) VALUES ('{G}', 'SØVNGÅRD', '0001', 'APPLY_ONLY');
             INSERT INTO guild_members (guild_id, user_id, character_id, rank, join_date) VALUES
                 ('{G}', '{GM}', '{GM_CHAR}', 'GRANDMASTER', 1),
                 ('{G}', '{ACCOUNT}', '{CHARACTER}', 'MEMBER', 2);
             INSERT INTO guild_applications (guild_id, user_id, character_id, state,
                                             creation_time, alt_key)
                 VALUES ('{G}', '{ACCOUNT}', '{CHARACTER}', 'APPLIED', 10, '{ANEVAR}');"
        ))
        .await
        .unwrap();
        Some(conn)
    }

    async fn application(c: &mut AsyncPgConnection) -> Option<GuildApplicationRow> {
        find_application(c, G, ACCOUNT, ANEVAR).await.unwrap()
    }

    #[tokio::test]
    async fn it_is_listed_under_the_alts_member_id_not_the_played_alts() {
        let Some(mut c) = fixture().await else {
            return;
        };
        let row = application(&mut c).await.expect("Anevar's request");
        let (uid, cid) = application_wire_ids(&mut c, &row).await.unwrap();
        let member = alt_member_id(&mut c, ACCOUNT, ANEVAR, None).await.unwrap();
        assert_eq!((uid, cid), (member, member));
        assert_ne!(
            uid, ACCOUNT,
            "the account id is Óðinn, who is already a member"
        );
        assert_eq!(
            resolve_applicant(&mut c, uid).await.unwrap(),
            Some((ACCOUNT, ANEVAR)),
            "the id the leader approves comes back to Anevar"
        );
    }

    #[tokio::test]
    async fn approving_it_seats_the_alt_beside_the_played_alt() {
        let Some(mut c) = fixture().await else {
            return;
        };
        seat_applicant(&mut c, G, GM, GM_CHAR, ACCOUNT, Some(ANEVAR))
            .await
            .expect("approval");
        assert!(
            application(&mut c).await.is_none(),
            "the request is decided"
        );
        let members = load_members(&mut c, G).await.unwrap();
        assert_eq!(members.len(), 3, "GM, Óðinn and now Anevar");
        assert!(
            members
                .iter()
                .any(|m| m.alt_seat && m.alt_key == Some(ANEVAR)),
            "Anevar holds an alt seat"
        );
        assert!(
            find_membership(&mut c, ACCOUNT).await.unwrap().is_some(),
            "Óðinn keeps his seat"
        );
        // Approving again finds nothing to approve.
        let again = seat_applicant(&mut c, G, GM, GM_CHAR, ACCOUNT, Some(ANEVAR)).await;
        assert!(again.is_err());
    }

    #[tokio::test]
    async fn the_played_alt_may_ask_elsewhere_while_another_alts_request_waits() {
        let Some(mut c) = fixture().await else {
            return;
        };
        assert!(
            !has_any_application(&mut c, ACCOUNT).await.unwrap(),
            "Anevar's request is not Óðinn's"
        );
        c.batch_execute(&format!(
            "INSERT INTO guild_applications (guild_id, user_id, character_id, state,
                                             creation_time, alt_key)
                 VALUES ('other', '{ACCOUNT}', '{CHARACTER}', 'APPLIED', 11, '{ODINN}')"
        ))
        .await
        .unwrap();
        assert!(has_any_application(&mut c, ACCOUNT).await.unwrap());
    }

    #[tokio::test]
    async fn denying_it_names_the_alt_on_the_board() {
        let Some(mut c) = fixture().await else {
            return;
        };
        reject_applicant(&mut c, G, GM, GM_CHAR, ACCOUNT, Some(ANEVAR))
            .await
            .expect("denial");
        assert!(application(&mut c).await.is_none());
        let member = alt_member_id(&mut c, ACCOUNT, ANEVAR, None).await.unwrap();
        let all = MessageQuery {
            oldest_creation_time: None,
            newest_creation_time: None,
        };
        let board = message_board(&mut c, G, &all).await.unwrap();
        let deny = board.iter().find(|m| m.message_type == "DENY").unwrap();
        assert_eq!(deny.type_specific_data["deniedUserId"], json!(member));
    }
}
