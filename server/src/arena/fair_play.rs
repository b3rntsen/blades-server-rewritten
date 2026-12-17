//! The facts behind the community supporters' fair-play report (tracker #806,
//! owner decision d192).
//!
//! HauDrauf asked for arena manipulation to be noticed within a week, not
//! months later. The checks themselves (win-trading, alts against each other,
//! early quits, AI farming, trophy jumps) run on the website
//! (`web/lib/fair-play.ts`) so the thresholds can be tuned without an arena
//! release. The arena only hands over what it records: one row per player per
//! finished match from `arena_match_results`, the pairing time from
//! `arena_matches`, and, for every pair of human players who fought in the
//! window, three yes/no answers — same account, same device, same network.
//!
//! PRIVACY: the identifiers those answers are computed from (device ids,
//! WireGuard addresses, user ids) are compared HERE and never serialised. The
//! payload carries alt keys and names only, plus the three booleans. Do not add
//! an identifier to [`FairPlayResponse`] "for debugging": the website forwards
//! this report to community moderators, not to operators.
//!
//! Read-only; nothing in-game moves.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use actix_web::{
    HttpRequest, get,
    http::StatusCode,
    web::{self, Json},
};
use chrono::{DateTime, TimeZone, Utc};
use diesel_async::RunQueryDsl;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::{
    ServerGlobal,
    admin::{IMPORT_SERVICE_ID, check_import_token},
    arena::top100_boards::{cached, store},
    error::BladeApiError,
};

/// Longest window one request may ask for (a report shows one week; the website
/// asks for at most a few weeks back, one week at a time).
pub const MAX_WINDOW_SECS: i64 = 35 * 24 * 3600;
/// Nothing before this is asked for (the arena opened in 2026).
const EARLIEST: i64 = 1_767_225_600; // 2026-01-01T00:00:00Z

const BAD_WINDOW: u64 = 160;
const QUERY_FAILED: u64 = 161;

/// One player-side of one finished match of `[$1, $2)`.
///
/// Exclusions follow the boards: a fight with a developer lock child on either
/// side is not a player's fight (`dev_alt_lock_accounts`), an AI copy is an
/// opponent and never a player (`arena_ai_copy_users`), and a test character's
/// rows are dropped (`test_characters`, filtered on the alt key below). A human
/// fight whose other side was dropped is removed in [`fair_play_payload`].
///
/// `paired_at` is when the matchmaker paired the session (`arena_matches.resolved_at`),
/// read through the `recorded_at` index with an hour of slack before the window, so
/// `recorded_at - paired_at` is the fight's length including the loading screen.
pub(crate) const FAIR_PLAY_MATCHES_SQL: &str = "\
    WITH paired AS ( \
         SELECT m.game_session_id AS gs, MAX(m.resolved_at) AS paired_at \
         FROM arena_matches m \
         WHERE m.recorded_at >= $1 - interval '1 hour' AND m.recorded_at < $2 \
           AND m.game_session_id IS NOT NULL AND m.resolved_at IS NOT NULL \
         GROUP BY m.game_session_id \
     ), rows AS ( \
         SELECT r.id, r.recorded_at, r.character_id, c.user_id, r.opponent_character_id, \
                r.game_session_id, r.is_h2h, r.win, r.rounds_won, r.rounds_lost, \
                r.trophy_delta, r.trophies_after, \
                COALESCE(r.source_alt_uuid, c.source_alt_uuid, r.character_id) AS alt_key, \
                COALESCE(c.source_alt_uuid, c.id) AS live_alt, \
                c.character ->> 'name' AS live_name \
         FROM arena_match_results r \
         INNER JOIN characters c ON c.id = r.character_id \
         WHERE r.recorded_at >= $1 AND r.recorded_at < $2 \
           AND NOT EXISTS (SELECT 1 FROM dev_alt_lock_accounts dl \
                            WHERE dl.child_character_id IN (r.character_id, r.opponent_character_id)) \
           AND NOT EXISTS (SELECT 1 FROM arena_ai_copy_users ai WHERE ai.user_id = c.user_id) \
     ) \
     SELECT r.recorded_at, p.paired_at, r.game_session_id, r.character_id, r.user_id, \
            r.opponent_character_id, r.alt_key, r.is_h2h, r.win, r.rounds_won, r.rounds_lost, \
            r.trophy_delta, r.trophies_after, \
            COALESCE(CASE WHEN r.alt_key = r.live_alt THEN r.live_name ELSE ( \
                SELECT v.character ->> 'name' FROM character_versions v \
                 WHERE v.character_id = r.character_id AND v.source_alt_uuid = r.alt_key \
                 ORDER BY v.saved_at DESC LIMIT 1) END, '') AS name \
     FROM rows r \
     LEFT JOIN paired p ON p.gs = r.game_session_id \
     WHERE NOT EXISTS (SELECT 1 FROM test_characters tc WHERE tc.alt_uuid = r.alt_key) \
     ORDER BY r.recorded_at, r.id";

#[derive(Debug, Clone, PartialEq, diesel::QueryableByName)]
pub struct FairPlayRow {
    #[diesel(sql_type = diesel::sql_types::Timestamptz)]
    pub recorded_at: DateTime<Utc>,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Timestamptz>)]
    pub paired_at: Option<DateTime<Utc>>,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
    pub game_session_id: Option<Uuid>,
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    pub character_id: Uuid,
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    pub user_id: Uuid,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
    pub opponent_character_id: Option<Uuid>,
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    pub alt_key: Uuid,
    #[diesel(sql_type = diesel::sql_types::Bool)]
    pub is_h2h: bool,
    #[diesel(sql_type = diesel::sql_types::Bool)]
    pub win: bool,
    #[diesel(sql_type = diesel::sql_types::Integer)]
    pub rounds_won: i32,
    #[diesel(sql_type = diesel::sql_types::Integer)]
    pub rounds_lost: i32,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    pub trophy_delta: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    pub trophies_after: i64,
    #[diesel(sql_type = diesel::sql_types::Text)]
    pub name: String,
}

/// Everything that can tie two arena users together, for the users in `$1`.
///
/// `kind` is `device` (a `device_id` either user was seen or bound with: the
/// live binding, a recorded binding move, a game session), `network` (the
/// WireGuard address a device was seen on) or `account` (a developer lock
/// child's parent). A `device_id` that is itself an address is a tunnel, not an
/// install — the capture platform recycles addresses — so [`Linkage::from_evidence`]
/// files it under network.
pub(crate) const FAIR_PLAY_LINKAGE_SQL: &str = "\
    SELECT e.user_id, e.kind, e.key FROM ( \
         SELECT user_id, 'device' AS kind, device_id AS key FROM sessions \
          WHERE user_id = ANY($1) AND device_id IS NOT NULL \
         UNION SELECT user_id, 'device', device_id FROM device_bindings WHERE user_id = ANY($1) \
         UNION SELECT from_user_id, 'device', device_id FROM device_binding_moves WHERE from_user_id = ANY($1) \
         UNION SELECT to_user_id, 'device', device_id FROM device_binding_moves WHERE to_user_id = ANY($1) \
         UNION SELECT user_id, 'network', source_wg_ip FROM device_bindings \
          WHERE user_id = ANY($1) AND source_wg_ip IS NOT NULL \
         UNION SELECT from_user_id, 'network', source_wg_ip FROM device_binding_moves \
          WHERE from_user_id = ANY($1) AND source_wg_ip IS NOT NULL \
         UNION SELECT to_user_id, 'network', source_wg_ip FROM device_binding_moves \
          WHERE to_user_id = ANY($1) AND source_wg_ip IS NOT NULL \
         UNION SELECT child_user_id, 'account', parent_user_id::text FROM dev_alt_lock_accounts \
          WHERE child_user_id = ANY($1) \
     ) e WHERE e.user_id IS NOT NULL AND e.key <> ''";

#[derive(Debug, Clone, PartialEq, diesel::QueryableByName)]
pub struct EvidenceRow {
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    pub user_id: Uuid,
    #[diesel(sql_type = diesel::sql_types::Text)]
    pub kind: String,
    #[diesel(sql_type = diesel::sql_types::Text)]
    pub key: String,
}

/// Per user, the keys that can tie it to another. Held in memory only.
#[derive(Debug, Default)]
pub struct Linkage {
    account: HashMap<Uuid, HashSet<String>>,
    device: HashMap<Uuid, HashSet<String>>,
    network: HashMap<Uuid, HashSet<String>>,
}

impl Linkage {
    pub fn from_evidence(rows: Vec<EvidenceRow>) -> Self {
        let mut l = Linkage::default();
        for r in rows {
            let key = r.key.trim().to_ascii_lowercase();
            if key.is_empty() {
                continue;
            }
            let bucket = match r.kind.as_str() {
                "account" => &mut l.account,
                "network" => &mut l.network,
                "device" if key.parse::<std::net::IpAddr>().is_ok() => &mut l.network,
                "device" => &mut l.device,
                _ => continue,
            };
            bucket.entry(r.user_id).or_default().insert(key);
        }
        l
    }

    fn shares(map: &HashMap<Uuid, HashSet<String>>, a: Uuid, b: Uuid) -> bool {
        match (map.get(&a), map.get(&b)) {
            (Some(x), Some(y)) => !x.is_disjoint(y),
            _ => false,
        }
    }

    /// `(same account, same device, same network)` for two arena users. The
    /// same user is the same account by definition (two alts of one Discord
    /// account share the arena user).
    pub fn pair(&self, a: Uuid, b: Uuid) -> (bool, bool, bool) {
        let same_account = a == b
            || Self::shares(&self.account, a, b)
            || self
                .account
                .get(&a)
                .is_some_and(|s| s.contains(&b.to_string()))
            || self
                .account
                .get(&b)
                .is_some_and(|s| s.contains(&a.to_string()));
        (
            same_account,
            Self::shares(&self.device, a, b),
            Self::shares(&self.network, a, b),
        )
    }
}

#[derive(Serialize, Debug, PartialEq)]
pub struct FairPlayResponse {
    pub from: i64,
    pub to: i64,
    /// `[alt_key, name]`, each alt once.
    pub players: Vec<(Uuid, String)>,
    /// `[ended at (unix s), paired at (unix s, 0 = unknown), player index,
    /// opponent player index (-1 = AI), human fight (0/1), win (0/1), rounds won,
    /// rounds lost, trophy change, trophies after]`, one per player side, in
    /// match order.
    pub matches: Vec<[i64; 10]>,
    /// `[player index, player index, same account, same device, same network]`
    /// (0/1) for every pair of players who fought each other in the window,
    /// lower index first.
    pub pairs: Vec<[i64; 5]>,
}

/// Compact `rows` (in match order) and answer the linkage per human pair.
pub fn fair_play_payload(
    from: i64,
    to: i64,
    rows: Vec<FairPlayRow>,
    linkage: &Linkage,
) -> FairPlayResponse {
    // The other side of a human fight: the row of the opponent's character in
    // the same session. A human row whose other side was excluded (a test
    // character) is not evidence about anybody and is dropped.
    let side: HashMap<(Uuid, Uuid), usize> = rows
        .iter()
        .enumerate()
        .filter_map(|(i, r)| r.game_session_id.map(|g| ((g, r.character_id), i)))
        .collect();

    let mut index: HashMap<Uuid, usize> = HashMap::new();
    let mut players: Vec<(Uuid, String)> = Vec::new();
    let mut user_of: Vec<Uuid> = Vec::new();
    let mut idx = |r: &FairPlayRow, players: &mut Vec<(Uuid, String)>, user_of: &mut Vec<Uuid>| {
        let i = *index.entry(r.alt_key).or_insert_with(|| {
            players.push((r.alt_key, String::new()));
            user_of.push(r.user_id);
            players.len() - 1
        });
        if !r.name.is_empty() {
            players[i].1 = r.name.clone();
        }
        i
    };

    let mut matches = Vec::with_capacity(rows.len());
    let mut fought: HashSet<(usize, usize)> = HashSet::new();
    for r in &rows {
        let opponent = if r.is_h2h {
            let other = match (r.game_session_id, r.opponent_character_id) {
                (Some(g), Some(o)) => side.get(&(g, o)).copied(),
                _ => None,
            };
            let Some(o) = other else { continue };
            let oi = idx(&rows[o], &mut players, &mut user_of);
            Some(oi)
        } else {
            None
        };
        let i = idx(r, &mut players, &mut user_of);
        if let Some(o) = opponent {
            fought.insert((i.min(o), i.max(o)));
        }
        matches.push([
            r.recorded_at.timestamp(),
            r.paired_at.map(|t| t.timestamp()).unwrap_or(0),
            i as i64,
            opponent.map(|o| o as i64).unwrap_or(-1),
            i64::from(r.is_h2h),
            i64::from(r.win),
            i64::from(r.rounds_won),
            i64::from(r.rounds_lost),
            r.trophy_delta,
            r.trophies_after,
        ]);
    }

    let mut pairs: Vec<[i64; 5]> = fought
        .into_iter()
        .map(|(a, b)| {
            let (acc, dev, net) = linkage.pair(user_of[a], user_of[b]);
            [
                a as i64,
                b as i64,
                i64::from(acc),
                i64::from(dev),
                i64::from(net),
            ]
        })
        .collect();
    pairs.sort_unstable();

    FairPlayResponse {
        from,
        to,
        players,
        matches,
        pairs,
    }
}

/// `[from, to)` if it is a sane window: ordered, at most [`MAX_WINDOW_SECS`],
/// not before the arena existed.
pub fn window(from: Option<i64>, to: Option<i64>) -> Option<(i64, i64)> {
    let (from, to) = (from?, to?);
    (from >= EARLIEST && to > from && to - from <= MAX_WINDOW_SECS).then_some((from, to))
}

pub async fn load_fair_play(
    conn: &mut diesel_async::AsyncPgConnection,
    from: i64,
    to: i64,
) -> Result<FairPlayResponse, diesel::result::Error> {
    let at = |s: i64| Utc.timestamp_opt(s, 0).single().unwrap_or_default();
    let rows: Vec<FairPlayRow> = diesel::sql_query(FAIR_PLAY_MATCHES_SQL)
        .bind::<diesel::sql_types::Timestamptz, _>(at(from))
        .bind::<diesel::sql_types::Timestamptz, _>(at(to))
        .get_results(conn)
        .await?;
    let users: Vec<Uuid> = rows
        .iter()
        .filter(|r| r.is_h2h)
        .map(|r| r.user_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let evidence: Vec<EvidenceRow> = if users.is_empty() {
        Vec::new()
    } else {
        diesel::sql_query(FAIR_PLAY_LINKAGE_SQL)
            .bind::<diesel::sql_types::Array<diesel::sql_types::Uuid>, _>(users)
            .get_results(conn)
            .await?
    };
    Ok(fair_play_payload(
        from,
        to,
        rows,
        &Linkage::from_evidence(evidence),
    ))
}

#[derive(Deserialize)]
pub struct FairPlayQuery {
    #[serde(default)]
    pub from: Option<i64>,
    #[serde(default)]
    pub to: Option<i64>,
}

/// `GET /api/dev/v1/fair-play/matches?from=<unix s>&to=<unix s>` — the facts
/// for the supporters' fair-play report. Dev-token gated.
#[get("/blades.bgs.services/api/dev/v1/fair-play/matches")]
pub async fn get_fair_play_matches(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    query: web::Query<FairPlayQuery>,
) -> Result<Json<Value>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let (from, to) = window(query.from, query.to).ok_or_else(|| {
        BladeApiError::new(StatusCode::BAD_REQUEST, IMPORT_SERVICE_ID, BAD_WINDOW)
    })?;
    let key = format!("fair-play:{from}:{to}");
    if let Some(v) = cached(&key) {
        return Ok(Json(v));
    }
    let mut conn = app_state
        .db_pool
        .get()
        .await
        .map_err(BladeApiError::generic_internal_error)?;
    let payload = load_fair_play(&mut conn, from, to).await.map_err(|e| {
        log::warn!("fair-play matches failed: {e}");
        BladeApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            IMPORT_SERVICE_ID,
            QUERY_FAILED,
        )
    })?;
    let value = serde_json::to_value(payload).map_err(BladeApiError::generic_internal_error)?;
    store(key, &value);
    Ok(Json(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[allow(clippy::too_many_arguments)]
    fn row(
        t: &str,
        gs: u128,
        ch: u128,
        user: u128,
        opp: Option<u128>,
        h2h: bool,
        win: bool,
        name: &str,
    ) -> FairPlayRow {
        FairPlayRow {
            recorded_at: at(t),
            paired_at: Some(at(t) - chrono::Duration::seconds(90)),
            game_session_id: Some(Uuid::from_u128(gs)),
            character_id: Uuid::from_u128(ch),
            user_id: Uuid::from_u128(user),
            opponent_character_id: opp.map(Uuid::from_u128),
            alt_key: Uuid::from_u128(ch),
            is_h2h: h2h,
            win,
            rounds_won: if win { 2 } else { 0 },
            rounds_lost: if win { 0 } else { 2 },
            trophy_delta: if win { 40 } else { -15 },
            trophies_after: 1000,
            name: name.into(),
        }
    }

    fn ev(user: u128, kind: &str, key: &str) -> EvidenceRow {
        EvidenceRow {
            user_id: Uuid::from_u128(user),
            kind: kind.into(),
            key: key.into(),
        }
    }

    #[test]
    fn windows_are_bounded() {
        assert_eq!(
            window(Some(EARLIEST), Some(EARLIEST + 7 * 86400)),
            Some((EARLIEST, EARLIEST + 7 * 86400))
        );
        assert_eq!(window(None, Some(EARLIEST + 1)), None);
        assert_eq!(window(Some(EARLIEST + 10), Some(EARLIEST + 10)), None);
        assert_eq!(window(Some(EARLIEST - 1), Some(EARLIEST + 10)), None);
        assert_eq!(
            window(Some(EARLIEST), Some(EARLIEST + MAX_WINDOW_SECS + 1)),
            None
        );
    }

    #[test]
    fn linkage_answers_each_kind_and_treats_an_address_device_as_a_network() {
        let l = Linkage::from_evidence(vec![
            ev(1, "device", "abc123hash"),
            ev(2, "device", "ABC123HASH"),
            ev(3, "device", "10.99.0.7"),
            ev(4, "network", "10.99.0.7"),
            ev(5, "account", &Uuid::from_u128(6).to_string()),
            ev(7, "account", &Uuid::from_u128(6).to_string()),
        ]);
        let u = Uuid::from_u128;
        assert_eq!(l.pair(u(1), u(2)), (false, true, false));
        assert_eq!(l.pair(u(3), u(4)), (false, false, true));
        assert_eq!(l.pair(u(5), u(6)), (true, false, false), "child of parent");
        assert_eq!(l.pair(u(5), u(7)), (true, false, false), "siblings");
        assert_eq!(l.pair(u(8), u(8)), (true, false, false), "one user");
        assert_eq!(l.pair(u(1), u(3)), (false, false, false));
    }

    #[test]
    fn payload_pairs_both_sides_and_drops_a_fight_with_an_excluded_side() {
        let rows = vec![
            row("2026-12-01T10:00:00Z", 1, 1, 11, Some(2), true, true, "Ann"),
            row(
                "2026-12-01T10:00:00Z",
                1,
                2,
                12,
                Some(1),
                true,
                false,
                "Bob",
            ),
            row(
                "2026-12-01T11:00:00Z",
                2,
                1,
                11,
                Some(99),
                false,
                true,
                "Ann",
            ),
            // Bob vs an excluded test character: only Bob's side survived.
            row("2026-12-01T12:00:00Z", 3, 2, 12, Some(3), true, true, "Bob"),
        ];
        let l = Linkage::from_evidence(vec![ev(11, "device", "h"), ev(12, "device", "h")]);
        let p = fair_play_payload(0, 1, rows, &l);
        assert_eq!(
            p.players,
            vec![
                (Uuid::from_u128(2), "Bob".into()),
                (Uuid::from_u128(1), "Ann".into())
            ]
        );
        assert_eq!(p.matches.len(), 3);
        assert_eq!(p.matches[0][2..6], [1, 0, 1, 1]);
        assert_eq!(p.matches[1][2..6], [0, 1, 1, 0]);
        assert_eq!(p.matches[2][2..6], [1, -1, 0, 1]);
        assert_eq!(p.matches[0][0] - p.matches[0][1], 90);
        assert_eq!(p.pairs, vec![[0, 1, 0, 1, 0]]);
    }

    /// The report goes to community moderators: no identifier the linkage is
    /// computed from may appear in the serialised payload.
    #[test]
    fn the_payload_never_carries_a_device_address_or_user_id() {
        let rows = vec![
            row("2026-12-01T10:00:00Z", 1, 1, 11, Some(2), true, true, "Ann"),
            row(
                "2026-12-01T10:00:00Z",
                1,
                2,
                12,
                Some(1),
                true,
                false,
                "Bob",
            ),
        ];
        let l = Linkage::from_evidence(vec![
            ev(11, "device", "secret-install-hash"),
            ev(12, "device", "secret-install-hash"),
            ev(11, "network", "10.99.0.42"),
            ev(12, "network", "10.99.0.42"),
        ]);
        let json = serde_json::to_string(&fair_play_payload(0, 1, rows, &l)).unwrap();
        assert!(!json.contains("secret-install-hash"));
        assert!(!json.contains("10.99.0.42"));
        assert!(!json.contains(&Uuid::from_u128(11).to_string()));
        assert!(!json.contains(&Uuid::from_u128(12).to_string()));
        assert!(json.contains("\"pairs\":[[0,1,0,1,1]]"));
    }

    #[test]
    fn every_exclusion_is_in_the_query() {
        assert!(
            FAIR_PLAY_MATCHES_SQL
                .contains("dl.child_character_id IN (r.character_id, r.opponent_character_id)")
        );
        assert!(FAIR_PLAY_MATCHES_SQL.contains("FROM arena_ai_copy_users ai WHERE ai.user_id"));
        assert!(FAIR_PLAY_MATCHES_SQL.contains("FROM test_characters tc WHERE tc.alt_uuid"));
    }

    mod db {
        use super::*;
        use diesel_async::{AsyncConnection, AsyncPgConnection};

        async fn fixture() -> Option<AsyncPgConnection> {
            let url = std::env::var("TEST_DATABASE_URL").ok()?;
            let mut conn = AsyncPgConnection::establish(&url)
                .await
                .expect("TEST_DATABASE_URL reachable");
            conn.begin_test_transaction().await.unwrap();
            let schema = format!("t{}", Uuid::new_v4().simple());
            for stmt in [
                format!("CREATE SCHEMA {schema}"),
                format!("SET LOCAL search_path TO {schema}"),
                "CREATE TABLE arena_match_results (id UUID PRIMARY KEY, character_id UUID NOT NULL, \
                 opponent_character_id UUID, game_session_id UUID, win BOOLEAN NOT NULL, \
                 rounds_won INT NOT NULL DEFAULT 0, rounds_lost INT NOT NULL DEFAULT 0, \
                 trophy_delta BIGINT NOT NULL DEFAULT 0, trophies_after BIGINT NOT NULL DEFAULT 0, \
                 recorded_at TIMESTAMPTZ NOT NULL, is_h2h BOOLEAN NOT NULL DEFAULT false, \
                 source_alt_uuid UUID)"
                    .into(),
                "CREATE TABLE arena_matches (ticket_id UUID PRIMARY KEY, user_id UUID NOT NULL, \
                 game_session_id UUID, recorded_at TIMESTAMPTZ NOT NULL, resolved_at TIMESTAMPTZ)"
                    .into(),
                "CREATE TABLE characters (id UUID PRIMARY KEY, user_id UUID NOT NULL, \
                 character JSONB NOT NULL, source_alt_uuid UUID)"
                    .into(),
                "CREATE TABLE character_versions (id UUID PRIMARY KEY, character_id UUID NOT NULL, \
                 source_alt_uuid UUID, character JSONB NOT NULL, saved_at BIGINT NOT NULL)"
                    .into(),
                "CREATE TABLE sessions (user_id UUID NOT NULL, device_id TEXT)".into(),
                "CREATE TABLE device_bindings (device_id TEXT PRIMARY KEY, user_id UUID, source_wg_ip TEXT)"
                    .into(),
                "CREATE TABLE device_binding_moves (device_id TEXT NOT NULL, from_user_id UUID, \
                 to_user_id UUID NOT NULL, source_wg_ip TEXT)"
                    .into(),
            ] {
                diesel::sql_query(stmt).execute(&mut conn).await.unwrap();
            }
            crate::testchar::apply_migration_for_tests(&mut conn).await;
            Some(conn)
        }

        /// Window, pairing time, exclusions and the shared-device answer
        /// against a real Postgres.
        #[tokio::test]
        async fn loads_a_week_with_linkage_and_exclusions() {
            let Some(mut conn) = fixture().await else {
                return;
            };
            let c = |n: u128| Uuid::from_u128(n).to_string();
            let stmts = vec![
                format!(
                    "INSERT INTO characters VALUES ('{}', '{}', '{{\"name\":\"Ann\"}}', NULL), \
                     ('{}', '{}', '{{\"name\":\"Bob\"}}', NULL), \
                     ('{}', '{}', '{{\"name\":\"Ann (AI)\"}}', NULL)",
                    c(1),
                    c(11),
                    c(2),
                    c(12),
                    c(3),
                    c(13)
                ),
                format!(
                    "INSERT INTO arena_ai_copy_users (user_id) VALUES ('{}')",
                    c(13)
                ),
                format!(
                    "INSERT INTO sessions VALUES ('{}', 'same-install'), ('{}', 'same-install')",
                    c(11),
                    c(12)
                ),
                format!(
                    "INSERT INTO arena_matches VALUES ('{}', '{}', '{}', '2026-12-01T09:58:00Z', '2026-12-01T09:58:30Z')",
                    c(0xf1),
                    c(11),
                    c(0xa1)
                ),
                format!(
                    "INSERT INTO arena_match_results (id, character_id, opponent_character_id, game_session_id, win, \
                     rounds_won, rounds_lost, trophy_delta, trophies_after, recorded_at, is_h2h) VALUES \
                     ('{}', '{}', '{}', '{}', true, 2, 0, 40, 1040, '2026-12-01T10:00:00Z', true), \
                     ('{}', '{}', '{}', '{}', false, 0, 2, -15, 985, '2026-12-01T10:00:00Z', true), \
                     ('{}', '{}', '{}', '{}', true, 2, 0, 32, 1072, '2026-12-01T11:00:00Z', false), \
                     ('{}', '{}', '{}', '{}', false, 0, 2, -20, 980, '2026-12-01T11:00:00Z', false), \
                     ('{}', '{}', NULL, NULL, true, 2, 0, 40, 9999, '2026-12-09T00:00:00Z', false)",
                    c(0xe1),
                    c(1),
                    c(2),
                    c(0xa1),
                    c(0xe2),
                    c(2),
                    c(1),
                    c(0xa1),
                    c(0xe3),
                    c(1),
                    c(3),
                    c(0xa2),
                    c(0xe4),
                    c(3),
                    c(1),
                    c(0xa2),
                    c(0xe5),
                    c(1)
                ),
            ];
            for stmt in stmts {
                diesel::sql_query(stmt).execute(&mut conn).await.unwrap();
            }
            let from = at("2026-12-01T00:00:00Z").timestamp();
            let to = at("2026-12-08T00:00:00Z").timestamp();
            let p = load_fair_play(&mut conn, from, to).await.unwrap();
            let names: Vec<_> = p.players.iter().map(|(_, n)| n.as_str()).collect();
            assert_eq!(names, vec!["Bob", "Ann"], "the AI copy is never a player");
            assert_eq!(
                p.matches.len(),
                3,
                "both h2h sides + Ann's AI fight; out-of-window dropped"
            );
            assert_eq!(
                p.matches[0][0] - p.matches[0][1],
                90,
                "paired 90 s before the end"
            );
            assert_eq!(p.matches[2][3], -1, "AI opponent");
            assert_eq!(p.pairs, vec![[0, 1, 0, 1, 0]]);
        }
    }
}
