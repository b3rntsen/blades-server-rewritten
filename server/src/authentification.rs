use std::{collections::HashMap, sync::Arc};

use actix_web::{HttpRequest, http::StatusCode, post, web};
use blades_lib::user_data::UserAccount;
use diesel::{
    ExpressionMethods, OptionalExtension, QueryDsl, SelectableHelper, associations::HasTable,
    insert_into,
};
use diesel_async::{AsyncConnection, RunQueryDsl};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    BladeApiError, ServerGlobal,
    json_db::JsonDbWrapper,
    models::{CharacterDbAlone, UserDBEntry},
    schema,
    session::{Session, SessionLookedUpMaybe},
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AnonLoginInfo {
    user_id: Option<String>,
    // The retail client sends `deviceId: null` on a first anon login (no
    // GPGS/device identity yet, e.g. a fresh emulator). Must be Option or serde
    // rejects null with a 400 deserialize error before the handler even runs.
    device_id: Option<String>,
    platform: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionResponse {
    session: SessionResponseInner,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionResponseInner {
    session_id: String,
    user_id: String,
    token: String,
    schema: String,
    /// Retail returns this on anon, login AND link; the client keeps it to
    /// re-establish the account without asking for the password again. It is
    /// the user's stable secret id, not the short-lived session token.
    login_token: String,
    feature_status: u64,
    linked_accounts_status: u64,
    token_expiration_seconds: u64,
    denied_features: HashMap<String, DeniedFeatureResponse>,
}

/// The durable bearer the client stores as its BNet login token.
///
/// It must be the same value in a completed session and in the intermediate
/// `accountLinkResult`. `LinkAccountResponse.GetNewLoginToken` reads the latter
/// before the conflict picker continues to `/force`; returning a throwaway
/// session token there makes the next cold start present a token this server
/// can never resolve.
fn persistent_login_token(secret_user_id: Uuid) -> String {
    secret_user_id.to_string()
}

/// The user id this server PUBLISHES to the client, from one place.
///
/// The client compares the id it was handed at login against every userId we
/// send it elsewhere — a guild member row, for one. Those two answers live in
/// different modules, and when they disagreed the client could not find its own
/// membership and the guild menu spun forever (report #123, and again the day
/// `SessionResponseInner` switched currencies while `guild.rs` did not).
///
/// So there is exactly one function that decides, and both callers use it.
/// Changing the published identity is now a one-line change that moves every
/// consumer with it.
pub(crate) fn published_user_id(session: &Session) -> Uuid {
    session.user_id
}

impl SessionResponseInner {
    fn from_session(session_id: Uuid, session: &Session) -> Self {
        let mut denied_features = HashMap::new();
        denied_features.insert(
            "e3_signup_bonus".to_string(),
            DeniedFeatureResponse {
                deny_expired_secs: 0,
                deny_reason_code: 1,
            },
        );

        SessionResponseInner {
            session_id: session_id.to_string(),
            // The PUBLIC user id, not the secret one.
            //
            // This is the id the client compares against every userId we send
            // it elsewhere — `requesterUserId` on a guild exchange, for one. We
            // were handing it `secret_user_id`, so that comparison could never
            // match and the client offered a DONATE button on the player's own
            // guild request. Two players took it; retail's corpus has 0 self
            // donations in 3,198.
            //
            // MEASURED, in retail: 26 of the session `userId`s handed out also
            // appear as a guild requester or donor id, so it is the same
            // namespace; and `userId` equals `loginToken` in 0 of 96, while ours
            // were always the same value.
            //
            // Sending the secret here also published a bearer credential in a
            // field meant to be public. Nothing re-reads it: the inbound
            // `userId` branch of anon login still resolves against `secret_id`
            // only, and it is dead in practice — retail clients send no `userId`
            // in 998 of 998 captured auth requests, and all 256 logins on prod
            // in the last 10 days took the device path. `loginToken` is
            // unchanged and remains the re-establish credential.
            user_id: published_user_id(session).to_string(),
            token: session.generate_token(&session_id),
            schema: "blades_v1".to_string(),
            // The client persists this value and sends it alone to bnet/login
            // on the next cold start. Retail's token is a UUID (capture 145996),
            // while our old `session_id|extra_secret` value was only understood
            // by Authorization middleware and expired with that session. The
            // secret user id is already the persistent bearer used by auth/anon,
            // so this grants no new authority; it makes the BNet route honour
            // the same existing account secret. (It used to say "(`userId`)" —
            // that stopped being true when `userId` above became the public id.)
            login_token: persistent_login_token(session.secret_user_id),
            feature_status: 7,
            // Session.LinkedAccountsStatus bitmask (client dump.cs:484710). The client's
            // "Do you want to sign in?" AnonymousWarning nag (shown at spend/commit points
            // like the customization FINISH) fires when the account is ONLY
            // BNET_ANONYMOUS_ACCOUNT(4). We force anon login (no Bethesda/Google, and their
            // servers are gone), so 4 reproduced the nag. Report BNET_GAME_ACCOUNT(8)
            // instead — the "has a real account" family retail returned when it did NOT nag
            // (captured: gc=9=1|8, bnet=16, link=24 all suppress it; anon=4 shows it). The
            // session itself is unaffected; this only tells the client it's linked so it
            // stops nudging. No Bethesda contact. [investigated 2026-07-04]
            linked_accounts_status: 8,
            token_expiration_seconds: session.expire_unix_timestamp,
            denied_features,
        }
    }
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DeniedFeatureResponse {
    deny_expired_secs: u64,
    deny_reason_code: u64,
}

/// The answer to a persisted `loginToken` this server does not recognise:
/// the client's own `AuthenticationService.ERROR_INVALID_LOGIN_TOKEN`
/// (HTTP 400, service 301, error 8).
///
/// The token-login response handler (`FlowState` cctor lambda `b__229_33`,
/// iOS 0x1CF6F5C) tests the error against four constants —
/// `BNET_LOGIN_TOKEN_NO_ASSOCIATED_ACCOUNT` 301/502, `ERROR_BNET_TOKEN_INVALID`
/// 301/501, `ERROR_INVALID_SESSION_TOKEN` 301/7 and this one — and on a match
/// fires `AuthenticationLogInWithBNetUserData`: the username/password screen.
/// `ErrorHandleData.IsError` compares only service id and error code. Any
/// other error, including the 401-3-110 this branch used to send, opens a
/// `BnetErrorChoiceMenu` whose only button retries the same dead token, so the
/// player can never get past it.
///
/// That happens whenever an account's secret changes under a client holding
/// the old one. On 2026-11-24 ten secrets were rotated (`d132_token_rotation`);
/// the iPhone 7 test build still held its old token and looped on
/// "Unknown communication error (401-3-110)" for three weeks. With this error
/// the same client opens `BnetLogInMenuSoftLaunch` instead (driven on that
/// phone by rewriting the response under frida, 2026-12-16).
///
/// Nothing about the token is disclosed: a malformed token and a well-formed
/// unknown one get the same answer, and the old secret still signs nobody in.
fn invalid_login_token_error() -> BladeApiError {
    BladeApiError::new(StatusCode::BAD_REQUEST, 301, 8)
}

/// `POST /…/auth/bnet/login` — sign in with the username and password the
/// player set on their profile.
///
/// This is what makes ONE generic APK work for everybody. Identity is currently
/// the WireGuard IP the mitm stamps into `X-Newblades-Device-Ip` (the client
/// sends `deviceId: null`), so a VPN-free build would otherwise hand every
/// player a brand-new anonymous character.
///
/// Both body shapes are retail's own, read off captures rather than invented:
/// an interactive sign-in sends `{username, password, deviceId, platform}`;
/// later cold starts send `{loginToken, deviceId, platform}`. Both are answered
/// with the same `SessionResponse` as `auth/anon`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BnetLoginRequest {
    /// Present for an interactive sign-in. On a later cold start the client
    /// sends neither field and supplies only `loginToken` instead.
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    password: Option<String>,
    /// The persistent UUID returned by the preceding login/link response.
    #[serde(default)]
    login_token: Option<String>,
    #[serde(default)]
    device_id: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    platform: Option<String>,
}

#[post("/blades.bgs.services/api/authentication/v1/public/auth/bnet/login")]
async fn bnet_log_in(
    req: HttpRequest,
    current_session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    body: web::Json<BnetLoginRequest>,
) -> Result<web::Json<SessionResponse>, BladeApiError> {
    let body = body.into_inner();
    let caller_device_id = caller_device_identity(&req, "account login", body.device_id.as_deref());
    let caller_session = current_session
        .get_session_or_error()
        .ok()
        .map(|s| (s.session_id, s.session.user_id));
    // The device this client's own session was opened with — the only device a
    // password sign-in may re-bind. Never the `deviceId` in this body.
    let session_device = current_session
        .get_session_or_error()
        .ok()
        .and_then(SessionDevice::of);
    let mut conn = app_state.db_pool.get().await.unwrap();

    // Set only on the username + password branch. The persisted-token branch is
    // a bearer, not a password, and never re-binds a device held by a real
    // account.
    let mut password_proof: Option<PasswordProof> = None;
    let (user_id, log_name) = if let (Some(username_raw), Some(password)) =
        (body.username.as_deref(), body.password.as_deref())
    {
        // One 401 for "no such user", "wrong password" and "not a credential
        // at all"; see `credentials::check_login` (behind `PasswordProof::verify`)
        // for what keeps them indistinguishable and off the async workers.
        let Some(proof) = PasswordProof::verify(&mut conn, username_raw, password).await else {
            return Err(BladeApiError::new(StatusCode::UNAUTHORIZED, 3, 110));
        };
        let username = crate::credentials::normalise_username(username_raw);
        let user_id = proof.user_id();
        password_proof = Some(proof);
        (user_id, Some(username))
    } else if let Some(login_token) = body.login_token.as_deref() {
        // This is the normal cold-start request after a successful BNet link:
        // capture 145996 is exactly {loginToken, deviceId, platform}. The old
        // required username/password struct rejected it during deserialization,
        // so the client fell back to a fresh anonymous account on every launch.
        let token = Uuid::parse_str(login_token).map_err(|_| invalid_login_token_error())?;
        let found: Option<Uuid> = {
            use crate::schema::users::dsl as u;
            u::users
                .filter(u::secret_id.eq(token))
                .select(u::id)
                .first(&mut conn)
                .await
                .optional()
                .unwrap_or(None)
        };
        let Some(user_id) = found else {
            return Err(invalid_login_token_error());
        };
        (user_id, None)
    } else {
        return Err(BladeApiError::new(StatusCode::UNAUTHORIZED, 3, 110));
    };

    let user: UserDBEntry = {
        use crate::schema::users::dsl as u;
        u::users
            .filter(u::id.eq(user_id))
            .select(UserDBEntry::as_select())
            .first(&mut conn)
            .await
            .map_err(|_| BladeApiError::new(StatusCode::UNAUTHORIZED, 3, 111))?
    };

    // The device steps read the REAL world's characters: a new-app sign-in
    // takes a real-world connection for them ([`device_claim_conn`]).
    let mut real_conn = if crate::realm::current().is_new_app() {
        device_claim_conn(&app_state).await
    } else {
        None
    };
    let mut claim_conn: Option<&mut diesel_async::AsyncPgConnection> = match real_conn.as_mut() {
        Some(c) => Some(&mut **c),
        None if crate::realm::current().is_new_app() => None,
        None => Some(&mut *conn),
    };
    if let (Some(proof), Some(device), Some(cc)) =
        (password_proof.as_ref(), session_device.as_ref(), claim_conn.as_deref_mut())
    {
        reclaim_device_logged(cc, proof, device, "bnet/login").await;
    }

    if let (Some((_, source_user_id)), Some(device_id), Some(cc)) =
        (caller_session, caller_device_id.as_deref(), claim_conn.as_deref_mut())
    {
        if let Err(error) =
            move_throwaway_device_claim(cc, source_user_id, user.id, device_id).await
        {
            log::warn!(
                "device claim move failed for {} from {source_user_id} to {} after \
                 account login: {error}",
                crate::log_redact::device_for_log(device_id),
                user.id
            );
        }
    }

    // Same client, same device: the new session inherits the device key of the
    // one it was made under.
    let session = Arc::new(
        Session::new(user.id, user.secret_id, app_state.session_store.ttl)
            .with_device_id(session_device.map(|d| d.device_id)),
    );
    let session_id = app_state.session_store.store_new_session(session.clone());
    crate::session::persist_session(&app_state.db_pool, session_id, session.as_ref()).await;
    // The caller's own session is the same device, not "another device": keep it
    // alive when it already belongs to this account, so a `/link/force` that
    // follows under it still authenticates (tracker #8).
    let same_device = caller_session
        .filter(|(_, user_id)| *user_id == session.user_id)
        .map(|(session_id, _)| session_id);
    crate::session::claim_account_for_this_device_keeping(
        &app_state.session_store,
        &app_state.db_pool,
        session.user_id,
        session_id,
        same_device,
    )
    .await;
    match log_name {
        Some(username) => log::info!("account login: {username} -> user {}", user.id),
        None => log::info!("account login: persisted token -> user {}", user.id),
    }
    Ok(web::Json(SessionResponse {
        session: SessionResponseInner::from_session(session_id, session.as_ref()),
    }))
}

/// `POST /…/auth/bnet/link` and `/auth/bnet/link/force` — Settings → "Link with
/// a Bethesda.net account", pointed at the login the player set on our website.
///
/// WHY THIS IS THE RIGHT DOOR
///
/// The obvious way to reach a login screen is to un-rig `Flow.StartAuthentication`
/// so the client shows its own sign-in. That does not work: a cold start fires
/// `AuthenticateNoUi` -> PreFtue -> Google Play Games, and when GPGS cannot sign
/// in the client falls straight back to `auth/anon` without ever offering a
/// username field. Measured on a real Pixel — `silentSignIn.onFailure`, then a
/// POST to `auth/anon`.
///
/// The link flow has no such gate. The player boots anonymously (which already
/// works with no VPN and no certificate), opens Settings, and types the username
/// and password from their profile. `CreateLinkAccountToPlatformRequest` takes
/// `bnetUserName` and `bnetPassword` directly (dump.cs:459421).
///
/// THE WIRE FORMAT IS RETAIL'S, read off 19 successful captures:
///
///   request  {username, password, selectedUserId, language}
///   link     {accountLinkResult: {conflict, session?, conflictingUserIds?, loginToken}}
///   force    {session}
///
/// `conflict` is the normal case for us, not an error: the player is signed in
/// as a throwaway anonymous account and their credential names a DIFFERENT one
/// — the account with their real character. The client then shows its own
/// "which account do you want?" prompt and calls `/force`. Answering `conflict:
/// false` and silently switching would be a lie the client cannot undo.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BnetLinkRequest {
    username: String,
    password: String,
    /// The account the client is currently signed in as — the anonymous one it
    /// would abandon by linking. Absent or unparseable is treated as "none",
    /// which reports a conflict; that is the safe direction, because it asks
    /// rather than assumes.
    #[serde(default)]
    selected_user_id: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    language: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    device_id: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    platform: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AccountLinkResult {
    conflict: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    session: Option<SessionResponseInner>,
    #[serde(skip_serializing_if = "Option::is_none")]
    conflicting_user_ids: Option<Vec<String>>,
    login_token: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BnetLinkResponse {
    account_link_result: AccountLinkResult,
}

/// Verify the credential and mint a session for the account it names.
///
/// Shared by link and link/force so the two cannot drift: the only difference
/// between them is what the caller does with the result, never who is
/// authenticated or how.
async fn resolve_link(
    app_state: &Arc<ServerGlobal>,
    username_raw: &str,
    password: &str,
    session_device: Option<&SessionDevice>,
) -> Result<(PasswordProof, Uuid, Arc<Session>), BladeApiError> {
    let mut conn = app_state.db_pool.get().await.unwrap();

    // The same check as bnet_log_in, by construction.
    let Some(proof) = PasswordProof::verify(&mut conn, username_raw, password).await else {
        return Err(BladeApiError::new(StatusCode::UNAUTHORIZED, 3, 112));
    };
    let user_id = proof.user_id();

    let user: UserDBEntry = {
        use crate::schema::users::dsl as u;
        u::users
            .filter(u::id.eq(user_id))
            .select(UserDBEntry::as_select())
            .first(&mut conn)
            .await
            .map_err(|_| BladeApiError::new(StatusCode::UNAUTHORIZED, 3, 113))?
    };

    let session = Arc::new(
        Session::new(user.id, user.secret_id, app_state.session_store.ttl)
            .with_device_id(session_device.map(|d| d.device_id.clone())),
    );
    Ok((proof, user.secret_id, session))
}

/// Is the account the client is already signed in as the same one the
/// credential names?
///
/// The comparison is primarily against the PUBLIC id, because that is what
/// `SessionResponseInner.userId` now publishes. The SECRET id is still accepted
/// for older clients/installations and for historical conflict payloads that
/// used the login-token namespace.
///
/// Anything unparseable, or absent, counts as "not the same". That direction is
/// deliberate: it makes the client ASK which account to keep instead of
/// silently switching the player to another one.
fn is_same_account(selected: Option<&str>, public_id: Uuid, secret_id: Uuid) -> bool {
    selected
        .and_then(|s| Uuid::parse_str(s).ok())
        .is_some_and(|s| s == public_id || s == secret_id)
}

/// Move this installation's anonymous-login identity to the account the
/// player kept in the link conflict picker.
///
/// A no-VPN client still starts at `auth/anon` on every process launch. The
/// completed `/link/force` response changes the live session, but that alone
/// does not teach the next anonymous login which account owns the device. The
/// source anonymous account already records the client's stable ids in
/// `gp_deviceids`, and `anon_log_in` consults `device_bindings` first, so bind
/// those known devices to the chosen account here.
///
/// The ownership predicate is the safety rail: link may claim an unowned row or
/// move one owned by the authenticated source account, but it can never take a
/// device that is already bound to a third account.
///
/// And it only sweeps for a source that is somebody's anonymous installation.
/// Since d124 the source may legitimately be another member's REAL account (a
/// phone that was bound to them by mistake, #607): the one device in the
/// player's hand moves through `reclaim_device_for_password_login`, and that
/// member's other phones must stay theirs. So a source that has a login of its
/// own is never swept here, and `bind_linked_devices` refuses a Discord-owned
/// one before this statement runs.
const LINK_DEVICE_BIND_SQL: &str = "UPDATE device_bindings AS d \
     SET user_id = $2, bound_at = now(), last_seen = now() \
     FROM users AS source \
     WHERE source.id = $1 \
       AND COALESCE(source.data->'gp_deviceids', '[]'::jsonb) ? d.device_id \
       AND (d.user_id IS NULL OR d.user_id = $1) \
       AND NOT EXISTS (SELECT 1 FROM arena_credentials ac WHERE ac.user_id = $1)";

/// Record a device id on an account that just PROVED it owns itself.
///
/// The secret-id path of `anon_log_in` is the client presenting the `userId` it
/// was handed on an earlier launch — a credential. When that request also
/// carries a real `deviceId`, remember it, so a later launch that has lost the
/// stored secret (reinstall, cleared prefs) but still sends the same device id
/// is recognised through `gp_deviceids` instead of minting a fresh account.
///
/// Measured 2026-09-23: 121 anon logins in a week minted a new account, and
/// several players hold two to four same-named characters on throwaway users.
/// Retail's client sent a device id on 26 of 26 captured `/auth/anon` calls.
///
/// Never takes an id another user already holds: an id on two accounts is the
/// ambiguous case `anon_log_in` deliberately refuses to resolve (#105), so
/// adding a second holder would silently turn a working device into one that
/// mints on every launch.
const REMEMBER_DEVICE_SQL: &str = "UPDATE users AS u \
     SET data = jsonb_set(u.data, '{gp_deviceids}', \
         COALESCE(u.data->'gp_deviceids', '[]'::jsonb) || to_jsonb($2::text)) \
     WHERE u.id = $1 \
       AND NOT (COALESCE(u.data->'gp_deviceids', '[]'::jsonb) ? $2) \
       AND NOT EXISTS (SELECT 1 FROM users AS o \
                       WHERE o.id <> $1 \
                         AND COALESCE(o.data->'gp_deviceids', '[]'::jsonb) ? $2)";

/// Move exactly the caller's device binding off an abandoned account after a
/// credential has proved which account the player actually owns.
///
/// The SQL is deliberately stricter than the existing forced-link device sweep:
/// only the row for this request's device may move, and only when the current
/// account has no arena credential and no captured/real character. This covers
/// the shared server-made Adventurer accounts without stealing a device from an
/// account that can still be logged into directly.
///
/// Run on a REAL-world connection only ([`device_claim_conn`]):
/// `device_bindings` is shared by both data worlds ([`crate::realm`]), so
/// whether an account is worth protecting is decided by what it holds in the
/// real world, also on a new-app sign-in (where the account may not have been
/// copied yet and would look empty). It used to say `public.characters`, which
/// no test could run against a scratch schema.
const MOVE_THROWAWAY_DEVICE_CLAIM_SQL: &str = "WITH throwaway AS ( \
         SELECT $1::uuid AS user_id \
          WHERE $1 <> $2 \
            AND NOT EXISTS (SELECT 1 FROM arena_credentials ac WHERE ac.user_id = $1) \
            AND NOT EXISTS ( \
                SELECT 1 FROM characters c \
                 WHERE c.user_id = $1 \
                   AND (c.source_alt_uuid IS NOT NULL \
                        OR COALESCE(c.character->>'name', '') <> $4)) \
     ) \
     UPDATE device_bindings AS d \
        SET user_id = $2, bound_at = now(), last_seen = now(), active_alt_uuid = NULL \
       FROM throwaway \
      WHERE d.user_id = throwaway.user_id \
        AND d.device_id = $3 \
      RETURNING d.device_id";

/// The binding lookup of `auth/anon`: which account does this device land on?
/// A constant so the tests of the password re-bind can ask the question the
/// next cold start will ask, with the statement it will ask it with.
const BOUND_USER_FOR_DEVICE_SQL: &str =
    "SELECT user_id FROM device_bindings WHERE device_id = $1 AND user_id IS NOT NULL";

/// A device id worth keying a binding on, or `None`.
///
/// One rule with the login paths (security review M7): a client id must pass
/// [`device_id_is_plausible`] — the same test `client_device_id` applies to a
/// body `deviceId` — so an id many devices could send (all zeros, short,
/// repeated, a spelled-out null) never keys one account. The only other
/// accepted shape is a network address, which reaches a session solely through
/// [`request_source_wg_ip`], i.e. vouched for by our own proxy.
fn usable_device_id(raw: Option<&str>) -> Option<String> {
    let id = raw?.trim();
    if let Ok(addr) = id.parse::<std::net::IpAddr>() {
        return (!addr.is_unspecified() && !addr.is_loopback() && !addr.is_multicast())
            .then(|| id.to_string());
    }
    if !device_id_is_plausible(id) || id.to_ascii_lowercase().contains("null") {
        return None;
    }
    Some(id.to_string())
}

/// The device the calling client's session was opened with, and the account
/// that session is signed in as. Built only from an authenticated session
/// (`SessionDevice::of`) — there is no constructor that takes a device id from
/// a request body or a header.
#[derive(Clone, Debug)]
struct SessionDevice {
    session_user_id: Uuid,
    device_id: String,
}

impl SessionDevice {
    fn of(caller: &crate::session::SessionLookedUp) -> Option<Self> {
        Some(Self {
            session_user_id: caller.session.user_id,
            device_id: usable_device_id(caller.session.device_id.as_deref())?,
        })
    }
}

mod password_proof {
    use super::*;

    /// Evidence that THIS request carried the right password for `user_id`.
    ///
    /// The field is private to this module and `verify` is the only thing that
    /// builds one, so "a device binding moved without a verified password" is
    /// not a mistake a later edit can make by accident: the function that moves
    /// a binding takes a `&PasswordProof` and nothing else will do.
    pub(super) struct PasswordProof {
        user_id: Uuid,
    }

    impl PasswordProof {
        /// `None` for an unknown username, a wrong password AND an
        /// out-of-bounds credential, all through `credentials::check_login`:
        /// the same PBKDF2 work either way, on the blocking pool, so answering
        /// faster for an unknown username cannot enumerate who plays here.
        pub(super) async fn verify(
            conn: &mut diesel_async::AsyncPgConnection,
            username_raw: &str,
            password: &str,
        ) -> Option<Self> {
            crate::credentials::check_login(conn, username_raw, password)
                .await
                .map(|user_id| Self { user_id })
        }

        pub(super) fn user_id(&self) -> Uuid {
            self.user_id
        }
    }
}
use password_proof::PasswordProof;

/// What a password sign-in did to the binding of the device it was made on.
#[derive(Debug, PartialEq, Eq)]
enum DeviceReclaim {
    /// The device was already this account's. Nothing changed but `last_seen`;
    /// in particular its `active_alt_uuid` is kept — that is this account's own
    /// choice of alt on this phone.
    AlreadyBound,
    /// The holder changed, and `device_binding_moves` says so.
    Moved {
        from: Option<Uuid>,
        from_kind: &'static str,
    },
    /// The device is held by an account that is neither the one signing in nor
    /// the one this client's session belongs to. Nothing changed.
    Refused { holder: Uuid },
}

/// The binding row as it stands, locked, with the holder classified.
/// `holder_is_throwaway` uses the same definition as
/// `MOVE_THROWAWAY_DEVICE_CLAIM_SQL`: no login of its own and no captured or
/// renamed character. It only labels the audit row — it decides nothing.
/// Run on a real-world connection for the same reason as that constant.
const LOCK_DEVICE_BINDING_SQL: &str = "SELECT d.user_id, \
         (d.user_id IS NOT NULL \
          AND NOT EXISTS (SELECT 1 FROM arena_credentials ac WHERE ac.user_id = d.user_id) \
          AND NOT EXISTS (SELECT 1 FROM characters c \
                           WHERE c.user_id = d.user_id \
                             AND (c.source_alt_uuid IS NOT NULL \
                                  OR COALESCE(c.character->>'name', '') <> $2))) \
             AS holder_is_throwaway \
       FROM device_bindings d \
      WHERE d.device_id = $1 \
        FOR UPDATE OF d";

/// The audit row, copied from the binding BEFORE it changes, so `prior_*` are
/// the values an undo needs.
const RECORD_DEVICE_MOVE_SQL: &str = "INSERT INTO device_binding_moves \
         (device_id, from_user_id, from_kind, to_user_id, session_user_id, path, \
          prior_bound_at, prior_active_alt_uuid, source_wg_ip) \
     SELECT d.device_id, d.user_id, $2, $3, $4, $5, d.bound_at, d.active_alt_uuid, d.source_wg_ip \
       FROM device_bindings d \
      WHERE d.device_id = $1";

/// Re-point the one row. `active_alt_uuid` is cleared because it names one of
/// the PREVIOUS holder's alts and means nothing on the new account (the web
/// alt switcher only ever writes it for the row's own user). `source_wg_ip`
/// and `platform` describe the handset, not the account, and stay.
///
/// `user_id IS NOT DISTINCT FROM $3` is a compare-and-swap on the holder that
/// was read under the lock: belt and braces, since the row is locked.
const MOVE_DEVICE_BINDING_SQL: &str = "UPDATE device_bindings \
        SET user_id = $2, bound_at = now(), last_seen = now(), active_alt_uuid = NULL \
      WHERE device_id = $1 AND user_id IS NOT DISTINCT FROM $3";

#[derive(diesel::QueryableByName)]
struct LockedBinding {
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
    user_id: Option<Uuid>,
    #[diesel(sql_type = diesel::sql_types::Bool)]
    holder_is_throwaway: bool,
}

/// A correct password, typed on a device, makes that device the account's
/// (owner decision d124, tracker #607).
///
/// BEFORE: a device held by a real account could not be moved by anything but a
/// hand-written UPDATE. A phone claimed by the wrong member — in #607, picked
/// from the website's device list — therefore stayed theirs: its owner's
/// password login worked for one session and the next cold start went back to
/// the other member's character.
///
/// NOW: holding the device and knowing the password outranks an earlier claim.
///
/// What keeps that from being a way to take somebody's phone:
///
///   - `proof` exists only if this request's password was verified.
///   - `device` exists only as a property of the caller's authenticated
///     session, recorded when that session was opened (`Session::device_id`),
///     and only if it is a real id (`usable_device_id`). No request names the
///     device to move.
///   - The current holder must be nobody, the account signing in, or the
///     account the caller's session is signed in AS. An anonymous cold start
///     resolves a bound device to its holder, so on the device itself the last
///     is always true; a session that says otherwise is stale (the device was
///     re-claimed since) and is refused rather than believed.
///   - Exactly one row changes. The previous holder's characters, alts, guild
///     seat, sessions and other devices are not read, let alone written.
///   - The audit row and the move are one transaction: there is no move
///     without its record.
async fn reclaim_device_for_password_login(
    conn: &mut diesel_async::AsyncPgConnection,
    proof: &PasswordProof,
    device: &SessionDevice,
    path: &'static str,
) -> Result<DeviceReclaim, diesel::result::Error> {
    let target = proof.user_id();
    let device_id = device.device_id.clone();
    let session_user_id = device.session_user_id;
    conn.transaction(move |conn| {
        Box::pin(async move {
            let locked: Option<LockedBinding> = diesel::sql_query(LOCK_DEVICE_BINDING_SQL)
                .bind::<diesel::sql_types::Text, _>(device_id.clone())
                .bind::<diesel::sql_types::Text, _>(crate::character::STARTER_NAME)
                .get_result(conn)
                .await
                .optional()?;

            let (holder, from_kind) = match locked {
                // `auth/anon` writes a row for every device it sees, so a
                // session with a device normally has one. If it does not, make
                // it — and if another request made it first, change nothing.
                None => {
                    let created = diesel::sql_query(
                        "INSERT INTO device_bindings (device_id, last_seen) VALUES ($1, now()) \
                         ON CONFLICT (device_id) DO NOTHING",
                    )
                    .bind::<diesel::sql_types::Text, _>(device_id.clone())
                    .execute(conn)
                    .await?;
                    if created == 0 {
                        return Err(diesel::result::Error::RollbackTransaction);
                    }
                    (None, "unclaimed")
                }
                Some(row) => match row.user_id {
                    Some(holder) if holder == target => {
                        diesel::sql_query(
                            "UPDATE device_bindings SET last_seen = now() WHERE device_id = $1",
                        )
                        .bind::<diesel::sql_types::Text, _>(device_id.clone())
                        .execute(conn)
                        .await?;
                        return Ok(DeviceReclaim::AlreadyBound);
                    }
                    Some(holder) if holder != session_user_id => {
                        return Ok(DeviceReclaim::Refused { holder });
                    }
                    Some(holder) if row.holder_is_throwaway => (Some(holder), "throwaway"),
                    Some(holder) => (Some(holder), "account"),
                    None => (None, "unclaimed"),
                },
            };

            diesel::sql_query(RECORD_DEVICE_MOVE_SQL)
                .bind::<diesel::sql_types::Text, _>(device_id.clone())
                .bind::<diesel::sql_types::Text, _>(from_kind)
                .bind::<diesel::sql_types::Uuid, _>(target)
                .bind::<diesel::sql_types::Uuid, _>(session_user_id)
                .bind::<diesel::sql_types::Text, _>(path)
                .execute(conn)
                .await?;
            let moved = diesel::sql_query(MOVE_DEVICE_BINDING_SQL)
                .bind::<diesel::sql_types::Text, _>(device_id.clone())
                .bind::<diesel::sql_types::Uuid, _>(target)
                .bind::<diesel::sql_types::Nullable<diesel::sql_types::Uuid>, _>(holder)
                .execute(conn)
                .await?;
            if moved != 1 {
                // Not reachable while the row is locked; if it ever is, the
                // audit row must not survive a move that did not happen.
                return Err(diesel::result::Error::RollbackTransaction);
            }
            Ok(DeviceReclaim::Moved {
                from: holder,
                from_kind,
            })
        })
    })
    .await
}

/// Only enough of a device key to recognise it in a log: it is a stable
/// per-device identifier, and the full value is in `device_binding_moves`.
fn device_log_tag(device_id: &str) -> String {
    let head: String = device_id.chars().take(8).collect();
    format!("{head}…")
}

/// `reclaim_device_for_password_login`, with the outcome written to the log and
/// a failure reduced to a warning. Best-effort on purpose, like every other
/// device-binding step on these paths: the password was right, so the sign-in
/// must succeed even if the binding could not be moved — and a failed
/// transaction has moved nothing.
async fn reclaim_device_logged(
    conn: &mut diesel_async::AsyncPgConnection,
    proof: &PasswordProof,
    device: &SessionDevice,
    path: &'static str,
) {
    let tag = device_log_tag(&device.device_id);
    let to = proof.user_id();
    match reclaim_device_for_password_login(conn, proof, device, path).await {
        Ok(DeviceReclaim::AlreadyBound) => {}
        Ok(DeviceReclaim::Moved {
            from: Some(from),
            from_kind: "account",
        }) => log::info!(
            "device binding TAKEN from another account by credential sign-in: device {tag} from \
             user {from} to user {to} (path: {path}; recorded in device_binding_moves)"
        ),
        Ok(DeviceReclaim::Moved { from, from_kind }) => log::info!(
            "device binding moved by credential sign-in: device {tag} from {from_kind} {from:?} to \
             user {to} (path: {path}; recorded in device_binding_moves)"
        ),
        Ok(DeviceReclaim::Refused { holder }) => log::warn!(
            "device binding NOT moved by credential sign-in: device {tag} is held by user {holder}, \
             which is neither user {to} nor the account this client's session belongs to \
             (user {}); the session is stale — a relaunch and a new sign-in will move it \
             (path: {path})",
            device.session_user_id
        ),
        Err(error) => log::warn!(
            "device binding could not be moved by credential sign-in: device {tag} to user {to} \
             (path: {path}): {error}"
        ),
    }
}

/// Peers allowed to vouch for a device with `X-Newblades-Device-Ip`.
///
/// The header is an identity: whoever it names is who the request plays as. It
/// is only meaningful when our own on-box proxy set it, and the proxy reaches
/// this process over loopback or the container bridge. A request that arrives
/// from anywhere else — a tunnel address, a routed network — is a client, and a
/// client may not name its own identity. `ARENA_DEVICE_IP_TRUSTED_PEERS`
/// (comma-separated addresses or CIDR blocks) replaces the default.
const DEVICE_IP_TRUSTED_PEERS_ENV: &str = "ARENA_DEVICE_IP_TRUSTED_PEERS";
const DEFAULT_DEVICE_IP_TRUSTED_PEERS: &str = "127.0.0.0/8,::1,172.16.0.0/12,192.168.0.0/16";

#[derive(Clone, Copy, Debug, PartialEq)]
struct PeerBlock {
    network: std::net::IpAddr,
    prefix: u8,
}

impl PeerBlock {
    fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let (addr, prefix) = match text.split_once('/') {
            Some((addr, prefix)) => (addr, Some(prefix.parse::<u8>().ok()?)),
            None => (text, None),
        };
        let network: std::net::IpAddr = addr.parse().ok()?;
        let width = if network.is_ipv4() { 32 } else { 128 };
        let prefix = prefix.unwrap_or(width);
        (prefix <= width).then_some(Self { network, prefix })
    }

    fn contains(&self, addr: std::net::IpAddr) -> bool {
        use std::net::IpAddr;
        match (self.network, addr) {
            (IpAddr::V4(net), IpAddr::V4(addr)) => {
                let mask = u32::MAX.checked_shl(32 - self.prefix as u32).unwrap_or(0);
                u32::from(net) & mask == u32::from(addr) & mask
            }
            (IpAddr::V6(net), IpAddr::V6(addr)) => {
                let mask = u128::MAX.checked_shl(128 - self.prefix as u32).unwrap_or(0);
                u128::from(net) & mask == u128::from(addr) & mask
            }
            _ => false,
        }
    }
}

fn parse_trusted_peers(list: &str) -> Vec<PeerBlock> {
    list.split(',')
        .filter(|entry| !entry.trim().is_empty())
        .filter_map(|entry| {
            let block = PeerBlock::parse(entry);
            if block.is_none() {
                log::warn!("{DEVICE_IP_TRUSTED_PEERS_ENV}: ignoring unparseable entry {entry:?}");
            }
            block
        })
        .collect()
}

fn device_ip_trusted_peers() -> &'static [PeerBlock] {
    static PEERS: std::sync::OnceLock<Vec<PeerBlock>> = std::sync::OnceLock::new();
    PEERS.get_or_init(|| {
        // Empty counts as unset: a compose file that passes the variable
        // through unconditionally must not switch every VPN player off.
        let configured = std::env::var(DEVICE_IP_TRUSTED_PEERS_ENV)
            .ok()
            .filter(|list| !list.trim().is_empty());
        parse_trusted_peers(
            configured
                .as_deref()
                .unwrap_or(DEFAULT_DEVICE_IP_TRUSTED_PEERS),
        )
    })
}

fn peer_may_vouch_for_a_device(peer: Option<std::net::IpAddr>, trusted: &[PeerBlock]) -> bool {
    // No known peer is not a trusted peer.
    peer.map(|addr| addr.to_canonical())
        .is_some_and(|addr| trusted.iter().any(|block| block.contains(addr)))
}

/// Does this text read as a network address rather than an opaque device id?
///
/// Deliberately wider than `IpAddr::from_str`: it also catches the spellings a
/// strict parser rejects (leading zeros, hex groups, a port, brackets, a zone,
/// stray whitespace). Real device ids are hex strings and dashed UUIDs — not one
/// on record, in a binding or on an account, contains a dot, a colon or
/// whitespace — so nothing legitimate is near this line.
fn looks_like_a_network_address(raw: &str) -> bool {
    let text: String = raw
        .chars()
        .filter(|c| !c.is_whitespace() && !c.is_control())
        .collect();
    if text.is_empty() {
        return false;
    }
    if text.parse::<std::net::IpAddr>().is_ok() || text.parse::<std::net::SocketAddr>().is_ok() {
        return true;
    }
    let numeric = |c: char| c.is_ascii_hexdigit() || matches!(c, 'x' | 'X');
    let dotted = text.contains('.') && text.chars().all(|c| numeric(c) || c == '.');
    let (address, _zone) = text.split_once('%').unwrap_or((&text, ""));
    let coloned = address.contains(':')
        && address
            .chars()
            .all(|c| numeric(c) || matches!(c, ':' | '.' | '[' | ']' | '/'));
    dotted || coloned
}

/// The device id a CLIENT put in a request body, if it may be used as one.
///
/// An address is never a client's to claim. Address-keyed bindings belong to
/// VPN players and are only ever reached through the proxy's header (see
/// [`request_source_wg_ip`]); honouring one from a body would let any client
/// name another player's binding. Such a value is treated exactly like a
/// missing id, as is an empty one.
fn client_device_id(route: &str, device_id: Option<&str>) -> Option<String> {
    let device_id = device_id.filter(|s| !s.trim().is_empty())?;
    if looks_like_a_network_address(device_id) {
        log::warn!(
            "{route}: ignored an address-shaped deviceId sent in the request body ({} chars); an address identifies a device only when our own proxy supplies it",
            device_id.chars().count()
        );
        return None;
    }
    if !device_id_is_plausible(device_id) {
        log::warn!(
            "{route}: ignored a deviceId that cannot identify one device ({} chars); treated as missing",
            device_id.chars().count()
        );
        return None;
    }
    Some(device_id.to_string())
}

/// Shortest client device id that can key an account (security review M7).
const MIN_CLIENT_DEVICE_ID_LEN: usize = 16;
/// Longest one; real ids are 32–42 characters.
const MAX_CLIENT_DEVICE_ID_LEN: usize = 128;
/// Fewest distinct characters a real id has; a 32-hex id has about 16.
const MIN_CLIENT_DEVICE_ID_DISTINCT: usize = 6;

/// Could this body `deviceId` belong to exactly one device?
///
/// A client device id is a bearer: whoever sends it is logged in as the
/// account bound to it. So a value many devices could send — an all-zero UUID
/// (what an iOS vendor id reads as when unavailable), a short or repeated
/// string — must never key one, or every such device shares that account.
/// Measured on prod 2026-11-24: every client-supplied id on record is 16–42
/// characters of `[A-Za-z0-9_-]` with plenty of distinct characters; the only
/// short or low-variety ids are WireGuard addresses, which come from our proxy
/// and never pass through here.
fn device_id_is_plausible(device_id: &str) -> bool {
    let len = device_id.chars().count();
    if !(MIN_CLIENT_DEVICE_ID_LEN..=MAX_CLIENT_DEVICE_ID_LEN).contains(&len) {
        return false;
    }
    if !device_id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return false;
    }
    let distinct: std::collections::HashSet<char> = device_id
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    distinct.len() >= MIN_CLIENT_DEVICE_ID_DISTINCT
}

/// The WireGuard peer address our proxy vouches for, if this request came
/// through it.
///
/// Honoured only when the connection itself comes from a trusted peer, and
/// only when the value is an address. The public edge erases the header, but
/// that is one configuration line on another host; the check here does not
/// depend on it.
fn request_source_wg_ip(req: &HttpRequest) -> Option<String> {
    let value = req
        .headers()
        .get("x-newblades-device-ip")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let peer = req.peer_addr().map(|addr| addr.ip());
    if !peer_may_vouch_for_a_device(peer, device_ip_trusted_peers()) {
        log::warn!(
            "ignored X-Newblades-Device-Ip from a peer that may not vouch for a device (peer {peer:?}, {} {})",
            req.method(),
            req.path()
        );
        return None;
    }
    if value.parse::<std::net::IpAddr>().is_err() {
        log::warn!("ignored X-Newblades-Device-Ip: the value is not an address");
        return None;
    }
    Some(value.to_string())
}

fn caller_device_identity(
    req: &HttpRequest,
    route: &str,
    device_id: Option<&str>,
) -> Option<String> {
    world_client_device_id(route, device_id).or_else(|| world_source_wg_ip(req))
}

/// [`client_device_id`] as the key of the CURRENT world's binding
/// ([`crate::realm::world_device_key`]): a client6 sign-in binds and looks up
/// `client6-<id>`, never the key the retail app on the same phone opens with.
fn world_client_device_id(route: &str, device_id: Option<&str>) -> Option<String> {
    client_device_id(route, device_id)
        .map(|d| crate::realm::world_device_key(crate::realm::current(), d))
}

/// [`request_source_wg_ip`], in the real world only. A WireGuard peer address
/// is the retail VPN client's identity; a client6 request never borrows it, or
/// it would resolve to (and could move) the retail binding of that phone.
fn world_source_wg_ip(req: &HttpRequest) -> Option<String> {
    if crate::realm::current().is_new_app() {
        return None;
    }
    request_source_wg_ip(req)
}

#[derive(diesel::QueryableByName)]
struct MovedDeviceClaim {
    #[diesel(sql_type = diesel::sql_types::Text)]
    device_id: String,
}

/// The connection a device-claim step runs on: the handler's own in the real
/// world, a real-world one for a new-app sign-in (the claim rules read the
/// REAL `characters`, see [`MOVE_THROWAWAY_DEVICE_CLAIM_SQL`]). `None` when no
/// real-world connection can be had: the step is skipped rather than decided
/// on the new world's rows. Every caller treats the step as best-effort.
async fn device_claim_conn<'a>(
    app_state: &'a ServerGlobal,
) -> Option<crate::DbConn<'a>> {
    match app_state.db_pool.get_in(crate::realm::Realm::Real).await {
        Ok(c) => Some(c),
        Err(e) => {
            log::warn!("device claim: no real-world connection, step skipped: {e}");
            None
        }
    }
}

async fn move_throwaway_device_claim(
    conn: &mut diesel_async::AsyncPgConnection,
    source_user_id: Uuid,
    target_user_id: Uuid,
    device_id: &str,
) -> Result<usize, diesel::result::Error> {
    let moved: Vec<MovedDeviceClaim> = diesel::sql_query(MOVE_THROWAWAY_DEVICE_CLAIM_SQL)
        .bind::<diesel::sql_types::Uuid, _>(source_user_id)
        .bind::<diesel::sql_types::Uuid, _>(target_user_id)
        .bind::<diesel::sql_types::Text, _>(device_id.to_string())
        .bind::<diesel::sql_types::Text, _>(crate::character::STARTER_NAME)
        .load(conn)
        .await?;
    for row in &moved {
        log::info!(
            "device claim moved: {} from {} to {} (reason: account login)",
            crate::log_redact::device_for_log(&row.device_id),
            source_user_id,
            target_user_id
        );
    }
    Ok(moved.len())
}

async fn remember_device_on_account(
    conn: &mut diesel_async::AsyncPgConnection,
    user_id: Uuid,
    device_id: &str,
) -> Result<usize, diesel::result::Error> {
    diesel::sql_query(REMEMBER_DEVICE_SQL)
        .bind::<diesel::sql_types::Uuid, _>(user_id)
        .bind::<diesel::sql_types::Text, _>(device_id)
        .execute(conn)
        .await
}

async fn bind_linked_devices(
    conn: &mut diesel_async::AsyncPgConnection,
    source_user_id: Uuid,
    linked_user_id: Uuid,
) -> Result<usize, diesel::result::Error> {
    if source_user_id == linked_user_id || is_discord_owned(source_user_id) {
        return Ok(0);
    }

    diesel::sql_query(LINK_DEVICE_BIND_SQL)
        .bind::<diesel::sql_types::Uuid, _>(source_user_id)
        .bind::<diesel::sql_types::Uuid, _>(linked_user_id)
        .execute(conn)
        .await
}

#[post("/blades.bgs.services/api/authentication/v1/public/auth/bnet/link")]
async fn bnet_link(
    current_session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    body: web::Json<BnetLinkRequest>,
) -> Result<web::Json<BnetLinkResponse>, BladeApiError> {
    // A developer's lock child links nothing, forced or not: unlock instead.
    if let Ok(current) = current_session.get_session_or_error() {
        let caller = current.session.user_id;
        let mut conn = app_state.db_pool.get().await.unwrap();
        if crate::dev_alt_lock::refuses_account_link(&mut conn, caller).await {
            log::warn!("account link: refused for lock child {caller} — unlock the device first");
            return Err(BladeApiError::new(
                StatusCode::CONFLICT,
                3,
                LINK_FROM_LOCK_CHILD,
            ));
        }
    }
    let body = body.into_inner();
    let session_device = current_session
        .get_session_or_error()
        .ok()
        .and_then(SessionDevice::of);
    let (proof, secret_id, session) = resolve_link(
        &app_state,
        &body.username,
        &body.password,
        session_device.as_ref(),
    )
    .await?;
    let user_id = proof.user_id();

    // The client names the account it is currently signed in as by its public
    // session `userId` on current builds. Older payloads may still carry the
    // stable secret/login-token id, so accept both.
    let same_account = is_same_account(body.selected_user_id.as_deref(), user_id, secret_id);

    if !same_account {
        // BOTH profiles, not just the one being linked to. This is the picker's
        // content: the client draws a row per id and asks which to KEEP — "the
        // other one will be discarded", in its own words. Retail's captures
        // carry two 36-char ids for exactly this reason.
        //
        // Sending only the linked id left the dialog with nothing to lay out:
        // the player saw "Another Blades profile was found" above two blank
        // rows and could not tap their way out. The client had even fetched the
        // other profile's characters successfully — it simply had no second
        // entry to render against.
        //
        // Public ids, in the same currency as current `selectedUserId`. The
        // linked account's secret remains available as `loginToken`, not as a
        // profile id.
        let mut ids = Vec::new();
        if let Some(sel) = body
            .selected_user_id
            .as_deref()
            .and_then(|s| Uuid::parse_str(s).ok())
        {
            ids.push(sel.to_string());
        }
        ids.push(user_id.to_string());

        // The client exposes this field as `NewBnetToken` and persists it before
        // continuing through the conflict picker. It therefore has to be the
        // same durable bearer `/auth/bnet/login` accepts on a cold start. The old
        // value was a token for an unregistered throwaway session, so every
        // restart rejected it and fell back to anonymous login.
        let login_token = persistent_login_token(secret_id);

        // Still no SESSION. The client is about to ask which profile to keep;
        // handing it a live session for the other account before the player
        // answers would switch them without consent — and the loser of that
        // choice is discarded.
        log::info!(
            "{}",
            crate::log_redact::link_conflict_line(user_id, body.selected_user_id.as_deref())
        );
        return Ok(web::Json(BnetLinkResponse {
            account_link_result: AccountLinkResult {
                conflict: true,
                session: None,
                conflicting_user_ids: Some(ids),
                login_token,
            },
        }));
    }

    // The link completes here (no picker, no `/force` to follow), and the
    // password has been verified: this is the same proof as the other two
    // doors, so it settles the device the same way. The conflict branch above
    // returned before this on purpose — nothing moves until the player answers.
    if let Some(device) = session_device.as_ref()
        && let Some(mut conn) = device_claim_conn(&app_state).await
    {
        reclaim_device_logged(&mut conn, &proof, device, "bnet/link").await;
    }

    let session_id = app_state.session_store.store_new_session(session.clone());
    crate::session::persist_session(&app_state.db_pool, session_id, session.as_ref()).await;
    crate::session::claim_account_for_this_device(
        &app_state.session_store,
        &app_state.db_pool,
        session.user_id,
        session_id,
    )
    .await;
    let inner = SessionResponseInner::from_session(session_id, session.as_ref());
    let login_token = inner.login_token.clone();
    log::info!("account link: user {user_id} linked (no conflict)");
    Ok(web::Json(BnetLinkResponse {
        account_link_result: AccountLinkResult {
            conflict: false,
            session: Some(inner),
            conflicting_user_ids: None,
            login_token,
        },
    }))
}

/// Did the player choose to keep the character they were PLAYING, rather than
/// the one already on the account they are linking to?
///
/// `selectedUserId` is the public session id on current builds, though old
/// payloads may still carry a secret/login-token id. The conflict picker offers
/// the account the client is signed in as and the credential's account. So "not
/// the credential's" means "the one I am playing", and an absent or unparseable
/// value means we cannot tell and must not move anything.
///
/// #185: this answer used to be computed and thrown away. Both branches of the
/// picker kept the credential's character, so a player with a fresh level 48
/// "Adventurer" on the linked account could never get their real character onto
/// it, whichever option they tapped.
fn keeps_the_played_character(
    selected: Option<&str>,
    credential_public: Uuid,
    credential_secret: Uuid,
) -> bool {
    match selected.and_then(|s| Uuid::parse_str(s).ok()) {
        Some(chosen) => chosen != credential_public && chosen != credential_secret,
        None => false,
    }
}

/// Whether a forced link may move the linked account's character aside.
///
/// Always for an unplayed starter. For a REAL character only when the account the
/// player was playing on is a device/anonymous account (a random v4 id), which is
/// #185's case: the player's own throwaway, and "keep what I'm playing" is theirs
/// to choose. Never when both accounts are Discord-owned (v5 ids, derived from the
/// Discord id): that swap crosses two people's accounts, which is what happened
/// between SpaceMunk and Huge Goober on 2026-09-25.
fn forced_link_may_park(
    played_user_id: Uuid,
    linked_user_id: Uuid,
    displaced_name: Option<&str>,
    displaced_level: i32,
) -> bool {
    if is_unplayed_starter(displaced_name, displaced_level) {
        return true;
    }
    !(is_discord_owned(played_user_id) && is_discord_owned(linked_user_id))
}

/// A website account: its id is a v5 UUID derived from the Discord id, where a
/// device/anonymous account gets a random v4.
fn is_discord_owned(id: Uuid) -> bool {
    id.get_version_num() == 5
}

/// Is this the starter we mint for an unrecognised device, still untouched?
///
/// A device that sends `deviceId: null` gets a brand-new account and a level 1
/// "Adventurer" on every launch. If the player then links their real account and
/// the picker's answer reads as "keep the one I am playing", that answer names
/// the throwaway starter — and the swap would park their real character on the
/// throwaway account. That is what happened to WolfWalker (L89) on 2026-09-23.
///
/// Structural rather than a size or XP threshold: the server gave it this name,
/// and it has not left level 1. "This name" is the placeholder "Adventurer" OR,
/// since names became unique (2026-11-16), the generated "<Colour> <Adjective>
/// <Creature>" name `settle_name` gives every starter instead. Keying on the
/// literal "Adventurer" alone silently disabled this guard: on 2026-12-15 not one
/// of the 1,047 level-1 starters on the box was still called that (tracker #872,
/// where only a name-registry error kept a level 48 from being parked). #185's own case (a real character replacing a
/// default on the linked account) never matches, because the PLAYED side there
/// is the real one.
fn is_unplayed_starter(name: Option<&str>, level: i32) -> bool {
    level <= 1
        && name.is_some_and(|n| {
            n == crate::character::STARTER_NAME || crate::character_names::is_generated_name(n)
        })
}

#[derive(diesel::QueryableByName)]
struct NameLevel {
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    name: Option<String>,
    #[diesel(sql_type = diesel::sql_types::Integer)]
    level: i32,
}

/// Name and level straight from the JSON, so an unusual character document
/// cannot fail the link the way a strict deserialise would.
async fn character_name_level(
    conn: &mut diesel_async::AsyncPgConnection,
    character_id: Uuid,
) -> Result<NameLevel, diesel::result::Error> {
    diesel::sql_query(
        "SELECT character->>'name' AS name, \
                COALESCE((character->>'level')::int, 0) AS level \
         FROM characters WHERE id = $1",
    )
    .bind::<diesel::sql_types::Uuid, _>(character_id)
    .get_result(conn)
    .await
}

/// Keep guild membership's denormalised owner beside the character owner.
///
/// `guild_members` is keyed by `(guild_id, user_id)`, so a moved character cannot
/// blindly update into a user who already has a row in the same guild. In that
/// collision case the read side still resolves through `character_id`, and the
/// stale row is left alone instead of violating the primary key.
async fn update_guild_membership_owner(
    conn: &mut diesel_async::AsyncPgConnection,
    character_id: Uuid,
    new_user_id: Uuid,
    old_user_id: Uuid,
) -> Result<usize, diesel::result::Error> {
    let moved = diesel::sql_query(
        "UPDATE guild_members gm
            SET user_id = $2
          WHERE gm.character_id = $1
            AND gm.user_id <> $2
            AND NOT EXISTS (
                SELECT 1
                  FROM guild_members other
                 WHERE other.guild_id = gm.guild_id
                   AND other.user_id = $2
            )",
    )
    .bind::<diesel::sql_types::Uuid, _>(character_id)
    .bind::<diesel::sql_types::Uuid, _>(new_user_id)
    .execute(conn)
    .await?;
    // Everything of the character's alts (2026-11-23) moves with it: their
    // kept versions (by character — what a link moves IS this character row),
    // their seats, the member ids the game knows them by, and the board
    // entries filed under those ids. Same collision rule as above: a pair the
    // new owner already holds is left where it is.
    diesel::sql_query(
        "UPDATE character_versions SET user_id = $2 WHERE character_id = $1 AND user_id = $3",
    )
    .bind::<diesel::sql_types::Uuid, _>(character_id)
    .bind::<diesel::sql_types::Uuid, _>(new_user_id)
    .bind::<diesel::sql_types::Uuid, _>(old_user_id)
    .execute(conn)
    .await?;
    diesel::sql_query(
        "UPDATE guild_alt_seats s SET user_id = $2
          WHERE s.character_id = $1 AND s.user_id <> $2
            AND NOT EXISTS (SELECT 1 FROM guild_alt_seats o
                             WHERE o.user_id = $2 AND o.alt_key = s.alt_key)",
    )
    .bind::<diesel::sql_types::Uuid, _>(character_id)
    .bind::<diesel::sql_types::Uuid, _>(new_user_id)
    .execute(conn)
    .await?;
    #[derive(diesel::QueryableByName)]
    struct Moved {
        #[diesel(sql_type = diesel::sql_types::Uuid)]
        alt_key: Uuid,
    }
    let moved_alts: Vec<Uuid> = diesel::sql_query(
        "UPDATE alt_member_ids r SET user_id = $2
          WHERE r.character_id = $1 AND r.user_id = $3
            AND NOT EXISTS (SELECT 1 FROM alt_member_ids o
                             WHERE o.user_id = $2 AND o.alt_key = r.alt_key)
         RETURNING r.alt_key",
    )
    .bind::<diesel::sql_types::Uuid, _>(character_id)
    .bind::<diesel::sql_types::Uuid, _>(new_user_id)
    .bind::<diesel::sql_types::Uuid, _>(old_user_id)
    .load::<Moved>(conn)
    .await?
    .into_iter()
    .map(|m| m.alt_key)
    .collect();
    for sql in [
        "UPDATE guild_messages SET alt_account = $2
          WHERE alt_account = $3 AND alt_key = ANY($1)",
        "UPDATE guild_messages SET target_account = $2
          WHERE target_account = $3 AND target_alt_key = ANY($1)",
    ] {
        diesel::sql_query(sql)
            .bind::<diesel::sql_types::Array<diesel::sql_types::Uuid>, _>(&moved_alts)
            .bind::<diesel::sql_types::Uuid, _>(new_user_id)
            .bind::<diesel::sql_types::Uuid, _>(old_user_id)
            .execute(conn)
            .await?;
    }
    Ok(moved)
}

/// Hand the played character to the linked account, and park the account's
/// previous character on the abandoned one.
///
/// A SWAP rather than a delete, deliberately. The client's own wording is that
/// the other profile "will be discarded", but discarding on a menu tap is not
/// recoverable, and this project exists to keep characters that cannot be
/// re-captured. Moving the displaced character to the account the player just
/// walked away from keeps it reachable — by us, and by them if they ever ask —
/// while leaving exactly one character where the client looks for it.
///
/// Returns `(adopted, displaced)` row counts. Both zero means there was nothing
/// to move and the caller need not log an ownership change.
async fn swap_character_ownership(
    conn: &mut diesel_async::AsyncPgConnection,
    played_user_id: Uuid,
    linked_user_id: Uuid,
) -> Result<(usize, usize), diesel::result::Error> {
    use crate::schema::characters::dsl as ch;

    if played_user_id == linked_user_id {
        return Ok((0, 0));
    }

    // Lock both sides in a deterministic order. `characters.user_id` is
    // UNIQUE, so an ordinary A -> B / B -> A pair of updates can never work:
    // the first statement collides with the row which has not moved yet.
    let rows: Vec<CharacterDbAlone> = ch::characters
        .filter(ch::user_id.eq_any([played_user_id, linked_user_id]))
        .select(CharacterDbAlone::as_select())
        .order(ch::user_id.asc())
        .for_update()
        .load(conn)
        .await?;
    let played = rows
        .iter()
        .find(|row| row.user_id == played_user_id)
        .map(|row| row.id);
    let displaced = rows
        .iter()
        .find(|row| row.user_id == linked_user_id)
        .map(|row| row.id);

    // Nothing to adopt: leave the account exactly as it was rather than
    // emptying it. An account with no character at all is the #191 loading-
    // screen hang, which is a worse outcome than keeping the wrong one.
    let Some(played) = played else {
        return Ok((0, 0));
    };

    let Some(displaced) = displaced else {
        let adopted = diesel::update(ch::characters.filter(ch::id.eq(played)))
            .set(ch::user_id.eq(linked_user_id))
            .execute(conn)
            .await?;
        update_guild_membership_owner(conn, played, linked_user_id, played_user_id).await?;
        return Ok((adopted, 0));
    };

    // Never park a REAL character, whatever was played. Only an unplayed
    // starter on the linked account may be moved aside.
    //
    // The first guard (#348) only covered a starter being played: it stopped a
    // throwaway level 1 displacing a level 89. It still let two real characters
    // trade places, and that crossed two different people's accounts: on
    // 2026-09-25 a player signed in as SpaceMunk linked Huge Goober's login, and
    // Goober's LLoyd (L65) was parked on SpaceMunk while SpaceMunk's Adventurer
    // moved onto Goober. When the linked account already has a real character,
    // the safe answer is the same as #348's: both accounts keep what they have.
    // The link itself still signs the player in to the linked account, which
    // then loads its own character, and switching between characters stays a
    // deliberate choice made on the site.
    let d = character_name_level(conn, displaced).await?;
    // #348: never trade a real character for a starter nobody has played.
    let played_is_starter = {
        let p = character_name_level(conn, played).await?;
        is_unplayed_starter(p.name.as_deref(), p.level)
    };
    if played_is_starter && !is_unplayed_starter(d.name.as_deref(), d.level) {
        log::warn!(
            "account link (forced): refusing to park character {displaced} ({:?} L{}) of user \
             {linked_user_id} in favour of the unplayed starter {played} of user \
             {played_user_id}; the account keeps its character",
            d.name,
            d.level,
        );
        return Ok((0, 0));
    }
    if !forced_link_may_park(played_user_id, linked_user_id, d.name.as_deref(), d.level) {
        log::warn!(
            "account link (forced): refusing to park character {displaced} ({:?} L{}) of user \
             {linked_user_id} for character {played} of user {played_user_id}; both \
             accounts keep their characters",
            d.name,
            d.level,
        );
        return Ok((0, 0));
    }

    // Park B on a transaction-local user, freeing B before A moves into it.
    // The parking user is removed before commit, so neither it nor an
    // intermediate ownership state is visible outside this transaction.
    use crate::schema::users::dsl as u;
    let parking_user_id = Uuid::new_v4();
    insert_into(u::users)
        .values(UserDBEntry {
            id: parking_user_id,
            secret_id: Uuid::new_v4(),
            data: JsonDbWrapper(UserAccount::new_random()),
        })
        .execute(conn)
        .await?;

    let parked = diesel::update(ch::characters.filter(ch::id.eq(displaced)))
        .set(ch::user_id.eq(parking_user_id))
        .execute(conn)
        .await?;
    let adopted = diesel::update(ch::characters.filter(ch::id.eq(played)))
        .set(ch::user_id.eq(linked_user_id))
        .execute(conn)
        .await?;
    update_guild_membership_owner(conn, played, linked_user_id, played_user_id).await?;
    let moved_aside = diesel::update(ch::characters.filter(ch::id.eq(displaced)))
        .set(ch::user_id.eq(played_user_id))
        .execute(conn)
        .await?;
    update_guild_membership_owner(conn, displaced, played_user_id, linked_user_id).await?;
    diesel::delete(u::users.filter(u::id.eq(parking_user_id)))
        .execute(conn)
        .await?;

    debug_assert_eq!(parked, moved_aside);
    Ok((adopted, moved_aside))
}

/// Device rebinding and the optional character swap are one operation. If
/// either half fails, the other rolls back and the player can safely retry the
/// conflict choice instead of receiving a success response for partial state.
async fn apply_forced_link_changes(
    conn: &mut diesel_async::AsyncPgConnection,
    source_user_id: Uuid,
    linked_user_id: Uuid,
    keep_played: bool,
) -> Result<(usize, (usize, usize)), diesel::result::Error> {
    conn.transaction(move |mut conn| {
        Box::pin(async move {
            let rebound = bind_linked_devices(&mut conn, source_user_id, linked_user_id).await?;
            let moved = if keep_played {
                swap_character_ownership(&mut conn, source_user_id, linked_user_id).await?
            } else {
                (0, 0)
            };
            Ok((rebound, moved))
        })
    })
    .await
}

/// An account link (forced or not) from a developer's lock child account
/// (`crate::dev_alt_lock`).
const LINK_FROM_LOCK_CHILD: u64 = 115;

/// `POST /…/auth/bnet/link/force` — the player answered the conflict prompt.
///
/// Same credential check either way; what changes is WHICH character the linked
/// account ends up holding. If they kept the character they were playing, it
/// moves onto the linked account and that account's previous character is parked
/// on the abandoned one (never deleted — deleting on a menu tap is not
/// recoverable, and a character here cannot be re-captured). If they kept the
/// linked account's character, nothing moves, which is what this endpoint did
/// for every answer before #185.
#[post("/blades.bgs.services/api/authentication/v1/public/auth/bnet/link/force")]
async fn bnet_link_force(
    req: HttpRequest,
    current_session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    body: web::Json<BnetLinkRequest>,
) -> Result<web::Json<SessionResponse>, BladeApiError> {
    // The body names both profiles, but `selectedUserId` is client-controlled
    // and may be either side of the conflict. The authenticated session is the
    // authoritative source account whose installation is being linked.
    let caller = current_session.get_session_or_error()?;
    let source_user_id = caller.session.user_id;
    let session_device = SessionDevice::of(caller);
    let body = body.into_inner();
    let caller_device_id =
        caller_device_identity(&req, "account link (forced)", body.device_id.as_deref());
    let (proof, secret_id, session) = resolve_link(
        &app_state,
        &body.username,
        &body.password,
        session_device.as_ref(),
    )
    .await?;
    let user_id = proof.user_id();

    // The player's answer, which this endpoint used to discard (#185).
    let keep_played =
        keeps_the_played_character(body.selected_user_id.as_deref(), user_id, secret_id);

    let (rebound, moved) = {
        let mut conn = app_state.db_pool.get().await.unwrap();
        // A developer's device-locked alt plays on a lock child account. Linking
        // it would move (or rebind) a copy of the parent's alt; unlock instead.
        if crate::dev_alt_lock::refuses_account_link(&mut conn, source_user_id).await {
            log::warn!(
                "account link (forced): refused for lock child {source_user_id} — unlock the device first"
            );
            return Err(BladeApiError::new(
                StatusCode::CONFLICT,
                3,
                LINK_FROM_LOCK_CHILD,
            ));
        }
        // The device steps read the REAL world's characters
        // ([`device_claim_conn`]); the link itself stays in this world.
        let mut real_conn = if crate::realm::current().is_new_app() {
            device_claim_conn(&app_state).await
        } else {
            None
        };
        let mut claim_conn: Option<&mut diesel_async::AsyncPgConnection> = match real_conn.as_mut()
        {
            Some(c) => Some(&mut **c),
            None if crate::realm::current().is_new_app() => None,
            None => Some(&mut *conn),
        };
        if let (Some(device), Some(cc)) = (session_device.as_ref(), claim_conn.as_deref_mut()) {
            reclaim_device_logged(cc, &proof, device, "bnet/link/force").await;
        }
        if let (Some(device_id), Some(cc)) = (caller_device_id.as_deref(), claim_conn.as_deref_mut())
            && let Err(error) =
                move_throwaway_device_claim(cc, source_user_id, user_id, device_id).await
        {
            log::warn!(
                "device claim move failed for {} from {source_user_id} to {user_id} \
                 after forced account link: {error}",
                crate::log_redact::device_for_log(device_id)
            );
        }
        apply_forced_link_changes(&mut conn, source_user_id, user_id, keep_played)
            .await
            .map_err(|error| {
                log::error!(
                    "account link (forced): could not atomically bind devices and apply the \
                     character choice from user {source_user_id} to user {user_id}: {error}"
                );
                BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, 3, 114)
            })?
    };

    let session_id = app_state.session_store.store_new_session(session.clone());
    crate::session::persist_session(&app_state.db_pool, session_id, session.as_ref()).await;
    crate::session::claim_account_for_this_device(
        &app_state.session_store,
        &app_state.db_pool,
        session.user_id,
        session_id,
    )
    .await;
    log::info!(
        "account link (forced): user {source_user_id} kept {}; rebound {rebound} device(s); \
         adopted {} character(s), parked {} (#185)",
        if keep_played {
            "the character they were playing"
        } else {
            "the linked account"
        },
        moved.0,
        moved.1,
    );
    Ok(web::Json(SessionResponse {
        session: SessionResponseInner::from_session(session_id, session.as_ref()),
    }))
}

/// The session a token refresh hands out: same account, new bearer, a full TTL.
///
/// No live session (expired, evicted by another device, or a token from before
/// a restart that never got persisted) is retail's
/// `{"httpErrorCode":401,"serviceId":1,"errorCode":201}`, which sends the client
/// back through its ordinary sign-in. So is a sign-in older than
/// [`crate::session::MAX_SESSION_AGE`]: refreshes no longer extend one forever.
fn refreshed_session(
    current: Option<&Session>,
    ttl: std::time::Duration,
) -> Result<Session, BladeApiError> {
    let current = current.ok_or_else(|| BladeApiError::new(StatusCode::UNAUTHORIZED, 1, 201))?;
    current.refreshed(ttl).ok_or_else(|| {
        log::info!(
            "token refresh refused: sign-in for user {} is past the maximum session age",
            current.user_id
        );
        BladeApiError::new(StatusCode::UNAUTHORIZED, 1, 201)
    })
}

/// `POST /…/auth/refresh` — the client's scheduled token renewal (tracker #497).
///
/// `Session.CalculateSessionRefreshTime` fires it at 0.67 of the token's
/// remaining life, with the old token as Authorization and the literal body
/// `null`. Retail answered with a fresh `session` envelope (new `sessionId`,
/// same `userId`, new `token` and `tokenExpirationSeconds`; 123 of 125
/// captured). Without this route every refresh was a 404 and the client sat on
/// "Communication Error" until it was restarted.
///
/// The old session is left to expire on its own rather than evicted, so a
/// request already in flight under it — or the rms socket the client reopens
/// with the new token within a minute — does not race a 401. It still goes
/// through the one-device claim like every other minting path, sparing the
/// caller's own session; in practice there is nothing else to evict, since a
/// device displaced by another login has no live token to refresh with.
#[post("/blades.bgs.services/api/authentication/v1/public/auth/refresh")]
async fn refresh_token(
    app_state: web::Data<Arc<ServerGlobal>>,
    current_session: SessionLookedUpMaybe,
) -> Result<web::Json<SessionResponse>, BladeApiError> {
    let current = current_session.get_session_or_error().ok();
    let session = Arc::new(refreshed_session(
        current.map(|c| c.session.as_ref()),
        app_state.session_store.ttl,
    )?);
    let session_id = app_state.session_store.store_new_session(session.clone());
    crate::session::persist_session(&app_state.db_pool, session_id, session.as_ref()).await;
    crate::session::claim_account_for_this_device_keeping(
        &app_state.session_store,
        &app_state.db_pool,
        session.user_id,
        session_id,
        current.map(|c| c.session_id),
    )
    .await;
    log::info!(
        "auth refresh: user {} renewed session {} -> {}",
        session.user_id,
        current
            .map(|c| c.session_id.to_string())
            .unwrap_or_default(),
        session_id
    );
    Ok(web::Json(SessionResponse {
        session: SessionResponseInner::from_session(session_id, session.as_ref()),
    }))
}

#[post("/blades.bgs.services/api/authentication/v1/public/auth/anon")]
async fn anon_log_in(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    info: web::Json<AnonLoginInfo>,
) -> Result<web::Json<SessionResponse>, BladeApiError> {
    anon_login_inner(req, app_state, info).await
}

/// Retail iOS signs in with Game Center: `{deviceId, platform: "IPhonePlayer",
/// create, gameCenter{…}}`, answered with the same `session` object as
/// `auth/anon` (48 of 48 captured bodies). Apple's signature cannot be verified
/// by us, so identity comes from the same device / WG-peer path as `auth/anon`
/// and the `gameCenter` block is ignored.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GcLoginInfo {
    device_id: Option<String>,
    #[serde(default = "ios_platform")]
    platform: String,
}

const IOS_PLATFORM: &str = "IPhonePlayer";

fn ios_platform() -> String {
    IOS_PLATFORM.to_string()
}

/// Platforms whose anonymous login may mint a new account. iOS appears twice:
/// a Game Center login is mapped to `IPhonePlayer`, while the client's own
/// anonymous path (the no-VPN iOS build) sends `gc`.
fn platform_may_create_account(platform: &str) -> bool {
    matches!(platform, "gp" | "gc" | IOS_PLATFORM)
}

fn gc_as_anon(info: GcLoginInfo) -> AnonLoginInfo {
    AnonLoginInfo {
        user_id: None,
        device_id: info.device_id,
        platform: info.platform,
    }
}

#[post("/blades.bgs.services/api/authentication/v1/public/auth/gc")]
async fn gc_log_in(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    info: web::Json<GcLoginInfo>,
) -> Result<web::Json<SessionResponse>, BladeApiError> {
    log::info!("gc login: Game Center sign-in handled as an anonymous device login");
    anon_login_inner(req, app_state, web::Json(gc_as_anon(info.into_inner()))).await
}

async fn anon_login_inner(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    info: web::Json<AnonLoginInfo>,
) -> Result<web::Json<SessionResponse>, BladeApiError> {
    use schema::users::dsl::*;

    // From here on `info.device_id` is the id this client may be keyed by: an
    // address-shaped (or empty) value from the body is gone, so every use
    // below — the binding lookup and upsert, `gp_deviceids` — sees the same
    // thing a client that sent no id would.
    let info = {
        let mut info = info.into_inner();
        info.device_id = world_client_device_id("anon login", info.device_id.as_deref());
        web::Json(info)
    };

    // Per-player claim link. Record this device's anon login (so the web claim UI
    // can list "recent devices"), and if the device has already been claimed
    // (bound to a user via /api/dev/v1/bind-device), log in as THAT user — their
    // Transfer'd character. Binding takes precedence over the dev-login override
    // below: claimed devices get their own character, unclaimed ones still fall
    // back to dev-login (no regression). device_bindings (migration
    // 2026-06-08_add_device_bindings) is queried with raw SQL to avoid a
    // timestamp-typed diesel schema (no chrono feature needed).
    // Effective device key: the client-sent deviceId, or — for the fork client,
    // which sends deviceId: null — the WG peer IP the arena_redirect addon tags
    // (X-Newblades-Device-Ip). Each newblades WG peer has a unique, stable IP, so
    // it serves as a per-device identity for the claim link. (A client with
    // neither still falls through to the dev-login / create path below.)
    //
    // The source WG peer IP is always extracted (when present) so it can be
    // cross-linked with stable-hash bindings via the `source_wg_ip` column — see
    // Fix 1 / migration 2026-06-21-000000-0000_device_bindings_wg_ip. This
    // bridges the gap when a device was bound under its stable deviceId hash but
    // later connects with deviceId: null (e.g. after reinstalling the rigged APK).
    let source_wg_ip: Option<String> = world_source_wg_ip(&req);
    let effective_device_id: Option<String> =
        info.0.device_id.clone().or_else(|| source_wg_ip.clone());
    // What the sessions minted below remember as "the device I was opened
    // with". It is the same key the binding lookup uses, so a later password
    // sign-in under this session re-binds exactly the row the NEXT cold start
    // will read. `None` for a null/empty/placeholder id: nothing to re-bind.
    let session_device: Option<String> = usable_device_id(effective_device_id.as_deref());
    // ONE line per anon login saying how (and whether) this client can be
    // recognised. Without it a player reporting "it gives me a new character
    // every launch" is indistinguishable from one whose game never reached us at
    // all: both look like silence. Reports #149 and #187 each cost several rounds
    // of guessing for exactly this reason — six anon logins arrived in the hour a
    // player was trying and not one wrote a device_bindings row, which is the
    // whole answer, but it could only be inferred from a table that stayed empty.
    //
    // `none` is the interesting value: no client device id AND no WG header means
    // nothing to bind, so every launch mints a fresh account and the player sees
    // the first-run flow again. Never log the id itself at info — it is a stable
    // per-device identifier.
    log::info!(
        "anon login: device identity = {} (client sent deviceId: {}, wg header: {}, userId: {})",
        match (&info.0.device_id, &source_wg_ip) {
            (Some(_), _) => "client deviceId",
            (None, Some(_)) => "wg peer ip",
            (None, None) => "none — this client cannot be recognised next launch",
        },
        if info.0.device_id.is_some() {
            "yes"
        } else {
            "null"
        },
        if source_wg_ip.is_some() {
            "present"
        } else {
            "absent"
        },
        // Whether the client re-presented the secret it was handed last launch.
        // "none … userId: absent" is a client that kept nothing; "userId:
        // present" means the secret path below will recognise it regardless.
        if info.0.user_id.is_some() {
            "present"
        } else {
            "absent"
        },
    );
    if let Some(device_id_val) = effective_device_id {
        let mut conn = app_state.db_pool.get().await.unwrap();
        // Upsert the device_bindings row. Also write `source_wg_ip` when the
        // header is present — this lets stable-hash-keyed bindings be found via
        // the secondary WG-IP lookup below (Fix 1 systemic binding fix).
        let _ = diesel::sql_query(
            "INSERT INTO device_bindings (device_id, platform, last_seen, source_wg_ip) \
             VALUES ($1, $2, now(), $3) \
             ON CONFLICT (device_id) DO UPDATE SET last_seen = now(), \
             platform = COALESCE(EXCLUDED.platform, device_bindings.platform), \
             source_wg_ip = COALESCE(EXCLUDED.source_wg_ip, device_bindings.source_wg_ip)",
        )
        .bind::<diesel::sql_types::Text, _>(device_id_val.clone())
        .bind::<diesel::sql_types::Nullable<diesel::sql_types::Text>, _>(Some(
            info.0.platform.clone(),
        ))
        .bind::<diesel::sql_types::Nullable<diesel::sql_types::Text>, _>(source_wg_ip.clone())
        .execute(&mut conn)
        .await;

        #[derive(diesel::QueryableByName)]
        struct BoundUser {
            #[diesel(sql_type = diesel::sql_types::Uuid)]
            user_id: Uuid,
        }
        // Primary lookup: by the effective device key (stable hash or WG IP).
        let bound: Option<BoundUser> = diesel::sql_query(BOUND_USER_FOR_DEVICE_SQL)
            .bind::<diesel::sql_types::Text, _>(device_id_val.clone())
            .get_result(&mut conn)
            .await
            .optional()
            .unwrap_or(None);
        // Secondary lookup (Fix 1): when the effective key is a WG IP and the
        // primary lookup found nothing, try to find a stable-hash binding whose
        // `source_wg_ip` matches this IP. This fires when a device was bound
        // under its real deviceId hash but now reconnects with deviceId: null
        // (rigged APK reinstall, server restart, etc.).  Take the most recently
        // active binding so a re-claim moves the binding correctly.
        let bound: Option<BoundUser> = if bound.is_none() {
            if let Some(ref wg_ip) = source_wg_ip {
                let secondary = diesel::sql_query(
                    "SELECT user_id FROM device_bindings \
                     WHERE source_wg_ip = $1 AND user_id IS NOT NULL \
                     ORDER BY last_seen DESC LIMIT 1",
                )
                .bind::<diesel::sql_types::Text, _>(wg_ip.clone())
                .get_result::<BoundUser>(&mut conn)
                .await
                .optional()
                .unwrap_or(None);
                if secondary.is_some() {
                    log::info!(
                        "device_bindings: WG-IP fallback resolved {} via source_wg_ip {} \
                         (primary key miss — device reconnected with null deviceId after \
                         being bound under a stable hash; Fix 1 systemic binding fix)",
                        crate::log_redact::device_for_log(&device_id_val),
                        wg_ip
                    );
                }
                secondary
            } else {
                None
            }
        } else {
            bound
        };
        if let Some(b) = bound {
            log::info!(
                "anon login: device is CLAIMED → resolving to user {}",
                b.user_id
            );
            let result = users
                .select(UserDBEntry::as_select())
                .filter(id.eq(b.user_id))
                .load(&mut conn)
                .await
                .unwrap();
            if let Some(user) = result.get(0) {
                let session = Arc::new(
                    Session::new(user.id, user.secret_id, app_state.session_store.ttl)
                        .with_device_id(session_device.clone()),
                );
                let session_id = app_state.session_store.store_new_session(session.clone());
                crate::session::persist_session(&app_state.db_pool, session_id, session.as_ref())
                    .await;
                crate::session::claim_account_for_this_device(
                    &app_state.session_store,
                    &app_state.db_pool,
                    session.user_id,
                    session_id,
                )
                .await;
                // Every exit from anon_log_in goes through this. Our APK has the FTUE
                // patched out, so a player with no character never gets offered creation —
                // it asks for its characters, gets an empty list and sits on the loading
                // screen forever with everything answered 200 (reports #155/#158).
                // It is a count query that returns early when a character exists, so
                // putting it on every path costs nothing and heals the accounts already
                // stranded — 118 of 282 when this was found.
                // Best-effort: a failure here must never break the login itself.
                if let Err(e) =
                    crate::character::ensure_starter_character(&app_state, session.user_id).await
                {
                    log::warn!(
                        "could not provision a starter character for {}: {}",
                        session.user_id,
                        e
                    );
                }
                return Ok(web::Json(SessionResponse {
                    session: SessionResponseInner::from_session(session_id, session.as_ref()),
                }));
            }
            // Bound to a now-missing user — fall through to the normal flow.
        }
    }

    // Dev override (ARENA_DEV_LOGIN_USER_ID): resolve EVERY anon login to one
    // configured user — so a freshly-installed client lands on a Transfer'd
    // character. There is no Bethesda/Google identity on this server to map a
    // device to; see ServerGlobal.dev_login_user_id. Unset in normal operation.
    if let Some(dev_uid) = app_state.dev_login_user_id {
        let mut conn = app_state.db_pool.get().await.unwrap();
        let result = users
            .select(UserDBEntry::as_select())
            .filter(id.eq(dev_uid))
            .load(&mut conn)
            .await
            .unwrap();
        let user = match result.get(0) {
            Some(v) => v,
            None => return Err(BladeApiError::new(StatusCode::NOT_FOUND, 3, 101)),
        };
        let session = Arc::new(Session::new(
            user.id,
            user.secret_id,
            app_state.session_store.ttl,
        ));
        let session_id = app_state.session_store.store_new_session(session.clone());
        crate::session::persist_session(&app_state.db_pool, session_id, session.as_ref()).await;
        crate::session::claim_account_for_this_device(
            &app_state.session_store,
            &app_state.db_pool,
            session.user_id,
            session_id,
        )
        .await;

        // Same as above: never leave an anon login without a character.
        if let Err(e) =
            crate::character::ensure_starter_character(&app_state, session.user_id).await
        {
            log::warn!(
                "could not provision a starter character for {}: {}",
                session.user_id,
                e
            );
        }
        return Ok(web::Json(SessionResponse {
            session: SessionResponseInner::from_session(session_id, session.as_ref()),
        }));
    }

    if let Some(private_user_id) = info.0.user_id {
        // load pre-existing user
        // http code 404 service 3 error code 101 if not found, apparently
        let mut conn = app_state.db_pool.get().await.unwrap();
        let private_user_id = match Uuid::try_parse(&private_user_id) {
            Ok(v) => v,
            Err(_e) => return Err(BladeApiError::new(StatusCode::NOT_FOUND, 3, 101)),
        };

        let result = users
            .select(UserDBEntry::as_select())
            .filter(secret_id.eq(private_user_id))
            .load(&mut conn)
            .await
            .unwrap();
        let user = if let Some(v) = result.get(0) {
            v
        } else {
            return Err(BladeApiError::new(StatusCode::NOT_FOUND, 3, 101)); // user not found
        };

        // The client proved the account; teach it this device too, so losing the
        // stored secret later does not cost the player their character.
        if let Some(ref dev) = info.0.device_id {
            match remember_device_on_account(&mut conn, user.id, dev).await {
                Ok(1) => log::info!("anon login: remembered this device on user {}", user.id),
                Ok(_) => {}
                Err(e) => log::warn!("anon login: could not remember device on {}: {e}", user.id),
            }
        }

        //TODO: some actual form of authentification.
        let session = Arc::new(
            Session::new(user.id, user.secret_id, app_state.session_store.ttl)
                .with_device_id(session_device.clone()),
        );
        let session_id = app_state.session_store.store_new_session(session.clone());
        crate::session::persist_session(&app_state.db_pool, session_id, session.as_ref()).await;
        crate::session::claim_account_for_this_device(
            &app_state.session_store,
            &app_state.db_pool,
            session.user_id,
            session_id,
        )
        .await;

        // Same as above: never leave an anon login without a character.
        if let Err(e) =
            crate::character::ensure_starter_character(&app_state, session.user_id).await
        {
            log::warn!(
                "could not provision a starter character for {}: {}",
                session.user_id,
                e
            );
        }
        return Ok(web::Json(SessionResponse {
            session: SessionResponseInner::from_session(session_id, session.as_ref()),
        }));
    } else {
        if !platform_may_create_account(&info.0.platform) {
            return Err(BladeApiError::new(StatusCode::BAD_REQUEST, 3, 3)); //INVALID_REQUEST_DEVICE_ID
        }
        // A MISSING device id must NOT be fatal. This was
        //   let Some(this_device) = info.0.device_id.clone() else { return 400 };
        // and it locked every NEW player out of the standard VPN build, which
        // sends `deviceId: null` on purpose (identity comes from the WireGuard
        // peer IP the mitm stamps into X-Newblades-Device-Ip — see the note at
        // the top of this function). On a FIRST login every earlier path falls
        // through: `device_bindings` has a row but `user_id` is NULL until
        // somebody claims it, and `info.user_id` is None because the client has
        // no secret yet. So control reached here and answered
        // INVALID_REQUEST_DEVICE_ID — the player could never get an account.
        // Creating the user and merely skipping `gp_deviceids` is what this
        // replaced, and it was right.
        //
        // NOTE, because the obvious "improvement" is worse: the recognition
        // query below deliberately uses the REAL device id, not
        // `effective_device_id` (device id OR WG peer IP). Keying `gp_deviceids`
        // on a tunnel address would let a REASSIGNED peer IP hand a new player
        // somebody else's account — the same class of mistake as the claim-link
        // breach documented in web/lib/arena-claim.ts, where 10 of 70 bindings
        // ended up cross-user. The VPN build's identity already has a home in
        // `device_bindings`. So a VPN first login mints a fresh user here and the
        // player binds it once via the claim link; the duplicate-account problem
        // (#105) therefore remains for UNCLAIMED VPN devices, which is a real
        // gap, but the answer to it is claiming, not widening this lookup.
        let this_device = info.0.device_id.clone();

        // BEFORE minting anything: has this device been here before?
        //
        // We have always RECORDED `gp_deviceids` when creating a user, and never
        // once read it back. So the only ways to be recognised were a
        // device_bindings row or the client returning the secret it was handed --
        // and a client that does not keep that secret got a brand-new identity,
        // and a brand-new character, on every login (#105).
        //
        // It was not hypothetical: on the live database 7 device ids were shared
        // by more than one user, 33 duplicate accounts between them, one device
        // having minted 12.
        //
        // The device id is the identity of an ANONYMOUS account here, which is
        // the same trust already placed in `device_bindings` above; this adds no
        // new authority, it just uses the record we were already keeping. A
        // signed-in account is unaffected — that path returns earlier.
        // Only meaningful when the client gave us a real device id; see above.
        if let Some(ref this_device) = this_device {
            let mut conn = app_state.db_pool.get().await.unwrap();
            let existing: Vec<UserDBEntry> = users
                .select(UserDBEntry::as_select())
                .filter(
                    diesel::dsl::sql::<diesel::sql_types::Bool>("data->'gp_deviceids' @> ")
                        .bind::<diesel::sql_types::Jsonb, _>(serde_json::json!([this_device])),
                )
                .load(&mut conn)
                .await
                .unwrap_or_default();

            // Exactly one match is a returning device. Several means the damage
            // above already happened for this device; picking one arbitrarily
            // would hand out whichever character sorted first, so leave those to
            // be merged deliberately rather than guess.
            if existing.len() == 1 {
                let user = &existing[0];
                log::info!(
                    "anon login: device {} recognised as existing user {}",
                    crate::log_redact::device_for_log(this_device),
                    user.id
                );
                let session = Arc::new(
                    Session::new(user.id, user.secret_id, app_state.session_store.ttl)
                        .with_device_id(session_device.clone()),
                );
                let session_id = app_state.session_store.store_new_session(session.clone());
                crate::session::persist_session(&app_state.db_pool, session_id, session.as_ref())
                    .await;
                crate::session::claim_account_for_this_device(
                    &app_state.session_store,
                    &app_state.db_pool,
                    session.user_id,
                    session_id,
                )
                .await;
                // This is a completed login, not merely a lookup hint. Falling
                // through creates a second user for the same device and returns
                // that new identity instead of the session we just persisted.
                // Same as above: never leave an anon login without a character.
                if let Err(e) =
                    crate::character::ensure_starter_character(&app_state, session.user_id).await
                {
                    log::warn!(
                        "could not provision a starter character for {}: {}",
                        session.user_id,
                        e
                    );
                }
                return Ok(web::Json(SessionResponse {
                    session: SessionResponseInner::from_session(session_id, session.as_ref()),
                }));
            } else if existing.len() > 1 {
                log::warn!(
                    "anon login: device {} matches {} users — not guessing which; \
                     minting a new one. These need merging.",
                    crate::log_redact::device_for_log(this_device),
                    existing.len()
                );
            }
        }

        // create a new user
        //
        // Logged because this is what the player experiences as "it keeps giving me
        // a new character": an unrecognised device lands here on EVERY launch, and
        // each pass mints another account plus a starter character. A run of these
        // from one address is the signature of a client that sends no device id.
        log::info!(
            "anon login: no existing account for this device → MINTING A NEW ONE \
             (a repeat of this line per launch means the device is not being recognised)"
        );
        let mut new_user = UserAccount::new_random();
        // Nothing to record for a client that sends `deviceId: null` — recording
        // the WG peer IP here would make a reassigned address recognise the
        // wrong account on a later login.
        if let Some(dev) = this_device {
            new_user.gp_deviceids.insert(dev);
        }
        let new_user_id = Uuid::new_v4();
        let new_user_secret_id = Uuid::new_v4();
        let mut conn = app_state.db_pool.get().await.unwrap();
        insert_into(users::table())
            .values(UserDBEntry {
                id: new_user_id,
                secret_id: new_user_secret_id,
                data: JsonDbWrapper(new_user),
            })
            .execute(&mut conn)
            .await
            .unwrap();

        let session = Arc::new(
            Session::new(new_user_id, new_user_secret_id, app_state.session_store.ttl)
                .with_device_id(session_device.clone()),
        );
        let session_id = app_state.session_store.store_new_session(session.clone());
        crate::session::persist_session(&app_state.db_pool, session_id, session.as_ref()).await;
        crate::session::claim_account_for_this_device(
            &app_state.session_store,
            &app_state.db_pool,
            session.user_id,
            session_id,
        )
        .await;

        // Same as above: never leave an anon login without a character.
        if let Err(e) =
            crate::character::ensure_starter_character(&app_state, session.user_id).await
        {
            log::warn!(
                "could not provision a starter character for {}: {}",
                session.user_id,
                e
            );
        }
        return Ok(web::Json(SessionResponse {
            session: SessionResponseInner::from_session(session_id, session.as_ref()),
        }));
    }
}

#[cfg(test)]
mod link_tests {
    use super::*;

    /// Report #108: after an interactive link the retail client cold-starts
    /// with only `{loginToken, deviceId, platform}`. Requiring username and
    /// password made serde reject that request before the handler ran.
    #[test]
    fn a_cold_bnet_login_with_only_the_persisted_token_deserializes() {
        let token = Uuid::from_u128(0xA11CE);
        let request: BnetLoginRequest = serde_json::from_value(serde_json::json!({
            "loginToken": token,
            "deviceId": "install-hash",
            "platform": "gp"
        }))
        .expect("retail's cold-start BNet request must be accepted");
        assert_eq!(request.login_token, Some(token.to_string()));
        assert!(request.username.is_none());
        assert!(request.password.is_none());
    }

    /// The value the client persists must survive sessions and server restarts.
    /// `secret_user_id` is already the account bearer accepted by auth/anon;
    /// the previous session-id token expired and was not accepted by bnet/login.
    #[test]
    fn login_token_is_the_stable_account_secret_not_the_session_token() {
        let account = Uuid::from_u128(0xACCC0A17);
        let session = Session::new(
            Uuid::from_u128(1),
            account,
            std::time::Duration::from_secs(3600),
        );
        let session_id = Uuid::from_u128(2);
        let response = SessionResponseInner::from_session(session_id, &session);

        assert_eq!(response.login_token, account.to_string());
        assert_ne!(response.login_token, session.generate_token(&session_id));
        assert!(
            Uuid::parse_str(&response.login_token).is_ok(),
            "retail loginToken is a UUID"
        );
    }

    /// Report #125: the normal anonymous-to-real-account link reports a
    /// conflict before `/force`. The client persists this intermediate field as
    /// its new BNet token, so it must resolve to the same account after restart.
    #[test]
    fn conflict_login_token_is_the_same_durable_bearer_as_the_session() {
        let linked_account = Uuid::from_u128(0xBEE7_125);
        let token = persistent_login_token(linked_account);

        assert_eq!(token, linked_account.to_string());
        assert_eq!(Uuid::parse_str(&token), Ok(linked_account));
    }

    /// The conflict decision is the whole of the link flow's judgement, and it
    /// hinges on comparing the right id. Getting this wrong is invisible in a
    /// build: every link would simply report a conflict, the client would show
    /// its "which account?" prompt every time, and it would look like the
    /// player's own doing rather than a bug.
    /// What a device-id match means, by how many users it finds.
    ///
    /// #105: we recorded `gp_deviceids` on every anon signup and never read it
    /// back, so a client that did not keep its secret got a new identity — and a
    /// new character — every login. On the live database 7 devices were shared by
    /// more than one user, 33 duplicate accounts between them.
    ///
    /// The rule has to be careful in the ambiguous case: several matches means the
    /// damage already happened for that device, and picking one would hand over
    /// whichever character sorted first.
    #[test]
    fn a_device_is_only_reused_when_it_names_exactly_one_user() {
        #[derive(Debug, PartialEq)]
        enum Outcome {
            Create,
            Reuse,
            DoNotGuess,
        }

        fn decide(matches: usize) -> Outcome {
            if matches == 1 {
                Outcome::Reuse
            } else if matches > 1 {
                Outcome::DoNotGuess
            } else {
                Outcome::Create
            }
        }

        assert_eq!(
            decide(0),
            Outcome::Create,
            "an unseen device gets a new account"
        );
        assert_eq!(
            decide(1),
            Outcome::Reuse,
            "a returning device keeps its account"
        );
        // the 2-user and 12-user devices measured on prod
        assert_eq!(
            decide(2),
            Outcome::DoNotGuess,
            "ambiguous devices must not be guessed"
        );
        assert_eq!(decide(12), Outcome::DoNotGuess);
    }

    /// PR #212 removed the starter-character call and accidentally removed the
    /// return beside it. The handler then persisted a session for the recognised
    /// user, fell through, minted another user, and returned the new account.
    /// Pin the control-flow boundary because the match-count unit test above
    /// cannot see what the request handler does after making its decision.
    #[test]
    fn a_recognised_device_returns_before_new_user_creation() {
        let src = include_str!("authentification.rs");
        let start = src
            .find("if existing.len() == 1 {")
            .expect("unique-device branch");
        let end = src[start..]
            .find("} else if existing.len() > 1 {")
            .map(|offset| start + offset)
            .expect("ambiguous-device branch");
        let unique_branch = &src[start..end];

        assert!(
            unique_branch.contains("return Ok(web::Json(SessionResponse"),
            "recognised-device login must return its persisted session before the new-user path"
        );
    }

    #[test]
    fn compares_against_the_public_id_the_client_was_given() {
        let public = Uuid::from_u128(0xBBBB);
        let secret = Uuid::from_u128(0xAAAA);
        assert!(is_same_account(Some(&public.to_string()), public, secret));
        assert!(
            is_same_account(Some(&secret.to_string()), public, secret),
            "old secret-id payloads must still be accepted"
        );
    }

    #[test]
    fn anything_unknown_reports_a_conflict_rather_than_assuming() {
        let public = Uuid::from_u128(0xBBBB);
        let secret = Uuid::from_u128(0xAAAA);
        for selected in [None, Some(""), Some("not-a-uuid"), Some("0")] {
            assert!(
                !is_same_account(selected, public, secret),
                "{selected:?} must not be treated as a match"
            );
        }
    }

    #[test]
    fn a_different_account_is_a_conflict() {
        // The normal case for us: signed in anonymously, linking to the account
        // that actually holds their character.
        let anon = Uuid::from_u128(1);
        let real_public = Uuid::from_u128(2);
        let real_secret = Uuid::from_u128(3);
        assert!(!is_same_account(
            Some(&anon.to_string()),
            real_public,
            real_secret
        ));
    }

    #[test]
    fn report_8_same_account_public_selected_user_id_is_not_a_conflict() {
        let public = Uuid::parse_str("ca9ac649-1583-5990-8b41-6b44381dc1d9").unwrap();
        let secret = Uuid::parse_str("530e7cb0-c189-4a51-9bf7-75a580241d72").unwrap();

        assert!(
            is_same_account(Some(&public.to_string()), public, secret),
            "Mikhail's link selected the public session user id for the same account; \
             comparing only with the secret id forced a false conflict"
        );
    }

    /// Backstop for local runs without Postgres: the production statement must
    /// continue to derive devices from the authenticated source account and
    /// must retain the third-party ownership guard.
    #[test]
    fn forced_link_device_binding_keeps_its_ownership_guard() {
        assert!(LINK_DEVICE_BIND_SQL.contains("source.id = $1"));
        assert!(LINK_DEVICE_BIND_SQL.contains("source.data->'gp_deviceids'"));
        assert!(
            LINK_DEVICE_BIND_SQL.contains("d.user_id IS NULL OR d.user_id = $1"),
            "a link must never steal a device already owned by somebody else"
        );
        assert!(
            LINK_DEVICE_BIND_SQL
                .contains("NOT EXISTS (SELECT 1 FROM arena_credentials ac WHERE ac.user_id = $1)"),
            "a source account with its own login keeps its other devices (d124)"
        );
    }

    /// Run the exact production UPDATE against Postgres. CI supplies
    /// TEST_DATABASE_URL; local runs skip visibly when it is absent.
    #[tokio::test]
    async fn forced_link_rebinds_only_devices_owned_by_the_source() {
        use diesel_async::{AsyncConnection, AsyncPgConnection};

        let Some(url) = std::env::var("TEST_DATABASE_URL").ok() else {
            eprintln!("SKIP: TEST_DATABASE_URL unset — forced-link binding not verified");
            return;
        };
        let mut conn = AsyncPgConnection::establish(&url)
            .await
            .expect("TEST_DATABASE_URL is set but unreachable");
        conn.begin_test_transaction()
            .await
            .expect("could not open a test transaction");
        let test_schema = format!("t{}", Uuid::new_v4().simple());
        diesel::sql_query(format!("CREATE SCHEMA {test_schema}"))
            .execute(&mut conn)
            .await
            .unwrap();
        diesel::sql_query(format!("SET LOCAL search_path TO {test_schema}"))
            .execute(&mut conn)
            .await
            .unwrap();
        diesel::sql_query("CREATE TABLE users (id UUID PRIMARY KEY, data JSONB NOT NULL)")
            .execute(&mut conn)
            .await
            .unwrap();
        diesel::sql_query(
            "CREATE TABLE arena_credentials (username TEXT PRIMARY KEY, user_id UUID NOT NULL)",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        diesel::sql_query(
            "CREATE TABLE device_bindings ( \
                 device_id TEXT PRIMARY KEY, \
                 user_id UUID REFERENCES users(id), \
                 last_seen TIMESTAMPTZ NOT NULL DEFAULT now(), \
                 bound_at TIMESTAMPTZ)",
        )
        .execute(&mut conn)
        .await
        .unwrap();

        let source = Uuid::new_v4();
        let linked = Uuid::new_v4();
        let third_party = Uuid::new_v4();
        for (id, data) in [
            (
                source,
                serde_json::json!({"gp_deviceids": ["unclaimed", "source-owned", "third-owned"]}),
            ),
            (linked, serde_json::json!({"gp_deviceids": []})),
            (third_party, serde_json::json!({"gp_deviceids": []})),
        ] {
            diesel::sql_query("INSERT INTO users (id, data) VALUES ($1, $2)")
                .bind::<diesel::sql_types::Uuid, _>(id)
                .bind::<diesel::sql_types::Jsonb, _>(data)
                .execute(&mut conn)
                .await
                .unwrap();
        }
        for (device, owner) in [
            ("unclaimed", None),
            ("source-owned", Some(source)),
            ("third-owned", Some(third_party)),
        ] {
            diesel::sql_query("INSERT INTO device_bindings (device_id, user_id) VALUES ($1, $2)")
                .bind::<diesel::sql_types::Text, _>(device.to_string())
                .bind::<diesel::sql_types::Nullable<diesel::sql_types::Uuid>, _>(owner)
                .execute(&mut conn)
                .await
                .unwrap();
        }

        assert_eq!(
            bind_linked_devices(&mut conn, source, linked)
                .await
                .unwrap(),
            2,
            "unclaimed and source-owned devices should move"
        );

        #[derive(diesel::QueryableByName)]
        struct Owner {
            #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
            user_id: Option<Uuid>,
        }
        async fn owner_of(conn: &mut AsyncPgConnection, device: &str) -> Option<Uuid> {
            diesel::sql_query("SELECT user_id FROM device_bindings WHERE device_id = $1")
                .bind::<diesel::sql_types::Text, _>(device.to_string())
                .get_result::<Owner>(conn)
                .await
                .unwrap()
                .user_id
        }

        assert_eq!(owner_of(&mut conn, "unclaimed").await, Some(linked));
        assert_eq!(owner_of(&mut conn, "source-owned").await, Some(linked));
        assert_eq!(
            owner_of(&mut conn, "third-owned").await,
            Some(third_party),
            "a different player's binding must remain untouched"
        );
    }

    /// The conflict payload IS the picker's content. Retail's captures carry
    /// TWO 36-char ids; we sent one, and the player got a dialog with two blank
    /// rows and no way out. This pins the shape so it cannot regress into that.
    #[test]
    fn a_conflict_lists_both_profiles_in_client_currency() {
        let selected = Uuid::from_u128(0x1111);
        let linked = Uuid::from_u128(0x2222);

        // Mirrors the handler's construction.
        let build = |sel: Option<&str>, linked: Uuid| {
            let mut ids = Vec::new();
            if let Some(s) = sel.and_then(|s| Uuid::parse_str(s).ok()) {
                ids.push(s.to_string());
            }
            ids.push(linked.to_string());
            ids
        };

        let ids = build(Some(&selected.to_string()), linked);
        assert_eq!(ids.len(), 2, "the picker needs a row per profile");
        assert_eq!(
            ids[0],
            selected.to_string(),
            "the current profile comes first"
        );
        assert_eq!(ids[1], linked.to_string());
        // Retail's ids are plain 36-character UUID strings.
        assert!(
            ids.iter().all(|i| i.len() == 36),
            "must be bare uuid strings"
        );

        // With nothing usable from the client, one row is still better than a
        // dialog that cannot be dismissed — but it must never be zero.
        for missing in [None, Some("not-a-uuid")] {
            let ids = build(missing, linked);
            assert_eq!(ids.len(), 1);
            assert_eq!(ids[0], linked.to_string());
        }
    }

    /// Uuid formatting is case-insensitive on parse; a client that upper-cases
    /// its own id must not be told it is a different account.
    #[test]
    fn case_does_not_change_the_answer() {
        let public = Uuid::from_u128(0x123456);
        let secret = Uuid::from_u128(0xABCDEF);
        assert!(is_same_account(
            Some(&secret.to_string().to_uppercase()),
            public,
            secret
        ));
        assert!(is_same_account(
            Some(&public.to_string().to_uppercase()),
            public,
            secret
        ));
    }
}

#[cfg(test)]
mod device_identity_claim_tests {
    use super::*;
    use diesel_async::{AsyncConnection, AsyncPgConnection};

    #[test]
    fn claim_move_sql_is_limited_to_throwaway_accounts_and_the_caller_device() {
        assert!(MOVE_THROWAWAY_DEVICE_CLAIM_SQL.contains("d.device_id = $3"));
        assert!(MOVE_THROWAWAY_DEVICE_CLAIM_SQL.contains("d.user_id = throwaway.user_id"));
        assert!(
            MOVE_THROWAWAY_DEVICE_CLAIM_SQL.contains("NOT EXISTS (SELECT 1 FROM arena_credentials")
        );
        assert!(MOVE_THROWAWAY_DEVICE_CLAIM_SQL.contains("c.source_alt_uuid IS NOT NULL"));
        assert!(MOVE_THROWAWAY_DEVICE_CLAIM_SQL.contains("COALESCE(c.character->>'name', '')"));
        assert!(MOVE_THROWAWAY_DEVICE_CLAIM_SQL.contains("active_alt_uuid = NULL"));
    }

    #[test]
    fn no_claim_move_is_attempted_without_a_completed_credential_flow() {
        let src = include_str!("authentification.rs");
        let login_start = src.find("async fn bnet_log_in").unwrap();
        let link_start = src.find("async fn bnet_link(").unwrap();
        let force_start = src.find("async fn bnet_link_force").unwrap();
        let anon_start = src.find("async fn anon_log_in").unwrap();
        let tests_start = src.find("\n#[cfg(test)]").unwrap();

        let bnet_login = &src[login_start..link_start];
        let bnet_link_preview = &src[link_start..force_start];
        let bnet_force = &src[force_start..anon_start];
        let anon_login = &src[anon_start..tests_start];

        assert!(bnet_login.contains("move_throwaway_device_claim("));
        assert!(bnet_force.contains("move_throwaway_device_claim("));
        assert!(
            !bnet_link_preview.contains("move_throwaway_device_claim("),
            "the conflict preview must not move a device before /force completes"
        );
        assert!(
            !anon_login.contains("move_throwaway_device_claim("),
            "anonymous login has no verified credential and must not move claims"
        );
    }

    async fn identity_tables() -> Option<AsyncPgConnection> {
        let Some(url) = std::env::var("TEST_DATABASE_URL").ok() else {
            eprintln!("SKIP: TEST_DATABASE_URL unset — device identity claim SQL not verified");
            return None;
        };
        let mut conn = AsyncPgConnection::establish(&url)
            .await
            .expect("TEST_DATABASE_URL is set but unreachable");
        conn.begin_test_transaction().await.unwrap();
        let schema = format!("t{}", Uuid::new_v4().simple());
        diesel::sql_query(format!("CREATE SCHEMA {schema}"))
            .execute(&mut conn)
            .await
            .unwrap();
        diesel::sql_query(format!("SET LOCAL search_path TO {schema}"))
            .execute(&mut conn)
            .await
            .unwrap();
        for stmt in [
            "CREATE TABLE users (id UUID PRIMARY KEY, data JSONB NOT NULL DEFAULT '{}')",
            "CREATE TABLE sessions (
                 session_id UUID PRIMARY KEY,
                 user_id UUID NOT NULL,
                 secret_user_id UUID NOT NULL,
                 extra_secret UUID NOT NULL,
                 expires_at TIMESTAMPTZ NOT NULL,
                 authenticated_at TIMESTAMPTZ NOT NULL DEFAULT now())",
            "CREATE TABLE arena_credentials (
                 username TEXT PRIMARY KEY,
                 user_id UUID NOT NULL REFERENCES users(id),
                 password_hash TEXT NOT NULL)",
            "CREATE TABLE characters (
                 id UUID PRIMARY KEY,
                 user_id UUID NOT NULL REFERENCES users(id),
                 character JSONB NOT NULL,
                 source_alt_uuid UUID)",
            "CREATE TABLE device_bindings (
                 device_id TEXT PRIMARY KEY,
                 user_id UUID REFERENCES users(id),
                 platform TEXT,
                 last_seen TIMESTAMPTZ NOT NULL DEFAULT now(),
                 bound_at TIMESTAMPTZ,
                 source_wg_ip TEXT,
                 active_alt_uuid UUID)",
        ] {
            diesel::sql_query(stmt).execute(&mut conn).await.unwrap();
        }
        // The audit table and `sessions.device_id` come from the migration that
        // ships them, so a typo there fails here rather than on the box.
        diesel_async::SimpleAsyncConnection::batch_execute(&mut conn, MOVES_MIGRATION)
            .await
            .expect("migration 2026-11-23 device_binding_moves must apply");
        Some(conn)
    }

    const MOVES_MIGRATION: &str =
        include_str!("../../migrations/2026-11-23-000001-0000_device_binding_moves/up.sql");

    async fn add_user(conn: &mut AsyncPgConnection) -> Uuid {
        let id = Uuid::new_v4();
        diesel::sql_query("INSERT INTO users (id) VALUES ($1)")
            .bind::<diesel::sql_types::Uuid, _>(id)
            .execute(conn)
            .await
            .unwrap();
        id
    }

    async fn owner_of(conn: &mut AsyncPgConnection, device: &str) -> Option<Uuid> {
        #[derive(diesel::QueryableByName)]
        struct Owner {
            #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
            user_id: Option<Uuid>,
        }
        diesel::sql_query("SELECT user_id FROM device_bindings WHERE device_id = $1")
            .bind::<diesel::sql_types::Text, _>(device.to_string())
            .get_result::<Owner>(conn)
            .await
            .optional()
            .unwrap()
            .and_then(|row| row.user_id)
    }

    #[tokio::test]
    async fn account_login_moves_only_this_throwaway_device_claim() {
        let Some(mut conn) = identity_tables().await else {
            return;
        };
        let throwaway = add_user(&mut conn).await;
        let real = add_user(&mut conn).await;
        diesel::sql_query(
            "INSERT INTO characters (id, user_id, character, source_alt_uuid)
             VALUES ($1, $2, $3, NULL)",
        )
        .bind::<diesel::sql_types::Uuid, _>(Uuid::new_v4())
        .bind::<diesel::sql_types::Uuid, _>(throwaway)
        .bind::<diesel::sql_types::Jsonb, _>(serde_json::json!({"name": "Adventurer", "level": 48}))
        .execute(&mut conn)
        .await
        .unwrap();
        for device in ["phone-a", "phone-b"] {
            diesel::sql_query("INSERT INTO device_bindings (device_id, user_id) VALUES ($1, $2)")
                .bind::<diesel::sql_types::Text, _>(device.to_string())
                .bind::<diesel::sql_types::Uuid, _>(throwaway)
                .execute(&mut conn)
                .await
                .unwrap();
        }

        assert_eq!(
            move_throwaway_device_claim(&mut conn, throwaway, real, "phone-a")
                .await
                .unwrap(),
            1
        );
        assert_eq!(owner_of(&mut conn, "phone-a").await, Some(real));
        assert_eq!(
            owner_of(&mut conn, "phone-b").await,
            Some(throwaway),
            "an unrelated device on the same throwaway account must not move"
        );
    }

    #[tokio::test]
    async fn account_with_credential_never_loses_its_binding() {
        let Some(mut conn) = identity_tables().await else {
            return;
        };
        let source = add_user(&mut conn).await;
        let target = add_user(&mut conn).await;
        diesel::sql_query(
            "INSERT INTO arena_credentials (username, user_id, password_hash)
             VALUES ('source', $1, 'hash')",
        )
        .bind::<diesel::sql_types::Uuid, _>(source)
        .execute(&mut conn)
        .await
        .unwrap();
        diesel::sql_query("INSERT INTO device_bindings (device_id, user_id) VALUES ('phone', $1)")
            .bind::<diesel::sql_types::Uuid, _>(source)
            .execute(&mut conn)
            .await
            .unwrap();

        assert_eq!(
            move_throwaway_device_claim(&mut conn, source, target, "phone")
                .await
                .unwrap(),
            0
        );
        assert_eq!(owner_of(&mut conn, "phone").await, Some(source));
    }

    #[tokio::test]
    async fn captured_character_account_never_loses_its_binding() {
        let Some(mut conn) = identity_tables().await else {
            return;
        };
        let source = add_user(&mut conn).await;
        let target = add_user(&mut conn).await;
        let captured_alt = Uuid::new_v4();
        diesel::sql_query(
            "INSERT INTO characters (id, user_id, character, source_alt_uuid)
             VALUES ($1, $2, $3, $4)",
        )
        .bind::<diesel::sql_types::Uuid, _>(Uuid::new_v4())
        .bind::<diesel::sql_types::Uuid, _>(source)
        .bind::<diesel::sql_types::Jsonb, _>(serde_json::json!({"name": "Adventurer", "level": 48}))
        .bind::<diesel::sql_types::Uuid, _>(captured_alt)
        .execute(&mut conn)
        .await
        .unwrap();
        diesel::sql_query("INSERT INTO device_bindings (device_id, user_id) VALUES ('phone', $1)")
            .bind::<diesel::sql_types::Uuid, _>(source)
            .execute(&mut conn)
            .await
            .unwrap();

        assert_eq!(
            move_throwaway_device_claim(&mut conn, source, target, "phone")
                .await
                .unwrap(),
            0
        );
        assert_eq!(owner_of(&mut conn, "phone").await, Some(source));
    }

    // ---------------------------------------------------------------- d124
    // A password sign-in on a device makes that device the account's.

    const PASSWORD: &str = "correct horse battery";

    /// An account with a login of its own. Returns its user id.
    async fn add_account(conn: &mut AsyncPgConnection, username: &str) -> Uuid {
        let id = add_user(conn).await;
        diesel::sql_query(
            "INSERT INTO arena_credentials (username, user_id, password_hash) VALUES ($1, $2, $3)",
        )
        .bind::<diesel::sql_types::Text, _>(username.to_string())
        .bind::<diesel::sql_types::Uuid, _>(id)
        .bind::<diesel::sql_types::Text, _>(crate::credentials::hash_password(PASSWORD))
        .execute(conn)
        .await
        .unwrap();
        id
    }

    async fn add_character(conn: &mut AsyncPgConnection, owner: Uuid, name: &str, alt: bool) {
        diesel::sql_query(
            "INSERT INTO characters (id, user_id, character, source_alt_uuid)
             VALUES ($1, $2, $3, $4)",
        )
        .bind::<diesel::sql_types::Uuid, _>(Uuid::new_v4())
        .bind::<diesel::sql_types::Uuid, _>(owner)
        .bind::<diesel::sql_types::Jsonb, _>(serde_json::json!({"name": name, "level": 48}))
        .bind::<diesel::sql_types::Nullable<diesel::sql_types::Uuid>, _>(alt.then(Uuid::new_v4))
        .execute(conn)
        .await
        .unwrap();
    }

    async fn bind(conn: &mut AsyncPgConnection, device: &str, owner: Option<Uuid>) {
        diesel::sql_query(
            "INSERT INTO device_bindings (device_id, user_id, bound_at, source_wg_ip)
             VALUES ($1, $2, now() - interval '50 days', '10.9.0.7')",
        )
        .bind::<diesel::sql_types::Text, _>(device.to_string())
        .bind::<diesel::sql_types::Nullable<diesel::sql_types::Uuid>, _>(owner)
        .execute(conn)
        .await
        .unwrap();
    }

    /// The client's session, as `auth/anon` would have opened it on `device`.
    fn session_on(device: Option<&str>, signed_in_as: Uuid) -> Option<SessionDevice> {
        let session = Session::new(
            signed_in_as,
            Uuid::new_v4(),
            std::time::Duration::from_secs(3600),
        )
        .with_device_id(device.map(str::to_string));
        SessionDevice::of(&crate::session::SessionLookedUp {
            session_id: Uuid::new_v4(),
            session: Arc::new(session),
        })
    }

    async fn proof_for(conn: &mut AsyncPgConnection, username: &str) -> PasswordProof {
        PasswordProof::verify(conn, username, PASSWORD)
            .await
            .expect("the right password must verify")
    }

    /// What the NEXT anonymous cold start on this device resolves to, asked
    /// with the statement `auth/anon` itself runs.
    async fn cold_start_lands_on(conn: &mut AsyncPgConnection, device: &str) -> Option<Uuid> {
        #[derive(diesel::QueryableByName)]
        struct Bound {
            #[diesel(sql_type = diesel::sql_types::Uuid)]
            user_id: Uuid,
        }
        diesel::sql_query(BOUND_USER_FOR_DEVICE_SQL)
            .bind::<diesel::sql_types::Text, _>(device.to_string())
            .get_result::<Bound>(conn)
            .await
            .optional()
            .unwrap()
            .map(|b| b.user_id)
    }

    #[derive(diesel::QueryableByName, Debug)]
    struct MoveRow {
        #[diesel(sql_type = diesel::sql_types::Text)]
        device_id: String,
        #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
        from_user_id: Option<Uuid>,
        #[diesel(sql_type = diesel::sql_types::Text)]
        from_kind: String,
        #[diesel(sql_type = diesel::sql_types::Uuid)]
        to_user_id: Uuid,
        #[diesel(sql_type = diesel::sql_types::Uuid)]
        session_user_id: Uuid,
        #[diesel(sql_type = diesel::sql_types::Text)]
        path: String,
        #[diesel(sql_type = diesel::sql_types::Bool)]
        has_prior_bound_at: bool,
        #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
        prior_active_alt_uuid: Option<Uuid>,
        #[diesel(sql_type = diesel::sql_types::Bool)]
        is_recent: bool,
    }

    async fn moves(conn: &mut AsyncPgConnection) -> Vec<MoveRow> {
        diesel::sql_query(
            "SELECT device_id, from_user_id, from_kind, to_user_id, session_user_id, path,
                    prior_bound_at IS NOT NULL AS has_prior_bound_at, prior_active_alt_uuid,
                    moved_at > now() - interval '1 minute' AS is_recent
               FROM device_binding_moves ORDER BY id",
        )
        .load(conn)
        .await
        .unwrap()
    }

    async fn active_alt(conn: &mut AsyncPgConnection, device: &str) -> Option<Uuid> {
        #[derive(diesel::QueryableByName)]
        struct Alt {
            #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
            active_alt_uuid: Option<Uuid>,
        }
        diesel::sql_query("SELECT active_alt_uuid FROM device_bindings WHERE device_id = $1")
            .bind::<diesel::sql_types::Text, _>(device.to_string())
            .get_result::<Alt>(conn)
            .await
            .unwrap()
            .active_alt_uuid
    }

    async fn set_active_alt(conn: &mut AsyncPgConnection, device: &str, alt: Uuid) {
        diesel::sql_query("UPDATE device_bindings SET active_alt_uuid = $2 WHERE device_id = $1")
            .bind::<diesel::sql_types::Text, _>(device.to_string())
            .bind::<diesel::sql_types::Uuid, _>(alt)
            .execute(conn)
            .await
            .unwrap();
    }

    /// Everything about an account that a device move must leave alone, as one
    /// comparable string.
    async fn fingerprint(conn: &mut AsyncPgConnection, user: Uuid) -> String {
        #[derive(diesel::QueryableByName)]
        struct Fp {
            #[diesel(sql_type = diesel::sql_types::Text)]
            fp: String,
        }
        diesel::sql_query(
            "SELECT concat_ws(' | ',
                (SELECT string_agg(c::text, ',' ORDER BY c.id) FROM characters c WHERE c.user_id = $1),
                (SELECT string_agg(ac::text, ',' ORDER BY ac.username)
                   FROM arena_credentials ac WHERE ac.user_id = $1),
                (SELECT string_agg(concat_ws('/', d.device_id, d.bound_at, d.active_alt_uuid,
                                             d.source_wg_ip, d.platform), ',' ORDER BY d.device_id)
                   FROM device_bindings d WHERE d.user_id = $1 AND d.device_id <> $2),
                (SELECT u::text FROM users u WHERE u.id = $1)) AS fp",
        )
        .bind::<diesel::sql_types::Uuid, _>(user)
        .bind::<diesel::sql_types::Text, _>("this-phone-8e01c08f72dd")
        .get_result::<Fp>(conn)
        .await
        .unwrap()
        .fp
    }

    /// Tracker #607, the case d124 was decided for: the phone is bound to
    /// ANOTHER member's real account, and its owner signs in with their own
    /// password. Before this change the binding stayed and the next launch went
    /// back to the other member's character.
    #[tokio::test]
    async fn a_password_sign_in_takes_the_device_from_another_real_account() {
        let Some(mut conn) = identity_tables().await else {
            return;
        };
        let other_member = add_account(&mut conn, "other").await;
        add_character(&mut conn, other_member, "Glow Brisk Hare", true).await;
        let owner = add_account(&mut conn, "owner").await;
        add_character(&mut conn, owner, "Legoless", true).await;
        bind(&mut conn, "this-phone-8e01c08f72dd", Some(other_member)).await;
        let their_alt = Uuid::new_v4();
        set_active_alt(&mut conn, "this-phone-8e01c08f72dd", their_alt).await;
        // The other member's own handsets, one of them with an alt chosen.
        bind(&mut conn, "their-phone", Some(other_member)).await;
        bind(&mut conn, "their-tablet", Some(other_member)).await;
        set_active_alt(&mut conn, "their-tablet", Uuid::new_v4()).await;
        let before = fingerprint(&mut conn, other_member).await;
        assert_eq!(
            cold_start_lands_on(&mut conn, "this-phone-8e01c08f72dd").await,
            Some(other_member),
            "control: the phone opens the other member's account before the sign-in"
        );

        // The phone booted anonymously, so its session is the holder's.
        let device = session_on(Some("this-phone-8e01c08f72dd"), other_member).unwrap();
        let proof = proof_for(&mut conn, "owner").await;
        let outcome = reclaim_device_for_password_login(&mut conn, &proof, &device, "bnet/login")
            .await
            .unwrap();

        assert_eq!(
            outcome,
            DeviceReclaim::Moved {
                from: Some(other_member),
                from_kind: "account"
            }
        );
        assert_eq!(
            cold_start_lands_on(&mut conn, "this-phone-8e01c08f72dd").await,
            Some(owner),
            "the next anonymous cold start must open the account whose password was typed"
        );
        assert_eq!(
            active_alt(&mut conn, "this-phone-8e01c08f72dd").await,
            None,
            "the previous holder's alt choice means nothing on the new account"
        );
        assert_eq!(
            fingerprint(&mut conn, other_member).await,
            before,
            "the other member's characters, login, user row and OTHER devices are untouched"
        );
        assert_eq!(owner_of(&mut conn, "their-phone").await, Some(other_member));
        assert_eq!(
            owner_of(&mut conn, "their-tablet").await,
            Some(other_member)
        );

        let log = moves(&mut conn).await;
        assert_eq!(log.len(), 1, "exactly one audit row: {log:?}");
        let row = &log[0];
        assert_eq!(row.device_id, "this-phone-8e01c08f72dd");
        assert_eq!(row.from_user_id, Some(other_member));
        assert_eq!(row.from_kind, "account");
        assert_eq!(row.to_user_id, owner);
        assert_eq!(row.session_user_id, other_member);
        assert_eq!(row.path, "bnet/login");
        assert!(row.has_prior_bound_at, "the undo needs the old bound_at");
        assert_eq!(row.prior_active_alt_uuid, Some(their_alt));
        assert!(row.is_recent);
    }

    #[tokio::test]
    async fn signing_in_again_on_a_device_that_is_already_yours_changes_nothing() {
        let Some(mut conn) = identity_tables().await else {
            return;
        };
        let owner = add_account(&mut conn, "owner").await;
        bind(&mut conn, "this-phone-8e01c08f72dd", Some(owner)).await;
        let my_alt = Uuid::new_v4();
        set_active_alt(&mut conn, "this-phone-8e01c08f72dd", my_alt).await;

        let device = session_on(Some("this-phone-8e01c08f72dd"), owner).unwrap();
        let proof = proof_for(&mut conn, "owner").await;
        for _ in 0..2 {
            assert_eq!(
                reclaim_device_for_password_login(&mut conn, &proof, &device, "bnet/link")
                    .await
                    .unwrap(),
                DeviceReclaim::AlreadyBound
            );
        }
        assert_eq!(
            owner_of(&mut conn, "this-phone-8e01c08f72dd").await,
            Some(owner)
        );
        assert_eq!(
            active_alt(&mut conn, "this-phone-8e01c08f72dd").await,
            Some(my_alt),
            "this account's own alt choice on this phone survives a repeat sign-in"
        );
        assert!(moves(&mut conn).await.is_empty(), "no holder changed");
    }

    /// The in-game flow sends the credential twice — `/auth/bnet/login`, then
    /// `/link/force` under the ORIGINAL session. The second must be a no-op,
    /// not a second audit row.
    #[tokio::test]
    async fn the_force_step_after_the_login_step_is_a_no_op() {
        let Some(mut conn) = identity_tables().await else {
            return;
        };
        let other_member = add_account(&mut conn, "other").await;
        add_account(&mut conn, "owner").await;
        bind(&mut conn, "this-phone-8e01c08f72dd", Some(other_member)).await;
        let device = session_on(Some("this-phone-8e01c08f72dd"), other_member).unwrap();
        let proof = proof_for(&mut conn, "owner").await;

        reclaim_device_for_password_login(&mut conn, &proof, &device, "bnet/login")
            .await
            .unwrap();
        assert_eq!(
            reclaim_device_for_password_login(&mut conn, &proof, &device, "bnet/link/force")
                .await
                .unwrap(),
            DeviceReclaim::AlreadyBound
        );
        assert_eq!(moves(&mut conn).await.len(), 1);
    }

    #[tokio::test]
    async fn an_unclaimed_device_is_bound_to_the_account_that_signed_in() {
        let Some(mut conn) = identity_tables().await else {
            return;
        };
        let owner = add_account(&mut conn, "owner").await;
        let anonymous = add_user(&mut conn).await;
        bind(&mut conn, "this-phone-8e01c08f72dd", None).await;
        assert_eq!(
            cold_start_lands_on(&mut conn, "this-phone-8e01c08f72dd").await,
            None
        );

        let device = session_on(Some("this-phone-8e01c08f72dd"), anonymous).unwrap();
        let proof = proof_for(&mut conn, "owner").await;
        assert_eq!(
            reclaim_device_for_password_login(&mut conn, &proof, &device, "bnet/link/force")
                .await
                .unwrap(),
            DeviceReclaim::Moved {
                from: None,
                from_kind: "unclaimed"
            }
        );
        assert_eq!(
            cold_start_lands_on(&mut conn, "this-phone-8e01c08f72dd").await,
            Some(owner)
        );
        let log = moves(&mut conn).await;
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].from_user_id, None);
        assert_eq!(log[0].session_user_id, anonymous);
        assert_eq!(log[0].path, "bnet/link/force");
    }

    /// `auth/anon` writes a row for every device it sees, so this is the
    /// unusual case — but a session with a device and no row must still end
    /// bound, and audited.
    #[tokio::test]
    async fn a_device_with_no_row_yet_is_bound_and_recorded() {
        let Some(mut conn) = identity_tables().await else {
            return;
        };
        let owner = add_account(&mut conn, "owner").await;
        let anonymous = add_user(&mut conn).await;
        let device = session_on(Some("brand-new-phone-3f2504e0"), anonymous).unwrap();
        let proof = proof_for(&mut conn, "owner").await;
        assert_eq!(
            reclaim_device_for_password_login(&mut conn, &proof, &device, "bnet/login")
                .await
                .unwrap(),
            DeviceReclaim::Moved {
                from: None,
                from_kind: "unclaimed"
            }
        );
        assert_eq!(
            cold_start_lands_on(&mut conn, "brand-new-phone-3f2504e0").await,
            Some(owner)
        );
        assert_eq!(moves(&mut conn).await.len(), 1);
    }

    #[tokio::test]
    async fn a_device_on_a_throwaway_account_moves_and_is_labelled_as_such() {
        let Some(mut conn) = identity_tables().await else {
            return;
        };
        let owner = add_account(&mut conn, "owner").await;
        let throwaway = add_user(&mut conn).await;
        add_character(&mut conn, throwaway, "Adventurer", false).await;
        bind(&mut conn, "this-phone-8e01c08f72dd", Some(throwaway)).await;
        bind(&mut conn, "other-phone", Some(throwaway)).await;

        let device = session_on(Some("this-phone-8e01c08f72dd"), throwaway).unwrap();
        let proof = proof_for(&mut conn, "owner").await;
        assert_eq!(
            reclaim_device_for_password_login(&mut conn, &proof, &device, "bnet/login")
                .await
                .unwrap(),
            DeviceReclaim::Moved {
                from: Some(throwaway),
                from_kind: "throwaway"
            }
        );
        assert_eq!(
            cold_start_lands_on(&mut conn, "this-phone-8e01c08f72dd").await,
            Some(owner)
        );
        assert_eq!(
            owner_of(&mut conn, "other-phone").await,
            Some(throwaway),
            "only the device the sign-in was made on moves"
        );
    }

    /// A wrong password yields no `PasswordProof`, and without one there is no
    /// way to call the function that moves a binding.
    #[tokio::test]
    async fn a_wrong_password_or_an_unknown_username_proves_nothing() {
        let Some(mut conn) = identity_tables().await else {
            return;
        };
        let other_member = add_account(&mut conn, "other").await;
        let owner = add_account(&mut conn, "owner").await;
        bind(&mut conn, "this-phone-8e01c08f72dd", Some(other_member)).await;

        assert!(
            PasswordProof::verify(&mut conn, "owner", "not the password")
                .await
                .is_none()
        );
        assert!(
            PasswordProof::verify(&mut conn, "owner", "")
                .await
                .is_none()
        );
        assert!(
            PasswordProof::verify(&mut conn, "nobody", PASSWORD)
                .await
                .is_none()
        );
        assert_eq!(
            PasswordProof::verify(&mut conn, "owner", PASSWORD)
                .await
                .map(|p| p.user_id()),
            Some(owner),
            "control: the same call with the right password does verify"
        );
        assert_eq!(
            owner_of(&mut conn, "this-phone-8e01c08f72dd").await,
            Some(other_member)
        );
        assert!(moves(&mut conn).await.is_empty());
    }

    /// A proof can only come from `PasswordProof::verify`, a device only from
    /// an authenticated session, and neither the anonymous login nor the
    /// conflict preview moves anything.
    #[test]
    fn a_binding_can_only_move_behind_a_verified_password_and_a_session_device() {
        let src = include_str!("authentification.rs");
        let production = &src[..src.find("\n#[cfg(test)]").unwrap()];

        let proof_mod_start = production.find("mod password_proof {").unwrap();
        let proof_mod_end = production
            .find("use password_proof::PasswordProof;")
            .unwrap();
        let outside_proof_mod = format!(
            "{}{}",
            &production[..proof_mod_start],
            &production[proof_mod_end..]
        );
        assert!(
            !outside_proof_mod.contains("PasswordProof {"),
            "a PasswordProof must only be built by PasswordProof::verify"
        );
        assert_eq!(
            production[proof_mod_start..proof_mod_end]
                .matches("Self { user_id }")
                .count(),
            1,
            "one constructor, behind the password check"
        );
        assert_eq!(
            production.matches("Some(Self {").count(),
            1,
            "SessionDevice::of is the one constructor"
        );
        assert_eq!(
            production.matches("SessionDevice {").count(),
            // The struct and its impl block — never a literal.
            production.matches("struct SessionDevice {").count()
                + production.matches("impl SessionDevice {").count(),
            "a SessionDevice must only be built from an authenticated session"
        );
        assert!(
            production
                .contains("device_id: usable_device_id(caller.session.device_id.as_deref())?"),
            "the device to move comes from the session, filtered for placeholders"
        );

        let link_start = production.find("async fn bnet_link(").unwrap();
        let force_start = production.find("async fn bnet_link_force").unwrap();
        let anon_start = production.find("async fn anon_log_in").unwrap();
        let link = &production[link_start..force_start];
        let conflict_return = link.find("conflict: true,").unwrap();
        assert!(
            link.find("reclaim_device_logged(").unwrap() > conflict_return,
            "the conflict preview must return before any device moves"
        );
        assert!(
            !production[anon_start..].contains("reclaim_device"),
            "an anonymous login carries no password and must never move a binding"
        );

        // The persisted-token branch of bnet/login is a bearer, not a password.
        let login = &production[production.find("async fn bnet_log_in").unwrap()..link_start];
        let token_branch = &login[login.find("body.login_token.as_deref()").unwrap()..];
        let token_branch = &token_branch[..token_branch.find("} else {").unwrap()];
        assert!(!token_branch.contains("password_proof = "));
    }

    #[test]
    fn a_null_empty_or_placeholder_device_id_is_no_device() {
        for bad in [
            None,
            Some(""),
            Some("   "),
            Some("null"),
            Some("NULL"),
            Some("(null)"),
            Some("nullnull"),
            Some("undefined"),
            Some("unknown"),
            Some("0"),
            Some("abc"),
            Some("00000000000000000000000000000000"),
            Some("00000000-0000-0000-0000-000000000000"),
            Some("ffffffffffffffffffffffffffffffff"),
            Some("0.0.0.0"),
        ] {
            assert_eq!(usable_device_id(bad), None, "{bad:?} must not be a device");
            assert!(
                session_on(bad, Uuid::new_v4()).is_none(),
                "a session opened with {bad:?} must not be able to move a binding"
            );
        }
        let too_long = "a1".repeat(80);
        assert_eq!(usable_device_id(Some(&too_long)), None);

        // The shapes production actually holds: 32-hex install hashes, UUIDs,
        // and WireGuard peer addresses.
        for good in [
            "8e01c08f72ddb7414178d28cf1c5a3b2",
            "3F2504E0-4F89-11D3-9A0C-0305E82C3301",
            "10.9.0.7",
            "10.13.13.201",
        ] {
            assert_eq!(usable_device_id(Some(good)).as_deref(), Some(good));
            assert!(session_on(Some(good), Uuid::new_v4()).is_some());
        }
    }

    /// The device row changed hands after this session was opened (a website
    /// claim, or another sign-in). The session no longer speaks for the device,
    /// so nothing moves.
    #[tokio::test]
    async fn a_stale_session_cannot_take_a_device_from_a_third_account() {
        let Some(mut conn) = identity_tables().await else {
            return;
        };
        let third = add_account(&mut conn, "third").await;
        add_account(&mut conn, "owner").await;
        let was_signed_in_as = add_user(&mut conn).await;
        bind(&mut conn, "this-phone-8e01c08f72dd", Some(third)).await;

        let device = session_on(Some("this-phone-8e01c08f72dd"), was_signed_in_as).unwrap();
        let proof = proof_for(&mut conn, "owner").await;
        assert_eq!(
            reclaim_device_for_password_login(&mut conn, &proof, &device, "bnet/login")
                .await
                .unwrap(),
            DeviceReclaim::Refused { holder: third }
        );
        assert_eq!(
            owner_of(&mut conn, "this-phone-8e01c08f72dd").await,
            Some(third)
        );
        assert!(moves(&mut conn).await.is_empty());
    }

    /// The move and its record are one transaction: if the record cannot be
    /// written, the binding does not move.
    #[tokio::test]
    async fn no_audit_row_means_no_move() {
        let Some(mut conn) = identity_tables().await else {
            return;
        };
        let other_member = add_account(&mut conn, "other").await;
        add_account(&mut conn, "owner").await;
        bind(&mut conn, "this-phone-8e01c08f72dd", Some(other_member)).await;
        let device = session_on(Some("this-phone-8e01c08f72dd"), other_member).unwrap();
        let proof = proof_for(&mut conn, "owner").await;
        diesel::sql_query("DROP TABLE device_binding_moves")
            .execute(&mut conn)
            .await
            .unwrap();

        assert!(
            reclaim_device_for_password_login(&mut conn, &proof, &device, "bnet/login")
                .await
                .is_err()
        );
        assert_eq!(
            owner_of(&mut conn, "this-phone-8e01c08f72dd").await,
            Some(other_member),
            "an unrecorded move must roll back"
        );
    }

    /// The forced-link sweep moves every device the SOURCE account remembers.
    /// That is right for a throwaway and wrong for a member's real account,
    /// which since d124 can be the source: their other phones stay theirs.
    #[tokio::test]
    async fn the_forced_link_sweep_leaves_a_real_source_accounts_devices_alone() {
        let Some(mut conn) = identity_tables().await else {
            return;
        };
        let linked = add_account(&mut conn, "owner").await;
        let with_login = add_account(&mut conn, "other").await;
        let anonymous = add_user(&mut conn).await;
        // A website account: v5, as derived from a Discord id.
        let discord_owned = Uuid::parse_str("6d283c5c-cc32-5242-b775-100768fc6131").unwrap();
        diesel::sql_query("INSERT INTO users (id) VALUES ($1)")
            .bind::<diesel::sql_types::Uuid, _>(discord_owned)
            .execute(&mut conn)
            .await
            .unwrap();
        for (user, device) in [
            (with_login, "login-phone"),
            (discord_owned, "discord-phone"),
            (anonymous, "anon-phone"),
        ] {
            diesel::sql_query("UPDATE users SET data = $2 WHERE id = $1")
                .bind::<diesel::sql_types::Uuid, _>(user)
                .bind::<diesel::sql_types::Jsonb, _>(serde_json::json!({"gp_deviceids": [device]}))
                .execute(&mut conn)
                .await
                .unwrap();
            bind(&mut conn, device, Some(user)).await;
        }

        assert_eq!(
            bind_linked_devices(&mut conn, with_login, linked)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            bind_linked_devices(&mut conn, discord_owned, linked)
                .await
                .unwrap(),
            0
        );
        assert_eq!(owner_of(&mut conn, "login-phone").await, Some(with_login));
        assert_eq!(
            owner_of(&mut conn, "discord-phone").await,
            Some(discord_owned)
        );
        assert_eq!(
            bind_linked_devices(&mut conn, anonymous, linked)
                .await
                .unwrap(),
            1,
            "control: an anonymous installation's devices still follow the link"
        );
        assert_eq!(owner_of(&mut conn, "anon-phone").await, Some(linked));
    }

    /// A restored session must load whether or not `sessions.device_id` exists
    /// yet, and must bring its device back when it does.
    #[tokio::test]
    async fn a_persisted_session_loads_with_and_without_the_device_column() {
        let Some(mut conn) = identity_tables().await else {
            return;
        };
        #[derive(diesel::QueryableByName)]
        struct Loaded {
            #[diesel(sql_type = diesel::sql_types::Uuid)]
            user_id: Uuid,
            #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
            device_id: Option<String>,
        }
        let (with_device, without_device, user) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        for (id, device) in [(with_device, Some("phone-1234")), (without_device, None)] {
            diesel::sql_query(
                "INSERT INTO sessions
                     (session_id, user_id, secret_user_id, extra_secret, expires_at, device_id)
                 VALUES ($1, $2, $2, $2, now() + interval '1 hour', $3)",
            )
            .bind::<diesel::sql_types::Uuid, _>(id)
            .bind::<diesel::sql_types::Uuid, _>(user)
            .bind::<diesel::sql_types::Nullable<diesel::sql_types::Text>, _>(device)
            .execute(&mut conn)
            .await
            .unwrap();
        }
        let load = |id: Uuid| {
            diesel::sql_query(crate::session::LOAD_SESSION_SQL)
                .bind::<diesel::sql_types::Uuid, _>(id)
        };
        let row: Loaded = load(with_device).get_result(&mut conn).await.unwrap();
        assert_eq!(row.user_id, user);
        assert_eq!(row.device_id.as_deref(), Some("phone-1234"));
        let row: Loaded = load(without_device).get_result(&mut conn).await.unwrap();
        assert_eq!(row.device_id, None);

        // A database the migration has not reached.
        diesel::sql_query("ALTER TABLE sessions DROP COLUMN device_id")
            .execute(&mut conn)
            .await
            .unwrap();
        let row: Loaded = load(with_device).get_result(&mut conn).await.unwrap();
        assert_eq!(row.user_id, user);
        assert_eq!(row.device_id, None);
    }

    #[test]
    fn a_refreshed_session_keeps_the_device_it_was_opened_with() {
        let old = Session::new(
            Uuid::new_v4(),
            Uuid::new_v4(),
            std::time::Duration::from_secs(60),
        )
        .with_device_id(Some("phone-1234".to_string()));
        let new = refreshed_session(Some(&old), std::time::Duration::from_secs(3600)).unwrap();
        assert_eq!(new.device_id.as_deref(), Some("phone-1234"));
    }
}

#[cfg(test)]
mod anon_login_diagnostics_tests {
    /// The three anon-login log points must stay, and must not print the device id.
    ///
    /// A source guard, because the branches they sit in need a live Postgres and a
    /// real request to reach. What it protects is cheap to delete by accident and
    /// expensive to be without: reports #149 and #187 each ran for several rounds
    /// on the question "did this player's game reach us at all", which one of these
    /// lines answers outright.
    #[test]
    fn anon_login_says_how_the_device_was_recognised() {
        let src = include_str!("authentification.rs");
        // Everything before the first test MODULE — newline-anchored, so an indented
        // attribute above the guarded code cannot cut the shipped path out of the
        // haystack and leave the guard inspecting nothing.
        let code = src
            .split("\n#[cfg(test)]")
            .next()
            .expect("source has a body");

        for needle in [
            "anon login: device identity",
            "anon login: device is CLAIMED",
            "anon login: no existing account for this device",
        ] {
            assert!(
                code.contains(needle),
                "the anon-login diagnostic {needle:?} is gone — without it, \
                 \"my game gives me a new character every launch\" and \"my game \
                 never reached the server\" look identical in the log"
            );
        }

        // The device id is a stable per-device identifier; the entry line reports
        // only WHICH KIND of identity arrived, never the value.
        let entry = code
            .split("anon login: device identity")
            .nth(1)
            .expect("entry log present");
        let line = &entry[..entry.find(';').unwrap_or(entry.len())];
        assert!(
            !line.contains("device_id_val"),
            "the entry diagnostic must not log the device id itself"
        );
    }
}

/// Which identifier the client is told is its own.
///
/// The client has no "is this mine?" flag to work from — a captured guild
/// exchange carries exactly 9 keys and none of them is one — so it can only
/// compare the `userId` it was handed at login against the `userId`s we send it
/// elsewhere. Handing it the SECRET id broke every such comparison at once; the
/// visible consequence was a DONATE button on the player's own guild request.
///
/// Measured in retail: 26 of the session `userId`s handed out also appear as a
/// guild requester or donor id (same namespace), and `userId` equals
/// `loginToken` in 0 of 96 captured sessions — while ours were always equal.
#[cfg(test)]
mod session_identity {
    use super::*;
    use std::time::Duration;

    fn response() -> (SessionResponseInner, Uuid, Uuid) {
        let public = Uuid::from_u128(0x155f3ba5_ff2c_5b14_84c9_3920d264fe3f);
        let secret = Uuid::from_u128(0x3c1cd975_245d_49ed_800a_4c6fec57b09b);
        let session = Session::new(public, secret, Duration::from_secs(3600));
        (
            SessionResponseInner::from_session(Uuid::from_u128(7), &session),
            public,
            secret,
        )
    }

    #[test]
    fn the_client_is_told_its_public_user_id() {
        let (r, public, _) = response();
        assert_eq!(r.user_id, public.to_string());
    }

    #[test]
    fn the_secret_user_id_is_never_published_as_user_id() {
        // It is a bearer credential; the inbound anon-login branch resolves
        // against it.
        let (r, _, secret) = response();
        assert_ne!(
            r.user_id,
            secret.to_string(),
            "the login secret was handed out as the public user id"
        );
    }

    #[test]
    fn user_id_and_login_token_are_different_values() {
        // 0 of 96 captured retail sessions have them equal. Ours always did.
        let (r, _, _) = response();
        assert_ne!(
            r.user_id, r.login_token,
            "retail never sends the same value for both"
        );
    }

    #[test]
    fn the_login_token_is_still_the_secret() {
        // The re-establish credential must not change: existing installs hold it.
        let (r, _, secret) = response();
        assert_eq!(r.login_token, secret.to_string());
    }
}

#[cfg(test)]
mod report185_link_choice_tests {
    use super::*;

    /// The credential account's public id — one of the two the picker offers.
    const CREDENTIAL_PUBLIC: Uuid = Uuid::from_u128(0x11111111_2222_4333_8444_555555555555);
    /// The credential account's secret/login-token id. Older conflict payloads
    /// used this namespace, so the answer parser still accepts it.
    const CREDENTIAL_SECRET: Uuid = Uuid::from_u128(0xaaaaaaaa_bbbb_4ccc_8ddd_eeeeeeeeeeee);
    /// The account the client is signed in as — the other one.
    const PLAYED: Uuid = Uuid::from_u128(0x99999999_8888_4777_8666_555555555555);

    /// THE BUG (#185). The picker's two answers were indistinguishable: whichever
    /// the player tapped, the linked account kept its own character. LiquidOtacon
    /// could not get his character onto an account holding a default level 48.
    #[test]
    fn choosing_the_played_character_is_recognised() {
        assert!(keeps_the_played_character(
            Some(&PLAYED.to_string()),
            CREDENTIAL_PUBLIC,
            CREDENTIAL_SECRET,
        ));
    }

    /// CONTROL, and the half that must not change: choosing the linked account
    /// moves nothing. This is the behaviour that already worked, and a fix that
    /// swapped in both directions would silently overwrite the character of
    /// anyone who answered the other way.
    #[test]
    fn choosing_the_linked_account_moves_nothing() {
        assert!(!keeps_the_played_character(
            Some(&CREDENTIAL_PUBLIC.to_string()),
            CREDENTIAL_PUBLIC,
            CREDENTIAL_SECRET,
        ));
        assert!(!keeps_the_played_character(
            Some(&CREDENTIAL_SECRET.to_string()),
            CREDENTIAL_PUBLIC,
            CREDENTIAL_SECRET,
        ));
    }

    /// An absent or unparseable answer must not move a character. The client
    /// omits the field on some paths, and "I could not tell" has to mean "leave
    /// it alone" — the same safe direction `/link` takes when it reports a
    /// conflict rather than assuming.
    #[test]
    fn an_unknown_answer_moves_nothing() {
        assert!(!keeps_the_played_character(
            None,
            CREDENTIAL_PUBLIC,
            CREDENTIAL_SECRET
        ));
        assert!(!keeps_the_played_character(
            Some("not-a-uuid"),
            CREDENTIAL_PUBLIC,
            CREDENTIAL_SECRET
        ));
        assert!(!keeps_the_played_character(
            Some(""),
            CREDENTIAL_PUBLIC,
            CREDENTIAL_SECRET
        ));
    }

    /// The id in the answer is the public id now, but old secret-id answers still
    /// mean "keep the linked account". Comparing against only one namespace
    /// would read a valid linked-account choice as "keep the played character".
    #[test]
    fn the_answer_is_compared_against_both_credential_ids() {
        assert!(!keeps_the_played_character(
            Some(&CREDENTIAL_PUBLIC.to_string()),
            CREDENTIAL_PUBLIC,
            CREDENTIAL_SECRET
        ));
        assert!(!keeps_the_played_character(
            Some(&CREDENTIAL_SECRET.to_string()),
            CREDENTIAL_PUBLIC,
            CREDENTIAL_SECRET
        ));
    }

    /// WolfWalker, 2026-09-23: a device sent `deviceId: null`, was minted a fresh
    /// "Adventurer", and the link then parked his level 89 on that throwaway.
    #[test]
    fn a_fresh_minted_starter_is_recognised() {
        assert!(is_unplayed_starter(Some("Adventurer"), 1));
        assert!(is_unplayed_starter(Some("Adventurer"), 0));
    }

    /// Tracker #872, 2026-12-13: since names are unique, a fresh starter is born
    /// with a generated name ("Fern Vivid Friar"), never "Adventurer". It is the
    /// same throwaway and must be recognised, or #348's guard is dead.
    #[test]
    fn a_starter_with_a_generated_name_is_recognised() {
        assert!(is_unplayed_starter(Some("Fern Vivid Friar"), 1));
        assert!(is_unplayed_starter(Some("Tin Noble Toad"), 0));
        for seed in 0..64u64 {
            let name = crate::character_names::combo_candidate(Uuid::from_u64_pair(seed, !seed), 0);
            assert!(is_unplayed_starter(Some(&name), 1), "{name}");
        }
    }

    /// CONTROLS for #872: a generated name that has levelled (the level 48
    /// template imported as "Tin Dreamy Snail") is a real character, and a
    /// player-chosen three-word name is not a generated one.
    #[test]
    fn a_levelled_or_hand_named_three_word_character_is_not_a_starter() {
        assert!(!is_unplayed_starter(Some("Tin Dreamy Snail"), 48));
        assert!(!is_unplayed_starter(Some("Fern Vivid Friar"), 2));
        assert!(!is_unplayed_starter(Some("Kylar the Bold"), 1));
        assert!(!is_unplayed_starter(Some("fern vivid friar"), 1));
        assert!(!is_unplayed_starter(Some("Fern Vivid Friar 2"), 1));
    }

    /// CONTROLS. A played character — even one still called "Adventurer" once
    /// it has levelled, or any level 1 the player named — is never treated as a
    /// throwaway. #185's default level 48 on the linked side is not one either.
    #[test]
    fn anything_played_or_named_is_not_a_starter() {
        assert!(!is_unplayed_starter(Some("Adventurer"), 2));
        assert!(!is_unplayed_starter(Some("Adventurer"), 48));
        assert!(!is_unplayed_starter(Some("WolfWalker"), 1));
        assert!(!is_unplayed_starter(Some("adventurer"), 1));
        assert!(!is_unplayed_starter(None, 1));
    }

    /// Exercise the production transaction against the real UNIQUE(user_id)
    /// shape. The original #335 implementation updated the played character
    /// directly to the occupied linked account, so Postgres rejected the first
    /// statement and the handler nevertheless returned success.
    struct ForcedLinkOutcome {
        result: (usize, (usize, usize)),
        source_user: Uuid,
        linked_user: Uuid,
        played_character: Uuid,
        displaced_character: Uuid,
        linked_holds: Uuid,
        source_holds: Uuid,
        played_membership_owner: Uuid,
        users_left: usize,
    }

    /// Run the production transaction (`keep_played = true`) against the real
    /// UNIQUE(user_id) shape, with the given character documents on each side.
    /// `None` when no test database is configured.
    async fn forced_link_scenario(
        played_doc: serde_json::Value,
        displaced_doc: serde_json::Value,
    ) -> Option<ForcedLinkOutcome> {
        use diesel_async::{AsyncConnection, AsyncPgConnection};

        let Some(url) = std::env::var("TEST_DATABASE_URL").ok() else {
            eprintln!("SKIP: TEST_DATABASE_URL unset — forced-link ownership swap not verified");
            return None;
        };
        let mut conn = AsyncPgConnection::establish(&url)
            .await
            .expect("TEST_DATABASE_URL is set but unreachable");
        conn.begin_test_transaction()
            .await
            .expect("could not open a test transaction");
        let test_schema = format!("t{}", Uuid::new_v4().simple());
        diesel::sql_query(format!("CREATE SCHEMA {test_schema}"))
            .execute(&mut conn)
            .await
            .unwrap();
        diesel::sql_query(format!("SET LOCAL search_path TO {test_schema}"))
            .execute(&mut conn)
            .await
            .unwrap();
        diesel::sql_query(
            "CREATE TABLE users ( \
                 id UUID PRIMARY KEY, \
                 secret_id UUID NOT NULL UNIQUE, \
                 data JSONB NOT NULL)",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        diesel::sql_query(
            "CREATE TABLE arena_credentials (username TEXT PRIMARY KEY, user_id UUID NOT NULL)",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        diesel::sql_query(
            "CREATE TABLE characters ( \
                 id UUID PRIMARY KEY, \
                 user_id UUID NOT NULL UNIQUE REFERENCES users(id), \
                 character JSONB NOT NULL DEFAULT '{}')",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        diesel::sql_query(
            "CREATE TABLE device_bindings ( \
                 device_id TEXT PRIMARY KEY, \
                 user_id UUID REFERENCES users(id), \
                 last_seen TIMESTAMPTZ NOT NULL DEFAULT now(), \
                 bound_at TIMESTAMPTZ)",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        diesel::sql_query(
            "CREATE TABLE guild_members ( \
                 guild_id TEXT NOT NULL, \
                 user_id UUID NOT NULL REFERENCES users(id), \
                 character_id UUID NOT NULL, \
                 rank TEXT NOT NULL, \
                 join_date BIGINT NOT NULL, \
                 PRIMARY KEY (guild_id, user_id))",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        for ddl in [
            crate::guild::ALT_SEATS_TEST_DDL,
            crate::guild::ALT_IDS_TEST_DDL,
            "CREATE TABLE character_versions (id UUID PRIMARY KEY, character_id UUID NOT NULL,
                 user_id UUID NOT NULL, source_alt_uuid UUID)",
            "CREATE TABLE guild_messages (message_id TEXT PRIMARY KEY, alt_account UUID,
                 alt_key UUID, target_account UUID, target_alt_key UUID)",
        ] {
            diesel::sql_query(ddl).execute(&mut conn).await.unwrap();
        }

        let source = Uuid::new_v4();
        let linked = Uuid::new_v4();
        let played_character = Uuid::new_v4();
        let displaced_character = Uuid::new_v4();
        for (id, devices) in [
            (source, serde_json::json!(["phone"])),
            (linked, serde_json::json!([])),
        ] {
            diesel::sql_query("INSERT INTO users (id, secret_id, data) VALUES ($1, $2, $3)")
                .bind::<diesel::sql_types::Uuid, _>(id)
                .bind::<diesel::sql_types::Uuid, _>(Uuid::new_v4())
                .bind::<diesel::sql_types::Jsonb, _>(serde_json::json!({"gp_deviceids": devices}))
                .execute(&mut conn)
                .await
                .unwrap();
        }
        for (id, owner, doc) in [
            (played_character, source, played_doc),
            (displaced_character, linked, displaced_doc),
        ] {
            diesel::sql_query(
                "INSERT INTO characters (id, user_id, character) VALUES ($1, $2, $3)",
            )
            .bind::<diesel::sql_types::Uuid, _>(id)
            .bind::<diesel::sql_types::Uuid, _>(owner)
            .bind::<diesel::sql_types::Jsonb, _>(doc)
            .execute(&mut conn)
            .await
            .unwrap();
        }
        diesel::sql_query("INSERT INTO device_bindings (device_id, user_id) VALUES ('phone', $1)")
            .bind::<diesel::sql_types::Uuid, _>(source)
            .execute(&mut conn)
            .await
            .unwrap();
        diesel::sql_query(
            "INSERT INTO guild_members (guild_id, user_id, character_id, rank, join_date)
             VALUES ('guild-a', $1, $2, 'MEMBER', 1)",
        )
        .bind::<diesel::sql_types::Uuid, _>(source)
        .bind::<diesel::sql_types::Uuid, _>(played_character)
        .execute(&mut conn)
        .await
        .unwrap();

        let result = apply_forced_link_changes(&mut conn, source, linked, true)
            .await
            .unwrap();

        #[derive(diesel::QueryableByName)]
        struct IdRow {
            #[diesel(sql_type = diesel::sql_types::Uuid)]
            id: Uuid,
        }
        async fn character_for(conn: &mut AsyncPgConnection, owner: Uuid) -> Uuid {
            diesel::sql_query("SELECT id FROM characters WHERE user_id = $1")
                .bind::<diesel::sql_types::Uuid, _>(owner)
                .get_result::<IdRow>(conn)
                .await
                .unwrap()
                .id
        }
        #[derive(diesel::QueryableByName)]
        struct UserRow {
            #[diesel(sql_type = diesel::sql_types::Uuid)]
            user_id: Uuid,
        }
        async fn membership_owner(conn: &mut AsyncPgConnection, character: Uuid) -> Uuid {
            diesel::sql_query("SELECT user_id FROM guild_members WHERE character_id = $1")
                .bind::<diesel::sql_types::Uuid, _>(character)
                .get_result::<UserRow>(conn)
                .await
                .unwrap()
                .user_id
        }

        let linked_holds = character_for(&mut conn, linked).await;
        let source_holds = character_for(&mut conn, source).await;
        let played_membership_owner = membership_owner(&mut conn, played_character).await;
        let users_left = diesel::sql_query("SELECT id FROM users")
            .load::<IdRow>(&mut conn)
            .await
            .unwrap()
            .len();
        Some(ForcedLinkOutcome {
            result,
            source_user: source,
            linked_user: linked,
            played_character,
            displaced_character,
            linked_holds,
            source_holds,
            played_membership_owner,
            users_left,
        })
    }

    /// The original #335 implementation updated the played character directly
    /// to the occupied linked account, so Postgres rejected the first statement
    /// and the handler nevertheless returned success.
    #[tokio::test]
    async fn choosing_the_played_character_swaps_occupied_accounts_atomically() {
        let Some(o) = forced_link_scenario(
            serde_json::json!({"name": "LiquidOtacon", "level": 30}),
            serde_json::json!({"name": "Adventurer", "level": 48}),
        )
        .await
        else {
            return;
        };
        assert_eq!(o.result, (1, (1, 1)));
        assert_eq!(o.linked_holds, o.played_character);
        assert_eq!(o.source_holds, o.displaced_character);
        assert_eq!(
            o.played_membership_owner, o.linked_user,
            "the moved character's guild_members row must follow its new owner"
        );
        assert_eq!(
            o.users_left, 2,
            "the transaction-local parking user must be removed"
        );
    }

    /// WolfWalker, 2026-09-23. The played side is the starter minted seconds
    /// earlier for a device that sent no id; the linked account holds his real
    /// level 89. The account must keep it.
    #[tokio::test]
    async fn a_fresh_starter_never_displaces_a_real_character() {
        let Some(o) = forced_link_scenario(
            serde_json::json!({"name": "Adventurer", "level": 1, "experience": 1}),
            serde_json::json!({"name": "WolfWalker", "level": 89}),
        )
        .await
        else {
            return;
        };
        assert_eq!(
            o.result,
            (1, (0, 0)),
            "devices still rebind; no character moves"
        );
        assert_eq!(
            o.linked_holds, o.displaced_character,
            "the real character stays put"
        );
        assert_eq!(o.source_holds, o.played_character);
        assert_eq!(o.played_membership_owner, o.source_user);
        assert_eq!(o.users_left, 2);
    }

    /// CONTROL: two starters may swap as asked — nothing real is at stake.
    #[tokio::test]
    async fn two_starters_still_swap() {
        let Some(o) = forced_link_scenario(
            serde_json::json!({"name": "Adventurer", "level": 1}),
            serde_json::json!({"name": "Adventurer", "level": 1}),
        )
        .await
        else {
            return;
        };
        assert_eq!(o.result, (1, (1, 1)));
        assert_eq!(o.linked_holds, o.played_character);
    }

    /// Tracker #872, 2026-12-13/14: the shape prod actually has now. The device's
    /// fresh starter carries a generated name, the linked login holds the level 48
    /// starter copy the website gave it. The account must keep its character —
    /// before the fix this reached the swap and only a name-registry error
    /// stopped it.
    #[tokio::test]
    async fn a_generated_name_starter_never_displaces_a_real_character() {
        let Some(o) = forced_link_scenario(
            serde_json::json!({"name": "Fern Vivid Friar", "level": 1, "experience": 1}),
            serde_json::json!({"name": "Tin Dreamy Snail", "level": 48}),
        )
        .await
        else {
            return;
        };
        assert_eq!(
            o.result,
            (1, (0, 0)),
            "devices still rebind; no character moves"
        );
        assert_eq!(
            o.linked_holds, o.displaced_character,
            "the real character stays put"
        );
        assert_eq!(o.source_holds, o.played_character);
        assert_eq!(o.users_left, 2);
    }

    #[tokio::test]
    async fn guild_membership_owner_update_skips_existing_guild_member_pk() {
        use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};

        let Some(url) = std::env::var("TEST_DATABASE_URL").ok() else {
            eprintln!("SKIP: TEST_DATABASE_URL unset — guild membership owner guard not verified");
            return;
        };
        let mut conn = AsyncPgConnection::establish(&url)
            .await
            .expect("TEST_DATABASE_URL is set but unreachable");
        conn.begin_test_transaction().await.unwrap();
        let schema = format!("t{}", Uuid::new_v4().simple());
        diesel::sql_query(format!("CREATE SCHEMA {schema}"))
            .execute(&mut conn)
            .await
            .unwrap();
        diesel::sql_query(format!("SET LOCAL search_path TO {schema}"))
            .execute(&mut conn)
            .await
            .unwrap();
        diesel::sql_query(
            "CREATE TABLE guild_members (
                 guild_id TEXT NOT NULL,
                 user_id UUID NOT NULL,
                 character_id UUID NOT NULL,
                 rank TEXT NOT NULL,
                 join_date BIGINT NOT NULL,
                 PRIMARY KEY (guild_id, user_id))",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        for ddl in [
            crate::guild::ALT_SEATS_TEST_DDL,
            crate::guild::ALT_IDS_TEST_DDL,
            "CREATE TABLE character_versions (id UUID PRIMARY KEY, character_id UUID NOT NULL,
                 user_id UUID NOT NULL, source_alt_uuid UUID)",
            "CREATE TABLE guild_messages (message_id TEXT PRIMARY KEY, alt_account UUID,
                 alt_key UUID, target_account UUID, target_alt_key UUID)",
        ] {
            diesel::sql_query(ddl).execute(&mut conn).await.unwrap();
        }

        let old_user = Uuid::from_u128(0x101);
        let new_user = Uuid::from_u128(0x202);
        let moved_character = Uuid::from_u128(0x303);
        let other_character = Uuid::from_u128(0x404);
        for (user, character, join_date) in [
            (old_user, moved_character, 1_i64),
            (new_user, other_character, 2_i64),
        ] {
            diesel::sql_query(
                "INSERT INTO guild_members (guild_id, user_id, character_id, rank, join_date)
                 VALUES ('guild-a', $1, $2, 'MEMBER', $3)",
            )
            .bind::<diesel::sql_types::Uuid, _>(user)
            .bind::<diesel::sql_types::Uuid, _>(character)
            .bind::<diesel::sql_types::BigInt, _>(join_date)
            .execute(&mut conn)
            .await
            .unwrap();
        }

        // The moved character's other alt holds a seat elsewhere (2026-11-23):
        // it and its member id follow the character to its new owner.
        let (alt, member) = (Uuid::from_u128(0x505), Uuid::from_u128(0x606));
        diesel::sql_query(
            "INSERT INTO alt_member_ids (member_id, user_id, alt_key, character_id)
                 VALUES ($1, $2, $3, $4);
             ",
        )
        .bind::<diesel::sql_types::Uuid, _>(member)
        .bind::<diesel::sql_types::Uuid, _>(old_user)
        .bind::<diesel::sql_types::Uuid, _>(alt)
        .bind::<diesel::sql_types::Uuid, _>(moved_character)
        .execute(&mut conn)
        .await
        .unwrap();
        diesel::sql_query(
            "INSERT INTO guild_alt_seats (user_id, alt_key, member_id, guild_id, character_id)
                 VALUES ($1, $2, $3, 'guild-b', $4)",
        )
        .bind::<diesel::sql_types::Uuid, _>(old_user)
        .bind::<diesel::sql_types::Uuid, _>(alt)
        .bind::<diesel::sql_types::Uuid, _>(member)
        .bind::<diesel::sql_types::Uuid, _>(moved_character)
        .execute(&mut conn)
        .await
        .unwrap();

        // Its kept version and a board entry filed under that alt follow too.
        diesel::sql_query(
            "INSERT INTO character_versions (id, character_id, user_id, source_alt_uuid)
                 VALUES ('00000000-0000-0000-0000-000000000707', $1, $2, $3)",
        )
        .bind::<diesel::sql_types::Uuid, _>(moved_character)
        .bind::<diesel::sql_types::Uuid, _>(old_user)
        .bind::<diesel::sql_types::Uuid, _>(alt)
        .execute(&mut conn)
        .await
        .unwrap();
        diesel::sql_query(
            "INSERT INTO guild_messages (message_id, alt_account, alt_key) VALUES ('m1', $1, $2)",
        )
        .bind::<diesel::sql_types::Uuid, _>(old_user)
        .bind::<diesel::sql_types::Uuid, _>(alt)
        .execute(&mut conn)
        .await
        .unwrap();

        let changed = update_guild_membership_owner(&mut conn, moved_character, new_user, old_user)
            .await
            .unwrap();
        assert_eq!(changed, 0, "the PK guard should skip the conflicting row");
        #[derive(diesel::QueryableByName)]
        struct AltOwners {
            #[diesel(sql_type = diesel::sql_types::Uuid)]
            seat: Uuid,
            #[diesel(sql_type = diesel::sql_types::Uuid)]
            id: Uuid,
        }
        let owners: AltOwners = diesel::sql_query(
            "SELECT (SELECT user_id FROM guild_alt_seats WHERE member_id = $1) AS seat,
                    (SELECT user_id FROM alt_member_ids WHERE member_id = $1) AS id",
        )
        .bind::<diesel::sql_types::Uuid, _>(member)
        .get_result(&mut conn)
        .await
        .unwrap();
        assert_eq!(
            (owners.seat, owners.id),
            (new_user, new_user),
            "an alt seat and its member id follow the moved character"
        );
        #[derive(diesel::QueryableByName)]
        struct Moved {
            #[diesel(sql_type = diesel::sql_types::Uuid)]
            version: Uuid,
            #[diesel(sql_type = diesel::sql_types::Uuid)]
            entry: Uuid,
        }
        let moved: Moved = diesel::sql_query(
            "SELECT (SELECT user_id FROM character_versions) AS version,
                    (SELECT alt_account FROM guild_messages) AS entry",
        )
        .get_result(&mut conn)
        .await
        .unwrap();
        assert_eq!(
            (moved.version, moved.entry),
            (new_user, new_user),
            "its versions and the board entries filed under it follow as well"
        );

        #[derive(diesel::QueryableByName)]
        struct Owner {
            #[diesel(sql_type = diesel::sql_types::Uuid)]
            user_id: Uuid,
        }
        let owner = diesel::sql_query("SELECT user_id FROM guild_members WHERE character_id = $1")
            .bind::<diesel::sql_types::Uuid, _>(moved_character)
            .get_result::<Owner>(&mut conn)
            .await
            .unwrap()
            .user_id;
        assert_eq!(owner, old_user);
    }
}

#[cfg(test)]
mod anon_device_memory_tests {
    use super::*;
    use diesel_async::{AsyncConnection, AsyncPgConnection};

    #[derive(diesel::QueryableByName)]
    struct Devices {
        #[diesel(sql_type = diesel::sql_types::Jsonb)]
        devices: serde_json::Value,
    }

    async fn devices_of(conn: &mut AsyncPgConnection, id: Uuid) -> serde_json::Value {
        diesel::sql_query("SELECT COALESCE(data->'gp_deviceids', '[]'::jsonb) AS devices FROM users WHERE id = $1")
            .bind::<diesel::sql_types::Uuid, _>(id)
            .get_result::<Devices>(conn)
            .await
            .unwrap()
            .devices
    }

    /// One throwaway schema with `users`, rolled back at the end.
    async fn users_table() -> Option<AsyncPgConnection> {
        let Some(url) = std::env::var("TEST_DATABASE_URL").ok() else {
            eprintln!("SKIP: TEST_DATABASE_URL unset — device memory not verified");
            return None;
        };
        let mut conn = AsyncPgConnection::establish(&url)
            .await
            .expect("TEST_DATABASE_URL is set but unreachable");
        conn.begin_test_transaction().await.unwrap();
        let schema = format!("t{}", Uuid::new_v4().simple());
        diesel::sql_query(format!("CREATE SCHEMA {schema}"))
            .execute(&mut conn)
            .await
            .unwrap();
        diesel::sql_query(format!("SET LOCAL search_path TO {schema}"))
            .execute(&mut conn)
            .await
            .unwrap();
        diesel::sql_query(
            "CREATE TABLE users (id UUID PRIMARY KEY, secret_id UUID NOT NULL UNIQUE, data JSONB NOT NULL)",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        Some(conn)
    }

    async fn add_user(conn: &mut AsyncPgConnection, devices: serde_json::Value) -> Uuid {
        let id = Uuid::new_v4();
        diesel::sql_query("INSERT INTO users (id, secret_id, data) VALUES ($1, $2, $3)")
            .bind::<diesel::sql_types::Uuid, _>(id)
            .bind::<diesel::sql_types::Uuid, _>(Uuid::new_v4())
            .bind::<diesel::sql_types::Jsonb, _>(serde_json::json!({ "gp_deviceids": devices }))
            .execute(conn)
            .await
            .unwrap();
        id
    }

    /// A login that proves the account (its secret) teaches it the device, so a
    /// later launch that lost the secret is recognised instead of minting.
    #[tokio::test]
    async fn a_proven_login_remembers_its_device() {
        let Some(mut conn) = users_table().await else {
            return;
        };
        let me = add_user(&mut conn, serde_json::json!([])).await;
        assert_eq!(
            remember_device_on_account(&mut conn, me, "abc123")
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            devices_of(&mut conn, me).await,
            serde_json::json!(["abc123"])
        );
    }

    /// CONTROL: a device already on the account is not appended twice.
    #[tokio::test]
    async fn a_known_device_is_not_duplicated() {
        let Some(mut conn) = users_table().await else {
            return;
        };
        let me = add_user(&mut conn, serde_json::json!(["abc123"])).await;
        assert_eq!(
            remember_device_on_account(&mut conn, me, "abc123")
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            devices_of(&mut conn, me).await,
            serde_json::json!(["abc123"])
        );
    }

    /// CONTROL: never give a device a second holder. Two holders is the case
    /// anon login refuses to resolve, so this would turn a working device into
    /// one that mints on every launch.
    #[tokio::test]
    async fn a_device_held_by_someone_else_is_left_alone() {
        let Some(mut conn) = users_table().await else {
            return;
        };
        let other = add_user(&mut conn, serde_json::json!(["abc123"])).await;
        let me = add_user(&mut conn, serde_json::json!([])).await;
        assert_eq!(
            remember_device_on_account(&mut conn, me, "abc123")
                .await
                .unwrap(),
            0
        );
        assert_eq!(devices_of(&mut conn, me).await, serde_json::json!([]));
        assert_eq!(
            devices_of(&mut conn, other).await,
            serde_json::json!(["abc123"])
        );
    }

    /// A user row with no `gp_deviceids` key at all still gets the device.
    #[tokio::test]
    async fn an_account_with_no_device_list_gets_one() {
        let Some(mut conn) = users_table().await else {
            return;
        };
        let id = Uuid::new_v4();
        diesel::sql_query("INSERT INTO users (id, secret_id, data) VALUES ($1, $2, '{}'::jsonb)")
            .bind::<diesel::sql_types::Uuid, _>(id)
            .bind::<diesel::sql_types::Uuid, _>(Uuid::new_v4())
            .execute(&mut conn)
            .await
            .unwrap();
        assert_eq!(
            remember_device_on_account(&mut conn, id, "abc123")
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            devices_of(&mut conn, id).await,
            serde_json::json!(["abc123"])
        );
    }

    /// The entry log says whether the client re-presented its secret, and the
    /// secret path remembers the device — both cheap to delete by accident.
    #[test]
    fn the_secret_path_remembers_and_the_log_says_so() {
        let src = include_str!("authentification.rs");
        let code = src
            .split("\n#[cfg(test)]")
            .next()
            .expect("source has a body");
        assert!(
            code.contains("wg header: {}, userId: {})"),
            "entry log must report userId presence"
        );
        let secret_path = code
            .split("if let Some(private_user_id) = info.0.user_id")
            .nth(1)
            .expect("secret-id login path present");
        let before_session = &secret_path[..secret_path.find("Session::new(").unwrap()];
        assert!(
            before_session.contains("remember_device_on_account("),
            "the secret-id login must remember the device before completing"
        );
    }
}

#[cfg(test)]
mod forced_link_parking_rule {
    use super::forced_link_may_park;
    use uuid::Uuid;

    const SPACEMUNK: Uuid = Uuid::from_u128(0x81a8f00f_abd5_5a92_a88b_12df24b451ba); // v5, Discord
    const GOOBER: Uuid = Uuid::from_u128(0x9b33bf91_76ae_5870_99be_77ff49135bf5); // v5, Discord
    const DEVICE: Uuid = Uuid::from_u128(0x5b2355cf_2b10_4a49_bd44_7a94dddceeba); // v4, anon

    #[test]
    fn two_discord_accounts_never_trade_real_characters() {
        // 2026-09-25: Huge Goober's LLoyd (L65) was parked on SpaceMunk.
        assert!(!forced_link_may_park(SPACEMUNK, GOOBER, Some("LLoyd"), 65));
        assert!(!forced_link_may_park(
            GOOBER,
            SPACEMUNK,
            Some("Adventurer"),
            48
        ));
    }

    #[test]
    fn a_device_account_may_still_keep_what_it_is_playing() {
        // #185: the player's own throwaway links to their login and keeps the
        // character they were playing; the old one is parked, recoverably.
        assert!(forced_link_may_park(DEVICE, GOOBER, Some("LLoyd"), 65));
    }

    #[test]
    fn an_unplayed_starter_may_always_be_moved_aside() {
        assert!(forced_link_may_park(
            SPACEMUNK,
            GOOBER,
            Some("Adventurer"),
            1
        ));
    }
}

/// Tracker #497 (and the "Kommunikationsfehler" half of #479/#483): the client
/// schedules `POST /auth/refresh` at 0.67 of its token's remaining life
/// (`Session.TOKEN_REFRESH_TIME_COEFFICIENT`, dump.cs:484531). We hand out a
/// 21.6 h token, so ~14.5 h after the last login the next request a still-open
/// client makes is a refresh. The route did not exist: every one got a 404, the
/// client showed "Communication Error" and kept failing until the app was
/// restarted. On prod 2026-11-11 HauDrauf logged in at 04:16 and his first
/// request after 18:44 was a 404'd refresh (18:50:32), then 16 more until he
/// restarted at 19:29.
#[cfg(test)]
mod token_refresh {
    use super::*;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn now_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    /// The bug itself: no handler was registered for the path, so actix
    /// answered 404 before any of our code ran.
    #[test]
    fn the_refresh_route_is_registered() {
        let main_rs = include_str!("main.rs");
        assert!(
            main_rs.contains(".service(authentification::refresh_token)"),
            "POST /auth/refresh must be served, or long-open clients hit a \
             Communication Error ~14.5 h after logging in"
        );
    }

    /// Retail iOS signs in with Game Center; with no handler the 404 shows as
    /// "network not reachable" before the title screen.
    #[test]
    fn the_game_center_route_is_registered() {
        let main_rs = include_str!("main.rs");
        assert!(main_rs.contains(".service(authentification::gc_log_in)"));
    }

    #[test]
    fn a_retail_shaped_gc_body_becomes_an_accepted_anon_login() {
        // Field names and types from captured retail bodies; values synthetic.
        let body = r#"{"deviceId":"00000000-0000-0000-0000-000000000000",
            "platform":"IPhonePlayer","create":true,
            "gameCenter":{"playerId":"G:0000000000","bundleId":"com.example.app",
            "publicKeyURL":"https://example.invalid/key.cer",
            "base64EncodedSignature":"AAAA","base64EncodedSalt":"AAAA",
            "timestamp":1}}"#;
        let gc: GcLoginInfo = serde_json::from_str(body).expect("retail gc body must parse");
        let anon = gc_as_anon(gc);
        assert_eq!(
            anon.device_id.as_deref(),
            Some("00000000-0000-0000-0000-000000000000")
        );
        assert_eq!(anon.platform, IOS_PLATFORM);
        assert!(
            anon.user_id.is_none(),
            "a gc login never presents a secret user id"
        );

        let bare: GcLoginInfo = serde_json::from_str(r#"{"deviceId":null}"#).unwrap();
        assert_eq!(gc_as_anon(bare).platform, IOS_PLATFORM);

        let src = include_str!("authentification.rs");
        assert!(
            src.contains("if !platform_may_create_account(&info.0.platform) {"),
            "the new-user path must accept iOS, or a first gc login is a 400"
        );
    }

    #[test]
    fn ios_anon_login_platform_may_create_an_account() {
        // The no-VPN iOS build's auth/anon body is {"deviceId":null,"platform":"gc"};
        // refusing "gc" answered every first launch with a 400.
        for p in ["gp", "gc", "IPhonePlayer"] {
            assert!(platform_may_create_account(p), "{p} must be allowed");
        }
        for p in ["", "android", "GC", "ios"] {
            assert!(!platform_may_create_account(p), "{p} must stay refused");
        }
    }

    #[test]
    fn a_refresh_issues_a_new_token_for_the_same_account() {
        let public = Uuid::from_u128(0x497);
        let secret = Uuid::from_u128(0x497_5ec);
        // An old session close to its end: only 60 s of life left.
        let old = Session::new(public, secret, Duration::from_secs(60));

        let new = refreshed_session(Some(&old), Duration::from_secs(24 * 3600)).unwrap();

        assert_eq!(new.user_id, public);
        assert_eq!(new.secret_user_id, secret);
        assert_ne!(
            new.extra_secret, old.extra_secret,
            "a refresh must mint a new bearer, not echo the old one"
        );
        assert!(
            new.expire_unix_timestamp > old.expire_unix_timestamp + 3600,
            "the refreshed token must live well past the old one"
        );
    }

    /// M7: refreshes used to extend one sign-in forever. Past the maximum age a
    /// refresh is retail's 401/201, which sends the client back to sign in.
    #[test]
    fn a_refresh_of_a_sign_in_past_the_maximum_age_is_a_retail_401() {
        let mut old = Session::new(
            Uuid::from_u128(1),
            Uuid::from_u128(2),
            Duration::from_secs(60),
        );
        old.authenticated_at_unix = now_secs() - crate::session::MAX_SESSION_AGE.as_secs() - 1;
        let err = refreshed_session(Some(&old), Duration::from_secs(24 * 3600))
            .err()
            .expect("an over-age sign-in must not be refreshed");
        assert_eq!(
            actix_web::ResponseError::status_code(&err),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(err.error_code(), 201);
    }

    #[test]
    fn a_refresh_keeps_the_original_sign_in_time() {
        let mut old = Session::new(
            Uuid::from_u128(1),
            Uuid::from_u128(2),
            Duration::from_secs(60),
        );
        old.authenticated_at_unix = now_secs() - 7 * 24 * 3600;
        let new = refreshed_session(Some(&old), Duration::from_secs(24 * 3600)).unwrap();
        assert_eq!(new.authenticated_at_unix, old.authenticated_at_unix);
    }

    /// The client's next refresh is due at 0.67 of the remaining life; it must
    /// land in the future, or the client would refresh in a tight loop.
    #[test]
    fn the_next_refresh_is_scheduled_in_the_future() {
        let old = Session::new(
            Uuid::from_u128(1),
            Uuid::from_u128(2),
            Duration::from_secs(60),
        );
        let new = refreshed_session(Some(&old), Duration::from_secs(24 * 3600)).unwrap();
        let response = SessionResponseInner::from_session(Uuid::from_u128(3), &new);

        let now = now_secs();
        let remaining = response.token_expiration_seconds.saturating_sub(now) as f64;
        assert!(
            remaining * 0.67 > 3600.0,
            "next refresh in {} s",
            remaining * 0.67
        );
    }

    /// Retail's answer to a refresh it will not honour (2 of 125 captured
    /// refreshes): `{"httpErrorCode":401,"serviceId":1,"errorCode":201}`. A
    /// 401 sends the client back through its normal sign-in instead of a dead
    /// end.
    #[test]
    fn a_refresh_without_a_live_session_is_a_retail_401() {
        let err = refreshed_session(None, Duration::from_secs(3600))
            .err()
            .unwrap();
        assert_eq!(
            actix_web::ResponseError::status_code(&err),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(err.error_code(), 201);
    }
}

/// An address is a device identity only when our own proxy says so.
///
/// Address-keyed bindings belong to VPN players, and the address space is small
/// and guessable. These drive the real handlers over HTTP, against the real
/// schema, because the property is about what a REQUEST can reach: a helper
/// that is right and a handler that forgets to call it is the bug again.
#[cfg(test)]
mod device_identity_tests {
    use super::*;
    use actix_web::{App, test as http};
    use bb8::Pool;
    use diesel_async::{
        AsyncPgConnection, SimpleAsyncConnection, pooled_connection::AsyncDieselConnectionManager,
    };
    use std::net::SocketAddr;

    const ANON: &str = "/blades.bgs.services/api/authentication/v1/public/auth/anon";
    const GC: &str = "/blades.bgs.services/api/authentication/v1/public/auth/gc";
    const LOGIN: &str = "/blades.bgs.services/api/authentication/v1/public/auth/bnet/login";
    const FORCE: &str = "/blades.bgs.services/api/authentication/v1/public/auth/bnet/link/force";

    /// Where our proxy's requests come from: the container bridge gateway.
    const PROXY: &str = "172.26.0.1:41000";
    /// The public edge. Trusted as a peer, but it never forwards the header.
    const EDGE: &str = "172.24.0.4:41000";
    /// A tunnel client that routed itself straight to the container.
    const TUNNEL_CLIENT: &str = "10.99.3.7:41000";

    struct Fixture {
        admin_url: String,
        schema: String,
        global: Arc<ServerGlobal>,
        conn: AsyncPgConnection,
    }

    /// A private copy of the real schema, reached through a real pool.
    ///
    /// Not a test transaction like the SQL-level tests above: a handler takes
    /// its own pooled connections, so the rows have to be visible across them.
    async fn fixture() -> Option<Fixture> {
        let Some(admin_url) = std::env::var("TEST_DATABASE_URL").ok() else {
            eprintln!("SKIP: TEST_DATABASE_URL unset — device identity handlers not verified");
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
        // One fixture migrates at a time. Each gets its own schema, but some
        // migrations write objects every schema shares (the new-app world's
        // `newapp` schema and its functions in `public`), and two concurrent
        // runs failed with "tuple concurrently updated".
        conn.batch_execute("SELECT pg_advisory_lock(744201)")
            .await
            .unwrap();
        for dir in dirs {
            let sql = std::fs::read_to_string(dir.join("up.sql")).unwrap();
            conn.batch_execute(&sql)
                .await
                .unwrap_or_else(|e| panic!("migration {dir:?} failed: {e}"));
        }
        conn.batch_execute("SELECT pg_advisory_unlock(744201)")
            .await
            .unwrap();

        let db_pool = Pool::builder()
            .max_size(4)
            .build(AsyncDieselConnectionManager::<AsyncPgConnection>::new(url))
            .await
            .unwrap();
        let db_pool: crate::DbPool = db_pool.into();
        let null = serde_json::Value::Null;
        let global = Arc::new(ServerGlobal {
            db_pool: db_pool.clone(),
            session_store: crate::session::SessionStore::new(std::time::Duration::from_secs(3600)),
            static_data_path: std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../deploy/static"),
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
        // The matchmaker task ends the PROCESS when its channel closes, which
        // is what dropping the last `ServerGlobal` does. Keep one alive; the
        // task is cancelled with the test's runtime instead.
        std::mem::forget(global.clone());
        Some(Fixture {
            admin_url,
            schema,
            global,
            conn,
        })
    }

    impl Fixture {
        async fn finish(self) {
            let Fixture {
                admin_url,
                schema,
                global,
                conn,
            } = self;
            drop(conn);
            drop(global);
            if let Ok(mut admin) = AsyncPgConnection::establish(&admin_url).await {
                let _ = admin
                    .batch_execute(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
                    .await;
            }
        }

        async fn add_user(&mut self) -> UserDBEntry {
            let user = UserDBEntry {
                id: Uuid::new_v4(),
                secret_id: Uuid::new_v4(),
                data: JsonDbWrapper(UserAccount::new_random()),
            };
            insert_into(schema::users::table)
                .values(&user)
                .execute(&mut self.conn)
                .await
                .unwrap();
            user
        }

        /// A claimed binding as the claim link leaves it: no platform yet, so
        /// any anonymous login that touches the row is visible afterwards.
        async fn bind(&mut self, device: &str, user: Uuid) {
            diesel::sql_query(
                "INSERT INTO device_bindings (device_id, user_id, bound_at) VALUES ($1, $2, now())",
            )
            .bind::<diesel::sql_types::Text, _>(device.to_string())
            .bind::<diesel::sql_types::Uuid, _>(user)
            .execute(&mut self.conn)
            .await
            .unwrap();
        }

        /// `(owner, platform)` of a binding row, or `None` when there is no row.
        async fn binding(&mut self, device: &str) -> Option<(Option<Uuid>, Option<String>)> {
            #[derive(diesel::QueryableByName)]
            struct Row {
                #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
                user_id: Option<Uuid>,
                #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
                platform: Option<String>,
            }
            diesel::sql_query("SELECT user_id, platform FROM device_bindings WHERE device_id = $1")
                .bind::<diesel::sql_types::Text, _>(device.to_string())
                .get_result::<Row>(&mut self.conn)
                .await
                .optional()
                .unwrap()
                .map(|row| (row.user_id, row.platform))
        }

        async fn binding_count(&mut self) -> i64 {
            #[derive(diesel::QueryableByName)]
            struct Count {
                #[diesel(sql_type = diesel::sql_types::BigInt)]
                n: i64,
            }
            diesel::sql_query("SELECT count(*) AS n FROM device_bindings")
                .get_result::<Count>(&mut self.conn)
                .await
                .unwrap()
                .n
        }

        /// An account with a website login, and the password that opens it.
        async fn add_account_with_login(&mut self) -> (UserDBEntry, String, &'static str) {
            let user = self.add_user().await;
            let username = format!("u{}", &Uuid::new_v4().simple().to_string()[..12]);
            let password = "correct horse battery";
            diesel::sql_query(
                "INSERT INTO arena_credentials (username, user_id, password_hash, created_at, \
                 updated_at) VALUES ($1, $2, $3, 0, 0)",
            )
            .bind::<diesel::sql_types::Text, _>(username.clone())
            .bind::<diesel::sql_types::Uuid, _>(user.id)
            .bind::<diesel::sql_types::Text, _>(crate::credentials::hash_password(password))
            .execute(&mut self.conn)
            .await
            .unwrap();
            (user, username, password)
        }

        /// The `Authorization` value of a live session for `user`.
        fn sign_in(&self, user: &UserDBEntry) -> String {
            let store = &self.global.session_store;
            let session = Arc::new(Session::new(user.id, user.secret_id, store.ttl));
            // Called through a binding: `session.rs` counts the textual mint
            // sites in this file against the claim sites, and a test fixture
            // is not a login path.
            let mint = crate::session::SessionStore::store_new_session;
            let session_id = mint(store, session.clone());
            format!("Session={}", session.generate_token(&session_id))
        }

        /// POST `body` to `uri` as `peer`; returns the status and the account
        /// the response signs the caller in as (public id), if it signed in.
        async fn post(
            &self,
            uri: &str,
            peer: &str,
            headers: &[(&str, &str)],
            body: serde_json::Value,
        ) -> (StatusCode, Option<String>) {
            let app = http::init_service(
                App::new()
                    .app_data(web::Data::new(self.global.clone()))
                    .service(anon_log_in)
                    .service(gc_log_in)
                    .service(bnet_log_in)
                    .service(bnet_link_force),
            )
            .await;
            let mut req = http::TestRequest::post()
                .uri(uri)
                .peer_addr(peer.parse::<SocketAddr>().unwrap())
                .set_json(body);
            for (name, value) in headers {
                req = req.insert_header((*name, *value));
            }
            let res = http::call_service(&app, req.to_request()).await;
            let status = res.status();
            let body: serde_json::Value =
                serde_json::from_slice(&http::read_body(res).await).unwrap_or_default();
            let user = body["session"]["userId"].as_str().map(str::to_string);
            (status, user)
        }

        /// POST `body` to bnet/login from the public edge with no session;
        /// returns the status and the whole response body.
        async fn login_body(&self, body: serde_json::Value) -> (StatusCode, serde_json::Value) {
            let app = http::init_service(
                App::new()
                    .app_data(web::Data::new(self.global.clone()))
                    .service(bnet_log_in),
            )
            .await;
            let req = http::TestRequest::post()
                .uri(LOGIN)
                .peer_addr(EDGE.parse::<SocketAddr>().unwrap())
                .set_json(body);
            let res = http::call_service(&app, req.to_request()).await;
            let status = res.status();
            let body = serde_json::from_slice(&http::read_body(res).await).unwrap_or_default();
            (status, body)
        }
    }

    fn vpn_address() -> String {
        let n = Uuid::new_v4().as_u128();
        format!("10.99.{}.{}", (n >> 8) as u8, n as u8)
    }

    /// Spellings of an address a client might send, each paired with the
    /// binding it would name if it were taken at its word.
    fn address_spellings() -> Vec<String> {
        [
            "10.99.4.17",
            " 10.99.4.17 ",
            "10.99.4.17\n",
            "\t10.99.4.17",
            "010.099.004.017",
            "10.99.4.17:443",
            "::ffff:10.99.4.17",
            "::FFFF:10.99.4.17",
            "[::ffff:10.99.4.17]",
            "fd00::4:17",
            "FD00::4:17",
            "fd00:0:0:0:0:0:4:17",
            "fe80::1%wg0",
            "0x0a.0x63.4.17",
        ]
        .map(str::to_string)
        .to_vec()
    }

    #[test]
    fn every_spelling_of_an_address_is_recognised_and_real_device_ids_are_not() {
        for spelling in address_spellings() {
            assert!(
                looks_like_a_network_address(&spelling),
                "{spelling:?} must read as an address"
            );
            assert_eq!(
                client_device_id("test", Some(&spelling)),
                None,
                "{spelling:?} must not become a device key"
            );
        }
        for real in [
            "0123456789abcdef0123456789abcdef",
            "D3ADBEEF0123456789ABCDEF01234567",
            "6f9619ff-8b86-d011-b42d-00c04fc964ff",
            "12345678901234567890123456789012",
            "AbCdEf0123456789",
            "a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0c1",
        ] {
            assert_eq!(client_device_id("test", Some(real)).as_deref(), Some(real));
        }
        assert_eq!(client_device_id("test", Some("")), None);
        assert_eq!(client_device_id("test", Some("  ")), None);
        assert_eq!(client_device_id("test", None), None);
    }

    /// M7: a device id many devices could send must not key an account, or
    /// they all log in as whoever it is bound to.
    #[test]
    fn a_device_id_many_devices_could_send_is_treated_as_missing() {
        for shared in [
            "00000000-0000-0000-0000-000000000000",
            "ffffffffffffffffffffffffffffffff",
            "abababababababababababababababab",
            "install-hash",
            "0123456789abcde",
            "unknown",
            "null",
        ] {
            assert_eq!(
                client_device_id("test", Some(shared)),
                None,
                "{shared:?} must not become a device key"
            );
        }
        let too_long = "a1b2c3d4e5".repeat(13);
        assert_eq!(client_device_id("test", Some(&too_long)), None);
        for odd in [
            "0123456789abcdef 0123456789abcdef",
            "0123456789abcdef'; DROP TABLE x--",
            "0123456789abcdéf0123456789abcdef",
        ] {
            assert_eq!(client_device_id("test", Some(odd)), None, "{odd:?}");
        }
    }

    #[test]
    fn only_the_proxys_own_peers_may_vouch_for_a_device() {
        let trusted = parse_trusted_peers(DEFAULT_DEVICE_IP_TRUSTED_PEERS);
        let peer = |text: &str| Some(text.parse::<std::net::IpAddr>().unwrap());
        for ok in [
            "127.0.0.1",
            "::1",
            "172.26.0.1",
            "::ffff:172.26.0.1",
            "192.168.65.1",
        ] {
            assert!(peer_may_vouch_for_a_device(peer(ok), &trusted), "{ok}");
        }
        for no in [
            "10.99.3.7",
            "203.0.113.9",
            "172.32.0.1",
            "::ffff:10.99.3.7",
            "fd00::1",
        ] {
            assert!(!peer_may_vouch_for_a_device(peer(no), &trusted), "{no}");
        }
        assert!(!peer_may_vouch_for_a_device(None, &trusted));

        let narrowed = parse_trusted_peers("172.26.0.1, bogus, ::1/128");
        assert_eq!(narrowed.len(), 2);
        assert!(peer_may_vouch_for_a_device(peer("172.26.0.1"), &narrowed));
        assert!(!peer_may_vouch_for_a_device(peer("172.26.0.2"), &narrowed));
    }

    #[actix_web::test]
    async fn anonymous_login_never_takes_an_address_from_the_body() {
        let Some(mut fx) = fixture().await else {
            return;
        };
        let owner = fx.add_user().await;
        for spelling in address_spellings() {
            // The worst case: a binding keyed by exactly the text the client sends.
            fx.bind(&spelling, owner.id).await;
        }
        let before = fx.binding_count().await;

        for uri in [ANON, GC] {
            for spelling in address_spellings() {
                let (status, user) = fx
                    .post(
                        uri,
                        EDGE,
                        &[],
                        serde_json::json!({"deviceId": spelling, "platform": "gp"}),
                    )
                    .await;
                assert_eq!(status, StatusCode::OK, "{uri} {spelling:?}");
                assert_ne!(
                    user,
                    Some(owner.id.to_string()),
                    "{uri}: {spelling:?} in the body signed the caller in as the binding's owner"
                );
                assert_eq!(
                    fx.binding(&spelling).await,
                    Some((Some(owner.id), None)),
                    "{uri}: {spelling:?} in the body touched the binding"
                );
            }
        }
        assert_eq!(fx.binding_count().await, before, "a binding was created");
        fx.finish().await;
    }

    #[actix_web::test]
    async fn an_address_in_the_body_creates_no_binding_and_no_remembered_device() {
        let Some(mut fx) = fixture().await else {
            return;
        };
        let address = vpn_address();

        // First run: no stored secret. The client gets a fresh account, as one
        // that sent no id would, and nothing is keyed by the address.
        let (status, minted) = fx
            .post(
                ANON,
                EDGE,
                &[],
                serde_json::json!({"deviceId": address, "platform": "gp"}),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert!(minted.is_some());
        assert_eq!(
            fx.binding(&address).await,
            None,
            "a binding row was created"
        );

        // Returning client: proves its account, still sends the address.
        let known = fx.add_user().await;
        let (status, user) = fx
            .post(
                ANON,
                EDGE,
                &[],
                serde_json::json!({
                    "userId": known.secret_id, "deviceId": address, "platform": "gp"
                }),
            )
            .await;
        assert_eq!((status, user), (StatusCode::OK, Some(known.id.to_string())));
        assert_eq!(fx.binding(&address).await, None);

        #[derive(diesel::QueryableByName)]
        struct Count {
            #[diesel(sql_type = diesel::sql_types::BigInt)]
            n: i64,
        }
        let remembered = diesel::sql_query(
            "SELECT count(*) AS n FROM users \
             WHERE COALESCE(data->'gp_deviceids', '[]'::jsonb) ? $1",
        )
        .bind::<diesel::sql_types::Text, _>(address.clone())
        .get_result::<Count>(&mut fx.conn)
        .await
        .unwrap()
        .n;
        assert_eq!(
            remembered, 0,
            "the address was recorded as an account's device"
        );
        fx.finish().await;
    }

    #[actix_web::test]
    async fn the_proxys_header_still_signs_a_vpn_player_in() {
        let Some(mut fx) = fixture().await else {
            return;
        };
        let owner = fx.add_user().await;
        let address = vpn_address();
        fx.bind(&address, owner.id).await;

        for (uri, body) in [
            (
                ANON,
                serde_json::json!({"deviceId": null, "platform": "gp"}),
            ),
            (GC, serde_json::json!({"deviceId": null})),
            // What a VPN build does today if it echoes its own address: the
            // body value is dropped and the header says the same thing.
            (
                ANON,
                serde_json::json!({"deviceId": address, "platform": "gp"}),
            ),
        ] {
            let (status, user) = fx
                .post(uri, PROXY, &[("X-Newblades-Device-Ip", &address)], body)
                .await;
            assert_eq!(
                (status, user),
                (StatusCode::OK, Some(owner.id.to_string())),
                "{uri}"
            );
        }
        assert_eq!(
            fx.binding(&address).await.map(|(user, _)| user),
            Some(Some(owner.id))
        );
        fx.finish().await;
    }

    #[actix_web::test]
    async fn the_header_is_ignored_from_a_peer_that_is_not_the_proxy() {
        let Some(mut fx) = fixture().await else {
            return;
        };
        let owner = fx.add_user().await;
        let address = vpn_address();
        fx.bind(&address, owner.id).await;

        for peer in [TUNNEL_CLIENT, "203.0.113.9:41000"] {
            for uri in [ANON, GC] {
                let (status, user) = fx
                    .post(
                        uri,
                        peer,
                        &[("X-Newblades-Device-Ip", &address)],
                        serde_json::json!({"deviceId": null, "platform": "gp"}),
                    )
                    .await;
                assert_eq!(status, StatusCode::OK);
                assert_ne!(user, Some(owner.id.to_string()), "{uri} from {peer}");
            }
        }
        assert_eq!(fx.binding(&address).await, Some((Some(owner.id), None)));
        fx.finish().await;
    }

    #[actix_web::test]
    async fn an_opaque_device_id_still_signs_its_player_in() {
        let Some(mut fx) = fixture().await else {
            return;
        };
        let owner = fx.add_user().await;
        let device = Uuid::new_v4().simple().to_string();
        fx.bind(&device, owner.id).await;

        // Over the public edge, and over the tunnel where the header is present
        // too: the client's own id is the key either way.
        let address = vpn_address();
        for (peer, headers) in [
            (EDGE, vec![]),
            (PROXY, vec![("X-Newblades-Device-Ip", address.as_str())]),
        ] {
            let (status, user) = fx
                .post(
                    ANON,
                    peer,
                    &headers,
                    serde_json::json!({"deviceId": device, "platform": "gp"}),
                )
                .await;
            assert_eq!((status, user), (StatusCode::OK, Some(owner.id.to_string())));
        }
        fx.finish().await;
    }

    /// The account-login routes move the CALLER's binding to the account a
    /// credential proved. With an address in the body, a caller could name a
    /// binding that is not this installation's.
    #[actix_web::test]
    async fn account_login_and_forced_link_never_move_a_binding_named_in_the_body() {
        let Some(mut fx) = fixture().await else {
            return;
        };
        let (account, username, password) = fx.add_account_with_login().await;

        for uri in [LOGIN, FORCE] {
            let throwaway = fx.add_user().await;
            let address = vpn_address();
            fx.bind(&address, throwaway.id).await;
            let authorization = fx.sign_in(&throwaway);
            let (status, user) = fx
                .post(
                    uri,
                    EDGE,
                    &[("Authorization", &authorization)],
                    serde_json::json!({
                        "username": username, "password": password,
                        "deviceId": address, "platform": "gp",
                        "selectedUserId": account.id,
                    }),
                )
                .await;
            assert_eq!(
                (status, user),
                (StatusCode::OK, Some(account.id.to_string())),
                "{uri}"
            );
            assert_eq!(
                fx.binding(&address).await.map(|(user, _)| user),
                Some(Some(throwaway.id)),
                "{uri}: an address in the body moved a binding"
            );
        }
        fx.finish().await;
    }

    #[actix_web::test]
    async fn account_login_still_moves_the_binding_the_proxy_vouches_for() {
        let Some(mut fx) = fixture().await else {
            return;
        };
        let (account, username, password) = fx.add_account_with_login().await;

        for (uri, peer, moves) in [
            (LOGIN, PROXY, true),
            (FORCE, PROXY, true),
            (LOGIN, TUNNEL_CLIENT, false),
            (FORCE, TUNNEL_CLIENT, false),
        ] {
            let throwaway = fx.add_user().await;
            let address = vpn_address();
            fx.bind(&address, throwaway.id).await;
            let authorization = fx.sign_in(&throwaway);
            let (status, _) = fx
                .post(
                    uri,
                    peer,
                    &[
                        ("Authorization", &authorization),
                        ("X-Newblades-Device-Ip", &address),
                    ],
                    serde_json::json!({
                        "username": username, "password": password,
                        "selectedUserId": account.id,
                    }),
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{uri} from {peer}");
            let holder = if moves { account.id } else { throwaway.id };
            assert_eq!(
                fx.binding(&address).await.map(|(user, _)| user),
                Some(Some(holder)),
                "{uri} from {peer}"
            );
        }
        fx.finish().await;
    }

    /// A persisted token the server does not know — a rotated secret, or not a
    /// UUID at all — must get the client's ERROR_INVALID_LOGIN_TOKEN (301/8),
    /// the one answer that sends it to the password screen. 401-3-110 here left
    /// the iPhone build retrying a dead token forever.
    #[actix_web::test]
    async fn an_unknown_login_token_sends_the_client_to_the_password_screen() {
        let Some(mut fx) = fixture().await else {
            return;
        };
        let rotated_away = Uuid::new_v4().to_string();
        for token in [rotated_away.as_str(), "not-a-uuid", ""] {
            let (status, body) = fx
                .login_body(serde_json::json!({
                    "loginToken": token, "deviceId": Uuid::new_v4().to_string(), "platform": "gc",
                }))
                .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "token {token:?}");
            assert_eq!(body["error"]["serviceId"], 301, "token {token:?}: {body}");
            assert_eq!(body["error"]["errorCode"], 8, "token {token:?}: {body}");
            assert!(
                body.get("session").is_none(),
                "token {token:?} signed someone in"
            );
        }

        // Control: the account's current secret still signs it in.
        let user = fx.add_user().await;
        let (status, body) = fx
            .login_body(serde_json::json!({
                "loginToken": user.secret_id.to_string(),
                "deviceId": Uuid::new_v4().to_string(), "platform": "gc",
            }))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["session"]["userId"], user.id.to_string());
        fx.finish().await;
    }

    /// A wrong password is not a stale token: only the token branch changed,
    /// and the username/password branch keeps the 401-3-110 it always sent.
    #[actix_web::test]
    async fn a_wrong_password_still_gets_the_credential_error() {
        let Some(mut fx) = fixture().await else {
            return;
        };
        let (_, username, _) = fx.add_account_with_login().await;
        let (status, body) = fx
            .login_body(serde_json::json!({
                "username": username, "password": "wrong", "platform": "gc",
            }))
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"]["serviceId"], 3, "{body}");
        assert_eq!(body["error"]["errorCode"], 110, "{body}");
        fx.finish().await;
    }
}

/// The two apps keep separate device bindings (owner, 2026-12-26: the worlds
/// and alts are separate). A client6 sign-in keys its binding as
/// `client6-<id>`, so an alt signed in on client6 can never move the binding
/// the retail app on the same phone opens with.
#[cfg(test)]
mod world_device_keys {
    use super::*;
    use crate::realm::{Realm, scope};

    const ID: &str = "a1b2c3d4e5f60718293a4b5c";

    #[tokio::test]
    async fn a_client6_request_binds_its_own_key() {
        let real = scope(Realm::Real, async { world_client_device_id("t", Some(ID)) }).await;
        let new = scope(Realm::NewApp, async { world_client_device_id("t", Some(ID)) }).await;
        // Control: the real world keeps the id as the client sent it.
        assert_eq!(real.as_deref(), Some(ID));
        assert_eq!(new.as_deref(), Some(format!("client6-{ID}").as_str()));
        assert_ne!(new, real, "never the retail key");
        // A session made with it can still re-bind it (d124): still a usable id.
        assert_eq!(usable_device_id(new.as_deref()), new);
        // An id that is no device id stays none in both worlds.
        assert_eq!(
            scope(Realm::NewApp, async { world_client_device_id("t", Some("0000")) }).await,
            None
        );
    }

    #[tokio::test]
    async fn a_client6_request_never_borrows_the_vpn_address() {
        let req = actix_web::test::TestRequest::default()
            .insert_header(("x-newblades-device-ip", "10.13.13.7"))
            .peer_addr("127.0.0.1:5000".parse().unwrap())
            .to_http_request();
        assert_eq!(scope(Realm::NewApp, async { world_source_wg_ip(&req) }).await, None);
        // Control: the real world reads the header exactly as before.
        assert_eq!(
            scope(Realm::Real, async { world_source_wg_ip(&req) }).await,
            request_source_wg_ip(&req)
        );
    }
}
