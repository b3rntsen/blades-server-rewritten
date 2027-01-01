//! Automatic monthly season switch (moderator board item 23, HauDrauf).
//!
//! "Fester Termin für den Saisonwechsel immer 00.00 UTC, damit wir immer genau
//! einen Monat haben. Das Wochenende spielt keine Rolle." — every season runs
//! from 00:00 UTC on the 1st to 00:00 UTC on the 1st of the next month.
//!
//! Until this, nothing ever closed a season: an operator had to click "end" in
//! the console, so Season 4 closed at 08:41 UTC instead of midnight. This task
//! does that click at the boundary, through exactly the same close the console
//! uses ([`crate::admin::close_season`]: freeze → awards → roll → activate, one
//! transaction).
//!
//! Rules:
//! - It ends the active season only [`GRACE_SECS`] after its `ends_at`, by the
//!   database clock, and only if that `ends_at` is 00:00 UTC on a 1st and the
//!   season ran at least [`MIN_SEASON_SECS`] ([`may_auto_close`]). An off-boundary
//!   or stub row is refused loudly and left for an operator — never closed early.
//! - The next season is a `scheduled` one starting within a day of the boundary
//!   and ending on a month boundary ([`pick_scheduled`]; stale rows are ignored and
//!   logged); otherwise one is created for the calendar month that is starting,
//!   named by [`default_season_name`] ("Season 6 · February 2027"). The name can
//!   be edited later; the id cannot (it is stamped into every character's season
//!   history).
//! - Idempotent: the close re-checks `status = 'active'` under a row lock inside
//!   its transaction, and a failed close rolls back completely, so a restart or a
//!   second tick simply tries again or finds nothing to do.
//! - Switch: `ARENA_SEASON_AUTO_ROLLOVER=0` (or `off`/`false`/`no`) in the arena
//!   env, then recreate `arena-server`, turns it off; the console's manual end
//!   keeps working either way. Default ON, like `HIDDEN_ITEMS`.

use std::time::Duration;

use chrono::{Datelike, TimeZone, Utc};

/// How often the task looks. A season therefore closes within this long after
/// midnight; matches in that gap count for neither season's ladder (the old one
/// stops at `ends_at`, the new one starts when it goes live).
pub const TICK_SECS: u64 = 30;

/// A scheduled season counts as "the next one" at the switch only if it starts
/// within this much of the boundary being crossed (either side) and itself ends
/// on a month boundary. Anything else is stale or planned for later: ignored
/// (logged) and a calendar-month season is created instead.
pub const SCHEDULED_DUE_WINDOW_SECS: i64 = 86_400;

/// The switch closes a season only this long after its `ends_at`, so the match
/// results of fights still running at midnight are persisted first.
pub const GRACE_SECS: i64 = 120;

/// The switch refuses to close a season that ran less than this: a stub season
/// would otherwise be closed at once and reset everyone's cups a second time.
pub const MIN_SEASON_SECS: i64 = 7 * 86_400;

/// No first attempt before this after startup.
pub const STARTUP_DELAY_SECS: u64 = 60;

/// Longest wait between attempts after repeated failures.
pub const MAX_BACKOFF_SECS: u64 = 30 * 60;

/// Why the monthly switch will not close `season` at `now`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// `ends_at + GRACE_SECS` has not been reached. Normal; nothing to say.
    NotDue,
    /// `ends_at` is not 00:00 UTC on a 1st. Needs an operator.
    OffBoundary,
    /// The season ran less than [`MIN_SEASON_SECS`]. Needs an operator.
    TooShort,
}

/// May the monthly switch close a season with these bounds at `now`?
///
/// Only a season that ends exactly on a month boundary, ran at least a week and
/// is [`GRACE_SECS`] past its end. An off-boundary or stub row is refused rather
/// than "fixed": closing it would reset everyone's cups at an odd time, or twice.
pub fn may_auto_close(starts_at: i64, ends_at: i64, now: i64) -> Result<(), Refusal> {
    if month_start(ends_at) != ends_at {
        return Err(Refusal::OffBoundary);
    }
    if ends_at - starts_at < MIN_SEASON_SECS {
        return Err(Refusal::TooShort);
    }
    if now < ends_at + GRACE_SECS {
        return Err(Refusal::NotDue);
    }
    Ok(())
}

/// Which scheduled season (index into `candidates`, as `(starts_at, ends_at,
/// number)`) the switch opens when crossing `boundary` at `now`, and which it
/// ignores. A candidate must start within [`SCHEDULED_DUE_WINDOW_SECS`] of the
/// boundary, end on a month boundary after `now`; the one starting closest to the
/// boundary wins (lower number on a tie).
pub fn pick_scheduled(
    boundary: i64,
    now: i64,
    candidates: &[(i64, i64, i32)],
) -> (Option<usize>, Vec<usize>) {
    let fits = |&(start, end, _): &(i64, i64, i32)| {
        (start - boundary).abs() <= SCHEDULED_DUE_WINDOW_SECS
            && month_start(end) == end
            && end > now
            && end > start
    };
    let pick = (0..candidates.len())
        .filter(|&i| fits(&candidates[i]))
        .min_by_key(|&i| ((candidates[i].0 - boundary).abs(), candidates[i].2));
    let ignored = (0..candidates.len()).filter(|&i| Some(i) != pick).collect();
    (pick, ignored)
}

/// Wait after the `failures`-th failure in a row: the tick doubled each time,
/// capped at [`MAX_BACKOFF_SECS`].
pub fn backoff_secs(failures: u32) -> u64 {
    if failures == 0 {
        return TICK_SECS;
    }
    TICK_SECS
        .saturating_mul(1u64 << failures.min(20))
        .min(MAX_BACKOFF_SECS)
}

/// Is the automatic switch on? Off only for an explicit `0`/`false`/`off`/`no`.
pub fn enabled() -> bool {
    enabled_from(std::env::var("ARENA_SEASON_AUTO_ROLLOVER").ok().as_deref())
}

fn enabled_from(v: Option<&str>) -> bool {
    !matches!(
        v.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("0" | "false" | "off" | "no")
    )
}

/// 00:00 UTC on the 1st of the month holding `t` (unix seconds).
pub fn month_start(t: i64) -> i64 {
    let d = Utc.timestamp_opt(t, 0).single().unwrap_or_else(Utc::now);
    Utc.with_ymd_and_hms(d.year(), d.month(), 1, 0, 0, 0)
        .single()
        .map(|x| x.timestamp())
        .unwrap_or(t)
}

/// The first 00:00 UTC on a 1st that is STRICTLY after `t`.
///
/// At exactly midnight on the 1st that is the following month, so a season
/// starting on a boundary lasts one whole month.
pub fn next_month_boundary(t: i64) -> i64 {
    let d = Utc
        .timestamp_opt(month_start(t), 0)
        .single()
        .unwrap_or_else(Utc::now);
    let (y, m) = if d.month() == 12 {
        (d.year() + 1, 1)
    } else {
        (d.year(), d.month() + 1)
    };
    Utc.with_ymd_and_hms(y, m, 1, 0, 0, 0)
        .single()
        .map(|x| x.timestamp())
        .unwrap_or(t + 31 * 86_400)
}

/// Default window for a season made from the console/API when the caller leaves
/// the dates out: calendar months, 00:00 UTC on the 1st.
///
/// - Start absent: now when activating immediately, otherwise the next 1st.
/// - End absent: the 1st after the start.
pub fn default_window(
    starts_at: Option<i64>,
    ends_at: Option<i64>,
    activate: bool,
    now: i64,
) -> (i64, i64) {
    let start = starts_at.unwrap_or(if activate {
        now
    } else {
        next_month_boundary(now)
    });
    let end = ends_at.unwrap_or_else(|| next_month_boundary(start));
    (start, end)
}

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// Name for a season the switch had to create: "Season 6 · February 2027", the
/// month being the one the season runs in. Editable later.
pub fn default_season_name(number: i32, starts_at: i64) -> String {
    let d = Utc
        .timestamp_opt(starts_at, 0)
        .single()
        .unwrap_or_else(Utc::now);
    format!(
        "Season {number} · {} {}",
        MONTHS[d.month0() as usize],
        d.year()
    )
}

/// Start the background switch. Logs and returns if disabled.
///
/// Waits [`STARTUP_DELAY_SECS`] after startup, then ticks every [`TICK_SECS`].
/// Each tick uses the DATABASE's clock. After a failure it backs off
/// ([`backoff_secs`]); the first failure of a streak is logged at `error!` (the
/// server has no Discord/announce hook of its own), the rest at `warn!`.
pub fn spawn_season_rollover_task(pool: crate::DbPool) {
    if !enabled() {
        log::info!("arena season auto-rollover: disabled (ARENA_SEASON_AUTO_ROLLOVER)");
        return;
    }
    log::info!(
        "arena season auto-rollover: on — first check in {STARTUP_DELAY_SECS}s, then every {TICK_SECS}s"
    );
    actix_web::rt::spawn(async move {
        tokio::time::sleep(Duration::from_secs(STARTUP_DELAY_SECS)).await;
        let mut failures: u32 = 0;
        loop {
            match run_once(&pool).await {
                Ok(None) => failures = 0,
                Ok(Some(r)) => {
                    failures = 0;
                    log::info!(
                        "arena season auto-rollover: ended '{}' ({}) — {} ranked, {} on the h2h board, \
                         {} award(s); next season {:?} live{}, {} character(s) rolled",
                        r.season_name,
                        r.season_id,
                        r.ranked_characters,
                        r.h2h_ranked,
                        r.awards,
                        r.next_season_id,
                        r.next_season_created
                            .as_deref()
                            .map(|n| format!(" (created '{n}')"))
                            .unwrap_or_default(),
                        r.characters_rolled
                    );
                }
                Err(e) => {
                    failures = failures.saturating_add(1);
                    let wait = backoff_secs(failures);
                    if failures == 1 {
                        log::error!(
                            "arena season auto-rollover: FAILED, season NOT switched: {e}. \
                             Retrying with backoff (next in {wait}s); fix or close it from the console."
                        );
                    } else {
                        log::warn!(
                            "arena season auto-rollover: still failing ({failures} in a row), next try in {wait}s: {e}"
                        );
                    }
                    tokio::time::sleep(Duration::from_secs(wait)).await;
                    continue;
                }
            }
            tokio::time::sleep(Duration::from_secs(TICK_SECS)).await;
        }
    });
}

/// One attempt. The ranking config must load: a close that silently used the
/// default `min_games_listed` could pay the wrong players.
async fn run_once(pool: &crate::DbPool) -> Result<Option<crate::admin::EndSeasonResponse>, String> {
    let min_games = super::ranking::load_strict(pool)
        .await
        .map_err(|e| format!("ranking config did not load: {e}"))?
        .config
        .h2h_rating
        .min_games_listed as i32;
    let mut conn = pool
        .get()
        .await
        .map_err(|e| format!("no database connection: {e}"))?;
    crate::admin::auto_rollover_tick(&mut conn, None, min_games)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(y: i32, m: u32, d: u32, h: u32, mi: u32) -> i64 {
        Utc.with_ymd_and_hms(y, m, d, h, mi, 0).unwrap().timestamp()
    }

    #[test]
    fn boundaries_are_midnight_utc_on_the_first() {
        assert_eq!(month_start(ts(2027, 1, 17, 13, 5)), ts(2027, 1, 1, 0, 0));
        assert_eq!(
            next_month_boundary(ts(2027, 1, 1, 8, 41)),
            ts(2027, 2, 1, 0, 0)
        );
        // Exactly on a boundary: the NEXT one, so the season is a whole month.
        assert_eq!(
            next_month_boundary(ts(2027, 2, 1, 0, 0)),
            ts(2027, 3, 1, 0, 0)
        );
        assert_eq!(
            next_month_boundary(ts(2027, 12, 31, 23, 59)),
            ts(2028, 1, 1, 0, 0)
        );
        // February in a leap year, and weekends do not matter (2027-05-01 is a Saturday).
        assert_eq!(
            next_month_boundary(ts(2028, 2, 29, 12, 0)),
            ts(2028, 3, 1, 0, 0)
        );
        assert_eq!(
            next_month_boundary(ts(2027, 4, 30, 0, 0)),
            ts(2027, 5, 1, 0, 0)
        );
    }

    #[test]
    fn console_defaults_are_calendar_months() {
        let now = ts(2027, 1, 20, 15, 0);
        // Prepared (not activated): next 1st to the 1st after.
        assert_eq!(
            default_window(None, None, false, now),
            (ts(2027, 2, 1, 0, 0), ts(2027, 3, 1, 0, 0))
        );
        // Started now: runs to the next 1st.
        assert_eq!(
            default_window(None, None, true, now),
            (now, ts(2027, 2, 1, 0, 0))
        );
        // Caller's values always win.
        assert_eq!(default_window(Some(5), Some(9), false, now), (5, 9));
        assert_eq!(
            default_window(Some(ts(2027, 3, 1, 0, 0)), None, false, now).1,
            ts(2027, 4, 1, 0, 0)
        );
    }

    #[test]
    fn default_name_names_the_month_it_runs_in() {
        assert_eq!(
            default_season_name(6, ts(2027, 2, 1, 0, 0)),
            "Season 6 · February 2027"
        );
        assert_eq!(
            default_season_name(12, ts(2027, 12, 1, 0, 0)),
            "Season 12 · December 2027"
        );
    }

    #[test]
    fn only_a_month_boundary_season_of_a_week_or_more_is_closed_after_grace() {
        let (jan1, feb1) = (ts(2027, 1, 1, 8, 41), ts(2027, 2, 1, 0, 0));
        assert_eq!(may_auto_close(jan1, feb1, feb1 - 1), Err(Refusal::NotDue));
        assert_eq!(
            may_auto_close(jan1, feb1, feb1 + GRACE_SECS - 1),
            Err(Refusal::NotDue)
        );
        assert_eq!(may_auto_close(jan1, feb1, feb1 + GRACE_SECS), Ok(()));
        // Season 5 as it stood before the fix: 07:00, not midnight.
        assert_eq!(
            may_auto_close(jan1, feb1 + 7 * 3600, feb1 + 86_400),
            Err(Refusal::OffBoundary)
        );
        // A stub: on a boundary but only three days long.
        assert_eq!(
            may_auto_close(feb1 - 3 * 86_400, feb1, feb1 + 86_400),
            Err(Refusal::TooShort)
        );
        assert_eq!(
            may_auto_close(feb1 - MIN_SEASON_SECS, feb1, feb1 + GRACE_SECS),
            Ok(())
        );
    }

    #[test]
    fn the_scheduled_pick_needs_a_start_near_the_boundary_and_a_boundary_end() {
        let (feb1, mar1) = (ts(2027, 2, 1, 0, 0), ts(2027, 3, 1, 0, 0));
        let now = feb1 + 150;
        let c = [
            (feb1 - 20 * 86_400, mar1, 6),  // stale: planned weeks ago
            (feb1 + 3600, mar1, 7),         // fits, an hour off
            (feb1, mar1 + 3600, 8),         // ends off a boundary
            (feb1 - 600, mar1, 9),          // fits, closest
            (feb1 + 20 * 86_400, mar1, 10), // later this month
            (feb1 - 86_400, feb1, 11),      // already over
        ];
        let (pick, ignored) = pick_scheduled(feb1, now, &c);
        assert_eq!(pick, Some(3));
        assert_eq!(ignored, vec![0, 1, 2, 4, 5]);
        assert_eq!(pick_scheduled(feb1, now, &c[..1]), (None, vec![0]));
        // Equal distance: lower number.
        let tie = [(feb1 + 60, mar1, 9), (feb1 - 60, mar1, 8)];
        assert_eq!(pick_scheduled(feb1, now, &tie).0, Some(1));
    }

    #[test]
    fn failures_back_off_to_half_an_hour() {
        assert_eq!(backoff_secs(0), TICK_SECS);
        assert_eq!(backoff_secs(1), 60);
        assert_eq!(backoff_secs(2), 120);
        assert_eq!(backoff_secs(6), 1_920.min(MAX_BACKOFF_SECS));
        assert_eq!(backoff_secs(7), MAX_BACKOFF_SECS);
        assert_eq!(backoff_secs(40), MAX_BACKOFF_SECS);
    }

    #[test]
    fn the_switch_is_on_unless_explicitly_off() {
        assert!(enabled_from(None));
        assert!(enabled_from(Some("1")));
        assert!(enabled_from(Some("")));
        for off in ["0", "false", "OFF", " no "] {
            assert!(!enabled_from(Some(off)), "{off}");
        }
    }
}
