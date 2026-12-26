//! The December 2026 gift calendar (tracker #499), server half: which
//! character of an account holds the day's door, which door a character is
//! told about, and the rehearsal clock.
//!
//! The calendar itself — the days, their contents, their windows — is
//! [`blades_lib::features::december_2026`]. A door is an ordinary global gift:
//! [`crate::free_for_all::effective_gift`] finds it, the generic claim pays it,
//! and this module adds the banner that makes its id discoverable and the
//! one-door-per-account rule.
//!
//! # The first character of the day
//!
//! HauDrauf, 2026-11-24 (message 3924): the day's door goes only to the
//! character of an account that logs in first that day. What the server can
//! observe of a "login" is an authenticated request for one character, so:
//!
//! **The door of day N belongs to the alt that is live on the account's
//! character row at the first `/announcements` request or door claim the server
//! answers for that account on day N (UTC).**
//!
//! * `/announcements` is the request the client makes for the character it has
//!   just loaded — before it can show any banner — so it is the earliest
//!   reliable sign that a character is being played. Binding there means the
//!   holder is decided before anyone is offered the door, and an alt that is not
//!   the holder is never shown it.
//! * The claim binds as well, so a client that somehow skips `/announcements`
//!   cannot take the door without being first either.
//! * The account is the WEBSITE (Discord) account wherever the arena can tell
//!   (HauDrauf, message 3937: a second account must not be rewarded). Alts
//!   share one arena user (one `characters` row per user,
//!   `uq_characters_user_id`) and differ by `source_alt_uuid`. A website
//!   account's arena user id is uuidv5 of its Discord id, so a v5 user is its
//!   own website account; a device-only (v4) arena user counts as the single v5
//!   user its devices are bound to in `device_bindings` — the website's claim of
//!   that phone — and otherwise as itself. See [`ACCOUNT_SQL`]. Two different
//!   Discord logins are two accounts: nothing on the arena side links them.
//! * The binding is one `INSERT … ON CONFLICT DO NOTHING` on (account, day): of
//!   two requests racing at midnight exactly one writes the row, and the other
//!   reads it back afterwards. At the claim it runs inside the transaction that
//!   holds the character row, so the live alt cannot switch in between.
//! * Switching alts later that day changes nothing: the door stays with the
//!   holder, who can still open it on returning to that alt that day. A
//!   character created that day is a character like any other: if it is the
//!   first one loaded, it holds the door.
//! * The armour a door could not fit is on the holder's own `server_state`, so
//!   its payout (as soon as it fits, tracker #743) follows that character and
//!   nobody else.
//! * **Any authenticated game request binds too** (owner, 2026-12-26): a player
//!   who kept the app open from the day before made no `/announcements` request
//!   all day and was never offered the door (day 24: Wuuthrad). The request
//!   wrapper in `main.rs` calls [`note_request`], which binds the live alt at the
//!   account's first game request of the day — at most one attempt per arena
//!   user per day, spawned, never in the request's way.
//!
//! # Make-up doors
//!
//! Owner, 2026-12-26: a player who was in the game on a door's day and did not
//! get the door gets it afterwards. What is owed is a row of
//! `december_2026_door_makeups` per (account, day), written after review by
//! `scripts/december_door_makeups.py`. The oldest unpaid one is offered — ONE
//! at a time, the next once it is claimed — to whichever character of the
//! account checks in next (so it follows the player, not the alt that missed
//! it), under its own gift id ([`december_2026::makeup_gift_id`]). Its claim
//! pays the door's contents as in force, except the gear, which goes straight
//! to `deferredGiftGear` and is paid by the held-back-gear gift as room allows:
//! the client is never shown 12 armour pieces at once (the very thing that kept
//! nine day-24 holders from claiming). Never twice: the row is locked and
//! marked paid in the claim's transaction, and a character that already holds
//! the door's or the make-up's claim is not paid again.

use std::collections::{HashMap, HashSet};

use blades_lib::features::december_2026;
use blades_lib::static_data::Announcement;
use diesel::sql_types::{Bool, Int2, Int8, Uuid as SqlUuid};
use diesel::{OptionalExtension, QueryableByName};
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

/// The live alt of a character row and the account its door is held under.
///
/// `account`: the row's own user when that is a website account (a v5 id) or
/// when no single website account has claimed any of its devices; otherwise
/// that website account. Read from tables the arena keeps itself — no call to
/// the website.
const ACCOUNT_SQL: &str = "\
SELECT c.user_id,
       COALESCE(c.source_alt_uuid, '00000000-0000-0000-0000-000000000000'::uuid) AS alt,
       COALESCE(
         (SELECT (array_agg(DISTINCT d.user_id))[1]
            FROM users u
            JOIN device_bindings d
              ON COALESCE(u.data->'gp_deviceids', '[]'::jsonb) ? d.device_id
           WHERE u.id = c.user_id
             AND substr(c.user_id::text, 15, 1) <> '5'
             AND d.user_id IS NOT NULL
             AND d.user_id <> c.user_id
             AND substr(d.user_id::text, 15, 1) = '5'
          HAVING count(DISTINCT d.user_id) = 1),
         c.user_id) AS account
  FROM characters c
 WHERE c.id = $1";

/// The live alt of a character row and the account it plays for
/// ([`ACCOUNT_SQL`]).
#[derive(QueryableByName, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Live {
    #[diesel(sql_type = SqlUuid)]
    pub user_id: Uuid,
    #[diesel(sql_type = SqlUuid)]
    pub alt: Uuid,
    #[diesel(sql_type = SqlUuid)]
    pub account: Uuid,
}

/// [`Live`] for `character_id`; `None` for a row that does not exist.
pub async fn live_account(
    conn: &mut AsyncPgConnection,
    character_id: Uuid,
) -> Result<Option<Live>, diesel::result::Error> {
    diesel::sql_query(ACCOUNT_SQL)
        .bind::<SqlUuid, _>(character_id)
        .get_result(conn)
        .await
        .optional()
}

/// Whether the character playing `character_id` holds the door of `day` for
/// its account, binding it to the door if the account has no holder for that
/// day yet. `rehearsal` keeps a rehearsing test character's binding apart from
/// the real day's (see the migration `december_2026_door_holders`).
///
/// `false` for a character row that does not exist. An error is the caller's
/// to treat as "not the holder": never offer or pay a door on a failed check.
pub async fn holds_door(
    conn: &mut AsyncPgConnection,
    character_id: Uuid,
    day: u32,
    rehearsal: bool,
    now: i64,
) -> Result<bool, diesel::result::Error> {
    #[derive(QueryableByName)]
    struct Holder {
        #[diesel(sql_type = SqlUuid)]
        user_id: Uuid,
        #[diesel(sql_type = SqlUuid)]
        alt_uuid: Uuid,
    }
    let day = i16::try_from(day).unwrap_or(i16::MAX);
    let Some(live) = live_account(conn, character_id).await? else {
        return Ok(false);
    };
    // Waits for a concurrent binder of the same (account, day) to commit, so
    // the read below sees whichever row won.
    diesel::sql_query(
        "INSERT INTO december_2026_door_holders \
                (account_id, day, rehearsal, user_id, alt_uuid, character_id, bound_at) \
         VALUES ($1, $2, $3, $7, $4, $5, $6) \
         ON CONFLICT (account_id, day, rehearsal) DO NOTHING",
    )
    .bind::<SqlUuid, _>(live.account)
    .bind::<Int2, _>(day)
    .bind::<Bool, _>(rehearsal)
    .bind::<SqlUuid, _>(live.alt)
    .bind::<SqlUuid, _>(character_id)
    .bind::<Int8, _>(now)
    .bind::<SqlUuid, _>(live.user_id)
    .execute(conn)
    .await?;
    let holder: Option<Holder> = diesel::sql_query(
        "SELECT user_id, alt_uuid FROM december_2026_door_holders \
          WHERE account_id = $1 AND day = $2 AND rehearsal = $3",
    )
    .bind::<SqlUuid, _>(live.account)
    .bind::<Int2, _>(day)
    .bind::<Bool, _>(rehearsal)
    .get_result(conn)
    .await
    .optional()?;
    // The same alt of the same arena user: an alt uuid is only unique within
    // its user, and one website account may now span several arena users.
    Ok(holder.is_some_and(|h| h.user_id == live.user_id && h.alt_uuid == live.alt))
}

/// The door open on this character's calendar clock, if any, and whether this
/// character holds it for its account (binding it if nobody does yet). A failed
/// check is logged and read as "not the holder".
pub async fn todays_door(
    conn: &mut AsyncPgConnection,
    character_id: Uuid,
    calendar_now: i64,
    real_now: i64,
) -> Option<(&'static december_2026::Door, bool)> {
    let door = december_2026::open_doors(calendar_now).next()?;
    let rehearsal = calendar_now != real_now;
    let holds = match holds_door(conn, character_id, door.day, rehearsal, real_now).await {
        Ok(holds) => holds,
        Err(e) => {
            log::warn!(
                "[december] door {} holder check failed for {character_id}; not offering it: {e}",
                door.day
            );
            false
        }
    };
    Some((door, holds))
}

/// `DECEMBER_REHEARSAL_NOW`, the clock a marked TEST character's calendar runs
/// on: unix seconds, or an RFC 3339 time such as `2026-12-06T10:00:00Z`.
///
/// For checking a December day's gift on a device before December. It moves the
/// calendar for test characters (`test_characters`) only; every other character
/// stays on the real clock whatever this says. Unset — the normal state — it is
/// not consulted at all.
pub fn rehearsal_clock() -> Option<i64> {
    static CLOCK: std::sync::OnceLock<Option<i64>> = std::sync::OnceLock::new();
    *CLOCK.get_or_init(|| {
        let clock = parse_rehearsal_clock(std::env::var("DECEMBER_REHEARSAL_NOW").ok().as_deref());
        if let Some(at) = clock {
            log::warn!(
                "[december] DECEMBER_REHEARSAL_NOW is set: test characters see the gift calendar at unix {at}"
            );
        }
        clock
    })
}

fn parse_rehearsal_clock(raw: Option<&str>) -> Option<i64> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    raw.parse::<i64>().ok().filter(|t| *t > 0).or_else(|| {
        chrono::DateTime::parse_from_rfc3339(raw)
            .ok()
            .map(|t| t.timestamp())
    })
}

/// The clock this character's calendar runs on: the real one, unless a
/// rehearsal is configured AND the character's live alt is a marked test
/// character. A failed lookup is the real clock.
pub async fn clock_for(conn: &mut AsyncPgConnection, character_id: Uuid, now: i64) -> i64 {
    let Some(rehearsal) = rehearsal_clock() else {
        return now;
    };
    match crate::testchar::live_alt_is_test(conn, character_id).await {
        Ok(true) => rehearsal,
        _ => now,
    }
}

/// The banner for today's door, if this character can open it and has not.
///
/// `calendar_now` is the clock the calendar runs on for this character and
/// `real_now` the wall clock; they differ only for a rehearsing test character.
/// `holds_today` is [`holds_door`] for the door open at `calendar_now`: an alt
/// that does not hold it is told about nothing — no banner at all, exactly as
/// once a door is opened. This is the ONLY banner for a door, overridden or
/// not: the authored-gift path leaves a door's `gift_overrides` row to it
/// (tracker #791), so the override changes the contents, never the visibility.
/// A door whose id is already advertised is still not advertised twice.
pub fn door_announcements(
    claims: &HashMap<Uuid, u64>,
    advertised: &HashSet<String>,
    calendar_now: i64,
    real_now: i64,
    holds_today: bool,
) -> Vec<Announcement> {
    let rehearsing = calendar_now != real_now;
    december_2026::open_doors(calendar_now)
        .filter(|door| {
            let id = door.gift.global_gift_id;
            holds_today
                && claims.get(&id).copied().unwrap_or(0) < door.gift.claim_count_limit
                && !advertised.contains(&id.to_string())
        })
        .map(|door| {
            let id = door.gift.global_gift_id;
            // The banner lives exactly as long as the door, so it never arms a
            // Claim that answers "not active". A rehearsed door's own dates are
            // in the future, so its banner is dated around the real clock.
            let (start_time, ttl) = if rehearsing {
                (real_now - 60, real_now + 86_400)
            } else {
                (door.opens_at_secs, door.closes_at_secs)
            };
            Announcement {
                id: id.to_string(),
                r#type: "BASIC".into(),
                start_time,
                ttl,
                // GIFT-BEARING through the edge's `gift/` namespace: the uuid in
                // the path becomes the manifest's `GlobalGiftId` and arms Claim.
                asset_url: format!("https://announcements.blades.bgs.services/gift/{id}"),
            }
        })
        .collect()
}

// --- binding on any request -------------------------------------------------

/// Which arena users have already had today's door bound (or attempted) by
/// [`note_request`]: one day's worth, forgotten when the day changes.
#[derive(Debug, Default)]
pub struct BindDedupe {
    day: Option<u32>,
    seen: HashSet<Uuid>,
}

impl BindDedupe {
    /// `true` when `user` has not been tried for door `day` yet (and records
    /// it as tried). A new day forgets the old one.
    pub fn first_today(&mut self, user: Uuid, day: u32) -> bool {
        if self.day != Some(day) {
            self.day = Some(day);
            self.seen.clear();
        }
        self.seen.insert(user)
    }

    /// Forget `user` for `day`, so the next request tries again (the bind
    /// failed, or there was no character row to bind yet).
    pub fn forget(&mut self, user: Uuid, day: u32) {
        if self.day == Some(day) {
            self.seen.remove(&user);
        }
    }
}

fn bind_dedupe() -> &'static std::sync::Mutex<BindDedupe> {
    static D: std::sync::OnceLock<std::sync::Mutex<BindDedupe>> = std::sync::OnceLock::new();
    D.get_or_init(Default::default)
}

/// Bind today's door for the account of `user` at its first authenticated game
/// request of the day, whatever the request is (owner, 2026-12-26) — not only
/// at `/announcements`, which a client left open since the day before never
/// sends. Same rule and same race safety as [`holds_door`]: the alt live on the
/// user's character row now is bound if the account has no holder yet.
///
/// Never blocks the request: the work is spawned (in the request's realm), at
/// most once per arena user per day while a door is open. A rehearsing test
/// character binds nothing here (its calendar is not the real one).
pub fn note_request(pool: &crate::DbPool, user: Uuid, now: i64) {
    let Some(door) = december_2026::open_doors(now).next() else {
        return;
    };
    let day = door.day;
    let first = bind_dedupe()
        .lock()
        .map(|mut d| d.first_today(user, day))
        .unwrap_or(false);
    if !first {
        return;
    }
    let pool = pool.clone();
    crate::realm::spawn(async move {
        let bound = async {
            let mut conn = pool.get().await.map_err(|e| e.to_string())?;
            match bind_for_user(&mut conn, user, day, now).await {
                Ok(Some(_)) => Ok(()),
                Ok(None) => Err("no character row yet".to_string()),
                Err(e) => Err(e.to_string()),
            }
        }
        .await;
        if let Err(e) = bound {
            log::debug!("[december] door {day}: request bind for user {user} not done: {e}");
            if let Ok(mut d) = bind_dedupe().lock() {
                d.forget(user, day);
            }
        }
    });
}

/// [`note_request`]'s database half: bind door `day` for the account of arena
/// user `user` through its (one) character row, unless that row's live alt is
/// rehearsing on another clock. `Ok(None)`: the user has no character row yet;
/// `Ok(Some(holds))`: whether that character now holds the day's door.
pub async fn bind_for_user(
    conn: &mut AsyncPgConnection,
    user: Uuid,
    day: u32,
    now: i64,
) -> Result<Option<bool>, diesel::result::Error> {
    #[derive(QueryableByName)]
    struct Row {
        #[diesel(sql_type = SqlUuid)]
        id: Uuid,
    }
    let row: Option<Row> =
        diesel::sql_query("SELECT id FROM characters WHERE user_id = $1 LIMIT 1")
            .bind::<SqlUuid, _>(user)
            .get_result(conn)
            .await
            .optional()?;
    let Some(Row { id: character_id }) = row else {
        return Ok(None);
    };
    if clock_for(conn, character_id, now).await != now {
        return Ok(Some(false));
    }
    holds_door(conn, character_id, day, false, now)
        .await
        .map(Some)
}

// --- make-up doors -----------------------------------------------------------

/// The unpaid owed make-up days of an account, oldest first.
pub async fn owed_makeup_days(
    conn: &mut AsyncPgConnection,
    account: Uuid,
) -> Result<Vec<u32>, diesel::result::Error> {
    #[derive(QueryableByName)]
    struct Row {
        #[diesel(sql_type = Int2)]
        day: i16,
    }
    let rows: Vec<Row> = diesel::sql_query(
        "SELECT day FROM december_2026_door_makeups \
          WHERE account_id = $1 AND paid_at IS NULL ORDER BY day",
    )
    .bind::<SqlUuid, _>(account)
    .load(conn)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|r| u32::try_from(r.day).ok())
        .collect())
}

/// The make-up day to offer the character playing `character_id` now, if any
/// ([`december_2026::next_makeup`]). Real clock only: a rehearsing test
/// character is offered none. A failure (the table not yet migrated) is logged
/// and offers nothing.
pub async fn next_makeup_for(
    conn: &mut AsyncPgConnection,
    character_id: Uuid,
    claims: &HashMap<Uuid, u64>,
    calendar_now: i64,
    real_now: i64,
) -> Option<u32> {
    if calendar_now != real_now {
        return None;
    }
    let found = async {
        let Some(live) = live_account(conn, character_id).await? else {
            return Ok(None);
        };
        let owed = owed_makeup_days(conn, live.account).await?;
        Ok::<_, diesel::result::Error>(december_2026::next_makeup(&owed, claims, real_now))
    }
    .await;
    found.unwrap_or_else(|e| {
        log::warn!("[december] make-up doors unavailable for {character_id}: {e}");
        None
    })
}

/// Whether the account of `character_id` is still owed the make-up of `day`.
pub async fn makeup_owed(
    conn: &mut AsyncPgConnection,
    character_id: Uuid,
    day: u32,
) -> Result<bool, diesel::result::Error> {
    let Some(live) = live_account(conn, character_id).await? else {
        return Ok(false);
    };
    Ok(owed_makeup_days(conn, live.account).await?.contains(&day))
}

/// What [`take_makeup`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MakeupTake {
    /// Owed and now locked for this transaction: pay it, then [`mark_makeup_paid`].
    Owed(Live),
    /// Already paid to this account (another alt, another phone).
    Paid,
    /// Not owed to this account at all.
    NotOwed,
}

/// Lock the make-up row of (account of `character_id`, `day`) for the claim's
/// transaction. Two phones of one account claiming at once: the second waits
/// for the first to commit and then finds it paid.
pub async fn take_makeup(
    conn: &mut AsyncPgConnection,
    character_id: Uuid,
    day: u32,
) -> Result<MakeupTake, diesel::result::Error> {
    #[derive(QueryableByName)]
    struct Row {
        #[diesel(sql_type = diesel::sql_types::Nullable<Int8>)]
        paid_at: Option<i64>,
    }
    let Some(live) = live_account(conn, character_id).await? else {
        return Ok(MakeupTake::NotOwed);
    };
    let row: Option<Row> = diesel::sql_query(
        "SELECT paid_at FROM december_2026_door_makeups \
          WHERE account_id = $1 AND day = $2 FOR UPDATE",
    )
    .bind::<SqlUuid, _>(live.account)
    .bind::<Int2, _>(i16::try_from(day).unwrap_or(i16::MAX))
    .get_result(conn)
    .await
    .optional()?;
    Ok(match row {
        None => MakeupTake::NotOwed,
        Some(Row { paid_at: Some(_) }) => MakeupTake::Paid,
        Some(Row { paid_at: None }) => MakeupTake::Owed(live),
    })
}

/// Mark a make-up paid, recording who took it. `note` says why when it was
/// settled without a payout (the character already held the day's claim).
pub async fn mark_makeup_paid(
    conn: &mut AsyncPgConnection,
    live: Live,
    day: u32,
    character_id: Uuid,
    now: i64,
    note: Option<&str>,
) -> Result<(), diesel::result::Error> {
    diesel::sql_query(
        "UPDATE december_2026_door_makeups \
            SET paid_at = $3, paid_user_id = $4, paid_alt_uuid = $5, paid_character_id = $6, \
                note = COALESCE($7, note) \
          WHERE account_id = $1 AND day = $2 AND paid_at IS NULL",
    )
    .bind::<SqlUuid, _>(live.account)
    .bind::<Int2, _>(i16::try_from(day).unwrap_or(i16::MAX))
    .bind::<Int8, _>(now)
    .bind::<SqlUuid, _>(live.user_id)
    .bind::<SqlUuid, _>(live.alt)
    .bind::<SqlUuid, _>(character_id)
    .bind::<diesel::sql_types::Nullable<diesel::sql_types::Text>, _>(note)
    .execute(conn)
    .await
    .map(|_| ())
}

/// The banner of a make-up door: gift-bearing like a door's, and dated like
/// one — FIXED dates (the make-up window: from the door's close to
/// [`december_2026::MAKEUP_OFFER_END_SECS`]), never re-dated per request.
///
/// Ticket #935: the first version was dated `now - 60` .. `now + 1 day` on
/// every refresh, the one banner in the feed whose dates moved without its id
/// changing as well, and the client froze right after claiming it for some
/// players. Not proven to be the cause; a door's banner, which never froze
/// the client, has fixed dates, so this one now does too.
pub fn makeup_announcement(day: u32) -> Announcement {
    let id = december_2026::makeup_gift_id(day);
    let (start_time, ttl) = december_2026::makeup_window(day).unwrap_or((
        december_2026::DECEMBER_1_SECS,
        december_2026::MAKEUP_OFFER_END_SECS,
    ));
    Announcement {
        id: id.to_string(),
        r#type: "BASIC".into(),
        start_time,
        ttl,
        asset_url: format!("https://announcements.blades.bgs.services/gift/{id}"),
    }
}

/// How long into a game session before a make-up banner is offered. Ticket
/// #935: every make-up claim that froze the client was made on the banner of
/// the first hub visit after the game started; none of those claimed on a
/// later visit did. The banner is therefore held
/// back from the first `/announcements` of a session and shown at the next
/// refresh (the client refetches the feed on every return to the hub).
///
/// REVERT: `0`.
pub const MAKEUP_SETTLE_SECS: u64 = 90;

/// Whether a session signed in at `authenticated_at` may be offered a
/// make-up banner at `now` ([`MAKEUP_SETTLE_SECS`]).
pub fn makeup_settled(authenticated_at: u64, now: u64) -> bool {
    now.saturating_sub(authenticated_at) >= MAKEUP_SETTLE_SECS
}

#[cfg(test)]
mod tests {
    use super::*;
    use blades_lib::features::december_2026::{DECEMBER_1_SECS, door_gift_id};

    const DAY: i64 = 86_400;

    fn at(day_of_december: u32, hour: i64) -> i64 {
        DECEMBER_1_SECS + (i64::from(day_of_december) - 1) * DAY + hour * 3_600
    }

    /// The banners of a character that holds today's door.
    fn announced(claimed: &[u32], now: i64) -> Vec<Announcement> {
        let claims: HashMap<Uuid, u64> = claimed.iter().map(|d| (door_gift_id(*d), 1)).collect();
        door_announcements(&claims, &HashSet::new(), now, now, true)
    }

    fn days(banners: &[Announcement]) -> Vec<u32> {
        banners
            .iter()
            .map(|a| {
                let id = Uuid::parse_str(&a.id).unwrap();
                (1..=31).find(|d| door_gift_id(*d) == id).unwrap()
            })
            .collect()
    }

    /// NOTHING BEFORE 1 DECEMBER 00:00 UTC: no banner on the day this was
    /// written, none in the last second of November — and door 1 a second later.
    #[test]
    fn no_door_is_advertised_before_1_december() {
        for now in [0, DECEMBER_1_SECS - 8 * DAY, DECEMBER_1_SECS - 1] {
            assert!(announced(&[], now).is_empty(), "t={now}");
        }
        assert_eq!(days(&announced(&[], DECEMBER_1_SECS)), vec![1]);
    }

    /// A banner points at its own door's gift, in the gift-bearing namespace,
    /// and lives exactly as long as the door: its own UTC day.
    #[test]
    fn a_banner_arms_its_own_door_and_expires_with_its_day() {
        let banners = announced(&[], at(1, 9));
        let a = &banners[0];
        let id = door_gift_id(1);
        assert_eq!(a.id, id.to_string());
        assert_eq!(
            a.asset_url,
            format!("https://announcements.blades.bgs.services/gift/{id}")
        );
        assert_eq!(a.r#type, "BASIC");
        assert_eq!(a.start_time, DECEMBER_1_SECS);
        assert_eq!(a.ttl, at(2, 0), "door 1 closes at the end of 1 December");

        let eve = announced(&[], at(31, 9));
        assert_eq!(days(&eve), vec![31]);
        assert_eq!(eve[0].start_time, at(31, 0));
        assert_eq!(eve[0].ttl, at(32, 0), "New Year's Eve gift: the 31st only");
    }

    /// ONLY TODAY'S DOOR, whatever was missed: a player who skipped every day
    /// so far is shown today's door and nothing else, and yesterday's is gone
    /// from 00:00:00 to the second.
    #[test]
    fn only_todays_door_is_advertised_and_a_missed_day_is_gone() {
        for day in 1..=24u32 {
            assert_eq!(days(&announced(&[], at(day, 7))), vec![day]);
            assert!(
                announced(&[day], at(day, 8)).is_empty(),
                "{day} December, opened"
            );
        }
        assert_eq!(days(&announced(&[], at(6, 0) - 1)), vec![5]);
        assert_eq!(days(&announced(&[], at(6, 0))), vec![6]);
    }

    /// 25-30 December bring no door, and nothing is left over from the 24th.
    #[test]
    fn nothing_between_christmas_and_new_years_eve() {
        for day in 25..=30 {
            assert!(announced(&[], at(day, 12)).is_empty(), "{day} December");
        }
    }

    /// From 1 January nothing, claimed or not.
    #[test]
    fn nothing_is_advertised_once_the_calendar_ends() {
        assert!(announced(&[], at(32, 0)).is_empty());
        assert!(announced(&[], at(32, 12)).is_empty());
        assert!(announced(&[], at(33, 0) + 300 * DAY).is_empty());
    }

    /// AN ALT THAT DOES NOT HOLD TODAY'S DOOR SEES NO BANNER AT ALL — the same
    /// empty list it gets once a door is opened, which the client already
    /// handles every day.
    #[test]
    fn an_alt_that_does_not_hold_the_door_is_told_nothing() {
        for day in [1, 6, 24, 31] {
            let banners = door_announcements(
                &HashMap::new(),
                &HashSet::new(),
                at(day, 12),
                at(day, 12),
                false,
            );
            assert!(banners.is_empty(), "{day} December");
        }
    }

    /// A door replaced by an authored gift of the same id is advertised once,
    /// by the authored row.
    #[test]
    fn a_door_already_advertised_is_not_advertised_twice() {
        let taken: HashSet<String> = [door_gift_id(3).to_string()].into();
        let banners = door_announcements(&HashMap::new(), &taken, at(3, 0), at(3, 0), true);
        assert!(banners.is_empty());
    }

    /// A rehearsal shows a December day's door today, dated around today so
    /// the client treats it as live.
    #[test]
    fn a_rehearsed_door_is_dated_around_the_real_clock() {
        let real = DECEMBER_1_SECS - 5 * DAY;
        let banners = door_announcements(&HashMap::new(), &HashSet::new(), at(6, 10), real, true);
        assert_eq!(days(&banners), vec![6]);
        for a in &banners {
            assert!(a.start_time < real && a.ttl > real);
        }
    }

    /// The rehearsal clock reads unix seconds or an RFC 3339 time, and
    /// anything else — or nothing — is no rehearsal.
    #[test]
    fn the_rehearsal_clock_is_off_unless_it_parses() {
        assert_eq!(parse_rehearsal_clock(None), None);
        assert_eq!(parse_rehearsal_clock(Some("")), None);
        assert_eq!(parse_rehearsal_clock(Some("  ")), None);
        assert_eq!(parse_rehearsal_clock(Some("december")), None);
        assert_eq!(parse_rehearsal_clock(Some("0")), None);
        assert_eq!(parse_rehearsal_clock(Some("1796554800")), Some(at(6, 11)));
        assert_eq!(
            parse_rehearsal_clock(Some("2026-12-06T11:00:00Z")),
            Some(at(6, 11))
        );
        assert_eq!(
            parse_rehearsal_clock(Some("2026-12-06T12:00:00+01:00")),
            Some(at(6, 11))
        );
    }

    /// One bind attempt per user per day; a failed one is retried; a new
    /// day starts afresh.
    #[test]
    fn the_request_bind_is_tried_once_per_user_per_day() {
        let mut d = BindDedupe::default();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        assert!(d.first_today(a, 26));
        assert!(!d.first_today(a, 26));
        assert!(d.first_today(b, 26));
        d.forget(a, 26);
        assert!(d.first_today(a, 26), "retried after a failure");
        d.forget(a, 25);
        assert!(
            !d.first_today(a, 26),
            "forgetting another day changes nothing"
        );
        assert!(d.first_today(a, 31), "a new day");
        assert!(d.first_today(b, 31));
    }

    /// The make-up banner arms its own gift, live now, and is dated like a
    /// door's banner: fixed dates, the same at every refresh (ticket #935).
    #[test]
    fn a_makeup_banner_arms_the_makeup_gift() {
        let now = at(26, 10);
        let a = makeup_announcement(24);
        let id = december_2026::makeup_gift_id(24);
        assert_eq!(a.id, id.to_string());
        assert_eq!(
            a.asset_url,
            format!("https://announcements.blades.bgs.services/gift/{id}")
        );
        assert!(a.start_time < now && a.ttl > now);
        assert_eq!(a.start_time, at(25, 0), "opens when its door closed");
        assert_eq!(a.ttl, december_2026::MAKEUP_OFFER_END_SECS);
        // Same banner whenever it is asked for.
        let again = makeup_announcement(24);
        assert_eq!((again.start_time, again.ttl), (a.start_time, a.ttl));
        // Same fields as a door's banner.
        let door = door_announcements(&HashMap::new(), &HashSet::new(), at(24, 1), at(24, 1), true);
        let keys = |v: &Announcement| {
            let mut k: Vec<String> = serde_json::to_value(v)
                .unwrap()
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect();
            k.sort();
            k
        };
        assert_eq!(keys(&a), keys(&door[0]));
        assert_eq!(a.r#type, door[0].r#type);
    }

    /// The make-up banner is held back for the first minute and a half of a
    /// game session (ticket #935), then offered.
    #[test]
    fn a_makeup_waits_for_the_session_to_settle() {
        assert!(!makeup_settled(1_000, 1_000));
        assert!(!makeup_settled(1_000, 1_000 + MAKEUP_SETTLE_SECS - 1));
        assert!(makeup_settled(1_000, 1_000 + MAKEUP_SETTLE_SECS));
        assert!(
            !makeup_settled(2_000, 1_000),
            "a clock step back offers nothing"
        );
    }

    /// The one-door-per-account rule against a real Postgres; SKIPS without
    /// TEST_DATABASE_URL (CI provides one).
    mod db {
        use super::*;
        use diesel_async::{AsyncConnection, SimpleAsyncConnection};

        /// `characters` WITHOUT the one-row-per-user constraint, so the race
        /// test can put two alts of one account live at the same instant —
        /// the worst case two phones on one account could produce.
        const SCHEMA: &str = "
            CREATE TABLE characters (
                id UUID PRIMARY KEY,
                user_id UUID NOT NULL,
                source_alt_uuid UUID);
            CREATE TABLE users (
                id UUID PRIMARY KEY,
                secret_id UUID NOT NULL DEFAULT gen_random_uuid(),
                data JSONB NOT NULL DEFAULT '{}'::jsonb);
            CREATE TABLE device_bindings (
                device_id TEXT PRIMARY KEY,
                user_id UUID);
        ";
        const MIGRATION: &str = concat!(
            include_str!(
                "../../migrations/2026-11-24-000003-0000_december_2026_door_holders/up.sql"
            ),
            include_str!(
                "../../migrations/2026-12-26-000000-0000_december_2026_door_makeups/up.sql"
            ),
        );

        async fn connect() -> Option<AsyncPgConnection> {
            let url = std::env::var("TEST_DATABASE_URL").ok()?;
            Some(
                AsyncPgConnection::establish(&url)
                    .await
                    .expect("TEST_DATABASE_URL is set but unreachable"),
            )
        }

        async fn fixture() -> Option<AsyncPgConnection> {
            let mut conn = connect().await?;
            conn.begin_test_transaction().await.unwrap();
            let schema = format!("t{}", Uuid::new_v4().simple());
            conn.batch_execute(&format!(
                "CREATE SCHEMA {schema}; SET LOCAL search_path TO {schema}; {SCHEMA} {MIGRATION}"
            ))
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
                            "SKIP: TEST_DATABASE_URL unset — December door holders NOT verified"
                        );
                        return;
                    }
                }
            };
        }

        async fn put(conn: &mut AsyncPgConnection, id: Uuid, user: Uuid, alt: Option<Uuid>) {
            diesel::sql_query(
                "INSERT INTO characters (id, user_id, source_alt_uuid) VALUES ($1, $2, $3) \
                 ON CONFLICT (id) DO UPDATE SET source_alt_uuid = EXCLUDED.source_alt_uuid",
            )
            .bind::<SqlUuid, _>(id)
            .bind::<SqlUuid, _>(user)
            .bind::<diesel::sql_types::Nullable<SqlUuid>, _>(alt)
            .execute(conn)
            .await
            .unwrap();
        }

        fn ids() -> (Uuid, Uuid, Uuid, Uuid) {
            (
                Uuid::new_v4(),
                Uuid::new_v4(),
                Uuid::new_v4(),
                Uuid::new_v4(),
            )
        }

        /// THE FIRST CHARACTER OF THE DAY WINS, the others get nothing: alt A is
        /// loaded first on the 6th and holds door 6; the player switches to alt
        /// B — B does not hold it; back to A — A still does. A holding nothing
        /// for the 7th yet, B loaded first on the 7th takes door 7.
        #[tokio::test]
        async fn the_first_alt_of_the_day_holds_the_door_and_a_switch_changes_nothing() {
            let mut c = db!();
            let (row, user, a, b) = ids();
            let t = DECEMBER_1_SECS + 5 * DAY;
            put(&mut c, row, user, Some(a)).await;
            assert!(
                holds_door(&mut c, row, 6, false, t).await.unwrap(),
                "A, first"
            );
            assert!(
                holds_door(&mut c, row, 6, false, t + 1).await.unwrap(),
                "A, again"
            );

            put(&mut c, row, user, Some(b)).await;
            assert!(
                !holds_door(&mut c, row, 6, false, t + 60).await.unwrap(),
                "B, second"
            );

            put(&mut c, row, user, Some(a)).await;
            assert!(
                holds_door(&mut c, row, 6, false, t + 120).await.unwrap(),
                "back to A"
            );

            put(&mut c, row, user, Some(b)).await;
            assert!(
                holds_door(&mut c, row, 7, false, t + DAY).await.unwrap(),
                "B on the 7th"
            );
            put(&mut c, row, user, Some(a)).await;
            assert!(
                !holds_door(&mut c, row, 7, false, t + DAY + 5)
                    .await
                    .unwrap(),
                "A on the 7th"
            );
        }

        /// CONTROL: the rule is per account, not global. Two accounts each
        /// have their own holder of the same day, and a row from before alts
        /// were tracked (no alt uuid) holds its door like any other.
        #[tokio::test]
        async fn every_account_has_its_own_holder() {
            let mut c = db!();
            let (row1, user1, a, _) = ids();
            let (row2, user2, _, _) = ids();
            put(&mut c, row1, user1, Some(a)).await;
            put(&mut c, row2, user2, None).await;
            assert!(
                holds_door(&mut c, row1, 1, false, DECEMBER_1_SECS)
                    .await
                    .unwrap()
            );
            assert!(
                holds_door(&mut c, row2, 1, false, DECEMBER_1_SECS)
                    .await
                    .unwrap()
            );
            assert!(
                holds_door(&mut c, row2, 1, false, DECEMBER_1_SECS + 9)
                    .await
                    .unwrap()
            );
            assert!(
                !holds_door(&mut c, Uuid::new_v4(), 1, false, DECEMBER_1_SECS)
                    .await
                    .unwrap(),
                "no row"
            );
        }

        /// A rehearsal does not take the real day: a test character that
        /// rehearsed the 6th in November is still free to be first on the
        /// real 6 December — and so is its account's other alt.
        #[tokio::test]
        async fn a_rehearsal_does_not_hold_the_real_days_door() {
            let mut c = db!();
            let (row, user, a, b) = ids();
            put(&mut c, row, user, Some(a)).await;
            assert!(
                holds_door(&mut c, row, 6, true, DECEMBER_1_SECS - 3 * DAY)
                    .await
                    .unwrap()
            );
            put(&mut c, row, user, Some(b)).await;
            assert!(
                holds_door(&mut c, row, 6, false, DECEMBER_1_SECS + 5 * DAY)
                    .await
                    .unwrap()
            );
        }

        /// THE MIDNIGHT RACE: two alts of one account live at the same instant
        /// (two phones), both asking for every door at once on their own
        /// connections. Each door ends up with exactly one holder.
        #[tokio::test]
        async fn two_alts_racing_never_both_hold_a_door() {
            let (Some(mut setup), Some(mut c1), Some(mut c2)) =
                (connect().await, connect().await, connect().await)
            else {
                eprintln!("SKIP: TEST_DATABASE_URL unset — door holder race NOT verified");
                return;
            };
            // Committed, on its own schema, so the two racers see one table;
            // dropped at the end whatever happens in between.
            let schema = format!("t{}", Uuid::new_v4().simple());
            setup
                .batch_execute(&format!(
                    "CREATE SCHEMA {schema}; SET search_path TO {schema}; {SCHEMA} {MIGRATION}"
                ))
                .await
                .unwrap();
            let (row_a, row_b, user, alt_a) = ids();
            let alt_b = Uuid::new_v4();
            put(&mut setup, row_a, user, Some(alt_a)).await;
            put(&mut setup, row_b, user, Some(alt_b)).await;
            for c in [&mut c1, &mut c2] {
                c.batch_execute(&format!("SET search_path TO {schema}"))
                    .await
                    .unwrap();
            }

            let race = async {
                let mut outcomes = Vec::new();
                for day in 1..=24u32 {
                    let t = DECEMBER_1_SECS + i64::from(day - 1) * DAY;
                    let (x, y) = tokio::join!(
                        holds_door(&mut c1, row_a, day, false, t),
                        holds_door(&mut c2, row_b, day, false, t),
                    );
                    outcomes.push((day, x, y));
                }
                outcomes
            }
            .await;
            setup
                .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
                .await
                .unwrap();

            for (day, x, y) in race {
                let (x, y) = (x.unwrap(), y.unwrap());
                assert!(x ^ y, "door {day}: exactly one holder, got A={x} B={y}");
            }
        }

        /// A website account's arena user id: a v5 uuid (the web's
        /// `arenaUserId` is uuidv5 of `discord:<id>`).
        fn website_user(_discord_id: &str) -> Uuid {
            // The crate is built without the `v5` feature; the version nibble
            // (5) is all the server reads, so a v5-shaped id stands in for one.
            let id = uuid::Builder::from_sha1_bytes(*Uuid::new_v4().as_bytes()).into_uuid();
            assert_eq!(id.get_version_num(), 5);
            id
        }

        async fn device_user(conn: &mut AsyncPgConnection, user: Uuid, devices: &[&str]) {
            diesel::sql_query("INSERT INTO users (id, data) VALUES ($1, $2::jsonb)")
                .bind::<SqlUuid, _>(user)
                .bind::<diesel::sql_types::Text, _>(
                    serde_json::json!({ "gp_deviceids": devices }).to_string(),
                )
                .execute(conn)
                .await
                .unwrap();
        }

        async fn bind_device(conn: &mut AsyncPgConnection, device: &str, user: Uuid) {
            diesel::sql_query("INSERT INTO device_bindings (device_id, user_id) VALUES ($1, $2)")
                .bind::<diesel::sql_types::Text, _>(device)
                .bind::<SqlUuid, _>(user)
                .execute(conn)
                .await
                .unwrap();
        }

        /// TWO ARENA USERS OF ONE WEBSITE ACCOUNT SHARE ONE DOOR (HauDrauf,
        /// message 3937): the website account's own arena user, and a
        /// device-only arena user on a phone that website account claimed.
        /// Whichever is first holds the day; the other gets nothing — and the
        /// next day the other can be first.
        #[tokio::test]
        async fn two_arena_users_of_one_website_account_share_one_door() {
            let mut c = db!();
            let web = website_user("123456789012345678");
            let device_only = Uuid::new_v4();
            let (row_web, row_dev) = (Uuid::new_v4(), Uuid::new_v4());
            device_user(&mut c, device_only, &["phone-2"]).await;
            bind_device(&mut c, "phone-2", web).await;
            put(&mut c, row_web, web, Some(Uuid::new_v4())).await;
            put(&mut c, row_dev, device_only, Some(Uuid::new_v4())).await;

            let t = DECEMBER_1_SECS + 2 * DAY;
            assert!(
                holds_door(&mut c, row_dev, 3, false, t).await.unwrap(),
                "device user first"
            );
            assert!(
                !holds_door(&mut c, row_web, 3, false, t + 5).await.unwrap(),
                "website user second"
            );
            assert!(
                holds_door(&mut c, row_web, 4, false, t + DAY)
                    .await
                    .unwrap(),
                "website user first on the 4th"
            );
            assert!(
                !holds_door(&mut c, row_dev, 4, false, t + DAY + 5)
                    .await
                    .unwrap()
            );
        }

        /// CONTROLS — what is NOT merged: a device-only user nobody claimed;
        /// one whose phone is shared by two website accounts (ambiguous); and
        /// two website accounts, i.e. two different Discord logins, which the
        /// arena cannot link. Each of those holds its own door.
        #[tokio::test]
        async fn unlinked_ambiguous_and_two_discord_accounts_stay_separate() {
            let mut c = db!();
            let (web_a, web_b) = (website_user("111"), website_user("222"));
            let (lonely, shared) = (Uuid::new_v4(), Uuid::new_v4());
            device_user(&mut c, lonely, &["phone-l"]).await;
            device_user(&mut c, shared, &["phone-a", "phone-b"]).await;
            bind_device(&mut c, "phone-a", web_a).await;
            bind_device(&mut c, "phone-b", web_b).await;
            let t = DECEMBER_1_SECS;
            for user in [web_a, web_b, lonely, shared] {
                let row = Uuid::new_v4();
                put(&mut c, row, user, Some(Uuid::new_v4())).await;
                assert!(
                    holds_door(&mut c, row, 1, false, t).await.unwrap(),
                    "{user}"
                );
            }
        }

        async fn owe(conn: &mut AsyncPgConnection, account: Uuid, day: i16) {
            diesel::sql_query(
                "INSERT INTO december_2026_door_makeups (account_id, day, reason) \
                 VALUES ($1, $2, 'unbound') ON CONFLICT DO NOTHING",
            )
            .bind::<SqlUuid, _>(account)
            .bind::<Int2, _>(day)
            .execute(conn)
            .await
            .unwrap();
        }

        /// ANY REQUEST BINDS (class B, day 24): a player whose first request
        /// of the day is not `/announcements` still holds the day's door with
        /// the alt live then; a switch to another alt changes nothing; a user
        /// with no character row binds nothing (and is retried later).
        #[tokio::test]
        async fn the_first_request_of_the_day_binds_the_live_alt() {
            let mut c = db!();
            let (row, user, a, b) = ids();
            put(&mut c, row, user, Some(a)).await;
            let t = DECEMBER_1_SECS + 30 * DAY + 3_600; // the 31st
            assert_eq!(
                bind_for_user(&mut c, user, 31, t).await.unwrap(),
                Some(true)
            );
            put(&mut c, row, user, Some(b)).await;
            assert_eq!(
                bind_for_user(&mut c, user, 31, t + 5).await.unwrap(),
                Some(false),
                "B is not the holder"
            );
            assert!(!holds_door(&mut c, row, 31, false, t + 9).await.unwrap());
            put(&mut c, row, user, Some(a)).await;
            assert!(
                holds_door(&mut c, row, 31, false, t + 20).await.unwrap(),
                "A's /announcements later that day finds A holding it"
            );
            assert_eq!(
                bind_for_user(&mut c, Uuid::new_v4(), 31, t).await.unwrap(),
                None
            );
        }

        /// OLDEST FIRST, ONE AT A TIME, FOLLOWS THE PLAYER: owed 24 and 6, the
        /// account's live alt is offered 6; once paid, 24 — to whichever alt
        /// is live then. A paid day is never offered or taken again, and
        /// another account is owed nothing.
        #[tokio::test]
        async fn makeups_are_offered_oldest_first_and_paid_once() {
            let mut c = db!();
            let (row, user, a, b) = ids();
            put(&mut c, row, user, Some(a)).await;
            owe(&mut c, user, 24).await;
            owe(&mut c, user, 6).await;
            let now = DECEMBER_1_SECS + 25 * DAY;
            let claims = HashMap::new();
            assert_eq!(
                next_makeup_for(&mut c, row, &claims, now, now).await,
                Some(6)
            );
            assert_eq!(
                next_makeup_for(&mut c, row, &claims, now - 99 * DAY, now).await,
                None,
                "a rehearsing test character is offered none"
            );

            let MakeupTake::Owed(live) = take_makeup(&mut c, row, 6).await.unwrap() else {
                panic!("6 is owed");
            };
            assert_eq!(live.account, user);
            mark_makeup_paid(&mut c, live, 6, row, now, None)
                .await
                .unwrap();
            assert_eq!(take_makeup(&mut c, row, 6).await.unwrap(), MakeupTake::Paid);

            put(&mut c, row, user, Some(b)).await;
            assert_eq!(
                next_makeup_for(&mut c, row, &claims, now, now).await,
                Some(24),
                "the next one, on the other alt"
            );
            assert!(makeup_owed(&mut c, row, 24).await.unwrap());
            assert!(!makeup_owed(&mut c, row, 6).await.unwrap());

            let (other_row, other_user, _, _) = ids();
            put(&mut c, other_row, other_user, None).await;
            assert_eq!(
                take_makeup(&mut c, other_row, 24).await.unwrap(),
                MakeupTake::NotOwed
            );
            assert_eq!(
                next_makeup_for(&mut c, other_row, &claims, now, now).await,
                None
            );
        }

        /// A make-up owed to a website account is offered to its device-only
        /// arena user too (the same account rule as the doors).
        #[tokio::test]
        async fn a_makeup_follows_the_website_account() {
            let mut c = db!();
            let web = website_user("333");
            let device_only = Uuid::new_v4();
            device_user(&mut c, device_only, &["phone-x"]).await;
            bind_device(&mut c, "phone-x", web).await;
            let row = Uuid::new_v4();
            put(&mut c, row, device_only, Some(Uuid::new_v4())).await;
            owe(&mut c, web, 24).await;
            let now = DECEMBER_1_SECS + 25 * DAY;
            assert_eq!(
                next_makeup_for(&mut c, row, &HashMap::new(), now, now).await,
                Some(24)
            );
        }

        /// TWO PHONES, ONE MAKE-UP: two claims of the same owed row racing on
        /// their own connections; exactly one takes it, the other finds it paid.
        #[tokio::test]
        async fn two_claims_racing_never_both_take_a_makeup() {
            use diesel_async::scoped_futures::ScopedFutureExt;
            let (Some(mut setup), Some(mut c1), Some(mut c2)) =
                (connect().await, connect().await, connect().await)
            else {
                eprintln!("SKIP: TEST_DATABASE_URL unset — make-up race NOT verified");
                return;
            };
            let schema = format!("t{}", Uuid::new_v4().simple());
            setup
                .batch_execute(&format!(
                    "CREATE SCHEMA {schema}; SET search_path TO {schema}; {SCHEMA} {MIGRATION}"
                ))
                .await
                .unwrap();
            let (row, user, a, _) = ids();
            put(&mut setup, row, user, Some(a)).await;
            for day in 1..=24i16 {
                owe(&mut setup, user, day).await;
            }
            for c in [&mut c1, &mut c2] {
                c.batch_execute(&format!("SET search_path TO {schema}"))
                    .await
                    .unwrap();
            }
            async fn claim(conn: &mut AsyncPgConnection, row: Uuid, day: u32) -> bool {
                conn.transaction(|conn| {
                    async move {
                        match take_makeup(conn, row, day).await? {
                            MakeupTake::Owed(live) => {
                                // Hold the lock a moment, as a real claim does.
                                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                                mark_makeup_paid(conn, live, day, row, 1, None).await?;
                                Ok::<_, diesel::result::Error>(true)
                            }
                            _ => Ok(false),
                        }
                    }
                    .scope_boxed()
                })
                .await
                .unwrap()
            }
            let mut outcomes = Vec::new();
            for day in 1..=24u32 {
                let (x, y) = tokio::join!(claim(&mut c1, row, day), claim(&mut c2, row, day));
                outcomes.push((day, x, y));
            }
            setup
                .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
                .await
                .unwrap();
            for (day, x, y) in outcomes {
                assert!(x ^ y, "make-up {day}: exactly one payer, got {x} {y}");
            }
        }
    }
}
