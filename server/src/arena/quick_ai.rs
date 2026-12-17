//! Per-account "AI opponent after a short wait" (tracker #783, HauDrauf-approved
//! on #827, 2026-12-11).
//!
//! > Dagmar: "I'd rather just fight AI than wait more than a minute."
//!
//! With it ON, a ticket that has not been paired with a real player within
//! [`QUICK_AI_SECS`] gets an AI opponent, whatever the ordinary fallback would
//! have done: the humans-first hold (60–600 s), the busy tier (230 s), the recent
//! tier (30 s) and the randomised bot delay (#496, up to 35 s) are all cut to that
//! cap. Nothing is made LONGER: if the ordinary deadline is already earlier (a
//! lone player's 4 s), that one applies.
//!
//! A HUMAN STILL COMES FIRST. The cap only moves the deadline; what happens at the
//! deadline is unchanged. Last call ([`crate::arena::matchmaker`]) looks at the
//! queue first and pairs with any human standing in it, so two players queued
//! together (opted in or not) meet each other rather than two bots. A compatible
//! pair is still made the moment the second ticket arrives.
//!
//! WHAT IT DOES NOT OVERRIDE. The alt's "Fight AI" switch
//! ([`crate::arena::fight_ai`]) off, or an open arena event window (#526), still
//! mean no AI at all: those are refusals, this is a wait. The AI itself is the
//! ordinary one — a copy of a real character, named "(AI)", priced at the
//! player's own cups — because it is minted by the same `resolve` path.
//!
//! STORAGE. `arena_quick_ai_opponent (user_id)`: per ACCOUNT, like Guffaw, since
//! how long a person is willing to wait does not change with the alt they play.
//! Its own table so that writing it never creates an `arena_account_preferences`
//! row (a row there means "has chosen about Guffaw", #773). No row = OFF.
//!
//! READ once at enqueue, like Fight AI, so the matchmaker actor never waits on the
//! database. A change applies from the next search.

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
use std::{collections::HashMap, sync::Arc, time::Duration};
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

/// The ticket's cap for a player queueing now: `Some(15 s)` when they opted in,
/// `None` (matchmaking exactly as before) otherwise.
pub fn cap_for(enabled: bool) -> Option<Duration> {
    enabled.then(|| Duration::from_secs(QUICK_AI_SECS))
}

/// Read once at enqueue. `None` (OFF, today's matchmaking) on ANY failure — no
/// database, a missing table on a box whose migration has not run. Losing the
/// switch degrades to the ordinary wait; nothing is ever made longer.
pub async fn quick_ai_cap(pool: &crate::DbPool, user_id: Uuid) -> Option<Duration> {
    let Ok(mut conn) = pool.get().await else {
        return None;
    };
    match get_quick_ai(&mut conn, user_id).await {
        Ok(enabled) => cap_for(enabled),
        Err(e) => {
            log::warn!("quick-ai: lookup for user {user_id} failed ({e}) — ordinary wait");
            None
        }
    }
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
    fn the_cap_is_fifteen_seconds_and_only_for_the_opted_in() {
        assert_eq!(QUICK_AI_SECS, 15, "the wait HauDrauf approved on #827");
        assert_eq!(cap_for(true), Some(Duration::from_secs(15)));
        assert_eq!(cap_for(false), None);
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
