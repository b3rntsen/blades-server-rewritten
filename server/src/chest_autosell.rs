//! Per-account "Dismantle gear from chests" (tracker #882, HauDrauf's rule of
//! 2026-12-17; board 45, 2027-01-02: "Alles bringt nur Materialien", so it
//! dismantles into salvage materials instead of selling for gold). The pure
//! half — which items, what yield — is [`blades_lib::features::chest_autosell`];
//! this file is the switch. The table and routes keep their #882 names.
//!
//! STORAGE. `chest_autosell (user_id)`: per ACCOUNT, like the website's other
//! profile switches — the player turns it on once, not once per alt. Its own
//! table so that writing it never creates an `arena_account_preferences` row (a
//! row there means "has chosen about Guffaw", #773). No row = OFF.
//!
//! READ before each chest-opening transaction on a connection of its own, never
//! inside it: a failed query inside a Postgres transaction aborts the whole
//! transaction, and a box whose migration has not run yet must still open chests.
//! Any failure reads as OFF — chests exactly as before.
//!
//! WHERE IT APPLIES — every path that OPENS a chest:
//! * `POST /chests/{id}/collect` ([`crate::chests`]) — treasury chests from
//!   dungeons, quests, events, store and overflow (`fastTrack`) chests;
//! * the daily reward's chest days ([`crate::daily_reward`]), opened at collect;
//! * the chests a season gift carries ([`crate::global_gift`]), opened at claim.
//!   Only the chest's loot is dismantled there, never the gift's own items;
//! * the supporter agent's "open own chests" ([`crate::supporter_agents::chests`]),
//!   which dismantles with this switch on even without its own tick.

use actix_web::{
    HttpRequest, get,
    http::StatusCode,
    post,
    web::{self, Json},
};
use blades_lib::economy::RewardGrant;
use blades_lib::features::chest_autosell::ChestAutosell;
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

const GET_SQL: &str = "SELECT enabled FROM chest_autosell WHERE user_id = $1";

const UPSERT_SQL: &str = "\
    INSERT INTO chest_autosell (user_id, enabled, updated_at) \
    VALUES ($1, $2, now()) \
    ON CONFLICT (user_id) \
    DO UPDATE SET enabled = EXCLUDED.enabled, updated_at = now()";

#[derive(QueryableByName)]
struct Row {
    #[diesel(sql_type = Bool)]
    enabled: bool,
}

/// Whether `user_id` has the switch on (`false` when no row).
pub async fn get_chest_autosell(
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
pub async fn set_chest_autosell(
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

/// The switch for a player opening a chest now. `false` on ANY failure (no
/// database connection, a missing table): losing the switch delivers the gear as
/// before, which is reversible; it never dismantles anything by mistake.
pub async fn enabled_for(pool: &crate::DbPool, user_id: Uuid) -> bool {
    let Ok(mut conn) = pool.get().await else {
        return false;
    };
    match get_chest_autosell(&mut conn, user_id).await {
        Ok(enabled) => enabled,
        Err(e) => {
            log::warn!("chest-autosell: lookup for user {user_id} failed ({e}) — gear delivered");
            false
        }
    }
}

/// The dismantler for this request, or `None` when the switch is off.
pub fn seller(globals: &ServerGlobal, enabled: bool) -> Option<ChestAutosell<'_>> {
    enabled.then(|| ChestAutosell {
        items: &globals.game_data.items_template,
        salvage: &globals.static_data.salvage_recipes,
    })
}

/// The salvage roll for one dismantled item: seeded by the item's id exactly
/// as the supporter salvage agent seeds it, so dismantling a piece gives what
/// salvaging that same piece would.
pub fn salvage_pick(item: Uuid, lo: u64, hi: u64) -> u64 {
    use rand::RngExt;
    let mut rng = crate::jewelry_roll::seeded(
        &[b"newblades/agent-salvage", item.as_bytes()],
        lo ^ (hi << 32),
    );
    rng.random_range(lo..=hi)
}

/// Dismantle one chest's gear if the switch is on; logs what it did.
pub fn apply(seller: Option<&ChestAutosell<'_>>, reward: &mut RewardGrant, what: &str) {
    let Some(seller) = seller else {
        return;
    };
    let d = seller.dismantle_gear(reward, &mut salvage_pick);
    if d.items > 0 {
        log::info!(
            "chest-autosell: {what}: {} item(s) dismantled into {} material unit(s)",
            d.items,
            d.materials.values().sum::<u64>()
        );
    }
}

#[derive(Serialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ChestAutosellResponse {
    pub chest_autosell: bool,
}

/// `GET /…/dev/v1/chest-autosell?userId=` — this account's setting.
#[get("/blades.bgs.services/api/dev/v1/chest-autosell")]
pub async fn get_chest_autosell_route(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    query: web::Query<HashMap<String, String>>,
) -> Result<Json<ChestAutosellResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let user_id = query
        .get("userId")
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(|| BladeApiError::new(StatusCode::BAD_REQUEST, IMPORT_SERVICE_ID, 91))?;
    let mut conn =
        app_state.db_pool.get().await.map_err(|_| {
            BladeApiError::new(StatusCode::SERVICE_UNAVAILABLE, IMPORT_SERVICE_ID, 5)
        })?;
    get_chest_autosell(&mut conn, user_id)
        .await
        .map(|chest_autosell| Json(ChestAutosellResponse { chest_autosell }))
        .map_err(|e| {
            log::warn!("chest-autosell: read for user {user_id} failed: {e}");
            BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 92)
        })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetChestAutosellRequest {
    pub user_id: Uuid,
    pub chest_autosell: bool,
}

/// `POST /…/dev/v1/chest-autosell {userId, chestAutosell}` — scoped to `userId`.
#[post("/blades.bgs.services/api/dev/v1/chest-autosell")]
pub async fn set_chest_autosell_route(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    body: web::Json<SetChestAutosellRequest>,
) -> Result<Json<ChestAutosellResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let body = body.into_inner();
    let mut conn =
        app_state.db_pool.get().await.map_err(|_| {
            BladeApiError::new(StatusCode::SERVICE_UNAVAILABLE, IMPORT_SERVICE_ID, 5)
        })?;
    let fail = |e: diesel::result::Error| {
        log::warn!(
            "chest-autosell: write for user {} failed: {e}",
            body.user_id
        );
        BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 92)
    };
    set_chest_autosell(&mut conn, body.user_id, body.chest_autosell)
        .await
        .map_err(fail)?;
    log::info!(
        "chest-autosell: user {} — dismantle gear from chests {}",
        body.user_id,
        if body.chest_autosell { "on" } else { "off" }
    );
    get_chest_autosell(&mut conn, body.user_id)
        .await
        .map(|chest_autosell| Json(ChestAutosellResponse { chest_autosell }))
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
            "../../migrations/2026-12-17-000882-0000_chest_autosell/up.sql"
        ))
        .await
        .unwrap();
        Some(conn)
    }

    /// No row = OFF; the choice round-trips, can be undone, and is per account.
    #[tokio::test]
    async fn chest_autosell_defaults_off_round_trips_and_is_per_account() {
        let Some(mut c) = fixture().await else {
            eprintln!("SKIP: TEST_DATABASE_URL unset — chest-autosell DB test NOT verified");
            return;
        };
        let (me, other) = (Uuid::new_v4(), Uuid::new_v4());
        assert!(
            !get_chest_autosell(&mut c, me).await.unwrap(),
            "default = off"
        );
        set_chest_autosell(&mut c, me, true).await.unwrap();
        assert!(get_chest_autosell(&mut c, me).await.unwrap());
        assert!(!get_chest_autosell(&mut c, other).await.unwrap());
        set_chest_autosell(&mut c, me, false).await.unwrap();
        assert!(!get_chest_autosell(&mut c, me).await.unwrap());
    }

    #[test]
    fn the_answer_is_the_switch() {
        assert_eq!(
            serde_json::to_value(ChestAutosellResponse {
                chest_autosell: true
            })
            .unwrap(),
            serde_json::json!({ "chestAutosell": true })
        );
    }

    #[test]
    fn a_write_needs_the_switch() {
        let user = Uuid::new_v4();
        assert!(
            serde_json::from_value::<SetChestAutosellRequest>(
                serde_json::json!({ "userId": user })
            )
            .is_err()
        );
        let r: SetChestAutosellRequest =
            serde_json::from_value(serde_json::json!({ "userId": user, "chestAutosell": true }))
                .unwrap();
        assert!(r.chest_autosell);
    }

    #[test]
    fn off_is_a_no_op() {
        let mut reward = RewardGrant {
            character_xp: 1,
            ..Default::default()
        };
        let before = reward.clone();
        apply(None, &mut reward, "test");
        assert_eq!(reward, before);
    }
}
