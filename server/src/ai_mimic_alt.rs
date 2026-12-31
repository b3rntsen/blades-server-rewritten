//! AI mimic of a character that exists only on this server (tracker #648, d164).
//!
//! The website's "Mimic as AI" checkbox used to work only for characters
//! imported from the original game: it rebuilt the AI copy from the capture
//! (`import-character` with `aiCopy`). A level-1 or level-48 starter, or a
//! character recovered from a save file, has no capture — the arena is the only
//! place it exists, as the owner's live `characters` row or as kept
//! `character_versions`. This endpoint copies that character instead.
//!
//! The owner's bot policy (2026-09-23) is the spec:
//!   * **A copy, never the live row.** The source is only ever read. The copy
//!     goes to a separate one-character account (`mimicUserId`, which the
//!     website derives deterministically per owner and alt) under a fresh
//!     character id and no alt stamp. Like a captured character's copy, the
//!     owner can therefore draw their own copy as an opponent.
//!   * **The name carries "(AI)".** The copy's account is recorded in
//!     `arena_ai_copy_users` before the row is written, exactly as an
//!     `aiCopy` import is: the copy keeps the bare name (out of the
//!     unique-names registry) and `mark_loadout_as_bot` shows it as
//!     "<name> (AI)" on every bot path.
//!
//! Enabling twice refreshes the copy from the alt's newest state and leaves one
//! roster entry. Disabling takes the copy off the roster, the same as the
//! captured-character checkbox does; the inert copy stays, so re-enabling and
//! the account's arena history keep their ids.
//!
//! * [`set_arena_alt_ai_mimic`] — `POST /…/api/dev/v1/ai-mimic/arena-alt`

use std::sync::Arc;

use actix_web::{
    HttpRequest,
    http::StatusCode,
    post,
    web::{self, Json},
};
use blades_lib::user_data::UserAccount;
use diesel::{ExpressionMethods, OptionalExtension, QueryDsl, insert_into};
use diesel_async::{
    AsyncConnection, AsyncPgConnection, RunQueryDsl, scoped_futures::ScopedFutureExt,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::{
    BladeApiError, ServerGlobal,
    admin::{IMPORT_SERVICE_ID, apply_ai_mimic_roster, check_import_token},
    json_db::JsonDbWrapper,
    models::UserDBEntry,
    schema::{character_versions, characters, users},
};

/// The mimic account is the owner's own account.
pub(crate) const MIMIC_IS_OWNER: u64 = 170;
/// The owner has no live row and no kept version of that alt.
pub(crate) const MIMIC_NO_SUCH_ALT: u64 = 171;
/// The mimic account exists and is not an AI copy's — it may be a player's.
pub(crate) const MIMIC_ACCOUNT_NOT_A_COPY: u64 = 172;
/// The alt is a developer's test character; it never fights as an AI.
pub(crate) const MIMIC_TEST_ALT: u64 = 173;
/// The alt has no appearance or nothing equipped, so the matchmaker would never
/// draw it (`row_is_presentable`, tracker #409): listing it would show a
/// checked box for an AI that never fights.
pub(crate) const MIMIC_NOT_PRESENTABLE: u64 = 174;

fn refuse(status: StatusCode, code: u64) -> BladeApiError {
    BladeApiError::new(status, IMPORT_SERVICE_ID, code)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArenaAltAiMimicRequest {
    /// The owner's arena account (the website's `arenaUserId(discordId)`).
    pub owner_user_id: Uuid,
    /// Which of the owner's alts to copy.
    pub alt_uuid: Uuid,
    /// The isolated account the copy lives in.
    pub mimic_user_id: Uuid,
    pub enabled: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArenaAltAiMimicResponse {
    pub mimic_user_id: Uuid,
    /// The copy's character id; None when disabling an account with no copy.
    pub character_id: Option<Uuid>,
    pub enabled: bool,
    /// Where the copy came from: "live" or "version". None on disable.
    pub copied_from: Option<&'static str>,
}

type Payload = (Value, Value, Value, Value, Option<Value>);

/// The matchmaker's bot-eligibility rule, read off the raw JSON: a non-empty
/// `customization` (it renders) and a weapon in the weapon slot (it is armed,
/// tracker #977 — armour alone draws an empty-handed fighter that never moves).
fn presentable(data: &Value, inventory: &Value) -> bool {
    let non_empty = |v: Option<&Value>| v.and_then(Value::as_object).is_some_and(|o| !o.is_empty());
    non_empty(data.get("customization"))
        && inventory
            .get("loadout")
            .and_then(|l| l.get("equippedItems"))
            .and_then(|e| e.get(crate::arena::matchmaker::WEAPON_SLOT))
            .is_some_and(|w| !w.is_null())
}

/// The alt's newest state: the owner's live row when it holds that alt (newer
/// than any kept version), else the newest kept version. Read-only.
async fn newest_state(
    conn: &mut AsyncPgConnection,
    owner: Uuid,
    alt: Uuid,
) -> Result<Option<(Payload, &'static str)>, diesel::result::Error> {
    let live: Option<Payload> = characters::table
        .filter(characters::user_id.eq(owner))
        .filter(characters::source_alt_uuid.eq(alt))
        .select((
            characters::character,
            characters::data,
            characters::inventory,
            characters::wallet,
            characters::town,
        ))
        .first(conn)
        .await
        .optional()?;
    if let Some(p) = live {
        return Ok(Some((p, "live")));
    }
    let kept: Option<Payload> = character_versions::table
        .filter(character_versions::user_id.eq(owner))
        .filter(character_versions::source_alt_uuid.eq(alt))
        .select((
            character_versions::character,
            character_versions::data,
            character_versions::inventory,
            character_versions::wallet,
            character_versions::town,
        ))
        .order((
            character_versions::saved_at.desc(),
            character_versions::id.desc(),
        ))
        .first(conn)
        .await
        .optional()?;
    Ok(kept.map(|p| (p, "version")))
}

/// The copy or its removal, on a caller-supplied transaction so it can be
/// tested against a real database without an HTTP stack.
pub(crate) async fn apply_arena_alt_ai_mimic(
    conn: &mut AsyncPgConnection,
    legacy_bot_user_ids: &[Uuid],
    body: &ArenaAltAiMimicRequest,
) -> Result<ArenaAltAiMimicResponse, BladeApiError> {
    if body.mimic_user_id == body.owner_user_id {
        return Err(refuse(StatusCode::BAD_REQUEST, MIMIC_IS_OWNER));
    }

    // The mimic account must be an AI copy's, or not exist yet. Anything else
    // could be a player, and a roster write or an overwrite would hand their
    // live character to the matchmaker.
    let existing: Option<Uuid> = characters::table
        .filter(characters::user_id.eq(body.mimic_user_id))
        .select(characters::id)
        .for_update()
        .first(conn)
        .await
        .optional()?;
    let user_exists = users::table
        .filter(users::id.eq(body.mimic_user_id))
        .count()
        .get_result::<i64>(conn)
        .await?
        > 0;
    if user_exists && !crate::character_names::is_ai_copy_user(conn, body.mimic_user_id).await? {
        return Err(refuse(StatusCode::CONFLICT, MIMIC_ACCOUNT_NOT_A_COPY));
    }

    if !body.enabled {
        let character_id =
            apply_ai_mimic_roster(conn, legacy_bot_user_ids, body.mimic_user_id, false).await?;
        return Ok(ArenaAltAiMimicResponse {
            mimic_user_id: body.mimic_user_id,
            character_id,
            enabled: false,
            copied_from: None,
        });
    }

    if crate::testchar::any_test_alt(conn, &[body.alt_uuid]).await? {
        return Err(refuse(StatusCode::CONFLICT, MIMIC_TEST_ALT));
    }
    let Some(((character, data, inventory, wallet, town), copied_from)) =
        newest_state(conn, body.owner_user_id, body.alt_uuid).await?
    else {
        return Err(refuse(StatusCode::NOT_FOUND, MIMIC_NO_SUCH_ALT));
    };
    if !presentable(&data, &inventory) {
        return Err(refuse(StatusCode::CONFLICT, MIMIC_NOT_PRESENTABLE));
    }

    if !user_exists {
        insert_into(users::table)
            .values(UserDBEntry {
                id: body.mimic_user_id,
                secret_id: Uuid::new_v4(),
                data: JsonDbWrapper(UserAccount::new_random()),
            })
            .execute(conn)
            .await?;
    }
    // Before the row: an AI copy keeps the bare name and stays out of the
    // unique-names registry, whose commit-time check would otherwise refuse a
    // second holder of the owner's name.
    crate::character_names::mark_ai_copy_user(conn, body.mimic_user_id).await?;

    let character_id = match existing {
        Some(id) => {
            diesel::update(characters::table.filter(characters::id.eq(id)))
                .set((
                    characters::character.eq(character),
                    characters::data.eq(data),
                    characters::inventory.eq(inventory),
                    characters::wallet.eq(wallet),
                    characters::town.eq(town),
                    // An account first made by a captured `aiCopy` import is
                    // stamped with the alt; the copy is not the owner's alt.
                    characters::source_alt_uuid.eq(None::<Uuid>),
                ))
                .execute(conn)
                .await?;
            id
        }
        None => {
            // A fresh id, and no alt stamp: the copy is not one of the owner's
            // alts, and sharing either id with the original would make the
            // matchmaker treat the two as one character.
            let id = Uuid::new_v4();
            insert_into(characters::table)
                .values((
                    characters::id.eq(id),
                    characters::user_id.eq(body.mimic_user_id),
                    characters::character.eq(character),
                    characters::data.eq(data),
                    characters::inventory.eq(inventory),
                    characters::wallet.eq(wallet),
                    characters::town.eq(town),
                ))
                .execute(conn)
                .await?;
            id
        }
    };

    apply_ai_mimic_roster(conn, legacy_bot_user_ids, body.mimic_user_id, true).await?;
    log::info!(
        "[ai-mimic] copied alt {} of user {} ({copied_from}) to AI account {} as character {character_id}",
        body.alt_uuid,
        body.owner_user_id,
        body.mimic_user_id,
    );
    Ok(ArenaAltAiMimicResponse {
        mimic_user_id: body.mimic_user_id,
        character_id: Some(character_id),
        enabled: true,
        copied_from: Some(copied_from),
    })
}

/// `POST /…/dev/v1/ai-mimic/arena-alt` — copy one of a player's arena-only
/// characters into its isolated AI account and list it, or take it off the
/// roster. Import-token gated, like every website → arena admin call.
#[post("/blades.bgs.services/api/dev/v1/ai-mimic/arena-alt")]
pub async fn set_arena_alt_ai_mimic(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    body: web::Json<ArenaAltAiMimicRequest>,
) -> Result<Json<ArenaAltAiMimicResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let body = body.into_inner();
    let legacy = app_state.arena.config.bot_user_ids.clone();
    let mut conn = app_state
        .db_pool
        .get()
        .await
        .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, 5))?;
    conn.transaction::<_, BladeApiError, _>(|conn| {
        async move { apply_arena_alt_ai_mimic(conn, &legacy, &body).await }.scope_boxed()
    })
    .await
    .map(Json)
}

#[cfg(test)]
mod tests {
    //! DB tests: they SKIP without TEST_DATABASE_URL (CI provides one).
    use super::*;
    use diesel_async::SimpleAsyncConnection;

    /// Tracker #677: an AI copy is an opponent, never a player on a ranking. Every
    /// query a board, a season award or a guild score is built from leaves its
    /// account out; each is pinned here so none can quietly lose the clause (the
    /// DB tests `an_ai_copy_never_ranks_and_its_namesake_player_still_does` and
    /// `the_human_board_never_lists_an_ai_copy` prove the clause filters).
    #[test]
    fn every_ranking_query_leaves_ai_copies_out() {
        let marker = "FROM arena_ai_copy_users ai WHERE ai.user_id";
        let ranked = crate::arena::leaderboards::RANKED_CTE;
        assert_eq!(ranked.matches(marker).count(), 2, "live AND saved alts");
        // Season standings: the awards and `guilds.trophies` are built on them.
        assert!(crate::arena::season_store::FREEZE_STANDINGS_SQL.contains(marker));
        assert!(crate::arena::ranking::h2h_board_sql(true).contains(marker));
        assert!(crate::arena::ranking::h2h_board_sql(false).contains(marker));
        assert!(crate::arena::top100_boards::GUILD_ROSTER_SQL.contains(marker));
        assert!(crate::arena::monthly_matches::MONTHLY_MATCHES_SQL.contains(marker));
    }

    const SCHEMA: &str = "
        CREATE TABLE users (
            id UUID PRIMARY KEY,
            secret_id UUID UNIQUE NOT NULL,
            data JSONB NOT NULL);
        CREATE TABLE characters (
            id UUID PRIMARY KEY,
            user_id UUID NOT NULL UNIQUE REFERENCES users(id),
            character JSONB NOT NULL,
            data JSONB NOT NULL,
            inventory JSONB NOT NULL,
            wallet JSONB NOT NULL,
            town JSONB,
            server_state JSONB NOT NULL DEFAULT '{}'::jsonb,
            source_alt_uuid UUID);
        CREATE TABLE character_versions (
            id UUID PRIMARY KEY,
            character_id UUID NOT NULL,
            user_id UUID NOT NULL,
            source_alt_uuid UUID,
            name TEXT NOT NULL DEFAULT '',
            level INTEGER NOT NULL DEFAULT 0,
            character JSONB NOT NULL,
            data JSONB NOT NULL,
            inventory JSONB NOT NULL,
            wallet JSONB NOT NULL,
            town JSONB,
            server_state JSONB NOT NULL,
            reason TEXT NOT NULL DEFAULT 'import',
            saved_at BIGINT NOT NULL);
        CREATE TABLE device_bindings (
            device_id TEXT PRIMARY KEY,
            user_id UUID,
            last_seen TIMESTAMPTZ NOT NULL DEFAULT now(),
            bound_at TIMESTAMPTZ,
            active_alt_uuid UUID);
    ";

    async fn fixture() -> Option<AsyncPgConnection> {
        let url = std::env::var("TEST_DATABASE_URL").ok()?;
        let mut conn = AsyncPgConnection::establish(&url)
            .await
            .expect("TEST_DATABASE_URL is set but unreachable");
        conn.begin_test_transaction().await.unwrap();
        let schema = format!("t{}", Uuid::new_v4().simple());
        conn.batch_execute(&format!(
            "CREATE SCHEMA {schema}; SET LOCAL search_path TO {schema};"
        ))
        .await
        .unwrap();
        conn.batch_execute(SCHEMA).await.unwrap();
        crate::testchar::apply_migration_for_tests(&mut conn).await;
        for ddl in [
            include_str!("../../migrations/2026-09-12-000000-0000_add_arena_ai_mimics/up.sql"),
            include_str!("../../migrations/2026-11-16-000000-0000_unique_character_names/up.sql"),
            include_str!(
                "../../migrations/2026-11-16-000001-0000_unique_names_holder_check/up.sql"
            ),
            include_str!("../../migrations/2026-11-16-000002-0000_ai_copy_users/up.sql"),
        ] {
            conn.batch_execute(ddl).await.unwrap();
        }
        Some(conn)
    }

    macro_rules! db {
        () => {
            match fixture().await {
                Some(c) => c,
                None => {
                    eprintln!("SKIP: TEST_DATABASE_URL unset — arena-alt AI mimic NOT verified");
                    return;
                }
            }
        };
    }

    const DATA: &str = r#"{"customization":{"CharacterUID":"male-breton"}}"#;
    const INVENTORY: &str = r#"{"loadout":{"equippedItems":{"417e79de-c810-42f8-8273-f9759df6ae25":{"item":"sword"}}}}"#;

    /// Tracker #977: armour with no weapon is refused like an empty loadout. No
    /// database needed — this is the rule itself.
    #[test]
    fn presentable_needs_a_weapon_not_just_armour() {
        let data: Value = serde_json::from_str(DATA).unwrap();
        let armed: Value = serde_json::from_str(INVENTORY).unwrap();
        let armour_only: Value = serde_json::json!({"loadout": {"equippedItems": {
            "897a600c-91d6-4449-af09-173da88a907e": {"item": "chest"},
            "48021ab1-a1a6-487b-80a4-ca472a4d0c77": {"item": "helmet"},
        }}});
        assert!(presentable(&data, &armed));
        assert!(!presentable(&data, &armour_only));
        assert!(!presentable(
            &data,
            &serde_json::json!({"loadout": {"equippedItems": {}}})
        ));
    }

    async fn exec(conn: &mut AsyncPgConnection, sql: String) {
        conn.batch_execute(&sql).await.unwrap();
    }

    /// An owner whose live row holds `live_alt`, named `name`.
    async fn seed_owner(conn: &mut AsyncPgConnection, name: &str, live_alt: Uuid) -> (Uuid, Uuid) {
        let (owner, cid) = (Uuid::new_v4(), Uuid::new_v4());
        exec(
            conn,
            format!(
                "INSERT INTO users VALUES ('{owner}', '{}', '{{}}');
                 INSERT INTO characters (id, user_id, character, data, inventory, wallet, town, source_alt_uuid)
                 VALUES ('{cid}', '{owner}', '{{\"name\":\"{name}\",\"level\":48}}', '{DATA}',
                         '{INVENTORY}', '{{\"gold\":500}}', '{{\"t\":1}}', '{live_alt}');",
                Uuid::new_v4()
            ),
        )
        .await;
        (owner, cid)
    }

    async fn seed_version(
        conn: &mut AsyncPgConnection,
        owner: Uuid,
        alt: Uuid,
        name: &str,
        level: i32,
        saved_at: i64,
    ) {
        exec(
            conn,
            format!(
                "INSERT INTO character_versions (id, character_id, user_id, source_alt_uuid, name, level,
                    character, data, inventory, wallet, town, server_state, saved_at)
                 VALUES ('{}', '{}', '{owner}', '{alt}', '{name}', {level},
                    '{{\"name\":\"{name}\",\"level\":{level}}}', '{DATA}', '{INVENTORY}', '{{}}', NULL, '{{}}', {saved_at});",
                Uuid::new_v4(),
                Uuid::new_v4()
            ),
        )
        .await;
    }

    #[derive(diesel::QueryableByName, Debug, PartialEq)]
    struct Row {
        #[diesel(sql_type = diesel::sql_types::Uuid)]
        id: Uuid,
        #[diesel(sql_type = diesel::sql_types::Text)]
        character: String,
        #[diesel(sql_type = diesel::sql_types::Text)]
        wallet: String,
        #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
        source_alt_uuid: Option<Uuid>,
    }

    async fn row_of(conn: &mut AsyncPgConnection, user: Uuid) -> Option<Row> {
        diesel::sql_query(
            "SELECT id, character::text AS character, wallet::text AS wallet, source_alt_uuid \
             FROM characters WHERE user_id = $1",
        )
        .bind::<diesel::sql_types::Uuid, _>(user)
        .get_result(conn)
        .await
        .optional()
        .unwrap()
    }

    #[derive(diesel::QueryableByName)]
    struct N {
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        n: i64,
    }

    async fn roster_has(conn: &mut AsyncPgConnection, character: Uuid) -> bool {
        diesel::sql_query("SELECT COUNT(*) AS n FROM arena_ai_mimics WHERE character_id = $1")
            .bind::<diesel::sql_types::Uuid, _>(character)
            .get_result::<N>(conn)
            .await
            .unwrap()
            .n
            > 0
    }

    fn req(owner: Uuid, alt: Uuid, mimic: Uuid, enabled: bool) -> ArenaAltAiMimicRequest {
        ArenaAltAiMimicRequest {
            owner_user_id: owner,
            alt_uuid: alt,
            mimic_user_id: mimic,
            enabled,
        }
    }

    #[tokio::test]
    async fn enabling_copies_the_live_alt_into_an_ai_account_and_never_touches_the_original() {
        let mut c = db!();
        let alt = Uuid::new_v4();
        let (owner, live_id) = seed_owner(&mut c, "Adventurer", alt).await;
        let before = row_of(&mut c, owner).await.unwrap();
        let mimic = Uuid::new_v4();
        // The registry's commit-time check, now: a second "Adventurer" that was
        // not recorded as an AI copy first would be refused here.
        exec(&mut c, "SET CONSTRAINTS ALL IMMEDIATE".to_string()).await;

        let out = apply_arena_alt_ai_mimic(&mut c, &[], &req(owner, alt, mimic, true))
            .await
            .unwrap();
        assert_eq!(out.copied_from, Some("live"));
        let copy_id = out.character_id.unwrap();

        // A copy: its own account, its own character id, no alt stamp.
        assert_ne!(copy_id, live_id);
        let copy = row_of(&mut c, mimic).await.unwrap();
        assert_eq!(copy.id, copy_id);
        assert_eq!(copy.source_alt_uuid, None);
        assert!(
            copy.character.contains("\"Adventurer\""),
            "{}",
            copy.character
        );
        assert!(copy.wallet.contains("500"));
        // Listed: the copy, never the live row.
        assert!(roster_has(&mut c, copy_id).await);
        assert!(!roster_has(&mut c, live_id).await);
        // The original is byte-for-byte what it was.
        assert_eq!(row_of(&mut c, owner).await.unwrap(), before);
        // The "(AI)" label comes from the account: recorded as an AI copy, so
        // `mark_loadout_as_bot` names it "<name> (AI)" and the bare name stays
        // out of the registry.
        assert!(
            crate::character_names::is_ai_copy_user(&mut c, mimic)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn the_newest_kept_version_is_copied_when_the_alt_is_not_live() {
        let mut c = db!();
        let (owner, _) = seed_owner(&mut c, "Main", Uuid::new_v4()).await;
        let level1 = Uuid::new_v4();
        seed_version(&mut c, owner, level1, "Adventurer", 3, 100).await;
        seed_version(&mut c, owner, level1, "Adventurer", 9, 200).await;
        let mimic = Uuid::new_v4();
        let out = apply_arena_alt_ai_mimic(&mut c, &[], &req(owner, level1, mimic, true))
            .await
            .unwrap();
        assert_eq!(out.copied_from, Some("version"));
        let copy = row_of(&mut c, mimic).await.unwrap();
        assert!(
            copy.character.contains("\"level\": 9"),
            "{}",
            copy.character
        );
    }

    #[tokio::test]
    async fn enabling_twice_refreshes_one_copy_and_one_roster_entry() {
        let mut c = db!();
        let alt = Uuid::new_v4();
        let (owner, live_id) = seed_owner(&mut c, "Adventurer", alt).await;
        let mimic = Uuid::new_v4();
        let first = apply_arena_alt_ai_mimic(&mut c, &[], &req(owner, alt, mimic, true))
            .await
            .unwrap();
        exec(
            &mut c,
            format!("UPDATE characters SET wallet = '{{\"gold\":900}}' WHERE id = '{live_id}'"),
        )
        .await;
        let second = apply_arena_alt_ai_mimic(&mut c, &[], &req(owner, alt, mimic, true))
            .await
            .unwrap();
        assert_eq!(first.character_id, second.character_id);
        assert!(row_of(&mut c, mimic).await.unwrap().wallet.contains("900"));
        let n = diesel::sql_query("SELECT COUNT(*) AS n FROM arena_ai_mimics")
            .get_result::<N>(&mut c)
            .await
            .unwrap()
            .n;
        assert_eq!(n, 1);
    }

    #[tokio::test]
    async fn disabling_takes_the_copy_off_the_roster_and_leaves_the_original() {
        let mut c = db!();
        let alt = Uuid::new_v4();
        let (owner, _) = seed_owner(&mut c, "Adventurer", alt).await;
        let before = row_of(&mut c, owner).await.unwrap();
        let mimic = Uuid::new_v4();
        let on = apply_arena_alt_ai_mimic(&mut c, &[], &req(owner, alt, mimic, true))
            .await
            .unwrap();
        let off = apply_arena_alt_ai_mimic(&mut c, &[], &req(owner, alt, mimic, false))
            .await
            .unwrap();
        assert!(!off.enabled);
        assert!(!roster_has(&mut c, on.character_id.unwrap()).await);
        assert_eq!(row_of(&mut c, owner).await.unwrap(), before);
        // Idempotent: disabling again, or an account that never had a copy.
        apply_arena_alt_ai_mimic(&mut c, &[], &req(owner, alt, mimic, false))
            .await
            .unwrap();
        apply_arena_alt_ai_mimic(&mut c, &[], &req(owner, alt, Uuid::new_v4(), false))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn refuses_to_write_into_the_owners_or_another_players_account() {
        let mut c = db!();
        let alt = Uuid::new_v4();
        let (owner, _) = seed_owner(&mut c, "Adventurer", alt).await;
        let (player, player_cid) = seed_owner(&mut c, "Someone", Uuid::new_v4()).await;
        let player_before = row_of(&mut c, player).await.unwrap();

        let e = apply_arena_alt_ai_mimic(&mut c, &[], &req(owner, alt, owner, true))
            .await
            .unwrap_err();
        assert_eq!(e.error_code(), MIMIC_IS_OWNER);
        for enabled in [true, false] {
            let e = apply_arena_alt_ai_mimic(&mut c, &[], &req(owner, alt, player, enabled))
                .await
                .unwrap_err();
            assert_eq!(e.error_code(), MIMIC_ACCOUNT_NOT_A_COPY);
        }
        assert_eq!(row_of(&mut c, player).await.unwrap(), player_before);
        assert!(!roster_has(&mut c, player_cid).await);
    }

    #[tokio::test]
    async fn an_alt_the_owner_does_not_hold_is_not_found() {
        let mut c = db!();
        let (owner, _) = seed_owner(&mut c, "Adventurer", Uuid::new_v4()).await;
        // Another player's alt: held, but not by this owner.
        let theirs = Uuid::new_v4();
        let (_other, _) = seed_owner(&mut c, "Other", theirs).await;
        let mimic = Uuid::new_v4();
        let e = apply_arena_alt_ai_mimic(&mut c, &[], &req(owner, theirs, mimic, true))
            .await
            .unwrap_err();
        assert_eq!(e.error_code(), MIMIC_NO_SUCH_ALT);
        assert!(row_of(&mut c, mimic).await.is_none());
    }

    #[tokio::test]
    async fn an_unarmed_or_faceless_character_is_refused_not_listed() {
        let mut c = db!();
        let alt = Uuid::new_v4();
        let (owner, live_id) = seed_owner(&mut c, "Adventurer", alt).await;
        let mimic = Uuid::new_v4();
        for set in [
            "inventory = '{\"loadout\":{\"equippedItems\":{}}}'",
            "inventory = '{\"loadout\":{\"equippedItems\":{\"897a600c-91d6-4449-af09-173da88a907e\":{}}}}'",
            "data = '{}'",
        ] {
            exec(
                &mut c,
                format!("UPDATE characters SET {set} WHERE id = '{live_id}'"),
            )
            .await;
            let e = apply_arena_alt_ai_mimic(&mut c, &[], &req(owner, alt, mimic, true))
                .await
                .unwrap_err();
            assert_eq!(e.error_code(), MIMIC_NOT_PRESENTABLE);
        }
        assert!(row_of(&mut c, mimic).await.is_none());
    }

    #[tokio::test]
    async fn a_test_character_never_becomes_an_ai() {
        let mut c = db!();
        let alt = Uuid::new_v4();
        let (owner, _) = seed_owner(&mut c, "Adventurer", alt).await;
        exec(&mut c, format!("INSERT INTO test_characters (alt_uuid, user_id, marked_by) VALUES ('{alt}', '{owner}', 'test')")).await;
        let mimic = Uuid::new_v4();
        let e = apply_arena_alt_ai_mimic(&mut c, &[], &req(owner, alt, mimic, true))
            .await
            .unwrap_err();
        assert_eq!(e.error_code(), MIMIC_TEST_ALT);
        assert!(row_of(&mut c, mimic).await.is_none());
    }
}
