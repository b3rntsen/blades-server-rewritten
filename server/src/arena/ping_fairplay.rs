//! The server-wide switch for ping fairplay (owner, 2026-12-19).
//!
//! What it switches: [`crate::arena::combat::input_delay`] — in a human-vs-human
//! match the faster player's inputs wait the round-trip difference (capped) so
//! both players get the same reaction window wherever they live. Default ON.
//!
//! A second switch, "AI follows fairplay" (`fairplay_ai`, default ON), makes the
//! AI in a bot match play as a 0 ms player held by the human's RTT (capped),
//! replacing the legacy bot latency compensation. It does nothing while the main
//! switch is off.
//!
//! STORAGE. `arena_server_settings`, keys `fairplay` and `fairplay_ai`. No row = ON.
//!
//! READ once per match, when the matchmaker allocates it
//! ([`crate::arena::match_registry::MatchRegistry::set_fairplay_enabled`]), so the
//! engine stays synchronous. A change applies from the next match. A failed read
//! (no database, the migration not applied yet) is the default: ON.
//!
//! PARAMETERS (owner, 2026-12-20): cap, strength and dead zone
//! ([`input_delay::FairplayTuning`]), keys `fairplay_cap_ms`,
//! `fairplay_strength_pct`, `fairplay_min_gap_ms` in the `value` column. No row =
//! the default; a failed read (the column not migrated yet) = the default.
//!
//! The website's supporter page writes it through the token-gated dev route below.

use actix_web::{
    HttpRequest, get,
    http::StatusCode,
    post,
    web::{self, Json},
};
use chrono::{DateTime, Utc};
use diesel::{
    QueryableByName,
    sql_types::{Bool, Integer, Nullable, Text, Timestamptz},
};
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use crate::{
    ServerGlobal,
    admin::{IMPORT_SERVICE_ID, check_import_token},
    arena::combat::input_delay,
    error::BladeApiError,
};

/// The switch's value when nothing is stored or the read fails.
pub const FAIRPLAY_DEFAULT: bool = true;

const KEY: &str = "fairplay";
const AI_KEY: &str = "fairplay_ai";
const CAP_KEY: &str = "fairplay_cap_ms";
const STRENGTH_KEY: &str = "fairplay_strength_pct";
const MIN_GAP_KEY: &str = "fairplay_min_gap_ms";

const PARAMS_SQL: &str = "SELECT key, value, updated_at, updated_by FROM arena_server_settings \
     WHERE key IN ('fairplay_cap_ms', 'fairplay_strength_pct', 'fairplay_min_gap_ms') \
       AND value IS NOT NULL";

const UPSERT_VALUE_SQL: &str = "\
    INSERT INTO arena_server_settings (key, enabled, value, updated_at, updated_by) \
    VALUES ($1, true, $2, now(), $3) \
    ON CONFLICT (key) \
    DO UPDATE SET value = EXCLUDED.value, updated_at = now(), \
                  updated_by = EXCLUDED.updated_by";

/// One stored parameter row.
#[derive(QueryableByName, Debug, Clone, PartialEq)]
pub struct ParamRow {
    #[diesel(sql_type = Text)]
    pub key: String,
    #[diesel(sql_type = Integer)]
    pub value: i32,
    #[diesel(sql_type = Timestamptz)]
    pub updated_at: DateTime<Utc>,
    #[diesel(sql_type = Nullable<Text>)]
    pub updated_by: Option<String>,
}

/// The stored parameter rows (empty = all defaults).
pub async fn get_params(
    conn: &mut AsyncPgConnection,
) -> Result<Vec<ParamRow>, diesel::result::Error> {
    diesel::sql_query(PARAMS_SQL).load(conn).await
}

/// The tuning the rows describe, each missing parameter at its default.
pub fn tuning_from(
    rows: &[ParamRow],
    default: input_delay::FairplayTuning,
) -> input_delay::FairplayTuning {
    let get = |k: &str| {
        rows.iter()
            .find(|r| r.key == k)
            .map(|r| r.value.max(0) as u64)
    };
    input_delay::FairplayTuning::clamped(
        get(CAP_KEY).unwrap_or(default.cap.as_millis() as u64),
        get(STRENGTH_KEY).unwrap_or(u64::from(default.strength_pct)),
        get(MIN_GAP_KEY).unwrap_or(default.min_gap.as_millis() as u64),
    )
}

async fn set_value(
    conn: &mut AsyncPgConnection,
    key: &str,
    value: i32,
    updated_by: Option<&str>,
) -> Result<(), diesel::result::Error> {
    diesel::sql_query(UPSERT_VALUE_SQL)
        .bind::<Text, _>(key)
        .bind::<Integer, _>(value)
        .bind::<Nullable<Text>, _>(updated_by)
        .execute(conn)
        .await
        .map(|_| ())
}

const GET_SQL: &str =
    "SELECT enabled, updated_at, updated_by FROM arena_server_settings WHERE key = $1";

/// Both switches as one match reads them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FairplaySwitches {
    pub enabled: bool,
    pub ai_enabled: bool,
    pub tuning: input_delay::FairplayTuning,
}

impl Default for FairplaySwitches {
    fn default() -> Self {
        Self {
            enabled: FAIRPLAY_DEFAULT,
            ai_enabled: FAIRPLAY_DEFAULT,
            tuning: input_delay::FairplayTuning::default(),
        }
    }
}

const UPSERT_SQL: &str = "\
    INSERT INTO arena_server_settings (key, enabled, updated_at, updated_by) \
    VALUES ($1, $2, now(), $3) \
    ON CONFLICT (key) \
    DO UPDATE SET enabled = EXCLUDED.enabled, updated_at = now(), \
                  updated_by = EXCLUDED.updated_by";

#[derive(QueryableByName, Debug, Clone, PartialEq)]
pub struct FairplaySetting {
    #[diesel(sql_type = Bool)]
    pub enabled: bool,
    #[diesel(sql_type = Timestamptz)]
    pub updated_at: DateTime<Utc>,
    #[diesel(sql_type = Nullable<Text>)]
    pub updated_by: Option<String>,
}

/// The stored main switch, or `None` when it was never changed (= ON).
pub async fn get_setting(
    conn: &mut AsyncPgConnection,
) -> Result<Option<FairplaySetting>, diesel::result::Error> {
    get_key(conn, KEY).await
}

/// The stored AI switch, or `None` when it was never changed (= ON).
pub async fn get_ai_setting(
    conn: &mut AsyncPgConnection,
) -> Result<Option<FairplaySetting>, diesel::result::Error> {
    get_key(conn, AI_KEY).await
}

async fn get_key(
    conn: &mut AsyncPgConnection,
    key: &str,
) -> Result<Option<FairplaySetting>, diesel::result::Error> {
    let rows: Vec<FairplaySetting> = diesel::sql_query(GET_SQL)
        .bind::<Text, _>(key)
        .load(conn)
        .await?;
    Ok(rows.into_iter().next())
}

pub async fn set_setting(
    conn: &mut AsyncPgConnection,
    enabled: bool,
    updated_by: Option<&str>,
) -> Result<(), diesel::result::Error> {
    set_key(conn, KEY, enabled, updated_by).await
}

pub async fn set_ai_setting(
    conn: &mut AsyncPgConnection,
    enabled: bool,
    updated_by: Option<&str>,
) -> Result<(), diesel::result::Error> {
    set_key(conn, AI_KEY, enabled, updated_by).await
}

async fn set_key(
    conn: &mut AsyncPgConnection,
    key: &str,
    enabled: bool,
    updated_by: Option<&str>,
) -> Result<(), diesel::result::Error> {
    diesel::sql_query(UPSERT_SQL)
        .bind::<Text, _>(key)
        .bind::<Bool, _>(enabled)
        .bind::<Nullable<Text>, _>(updated_by)
        .execute(conn)
        .await
        .map(|_| ())
}

/// Both switches for a match being allocated now. Each is [`FAIRPLAY_DEFAULT`]
/// (on) on any failure — nothing about a match may hang on this read.
pub async fn fairplay_switches(pool: &Option<crate::DbPool>) -> FairplaySwitches {
    let Some(pool) = pool else {
        return FairplaySwitches::default();
    };
    let Ok(mut conn) = pool.get().await else {
        return FairplaySwitches::default();
    };
    let read = |r: Result<Option<FairplaySetting>, diesel::result::Error>, what: &str| match r {
        Ok(row) => row.map_or(FAIRPLAY_DEFAULT, |r| r.enabled),
        Err(e) => {
            log::warn!("fairplay: {what} read failed ({e}) — ON (the default)");
            FAIRPLAY_DEFAULT
        }
    };
    let enabled = read(get_setting(&mut conn).await, "setting");
    let ai_enabled = read(get_ai_setting(&mut conn).await, "AI setting");
    let tuning = match get_params(&mut conn).await {
        Ok(rows) => tuning_from(&rows, input_delay::FairplayTuning::default()),
        Err(e) => {
            log::warn!("fairplay: parameters read failed ({e}) — defaults");
            input_delay::FairplayTuning::default()
        }
    };
    FairplaySwitches {
        enabled,
        ai_enabled,
        tuning,
    }
}

#[derive(Serialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FairplayResponse {
    pub enabled: bool,
    /// AI follows fairplay (bot matches). Has no effect while `enabled` is off.
    pub ai_enabled: bool,
    /// The most one player's inputs are ever held, in ms.
    pub cap_ms: u64,
    /// Share of the RTT gap equalised, 0-100.
    pub strength_pct: u8,
    /// Gaps below this hold nothing, in ms.
    pub min_gap_ms: u64,
    /// The legal ranges, so the website's form need not hard-code them.
    pub cap_max_ms: u64,
    pub min_gap_max_ms: u64,
    /// The most recent change to either switch, and who made it.
    pub updated_at: Option<DateTime<Utc>>,
    pub updated_by: Option<String>,
}

pub fn response(
    row: Option<FairplaySetting>,
    ai_row: Option<FairplaySetting>,
    params: &[ParamRow],
    default: input_delay::FairplayTuning,
) -> FairplayResponse {
    let tuning = tuning_from(params, default);
    let latest = row
        .iter()
        .chain(ai_row.iter())
        .map(|r| (r.updated_at, r.updated_by.clone()))
        .chain(params.iter().map(|p| (p.updated_at, p.updated_by.clone())))
        .max_by_key(|(at, _)| *at);
    FairplayResponse {
        enabled: row.as_ref().map_or(FAIRPLAY_DEFAULT, |r| r.enabled),
        ai_enabled: ai_row.as_ref().map_or(FAIRPLAY_DEFAULT, |r| r.enabled),
        cap_ms: tuning.cap.as_millis() as u64,
        strength_pct: tuning.strength_pct,
        min_gap_ms: tuning.min_gap.as_millis() as u64,
        cap_max_ms: input_delay::FAIRPLAY_CAP_MAX.as_millis() as u64,
        min_gap_max_ms: input_delay::FAIRPLAY_MIN_GAP_MAX.as_millis() as u64,
        updated_at: latest.as_ref().map(|(at, _)| *at),
        updated_by: latest.and_then(|(_, by)| by),
    }
}

async fn read_response(
    conn: &mut AsyncPgConnection,
) -> Result<FairplayResponse, diesel::result::Error> {
    let row = get_setting(conn).await?;
    let ai_row = get_ai_setting(conn).await?;
    // A database without the `value` column yet answers the defaults.
    let params = get_params(conn).await.unwrap_or_default();
    Ok(response(
        row,
        ai_row,
        &params,
        input_delay::FairplayTuning::default(),
    ))
}

/// `GET /…/dev/v1/arena/fairplay` — the switch.
#[get("/blades.bgs.services/api/dev/v1/arena/fairplay")]
pub async fn get_fairplay_route(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
) -> Result<Json<FairplayResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let mut conn =
        app_state.db_pool.get().await.map_err(|_| {
            BladeApiError::new(StatusCode::SERVICE_UNAVAILABLE, IMPORT_SERVICE_ID, 5)
        })?;
    read_response(&mut conn).await.map(Json).map_err(|e| {
        log::warn!("fairplay: read failed: {e}");
        BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 92)
    })
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SetFairplayRequest {
    /// The main switch; omit to leave it as it is.
    #[serde(default)]
    pub enabled: Option<bool>,
    /// The AI switch; omit to leave it as it is. At least one of the two.
    #[serde(default)]
    pub ai_enabled: Option<bool>,
    /// Parameters; each optional. Out of range = 400.
    #[serde(default)]
    pub cap_ms: Option<u64>,
    #[serde(default)]
    pub strength_pct: Option<u64>,
    #[serde(default)]
    pub min_gap_ms: Option<u64>,
    /// Who flipped it (the website's admin name), kept for the record.
    #[serde(default)]
    pub updated_by: Option<String>,
}

/// Longest `updatedBy` stored.
const UPDATED_BY_MAX: usize = 100;

/// `POST /…/dev/v1/arena/fairplay {enabled?, aiEnabled?, updatedBy?}` — flip
/// either switch or both (at least one).
#[post("/blades.bgs.services/api/dev/v1/arena/fairplay")]
pub async fn set_fairplay_route(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    body: web::Json<SetFairplayRequest>,
) -> Result<Json<FairplayResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let body = body.into_inner();
    if !body.names_a_change() || !body.in_range() {
        return Err(BladeApiError::new(
            StatusCode::BAD_REQUEST,
            IMPORT_SERVICE_ID,
            91,
        ));
    }
    let updated_by: Option<String> = body
        .updated_by
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(UPDATED_BY_MAX).collect());
    let mut conn =
        app_state.db_pool.get().await.map_err(|_| {
            BladeApiError::new(StatusCode::SERVICE_UNAVAILABLE, IMPORT_SERVICE_ID, 5)
        })?;
    let fail = |e: diesel::result::Error| {
        log::warn!("fairplay: write failed: {e}");
        BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 92)
    };
    let who = updated_by.as_deref().unwrap_or("(unnamed)");
    if let Some(enabled) = body.enabled {
        set_setting(&mut conn, enabled, updated_by.as_deref())
            .await
            .map_err(fail)?;
        log::info!(
            "fairplay: switched {} by {who} — applies from the next match",
            if enabled { "ON" } else { "OFF" },
        );
    }
    if let Some(enabled) = body.ai_enabled {
        set_ai_setting(&mut conn, enabled, updated_by.as_deref())
            .await
            .map_err(fail)?;
        log::info!(
            "fairplay: AI follows fairplay switched {} by {who} — applies from the next match",
            if enabled { "ON" } else { "OFF" },
        );
    }
    for (key, value) in [
        (CAP_KEY, body.cap_ms),
        (STRENGTH_KEY, body.strength_pct),
        (MIN_GAP_KEY, body.min_gap_ms),
    ] {
        if let Some(v) = value {
            set_value(&mut conn, key, v as i32, updated_by.as_deref())
                .await
                .map_err(fail)?;
            log::info!("fairplay: {key} set to {v} by {who} — applies from the next match");
        }
    }
    read_response(&mut conn).await.map(Json).map_err(fail)
}

impl SetFairplayRequest {
    /// At least one switch or parameter.
    pub fn names_a_change(&self) -> bool {
        self.enabled.is_some()
            || self.ai_enabled.is_some()
            || self.cap_ms.is_some()
            || self.strength_pct.is_some()
            || self.min_gap_ms.is_some()
    }

    /// Every parameter given is inside its legal range.
    pub fn in_range(&self) -> bool {
        self.cap_ms
            .is_none_or(|v| v <= input_delay::FAIRPLAY_CAP_MAX.as_millis() as u64)
            && self.strength_pct.is_none_or(|v| v <= 100)
            && self
                .min_gap_ms
                .is_none_or(|v| v <= input_delay::FAIRPLAY_MIN_GAP_MAX.as_millis() as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use diesel_async::{AsyncConnection, SimpleAsyncConnection};
    use std::time::Duration;

    async fn fixture() -> Option<AsyncPgConnection> {
        let url = std::env::var("TEST_DATABASE_URL").ok()?;
        let mut conn = AsyncPgConnection::establish(&url)
            .await
            .expect("TEST_DATABASE_URL is set but unreachable");
        conn.begin_test_transaction()
            .await
            .expect("could not open a test transaction");
        let schema = format!("t{}", uuid::Uuid::new_v4().simple());
        conn.batch_execute(&format!(
            "CREATE SCHEMA {schema}; SET LOCAL search_path TO {schema};"
        ))
        .await
        .unwrap();
        conn.batch_execute(include_str!(
            "../../../migrations/2026-12-19-000000-0000_arena_ping_fairplay/up.sql"
        ))
        .await
        .unwrap();
        conn.batch_execute(include_str!(
            "../../../migrations/2026-12-20-000000-0000_arena_fairplay_parameters/up.sql"
        ))
        .await
        .unwrap();
        Some(conn)
    }

    #[tokio::test]
    async fn no_database_means_fairplay_on() {
        assert_eq!(
            fairplay_switches(&None).await,
            FairplaySwitches {
                enabled: true,
                ai_enabled: true,
                tuning: input_delay::FairplayTuning::default(),
            }
        );
    }

    /// A pool whose server does not exist: the read fails, and the match gets the
    /// default (on) instead of an error.
    #[tokio::test]
    async fn an_unreachable_database_means_fairplay_on() {
        use diesel_async::pooled_connection::AsyncDieselConnectionManager;
        let mgr = AsyncDieselConnectionManager::<AsyncPgConnection>::new(
            "postgres://nobody:nothing@127.0.0.1:1/none",
        );
        let pool = bb8::Pool::builder()
            .connection_timeout(Duration::from_millis(300))
            .build_unchecked(mgr);
        let start = std::time::Instant::now();
        assert_eq!(
            fairplay_switches(&Some(pool.into())).await,
            FairplaySwitches::default()
        );
        assert!(FairplaySwitches::default().enabled && FairplaySwitches::default().ai_enabled);
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn no_row_answers_on_with_no_author() {
        assert_eq!(
            serde_json::to_value(response(
                None,
                None,
                &[],
                input_delay::FairplayTuning::with_cap(Duration::from_millis(150))
            ))
            .unwrap(),
            serde_json::json!({ "enabled": true, "aiEnabled": true, "capMs": 150, "strengthPct": 100, "minGapMs": 0, "capMaxMs": 400, "minGapMaxMs": 200, "updatedAt": null, "updatedBy": null })
        );
    }

    #[test]
    fn a_write_takes_either_switch_and_the_old_body_still_parses() {
        // The first website's body: `enabled` + author.
        let r: SetFairplayRequest =
            serde_json::from_value(serde_json::json!({ "enabled": false, "updatedBy": "nik" }))
                .unwrap();
        assert_eq!((r.enabled, r.ai_enabled), (Some(false), None));
        assert_eq!(r.updated_by.as_deref(), Some("nik"));
        let r: SetFairplayRequest =
            serde_json::from_value(serde_json::json!({ "aiEnabled": false })).unwrap();
        assert_eq!((r.enabled, r.ai_enabled), (None, Some(false)));
        // `{}` parses; the route refuses it with 400 (neither switch named).
        let r: SetFairplayRequest = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!((r.enabled, r.ai_enabled), (None, None));
        assert!(
            serde_json::from_value::<SetFairplayRequest>(serde_json::json!({ "enabled": "no" }))
                .is_err()
        );
    }

    #[test]
    fn the_answer_carries_both_switches_and_the_latest_change() {
        let t0: DateTime<Utc> = "2026-12-19T10:00:00Z".parse().unwrap();
        let t1: DateTime<Utc> = "2026-12-19T11:00:00Z".parse().unwrap();
        let main = FairplaySetting {
            enabled: true,
            updated_at: t0,
            updated_by: Some("a".into()),
        };
        let ai = FairplaySetting {
            enabled: false,
            updated_at: t1,
            updated_by: Some("b".into()),
        };
        let r = response(
            Some(main),
            Some(ai),
            &[],
            input_delay::FairplayTuning::with_cap(Duration::from_millis(150)),
        );
        assert!(r.enabled && !r.ai_enabled);
        assert_eq!(
            (r.updated_at, r.updated_by.as_deref()),
            (Some(t1), Some("b"))
        );
    }

    #[tokio::test]
    async fn the_setting_round_trips() {
        let Some(mut c) = fixture().await else {
            eprintln!("SKIP: TEST_DATABASE_URL unset — fairplay DB test NOT verified");
            return;
        };
        assert_eq!(get_setting(&mut c).await.unwrap(), None);
        set_setting(&mut c, false, Some("admin")).await.unwrap();
        let row = get_setting(&mut c).await.unwrap().unwrap();
        assert!(!row.enabled);
        assert_eq!(row.updated_by.as_deref(), Some("admin"));
        set_setting(&mut c, true, None).await.unwrap();
        assert!(get_setting(&mut c).await.unwrap().unwrap().enabled);
        // The AI switch is its own row: never set = none, and writing it leaves
        // the main switch alone.
        assert_eq!(get_ai_setting(&mut c).await.unwrap(), None);
        set_ai_setting(&mut c, false, Some("admin")).await.unwrap();
        assert!(!get_ai_setting(&mut c).await.unwrap().unwrap().enabled);
        assert!(get_setting(&mut c).await.unwrap().unwrap().enabled);
        let r = read_response(&mut c).await.unwrap();
        assert!(r.enabled && !r.ai_enabled);
    }

    fn row(key: &str, value: i32) -> ParamRow {
        ParamRow {
            key: key.into(),
            value,
            updated_at: "2026-12-20T10:00:00Z".parse().unwrap(),
            updated_by: Some("supporter".into()),
        }
    }

    #[test]
    fn stored_parameters_override_only_what_they_name() {
        let d = input_delay::FairplayTuning::with_cap(Duration::from_millis(150));
        assert_eq!(tuning_from(&[], d), d);
        let t = tuning_from(&[row(STRENGTH_KEY, 60), row(MIN_GAP_KEY, 20)], d);
        assert_eq!(t.cap, Duration::from_millis(150));
        assert_eq!((t.strength_pct, t.min_gap), (60, Duration::from_millis(20)));
        // A hand-edited out-of-range value is clamped, never trusted.
        let t = tuning_from(&[row(CAP_KEY, 5_000), row(STRENGTH_KEY, -3)], d);
        assert_eq!((t.cap, t.strength_pct), (input_delay::FAIRPLAY_CAP_MAX, 0));
    }

    #[test]
    fn a_parameter_change_is_the_latest_change() {
        let d = input_delay::FairplayTuning::with_cap(Duration::from_millis(150));
        let main = FairplaySetting {
            enabled: true,
            updated_at: "2026-12-19T10:00:00Z".parse().unwrap(),
            updated_by: Some("owner".into()),
        };
        let r = response(Some(main), None, &[row(CAP_KEY, 100)], d);
        assert_eq!(
            (r.cap_ms, r.updated_by.as_deref()),
            (100, Some("supporter"))
        );
    }

    #[test]
    fn a_parameter_alone_is_a_change_and_out_of_range_is_refused() {
        let r: SetFairplayRequest =
            serde_json::from_value(serde_json::json!({ "capMs": 120 })).unwrap();
        assert!(r.names_a_change() && r.in_range());
        for bad in [
            serde_json::json!({ "capMs": 401 }),
            serde_json::json!({ "strengthPct": 101 }),
            serde_json::json!({ "minGapMs": 201 }),
        ] {
            let r: SetFairplayRequest = serde_json::from_value(bad).unwrap();
            assert!(!r.in_range());
        }
        assert!(
            serde_json::from_value::<SetFairplayRequest>(serde_json::json!({ "capMs": -1 }))
                .is_err()
        );
    }

    #[tokio::test]
    async fn parameters_round_trip_through_the_database() {
        let Some(mut c) = fixture().await else { return };
        set_value(&mut c, STRENGTH_KEY, 70, Some("s"))
            .await
            .unwrap();
        set_value(&mut c, STRENGTH_KEY, 80, Some("s"))
            .await
            .unwrap();
        let r = read_response(&mut c).await.unwrap();
        assert_eq!(r.strength_pct, 80);
        // The switches still read as before.
        assert!(r.enabled && r.ai_enabled);
    }
}
