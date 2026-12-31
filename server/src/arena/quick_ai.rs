//! Per-account "AI opponent after a short wait" (tracker #783, HauDrauf-approved
//! on #827, 2026-12-11) — **RETIRED by the one-wait rule (#887)**.
//!
//! Matchmaking no longer reads this switch: every player now waits at most
//! [`ArenaConfig::human_wait_max_secs`](crate::arena::config::ArenaConfig) (60 s) for
//! a human, then gets the AI, so a per-account shortcut has nothing left to cut.
//! Players who want humans only keep using "Fight AI: off"
//! ([`crate::arena::fight_ai`]).
//!
//! What is left, on purpose, so the retirement is non-breaking:
//!
//! - STORAGE. `arena_quick_ai_opponent (user_id)` stays as it is — no migration,
//!   nothing dropped. Stored choices are kept but ignored.
//! - ROUTES. `GET`/`POST …/dev/v1/arena/quick-ai` still answer, so a website that
//!   still shows the old toggle keeps working while the two deploys land in either
//!   order. They can be deleted once the website no longer calls them.

use actix_web::{
    HttpRequest, get,
    http::StatusCode,
    post,
    web::{self, Json},
};
use diesel::{
    QueryableByName,
    sql_types::{Bool, Uuid as SqlUuid},
};
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, sync::Arc};
use uuid::Uuid;

use crate::{
    ServerGlobal,
    admin::{IMPORT_SERVICE_ID, check_import_token},
    error::BladeApiError,
};

/// The approved wait (#827: "within ~15 seconds"). A constant rather than an env
/// var: it is the rule HauDrauf approved, and an env var would also need the root
/// compose and env copies on the box changed before it did anything.
pub const QUICK_AI_SECS: u64 = 15;

const GET_SQL: &str = "SELECT enabled FROM arena_quick_ai_opponent WHERE user_id = $1";

const UPSERT_SQL: &str = "\
    INSERT INTO arena_quick_ai_opponent (user_id, enabled, updated_at) \
    VALUES ($1, $2, now()) \
    ON CONFLICT (user_id) \
    DO UPDATE SET enabled = EXCLUDED.enabled, updated_at = now()";

#[derive(QueryableByName)]
struct Row {
    #[diesel(sql_type = Bool)]
    enabled: bool,
}

/// Whether `user_id` has the switch on (`false` when no row).
pub async fn get_quick_ai(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
) -> Result<bool, diesel::result::Error> {
    let rows: Vec<Row> = diesel::sql_query(GET_SQL)
        .bind::<SqlUuid, _>(user_id)
        .load(conn)
        .await?;
    Ok(rows.into_iter().next().is_some_and(|r| r.enabled))
}

/// Store `user_id`'s choice.
pub async fn set_quick_ai(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
    enabled: bool,
) -> Result<(), diesel::result::Error> {
    diesel::sql_query(UPSERT_SQL)
        .bind::<SqlUuid, _>(user_id)
        .bind::<Bool, _>(enabled)
        .execute(conn)
        .await
        .map(|_| ())
}

#[derive(Serialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct QuickAiResponse {
    /// The switch.
    pub quick_ai: bool,
    /// How long an opted-in player waits for a human before the AI, so the
    /// website does not hard-code the number.
    pub wait_secs: u64,
}

fn response(enabled: bool) -> QuickAiResponse {
    QuickAiResponse {
        quick_ai: enabled,
        wait_secs: QUICK_AI_SECS,
    }
}

/// `GET /…/dev/v1/arena/quick-ai?userId=` — this account's setting.
#[get("/blades.bgs.services/api/dev/v1/arena/quick-ai")]
pub async fn get_quick_ai_route(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    query: web::Query<HashMap<String, String>>,
) -> Result<Json<QuickAiResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let user_id = query
        .get("userId")
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(|| BladeApiError::new(StatusCode::BAD_REQUEST, IMPORT_SERVICE_ID, 91))?;
    let mut conn =
        app_state.db_pool.get().await.map_err(|_| {
            BladeApiError::new(StatusCode::SERVICE_UNAVAILABLE, IMPORT_SERVICE_ID, 5)
        })?;
    get_quick_ai(&mut conn, user_id)
        .await
        .map(|enabled| Json(response(enabled)))
        .map_err(|e| {
            log::warn!("quick-ai: read for user {user_id} failed: {e}");
            BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 92)
        })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetQuickAiRequest {
    pub user_id: Uuid,
    pub quick_ai: bool,
}

/// `POST /…/dev/v1/arena/quick-ai {userId, quickAi}` — scoped to `userId`.
#[post("/blades.bgs.services/api/dev/v1/arena/quick-ai")]
pub async fn set_quick_ai_route(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    body: web::Json<SetQuickAiRequest>,
) -> Result<Json<QuickAiResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let body = body.into_inner();
    let mut conn =
        app_state.db_pool.get().await.map_err(|_| {
            BladeApiError::new(StatusCode::SERVICE_UNAVAILABLE, IMPORT_SERVICE_ID, 5)
        })?;
    let fail = |e: diesel::result::Error| {
        log::warn!("quick-ai: write for user {} failed: {e}", body.user_id);
        BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 92)
    };
    set_quick_ai(&mut conn, body.user_id, body.quick_ai)
        .await
        .map_err(fail)?;
    log::info!(
        "quick-ai: user {} — AI opponent after {QUICK_AI_SECS} s {}",
        body.user_id,
        if body.quick_ai { "on" } else { "off" }
    );
    get_quick_ai(&mut conn, body.user_id)
        .await
        .map(|enabled| Json(response(enabled)))
        .map_err(fail)
}

#[cfg(test)]
mod tests {
    use super::*;
    use diesel_async::{AsyncConnection, SimpleAsyncConnection};

    async fn fixture() -> Option<AsyncPgConnection> {
        let url = std::env::var("TEST_DATABASE_URL").ok()?;
        let mut conn = AsyncPgConnection::establish(&url)
            .await
            .expect("TEST_DATABASE_URL is set but unreachable");
        conn.begin_test_transaction()
            .await
            .expect("could not open a test transaction");
        let schema = format!("t{}", Uuid::new_v4().simple());
        conn.batch_execute(&format!(
            "CREATE SCHEMA {schema}; SET LOCAL search_path TO {schema};"
        ))
        .await
        .unwrap();
        conn.batch_execute(include_str!(
            "../../../migrations/2026-12-11-000783-0000_arena_quick_ai_opponent/up.sql"
        ))
        .await
        .unwrap();
        Some(conn)
    }

    /// No row = OFF; the choice round-trips, can be undone, and is per account.
    #[tokio::test]
    async fn quick_ai_defaults_off_round_trips_and_is_per_account() {
        let Some(mut c) = fixture().await else {
            eprintln!("SKIP: TEST_DATABASE_URL unset — quick-ai DB test NOT verified");
            return;
        };
        let (me, other) = (Uuid::new_v4(), Uuid::new_v4());
        assert!(!get_quick_ai(&mut c, me).await.unwrap(), "default = off");
        set_quick_ai(&mut c, me, true).await.unwrap();
        assert!(get_quick_ai(&mut c, me).await.unwrap());
        assert!(!get_quick_ai(&mut c, other).await.unwrap());
        set_quick_ai(&mut c, me, false).await.unwrap();
        assert!(!get_quick_ai(&mut c, me).await.unwrap());
    }

    #[test]
    fn the_answer_carries_the_switch_and_the_wait() {
        assert_eq!(
            serde_json::to_value(response(true)).unwrap(),
            serde_json::json!({ "quickAi": true, "waitSecs": 15 })
        );
        assert_eq!(
            serde_json::to_value(response(false)).unwrap(),
            serde_json::json!({ "quickAi": false, "waitSecs": 15 })
        );
    }

    #[test]
    fn a_write_needs_the_switch() {
        let user = Uuid::new_v4();
        assert!(
            serde_json::from_value::<SetQuickAiRequest>(serde_json::json!({ "userId": user }))
                .is_err()
        );
        let r: SetQuickAiRequest =
            serde_json::from_value(serde_json::json!({ "userId": user, "quickAi": true })).unwrap();
        assert!(r.quick_ai);
    }
}
