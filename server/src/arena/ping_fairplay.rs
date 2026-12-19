//! The server-wide switch for ping fairplay (owner, 2026-12-19).
//!
//! What it switches: [`crate::arena::combat::input_delay`] — in a human-vs-human
//! match the faster player's inputs wait the round-trip difference (capped) so
//! both players get the same reaction window wherever they live. Default ON.
//!
//! STORAGE. `arena_server_settings (key = 'fairplay')`. No row = ON.
//!
//! READ once per match, when the matchmaker allocates it
//! ([`crate::arena::match_registry::MatchRegistry::set_fairplay_enabled`]), so the
//! engine stays synchronous. A change applies from the next match. A failed read
//! (no database, the migration not applied yet) is the default: ON.
//!
//! The website's admin page writes it through the token-gated dev route below.

use actix_web::{
    HttpRequest, get,
    http::StatusCode,
    post,
    web::{self, Json},
};
use chrono::{DateTime, Utc};
use diesel::{
    QueryableByName,
    sql_types::{Bool, Nullable, Text, Timestamptz},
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

const GET_SQL: &str =
    "SELECT enabled, updated_at, updated_by FROM arena_server_settings WHERE key = $1";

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

/// The stored setting, or `None` when it was never changed (= ON).
pub async fn get_setting(
    conn: &mut AsyncPgConnection,
) -> Result<Option<FairplaySetting>, diesel::result::Error> {
    let rows: Vec<FairplaySetting> = diesel::sql_query(GET_SQL)
        .bind::<Text, _>(KEY)
        .load(conn)
        .await?;
    Ok(rows.into_iter().next())
}

pub async fn set_setting(
    conn: &mut AsyncPgConnection,
    enabled: bool,
    updated_by: Option<&str>,
) -> Result<(), diesel::result::Error> {
    diesel::sql_query(UPSERT_SQL)
        .bind::<Text, _>(KEY)
        .bind::<Bool, _>(enabled)
        .bind::<Nullable<Text>, _>(updated_by)
        .execute(conn)
        .await
        .map(|_| ())
}

/// Is fairplay on for a match being allocated now? [`FAIRPLAY_DEFAULT`] (on) on
/// any failure — nothing about a match may hang on this read.
pub async fn fairplay_enabled(pool: &Option<crate::DbPool>) -> bool {
    let Some(pool) = pool else {
        return FAIRPLAY_DEFAULT;
    };
    let Ok(mut conn) = pool.get().await else {
        return FAIRPLAY_DEFAULT;
    };
    match get_setting(&mut conn).await {
        Ok(row) => row.map_or(FAIRPLAY_DEFAULT, |r| r.enabled),
        Err(e) => {
            log::warn!("fairplay: setting read failed ({e}) — fairplay ON (the default)");
            FAIRPLAY_DEFAULT
        }
    }
}

#[derive(Serialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FairplayResponse {
    pub enabled: bool,
    /// The most one player's inputs are ever held, in ms.
    pub cap_ms: u64,
    pub updated_at: Option<DateTime<Utc>>,
    pub updated_by: Option<String>,
}

pub fn response(row: Option<FairplaySetting>, cap: std::time::Duration) -> FairplayResponse {
    let cap_ms = cap.as_millis() as u64;
    match row {
        Some(r) => FairplayResponse {
            enabled: r.enabled,
            cap_ms,
            updated_at: Some(r.updated_at),
            updated_by: r.updated_by,
        },
        None => FairplayResponse {
            enabled: FAIRPLAY_DEFAULT,
            cap_ms,
            updated_at: None,
            updated_by: None,
        },
    }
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
    get_setting(&mut conn)
        .await
        .map(|row| Json(response(row, input_delay::cap())))
        .map_err(|e| {
            log::warn!("fairplay: read failed: {e}");
            BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 92)
        })
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SetFairplayRequest {
    pub enabled: bool,
    /// Who flipped it (the website's admin name), kept for the record.
    #[serde(default)]
    pub updated_by: Option<String>,
}

/// Longest `updatedBy` stored.
const UPDATED_BY_MAX: usize = 100;

/// `POST /…/dev/v1/arena/fairplay {enabled, updatedBy?}` — flip the switch.
#[post("/blades.bgs.services/api/dev/v1/arena/fairplay")]
pub async fn set_fairplay_route(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    body: web::Json<SetFairplayRequest>,
) -> Result<Json<FairplayResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let body = body.into_inner();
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
    set_setting(&mut conn, body.enabled, updated_by.as_deref())
        .await
        .map_err(fail)?;
    log::info!(
        "fairplay: switched {} by {} — applies from the next match",
        if body.enabled { "ON" } else { "OFF" },
        updated_by.as_deref().unwrap_or("(unnamed)")
    );
    get_setting(&mut conn)
        .await
        .map(|row| Json(response(row, input_delay::cap())))
        .map_err(fail)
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
        Some(conn)
    }

    #[tokio::test]
    async fn no_database_means_fairplay_on() {
        assert!(fairplay_enabled(&None).await);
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
        assert!(fairplay_enabled(&Some(pool)).await);
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn no_row_answers_on_with_no_author() {
        assert_eq!(
            serde_json::to_value(response(None, Duration::from_millis(150))).unwrap(),
            serde_json::json!({ "enabled": true, "capMs": 150, "updatedAt": null, "updatedBy": null })
        );
    }

    #[test]
    fn a_write_needs_enabled_and_takes_an_optional_author() {
        let r: SetFairplayRequest =
            serde_json::from_value(serde_json::json!({ "enabled": false, "updatedBy": "nik" }))
                .unwrap();
        assert!(!r.enabled);
        assert_eq!(r.updated_by.as_deref(), Some("nik"));
        assert!(serde_json::from_value::<SetFairplayRequest>(serde_json::json!({})).is_err());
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
    }
}
