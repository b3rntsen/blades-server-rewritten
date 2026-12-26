//! The new-app world (owner decision C, 2026-12-25).
//!
//! Players may sign in to this server from the new app (client6) with the
//! character they already have. The owner's rule: *"people loading in in new
//! app first time creates a copy of the character at that time, then everything
//! is a separate data world"*. Nothing a new-app session does may change what the
//! original client plays with.
//!
//! # How the separation works
//!
//! Not by a second copy of every code path. The game state lives in plain
//! Postgres tables that the code names unqualified (`characters`, `quests`,
//! `arena_match_results`, ...). The new world is a second schema, `newapp`,
//! holding a table of the same shape for every per-player table in `public`
//! (migration `2026-12-25-000000-0000_new_app_world`, `newapp_ensure_schema()`).
//! A connection whose `search_path` is `newapp, public` therefore reads and
//! writes the copies, while the few tables shared by both worlds (accounts,
//! sessions, season calendar, admin config: `newapp_shared_tables()`) exist only
//! in `public` and resolve there.
//!
//! [`DbPool`](crate::DbPool) holds two bb8 pools. [`DbPool::get`](crate::DbPool::get)
//! hands out a connection of the realm of the CURRENT TASK ([`current`]), which
//! the request middleware sets for the whole handler with [`scope`]. Background
//! work started from a handler keeps its realm through [`spawn`] /
//! [`spawn_local`]; long-lived workers (the arena economy writer, the matchmaker)
//! carry the realm on the work item and re-enter it explicitly.
//!
//! # Which session is a new-app session
//!
//! The new app sends [`NEW_APP_HEADER`] (`X-Newblades-Client: client6/<build>`) on
//! every request. The retail client cannot send a header it was never built with,
//! so no Bethesda client lands in the new world by accident. Sending it on
//! purpose only moves the sender into the new world, where nothing they do
//! reaches the real one. Once a session has been seen with the marker it stays a
//! new-app session ([`crate::session::Session::mark_new_app`]), so a request that
//! forgets the header (the matchmaking API) cannot leak into the real world.
//!
//! Everything is behind [`NEW_APP_ENV`] (default OFF): with it off no request is
//! ever placed in the new world and the second pool is never built.

use std::collections::HashSet;
use std::future::Future;
use std::sync::{Mutex, OnceLock};

use uuid::Uuid;

/// The env switch. `1`/`true`/`on`/`yes` enables the new-app world.
pub const NEW_APP_ENV: &str = "NEW_APP_WORLD";

/// The header the new app sends on every request, value `client6/<build>`.
pub const NEW_APP_HEADER: &str = "x-newblades-client";

/// Which data world a piece of work belongs to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Realm {
    /// The real world: what the original (Bethesda) client plays with.
    #[default]
    Real,
    /// The new app's separate world (schema `newapp`).
    NewApp,
}

impl Realm {
    pub fn as_str(self) -> &'static str {
        match self {
            Realm::Real => "real",
            Realm::NewApp => "new_app",
        }
    }

    pub fn is_new_app(self) -> bool {
        self == Realm::NewApp
    }
}

tokio::task_local! {
    static REALM: Realm;
}

/// The realm of the running task: [`Realm::Real`] outside any [`scope`].
pub fn current() -> Realm {
    REALM.try_with(|r| *r).unwrap_or_default()
}

/// Run `fut` in `realm`: every [`crate::DbPool::get`] inside it hands out a
/// connection of that world.
pub async fn scope<F: Future>(realm: Realm, fut: F) -> F::Output {
    REALM.scope(realm, fut).await
}

/// `tokio::spawn`, keeping the caller's realm. A bare `tokio::spawn` from a
/// new-app handler would run its database work in the REAL world.
pub fn spawn<F>(fut: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let realm = current();
    tokio::spawn(REALM.scope(realm, fut))
}

/// `actix_web::rt::spawn` (a local task), keeping the caller's realm.
pub fn spawn_local<F>(fut: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + 'static,
    F::Output: 'static,
{
    let realm = current();
    actix_web::rt::spawn(REALM.scope(realm, fut))
}

/// Is the new-app world switched on ([`NEW_APP_ENV`])? Read once.
pub fn enabled() -> bool {
    mode() == Mode::On
}

/// Is the new app shut out ([`NEW_APP_ENV`]`=closed`)? Read once.
pub fn closed() -> bool {
    mode() == Mode::Closed
}

/// What [`NEW_APP_ENV`] asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Unset / `0`: no new world; every request, client6's too, is real.
    Off,
    /// `1`: client6 sessions play in the new world.
    On,
    /// `closed`: no new world, AND a client6 request (or a session that was a
    /// new-app session) is refused with 503 instead of being served from the
    /// real world. The rollback once the app has been handed out: `Off` would
    /// let testers' play land on their real characters.
    Closed,
}

fn mode() -> Mode {
    static M: OnceLock<Mode> = OnceLock::new();
    *M.get_or_init(|| env_mode(std::env::var(NEW_APP_ENV).ok().as_deref()))
}

fn env_mode(v: Option<&str>) -> Mode {
    match v.map(|v| v.trim().to_ascii_lowercase()) {
        Some(v) if v == "closed" => Mode::Closed,
        Some(v) if env_flag(Some(&v)) => Mode::On,
        _ => Mode::Off,
    }
}

fn env_flag(v: Option<&str>) -> bool {
    v.map(|v| matches!(v.trim(), "1" | "true" | "on" | "yes"))
        .unwrap_or(false)
}

/// Must this request be refused? Only in [`Mode::Closed`], and only for the
/// new app: its marker on the request, or a session that was a new-app one.
pub fn refused(closed: bool, request_marked: bool, session_marked: bool) -> bool {
    closed && (request_marked || session_marked)
}

/// Does this request carry the new app's marker? Only a `client6...` value
/// counts, so a stray or empty header is not a marker.
pub fn request_marks_new_app(headers: &actix_web::http::header::HeaderMap) -> bool {
    headers
        .get(NEW_APP_HEADER)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().to_ascii_lowercase().starts_with("client6"))
}

/// The same marker as a query parameter, `?nb_client=client6%2F<build>`: a
/// browser WebSocket cannot set headers, so client6's WebGL build puts it on the
/// socket URL (`ClientMarker.SocketUrl`). Only a `client6...` value counts.
pub fn query_marks_new_app(query: &str) -> bool {
    query.split('&').any(|kv| {
        kv.split_once('=').is_some_and(|(k, v)| {
            k == NEW_APP_QUERY && v.trim().to_ascii_lowercase().starts_with("client6")
        })
    })
}

/// The query-parameter twin of [`NEW_APP_HEADER`].
pub const NEW_APP_QUERY: &str = "nb_client";

/// The realm a request runs in. `enabled` is [`enabled`]; with it off the answer
/// is always [`Realm::Real`], whatever the request says.
pub fn realm_for(enabled: bool, request_marked: bool, session_marked: bool) -> Realm {
    if enabled && (request_marked || session_marked) {
        Realm::NewApp
    } else {
        Realm::Real
    }
}

/// The world a live session counts in for the one-session rule
/// ([`crate::session::claim_account_for_this_device`]), or `None` when the rule
/// spans every session of the account.
///
/// Owner, 2026-12-26: *"The two worlds and alts are separate, so they can be
/// signed into both apps at the same time, even active at the same time."* So
/// while the new world is ON (`enabled`), a sign-in only displaces the account's
/// other sessions of ITS world: client6 and the retail app each keep one live
/// session. While it is off (or `closed`) every session plays the real world,
/// so two of them would be two clients writing the same characters, and the
/// rule spans all of them, as it did before.
pub fn session_scope(enabled: bool, session_new_app: bool) -> Option<Realm> {
    enabled.then_some(if session_new_app {
        Realm::NewApp
    } else {
        Realm::Real
    })
}

/// [`session_scope`] with the process's own switch.
pub fn current_session_scope(session_new_app: bool) -> Option<Realm> {
    session_scope(enabled(), session_new_app)
}

/// Does a session (its sticky new-app mark) fall inside `scope`?
pub fn session_in_scope(scope: Option<Realm>, session_new_app: bool) -> bool {
    match scope {
        None => true,
        Some(r) => r.is_new_app() == session_new_app,
    }
}

/// The key one account's arena state is held under IN ONE WORLD: its queued
/// ticket and pre-fight cooldown (`ActiveTickets`), the fighter slot a match
/// reserved for it, the IPs it was seen at and the arena socket cap.
///
/// With both apps active at once, one account can search, or fight, in both
/// worlds at the same moment. Keyed by the bare account id, the second search
/// was handed the first world's ticket, and a client6 arena socket could resume
/// the retail match's slot. The real world keeps the account id itself, so
/// nothing retail sees changes; the new world uses a derived id. It is a
/// version-8 UUID, so it can never equal an account id (those are v4/v7). The
/// derivation only overwrites the version and variant bits, which every v4 id
/// shares, so two v4 accounts never derive the same one.
pub fn world_account(user_id: Uuid, realm: Realm) -> Uuid {
    match realm {
        Realm::Real => user_id,
        Realm::NewApp => {
            let mut b = *user_id.as_bytes();
            for (x, m) in b.iter_mut().zip(WORLD_ACCOUNT_MASK) {
                *x ^= m;
            }
            Uuid::new_v8(b)
        }
    }
}

const WORLD_ACCOUNT_MASK: [u8; 16] = *b"newapp-world-key";

/// The device key a sign-in in `realm` binds and looks up (`device_bindings`).
///
/// The bindings table is shared by both worlds, but a binding means "this
/// device opens as this account", and the two apps are separate clients: a
/// client6 sign-in with an alt must not move the binding the retail app on the
/// same phone opens with, and the other way round. So a new-world key carries a
/// prefix and never equals a retail key, whatever id the two apps report.
pub fn world_device_key(realm: Realm, device_id: String) -> String {
    match realm {
        Realm::Real => device_id,
        Realm::NewApp => format!("{NEW_APP_DEVICE_PREFIX}{device_id}"),
    }
}

/// The prefix of a new-world device key ([`world_device_key`]). Passes the
/// device-id character rules (`[A-Za-z0-9_-]`).
pub const NEW_APP_DEVICE_PREFIX: &str = "client6-";

/// Accounts whose real data has already been copied into the new world in this
/// process, so the copy check is one hash lookup per request after the first.
/// A wipe of the new world (`newapp_wipe()`) must be followed by a restart of
/// arena-server, which empties this.
fn copied() -> &'static Mutex<HashSet<Uuid>> {
    static C: OnceLock<Mutex<HashSet<Uuid>>> = OnceLock::new();
    C.get_or_init(Default::default)
}

/// Make sure `user_id`'s real characters have been copied into the new world.
/// The first new-app request of an account copies everything it owns at that
/// moment (`newapp_copy_user`); every later one is a no-op. Idempotent in the
/// database too (`newapp.world_copies`), so two racing requests copy once.
pub async fn ensure_world(pool: &crate::DbPool, user_id: Uuid) -> Result<(), anyhow::Error> {
    if copied().lock().unwrap().contains(&user_id) {
        return Ok(());
    }
    use diesel_async::RunQueryDsl;
    #[derive(diesel::QueryableByName)]
    struct Copied {
        #[diesel(sql_type = diesel::sql_types::Bool)]
        copied: bool,
    }
    // The function lives in `public` and runs as its owner, so either world's
    // connection can call it; take the real one so the call never depends on
    // the new world's search path.
    let mut conn = pool.get_in(Realm::Real).await?;
    let row: Copied = diesel::sql_query("SELECT public.newapp_copy_user($1) AS copied")
        .bind::<diesel::sql_types::Uuid, _>(user_id)
        .get_result(&mut conn)
        .await?;
    if row.copied {
        log::info!("new-app world: copied account {user_id}'s characters into the new world");
    }
    copied().lock().unwrap().insert(user_id);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_session_rule_is_per_world_only_while_the_world_is_on() {
        assert_eq!(session_scope(true, true), Some(Realm::NewApp));
        assert_eq!(session_scope(true, false), Some(Realm::Real));
        // Off / closed: every session plays the real world, one rule for all.
        assert_eq!(session_scope(false, true), None);
        assert_eq!(session_scope(false, false), None);
        assert!(session_in_scope(None, true) && session_in_scope(None, false));
        assert!(session_in_scope(Some(Realm::NewApp), true));
        assert!(!session_in_scope(Some(Realm::NewApp), false));
        assert!(!session_in_scope(Some(Realm::Real), true));
    }

    #[test]
    fn a_world_account_is_the_account_itself_in_the_real_world_only() {
        let u = Uuid::new_v4();
        assert_eq!(world_account(u, Realm::Real), u, "retail keys are unchanged");
        let n = world_account(u, Realm::NewApp);
        assert_ne!(n, u);
        assert_eq!(n, world_account(u, Realm::NewApp), "stable");
        assert_eq!(n.get_version_num(), 8, "never a v4/v7 account id");
        let v = Uuid::now_v7();
        assert_ne!(world_account(v, Realm::NewApp), v);
        // Two accounts never share a new-world key.
        let keys: HashSet<Uuid> = (0..2000)
            .map(|_| world_account(Uuid::new_v4(), Realm::NewApp))
            .collect();
        assert_eq!(keys.len(), 2000);
    }

    #[test]
    fn a_new_world_device_key_never_equals_a_retail_one() {
        let id = "0123456789abcdef0123".to_string();
        assert_eq!(world_device_key(Realm::Real, id.clone()), id);
        let k = world_device_key(Realm::NewApp, id.clone());
        assert_ne!(k, id);
        assert!(k.starts_with(NEW_APP_DEVICE_PREFIX) && k.ends_with(&id));
        assert!(
            k.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "still a plausible device id"
        );
    }

    #[test]
    fn flag_off_never_places_a_request_in_the_new_world() {
        for (h, s) in [(false, false), (true, false), (false, true), (true, true)] {
            assert_eq!(
                realm_for(false, h, s),
                Realm::Real,
                "header {h} session {s}"
            );
        }
    }

    #[test]
    fn the_socket_query_parameter_is_a_marker_too() {
        assert!(query_marks_new_app("nb_client=client6%2F1.0"));
        assert!(query_marks_new_app("a=1&nb_client=client6%2Fdev&t=x"));
        assert!(query_marks_new_app("nb_client=Client6"));
        // Controls: another key, another value, an empty value, no query.
        assert!(!query_marks_new_app("nb_clientx=client6%2F1.0"));
        assert!(!query_marks_new_app("nb_client=retail"));
        assert!(!query_marks_new_app("nb_client="));
        assert!(!query_marks_new_app("client6"));
        assert!(!query_marks_new_app(""));
    }

    #[test]
    fn flag_on_needs_the_marker_on_the_request_or_the_session() {
        assert_eq!(
            realm_for(true, false, false),
            Realm::Real,
            "retail stays real"
        );
        assert_eq!(realm_for(true, true, false), Realm::NewApp);
        assert_eq!(
            realm_for(true, false, true),
            Realm::NewApp,
            "a marked session stays new-app on a request without the header"
        );
    }

    #[test]
    fn only_a_client6_value_is_a_marker() {
        use actix_web::http::header::{HeaderMap, HeaderName, HeaderValue};
        let with = |v: &str| {
            let mut h = HeaderMap::new();
            h.insert(
                HeaderName::from_static(NEW_APP_HEADER),
                HeaderValue::from_str(v).unwrap(),
            );
            h
        };
        assert!(request_marks_new_app(&with("client6/0.9.1")));
        assert!(request_marks_new_app(&with("Client6")));
        assert!(!request_marks_new_app(&with("")));
        assert!(!request_marks_new_app(&with("retail")));
        assert!(!request_marks_new_app(&HeaderMap::new()));
    }

    #[test]
    fn env_mode_values() {
        assert_eq!(env_mode(None), Mode::Off);
        assert_eq!(env_mode(Some("0")), Mode::Off);
        assert_eq!(env_mode(Some("")), Mode::Off);
        assert_eq!(env_mode(Some("1")), Mode::On);
        assert_eq!(env_mode(Some(" on ")), Mode::On);
        assert_eq!(env_mode(Some("closed")), Mode::Closed);
        assert_eq!(env_mode(Some(" CLOSED ")), Mode::Closed);
        // A typo is OFF, never ON: it must not open the new world by accident.
        assert_eq!(env_mode(Some("close")), Mode::Off);
    }

    #[test]
    fn closed_refuses_only_the_new_app() {
        assert!(refused(true, true, false), "client6 request");
        assert!(
            refused(true, false, true),
            "an old new-app session without the header"
        );
        assert!(
            !refused(true, false, false),
            "retail keeps playing while closed"
        );
        for (h, s) in [(false, false), (true, false), (false, true), (true, true)] {
            assert!(
                !refused(false, h, s),
                "not closed: nothing refused ({h} {s})"
            );
        }
    }

    #[test]
    fn env_flag_values() {
        assert!(!env_flag(None));
        assert!(!env_flag(Some("0")));
        assert!(!env_flag(Some("")));
        assert!(env_flag(Some("1")));
        assert!(env_flag(Some(" on ")));
    }

    #[tokio::test]
    async fn realm_is_task_scoped_and_survives_realm_spawn_but_not_a_bare_spawn() {
        assert_eq!(current(), Realm::Real);
        scope(Realm::NewApp, async {
            assert_eq!(current(), Realm::NewApp);
            assert_eq!(spawn(async { current() }).await.unwrap(), Realm::NewApp);
            // The control: a bare tokio::spawn loses it — why every spawn goes
            // through `realm::spawn`.
            assert_eq!(
                tokio::spawn(async { current() }).await.unwrap(),
                Realm::Real
            );
        })
        .await;
        assert_eq!(current(), Realm::Real);
    }

    /// With the flag on but no new-app pool (the schema could not be prepared),
    /// a new-app request gets NO connection — never a real one.
    #[tokio::test]
    async fn a_new_app_request_without_a_new_app_pool_fails_closed() {
        let manager = diesel_async::pooled_connection::AsyncDieselConnectionManager::<
            diesel_async::AsyncPgConnection,
        >::new("postgres://127.0.0.1:1/none");
        let pool: crate::DbPool = bb8::Pool::builder()
            .max_size(1)
            .connection_timeout(std::time::Duration::from_millis(200))
            .build_unchecked(manager)
            .into();
        assert!(!pool.has_new_app());
        assert!(scope(Realm::NewApp, pool.get()).await.is_err());
    }

    /// The session a client6 sign-in mints is a new-app session from its first
    /// moment (`session::persist_session`), even when the database is down: the
    /// mark is set before anything can fail. Control: the same sign-in in the
    /// real world mints a real session.
    #[tokio::test]
    async fn a_session_minted_by_a_new_app_request_is_new_app_from_the_start() {
        let manager = diesel_async::pooled_connection::AsyncDieselConnectionManager::<
            diesel_async::AsyncPgConnection,
        >::new("postgres://127.0.0.1:1/none");
        let pool: crate::DbPool = bb8::Pool::builder()
            .max_size(1)
            .connection_timeout(std::time::Duration::from_millis(200))
            .build_unchecked(manager)
            .into();
        for (realm, want) in [(Realm::NewApp, true), (Realm::Real, false)] {
            let session = crate::session::Session::new(
                Uuid::new_v4(),
                Uuid::new_v4(),
                std::time::Duration::from_secs(60),
            );
            scope(
                realm,
                crate::session::persist_session(&pool, Uuid::new_v4(), &session),
            )
            .await;
            assert_eq!(session.is_new_app(), want, "{realm:?}");
        }
    }
}

/// The new world's SQL (migration `2026-12-25-000000-0000_new_app_world`) against
/// a real Postgres: copy on first sign-in, the realm's writes land in the copy,
/// and a wipe empties the new world without touching the real one. Needs
/// `TEST_DATABASE_URL` pointing at an EMPTY database (it builds its own `public`
/// tables inside a rolled-back transaction); skips otherwise.
#[cfg(test)]
mod world_sql_tests {
    use diesel::sql_types::{BigInt, Bool, Integer, Text, Uuid as SqlUuid};
    use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl, SimpleAsyncConnection};
    use uuid::Uuid;

    const MIGRATION: &str =
        include_str!("../../migrations/2026-12-25-000000-0000_new_app_world/up.sql");
    const MIGRATION_FIXES: &str =
        include_str!("../../migrations/2026-12-26-000000-0000_new_app_world_copy_fixes/up.sql");

    #[derive(diesel::QueryableByName)]
    struct N {
        #[diesel(sql_type = BigInt)]
        n: i64,
    }
    #[derive(diesel::QueryableByName)]
    struct B {
        #[diesel(sql_type = Bool)]
        b: bool,
    }
    #[derive(diesel::QueryableByName)]
    struct I {
        #[diesel(sql_type = Integer)]
        i: i32,
    }
    #[derive(diesel::QueryableByName)]
    struct T {
        #[diesel(sql_type = Text)]
        t: String,
    }

    async fn count(c: &mut AsyncPgConnection, sql: &str) -> i64 {
        diesel::sql_query(sql).get_result::<N>(c).await.unwrap().n
    }

    async fn text(c: &mut AsyncPgConnection, sql: &str) -> String {
        diesel::sql_query(sql).get_result::<T>(c).await.unwrap().t
    }

    /// A digest of every row of every real (public) table, to prove "untouched".
    async fn public_digest(c: &mut AsyncPgConnection) -> String {
        text(
            c,
            "SELECT md5(string_agg(x, '|' ORDER BY x)) AS t FROM ( \
               SELECT 'u' || u::text AS x FROM public.users u \
               UNION ALL SELECT 'c' || c::text FROM public.characters c \
               UNION ALL SELECT 'q' || q::text FROM public.quests q \
               UNION ALL SELECT 'r' || r::text FROM public.arena_match_results r \
               UNION ALL SELECT 'g' || g::text FROM public.guild_members g \
               UNION ALL SELECT 's' || s::text FROM public.arena_seasons s) all_rows",
        )
        .await
    }

    async fn fixture() -> Option<AsyncPgConnection> {
        let url = std::env::var("TEST_DATABASE_URL").ok()?;
        let mut c = AsyncPgConnection::establish(&url)
            .await
            .expect("TEST_DATABASE_URL is set but unreachable");
        let occupied: B = diesel::sql_query(
            "SELECT to_regclass('public.characters') IS NOT NULL \
                 OR to_regnamespace('newapp') IS NOT NULL AS b",
        )
        .get_result(&mut c)
        .await
        .unwrap();
        if occupied.b {
            eprintln!(
                "SKIP: TEST_DATABASE_URL is not an empty database — new-app world SQL NOT verified"
            );
            return None;
        }
        c.begin_test_transaction().await.unwrap();
        c.batch_execute(
            "CREATE TABLE public.users (id UUID PRIMARY KEY, name TEXT); \
             CREATE TABLE public.sessions (session_id UUID PRIMARY KEY, user_id UUID NOT NULL); \
             CREATE TABLE public.arena_seasons (id UUID PRIMARY KEY, status TEXT NOT NULL); \
             CREATE TABLE public.characters (id UUID PRIMARY KEY, user_id UUID NOT NULL, \
                 character JSONB NOT NULL, source_alt_uuid UUID); \
             CREATE UNIQUE INDEX characters_name ON public.characters ((character->>'name')); \
             CREATE TABLE public.quests (id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY, \
                 character_id UUID NOT NULL, data JSONB NOT NULL DEFAULT '{}'); \
             CREATE TABLE public.arena_match_results (id UUID PRIMARY KEY, character_id UUID NOT NULL, \
                 win BOOLEAN NOT NULL, trophy_delta BIGINT NOT NULL DEFAULT 0); \
             CREATE TABLE public.guild_members (character_id UUID PRIMARY KEY, guild_id TEXT NOT NULL);",
        )
        .await
        .unwrap();
        c.batch_execute(MIGRATION).await.unwrap();
        c.batch_execute(MIGRATION_FIXES).await.unwrap();
        Some(c)
    }

    async fn seed(c: &mut AsyncPgConnection, name: &str) -> (Uuid, Uuid) {
        let (user, ch) = (Uuid::new_v4(), Uuid::new_v4());
        diesel::sql_query("INSERT INTO public.users VALUES ($1, $2)")
            .bind::<SqlUuid, _>(user)
            .bind::<Text, _>(name)
            .execute(c)
            .await
            .unwrap();
        diesel::sql_query(
            "INSERT INTO public.characters VALUES ($1, $2, jsonb_build_object('name', $3::text, 'pvpTrophies', 500))",
        )
        .bind::<SqlUuid, _>(ch)
        .bind::<SqlUuid, _>(user)
        .bind::<Text, _>(name)
        .execute(c)
        .await
        .unwrap();
        diesel::sql_query("INSERT INTO public.quests (character_id) VALUES ($1)")
            .bind::<SqlUuid, _>(ch)
            .execute(c)
            .await
            .unwrap();
        diesel::sql_query("INSERT INTO public.arena_match_results VALUES ($1, $2, true, 20)")
            .bind::<SqlUuid, _>(Uuid::new_v4())
            .bind::<SqlUuid, _>(ch)
            .execute(c)
            .await
            .unwrap();
        diesel::sql_query("INSERT INTO public.guild_members VALUES ($1, 'g1')")
            .bind::<SqlUuid, _>(ch)
            .execute(c)
            .await
            .unwrap();
        (user, ch)
    }

    /// One bout of play: the SAME unqualified SQL the server runs.
    async fn play(c: &mut AsyncPgConnection, ch: Uuid) {
        diesel::sql_query(
            "UPDATE characters SET character = jsonb_set(character, '{pvpTrophies}', '999') WHERE id = $1",
        )
        .bind::<SqlUuid, _>(ch)
        .execute(&mut *c)
        .await
        .unwrap();
        diesel::sql_query(
            "INSERT INTO arena_match_results VALUES (gen_random_uuid(), $1, true, 499)",
        )
        .bind::<SqlUuid, _>(ch)
        .execute(&mut *c)
        .await
        .unwrap();
        diesel::sql_query("INSERT INTO quests (character_id) VALUES ($1)")
            .bind::<SqlUuid, _>(ch)
            .execute(&mut *c)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn the_new_world_is_a_copy_that_never_writes_back_and_wipes_alone() {
        let Some(mut c) = fixture().await else {
            eprintln!("SKIP: TEST_DATABASE_URL unset — new-app world SQL NOT verified");
            return;
        };
        diesel::sql_query("INSERT INTO public.arena_seasons VALUES (gen_random_uuid(), 'active')")
            .execute(&mut c)
            .await
            .unwrap();
        let (alice, alice_ch) = seed(&mut c, "Alice").await;
        let (_bob, _) = seed(&mut c, "Bob").await;

        // The mirror: every per-player table, none of the shared ones.
        let made: I = diesel::sql_query("SELECT public.newapp_ensure_schema() AS i")
            .get_result(&mut c)
            .await
            .unwrap();
        assert_eq!(
            made.i, 4,
            "characters, quests, arena_match_results, guild_members"
        );
        for shared in ["users", "sessions", "arena_seasons"] {
            let sql = format!("SELECT to_regclass('newapp.{shared}') IS NULL AS b");
            assert!(
                diesel::sql_query(sql)
                    .get_result::<B>(&mut c)
                    .await
                    .unwrap()
                    .b,
                "{shared} stays shared"
            );
        }

        // First sign-in copies Alice — only Alice, and not her guild seat.
        let copy = |uid: Uuid| {
            diesel::sql_query("SELECT public.newapp_copy_user($1) AS b").bind::<SqlUuid, _>(uid)
        };
        assert!(copy(alice).get_result::<B>(&mut c).await.unwrap().b);
        assert!(
            !copy(alice).get_result::<B>(&mut c).await.unwrap().b,
            "second sign-in: no re-copy"
        );
        assert_eq!(
            count(&mut c, "SELECT count(*) AS n FROM newapp.characters").await,
            1
        );
        assert_eq!(
            count(&mut c, "SELECT count(*) AS n FROM newapp.quests").await,
            1
        );
        assert_eq!(
            count(
                &mut c,
                "SELECT count(*) AS n FROM newapp.arena_match_results"
            )
            .await,
            1
        );
        assert_eq!(
            count(&mut c, "SELECT count(*) AS n FROM newapp.guild_members").await,
            0
        );

        let before = public_digest(&mut c).await;

        // New-app play: the SAME unqualified SQL the server runs, on a connection
        // with the new world's search path (what the new-app pool sets).
        c.batch_execute("SET LOCAL search_path TO newapp, public")
            .await
            .unwrap();
        play(&mut c, alice_ch).await;
        // A brand-new level-1 character made in the app exists only there.
        diesel::sql_query(
            "INSERT INTO characters VALUES (gen_random_uuid(), $1, '{\"name\":\"Newbie\",\"level\":1}')",
        )
        .bind::<SqlUuid, _>(alice)
        .execute(&mut c)
        .await
        .unwrap();
        // Shared tables resolve to the real one from the new world.
        assert_eq!(count(&mut c, "SELECT count(*) AS n FROM users").await, 2);
        assert_eq!(
            text(&mut c, "SELECT character->>'pvpTrophies' AS t FROM newapp.characters WHERE character->>'name' = 'Alice'").await,
            "999"
        );
        c.batch_execute("SET LOCAL search_path TO public")
            .await
            .unwrap();
        assert_eq!(
            public_digest(&mut c).await,
            before,
            "new-app play changed no real row"
        );
        assert_eq!(
            count(
                &mut c,
                "SELECT count(*) AS n FROM public.characters WHERE character->>'name' = 'Newbie'"
            )
            .await,
            0
        );

        // The control: the same statements on a real-world connection DO change
        // the real rows — the search path is what kept them out above.
        play(&mut c, alice_ch).await;
        assert_ne!(
            public_digest(&mut c).await,
            before,
            "control: real-world play is real"
        );
        let real_after_control = public_digest(&mut c).await;

        // A column a later migration adds to the real table reaches the copy.
        c.batch_execute("ALTER TABLE public.characters ADD COLUMN town JSONB DEFAULT '{}'")
            .await
            .unwrap();
        diesel::sql_query("SELECT public.newapp_ensure_schema() AS i")
            .get_result::<I>(&mut c)
            .await
            .unwrap();
        assert_eq!(
            count(&mut c, "SELECT count(*) AS n FROM information_schema.columns WHERE table_schema = 'newapp' AND table_name = 'characters' AND column_name = 'town'").await,
            1
        );
        let real_after_control = {
            // The ALTER changed the digest's row text; re-take it as the baseline.
            let _ = real_after_control;
            public_digest(&mut c).await
        };

        // The wipe: the new world is empty, the real one is byte-identical.
        let wiped: I = diesel::sql_query("SELECT public.newapp_wipe() AS i")
            .get_result(&mut c)
            .await
            .unwrap();
        assert_eq!(wiped.i, 5, "4 mirrored tables + the copy ledger");
        for t in [
            "characters",
            "quests",
            "arena_match_results",
            "guild_members",
            "world_copies",
        ] {
            assert_eq!(
                count(&mut c, &format!("SELECT count(*) AS n FROM newapp.{t}")).await,
                0,
                "{t}"
            );
        }
        assert_eq!(
            public_digest(&mut c).await,
            real_after_control,
            "the wipe touched no real row"
        );
        // After a wipe the next sign-in copies afresh.
        assert!(copy(alice).get_result::<B>(&mut c).await.unwrap().b);
        assert_eq!(
            text(
                &mut c,
                "SELECT character->>'pvpTrophies' AS t FROM newapp.characters"
            )
            .await,
            "999",
            "the fresh copy is the real character as it is NOW (the control changed it)"
        );
    }

    /// The hand-made snapshot tables (`characters_backup_<date>_<why>`, ...) are
    /// mirrored like any unlisted table, but the first sign-in copies none of
    /// their rows. The control: a live table with the same columns is copied.
    #[tokio::test]
    async fn the_copy_skips_snapshot_tables_but_still_separates_them() {
        let Some(mut c) = fixture().await else {
            eprintln!("SKIP: TEST_DATABASE_URL unset — snapshot skip NOT verified");
            return;
        };
        c.batch_execute(
            "CREATE TABLE public.characters_backup_20261115_names (LIKE public.characters); \
             CREATE TABLE public.character_versions_bk20261116_vyr (id UUID, character_id UUID); \
             CREATE TABLE public.repair_503_backup (user_id UUID); \
             CREATE TABLE public.character_versions (id UUID PRIMARY KEY, character_id UUID NOT NULL);",
        )
        .await
        .unwrap();
        let (alice, alice_ch) = seed(&mut c, "Alice").await;
        c.batch_execute(&format!(
            "INSERT INTO public.characters_backup_20261115_names SELECT * FROM public.characters; \
             INSERT INTO public.character_versions_bk20261116_vyr VALUES (gen_random_uuid(), '{alice_ch}'); \
             INSERT INTO public.repair_503_backup VALUES ('{alice}'); \
             INSERT INTO public.character_versions VALUES (gen_random_uuid(), '{alice_ch}');"
        ))
        .await
        .unwrap();
        diesel::sql_query("SELECT public.newapp_ensure_schema() AS i")
            .get_result::<I>(&mut c)
            .await
            .unwrap();
        assert!(
            diesel::sql_query("SELECT public.newapp_copy_user($1) AS b")
                .bind::<SqlUuid, _>(alice)
                .get_result::<B>(&mut c)
                .await
                .unwrap()
                .b
        );
        for snap in [
            "characters_backup_20261115_names",
            "character_versions_bk20261116_vyr",
            "repair_503_backup",
        ] {
            assert_eq!(
                count(&mut c, &format!("SELECT count(*) AS n FROM newapp.{snap}")).await,
                0,
                "{snap}: mirrored, not copied"
            );
            assert_eq!(
                count(&mut c, &format!("SELECT count(*) AS n FROM public.{snap}")).await,
                1,
                "{snap}: the real snapshot keeps its row"
            );
        }
        assert_eq!(
            count(
                &mut c,
                "SELECT count(*) AS n FROM newapp.character_versions"
            )
            .await,
            1,
            "control: a live per-character table is copied"
        );
        assert_eq!(
            count(&mut c, "SELECT count(*) AS n FROM newapp.characters").await,
            1,
            "control: the character itself is copied"
        );
    }
}
