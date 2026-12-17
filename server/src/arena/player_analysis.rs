//! The facts behind the supporters' "Player analysis" dashboard: how many of
//! the website's signups became arena players, what they do, who drifted away.
//!
//! The funnel, segments and experiment maths run on the website so they can be
//! changed without an arena release. The arena hands over one row per account
//! (every user with a character or a device binding, minus AI copies, developer
//! lock children and test-only accounts — the exclusions of the boards and the
//! fair-play feed), its fight history bucketed by UTC day, the days it was seen
//! at all, and an hour-of-week heatmap of human fights.
//!
//! PRIVACY: `u` is the public arena user id (`users.id`). It is there only so
//! the website can join an account to its signup; the website never renders it.
//! Nothing else that identifies a person or an install is serialised: no IP or
//! WireGuard address, no device id, no secret id, no Discord id, no session id.
//! The row structs below do not even select them. Do not add one "for
//! debugging" — [`tests::the_payload_carries_no_forbidden_key`] guards the key
//! names and the website has the matching rule.
//!
//! Read-only; nothing in-game moves. Cached in-process for [`CACHE_TTL`].

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use actix_web::{
    HttpRequest, get,
    http::StatusCode,
    web::{self, Json},
};
use chrono::{DateTime, Datelike, Timelike, Utc};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use crate::{
    ServerGlobal,
    admin::{IMPORT_SERVICE_ID, check_import_token},
    error::BladeApiError,
};

/// Nothing dated before this is reported: 2026-05-01T00:00:00Z.
pub const WINDOW_START: i64 = 1_777_593_600;
/// The heatmap covers this many days back from now.
pub const HEATMAP_DAYS: i64 = 90;
/// The website caches hourly too; the queries are cheap but not free.
pub const CACHE_TTL: Duration = Duration::from_secs(3600);

const QUERY_FAILED: u64 = 175;

const DAY: i64 = 86_400;

/// One row per reported account, with its live character's facts.
///
/// Included: a user with a character (`characters` holds one per user) or a
/// device binding. Excluded: AI copies (`arena_ai_copy_users`), developer lock
/// children (`dev_alt_lock_accounts.child_user_id`), and an account whose
/// character is a test alt (`test_characters`, keyed like the boards by
/// `COALESCE(source_alt_uuid, id)`).
pub(crate) const PLAYER_ANALYSIS_ACCOUNTS_SQL: &str = "\
    WITH acct AS ( \
         SELECT u.id AS user_id FROM users u \
         WHERE (EXISTS (SELECT 1 FROM characters c WHERE c.user_id = u.id) \
                OR EXISTS (SELECT 1 FROM device_bindings b WHERE b.user_id = u.id)) \
           AND NOT EXISTS (SELECT 1 FROM arena_ai_copy_users ai WHERE ai.user_id = u.id) \
           AND NOT EXISTS (SELECT 1 FROM dev_alt_lock_accounts dl WHERE dl.child_user_id = u.id) \
           AND NOT EXISTS (SELECT 1 FROM characters c \
                            JOIN test_characters tc ON tc.alt_uuid = COALESCE(c.source_alt_uuid, c.id) \
                           WHERE c.user_id = u.id) \
     ), dev AS ( \
         SELECT user_id, MIN(bound_at) AS first_at, MAX(last_seen) AS last_at \
         FROM device_bindings WHERE user_id IS NOT NULL GROUP BY user_id \
     ), ev AS ( \
         SELECT character_id, SUM(completion_count)::bigint AS n \
         FROM event_completions GROUP BY character_id \
     ), q AS ( \
         SELECT character_id, COUNT(*)::bigint AS n FROM quests GROUP BY character_id \
     ), imp AS ( \
         SELECT DISTINCT user_id FROM character_versions WHERE reason = 'import' \
     ) \
     SELECT a.user_id, \
            (c.id IS NOT NULL) AS has_character, \
            COALESCE(c.character ->> 'name', '') AS name, \
            CASE WHEN jsonb_typeof(c.character -> 'level') = 'number' \
                 THEN (c.character ->> 'level')::numeric::int ELSE 0 END AS level, \
            (c.source_alt_uuid IS NOT NULL OR imp.user_id IS NOT NULL) AS imported, \
            (dev.user_id IS NOT NULL) AS device_bound, \
            dev.first_at AS first_device_at, \
            dev.last_at AS last_device_seen_at, \
            CASE WHEN jsonb_typeof(c.server_state -> 'dailyReward' -> 'collectedPeriod') = 'number' \
                 THEN (c.server_state -> 'dailyReward' ->> 'collectedPeriod')::numeric::int END \
                 AS daily_reward_day, \
            COALESCE(ev.n, 0)::bigint AS events, \
            COALESCE(q.n, 0)::bigint AS quests, \
            CASE WHEN jsonb_typeof(c.character -> 'completedQuests') = 'object' \
                 THEN (SELECT COALESCE(SUM((p.value #>> '{}')::numeric), 0) \
                         FROM jsonb_each(c.character -> 'completedQuests') p \
                        WHERE jsonb_typeof(p.value) = 'number') \
                 ELSE 0 END::int AS completed_quests, \
            CASE WHEN jsonb_typeof(c.character -> 'maximumAbyssLevelReached') = 'number' \
                 THEN (c.character ->> 'maximumAbyssLevelReached')::numeric::int ELSE 0 END AS abyss_max, \
            CASE WHEN jsonb_typeof(c.server_state -> 'globalShopPurchases') = 'object' \
                 THEN (SELECT COALESCE(SUM((p.value #>> '{}')::numeric), 0) \
                         FROM jsonb_each(c.server_state -> 'globalShopPurchases') p \
                        WHERE jsonb_typeof(p.value) = 'number') \
                 ELSE 0 END::bigint AS shop, \
            CASE WHEN jsonb_typeof(c.server_state -> 'craftJobs') = 'array' \
                 THEN jsonb_array_length(c.server_state -> 'craftJobs') ELSE 0 END AS craft \
     FROM acct a \
     LEFT JOIN characters c ON c.user_id = a.user_id \
     LEFT JOIN dev ON dev.user_id = a.user_id \
     LEFT JOIN ev ON ev.character_id = c.id \
     LEFT JOIN q ON q.character_id = c.id \
     LEFT JOIN imp ON imp.user_id = a.user_id \
     ORDER BY a.user_id";

#[derive(Debug, Clone, PartialEq, diesel::QueryableByName)]
pub struct AccountRow {
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    pub user_id: Uuid,
    #[diesel(sql_type = diesel::sql_types::Bool)]
    pub has_character: bool,
    #[diesel(sql_type = diesel::sql_types::Text)]
    pub name: String,
    #[diesel(sql_type = diesel::sql_types::Integer)]
    pub level: i32,
    #[diesel(sql_type = diesel::sql_types::Bool)]
    pub imported: bool,
    #[diesel(sql_type = diesel::sql_types::Bool)]
    pub device_bound: bool,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Timestamptz>)]
    pub first_device_at: Option<DateTime<Utc>>,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Timestamptz>)]
    pub last_device_seen_at: Option<DateTime<Utc>>,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Integer>)]
    pub daily_reward_day: Option<i32>,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    pub events: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    pub quests: i64,
    #[diesel(sql_type = diesel::sql_types::Integer)]
    pub completed_quests: i32,
    #[diesel(sql_type = diesel::sql_types::Integer)]
    pub abyss_max: i32,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    pub shop: i64,
    #[diesel(sql_type = diesel::sql_types::Integer)]
    pub craft: i32,
}

/// Every player-side fight row since `$1` (unix s), with the exclusions of the
/// fair-play feed: a fight with a developer lock child on either side, an AI
/// copy's own rows, and a test alt's rows (alt key
/// `COALESCE(r.source_alt_uuid, c.source_alt_uuid, r.character_id)`). Rows of
/// accounts that are not reported are dropped in [`player_analysis_payload`].
pub(crate) const PLAYER_ANALYSIS_FIGHTS_SQL: &str = "\
    SELECT c.user_id, r.recorded_at, r.win \
    FROM arena_match_results r \
    INNER JOIN characters c ON c.id = r.character_id \
    WHERE r.recorded_at >= to_timestamp($1) \
      AND NOT EXISTS (SELECT 1 FROM dev_alt_lock_accounts dl \
                       WHERE dl.child_character_id IN (r.character_id, r.opponent_character_id)) \
      AND NOT EXISTS (SELECT 1 FROM arena_ai_copy_users ai WHERE ai.user_id = c.user_id) \
      AND NOT EXISTS (SELECT 1 FROM test_characters tc \
                       WHERE tc.alt_uuid = COALESCE(r.source_alt_uuid, c.source_alt_uuid, r.character_id)) \
    ORDER BY c.user_id, r.recorded_at, r.id";

#[derive(Debug, Clone, PartialEq, diesel::QueryableByName)]
pub struct FightRow {
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    pub user_id: Uuid,
    #[diesel(sql_type = diesel::sql_types::Timestamptz)]
    pub recorded_at: DateTime<Utc>,
    #[diesel(sql_type = diesel::sql_types::Bool)]
    pub win: bool,
}

/// The UTC days (day number = unix s / 86400) since `$1` on which each user was
/// seen outside the arena: a character snapshot (`character_versions.saved_at`,
/// unix seconds), an event completion's first and last time (`timestamp`
/// without zone, written in UTC), a device binding's bind and last-seen time,
/// and the durable activity record (`tracked` = from `player_activity_days`,
/// with its area bits). Fight days and the daily-reward day are added in Rust.
pub(crate) const PLAYER_ANALYSIS_DAYS_SQL: &str = "\
    SELECT d.user_id, d.day, bool_or(d.tracked) AS tracked, COALESCE(bit_or(d.areas), 0) AS areas \
    FROM ( \
         SELECT user_id, (saved_at / 86400)::int AS day, false AS tracked, 0 AS areas \
         FROM character_versions WHERE saved_at >= $1 AND user_id IS NOT NULL \
         UNION ALL \
         SELECT c.user_id, floor(extract(epoch FROM e.created_at) / 86400)::int, false, 0 \
         FROM event_completions e JOIN characters c ON c.id = e.character_id \
         WHERE e.created_at >= (to_timestamp($1) AT TIME ZONE 'UTC') \
         UNION ALL \
         SELECT c.user_id, floor(extract(epoch FROM e.last_completed_at) / 86400)::int, false, 0 \
         FROM event_completions e JOIN characters c ON c.id = e.character_id \
         WHERE e.last_completed_at >= (to_timestamp($1) AT TIME ZONE 'UTC') \
         UNION ALL \
         SELECT user_id, floor(extract(epoch FROM bound_at) / 86400)::int, false, 0 \
         FROM device_bindings WHERE user_id IS NOT NULL AND bound_at >= to_timestamp($1) \
         UNION ALL \
         SELECT user_id, floor(extract(epoch FROM last_seen) / 86400)::int, false, 0 \
         FROM device_bindings WHERE user_id IS NOT NULL AND last_seen >= to_timestamp($1) \
         UNION ALL \
         SELECT user_id, (day - DATE '1970-01-01')::int, true, areas \
         FROM player_activity_days WHERE day >= (to_timestamp($1) AT TIME ZONE 'UTC')::date \
    ) d \
    GROUP BY d.user_id, d.day";

#[derive(Debug, Clone, PartialEq, diesel::QueryableByName)]
pub struct DayRow {
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    pub user_id: Uuid,
    #[diesel(sql_type = diesel::sql_types::Integer)]
    pub day: i32,
    #[diesel(sql_type = diesel::sql_types::Bool)]
    pub tracked: bool,
    #[diesel(sql_type = diesel::sql_types::Integer)]
    pub areas: i32,
}

pub(crate) const PLAYER_ANALYSIS_TRACKED_SINCE_SQL: &str =
    "SELECT (MIN(day) - DATE '1970-01-01')::int AS day FROM player_activity_days";

#[derive(Debug, Clone, PartialEq, diesel::QueryableByName)]
struct TrackedSinceRow {
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Integer>)]
    day: Option<i32>,
}

#[derive(Serialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AccountOut {
    /// Public arena user id, for the website's signup join only. Never rendered.
    pub u: Uuid,
    pub name: String,
    pub level: i32,
    pub has_character: bool,
    pub imported: bool,
    pub device_bound: bool,
    pub first_device_at: Option<i64>,
    pub last_device_seen_at: Option<i64>,
    pub daily_reward_day: Option<i64>,
    pub events: i64,
    /// Generated quest rows: every new character gets a few, so this is not
    /// "played quests" — see `completed_quests`.
    pub quests: i64,
    /// Sum of `character.completedQuests` (an object: quest id -> completions).
    pub completed_quests: i32,
    pub abyss_max: i32,
    pub shop: i64,
    pub craft: i32,
    pub fights: i64,
    pub wins: i64,
    pub first_fight_at: Option<i64>,
    pub last_fight_at: Option<i64>,
    /// `[day, fights, wins]`, ascending.
    pub fight_days: Vec<[i64; 3]>,
    /// Every day the account was seen, ascending, distinct.
    pub active_days: Vec<i64>,
    /// `[day, area bits]` from `player_activity_days`, ascending.
    pub tracked_days: Vec<[i64; 2]>,
    pub loss_streak: i64,
    pub last10: String,
}

#[derive(Serialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PlayerAnalysisResponse {
    pub generated_at: i64,
    pub today: i64,
    pub tracked_since: Option<i64>,
    pub accounts: Vec<AccountOut>,
    /// `[weekday (0 = Monday), hour (UTC), fights]`, zero cells omitted.
    pub heatmap: Vec<[i64; 3]>,
}

/// The UTC day number of a unix time.
pub fn day_of(unix: i64) -> i64 {
    unix.div_euclid(DAY)
}

/// Consecutive losses at the end of `wins` (oldest first), and the last ≤ 10
/// results as `W`/`L`, oldest to newest.
pub fn streak_and_last10(wins: &[bool]) -> (i64, String) {
    let streak = wins.iter().rev().take_while(|w| !**w).count() as i64;
    let last10 = wins[wins.len().saturating_sub(10)..]
        .iter()
        .map(|w| if *w { 'W' } else { 'L' })
        .collect();
    (streak, last10)
}

/// `(weekday 0 = Monday, hour)` of a fight, in UTC.
pub fn heatmap_cell(t: DateTime<Utc>) -> (i64, i64) {
    (
        i64::from(t.weekday().num_days_from_monday()),
        i64::from(t.hour()),
    )
}

/// Assemble the response from the query rows. `now` is unix seconds.
pub fn player_analysis_payload(
    now: i64,
    tracked_since: Option<i32>,
    accounts: Vec<AccountRow>,
    mut fights: Vec<FightRow>,
    days: Vec<DayRow>,
) -> PlayerAnalysisResponse {
    let reported: HashSet<Uuid> = accounts.iter().map(|a| a.user_id).collect();
    let window_day = day_of(WINDOW_START);
    let heat_from = now - HEATMAP_DAYS * DAY;

    fights.retain(|f| reported.contains(&f.user_id) && f.recorded_at.timestamp() >= WINDOW_START);
    fights.sort_by(|a, b| (a.user_id, a.recorded_at).cmp(&(b.user_id, b.recorded_at)));

    let mut heat: HashMap<(i64, i64), i64> = HashMap::new();
    let mut fights_of: HashMap<Uuid, Vec<&FightRow>> = HashMap::new();
    for f in &fights {
        if f.recorded_at.timestamp() >= heat_from {
            *heat.entry(heatmap_cell(f.recorded_at)).or_default() += 1;
        }
        fights_of.entry(f.user_id).or_default().push(f);
    }

    let mut days_of: HashMap<Uuid, Vec<&DayRow>> = HashMap::new();
    for d in &days {
        if reported.contains(&d.user_id) && i64::from(d.day) >= window_day {
            days_of.entry(d.user_id).or_default().push(d);
        }
    }

    let accounts = accounts
        .into_iter()
        .map(|a| {
            let fs = fights_of.remove(&a.user_id).unwrap_or_default();
            let ds = days_of.remove(&a.user_id).unwrap_or_default();

            let mut per_day: Vec<[i64; 3]> = Vec::new();
            for f in &fs {
                let day = day_of(f.recorded_at.timestamp());
                match per_day.last_mut() {
                    Some(last) if last[0] == day => {
                        last[1] += 1;
                        last[2] += i64::from(f.win);
                    }
                    _ => per_day.push([day, 1, i64::from(f.win)]),
                }
            }

            let mut active: BTreeSet<i64> = per_day.iter().map(|d| d[0]).collect();
            active.extend(ds.iter().map(|d| i64::from(d.day)));
            if let Some(d) = a
                .daily_reward_day
                .map(i64::from)
                .filter(|d| *d >= window_day)
            {
                active.insert(d);
            }

            let mut tracked: Vec<[i64; 2]> = ds
                .iter()
                .filter(|d| d.tracked)
                .map(|d| [i64::from(d.day), i64::from(d.areas)])
                .collect();
            tracked.sort_unstable();
            tracked.dedup_by(|b, a| {
                if a[0] == b[0] {
                    a[1] |= b[1];
                    true
                } else {
                    false
                }
            });

            let results: Vec<bool> = fs.iter().map(|f| f.win).collect();
            let (loss_streak, last10) = streak_and_last10(&results);

            AccountOut {
                u: a.user_id,
                name: a.name,
                level: if a.has_character { a.level } else { 0 },
                has_character: a.has_character,
                imported: a.imported,
                device_bound: a.device_bound,
                first_device_at: a.first_device_at.map(|t| t.timestamp()),
                last_device_seen_at: a.last_device_seen_at.map(|t| t.timestamp()),
                daily_reward_day: a.daily_reward_day.map(i64::from),
                events: a.events,
                quests: a.quests,
                completed_quests: a.completed_quests,
                abyss_max: a.abyss_max,
                shop: a.shop,
                craft: a.craft,
                fights: fs.len() as i64,
                wins: results.iter().filter(|w| **w).count() as i64,
                first_fight_at: fs.first().map(|f| f.recorded_at.timestamp()),
                last_fight_at: fs.last().map(|f| f.recorded_at.timestamp()),
                fight_days: per_day,
                active_days: active.into_iter().collect(),
                tracked_days: tracked,
                loss_streak,
                last10,
            }
        })
        .collect();

    let mut heatmap: Vec<[i64; 3]> = heat.into_iter().map(|((w, h), n)| [w, h, n]).collect();
    heatmap.sort_unstable();

    PlayerAnalysisResponse {
        generated_at: now,
        today: day_of(now),
        tracked_since: tracked_since.map(i64::from),
        accounts,
        heatmap,
    }
}

pub async fn load_player_analysis(
    conn: &mut diesel_async::AsyncPgConnection,
    now: i64,
) -> Result<PlayerAnalysisResponse, diesel::result::Error> {
    // Scoped here: in module scope its `first` shadows `<[T]>::first`.
    use diesel_async::RunQueryDsl;
    let accounts: Vec<AccountRow> = diesel::sql_query(PLAYER_ANALYSIS_ACCOUNTS_SQL)
        .get_results(conn)
        .await?;
    let fights: Vec<FightRow> = diesel::sql_query(PLAYER_ANALYSIS_FIGHTS_SQL)
        .bind::<diesel::sql_types::BigInt, _>(WINDOW_START)
        .get_results(conn)
        .await?;
    let days: Vec<DayRow> = diesel::sql_query(PLAYER_ANALYSIS_DAYS_SQL)
        .bind::<diesel::sql_types::BigInt, _>(WINDOW_START)
        .get_results(conn)
        .await?;
    let since: Vec<TrackedSinceRow> = diesel::sql_query(PLAYER_ANALYSIS_TRACKED_SINCE_SQL)
        .get_results(conn)
        .await?;
    Ok(player_analysis_payload(
        now,
        since.into_iter().next().and_then(|r| r.day),
        accounts,
        fights,
        days,
    ))
}

fn cache() -> &'static Mutex<Option<(Instant, Value)>> {
    static C: OnceLock<Mutex<Option<(Instant, Value)>>> = OnceLock::new();
    C.get_or_init(Default::default)
}

/// `GET /api/dev/v1/player-analysis/accounts` — the facts for the supporters'
/// player-analysis dashboard. Dev-token gated; cached for an hour.
#[get("/blades.bgs.services/api/dev/v1/player-analysis/accounts")]
pub async fn get_player_analysis_accounts(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
) -> Result<Json<Value>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    if let Ok(g) = cache().lock()
        && let Some((at, v)) = g.as_ref()
        && at.elapsed() < CACHE_TTL
    {
        return Ok(Json(v.clone()));
    }
    let mut conn = app_state
        .db_pool
        .get()
        .await
        .map_err(BladeApiError::generic_internal_error)?;
    let now = Utc::now().timestamp();
    let payload = load_player_analysis(&mut conn, now).await.map_err(|e| {
        log::warn!("player-analysis accounts failed: {e}");
        BladeApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            IMPORT_SERVICE_ID,
            QUERY_FAILED,
        )
    })?;
    drop(conn);
    let value = serde_json::to_value(payload).map_err(BladeApiError::generic_internal_error)?;
    if let Ok(mut g) = cache().lock() {
        *g = Some((Instant::now(), value.clone()));
    }
    Ok(Json(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at_unix(s: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(s, 0).single().unwrap()
    }

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn acct(user: u128, name: &str) -> AccountRow {
        AccountRow {
            user_id: Uuid::from_u128(user),
            has_character: true,
            name: name.into(),
            level: 12,
            imported: false,
            device_bound: false,
            first_device_at: None,
            last_device_seen_at: None,
            daily_reward_day: None,
            events: 0,
            quests: 0,
            completed_quests: 0,
            abyss_max: 0,
            shop: 0,
            craft: 0,
        }
    }

    fn fight(user: u128, t: &str, win: bool) -> FightRow {
        FightRow {
            user_id: Uuid::from_u128(user),
            recorded_at: at(t),
            win,
        }
    }

    fn day(user: u128, d: i64, tracked: bool, areas: i32) -> DayRow {
        DayRow {
            user_id: Uuid::from_u128(user),
            day: d as i32,
            tracked,
            areas,
        }
    }

    const NOW: &str = "2026-12-10T12:00:00Z";

    #[test]
    fn the_window_constant_is_the_first_of_may() {
        assert_eq!(at_unix(WINDOW_START), at("2026-05-01T00:00:00Z"));
        assert_eq!(day_of(WINDOW_START), 20574);
    }

    #[test]
    fn days_are_utc_day_numbers() {
        assert_eq!(day_of(at("2026-12-10T00:00:00Z").timestamp()), 20797);
        assert_eq!(day_of(at("2026-12-10T23:59:59Z").timestamp()), 20797);
        assert_eq!(day_of(at("2026-12-11T00:00:00Z").timestamp()), 20798);
        let p = player_analysis_payload(at(NOW).timestamp(), None, vec![], vec![], vec![]);
        assert_eq!(p.today, 20797);
        assert_eq!(p.tracked_since, None);
    }

    #[test]
    fn streaks_and_last_ten() {
        assert_eq!(streak_and_last10(&[]), (0, String::new()));
        assert_eq!(streak_and_last10(&[true, false, false]), (2, "WLL".into()));
        assert_eq!(streak_and_last10(&[false, false, true]), (0, "LLW".into()));
        assert_eq!(streak_and_last10(&[false; 3]), (3, "LLL".into()));
        let mut many = vec![true; 5];
        many.extend([false; 9]);
        assert_eq!(streak_and_last10(&many), (9, "WLLLLLLLLL".into()));
    }

    #[test]
    fn heatmap_weekday_starts_on_monday() {
        // 2026-12-07 is a Monday, 2026-12-13 a Sunday.
        assert_eq!(heatmap_cell(at("2026-12-07T00:30:00Z")), (0, 0));
        assert_eq!(heatmap_cell(at("2026-12-13T23:10:00Z")), (6, 23));
        assert_eq!(heatmap_cell(at("2026-12-10T14:00:00Z")), (3, 14));
    }

    #[test]
    fn fights_bucket_by_day_and_merge_into_active_days() {
        let mut a = acct(1, "Ann");
        a.daily_reward_day = Some(20790);
        let fights = vec![
            // Deliberately out of order: the payload sorts.
            fight(1, "2026-12-09T23:59:00Z", false),
            fight(1, "2026-12-08T10:00:00Z", true),
            fight(1, "2026-12-09T00:01:00Z", true),
            fight(1, "2026-12-09T12:00:00Z", false),
        ];
        let days = vec![
            day(1, 20795, false, 0), // a snapshot on a fight day: deduped
            day(1, 20780, false, 0),
            day(1, 20796, true, 3),
            day(1, 20500, false, 0), // before the window
        ];
        let p = player_analysis_payload(at(NOW).timestamp(), Some(20796), vec![a], fights, days);
        let a = &p.accounts[0];
        assert_eq!(a.fights, 4);
        assert_eq!(a.wins, 2);
        assert_eq!(a.fight_days, vec![[20795, 1, 1], [20796, 3, 1]]);
        assert_eq!(a.active_days, vec![20780, 20790, 20795, 20796]);
        assert_eq!(a.tracked_days, vec![[20796, 3]]);
        assert_eq!(
            a.first_fight_at,
            Some(at("2026-12-08T10:00:00Z").timestamp())
        );
        assert_eq!(
            a.last_fight_at,
            Some(at("2026-12-09T23:59:00Z").timestamp())
        );
        assert_eq!((a.loss_streak, a.last10.as_str()), (2, "WWLL"));
        assert_eq!(p.tracked_since, Some(20796));
    }

    #[test]
    fn unreported_accounts_and_old_fights_are_dropped_and_heatmap_is_90_days() {
        let fights = vec![
            fight(1, "2026-12-07T09:15:00Z", true),
            fight(1, "2026-12-07T09:45:00Z", false),
            fight(1, "2026-06-01T09:00:00Z", true), // > 90 days: counts, no heat
            fight(1, "2026-04-30T23:00:00Z", true), // before the window
            // User 2 is an AI copy / dev child / test-only account: not reported.
            fight(2, "2026-12-07T09:00:00Z", true),
        ];
        let days = vec![day(2, 20790, true, 1)];
        let p = player_analysis_payload(
            at(NOW).timestamp(),
            None,
            vec![acct(1, "Ann")],
            fights,
            days,
        );
        assert_eq!(p.accounts.len(), 1);
        assert_eq!(p.accounts[0].fights, 3);
        assert_eq!(p.heatmap, vec![[0, 9, 2]]);
    }

    #[test]
    fn an_account_without_a_character_or_fights_is_empty_not_missing() {
        let mut a = acct(3, "");
        a.has_character = false;
        a.level = 7;
        a.device_bound = true;
        let t = at("2026-11-01T08:00:00Z");
        a.first_device_at = Some(t);
        a.last_device_seen_at = Some(t);
        let p = player_analysis_payload(
            at(NOW).timestamp(),
            None,
            vec![a],
            vec![],
            vec![day(3, day_of(t.timestamp()), false, 0)],
        );
        let a = &p.accounts[0];
        assert_eq!(a.level, 0);
        assert_eq!((a.fights, a.loss_streak, a.last10.as_str()), (0, 0, ""));
        assert_eq!(a.first_fight_at, None);
        assert_eq!(a.active_days, vec![day_of(t.timestamp())]);
        assert!(a.tracked_days.is_empty());
    }

    #[test]
    fn the_json_keys_match_the_contract() {
        let mut a = acct(1, "Ann");
        a.daily_reward_day = Some(20796);
        let p = player_analysis_payload(
            at(NOW).timestamp(),
            Some(20796),
            vec![a],
            vec![fight(1, "2026-12-09T10:00:00Z", true)],
            vec![day(1, 20796, true, 5)],
        );
        let v = serde_json::to_value(&p).unwrap();
        let mut top: Vec<_> = v.as_object().unwrap().keys().cloned().collect();
        top.sort();
        assert_eq!(
            top,
            [
                "accounts",
                "generatedAt",
                "heatmap",
                "today",
                "trackedSince"
            ]
        );
        let mut keys: Vec<_> = v["accounts"][0]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        keys.sort();
        let mut want = vec![
            "u",
            "name",
            "level",
            "hasCharacter",
            "imported",
            "deviceBound",
            "firstDeviceAt",
            "lastDeviceSeenAt",
            "dailyRewardDay",
            "events",
            "quests",
            "completedQuests",
            "abyssMax",
            "shop",
            "craft",
            "fights",
            "wins",
            "firstFightAt",
            "lastFightAt",
            "fightDays",
            "activeDays",
            "trackedDays",
            "lossStreak",
            "last10",
        ];
        want.sort();
        assert_eq!(keys, want);
        assert_eq!(
            v["accounts"][0]["fightDays"],
            serde_json::json!([[20796, 1, 1]])
        );
        assert_eq!(
            v["accounts"][0]["trackedDays"],
            serde_json::json!([[20796, 5]])
        );
        assert_eq!(v["accounts"][0]["firstDeviceAt"], Value::Null);
        assert_eq!(v["heatmap"], serde_json::json!([[2, 10, 1]]));
    }

    fn keys_of(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::Object(m) => {
                for (k, x) in m {
                    out.push(k.clone());
                    keys_of(x, out);
                }
            }
            Value::Array(a) => a.iter().for_each(|x| keys_of(x, out)),
            _ => {}
        }
    }

    /// The website forwards this to supporters: no key may name an IP,
    /// WireGuard address, device id, secret, Discord id or session.
    #[test]
    fn the_payload_carries_no_forbidden_key() {
        let t = at("2026-12-01T08:00:00Z");
        let a = AccountRow {
            user_id: Uuid::from_u128(1),
            has_character: true,
            name: "Ann".into(),
            level: 40,
            imported: true,
            device_bound: true,
            first_device_at: Some(t),
            last_device_seen_at: Some(t),
            daily_reward_day: Some(20796),
            events: 3,
            quests: 50,
            completed_quests: 9,
            abyss_max: 12,
            shop: 4,
            craft: 2,
        };
        let p = player_analysis_payload(
            at(NOW).timestamp(),
            Some(20790),
            vec![a],
            vec![fight(1, "2026-12-09T10:00:00Z", false)],
            vec![day(1, 20796, true, 255)],
        );
        let v = serde_json::to_value(&p).unwrap();
        let mut keys = Vec::new();
        keys_of(&v, &mut keys);
        assert!(keys.len() > 25, "fully populated");
        for k in keys {
            let k = k.to_ascii_lowercase();
            assert!(k != "ip" && !k.ends_with("ip") && !k.contains("ip_"), "{k}");
            for bad in [
                "deviceid",
                "device_id",
                "wg",
                "secret",
                "discord",
                "session",
            ] {
                assert!(!k.contains(bad), "{k} contains {bad}");
            }
        }
    }

    #[test]
    fn every_exclusion_is_in_the_queries() {
        let a = PLAYER_ANALYSIS_ACCOUNTS_SQL;
        assert!(a.contains("FROM arena_ai_copy_users ai WHERE ai.user_id = u.id"));
        assert!(a.contains("FROM dev_alt_lock_accounts dl WHERE dl.child_user_id = u.id"));
        assert!(a.contains("tc.alt_uuid = COALESCE(c.source_alt_uuid, c.id)"));
        let f = PLAYER_ANALYSIS_FIGHTS_SQL;
        assert!(f.contains("dl.child_character_id IN (r.character_id, r.opponent_character_id)"));
        assert!(f.contains("FROM arena_ai_copy_users ai WHERE ai.user_id = c.user_id"));
        assert!(f.contains("COALESCE(r.source_alt_uuid, c.source_alt_uuid, r.character_id)"));
        for sql in [a, f, PLAYER_ANALYSIS_DAYS_SQL] {
            let s = sql.to_ascii_lowercase();
            for bad in [
                "source_wg_ip",
                "device_id",
                "secret_id",
                "discord",
                "session_id",
            ] {
                assert!(!s.contains(bad), "{bad}");
            }
        }
    }
}
