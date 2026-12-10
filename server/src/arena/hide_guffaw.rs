//! Per-account "hide the Guffaw emote" preference (HauDrauf, tracker #678).
//!
//! > "if I don't want to see it, it doesn't reach me"
//!
//! With it on, the arena does not relay an OPPONENT's Guffaw (the op72 `PlayEmote`
//! relay) to this account's client. The emoter still gets their own echo and
//! every other viewer still sees it; other emotes are untouched. It replaces the
//! global ban of #638 ([`crate::global_shop::DISABLE_GUFFAW_EMOTE_638`], kept as
//! a kill switch) with a choice each viewer makes for themselves.
//!
//! STORAGE. `arena_account_preferences (user_id)`. Per account, not per alt like
//! [`crate::arena::fight_ai`]: what a player is willing to watch does not change
//! with the alt they are playing. No row = Guffaw HIDDEN: HauDrauf asked (#678,
//! 2026-12-01) that the box be ticked for everyone, so a player must choose to
//! see it. An explicit `false` row (the player unticked it) shows it.
//!
//! ON = NOT hidden. Since #678/#701 (both kept by HauDrauf's #773 wording) Guffaw
//! travels between two players only when BOTH have it on: the arena relays it only
//! if neither side hides it ([`crate::arena::combat::engine`], op72). A player
//! with it off neither sees an opponent's Guffaw nor sends their own to anyone,
//! and does not see their own either ("aus ist dann ganz aus", HauDrauf, #678).
//!
//! CHOSEN = a row exists (#773). The website asks every signed-in player who has
//! not chosen yet, in a modal that only the two answers close. The 2 accounts that
//! had ticked "hide" and the 11 that had unticked it (production, 2026-12-05)
//! already made a choice and are not asked again. This table holds nothing but
//! this choice; a future column must not create rows on its own, or it would
//! answer the question for the player.
//!
//! READ once per match, when the matchmaker allocates it
//! ([`crate::arena::match_registry::MatchRegistry::set_slot_hides_guffaw`]), so
//! the engine stays synchronous. A change made mid-match applies from the next one.
//!
//! The website writes it through the token-gated dev route below, always for the
//! signed-in player's own arena account.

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

const GET_SQL: &str = "SELECT hide_guffaw FROM arena_account_preferences WHERE user_id = $1";

const UPSERT_SQL: &str = "\
    INSERT INTO arena_account_preferences (user_id, hide_guffaw, updated_at) \
    VALUES ($1, $2, now()) \
    ON CONFLICT (user_id) \
    DO UPDATE SET hide_guffaw = EXCLUDED.hide_guffaw, updated_at = now()";

#[derive(QueryableByName)]
struct Row {
    #[diesel(sql_type = Bool)]
    hide_guffaw: bool,
}

/// `user_id`'s stored choice: `Some(hide)`, or `None` if they never chose (#773).
pub async fn get_guffaw_choice(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
) -> Result<Option<bool>, diesel::result::Error> {
    let rows: Vec<Row> = diesel::sql_query(GET_SQL)
        .bind::<SqlUuid, _>(user_id)
        .load(conn)
        .await?;
    Ok(rows.into_iter().next().map(|r| r.hide_guffaw))
}

/// Whether `user_id` has Guffaw hidden (`true` when no row: hidden by default).
pub async fn get_hide_guffaw(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
) -> Result<bool, diesel::result::Error> {
    Ok(get_guffaw_choice(conn, user_id).await?.unwrap_or(true))
}

/// Store `user_id`'s choice.
pub async fn set_hide_guffaw(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
    hide_guffaw: bool,
) -> Result<(), diesel::result::Error> {
    diesel::sql_query(UPSERT_SQL)
        .bind::<SqlUuid, _>(user_id)
        .bind::<Bool, _>(hide_guffaw)
        .execute(conn)
        .await
        .map(|_| ())
}

/// Does the player in a match being allocated now want Guffaw hidden?
///
/// `true` (hide it, the default) on ANY failure: no database, a missing table on a
/// box whose migration has not run. A failed lookup degrades to the default;
/// nothing about a match depends on it.
pub async fn hides_guffaw(pool: &Option<crate::DbPool>, user_id: Uuid) -> bool {
    let Some(pool) = pool else { return true };
    let Ok(mut conn) = pool.get().await else {
        return true;
    };
    match get_hide_guffaw(&mut conn, user_id).await {
        Ok(hide) => hide,
        Err(e) => {
            log::warn!(
                "hide-guffaw: lookup for user {user_id} failed ({e}) — hiding Guffaw (the default)"
            );
            true
        }
    }
}

#[derive(Serialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HideGuffawResponse {
    /// Kept for a website that predates #773: the inverse of `guffaw_on`.
    pub hide_guffaw: bool,
    /// The player's switch, "Guffaw in my arena fights" (#773). Off when not chosen.
    pub guffaw_on: bool,
    /// Whether the player has ever chosen (#773); `false` makes the website ask.
    pub chosen: bool,
}

/// The answer for a stored choice (`Some(hide)`) or none (`None`, Guffaw off).
pub fn choice_response(choice: Option<bool>) -> HideGuffawResponse {
    let hide_guffaw = choice.unwrap_or(true);
    HideGuffawResponse {
        hide_guffaw,
        guffaw_on: !hide_guffaw,
        chosen: choice.is_some(),
    }
}

/// `GET /…/dev/v1/arena/hide-guffaw?userId=` — this account's setting.
#[get("/blades.bgs.services/api/dev/v1/arena/hide-guffaw")]
pub async fn get_hide_guffaw_route(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    query: web::Query<HashMap<String, String>>,
) -> Result<Json<HideGuffawResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let user_id = query
        .get("userId")
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(|| BladeApiError::new(StatusCode::BAD_REQUEST, IMPORT_SERVICE_ID, 91))?;
    let mut conn =
        app_state.db_pool.get().await.map_err(|_| {
            BladeApiError::new(StatusCode::SERVICE_UNAVAILABLE, IMPORT_SERVICE_ID, 5)
        })?;
    get_guffaw_choice(&mut conn, user_id)
        .await
        .map(|choice| Json(choice_response(choice)))
        .map_err(|e| {
            log::warn!("hide-guffaw: read for user {user_id} failed: {e}");
            BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 92)
        })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetHideGuffawRequest {
    pub user_id: Uuid,
    /// The #773 website's key: the switch itself.
    #[serde(default)]
    pub guffaw_on: Option<bool>,
    /// The #678 website's key, still accepted: the inverse.
    #[serde(default)]
    pub hide_guffaw: Option<bool>,
}

impl SetHideGuffawRequest {
    /// Whether to hide Guffaw, from either key; `None` if neither is given or the
    /// two disagree.
    pub fn hide(&self) -> Option<bool> {
        match (self.guffaw_on.map(|on| !on), self.hide_guffaw) {
            (Some(a), Some(b)) if a != b => None,
            (a, b) => a.or(b),
        }
    }
}

/// `POST /…/dev/v1/arena/hide-guffaw {userId, guffawOn | hideGuffaw}` — scoped to
/// `userId`.
#[post("/blades.bgs.services/api/dev/v1/arena/hide-guffaw")]
pub async fn set_hide_guffaw_route(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    body: web::Json<SetHideGuffawRequest>,
) -> Result<Json<HideGuffawResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let body = body.into_inner();
    let hide = body
        .hide()
        .ok_or_else(|| BladeApiError::new(StatusCode::BAD_REQUEST, IMPORT_SERVICE_ID, 91))?;
    let mut conn =
        app_state.db_pool.get().await.map_err(|_| {
            BladeApiError::new(StatusCode::SERVICE_UNAVAILABLE, IMPORT_SERVICE_ID, 5)
        })?;
    let fail = |e: diesel::result::Error| {
        log::warn!("hide-guffaw: write for user {} failed: {e}", body.user_id);
        BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 92)
    };
    set_hide_guffaw(&mut conn, body.user_id, hide)
        .await
        .map_err(fail)?;
    log::info!(
        "hide-guffaw: user {} — Guffaw {}",
        body.user_id,
        if hide { "off" } else { "on" }
    );
    get_guffaw_choice(&mut conn, body.user_id)
        .await
        .map(|choice| Json(choice_response(choice)))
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
            "../../../migrations/2026-11-30-000000-0000_arena_hide_guffaw/up.sql"
        ))
        .await
        .unwrap();
        Some(conn)
    }

    /// No row hides Guffaw (#678: ticked by default); the stored choice round-trips and can be undone, and
    /// one account's choice never reads as another's.
    #[tokio::test]
    async fn hide_guffaw_defaults_on_round_trips_and_is_per_account() {
        let Some(mut c) = fixture().await else {
            eprintln!("SKIP: TEST_DATABASE_URL unset — hide-guffaw DB test NOT verified");
            return;
        };
        let (me, other) = (Uuid::new_v4(), Uuid::new_v4());
        assert!(
            get_hide_guffaw(&mut c, me).await.unwrap(),
            "default = hidden"
        );
        set_hide_guffaw(&mut c, me, false).await.unwrap();
        assert!(!get_hide_guffaw(&mut c, me).await.unwrap());
        assert!(get_hide_guffaw(&mut c, other).await.unwrap());
        set_hide_guffaw(&mut c, me, true).await.unwrap();
        assert!(get_hide_guffaw(&mut c, me).await.unwrap());
    }

    /// #773: the website asks a player who has not chosen yet. No row = not
    /// chosen, Guffaw off; any stored row is a choice, either way.
    #[tokio::test]
    async fn a_stored_row_is_a_choice_and_no_row_is_none() {
        let Some(mut c) = fixture().await else {
            eprintln!("SKIP: TEST_DATABASE_URL unset — guffaw-choice DB test NOT verified");
            return;
        };
        let (me, other) = (Uuid::new_v4(), Uuid::new_v4());
        assert_eq!(get_guffaw_choice(&mut c, me).await.unwrap(), None);
        set_hide_guffaw(&mut c, me, false).await.unwrap();
        assert_eq!(get_guffaw_choice(&mut c, me).await.unwrap(), Some(false));
        set_hide_guffaw(&mut c, me, true).await.unwrap();
        assert_eq!(get_guffaw_choice(&mut c, me).await.unwrap(), Some(true));
        assert_eq!(get_guffaw_choice(&mut c, other).await.unwrap(), None);
    }

    /// The answer carries the on/off choice and whether one was made; the old
    /// `hideGuffaw` key stays for a website that has not been redeployed yet.
    #[test]
    fn the_answer_says_on_off_and_whether_the_player_chose() {
        assert_eq!(
            serde_json::to_value(choice_response(None)).unwrap(),
            serde_json::json!({ "hideGuffaw": true, "guffawOn": false, "chosen": false })
        );
        assert_eq!(
            serde_json::to_value(choice_response(Some(true))).unwrap(),
            serde_json::json!({ "hideGuffaw": true, "guffawOn": false, "chosen": true })
        );
        assert_eq!(
            serde_json::to_value(choice_response(Some(false))).unwrap(),
            serde_json::json!({ "hideGuffaw": false, "guffawOn": true, "chosen": true })
        );
    }

    /// A write names the choice as `guffawOn` (new website) or `hideGuffaw` (old
    /// website); one of the two is required, and they may not disagree.
    #[test]
    fn a_write_accepts_guffaw_on_or_the_old_hide_key() {
        let parse = |v: serde_json::Value| {
            serde_json::from_value::<SetHideGuffawRequest>(v)
                .unwrap()
                .hide()
        };
        let user = Uuid::new_v4();
        assert_eq!(
            parse(serde_json::json!({ "userId": user, "guffawOn": true })),
            Some(false)
        );
        assert_eq!(
            parse(serde_json::json!({ "userId": user, "guffawOn": false })),
            Some(true)
        );
        assert_eq!(
            parse(serde_json::json!({ "userId": user, "hideGuffaw": true })),
            Some(true)
        );
        assert_eq!(parse(serde_json::json!({ "userId": user })), None);
        assert_eq!(
            parse(serde_json::json!({ "userId": user, "guffawOn": true, "hideGuffaw": true })),
            None,
            "contradictory keys are refused"
        );
        assert_eq!(
            parse(serde_json::json!({ "userId": user, "guffawOn": true, "hideGuffaw": false })),
            Some(false)
        );
    }

    #[tokio::test]
    async fn no_database_hides_guffaw() {
        assert!(hides_guffaw(&None, Uuid::new_v4()).await);
    }
}
