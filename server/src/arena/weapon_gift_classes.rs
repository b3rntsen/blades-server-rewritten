//! Which weapon classes the every-25th-fight arena weapon gift may pay, chosen
//! by each player on the website (HauDrauf rule #660, tracker #828, 2026-12-11).
//!
//! > "Wir brauchen die Auswahl auf der Website, 3 Haken, die einzeln abgewählt
//! > werden können. Es muss möglich sein, alle drei oder nur zwei zu wählen.
//! > Nicht jeder spielt nur mit einer Klasse."
//!
//! Changed the same day: "bitte so ändern, dass auch nur ein Haken anbleiben
//! kann." So any one or two may be unticked, never all three.
//!
//! Three ticks — the game's Light, Versatile and Heavy (two-handed) weapon
//! classes ([`crate::arena::combat::gamedata::WeaponClass`]) — all ticked by
//! default. A player may untick any one or two, never all three: at least one
//! stays ticked. The
//! gift is then drawn uniformly from the month's weapon types of the ticked
//! classes ([`crate::arena::arena_fight_gift::roll_weapon`]); with all three
//! ticked that is exactly the old uniform pick over all nine. The month's
//! material is not affected. This replaces the closed fork PR #825, which picked
//! the class automatically from the weapons fought with.
//!
//! STORAGE. `arena_weapon_gift_classes (user_id)`: per ACCOUNT, all its
//! characters and alts, like the fight count the gift is earned on. No row = all
//! three. Its own table rather than a column of `arena_account_preferences`,
//! because a row there means "has chosen about Guffaw" (#773).
//!
//! WHEN IT APPLIES. To gifts minted after the change. A weapon shown on the
//! match-end card is decided when the matchmaker allocates the match (the card
//! is built synchronously), so a change made during a fight applies from the
//! next one; a claimable gift is decided when the fight's result is written.
//! Minted every-25th-fight gifts are stored with their weapon and never
//! re-rolled. Arena-event weapons (tracker #907) follow the choice too, and an
//! UNCLAIMED one is re-resolved for the current choice whenever it is viewed or
//! claimed, or the choice changes ([`crate::arena::arena_fight_gift::resolve_event_weapons`]).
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
    arena::combat::gamedata::WeaponClass,
    error::BladeApiError,
};

/// The fewest classes a player may leave ticked (#660: "dass auch nur ein Haken
/// anbleiben kann").
pub const MIN_TICKED_CLASSES: usize = 1;

/// The weapon classes the gift may pay. [`Default`] is all three.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WeaponGiftClasses {
    pub light: bool,
    pub versatile: bool,
    pub heavy: bool,
}

impl Default for WeaponGiftClasses {
    fn default() -> Self {
        Self::ALL
    }
}

impl WeaponGiftClasses {
    /// All three ticked: no preference, the gift as before #660.
    pub const ALL: Self = Self {
        light: true,
        versatile: true,
        heavy: true,
    };

    /// How many classes are ticked.
    pub fn ticked(&self) -> usize {
        [self.light, self.versatile, self.heavy]
            .iter()
            .filter(|t| **t)
            .count()
    }

    /// Whether a player may store this: at least [`MIN_TICKED_CLASSES`] ticked.
    pub fn is_valid(&self) -> bool {
        self.ticked() >= MIN_TICKED_CLASSES
    }

    /// Whether the gift may pay a weapon of `class`.
    pub fn allows(&self, class: WeaponClass) -> bool {
        match class {
            WeaponClass::Light => self.light,
            WeaponClass::Versatile => self.versatile,
            WeaponClass::Heavy => self.heavy,
        }
    }

    /// This choice if it is valid, else all three — what the roll uses, so a
    /// stored value can never empty the pool.
    pub fn or_all(self) -> Self {
        if self.is_valid() { self } else { Self::ALL }
    }
}

const GET_SQL: &str =
    "SELECT light, versatile, heavy FROM arena_weapon_gift_classes WHERE user_id = $1";

const UPSERT_SQL: &str = "\
    INSERT INTO arena_weapon_gift_classes (user_id, light, versatile, heavy, updated_at) \
    VALUES ($1, $2, $3, $4, now()) \
    ON CONFLICT (user_id) \
    DO UPDATE SET light = EXCLUDED.light, versatile = EXCLUDED.versatile, \
                  heavy = EXCLUDED.heavy, updated_at = now()";

#[derive(QueryableByName)]
struct Row {
    #[diesel(sql_type = Bool)]
    light: bool,
    #[diesel(sql_type = Bool)]
    versatile: bool,
    #[diesel(sql_type = Bool)]
    heavy: bool,
}

/// `user_id`'s stored choice, or `None` if they never changed it.
pub async fn get_choice(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
) -> Result<Option<WeaponGiftClasses>, diesel::result::Error> {
    let rows: Vec<Row> = diesel::sql_query(GET_SQL)
        .bind::<SqlUuid, _>(user_id)
        .load(conn)
        .await?;
    Ok(rows.into_iter().next().map(|r| WeaponGiftClasses {
        light: r.light,
        versatile: r.versatile,
        heavy: r.heavy,
    }))
}

/// The classes `user_id`'s gift may pay (all three when not chosen).
pub async fn get_classes(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
) -> Result<WeaponGiftClasses, diesel::result::Error> {
    Ok(get_choice(conn, user_id)
        .await?
        .unwrap_or_default()
        .or_all())
}

/// Store `user_id`'s choice. The caller validates; the table's CHECK refuses
/// a choice with no class ticked regardless.
pub async fn set_classes(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
    classes: WeaponGiftClasses,
) -> Result<(), diesel::result::Error> {
    diesel::sql_query(UPSERT_SQL)
        .bind::<SqlUuid, _>(user_id)
        .bind::<Bool, _>(classes.light)
        .bind::<Bool, _>(classes.versatile)
        .bind::<Bool, _>(classes.heavy)
        .execute(conn)
        .await
        .map(|_| ())
}

/// [`get_classes`] without a savepoint, for a reader that may run inside a
/// transaction it does not manage (the gift view and claim, #907): all three
/// when the table does not exist yet, so its absence never fails the read.
pub async fn classes_if_migrated(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
) -> Result<WeaponGiftClasses, diesel::result::Error> {
    #[derive(QueryableByName)]
    struct Exists {
        #[diesel(sql_type = Bool)]
        present: bool,
    }
    let Exists { present } =
        diesel::sql_query("SELECT to_regclass('arena_weapon_gift_classes') IS NOT NULL AS present")
            .get_result(conn)
            .await?;
    if !present {
        return Ok(WeaponGiftClasses::ALL);
    }
    get_classes(conn, user_id).await
}

/// [`get_classes`] in its own savepoint, for a caller inside the match-reward
/// transaction: a failed read (the table not yet migrated, say) cannot poison
/// that transaction; it logs and reads as all three.
pub async fn classes_in_savepoint(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
) -> WeaponGiftClasses {
    use diesel_async::AsyncConnection;
    use diesel_async::scoped_futures::ScopedFutureExt;
    match conn
        .transaction::<_, diesel::result::Error, _>(|c| {
            async move { get_classes(c, user_id).await }.scope_boxed()
        })
        .await
    {
        Ok(c) => c,
        Err(e) => {
            log::warn!(
                "weapon-gift classes: read for user {user_id} failed ({e}); \
                 the gift draws from every class"
            );
            WeaponGiftClasses::ALL
        }
    }
}

/// The answer of both routes.
#[derive(Serialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WeaponGiftClassesResponse {
    pub light: bool,
    pub versatile: bool,
    pub heavy: bool,
    /// Whether the player ever stored a choice (`false` = the default, all three).
    pub chosen: bool,
}

pub fn choice_response(choice: Option<WeaponGiftClasses>) -> WeaponGiftClassesResponse {
    let c = choice.unwrap_or_default().or_all();
    WeaponGiftClassesResponse {
        light: c.light,
        versatile: c.versatile,
        heavy: c.heavy,
        chosen: choice.is_some(),
    }
}

/// `GET /…/dev/v1/arena/weapon-gift-classes?userId=` — this account's classes.
#[get("/blades.bgs.services/api/dev/v1/arena/weapon-gift-classes")]
pub async fn get_weapon_gift_classes_route(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    query: web::Query<HashMap<String, String>>,
) -> Result<Json<WeaponGiftClassesResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let user_id = query
        .get("userId")
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(|| BladeApiError::new(StatusCode::BAD_REQUEST, IMPORT_SERVICE_ID, 91))?;
    let mut conn =
        app_state.db_pool.get().await.map_err(|_| {
            BladeApiError::new(StatusCode::SERVICE_UNAVAILABLE, IMPORT_SERVICE_ID, 5)
        })?;
    get_choice(&mut conn, user_id)
        .await
        .map(|choice| Json(choice_response(choice)))
        .map_err(|e| {
            log::warn!("weapon-gift classes: read for user {user_id} failed: {e}");
            BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 92)
        })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetWeaponGiftClassesRequest {
    pub user_id: Uuid,
    pub light: bool,
    pub versatile: bool,
    pub heavy: bool,
}

impl SetWeaponGiftClassesRequest {
    /// The classes to store, or `None` when none is ticked.
    pub fn classes(&self) -> Option<WeaponGiftClasses> {
        let c = WeaponGiftClasses {
            light: self.light,
            versatile: self.versatile,
            heavy: self.heavy,
        };
        c.is_valid().then_some(c)
    }
}

/// `POST /…/dev/v1/arena/weapon-gift-classes {userId, light, versatile, heavy}`
/// — scoped to `userId`. 400 when no class is ticked.
#[post("/blades.bgs.services/api/dev/v1/arena/weapon-gift-classes")]
pub async fn set_weapon_gift_classes_route(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    body: web::Json<SetWeaponGiftClassesRequest>,
) -> Result<Json<WeaponGiftClassesResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let body = body.into_inner();
    let classes = body
        .classes()
        .ok_or_else(|| BladeApiError::new(StatusCode::BAD_REQUEST, IMPORT_SERVICE_ID, 91))?;
    let mut conn =
        app_state.db_pool.get().await.map_err(|_| {
            BladeApiError::new(StatusCode::SERVICE_UNAVAILABLE, IMPORT_SERVICE_ID, 5)
        })?;
    let fail = |e: diesel::result::Error| {
        log::warn!(
            "weapon-gift classes: write for user {} failed: {e}",
            body.user_id
        );
        BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 92)
    };
    set_classes(&mut conn, body.user_id, classes)
        .await
        .map_err(fail)?;
    log::info!(
        "weapon-gift classes: user {} — light {}, versatile {}, heavy {}",
        body.user_id,
        classes.light,
        classes.versatile,
        classes.heavy
    );
    // #907: unclaimed arena-event weapons follow the new choice at once (the
    // gift view and claim re-resolve them too, so a failure here costs nothing).
    match crate::arena::arena_fight_gift::resolve_event_weapons_for_user(&mut conn, body.user_id)
        .await
    {
        Ok(0) => {}
        Ok(n) => log::info!(
            "weapon-gift classes: user {} — {n} unclaimed event weapon(s) re-resolved",
            body.user_id
        ),
        Err(e) => log::warn!(
            "weapon-gift classes: re-resolving user {}'s event weapons failed: {e}",
            body.user_id
        ),
    }
    get_choice(&mut conn, body.user_id)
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
            "../../../migrations/2026-12-11-000001-0000_arena_weapon_gift_classes/up.sql"
        ))
        .await
        .unwrap();
        Some(conn)
    }

    const fn c(light: bool, versatile: bool, heavy: bool) -> WeaponGiftClasses {
        WeaponGiftClasses {
            light,
            versatile,
            heavy,
        }
    }

    /// All three, any two or any one are allowed; none is not (#660).
    #[test]
    fn at_least_one_class_stays_ticked() {
        for (classes, ok) in [
            (c(true, true, true), true),
            (c(false, true, true), true),
            (c(true, false, true), true),
            (c(true, true, false), true),
            (c(true, false, false), true),
            (c(false, true, false), true),
            (c(false, false, true), true),
            (c(false, false, false), false),
        ] {
            assert_eq!(classes.is_valid(), ok, "{classes:?}");
            assert_eq!(
                classes.or_all(),
                if ok { classes } else { WeaponGiftClasses::ALL }
            );
        }
        assert_eq!(WeaponGiftClasses::default(), WeaponGiftClasses::ALL);
    }

    /// A write must name all three ticks and keep one; none is refused.
    #[test]
    fn a_write_refuses_no_class() {
        let parse = |v: serde_json::Value| {
            serde_json::from_value::<SetWeaponGiftClassesRequest>(v)
                .ok()
                .and_then(|r| r.classes())
        };
        let user = Uuid::new_v4();
        assert_eq!(
            parse(
                serde_json::json!({ "userId": user, "light": false, "versatile": true, "heavy": true })
            ),
            Some(c(false, true, true))
        );
        assert_eq!(
            parse(
                serde_json::json!({ "userId": user, "light": true, "versatile": false, "heavy": false })
            ),
            Some(c(true, false, false)),
            "a single class is allowed"
        );
        assert_eq!(
            parse(
                serde_json::json!({ "userId": user, "light": false, "versatile": false, "heavy": false })
            ),
            None,
            "no class is refused"
        );
        assert_eq!(
            parse(serde_json::json!({ "userId": user, "light": true, "versatile": true })),
            None,
            "a missing tick is not guessed"
        );
    }

    /// No choice reads as all three, not chosen.
    #[test]
    fn the_answer_defaults_to_all_three() {
        assert_eq!(
            serde_json::to_value(choice_response(None)).unwrap(),
            serde_json::json!({ "light": true, "versatile": true, "heavy": true, "chosen": false })
        );
        assert_eq!(
            serde_json::to_value(choice_response(Some(c(true, false, true)))).unwrap(),
            serde_json::json!({ "light": true, "versatile": false, "heavy": true, "chosen": true })
        );
    }

    /// No row = all three; a choice round-trips, can be changed back, and is
    /// per account; a single class is stored; the table itself refuses none.
    #[tokio::test]
    async fn the_choice_round_trips_per_account_and_the_table_keeps_one() {
        let Some(mut conn) = fixture().await else {
            eprintln!("SKIP: TEST_DATABASE_URL unset — weapon-gift classes DB test NOT verified");
            return;
        };
        let (me, other) = (Uuid::new_v4(), Uuid::new_v4());
        assert_eq!(get_choice(&mut conn, me).await.unwrap(), None);
        assert_eq!(
            get_classes(&mut conn, me).await.unwrap(),
            WeaponGiftClasses::ALL
        );
        set_classes(&mut conn, me, c(true, true, false))
            .await
            .unwrap();
        assert_eq!(
            get_classes(&mut conn, me).await.unwrap(),
            c(true, true, false)
        );
        assert_eq!(
            get_classes(&mut conn, other).await.unwrap(),
            WeaponGiftClasses::ALL
        );
        set_classes(&mut conn, me, c(false, false, true))
            .await
            .unwrap();
        assert_eq!(
            get_classes(&mut conn, me).await.unwrap(),
            c(false, false, true),
            "a single class is kept"
        );
        set_classes(&mut conn, me, WeaponGiftClasses::ALL)
            .await
            .unwrap();
        assert_eq!(
            get_choice(&mut conn, me).await.unwrap(),
            Some(WeaponGiftClasses::ALL)
        );
        // The CHECK constraint, in a savepoint so the test transaction survives.
        let refused = classes_write_in_savepoint(&mut conn, me, c(false, false, false)).await;
        assert!(refused.is_err(), "the table refuses no class");
        assert_eq!(
            get_classes(&mut conn, me).await.unwrap(),
            WeaponGiftClasses::ALL
        );
    }

    async fn classes_write_in_savepoint(
        conn: &mut AsyncPgConnection,
        user: Uuid,
        classes: WeaponGiftClasses,
    ) -> Result<(), diesel::result::Error> {
        use diesel_async::scoped_futures::ScopedFutureExt;
        conn.transaction::<_, diesel::result::Error, _>(|c| {
            async move { set_classes(c, user, classes).await }.scope_boxed()
        })
        .await
    }

    /// A missing table (not migrated) reads as all three and leaves the
    /// surrounding transaction usable.
    #[tokio::test]
    async fn an_unreadable_table_reads_as_all_three() {
        let Some(mut conn) = fixture().await else {
            eprintln!("SKIP: TEST_DATABASE_URL unset — weapon-gift classes fallback NOT verified");
            return;
        };
        conn.batch_execute("DROP TABLE arena_weapon_gift_classes")
            .await
            .unwrap();
        assert_eq!(
            classes_in_savepoint(&mut conn, Uuid::new_v4()).await,
            WeaponGiftClasses::ALL
        );
        conn.batch_execute("SELECT 1")
            .await
            .expect("transaction still usable");
    }
}
