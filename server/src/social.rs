//! Public social-card reads:
//!
//! - `GET /social/characters` resolves user ids to public character cards.
//! - `GET /social/users/{user}/characters/{character}/towns/current` returns the
//!   small town summary shown on another player's profile (`format=short`), or
//!   the whole town a guildmate walks around in when visiting (`format=full`).
//!
//! Every screen that shows *other* players goes through here: the guild roster,
//! the guild message log, friends, arena opponent cards. The client holds only
//! `userId`s (a `guilds/current` member object carries exactly four keys —
//! `userId`, `guildId`, `rank`, `joinDate`, confirmed against all 20 members of a
//! captured retail response), so a name, level or portrait can only come from
//! this endpoint.
//!
//! We never implemented it. Retail answered **200 on 865 of 865** captured calls;
//! our own server answered **404 on 3 of 3**. The visible symptom is a guild
//! screen that spins forever with nothing in the log: `guilds/current` returns
//! 200, the client then asks who the members are, gets a 404, and stops — it
//! never issues the `guilds/current/messages` and `guilds/current/exchanges`
//! calls that retail fires immediately afterwards.
//!
//! Three query shapes appear in the captures:
//!
//! ```text
//! ?userIds=<id>[,<id>...]&format=short
//! ?userIds=<id>&format=full&characterDataKeys=customization
//! ?userIds=<id>&format=full&characterDataKeys=dialog
//! ```
//!
//! `format=short` is the roster card: seven keys, present on 77 of 77 characters
//! across a 12-body sample. `format=full` adds the progression fields and the
//! requested slices of `data` — it is what the arena appearance path asks for,
//! and all three of our observed 404s were `characterDataKeys=customization`.

use std::sync::Arc;

use actix_web::{
    get,
    http::StatusCode,
    web::{self, Json},
};
use diesel::{ExpressionMethods, QueryDsl, SelectableHelper};
use diesel_async::RunQueryDsl;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::{
    BladeApiError, ServerGlobal,
    models::{CharacterDbEntryCharacterAndData, CharacterDbEntryInventory},
    schema,
    session::SessionLookedUpMaybe,
    util::check_permission_for_character_and_get_it,
};

const SOCIAL_SERVICE_ID: u64 = 9006;

/// The portrait a card carries for a character that never chose one.
///
/// Retail characters below level 5 have no `avatarIconId` at all (captured
/// `GET /characters`, levels 1-4: 0 of 18), and retail never put one of them on
/// a card: 0 of 603 captured `/social/characters` cards lacked a real portrait,
/// none was level 1. At level 5, 23 of 25 captured characters carry this id —
/// the portrait the client assigns when the feature unlocks.
///
/// We used to send the nil UUID, a value no retail card ever held. Tracker #439:
/// the first such card a guild board asked for (HD1, a level-1 alt on a user
/// whose old alt had posted there) is where every member's guild screen stalled.
pub const DEFAULT_AVATAR_ICON_ID: Uuid = Uuid::from_u128(0xb835baa3_ce6e_4e89_9240_fa4f37ccd977);

/// A ceiling on how many ids one call may resolve, so a malformed or hostile
/// `userIds` cannot turn into an unbounded `IN (...)`. The largest captured
/// request asks for a handful; a full guild roster is capped at 50 members by
/// retail's own guild rules, and the arena asks about one opponent at a time.
const MAX_USER_IDS: usize = 200;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SocialQuery {
    /// Comma-separated. Sent percent-encoded (`%2C`) by the client; actix decodes
    /// it before serde sees it.
    user_ids: Option<String>,
    format: Option<String>,
    /// Which `data` slices `format=full` should carry — `customization`, `dialog`.
    /// Comma-separated, same as `userIds`.
    character_data_keys: Option<String>,
}

/// `presence.showPlayerAs` — retail sends the string `"online"` or `"offline"`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PresenceWire {
    /// Milliseconds, not seconds. Retail pairs `offline` with `0` on 43 of 77
    /// sampled characters, so a player we have no activity record for gets that
    /// exact shape rather than an invented timestamp. `online` was never paired
    /// with `0` in the sample, so a live session reports "now" — which for a
    /// player holding an unexpired session is what it says.
    last_activity_date: i64,
    show_player_as: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SocialCharacterWire {
    user_id: Uuid,
    character_id: Uuid,
    level: u16,
    pvp_trophies: i64,
    /// Retail sent this on 77 of 77 sampled characters, so it is never omitted.
    /// A character who has not chosen a portrait has `None` in the DB; we send
    /// [`DEFAULT_AVATAR_ICON_ID`], never the nil UUID — see there.
    avatar_icon_id: Uuid,
    presence: PresenceWire,
    name: String,

    // ── format=full only ────────────────────────────────────────────────────
    #[serde(skip_serializing_if = "Option::is_none")]
    experience: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    guild_exchange_donation_count: Option<i64>,
    #[serde(skip_serializing_if = "Value::is_null")]
    completed_quests: Value,
    #[serde(skip_serializing_if = "Value::is_null")]
    equipped_abilities: Value,
    /// Only the `characterDataKeys` that were asked for. Omitted entirely for
    /// `format=short`, which never carried it.
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<Value>,
}

impl SocialCharacterWire {
    /// Build one card. Split out of the handler so the wire shape can be pinned
    /// against the captured retail bodies without a database.
    #[allow(clippy::too_many_arguments)]
    fn build(
        user_id: Uuid,
        character_id: Uuid,
        c: &blades_lib::user_data::CompleteCharacter,
        data: &blades_lib::user_data::CompleteCharacterData,
        is_online: bool,
        now_ms: i64,
        full: bool,
        data_keys: &[String],
    ) -> Self {
        SocialCharacterWire {
            user_id,
            character_id,
            level: c.level,
            pvp_trophies: c.pvp_trophies,
            avatar_icon_id: c.avatar_icon_id.unwrap_or(DEFAULT_AVATAR_ICON_ID),
            presence: PresenceWire {
                last_activity_date: if is_online { now_ms } else { 0 },
                show_player_as: if is_online { "online" } else { "offline" },
            },
            name: c.name.clone(),
            experience: full.then_some(c.experience),
            guild_exchange_donation_count: full.then_some(c.guild_exchange_donation_count),
            completed_quests: if full {
                c.completed_quests.clone()
            } else {
                Value::Null
            },
            equipped_abilities: if full {
                c.equipped_abilities.clone()
            } else {
                Value::Null
            },
            data: (full && !data_keys.is_empty()).then(|| select_data_keys(data, data_keys)),
        }
    }
}

#[derive(Serialize)]
struct SocialCharacters {
    characters: Vec<SocialCharacterWire>,
}

/// `{"social":{"characters":[...]}}` — the wrapper is two levels deep in every
/// captured response, including the ones that resolve a single id.
#[derive(Serialize)]
pub struct SocialResponse {
    social: SocialCharacters,
}

#[derive(Serialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
struct SocialTownLevelInfo {
    level: u64,
    experience_points: u64,
}

#[derive(Serialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
struct SocialTownWire {
    level_info: SocialTownLevelInfo,
    name: String,
}

#[derive(Serialize)]
struct SocialTownInner {
    town: Value,
}

/// Retail wraps both shapes as `{"social":{"town":...}}`: the three-scalar
/// projection for `format=short`, the whole stored town for `format=full`.
#[derive(Serialize)]
struct SocialTownResponse {
    social: SocialTownInner,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SocialLoadoutWire {
    equipped_items: blades_lib::user_data::EquippedItems,
}

#[derive(Serialize)]
struct SocialLoadoutInner {
    loadout: SocialLoadoutWire,
}

/// Retail wraps another player's equipment as
/// `{"social":{"loadout":{"equippedItems":{...}}}}`.
#[derive(Serialize)]
struct SocialLoadoutResponse {
    social: SocialLoadoutInner,
}

/// Split a comma-separated query value, dropping empties so a trailing comma or
/// a doubled separator is not read as a blank entry.
fn split_csv(raw: &str) -> impl Iterator<Item = &str> {
    raw.split(',').map(str::trim).filter(|s| !s.is_empty())
}

#[get("/blades.bgs.services/api/game/v1/public/social/characters")]
pub async fn get_social_characters(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    query: web::Query<SocialQuery>,
) -> Result<Json<SocialResponse>, BladeApiError> {
    // Any authenticated player may ask about any other: this is the same
    // visibility retail granted, and it is what makes a guild roster or an
    // opponent card render at all.
    session.get_session_or_error()?;
    let q = query.into_inner();

    let raw_ids = q.user_ids.unwrap_or_default();
    // An unparseable id is skipped rather than fatal: retail returns the
    // characters it could resolve, and one bad entry must not blank a whole
    // roster. A wholly unresolvable list therefore yields `characters: []`.
    let mut wanted: Vec<Uuid> = split_csv(&raw_ids)
        .filter_map(|s| Uuid::parse_str(s).ok())
        .collect();
    wanted.sort_unstable();
    wanted.dedup();
    if wanted.len() > MAX_USER_IDS {
        return Err(BladeApiError::new(
            StatusCode::BAD_REQUEST,
            SOCIAL_SERVICE_ID,
            10,
        ));
    }
    if wanted.is_empty() {
        return Ok(Json(SocialResponse {
            social: SocialCharacters {
                characters: Vec::new(),
            },
        }));
    }

    let full = q.format.as_deref() == Some("full");
    let data_keys: Vec<String> = q
        .character_data_keys
        .as_deref()
        .map(|raw| split_csv(raw).map(str::to_owned).collect())
        .unwrap_or_default();

    let mut conn = app_state.db_pool.get().await.unwrap();

    let rows: Vec<CharacterDbEntryCharacterAndData> = {
        use schema::characters::dsl::*;
        characters
            .filter(user_id.eq_any(&wanted))
            .select(CharacterDbEntryCharacterAndData::as_select())
            .load(&mut conn)
            .await?
    };

    // One grouped query for presence rather than a lookup per character: a live
    // (unexpired) session row is the only online signal we have.
    let online: Vec<Uuid> = {
        use schema::sessions::dsl::*;
        sessions
            .filter(user_id.eq_any(&wanted))
            .filter(expires_at.gt(diesel::dsl::now))
            .select(user_id)
            .load(&mut conn)
            .await?
    };

    let now_ms = crate::arena::arena_season::now_unix() * 1000;

    let mut characters: Vec<SocialCharacterWire> = rows
        .iter()
        .map(|row| {
            SocialCharacterWire::build(
                row.user_id,
                row.id,
                &row.character.0,
                &row.data.0,
                online.contains(&row.user_id),
                now_ms,
                full,
                &data_keys,
            )
        })
        .collect();

    // An id that is no account may be an alt's member id: a guild lists an
    // alt that is not being played under it (guild.rs `load_members`). Its
    // card is its newest version, offline, with the member id as both ids —
    // the character id the town and loadout routes below resolve the same way.
    let unresolved: Vec<Uuid> = wanted
        .iter()
        .copied()
        .filter(|w| !rows.iter().any(|r| r.user_id == *w))
        .collect();
    for alt in versions_of_members(&mut conn, &unresolved).await? {
        let member = alt.member_id;
        let (c, d) = alt_card_parts(alt);
        characters.push(SocialCharacterWire::build(
            member, member, &c, &d, false, now_ms, full, &data_keys,
        ));
    }

    Ok(Json(SocialResponse {
        social: SocialCharacters { characters },
    }))
}

/// The newest version of the alt behind each member id in `member_ids`
/// (`alt_member_ids`: an (account, alt) pair, the alt known by its
/// `source_alt_uuid` or by a version id when it never had one). Scoped by the
/// account — an alt label is shared by an original and its numbered copies —
/// or by the character row the id was minted on, which a re-link keeps.
#[derive(diesel::QueryableByName)]
pub(crate) struct AltVersion {
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    pub(crate) member_id: Uuid,
    #[diesel(sql_type = diesel::sql_types::Text)]
    pub(crate) name: String,
    #[diesel(sql_type = diesel::sql_types::Integer)]
    level: i32,
    #[diesel(sql_type = diesel::sql_types::Jsonb)]
    pub(crate) character: Value,
    #[diesel(sql_type = diesel::sql_types::Jsonb)]
    data: Value,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Jsonb>)]
    town: Option<Value>,
    #[diesel(sql_type = diesel::sql_types::Jsonb)]
    inventory: Value,
}

/// The character and data a member's card is built from. A card the client
/// asked for must come back — a missing one leaves that member loading forever
/// — so a version this build cannot read still yields a minimal valid card (its
/// stored name and level), and a log line.
fn alt_card_parts(
    alt: AltVersion,
) -> (
    blades_lib::user_data::CompleteCharacter,
    blades_lib::user_data::CompleteCharacterData,
) {
    let member = alt.member_id;
    let c = serde_json::from_value::<blades_lib::user_data::CompleteCharacter>(alt.character)
        .unwrap_or_else(|e| {
            log::warn!("[social] member {member}: version unreadable ({e}); minimal card");
            blades_lib::user_data::CompleteCharacter {
                name: alt.name.clone(),
                level: u16::try_from(alt.level).unwrap_or(1).max(1),
                ..Default::default()
            }
        });
    let d = serde_json::from_value::<blades_lib::user_data::CompleteCharacterData>(alt.data)
        .unwrap_or_else(|e| {
            log::warn!("[social] member {member}: version data unreadable ({e}); empty data");
            Default::default()
        });
    (c, d)
}

pub(crate) async fn versions_of_members(
    conn: &mut diesel_async::AsyncPgConnection,
    member_ids: &[Uuid],
) -> Result<Vec<AltVersion>, BladeApiError> {
    if member_ids.is_empty() {
        return Ok(Vec::new());
    }
    Ok(diesel::sql_query(format!(
        r#"SELECT DISTINCT ON (r.member_id)
                  r.member_id, v.name, v.level, v."character", v.data, v.town, v.inventory
             {NEWEST_VERSION_OF_MEMBERS}"#
    ))
    .bind::<diesel::sql_types::Array<diesel::sql_types::Uuid>, _>(member_ids)
    .load(conn)
    .await?)
}

/// How a member id (`$1`, an array) resolves to its alt's versions, newest
/// first per member — shared by every read of a parked alt so the card, the
/// town, the loadout and the merchants a visitor sees are the same version.
const NEWEST_VERSION_OF_MEMBERS: &str = r#"FROM alt_member_ids r
             JOIN character_versions v
               ON (v.source_alt_uuid = r.alt_key OR v.id = r.alt_key)
              AND (v.user_id = r.user_id OR v.character_id = r.character_id)
            WHERE r.member_id = ANY($1)
            ORDER BY r.member_id, (v.user_id = r.user_id) DESC, v.saved_at DESC, v.id DESC"#;

/// What a visitor's merchant routes need of a parked alt: its town (which
/// building a shop id is, and at what level) and its `server_state` (the
/// merchant windows it had when it was parked).
#[derive(diesel::QueryableByName)]
pub(crate) struct AltShopVersion {
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Jsonb>)]
    pub(crate) town: Option<Value>,
    #[diesel(sql_type = diesel::sql_types::Jsonb)]
    pub(crate) server_state: Value,
}

/// The newest version of the alt behind `member_id`, as far as its merchants
/// are concerned — `None` when the id is no alt's member id.
pub(crate) async fn shop_version_of_member(
    conn: &mut diesel_async::AsyncPgConnection,
    member_id: Uuid,
) -> Result<Option<AltShopVersion>, BladeApiError> {
    Ok(diesel::sql_query(format!(
        r#"SELECT DISTINCT ON (r.member_id) v.town, v.server_state
             {NEWEST_VERSION_OF_MEMBERS}"#
    ))
    .bind::<diesel::sql_types::Array<diesel::sql_types::Uuid>, _>(&[member_id][..])
    .load::<AltShopVersion>(conn)
    .await?
    .into_iter()
    .next())
}

#[derive(Deserialize)]
pub struct SocialTownQuery {
    format: Option<String>,
}

/// The profile/guild flow calls this immediately after `/social/characters`.
/// Seven consecutive 404s from one production client exposed that only the
/// first half of the social read surface had been implemented.
///
/// The client's `GetSocialContactTownConfigurationRequest` sends
/// `format=short` for the profile card and `format=full` when the player taps
/// "Visit Town". Captured retail responses:
///
/// ```json
/// short: {"social":{"town":{"levelInfo":{"level":10,"experiencePoints":137641},
///                           "name":"Valhalla"}}}
/// full:  {"social":{"town":{"levelInfo":{...},"name":"Rivendell",
///                           "districts":[...],"validationFlags":...}}}
/// ```
///
/// The full body has exactly the keys of the owner's own `/towns/current`
/// town. Answering a visit with the short projection left the client with no
/// districts, so every guildmate's town rendered as a fresh level-1 town with
/// no buildings and therefore no merchants (tracker report #230).
#[get(
    "/blades.bgs.services/api/game/v1/public/social/users/{user_id}/characters/{character_id}/towns/current"
)]
pub async fn get_social_town(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<(Uuid, Uuid)>,
    query: web::Query<SocialTownQuery>,
) -> Result<Json<SocialTownResponse>, BladeApiError> {
    session.get_session_or_error()?;
    let (wanted_user_id, wanted_character_id) = path.into_inner();
    let full = query.format.as_deref() == Some("full");

    let mut conn = app_state.db_pool.get().await?;
    let rows: Vec<crate::models::CharacterDbEntryTown> = {
        use schema::characters::dsl::*;
        characters
            .filter(id.eq(wanted_character_id))
            .filter(user_id.eq(wanted_user_id))
            .select(crate::models::CharacterDbEntryTown::as_select())
            .load(&mut conn)
            .await?
    };
    // A guildmate's alt that is not being played visits as its newest version.
    let alt_town: Option<Option<Value>> =
        if rows.is_empty() && wanted_user_id == wanted_character_id {
            versions_of_members(&mut conn, &[wanted_user_id])
                .await?
                .into_iter()
                .next()
                .map(|v| v.town)
        } else {
            None
        };
    let stored: Option<&Value> = match (rows.get(0), alt_town.as_ref()) {
        (Some(row), _) => row.town.as_ref().map(|v| &v.0),
        (None, Some(town)) => town.as_ref(),
        (None, None) => {
            return Err(BladeApiError::new(
                StatusCode::NOT_FOUND,
                SOCIAL_SERVICE_ID,
                11,
            ));
        }
    };
    let town = social_town_body(stored, full, || crate::town::load_default_town(&app_state))?;

    Ok(Json(SocialTownResponse {
        social: SocialTownInner { town },
    }))
}

/// The guild member-detail flow asks for this after the public character and
/// town projections. Retail answered 200 in all three committed examples; a
/// missing route leaves the profile loading until the client gives up.
#[get(
    "/blades.bgs.services/api/game/v1/public/characters/{requester_character_id}/social/users/{user_id}/characters/{character_id}/loadouts/current"
)]
pub async fn get_social_loadout(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<(Uuid, Uuid, Uuid)>,
) -> Result<Json<SocialLoadoutResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let (requester_character_id, wanted_user_id, wanted_character_id) = path.into_inner();

    let mut conn = app_state.db_pool.get().await?;
    check_permission_for_character_and_get_it(&mut conn, &session.session, requester_character_id)
        .await?;

    let rows: Vec<CharacterDbEntryInventory> = {
        use schema::characters::dsl::*;
        characters
            .filter(id.eq(wanted_character_id))
            .filter(user_id.eq(wanted_user_id))
            .select(CharacterDbEntryInventory::as_select())
            .load(&mut conn)
            .await?
    };
    let equipped_items = match rows.get(0) {
        Some(row) => row.inventory.0.loadout.equipped_items.clone(),
        // A guildmate's alt that is not being played: its newest version.
        None if wanted_user_id == wanted_character_id => {
            versions_of_members(&mut conn, &[wanted_user_id])
                .await?
                .into_iter()
                .next()
                .and_then(|v| {
                    serde_json::from_value::<blades_lib::user_data::CompleteInventory>(v.inventory)
                        .ok()
                })
                .map(|inv| inv.loadout.equipped_items)
                .ok_or_else(|| BladeApiError::new(StatusCode::NOT_FOUND, SOCIAL_SERVICE_ID, 12))?
        }
        None => {
            return Err(BladeApiError::new(
                StatusCode::NOT_FOUND,
                SOCIAL_SERVICE_ID,
                12,
            ));
        }
    };

    // Another player's gear: a clone flagged `showToOthersAsBase` (its packs still
    // rolling out) goes out as its retail base, which every client knows.
    let equipped_items = equipped_items.as_seen_by_others();
    Ok(Json(SocialLoadoutResponse {
        social: SocialLoadoutInner {
            loadout: SocialLoadoutWire { equipped_items },
        },
    }))
}

/// The `town` object for either format. `format=full` is the stored town
/// verbatim; a character with no captured town gets the default town, the same
/// fallback the owner's own `/towns/current` serves, so owner and visitor see
/// the same place. `default_town` is only called on that miss.
fn social_town_body(
    stored: Option<&Value>,
    full: bool,
    default_town: impl FnOnce() -> Result<Value, BladeApiError>,
) -> Result<Value, BladeApiError> {
    let stored = stored.filter(|v| !v.is_null());
    if !full {
        return Ok(social_town_short(stored));
    }
    match stored {
        Some(t) => Ok(t.clone()),
        None => default_town(),
    }
}

/// The `format=short` body: the projection below, as JSON.
fn social_town_short(town: Option<&Value>) -> Value {
    serde_json::to_value(social_town_projection(town)).unwrap_or(Value::Null)
}

/// Project the stored town down to the three scalar fields retail returned.
/// Characters without imported town data use the same level-0 fallback as our
/// own `/towns/current` default instead of sending nulls that the profile UI
/// never saw from retail.
fn social_town_projection(town: Option<&Value>) -> SocialTownWire {
    let level_info = town.and_then(|v| v.get("levelInfo"));
    SocialTownWire {
        level_info: SocialTownLevelInfo {
            level: level_info
                .and_then(|v| v.get("level"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
            experience_points: level_info
                .and_then(|v| v.get("experiencePoints"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
        },
        name: town
            .and_then(|v| v.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
    }
}

/// Project a character's `data` down to the requested `characterDataKeys`.
///
/// Retail's `format=full` response carried only the slice that was asked for —
/// a `characterDataKeys=customization` call comes back with `data.customization`
/// and nothing else — so returning the whole blob would send keys retail never
/// sent on this route. A key the character has no value for is omitted rather
/// than sent as null, matching how the character's own `data` is serialized.
fn select_data_keys(data: &blades_lib::user_data::CompleteCharacterData, keys: &[String]) -> Value {
    // Round-trip through the character's own serializer so the key names and
    // shapes here cannot drift from the ones `/characters/{id}` emits.
    let all = serde_json::to_value(data).unwrap_or(Value::Null);
    let mut out = Map::new();
    if let Value::Object(map) = all {
        for k in keys {
            if let Some(v) = map.get(k) {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    Value::Object(out)
}

/// The `/social/characters` wire, against the captured retail bodies.
///
/// The sample: 12 `format=short` responses holding 77 characters, plus the
/// smallest `format=full&characterDataKeys=customization` body.
#[cfg(test)]
mod wire {
    use super::*;
    use blades_lib::user_data::{CompleteCharacter, CompleteCharacterData};
    use serde_json::json;

    fn character() -> CompleteCharacter {
        CompleteCharacter {
            name: "Gretchen the Formidable".into(),
            level: 94,
            pvp_trophies: 565,
            experience: 4_210_000,
            guild_exchange_donation_count: 3,
            completed_quests: json!(["a8d46714-ebd9-4e78-8265-770622dabfef"]),
            equipped_abilities: json!({"0": "heal"}),
            avatar_icon_id: Some(Uuid::from_u128(0xe5ca_7779)),
            ..CompleteCharacter::default()
        }
    }

    fn data() -> CompleteCharacterData {
        CompleteCharacterData {
            customization: json!({"TagId": {"_t": "String", "_v": "1656"}}),
            dialog: json!({"seen": 4}),
            ..CompleteCharacterData::default()
        }
    }

    fn build(full: bool, keys: &[&str]) -> Value {
        let keys: Vec<String> = keys.iter().map(|s| s.to_string()).collect();
        serde_json::to_value(SocialCharacterWire::build(
            Uuid::from_u128(1),
            Uuid::from_u128(2),
            &character(),
            &data(),
            false,
            1_778_434_827_424,
            full,
            &keys,
        ))
        .unwrap()
    }

    /// `format=short` is exactly seven keys — all seven present on 77 of 77
    /// sampled characters, and no eighth ever appearing.
    #[test]
    fn short_is_the_seven_keys_retail_sent() {
        let v = build(false, &[]);
        let obj = v.as_object().expect("character object");
        let mut got: Vec<&str> = obj.keys().map(String::as_str).collect();
        got.sort_unstable();
        assert_eq!(
            got,
            [
                "avatarIconId",
                "characterId",
                "level",
                "name",
                "presence",
                "pvpTrophies",
                "userId"
            ],
            "format=short must carry exactly retail's seven keys"
        );
    }

    /// The progression fields belong to `format=full` only. Adding a key to a
    /// route retail never sent it on is its own bug — that is what the
    /// stub-character load stall was.
    #[test]
    fn full_adds_the_progression_fields_and_short_does_not() {
        let extra = [
            "experience",
            "guildExchangeDonationCount",
            "completedQuests",
            "equippedAbilities",
            "data",
        ];

        let short = build(false, &["customization"]);
        for key in extra {
            assert!(
                short.get(key).is_none(),
                "format=short must not carry {key}, got {short:?}"
            );
        }

        let full = build(true, &["customization"]);
        for key in extra {
            assert!(
                full.get(key).is_some(),
                "format=full must carry {key}, got {:?}",
                full.as_object().map(|o| o.keys().collect::<Vec<_>>())
            );
        }
    }

    /// `characterDataKeys` is a projection, not a hint: a `customization` call
    /// gets `customization` and nothing else. Without this the response would
    /// carry `dialog` and `new-flags` on a route that never had them.
    #[test]
    fn data_carries_only_the_requested_keys() {
        let v = build(true, &["customization"]);
        let d = v.get("data").and_then(Value::as_object).expect("data");
        assert!(d.contains_key("customization"));
        assert_eq!(
            d.len(),
            1,
            "only the requested key belongs in data, got {:?}",
            d.keys().collect::<Vec<_>>()
        );

        // control: asking for the other key gets the other key, so the
        // assertion above is a projection and not a hardcoded single field.
        let v = build(true, &["dialog"]);
        let d = v.get("data").and_then(Value::as_object).expect("data");
        assert!(
            d.contains_key("dialog"),
            "got {:?}",
            d.keys().collect::<Vec<_>>()
        );
        assert!(!d.contains_key("customization"));
    }

    /// Retail paired `offline` with `lastActivityDate: 0` on 43 of 77 sampled
    /// characters, and never paired `online` with `0`.
    #[test]
    fn presence_pairs_the_way_retail_paired_it() {
        let offline = build(false, &[]);
        let p = offline.get("presence").expect("presence");
        assert_eq!(p.get("showPlayerAs").unwrap(), "offline");
        assert_eq!(p.get("lastActivityDate").unwrap(), 0);

        let v = serde_json::to_value(SocialCharacterWire::build(
            Uuid::from_u128(1),
            Uuid::from_u128(2),
            &character(),
            &data(),
            true,
            1_778_434_827_424,
            false,
            &[],
        ))
        .unwrap();
        let p = v.get("presence").expect("presence");
        assert_eq!(p.get("showPlayerAs").unwrap(), "online");
        assert_eq!(
            p.get("lastActivityDate").unwrap(),
            1_778_434_827_424i64,
            "an online player must not report 0: retail never sent that pair"
        );
    }

    /// A character who never picked a portrait still gets the key: retail sent
    /// `avatarIconId` on 77 of 77, so omitting it is a shape it never produced.
    /// And it is retail's default portrait, never the nil UUID (#439).
    #[test]
    fn avatar_icon_is_always_present() {
        let c = CompleteCharacter {
            avatar_icon_id: None,
            ..character()
        };
        let v = serde_json::to_value(SocialCharacterWire::build(
            Uuid::from_u128(1),
            Uuid::from_u128(2),
            &c,
            &data(),
            false,
            0,
            false,
            &[],
        ))
        .unwrap();
        assert_eq!(
            v.get("avatarIconId").unwrap(),
            &json!("b835baa3-ce6e-4e89-9240-fa4f37ccd977")
        );
    }

    /// The two-level `{"social":{"characters":[...]}}` wrapper, present on every
    /// captured response including single-id ones.
    #[test]
    fn the_response_is_wrapped_twice() {
        let r = SocialResponse {
            social: SocialCharacters { characters: vec![] },
        };
        let v = serde_json::to_value(&r).unwrap();
        assert!(
            v.get("social").and_then(|s| s.get("characters")).is_some(),
            "expected social.characters, got {v:?}"
        );
    }

    #[test]
    fn social_town_is_the_captured_short_projection() {
        let town = json!({
            "levelInfo": {"level": 10, "experiencePoints": 137641},
            "name": "Valhalla",
            "districts": [{"mustNotLeak": true}]
        });
        let projected = social_town_projection(Some(&town));
        assert_eq!(projected.level_info.level, 10);
        assert_eq!(projected.level_info.experience_points, 137641);
        assert_eq!(projected.name, "Valhalla");

        let response = serde_json::to_value(SocialTownResponse {
            social: SocialTownInner {
                town: social_town_short(Some(&town)),
            },
        })
        .unwrap();
        assert_eq!(
            response,
            json!({
                "social": {
                    "town": {
                        "levelInfo": {"level": 10, "experiencePoints": 137641},
                        "name": "Valhalla"
                    }
                }
            })
        );
    }

    /// A stored town in retail's shape (the key set of the captured
    /// `format=full` body and of the owner's own `/towns/current`).
    fn stored_town() -> Value {
        json!({
            "levelInfo": {"level": 10, "experiencePoints": 184392},
            "name": "Rivendell",
            "districts": [{
                "id": "9a12c0d3-218c-4ef2-b78c-b6e3bca60719",
                "props": {},
                "usedAnchors": [],
                "segments": {"s1": {"id": "s1", "lotsCleared": [], "buildings": {
                    "b1": {"id": "b1", "typeId": "597f678f-b49e-4559-96a8-266aafeca6ad",
                           "level": 9, "state": "NORMAL"}
                }}}
            }],
            "validationFlags": 0
        })
    }

    fn no_default() -> Result<Value, BladeApiError> {
        panic!("the default town must only be read when there is no stored town")
    }

    /// Report #230: visiting a guildmate sends `format=full`. Answering with the
    /// short projection dropped `districts`, so the client drew an empty level-1
    /// town with no merchants. Full must be the stored town, every key intact.
    #[test]
    fn social_town_full_is_the_whole_stored_town() {
        let town = stored_town();
        let body = social_town_body(Some(&town), true, no_default).unwrap();
        assert_eq!(body, town);

        let mut keys: Vec<&str> = body
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, ["districts", "levelInfo", "name", "validationFlags"]);
        assert_eq!(
            body["districts"][0]["segments"]["s1"]["buildings"]["b1"]["level"],
            9
        );
    }

    /// Control: the same stored town under `format=short` (and with no format)
    /// is still the three-scalar profile card, so the full path is not simply
    /// "always send everything".
    #[test]
    fn social_town_short_stays_the_projection() {
        let town = stored_town();
        let short = json!({
            "levelInfo": {"level": 10, "experiencePoints": 184392},
            "name": "Rivendell"
        });
        assert_eq!(
            social_town_body(Some(&town), false, no_default).unwrap(),
            short
        );
        assert!(social_town_body(None, false, no_default).is_ok());
    }

    /// A character with no captured town is visited as the default town, the
    /// same one its owner sees, rather than a districtless projection.
    #[test]
    fn social_town_full_without_a_stored_town_is_the_default_town() {
        let default = json!({"levelInfo": {"level": 0}, "name": "", "districts": [{"id": "d"}]});
        for stored in [None, Some(Value::Null)] {
            let body = social_town_body(stored.as_ref(), true, || Ok(default.clone())).unwrap();
            assert_eq!(body, default);
        }
    }

    #[test]
    fn social_town_missing_data_matches_the_level_zero_default() {
        assert_eq!(
            social_town_projection(None),
            SocialTownWire {
                level_info: SocialTownLevelInfo {
                    level: 0,
                    experience_points: 0,
                },
                name: String::new(),
            }
        );
    }

    /// A guildmate viewing Flappety's loadout: with the cuirass flagged
    /// `showToOthersAsBase` they get the retail base; unflagged they get the clone.
    /// The stored row keeps the clone either way.
    #[test]
    fn social_loadout_shows_a_flagged_clone_as_its_base() {
        use blades_lib::user_data::{EquippedItems, Item, SingleEquippedItem};
        const BASE: &str = "b0af182d-d15f-4fed-8be5-b09a3ee02eb2";
        const CLONE: &str = "d63185ce-5616-4eec-aa56-e9be159ca82a";

        let slot = Uuid::from_u128(1);
        let mut equipped = std::collections::HashMap::new();
        equipped.insert(
            slot,
            SingleEquippedItem {
                id: Uuid::from_u128(2),
                slot,
                item: Item {
                    item_template_id: Uuid::parse_str(CLONE).unwrap(),
                    grade: None,
                    tempering_level: 5,
                    durability: 650.0,
                    properties: blades_lib::user_data::ItemPropertiesAll::default(),
                    arcane_tier: None,
                },
            },
        );
        let stored = EquippedItems(equipped);
        let on = std::collections::HashMap::from([(CLONE.to_string(), BASE.to_string())]);
        let seen = stored.as_seen_by_others_with(&on);
        assert_eq!(seen.0[&slot].item.item_template_id.to_string(), BASE);
        assert_eq!(seen.0[&slot].id, Uuid::from_u128(2), "same instance");
        assert_eq!(seen.0[&slot].item.tempering_level, 5);
        assert_eq!(stored.0[&slot].item.item_template_id.to_string(), CLONE);
        let body = serde_json::to_string(&SocialLoadoutResponse {
            social: SocialLoadoutInner {
                loadout: SocialLoadoutWire {
                    equipped_items: seen,
                },
            },
        })
        .unwrap();
        assert!(!body.contains(CLONE));
        assert!(body.contains(BASE));

        let off = stored.as_seen_by_others_with(&std::collections::HashMap::new());
        assert_eq!(off.0[&slot].item.item_template_id.to_string(), CLONE);
    }

    /// A guildmate viewing a Happy Hour winner's loadout (#731): with the shipped
    /// flags each trophy goes out as its retail base, the stored row unchanged.
    #[test]
    fn social_loadout_shows_the_happy_hour_trophies_as_their_bases() {
        use blades_lib::game_data::newblades_content::{
            NewbladesContent, happy_hour_trophies as hh,
        };
        use blades_lib::user_data::{EquippedItems, Item, SingleEquippedItem};
        let reg: NewbladesContent =
            serde_json::from_str(include_str!("../../deploy/static/newblades_content.json"))
                .unwrap();
        let flags = reg.shown_as_base();
        let stored = EquippedItems(
            hh::ALL
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    let slot = Uuid::from_u128(10 + i as u128);
                    (
                        slot,
                        SingleEquippedItem {
                            id: Uuid::from_u128(20 + i as u128),
                            slot,
                            item: Item {
                                item_template_id: Uuid::parse_str(t).unwrap(),
                                grade: None,
                                tempering_level: 10,
                                durability: 650.0,
                                properties: blades_lib::user_data::ItemPropertiesAll::default(),
                                arcane_tier: Some(2),
                            },
                        },
                    )
                })
                .collect(),
        );
        let body = serde_json::to_string(&stored.as_seen_by_others_with(&flags)).unwrap();
        for t in hh::ALL {
            assert!(!body.contains(t), "{t} leaked: {body}");
            assert!(body.contains(flags[t].as_str()), "{t}'s base missing");
        }
        let own = serde_json::to_string(&stored).unwrap();
        assert!(
            hh::ALL.iter().all(|t| own.contains(t)),
            "stored row keeps the clones"
        );
    }

    #[test]
    fn social_loadout_is_the_captured_projection() {
        use blades_lib::user_data::{Item, SingleEquippedItem};

        let slot = Uuid::from_u128(1);
        let item_id = Uuid::from_u128(2);
        let template_id = Uuid::from_u128(3);
        let mut equipped = std::collections::HashMap::new();
        equipped.insert(
            slot,
            SingleEquippedItem {
                id: item_id,
                slot,
                item: Item {
                    item_template_id: template_id,
                    grade: None,
                    tempering_level: 10,
                    durability: 647.7521,
                    properties: blades_lib::user_data::ItemPropertiesAll::default(),
                    arcane_tier: None,
                },
            },
        );

        let response = serde_json::to_value(SocialLoadoutResponse {
            social: SocialLoadoutInner {
                loadout: SocialLoadoutWire {
                    equipped_items: blades_lib::user_data::EquippedItems(equipped),
                },
            },
        })
        .unwrap();
        let item = &response["social"]["loadout"]["equippedItems"][slot.to_string()];
        assert_eq!(item["id"], item_id.to_string());
        assert_eq!(item["itemTemplateId"], template_id.to_string());
        assert_eq!(item["slot"], slot.to_string());
        assert!(
            response["social"]["loadout"]
                .get("equippedConsumables")
                .is_none()
        );
    }

    /// A trailing or doubled comma must not become a blank id, and an
    /// unparseable entry must not blank the whole roster.
    #[test]
    fn csv_parsing_survives_junk() {
        let ids: Vec<&str> = split_csv("a, ,b,,c,").collect();
        assert_eq!(ids, ["a", "b", "c"]);

        let good = Uuid::from_u128(7).to_string();
        let parsed: Vec<Uuid> = split_csv(&format!("not-a-uuid,{good}"))
            .filter_map(|s| Uuid::parse_str(s).ok())
            .collect();
        assert_eq!(
            parsed,
            [Uuid::from_u128(7)],
            "one bad id must not drop the good one"
        );
    }

    /// Review F4: an alt whose version this build cannot read still gets a
    /// card (the client never stops loading a member it gets no card for).
    #[test]
    fn an_unreadable_alt_version_still_makes_a_card() {
        let (c, _) = super::alt_card_parts(super::AltVersion {
            member_id: Uuid::from_u128(9),
            name: "Taheen".into(),
            level: 37,
            character: serde_json::json!({"name": 5, "level": "x"}),
            data: serde_json::json!("garbage"),
            town: None,
            inventory: serde_json::json!(null),
        });
        assert_eq!((c.name.as_str(), c.level), ("Taheen", 37));
    }
}
