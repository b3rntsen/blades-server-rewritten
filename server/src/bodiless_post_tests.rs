//! Request-shape regressions found by the client6 WebGL rebuild (2026-12-23).
//!
//! * POST routes whose body carries nothing must accept any body, including
//!   none. They used to declare `Json<Option<Value>>` and never read it, so a
//!   POST with an empty body (what client6 first sent to
//!   `guilds/current/exchanges/redeem`) was a 400 "EOF while parsing" from the
//!   extractor before the handler ran. Retail always sent the literal `null`
//!   (every captured request to these routes), which is why it never showed.
//! * `set_avatar` on a character the session does not own answers 404 instead
//!   of panicking the worker.

use std::sync::Arc;

use actix_web::{App, http::StatusCode, test as http, web};
use uuid::Uuid;

use crate::ServerGlobal;

/// A `ServerGlobal` whose pool is never connected to. Every route probed by
/// [`bodiless_posts_reach_the_handler`] reads the session before touching the
/// database, so with no `Authorization` header the handler answers 401 without
/// a connection — and that 401 is the proof the handler ran.
pub(crate) fn global_with_pool(db_pool: crate::DbPool) -> Arc<ServerGlobal> {
    let null = serde_json::Value::Null;
    let global = Arc::new(ServerGlobal {
        db_pool: db_pool.clone(),
        session_store: crate::session::SessionStore::new(std::time::Duration::from_secs(3600)),
        static_data_path: std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../deploy/static"),
        game_data: serde_json::from_value(serde_json::json!({
            "items_template": {}, "interactables": {}, "quests": {}, "dungeons": {}
        }))
        .unwrap(),
        static_data: Default::default(),
        repair_data: blades_lib::features::repair::RepairData::from_json(&null, &null),
        building_upgrades: null.clone(),
        style_prestige: null.clone(),
        skip_time_costs: None,
        job_pools: null.clone(),
        appearance_change_cost: null.clone(),
        shop_stock: Default::default(),
        sell_prices: blades_lib::features::merchant::SellPrices::from_json(&null, &null),
        level_up_data: blades_lib::features::level_up::LevelUpData::from_json(&null),
        event_quests: crate::event_quests::EventQuestData::from_json(&null),
        arena: crate::arena::matchmaker::ArenaGlobal::start(
            crate::arena::config::ArenaConfig::from_env(),
            db_pool,
        ),
        arena_import_token: None,
        arena_debug_token: None,
        dev_login_user_id: None,
    });
    // The matchmaker task ends the PROCESS when its channel closes, which is
    // what dropping the last `ServerGlobal` does. Keep one alive.
    std::mem::forget(global.clone());
    global
}

pub(crate) fn unconnected_global() -> Arc<ServerGlobal> {
    let manager = diesel_async::pooled_connection::AsyncDieselConnectionManager::<
        diesel_async::AsyncPgConnection,
    >::new("postgres://unused.invalid/none");
    global_with_pool(bb8::Pool::builder().max_size(1).build_unchecked(manager).into())
}

const C: &str =
    "/blades.bgs.services/api/game/v1/public/characters/00000000-0000-0000-0000-0000000000c1";
const U: &str = "00000000-0000-0000-0000-0000000000a1";

#[actix_web::test]
async fn bodiless_posts_reach_the_handler() {
    let global = unconnected_global();
    let app = http::init_service(
        App::new()
            .app_data(web::Data::new(global))
            .service(crate::guild::join_guild)
            .service(crate::guild::apply_to_guild)
            .service(crate::guild::approve_application)
            .service(crate::guild::deny_application)
            .service(crate::guild::leave_guild)
            .service(crate::guild::kick_member)
            .service(crate::guild::ban_member)
            .service(crate::guild::redeem_exchange)
            .service(crate::shop::open_shop)
            .service(crate::shop::refresh_loot)
            .service(crate::shop::open_social_shop)
            .service(crate::global_gift::claim_global_gift),
    )
    .await;

    let uris = [
        format!("{C}/guilds/e10000000000000000000001/join"),
        format!("{C}/guilds/e10000000000000000000001/apply"),
        format!("{C}/guilds/current/approve/{U}"),
        format!("{C}/guilds/current/deny/{U}"),
        format!("{C}/guilds/current/leave"),
        format!("{C}/guilds/current/kick/{U}"),
        format!("{C}/guilds/current/ban/{U}"),
        format!("{C}/guilds/current/exchanges/redeem"),
        format!("{C}/shops/{U}"),
        format!("{C}/shops/{U}/auth/refreshloot"),
        format!("{C}/social/users/{U}/characters/{U}/shops/{U}"),
        format!("{C}/globalgifts/{U}"),
    ];
    // (label, content-type, body). Retail sends `null`; client6 sent nothing,
    // then `{}`. All of them must get as far as the session check.
    let bodies: [(&str, Option<&str>, &str); 4] = [
        ("no body, no content-type", None, ""),
        ("no body, json content-type", Some("application/json"), ""),
        (
            "retail null",
            Some("application/json; charset=utf-8"),
            "null",
        ),
        ("client6 {}", Some("application/json"), "{}"),
    ];
    let mut failures = Vec::new();
    for uri in &uris {
        for (label, content_type, body) in bodies {
            let mut req = http::TestRequest::post()
                .uri(uri)
                .set_payload(body.to_string());
            if let Some(ct) = content_type {
                req = req.insert_header(("content-type", ct));
            }
            let res = http::call_service(&app, req.to_request()).await;
            if res.status() != StatusCode::UNAUTHORIZED {
                let status = res.status();
                let text = String::from_utf8_lossy(&http::read_body(res).await).to_string();
                failures.push(format!("{uri} [{label}] -> {status} {text}"));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "these requests never reached the handler's session check:\n{}",
        failures.join("\n")
    );
}

/// `set_avatar` against a real Postgres (skipped without `TEST_DATABASE_URL`).
pub(crate) mod set_avatar_ownership {
    use super::*;
    use crate::{json_db::JsonDbWrapper, models::UserDBEntry, schema, session::Session};
    use blades_lib::user_data::{CompleteCharacter, UserAccount};
    use diesel_async::{
        AsyncConnection, AsyncPgConnection, RunQueryDsl, SimpleAsyncConnection,
        pooled_connection::AsyncDieselConnectionManager,
    };

    const AVATAR: Uuid = crate::social::DEFAULT_AVATAR_ICON_ID;

    pub(crate) async fn private_schema() -> Option<(String, String, AsyncPgConnection)> {
        let Some(admin_url) = std::env::var("TEST_DATABASE_URL").ok() else {
            eprintln!("SKIP: TEST_DATABASE_URL unset — set_avatar ownership NOT verified");
            return None;
        };
        let schema = format!("t{}", Uuid::new_v4().simple());
        let mut admin = AsyncPgConnection::establish(&admin_url)
            .await
            .expect("TEST_DATABASE_URL is set but unreachable");
        admin
            .batch_execute(&format!("CREATE SCHEMA {schema}"))
            .await
            .unwrap();
        let url = format!(
            "{admin_url}{}options=-c%20search_path%3D{schema}",
            if admin_url.contains('?') { '&' } else { '?' }
        );
        let mut conn = AsyncPgConnection::establish(&url).await.unwrap();
        let migrations = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../migrations");
        let mut dirs: Vec<_> = std::fs::read_dir(&migrations)
            .unwrap()
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.join("up.sql").is_file())
            .collect();
        dirs.sort();
        for dir in dirs {
            let sql = std::fs::read_to_string(dir.join("up.sql")).unwrap();
            conn.batch_execute(&sql)
                .await
                .unwrap_or_else(|e| panic!("migration {dir:?} failed: {e}"));
        }
        Some((admin_url, schema, conn))
    }

    pub(crate) async fn add_user(conn: &mut AsyncPgConnection) -> UserDBEntry {
        let user = UserDBEntry {
            id: Uuid::new_v4(),
            secret_id: Uuid::new_v4(),
            data: JsonDbWrapper(UserAccount::new_random()),
        };
        diesel::insert_into(schema::users::table)
            .values(&user)
            .execute(conn)
            .await
            .unwrap();
        user
    }

    pub(crate) async fn add_character(conn: &mut AsyncPgConnection, owner: Uuid) -> Uuid {
        let id = Uuid::new_v4();
        diesel::sql_query("INSERT INTO characters (id, user_id, character, data, inventory, wallet, server_state) \
             VALUES ($1, $2, $3, '{}', '{}', '{}', '{}')",)
            .bind::<diesel::sql_types::Uuid, _>(id)
            .bind::<diesel::sql_types::Uuid, _>(owner)
            .bind::<diesel::sql_types::Jsonb, _>(
                serde_json::to_value(CompleteCharacter::default()).unwrap(),
            )
            .execute(conn)
            .await
            .unwrap();
        id
    }

    async fn avatar_of(conn: &mut AsyncPgConnection, id: Uuid) -> Option<String> {
        #[derive(diesel::QueryableByName)]
        struct Row {
            #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
            avatar: Option<String>,
        }
        diesel::sql_query(
            "SELECT character->>'avatarIconId' AS avatar FROM characters WHERE id = $1",
        )
        .bind::<diesel::sql_types::Uuid, _>(id)
        .get_result::<Row>(conn)
        .await
        .unwrap()
        .avatar
    }

    #[actix_web::test]
    async fn another_players_character_is_a_404_and_stays_untouched() {
        let Some((admin_url, schema_name, mut conn)) = private_schema().await else {
            return;
        };
        let url = format!(
            "{admin_url}{}options=-c%20search_path%3D{schema_name}",
            if admin_url.contains('?') { '&' } else { '?' }
        );
        let pool = bb8::Pool::builder()
            .max_size(2)
            .build(AsyncDieselConnectionManager::<AsyncPgConnection>::new(url))
            .await
            .unwrap();
        let global = global_with_pool(pool.into());

        let me = add_user(&mut conn).await;
        let other = add_user(&mut conn).await;
        let mine = add_character(&mut conn, me.id).await;
        let theirs = add_character(&mut conn, other.id).await;

        let store = &global.session_store;
        let session = Arc::new(Session::new(me.id, me.secret_id, store.ttl));
        let mint = crate::session::SessionStore::store_new_session;
        let session_id = mint(store, session.clone());
        let auth = format!("Session={}", session.generate_token(&session_id));

        let app = http::init_service(
            App::new()
                .app_data(web::Data::new(global.clone()))
                .service(crate::arena::avatar::set_avatar),
        )
        .await;
        let post = |character: Uuid| {
            http::TestRequest::post()
                .uri(&format!(
                    "/blades.bgs.services/api/game/v1/public/characters/{character}/avatar"
                ))
                .insert_header(("Authorization", auth.clone()))
                .set_json(serde_json::json!({ "avatarIconId": AVATAR }))
                .to_request()
        };

        // Control: the owner's own character takes the avatar.
        let res = http::call_service(&app, post(mine)).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(avatar_of(&mut conn, mine).await, Some(AVATAR.to_string()));

        // Someone else's: a 404, not a panic, and their character is unchanged.
        let res = http::call_service(&app, post(theirs)).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        assert_eq!(avatar_of(&mut conn, theirs).await, None);

        drop(conn);
        if let Ok(mut admin) = AsyncPgConnection::establish(&admin_url).await {
            let _ = admin
                .batch_execute(&format!("DROP SCHEMA IF EXISTS {schema_name} CASCADE"))
                .await;
        }
    }
}
