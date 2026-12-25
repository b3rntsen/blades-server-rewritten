//! A durable "who played on which UTC day, and in which part of the game"
//! record, for the supporters' player-analysis dashboard.
//!
//! `sessions` keeps only about a day of logins, so how many players came back
//! last week was unmeasurable. Every authenticated game request now marks one
//! row of `player_activity_days` per account per UTC day, OR-ing in the area
//! bits ([`AREA_ANY`] …) of what the account touched that day.
//!
//! PRIVACY: a row holds the arena user id, a day and a bitmask — no IP, no
//! device id, no session id, no request detail.
//!
//! Cost: the hook runs in the global request wrapper in `main.rs`, which has
//! already resolved the session. [`ActivityDedupe`] remembers, in memory, which
//! bits each account has already written today, so an account causes at most one
//! database write per new area per day (≈ 1-4 per player per day). The write is
//! spawned and never awaited by the request; a failure is logged and dropped.
//!
//! The table is created at startup with `CREATE TABLE IF NOT EXISTS`, so no
//! hand-applied migration has to precede the deploy. Nothing is excluded at
//! write time (AI copies and test characters never send game requests through a
//! session anyway); the read side applies the exclusions.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{NaiveDate, Utc};
use diesel_async::{RunQueryDsl, SimpleAsyncConnection};
use uuid::Uuid;

use crate::DbPool;

/// Any authenticated game request.
pub const AREA_ANY: i32 = 1;
/// PvP: matchmaking, the RMS relay, the arena transport and presence, the PvP
/// leaderboard and avatar.
pub const AREA_ARENA: i32 = 2;
/// An Abyss run (start / update / end).
pub const AREA_ABYSS: i32 = 4;
/// A quest, job or dungeon action, or a challenge.
pub const AREA_QUESTS: i32 = 8;
/// Town building, props, name; crafting, repairing, salvaging.
pub const AREA_TOWN: i32 = 16;
/// The game-event (daily / Sigil) quest list.
pub const AREA_EVENTS: i32 = 32;
/// A shop visit or purchase, the global shop's purchase / last-chance offers.
pub const AREA_SHOP: i32 = 64;
/// Any guild screen or action beyond loading the current guild.
pub const AREA_GUILD: i32 = 128;

pub const PLAYER_ACTIVITY_DDL: &str = "\
CREATE TABLE IF NOT EXISTS player_activity_days ( \
    user_id uuid NOT NULL, \
    day date NOT NULL, \
    first_seen_at timestamptz NOT NULL DEFAULT now(), \
    areas integer NOT NULL DEFAULT 0, \
    PRIMARY KEY (user_id, day) \
)";

pub(crate) const UPSERT_SQL: &str = "\
    INSERT INTO player_activity_days (user_id, day, areas) VALUES ($1, $2, $3) \
    ON CONFLICT (user_id, day) DO UPDATE \
    SET areas = player_activity_days.areas | EXCLUDED.areas";

/// The area bits of a request path; 0 = not a game request (no write).
///
/// Only actions and deliberately opened screens get an area bit. Lists the
/// client fetches on every load (`/quests`, `/dungeons`, `/towns/current`,
/// `/abysses/current`, `/globalshops/current`, `/catalogoverrides/…`,
/// `/guilds/current`, the daily reward under `/towns/current/rewards`) count as
/// [`AREA_ANY`] only, or every login would light up every area.
pub fn area_of(path: &str) -> i32 {
    let p = path.trim_start_matches('/');
    if let Some(rest) = p.strip_prefix("arena/") {
        // `arena/presence` is the in-arena heartbeat; `arena/debug/*` is ours.
        return if rest.starts_with("debug") {
            0
        } else {
            AREA_ANY | AREA_ARENA
        };
    }
    let Some(api) = p.strip_prefix("blades.bgs.services/api/") else {
        return 0;
    };
    if api.starts_with("dev/") {
        return 0;
    }
    if api.starts_with("matchmaking/") || api.starts_with("rms/") || api.starts_with("arena/") {
        return AREA_ANY | AREA_ARENA;
    }
    // Per-character game routes: `game/v1/public/character(s)/{id}/<tail>`.
    let tail = api
        .strip_prefix("game/v1/public/characters/")
        .or_else(|| api.strip_prefix("game/v1/public/character/"))
        .and_then(|s| s.split_once('/').map(|(_, t)| t))
        .unwrap_or("");
    AREA_ANY | tail_area(tail)
}

fn tail_area(tail: &str) -> i32 {
    let mut seg = tail.split('/');
    let first = seg.next().unwrap_or("");
    let second = seg.next();
    match first {
        "leaderboards" | "avatar" => AREA_ARENA,
        "abysses" => match (second, seg.next()) {
            (Some("current"), Some("start" | "update" | "end")) => AREA_ABYSS,
            _ => 0,
        },
        // `quests/{id}/…` (accept, complete, objectives, dungeon enter / update
        // / exit) and `challenges/{id}[/…]`; the bare lists are loads.
        "quests" | "challenges" if second.is_some() => AREA_QUESTS,
        "towns" => match (second, seg.next()) {
            (Some("current"), Some("buildings" | "props" | "name")) => AREA_TOWN,
            _ => 0,
        },
        "crafts" | "repairs" | "salvages" => AREA_TOWN,
        "gameevents" => AREA_EVENTS,
        "shops" => AREA_SHOP,
        "globalshops" => match (second, seg.next()) {
            (Some("current"), Some("purchase" | "lastchance")) => AREA_SHOP,
            _ => 0,
        },
        // A visit to someone else's town shop:
        // `{visitor}/social/users/{owner}/characters/{owner_char}/shops/…`.
        "social" if tail.contains("/shops/") => AREA_SHOP,
        "guilds" => match (second, seg.next()) {
            (Some("current"), None) => 0,
            _ => AREA_GUILD,
        },
        _ => 0,
    }
}

/// Which bits each account has already written for the current UTC day.
#[derive(Debug, Default)]
pub struct ActivityDedupe {
    day: Option<NaiveDate>,
    seen: HashMap<Uuid, i32>,
}

impl ActivityDedupe {
    /// Record that `user` touched `areas` on `day`. Returns the bits to write
    /// (everything known for today, so the upsert is idempotent) when this
    /// adds a new bit, `None` when there is nothing new. A new day forgets the
    /// previous one, so the map holds at most one day of accounts.
    pub fn observe(&mut self, user: Uuid, day: NaiveDate, areas: i32) -> Option<i32> {
        if areas == 0 {
            return None;
        }
        match self.day {
            Some(d) if d == day => {}
            Some(d) if d > day => return None, // a clock step backwards: ignore
            _ => {
                self.day = Some(day);
                self.seen.clear();
            }
        }
        let known = self.seen.entry(user).or_insert(0);
        let merged = *known | areas;
        if merged == *known {
            return None;
        }
        *known = merged;
        Some(merged)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.seen.len()
    }
}

fn dedupe() -> &'static Mutex<ActivityDedupe> {
    static D: OnceLock<Mutex<ActivityDedupe>> = OnceLock::new();
    D.get_or_init(Default::default)
}

static WARNED: AtomicBool = AtomicBool::new(false);

/// Note a request by `user` to a path classified as `areas` ([`area_of`]).
/// Never blocks on the database and never fails.
pub fn note(pool: &DbPool, user: Uuid, areas: i32) {
    if areas == 0 {
        return;
    }
    let day = Utc::now().date_naive();
    let write = match dedupe().lock() {
        Ok(mut d) => d.observe(user, day, areas),
        Err(_) => None,
    };
    let Some(bits) = write else { return };
    let pool = pool.clone();
    crate::realm::spawn(async move {
        let result = async {
            let mut conn = pool.get().await.map_err(|e| e.to_string())?;
            diesel::sql_query(UPSERT_SQL)
                .bind::<diesel::sql_types::Uuid, _>(user)
                .bind::<diesel::sql_types::Date, _>(day)
                .bind::<diesel::sql_types::Integer, _>(bits)
                .execute(&mut conn)
                .await
                .map_err(|e| e.to_string())
        }
        .await;
        if let Err(e) = result {
            if !WARNED.swap(true, Ordering::Relaxed) {
                log::warn!("[activity] could not record a player activity day: {e}");
            } else {
                log::debug!("[activity] could not record a player activity day: {e}");
            }
        }
    });
}

pub(crate) async fn ensure_table(pool: &DbPool) {
    let Ok(mut conn) = pool.get().await else {
        log::warn!("[activity] no connection to ensure player_activity_days");
        return;
    };
    if let Err(e) = conn.batch_execute(PLAYER_ACTIVITY_DDL).await {
        log::warn!("[activity] could not ensure player_activity_days: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const C: &str =
        "/blades.bgs.services/api/game/v1/public/characters/0b6c2a43-1d1e-4a52-9a43-3c1f0e0c7f11";

    fn ch(tail: &str) -> String {
        format!("{C}/{tail}")
    }

    #[test]
    fn non_game_paths_are_not_recorded() {
        for p in [
            "/healthz",
            "/healthz/arena-drain",
            "/in.appcenter.ms/logs",
            "/abc.api.swrve.com/1/batch",
            "/arena/debug/inject",
            "/blades.bgs.services/api/dev/v1/test-characters",
            "/blades.bgs.services/api/dev/v1/characters/x/name",
        ] {
            assert_eq!(area_of(p), 0, "{p}");
        }
    }

    #[test]
    fn loads_count_as_a_game_request_only() {
        for p in [
            "/blades.bgs.services/api/game/v1/public/sync".to_string(),
            "/blades.bgs.services/api/game/v1/public/characters".to_string(),
            "/blades.bgs.services/api/game/v1/public/catalogoverrides/globalshop".to_string(),
            "/blades.bgs.services/api/analytics/v1/public/events".to_string(),
            "/blades.bgs.services/api/game/v1/public/character/0b6c2a43-1d1e-4a52-9a43-3c1f0e0c7f11/inventories/current".to_string(),
            C.to_string(),
            ch("quests"),
            ch("dungeons"),
            ch("challenges"),
            ch("towns/current"),
            ch("towns/current/rewards/current"),
            ch("towns/current/rewards/current/collect"),
            ch("abysses/current"),
            ch("globalshops/current"),
            ch("guilds/current"),
            ch("wallets/current"),
            ch("globalgifts"),
            ch("levelup"),
        ] {
            assert_eq!(area_of(&p), AREA_ANY, "{p}");
        }
    }

    #[test]
    fn real_routes_map_to_their_area() {
        let arena = AREA_ANY | AREA_ARENA;
        assert_eq!(
            area_of("/blades.bgs.services/api/matchmaking/v1/public/matches/create"),
            arena
        );
        assert_eq!(
            area_of("/blades.bgs.services/api/matchmaking/v1/public/matches/5f0e/cancel"),
            arena
        );
        assert_eq!(area_of("/blades.bgs.services/api/rms/v1/public/"), arena);
        assert_eq!(area_of("/blades.bgs.services/api/arena/v1/match"), arena);
        assert_eq!(area_of("/arena/presence"), arena);
        assert_eq!(area_of(&ch("leaderboards/pvp")), arena);
        assert_eq!(area_of(&ch("avatar")), arena);

        for t in [
            "abysses/current/start",
            "abysses/current/update",
            "abysses/current/end",
        ] {
            assert_eq!(area_of(&ch(t)), AREA_ANY | AREA_ABYSS, "{t}");
        }
        for t in [
            "quests/q1/accept",
            "quests/q1/complete",
            "quests/q1/objectives",
            "quests/q1/dungeons/current/enter",
            "quests/q1/dungeons/current/update",
            "quests/q1/dungeons/current/exit",
            "challenges/c1",
            "challenges/c1/complete",
            "challenges/c1/abandon",
        ] {
            assert_eq!(area_of(&ch(t)), AREA_ANY | AREA_QUESTS, "{t}");
        }
        // The dungeon-update route is registered without its leading slash.
        assert_eq!(
            area_of(
                "blades.bgs.services/api/game/v1/public/characters/x/quests/y/dungeons/current/update"
            ),
            AREA_ANY | AREA_QUESTS
        );
        for t in [
            "towns/current/buildings",
            "towns/current/buildings/b1/upgrade",
            "towns/current/buildings/b1/styles/2",
            "towns/current/props",
            "towns/current/props/remove",
            "towns/current/name",
            "crafts",
            "crafts/k1/finish",
            "repairs",
            "salvages",
        ] {
            assert_eq!(area_of(&ch(t)), AREA_ANY | AREA_TOWN, "{t}");
        }
        assert_eq!(area_of(&ch("gameevents")), AREA_ANY | AREA_EVENTS);
        for t in [
            "shops/blacksmith",
            "shops/blacksmith/purchase",
            "shops/blacksmith/sell",
            "shops/blacksmith/auth/refreshloot",
            "shops/blacksmith/buybacks/9",
            "globalshops/current/purchase",
            "globalshops/current/lastchance",
            "social/users/u2/characters/c2/shops/general",
            "social/users/u2/characters/c2/shops/general/purchase",
        ] {
            assert_eq!(area_of(&ch(t)), AREA_ANY | AREA_SHOP, "{t}");
        }
        // Visiting a town or loadout socially is not a shop visit.
        assert_eq!(
            area_of(&ch("social/users/u2/characters/c2/loadouts/current")),
            AREA_ANY
        );
        for t in [
            "guilds",
            "guilds/search",
            "guilds/leaderboard",
            "guilds/g1/apply",
            "guilds/current/messages",
            "guilds/current/exchanges/donate",
            "guilds/current/leave",
        ] {
            assert_eq!(area_of(&ch(t)), AREA_ANY | AREA_GUILD, "{t}");
        }
    }

    #[test]
    fn the_bits_are_distinct_and_fit_a_byte() {
        let all = [
            AREA_ANY,
            AREA_ARENA,
            AREA_ABYSS,
            AREA_QUESTS,
            AREA_TOWN,
            AREA_EVENTS,
            AREA_SHOP,
            AREA_GUILD,
        ];
        assert_eq!(all.iter().fold(0, |a, b| a | b), 255);
        assert!(all.iter().all(|b| b.count_ones() == 1));
    }

    #[test]
    fn dedupe_writes_once_per_new_bit_per_day() {
        let mut d = ActivityDedupe::default();
        let day = NaiveDate::from_ymd_opt(2026, 12, 10).unwrap();
        let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
        assert_eq!(d.observe(a, day, AREA_ANY), Some(1));
        assert_eq!(d.observe(a, day, AREA_ANY), None);
        assert_eq!(d.observe(a, day, AREA_ANY | AREA_ARENA), Some(3));
        assert_eq!(d.observe(a, day, AREA_ANY | AREA_ARENA), None);
        assert_eq!(d.observe(a, day, AREA_ANY), None);
        assert_eq!(d.observe(b, day, AREA_ANY | AREA_SHOP), Some(65));
        assert_eq!(d.observe(a, day, 0), None, "a non-game path never writes");
        assert_eq!(d.len(), 2);
    }

    #[test]
    fn a_new_day_forgets_the_old_one() {
        let mut d = ActivityDedupe::default();
        let day = NaiveDate::from_ymd_opt(2026, 12, 10).unwrap();
        let next = day.succ_opt().unwrap();
        let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
        assert_eq!(d.observe(a, day, AREA_ANY | AREA_ARENA), Some(3));
        assert_eq!(d.observe(b, day, AREA_ANY), Some(1));
        assert_eq!(d.observe(a, next, AREA_ANY), Some(1), "fresh row tomorrow");
        assert_eq!(d.len(), 1, "yesterday's accounts are pruned");
        assert_eq!(
            d.observe(b, day, AREA_ANY | AREA_GUILD),
            None,
            "late yesterday ignored"
        );
        assert_eq!(d.observe(a, next, AREA_ARENA), Some(3));
    }

    #[test]
    fn the_upsert_merges_bits_and_the_table_holds_no_identifier_but_the_user() {
        assert!(UPSERT_SQL.contains("SET areas = player_activity_days.areas | EXCLUDED.areas"));
        let ddl = PLAYER_ACTIVITY_DDL.to_ascii_lowercase();
        assert!(ddl.contains("primary key (user_id, day)"));
        for forbidden in ["ip", "device", "session", "secret", "discord"] {
            assert!(
                !ddl.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .any(|w| w.contains(forbidden)),
                "{forbidden}"
            );
        }
    }
}
