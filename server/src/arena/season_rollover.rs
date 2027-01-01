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
//! - It ends the active season only once its `ends_at` has PASSED. It never ends
//!   a season early, and it does nothing at all while `ends_at` is in the future.
//! - The next season is a `scheduled` one that is due (starts within a day and
//!   has not already run out); otherwise one is created for the calendar month
//!   that is starting, named by [`default_season_name`] ("Season 6 · February
//!   2027"). The name can be edited later; the id cannot (it is stamped into every
//!   character's season history).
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

/// A scheduled season counts as "the next one" at the switch if it starts no
/// later than this after the switch. One planned for later in the month is left
/// alone and a calendar-month season is created instead.
pub const SCHEDULED_DUE_WINDOW_SECS: i64 = 86_400;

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
pub fn spawn_season_rollover_task(pool: crate::DbPool) {
    if !enabled() {
        log::info!("arena season auto-rollover: disabled (ARENA_SEASON_AUTO_ROLLOVER)");
        return;
    }
    log::info!("arena season auto-rollover: on, checking every {TICK_SECS}s");
    actix_web::rt::spawn(async move {
        let mut every = tokio::time::interval(Duration::from_secs(TICK_SECS));
        loop {
            every.tick().await;
            let min_games = super::ranking::load(&pool)
                .await
                .config
                .h2h_rating
                .min_games_listed as i32;
            let Ok(mut conn) = pool.get().await else {
                log::warn!("arena season auto-rollover: no database connection; retrying");
                continue;
            };
            match crate::admin::auto_rollover_tick(
                &mut conn,
                super::arena_season::now_unix(),
                min_games,
            )
            .await
            {
                Ok(None) => {}
                Ok(Some(r)) => log::info!(
                    "arena season auto-rollover: ended '{}' ({}) — {} ranked, {} on the h2h board, \
                     {} award(s); next season {:?} live, {} character(s) rolled",
                    r.season_name,
                    r.season_id,
                    r.ranked_characters,
                    r.h2h_ranked,
                    r.awards,
                    r.next_season_id,
                    r.characters_rolled
                ),
                Err(e) => log::warn!("arena season auto-rollover: close failed, will retry: {e}"),
            }
        }
    });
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
    fn the_switch_is_on_unless_explicitly_off() {
        assert!(enabled_from(None));
        assert!(enabled_from(Some("1")));
        assert!(enabled_from(Some("")));
        for off in ["0", "false", "OFF", " no "] {
            assert!(!enabled_from(Some(off)), "{off}");
        }
    }
}
