use actix_web::{FromRequest, get, http::StatusCode, web};
use log::error;
use serde::Serialize;
use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::{Mutex, mpsc::UnboundedSender},
    time::Instant,
};
use uuid::Uuid;

use crate::{BladeApiError, DbPool, ServerGlobal, arena::MatchmakingMessage};

pub struct Session {
    pub user_id: Uuid,
    pub secret_user_id: Uuid,
    pub extra_secret: Uuid, // a UUIDv4 just for added randomness
    pub expire_unix_timestamp: u64,
    /// When the player last actually signed in (anon/BNet login or a link), as
    /// unix seconds. A token refresh copies it instead of resetting it, so a chain
    /// of refreshes cannot outlive [`MAX_SESSION_AGE`] (security review M7).
    pub authenticated_at_unix: u64,
    // incremented each (connected) request by the middleware
    pub request_count: AtomicU64,
    /// Unix seconds of the last request made with this session, stamped by the same
    /// middleware. Read by the supporter agents' "is the game open?" check
    /// ([`SessionStore::user_activity`]): they refuse to change a character while
    /// its game may be holding an older copy of the inventory in memory.
    pub last_request_unix: AtomicU64,
    pub matchmaking_ws: Mutex<Option<UnboundedSender<MatchmakingMessage>>>,
    /// The latest `gear_rating` the client's analytics reported per character (#360) —
    /// its Effective Player Level, the number it scores Abyss kills against. Kept on the
    /// session, not the character, so only the logged-in player can set their own, and
    /// never persisted: the client re-reports it in every analytics batch.
    pub client_gear_ratings: std::sync::Mutex<HashMap<Uuid, u32>>,
    /// What the matchmaker needs to know about this client's rms feed beyond the live
    /// sender: when it last lost one, and the `MatchmakingSucceeded` it may not have
    /// read yet. See [`RmsFeedState`] (#375).
    pub rms_feed: std::sync::Mutex<RmsFeedState>,
    /// The device key this session was established FROM: the identity
    /// `auth/anon` resolved the client by (its `deviceId`, or the WireGuard peer
    /// address the edge stamped), or the one inherited from the session a
    /// password login was made under. `None` when the client presented nothing
    /// usable — such a session can never move a device binding.
    ///
    /// It is the only device a password sign-in may re-bind (d124): the server
    /// recorded it when the client proved it could sign in with it, so a later
    /// request cannot name some other device in its body.
    pub device_id: Option<String>,
    /// A new-app (client6) session: seen with [`crate::realm::NEW_APP_HEADER`]
    /// at least once. Sticky for the life of the session and copied by a token
    /// refresh, so a request that omits the header still plays in the new world
    /// ([`crate::realm`]). Persisted in `sessions.realm` so a restart keeps it.
    pub new_app: std::sync::atomic::AtomicBool,
}

/// The rms WebSocket is not a stable pipe: the client reconnects it roughly once a
/// minute, after every app pause and after every network hiccup, and a socket that the
/// client has already abandoned can still accept frames for a while. A
/// `MatchmakingSucceeded` written into that gap is gone — it is the only frame that
/// carries the arena address, and the client never asks for it again — so its
/// opponent sits on "Connecting" until the server gives up on the match (#375: three
/// of the five no-show matches on prod paired a player whose socket had closed 5–11 s
/// earlier).
///
/// Two facts fix that:
/// - `lost_at` — when the feed last went away. A ticket whose feed is merely between
///   sockets is still a waiting player; only one that has stayed away past the
///   matchmaker's reconnect grace has really left.
/// - `pending` — the last `MatchmakingSucceeded` sent to this client, replayed on the
///   next socket (and on a repeated `matches/create`) for as long as its match is
///   still waiting for this player.
#[derive(Default)]
pub struct RmsFeedState {
    pub lost_at: Option<std::time::Instant>,
    pub pending: Option<PendingMatch>,
}

/// A `MatchmakingSucceeded` the client may not have read.
#[derive(Clone, Debug)]
pub struct PendingMatch {
    pub ticket_id: Uuid,
    pub game_session_id: Uuid,
    pub message: MatchmakingMessage,
    pub sent_at: std::time::Instant,
    /// The socket this message was last written to. A socket never gets the same
    /// `Succeeded` twice — a client that read it is already connecting (#375 review).
    pub sent_on: Option<UnboundedSender<MatchmakingMessage>>,
}

/// How long one sign-in may be stretched by token refreshes (security review M7).
///
/// Before this a refresh minted a fresh 24 h session from any live one, so a
/// token taken once could be refreshed forever. Past this age a refresh gets
/// retail's 401/201 and the client goes back through its ordinary sign-in
/// (device id or stored `loginToken`), which re-checks that the account still
/// accepts it. A token issued just before the limit still lives its normal TTL,
/// so the hard ceiling is this plus one TTL.
pub const MAX_SESSION_AGE: Duration = Duration::from_secs(30 * 24 * 3600);

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl Session {
    pub fn new(user_id: Uuid, secret_user_id: Uuid, ttl: Duration) -> Self {
        Self {
            authenticated_at_unix: now_unix_secs(),
            user_id,
            secret_user_id,
            expire_unix_timestamp: match SystemTime::now().duration_since(UNIX_EPOCH) {
                Ok(duration) => (duration + ttl - ttl / 10).as_secs(),
                Err(e) => {
                    error!(
                        "Oh no! In Session, it seems we are before the unix timestamp! Defaulting to ttl to 0. Error is {:?}",
                        e
                    );
                    (ttl - ttl / 10).as_secs()
                }
            },
            extra_secret: Uuid::new_v4(),
            request_count: AtomicU64::new(1),
            last_request_unix: AtomicU64::new(now_unix_secs()),
            matchmaking_ws: Mutex::new(None),
            client_gear_ratings: Default::default(),
            rms_feed: Default::default(),
            device_id: None,
            new_app: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// The session a token refresh may hand out: same account, new bearer, a full
    /// TTL, and the ORIGINAL sign-in time. `None` once the sign-in is older than
    /// [`MAX_SESSION_AGE`].
    pub fn refreshed(&self, ttl: Duration) -> Option<Session> {
        self.refreshed_at(ttl, now_unix_secs())
    }

    fn refreshed_at(&self, ttl: Duration, now_unix: u64) -> Option<Session> {
        if now_unix.saturating_sub(self.authenticated_at_unix) >= MAX_SESSION_AGE.as_secs() {
            return None;
        }
        let mut next = Session::new(self.user_id, self.secret_user_id, ttl);
        next.authenticated_at_unix = self.authenticated_at_unix;
        next.device_id = self.device_id.clone();
        next.new_app = std::sync::atomic::AtomicBool::new(self.is_new_app());
        Some(next)
    }

    /// Mark this session as a new-app session. Returns true the first time, so
    /// the caller persists the mark once.
    pub fn mark_new_app(&self) -> bool {
        !self.new_app.swap(true, std::sync::atomic::Ordering::AcqRel)
    }

    pub fn is_new_app(&self) -> bool {
        self.new_app.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Record the device key this session was established from. See
    /// [`Session::device_id`].
    pub fn with_device_id(mut self, device_id: Option<String>) -> Self {
        self.device_id = device_id;
        self
    }

    /// Remember the gear rating the client reported for `character_id`.
    pub fn record_gear_rating(&self, character_id: Uuid, gear_rating: u32) {
        if let Ok(mut ratings) = self.client_gear_ratings.lock() {
            ratings.insert(character_id, gear_rating);
        }
    }

    /// The gear rating the client last reported for `character_id`, if any.
    pub fn gear_rating(&self, character_id: Uuid) -> Option<u32> {
        self.client_gear_ratings
            .lock()
            .ok()?
            .get(&character_id)
            .copied()
    }

    pub fn generate_token(&self, session_id: &Uuid) -> String {
        format!("{}|{}", session_id, self.extra_secret)
    }

    /// Last REST request index accepted for this session. The middleware increments
    /// before handling a request, matching the `/public/sync` response semantics.
    /// Stamp a request made with this session (see [`Self::last_request_unix`]).
    pub fn note_request(&self) {
        self.last_request_unix
            .store(now_unix_secs(), Ordering::Relaxed);
    }

    pub fn current_request_index(&self) -> u64 {
        self.request_count.load(Ordering::Relaxed).saturating_sub(1)
    }

    /// Claim the matchmaking-feed slot for a freshly opened rms WebSocket.
    ///
    /// Last writer wins: the client reconnects this socket constantly, and the
    /// newest one is always the live one.
    pub async fn set_matchmaking_ws(&self, tx: UnboundedSender<MatchmakingMessage>) {
        *self.matchmaking_ws.lock().await = Some(tx);
        if let Ok(mut feed) = self.rms_feed.lock() {
            feed.lost_at = None;
        }
    }

    /// Release the slot on socket teardown, but ONLY if it still holds `tx`.
    /// Returns whether it was cleared.
    ///
    /// A blind `= None` here is a real bug, not a tidiness question. A reconnect
    /// registers the new sender BEFORE the old socket notices it is dead, so the
    /// dying socket's teardown would wipe the live socket's sender. Since
    /// `create_match` refuses to queue (409-4-1) whenever this slot is empty, that
    /// left matchmaking permanently broken while the WebSocket kept exchanging
    /// ping/pong normally — invisible until you correlate the 101 upgrades against
    /// the 409s.
    pub async fn clear_matchmaking_ws_if_owner(
        &self,
        tx: &UnboundedSender<MatchmakingMessage>,
    ) -> bool {
        let mut slot = self.matchmaking_ws.lock().await;
        let is_owner = slot.as_ref().is_some_and(|cur| cur.same_channel(tx));
        if is_owner {
            *slot = None;
            if let Ok(mut feed) = self.rms_feed.lock() {
                feed.lost_at = Some(std::time::Instant::now());
            }
        }
        is_owner
    }

    /// How long this client has had no usable rms feed: `None` while a live socket is
    /// registered, the time since it was lost otherwise. A client that has never opened
    /// one reads as `Duration::MAX` — it cannot be reached at all.
    ///
    /// A registered sender whose socket task has already exited (closed, not yet
    /// cleared) counts as lost just now: it is between sockets, not gone.
    pub async fn rms_down_for(&self, now: std::time::Instant) -> Option<Duration> {
        let live = self
            .matchmaking_ws
            .lock()
            .await
            .as_ref()
            .is_some_and(|tx| !tx.is_closed());
        if live {
            return None;
        }
        let lost_at = self.rms_feed.lock().ok().and_then(|feed| feed.lost_at);
        Some(match lost_at {
            Some(at) => now.saturating_duration_since(at),
            None if self.matchmaking_ws.lock().await.is_some() => Duration::ZERO,
            None => Duration::MAX,
        })
    }

    /// Remember a `MatchmakingSucceeded` for replay, as written to `sent_on`.
    /// Anything else is ignored.
    fn remember_pending_match(
        &self,
        message: &MatchmakingMessage,
        sent_on: Option<UnboundedSender<MatchmakingMessage>>,
    ) {
        if let MatchmakingMessage::Succeeded {
            ticket_id,
            game_session_id,
            ..
        } = message
        {
            if let Ok(mut feed) = self.rms_feed.lock() {
                feed.pending = Some(PendingMatch {
                    ticket_id: *ticket_id,
                    game_session_id: *game_session_id,
                    message: message.clone(),
                    sent_at: std::time::Instant::now(),
                    sent_on,
                });
            }
        }
    }

    /// Send a matchmaking message to the CURRENT rms socket; a `Succeeded` is also
    /// remembered for replay. `Err(())` when there is no live socket right now.
    ///
    /// Remember-and-send happens under the `matchmaking_ws` lock, the same lock
    /// [`replay_pending_match`](Self::replay_pending_match) registers a new socket
    /// under, so the two serialize: either this writes to the old socket and the new
    /// one replays, or the new socket is registered first and this writes to it and
    /// nothing replays. Never both onto one socket, never neither. (A repeated
    /// `matches/create` re-sends on purpose: [`resend_pending_match`](Self::resend_pending_match).)
    pub async fn send_matchmaking(&self, message: MatchmakingMessage) -> Result<(), ()> {
        let slot = self.matchmaking_ws.lock().await;
        let tx = slot.clone();
        self.remember_pending_match(&message, tx.clone());
        match tx {
            Some(tx) => tx.send(message).map_err(|_| ()),
            None => Err(()),
        }
    }

    /// Replay the remembered `Succeeded` onto a socket that has not had it yet.
    ///
    /// `new_socket`: register this sender as the live socket first (a freshly opened
    /// rms socket) — or `None` to target the socket already registered. `still_wanted`
    /// decides whether the match still needs this player; an unwanted one is
    /// forgotten. Returns whether a frame was sent.
    pub async fn replay_pending_match(
        &self,
        new_socket: Option<UnboundedSender<MatchmakingMessage>>,
        still_wanted: impl FnOnce(&PendingMatch) -> bool,
    ) -> bool {
        self.replay_pending_match_inner(new_socket, false, still_wanted)
            .await
    }

    /// Re-send the remembered `Succeeded` to the socket registered now, EVEN IF that
    /// socket already had it — for a repeated `matches/create`, which is the client
    /// saying it never acted on the frame (board item 38: a client that re-creates on
    /// the same socket was left with a bare QUEUED and never dialled ENet; the match
    /// died at `CONNECT_DEADLINE` with DisconnectReason 6).
    ///
    /// Safe for the client: `PvpClient.ProcessMatchmakingEvent` ignores a frame whose
    /// ticketId is not its current ticket, and acts on a `Succeeded` only in
    /// `PvpState.FindingMatch` / `FindMatchCancelled`; the first one it handles calls
    /// `Connect`, which fires `PvpStateTrigger.Connecting`, so a second copy that lands
    /// after the first was handled is dropped. `still_wanted` gates it the same way as
    /// a replay. Returns whether a frame was sent.
    pub async fn resend_pending_match(
        &self,
        still_wanted: impl FnOnce(&PendingMatch) -> bool,
    ) -> bool {
        self.replay_pending_match_inner(None, true, still_wanted)
            .await
    }

    async fn replay_pending_match_inner(
        &self,
        new_socket: Option<UnboundedSender<MatchmakingMessage>>,
        force: bool,
        still_wanted: impl FnOnce(&PendingMatch) -> bool,
    ) -> bool {
        let mut slot = self.matchmaking_ws.lock().await;
        if let Some(tx) = new_socket {
            *slot = Some(tx);
            if let Ok(mut feed) = self.rms_feed.lock() {
                feed.lost_at = None;
            }
        }
        let Some(target) = slot.clone() else {
            return false;
        };
        let Ok(mut feed) = self.rms_feed.lock() else {
            return false;
        };
        let Some(pending) = feed.pending.as_mut() else {
            return false;
        };
        if !force
            && pending
                .sent_on
                .as_ref()
                .is_some_and(|sent| sent.same_channel(&target))
        {
            return false;
        }
        if !still_wanted(pending) {
            feed.pending = None;
            return false;
        }
        pending.sent_on = Some(target.clone());
        target.send(pending.message.clone()).is_ok()
    }

    /// The remembered `MatchmakingSucceeded`, if any.
    pub fn pending_match(&self) -> Option<PendingMatch> {
        self.rms_feed
            .lock()
            .ok()
            .and_then(|feed| feed.pending.clone())
    }

    /// Forget the remembered match — all of it with `None`, or only if it belongs to
    /// `ticket_id`.
    pub fn clear_pending_match(&self, ticket_id: Option<Uuid>) {
        if let Ok(mut feed) = self.rms_feed.lock() {
            if ticket_id.is_none_or(|t| feed.pending.as_ref().is_some_and(|p| p.ticket_id == t)) {
                feed.pending = None;
            }
        }
    }

    /// Whether a matchmaking feed is currently registered (what `create_match`
    /// gates on).
    pub async fn has_matchmaking_ws(&self) -> bool {
        self.matchmaking_ws.lock().await.is_some()
    }
}

#[cfg(test)]
mod session_age_tests {
    use super::{MAX_SESSION_AGE, Session};
    use std::time::Duration;
    use uuid::Uuid;

    const DAY: u64 = 24 * 3600;

    /// M7: a chain of daily refreshes may not outlive the sign-in it came from.
    #[test]
    fn daily_refreshes_stop_at_the_maximum_age() {
        let ttl = Duration::from_secs(DAY);
        let first = Session::new(Uuid::new_v4(), Uuid::new_v4(), ttl);
        let signed_in = first.authenticated_at_unix;
        let mut current = first;
        let mut refreshes = 0;
        while let Some(next) = current.refreshed_at(ttl, signed_in + (refreshes + 1) * DAY) {
            assert_eq!(next.authenticated_at_unix, signed_in);
            current = next;
            refreshes += 1;
            assert!(refreshes < 1000, "refreshes never stopped");
        }
        assert_eq!(refreshes, MAX_SESSION_AGE.as_secs() / DAY - 1);
    }

    #[test]
    fn a_fresh_sign_in_starts_a_new_clock() {
        let ttl = Duration::from_secs(DAY);
        let mut old = Session::new(Uuid::new_v4(), Uuid::new_v4(), ttl);
        old.authenticated_at_unix = 0;
        assert!(old.refreshed(ttl).is_none());
        let fresh = Session::new(old.user_id, old.secret_user_id, ttl);
        assert!(fresh.refreshed(ttl).is_some());
    }

    /// The column must round-trip through the restart-survival table, or a
    /// restart would hand every session a fresh clock.
    #[test]
    fn the_sign_in_time_is_persisted_and_restored() {
        let src = include_str!("session.rs");
        let insert = src.find("INSERT INTO sessions").unwrap();
        assert!(src[insert..insert + 400].contains("authenticated_at"));
        let select = src.find("AS authenticated_at_secs").unwrap();
        assert!(src[select..select + 200].contains("FROM sessions"));
        let up =
            include_str!("../../migrations/2026-11-24-100000-0000_session_authenticated_at/up.sql");
        assert!(up.contains("ADD COLUMN IF NOT EXISTS authenticated_at"));
    }
}

#[cfg(test)]
mod matchmaking_slot_tests {
    use super::*;
    use crate::arena::MatchmakingMessage;
    use std::time::Duration as StdDuration;
    use tokio::sync::mpsc::unbounded_channel;

    fn session() -> Session {
        Session::new(Uuid::new_v4(), Uuid::new_v4(), StdDuration::from_secs(3600))
    }

    /// #375: the matchmaker must tell "between sockets" from "gone", so losing the
    /// slot records when, and a new socket clears it.
    #[tokio::test]
    async fn losing_the_socket_records_when() {
        let s = session();
        let now = std::time::Instant::now();
        assert_eq!(
            s.rms_down_for(now).await,
            Some(StdDuration::MAX),
            "never connected"
        );

        let (a, _ra) = unbounded_channel();
        s.set_matchmaking_ws(a.clone()).await;
        assert_eq!(
            s.rms_down_for(std::time::Instant::now()).await,
            None,
            "live"
        );

        assert!(s.clear_matchmaking_ws_if_owner(&a).await);
        let down = s
            .rms_down_for(std::time::Instant::now())
            .await
            .expect("down after the socket closed");
        assert!(
            down < StdDuration::from_secs(1),
            "lost just now, not never-connected"
        );

        let (b, _rb) = unbounded_channel();
        s.set_matchmaking_ws(b).await;
        assert_eq!(s.rms_down_for(std::time::Instant::now()).await, None);
        assert!(s.rms_feed.lock().unwrap().lost_at.is_none());
    }

    /// A registered sender whose socket task already exited is between sockets.
    #[tokio::test]
    async fn a_closed_but_registered_sender_reads_as_just_lost() {
        let s = session();
        let (a, ra) = unbounded_channel();
        s.set_matchmaking_ws(a).await;
        drop(ra);
        assert_eq!(
            s.rms_down_for(std::time::Instant::now()).await,
            Some(StdDuration::ZERO)
        );
    }

    fn chan() -> UnboundedSender<MatchmakingMessage> {
        unbounded_channel::<MatchmakingMessage>().0
    }

    /// THE REGRESSION. Reproduces the production sequence of 2026-07-30: socket A
    /// opens, a match is queued fine, the client reconnects as socket B, then A's
    /// teardown fires. Before the fix that teardown emptied the slot and every
    /// later matches/create answered 409-4-1.
    #[tokio::test]
    async fn reconnect_then_old_socket_teardown_keeps_the_live_feed() {
        let s = session();
        let a = chan();
        let b = chan();

        s.set_matchmaking_ws(a.clone()).await;
        assert!(s.has_matchmaking_ws().await, "socket A should be queueable");

        // Client reconnects; B takes over the slot.
        s.set_matchmaking_ws(b.clone()).await;

        // A finally notices it is dead and tears down — it must NOT clear B.
        let cleared = s.clear_matchmaking_ws_if_owner(&a).await;
        assert!(!cleared, "A must not clear a slot it no longer owns");
        assert!(
            s.has_matchmaking_ws().await,
            "the live socket B must still be able to queue a match (409-4-1 bug)"
        );
    }

    #[tokio::test]
    async fn the_owning_socket_does_clear_its_own_slot() {
        let s = session();
        let a = chan();
        s.set_matchmaking_ws(a.clone()).await;

        assert!(s.clear_matchmaking_ws_if_owner(&a).await);
        assert!(
            !s.has_matchmaking_ws().await,
            "a genuine disconnect must leave no feed, so create_match correctly refuses"
        );
    }

    #[tokio::test]
    async fn clearing_an_empty_slot_is_a_no_op() {
        let s = session();
        assert!(!s.clear_matchmaking_ws_if_owner(&chan()).await);
        assert!(!s.has_matchmaking_ws().await);
    }

    /// Clones of one socket's sender share a channel, so either must be able to
    /// release it — `same_channel` compares the channel, not the handle.
    #[tokio::test]
    async fn a_clone_of_the_owner_still_counts_as_the_owner() {
        let s = session();
        let a = chan();
        s.set_matchmaking_ws(a.clone()).await;
        assert!(s.clear_matchmaking_ws_if_owner(&a.clone()).await);
    }

    /// Out-of-order teardown: several stale sockets closing in any order must
    /// never disturb the newest registration.
    #[tokio::test]
    async fn many_stale_teardowns_cannot_starve_the_newest_socket() {
        let s = session();
        let stale: Vec<_> = (0..5).map(|_| chan()).collect();
        for tx in &stale {
            s.set_matchmaking_ws(tx.clone()).await;
        }
        let live = chan();
        s.set_matchmaking_ws(live.clone()).await;

        for tx in stale.iter().rev() {
            assert!(!s.clear_matchmaking_ws_if_owner(tx).await);
        }
        assert!(s.has_matchmaking_ws().await, "newest socket must survive");
        assert!(s.clear_matchmaking_ws_if_owner(&live).await);
    }
}

//TODO: FromRequest for this SessionLookupUp
pub struct SessionLookedUp {
    #[allow(unused)]
    pub session_id: Uuid,
    pub session: Arc<Session>,
}

// Read the session from the Authorization header
pub struct SessionLookedUpMaybe(Option<SessionLookedUp>);

impl SessionLookedUpMaybe {
    pub fn get_session_or_error(&self) -> Result<&SessionLookedUp, BladeApiError> {
        self.0
            .as_ref()
            .ok_or_else(|| BladeApiError::new(StatusCode::UNAUTHORIZED, 3, 43))
    }
}

impl FromRequest for SessionLookedUpMaybe {
    type Error = actix_web::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self, Self::Error>>>>;

    //TODO: use BladeApiError instead
    fn from_request(
        req: &actix_web::HttpRequest,
        _payload: &mut actix_web::dev::Payload,
    ) -> Self::Future {
        // Clone the cheap handles out BEFORE the async move (can't hold &req across .await).
        let authorization = req.headers().get("Authorization").cloned().or_else(|| {
            // A browser WebSocket (the rms matchmaking socket) can't set Authorization; with the
            // WebSocket arena transport on, it may carry the token as an `nb-auth.<hex>`
            // subprotocol instead (WP17). Only on upgrades, and never while the flag is off.
            let upgrade = req
                .headers()
                .get("Upgrade")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
            if !upgrade || crate::arena::ws_transport::production_bridge().is_none() {
                return None;
            }
            crate::arena::ws_transport::authorization_of(req)
                .and_then(|v| actix_web::http::header::HeaderValue::from_str(&v).ok())
        });
        let global = req
            .app_data::<web::Data<Arc<ServerGlobal>>>()
            .expect("server global not in app_data (for extracting a Session)")
            .clone();

        Box::pin(async move {
            let Some(authorization) = authorization else {
                return Ok(SessionLookedUpMaybe(None));
            };
            let authorization = match authorization.to_str() {
                Ok(token) => token,
                Err(_) => {
                    return Err(actix_web::error::ErrorBadRequest(
                        "Authorization header can’t be parsed as str",
                    ));
                }
            };

            lookup_authorization(&global, authorization).await
        })
    }
}

/// Resolve an `Authorization` value (`…=<session_id>|<extra_secret>`) to its session.
///
/// Shared by the [`SessionLookedUpMaybe`] extractor and by routes whose client cannot
/// set an `Authorization` header — a browser WebSocket carries the same token in its
/// subprotocol list instead (`arena::ws_transport`).
pub async fn lookup_authorization(
    global: &Arc<ServerGlobal>,
    authorization: &str,
) -> Result<SessionLookedUpMaybe, actix_web::Error> {
    // A Blades session token is `…=<session_id>|<extra_secret>`. A header
    // that isn't that shape — notably `Authorization: Bearer <token>` used
    // by our out-of-band tooling routes (admin import, arena debug-inject)
    // — is simply "no session": let it through as `None` so the route's own
    // token check runs, instead of 400-ing every Bearer request in the
    // global session middleware (which pre-empted those handlers entirely).
    let token = match authorization.split('=').nth(1) {
        Some(token) => token,
        None => return Ok(SessionLookedUpMaybe(None)),
    };

    let mut token_splitted = token.split('|');
    let (session_id, extra_secret) = if let Some(session_id) = token_splitted.next()
        && let Some(extra_secret) = token_splitted.next()
    {
        let session_id = match Uuid::parse_str(session_id) {
            Ok(v) => v,
            Err(_err) => {
                return Err(actix_web::error::ErrorBadRequest(
                    "can’t parse session id part of the token",
                ));
            }
        };
        let extra_secret = match Uuid::parse_str(extra_secret) {
            Ok(v) => v,
            Err(_err) => {
                return Err(actix_web::error::ErrorBadRequest(
                    "can’t parse extra secret part of the token",
                ));
            }
        };
        (session_id, extra_secret)
    } else {
        return Err(actix_web::error::ErrorBadRequest(
            "Invalid token format (no |)",
        ));
    };

    // In-memory first; on a cold miss (e.g. just after a restart emptied the map)
    // fall back to the persisted `sessions` table and repopulate, so an
    // arena-server rebuild no longer logs everyone out.
    let session = match global.session_store.get(session_id) {
        Some(v) => v,
        None => match load_persisted_session(&global.db_pool, session_id).await {
            Some(s) => global
                .session_store
                .insert_existing(session_id, Arc::new(s)),
            None => return Ok(SessionLookedUpMaybe(None)),
        },
    };
    if session.extra_secret == extra_secret {
        Ok(SessionLookedUpMaybe(Some(SessionLookedUp {
            session_id,
            session,
        })))
    } else {
        Err(actix_web::error::ErrorUnauthorized(
            "Invalid token (extra secret mismatch)",
        ))
    }
}

/// See [`SessionStore::user_activity`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct UserActivity {
    pub last_request_unix: Option<u64>,
    pub rms_live: bool,
    pub rms_lost_secs_ago: Option<u64>,
}

pub struct SessionStore {
    //TODO: eventually migrate to a parallel ordered map. A mutex per request seems pretty bad for performance.
    map: std::sync::Mutex<BTreeMap<Uuid, Arc<Session>>>,
    /// TTL should be at least 1h30min, as that is the grace period used by session for its ttl returned to the client.
    pub ttl: Duration,
    time_base: Instant,
}

impl SessionStore {
    pub fn new(ttl: Duration) -> Self {
        Self {
            map: std::sync::Mutex::new(BTreeMap::default()),
            ttl,
            time_base: Instant::now(),
        }
    }

    /// While extremly unlikely, it might generate an already existing key. Another one should be requested in such case.
    /// The UUID encode time since self.time_base in its first 64 bytes (BE-encoded for sorting)
    fn get_uuid_for_instant(&self, future_instant: &Instant) -> Uuid {
        let t = future_instant
            .duration_since(self.time_base)
            .as_secs()
            .to_be_bytes();
        let r: [u8; 8] = rand::random();
        let bytes = [
            t[0], t[1], t[2], t[3], t[4], t[5], t[6], t[7], r[0], r[1], r[2], r[3], r[4], r[5],
            r[6], r[7],
        ];
        Uuid::new_v8(bytes)
    }

    #[allow(unused)]
    pub fn extract_creation_instant(&self, uuid: Uuid) -> Option<Instant> {
        let bytes = uuid.as_bytes();
        let ts_bytes: [u8; 8] = bytes[0..8].try_into().ok()?;
        let secs = u64::from_be_bytes(ts_bytes);
        Some(self.time_base + Duration::from_secs(secs))
    }

    pub fn get(&self, session_id: Uuid) -> Option<Arc<Session>> {
        self.map.lock().unwrap().get(&session_id).cloned()
    }

    /// Insert a session under a KNOWN id (cold-path repopulation from the DB after a
    /// restart — see load_persisted_session). Idempotent: if a concurrent request
    /// already repopulated it, keep that Arc so request_count/matchmaking_ws stay coherent.
    pub fn insert_existing(&self, session_id: Uuid, session: Arc<Session>) -> Arc<Session> {
        self.map
            .lock()
            .unwrap()
            .entry(session_id)
            .or_insert(session)
            .clone()
    }

    /// Drop every OTHER live session belonging to this user.
    ///
    /// One device owns the account at a time. Owner's rule, 2026-09-23: "one
    /// device owns the sessions, and they cannot both be active … opening
    /// device 1 automatically loads from the beginning, but it does not need a
    /// login, or character transfer."
    ///
    /// That is exactly what dropping the session achieves and why nothing
    /// heavier is needed. The old device's next request presents a token this
    /// store no longer knows, gets a 401, and the client re-authenticates by
    /// itself — anonymous login resolves the claimed device straight back to
    /// the same account, so the player sees a reload, not a login screen and
    /// not a lost character.
    ///
    /// It also closes the self-match hole from the other side: two live
    /// sessions for one account are what let a player queue against themselves.
    ///
    /// Returns how many were evicted, for the log.
    #[cfg(test)]
    pub fn contains(&self, id: Uuid) -> bool {
        self.map.lock().unwrap().contains_key(&id)
    }

    /// What this server can tell about whether `user_id`'s game is open right now:
    /// the most recent request any of its sessions made, and whether one of them
    /// holds the rms socket the client keeps open while it runs (it reconnects it
    /// about once a minute and after every app pause). Empty right after a restart,
    /// until the client's next request.
    ///
    /// Only the sessions of the caller's world count while the new world is on
    /// ([`crate::realm::current_session_scope`]): a client6 game holds the NEW
    /// world's copy in memory, never the real character a web action changes.
    pub async fn user_activity(&self, user_id: Uuid) -> UserActivity {
        let scope = crate::realm::current_session_scope(crate::realm::current().is_new_app());
        let sessions: Vec<Arc<Session>> = self
            .map
            .lock()
            .unwrap()
            .values()
            .filter(|s| {
                s.user_id == user_id && crate::realm::session_in_scope(scope, s.is_new_app())
            })
            .cloned()
            .collect();
        let now = std::time::Instant::now();
        let mut out = UserActivity::default();
        for s in sessions {
            let last = s.last_request_unix.load(Ordering::Relaxed);
            out.last_request_unix = Some(out.last_request_unix.map_or(last, |v| v.max(last)));
            match s.rms_down_for(now).await {
                None => out.rms_live = true,
                Some(d) if d != Duration::MAX => {
                    let secs = d.as_secs();
                    out.rms_lost_secs_ago =
                        Some(out.rms_lost_secs_ago.map_or(secs, |v| v.min(secs)));
                }
                Some(_) => {}
            }
        }
        out
    }

    pub fn evict_other_sessions_for_user(&self, user_id: Uuid, keep: Uuid) -> Vec<Uuid> {
        self.evict_other_sessions_for_user_keeping(user_id, &[keep])
    }

    /// Drop every live session of `user_id`. See [`release_account_after_alt_switch`].
    pub fn evict_all_sessions_for_user(&self, user_id: Uuid) -> Vec<Uuid> {
        self.evict_other_sessions_for_user_keeping(user_id, &[])
    }

    /// Like [`Self::evict_other_sessions_for_user`], but spares every session in `keep`.
    pub fn evict_other_sessions_for_user_keeping(&self, user_id: Uuid, keep: &[Uuid]) -> Vec<Uuid> {
        self.evict_other_sessions_for_user_in(user_id, keep, None)
    }

    /// [`Self::evict_other_sessions_for_user_keeping`] limited to the sessions of
    /// one world (`scope`, [`crate::realm::session_scope`]); `None` = every world.
    pub fn evict_other_sessions_for_user_in(
        &self,
        user_id: Uuid,
        keep: &[Uuid],
        scope: Option<crate::realm::Realm>,
    ) -> Vec<Uuid> {
        let mut locked = self.map.lock().unwrap();
        let doomed: Vec<Uuid> = locked
            .iter()
            .filter(|(id, s)| {
                !keep.contains(id)
                    && s.user_id == user_id
                    && crate::realm::session_in_scope(scope, s.is_new_app())
            })
            .map(|(id, _)| *id)
            .collect();
        for id in &doomed {
            locked.remove(id);
        }
        doomed
    }

    /// The smallest id any session created in second `secs` can have: the
    /// time prefix followed by an all-zero random half. Comparing against it
    /// orders by the second alone.
    fn first_uuid_of_second(secs: u64) -> Uuid {
        let t = secs.to_be_bytes();
        Uuid::new_v8([
            t[0], t[1], t[2], t[3], t[4], t[5], t[6], t[7], 0, 0, 0, 0, 0, 0, 0, 0,
        ])
    }

    /// Ids below this are older than the TTL; `None` while the store itself is
    /// younger than the TTL, when nothing can be.
    ///
    /// It used to be `get_uuid_for_instant(now - ttl)`. That saturates to
    /// second 0 while the store is younger than the TTL and carries a RANDOM
    /// second half, so a session stored during the store's first second
    /// (also second 0) was compared on its random bytes and pruned the moment
    /// it was stored about half the time — the CI flake in
    /// `account_login_still_moves_the_binding_the_proxy_vouches_for`, and a
    /// real if narrow edge in the first second after a server restart.
    fn prune_threshold(&self, now: Instant) -> Option<Uuid> {
        let age = now
            .checked_sub(self.ttl)?
            .checked_duration_since(self.time_base)?;
        Some(Self::first_uuid_of_second(age.as_secs()))
    }

    pub fn store_new_session(&self, session: Arc<Session>) -> Uuid {
        let now_instant = Instant::now();
        let uuid_to_clear_before = self.prune_threshold(now_instant);

        let mut id = self.get_uuid_for_instant(&now_instant);
        {
            let mut locked = self.map.lock().unwrap();

            while locked.get(&id).is_some() {
                id = self.get_uuid_for_instant(&now_instant);
            }
            locked.insert(id.clone(), session);

            if let Some(threshold) = uuid_to_clear_before {
                while let Some((k, _v)) = locked.first_key_value()
                    && k < &threshold
                {
                    locked.pop_first();
                }
            }
        }
        return id;
    }
}

#[derive(diesel::QueryableByName)]
struct SessionRow {
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    user_id: Uuid,
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    secret_user_id: Uuid,
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    extra_secret: Uuid,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    expires_at_secs: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    authenticated_at_secs: i64,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    device_id: Option<String>,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    realm: Option<String>,
}

/// Reads `sessions.device_id` through `to_jsonb` rather than by column name, so
/// this query also runs against a `sessions` table that predates the column
/// (migration 2026-11-23). Naming the column would turn "migration not applied
/// yet" into "no persisted session loads", which logs every player out; this
/// way the worst case is a restored session that cannot move a device binding.
pub(crate) const LOAD_SESSION_SQL: &str = "SELECT s.user_id, s.secret_user_id, s.extra_secret,      CAST(EXTRACT(epoch FROM s.expires_at) AS BIGINT) AS expires_at_secs,      to_jsonb(s)->>'device_id' AS device_id,      to_jsonb(s)->>'realm' AS realm,      CAST(EXTRACT(epoch FROM s.authenticated_at) AS BIGINT) AS authenticated_at_secs      FROM sessions s WHERE s.session_id = $1 AND s.expires_at > now()";

/// Persist a freshly-created session so it survives an arena-server restart (the
/// `sessions` migration). Best-effort: a DB hiccup must NOT fail login — the session
/// still works in-memory this run; only cross-restart survival is lost.
pub async fn persist_session(db: &DbPool, session_id: Uuid, session: &Session) {
    // The new-app world: a session minted by a client6 request (the middleware
    // ran this handler in the new world) belongs to the new world from its first
    // moment, not from its first later request. Marked before anything can fail.
    let new_app = crate::realm::current().is_new_app();
    if new_app {
        session.mark_new_app();
    }
    persist_session_row(db, session_id, session).await;
    if new_app {
        persist_session_realm(db, session_id).await;
        // Copy the account into the new world at sign-in. Best-effort here: the
        // middleware runs the same (idempotent) copy before the session's next
        // request and refuses that request with 503 if it still fails, so a
        // failure now can never let a handler see a half world.
        if let Err(e) = crate::realm::ensure_world(db, session.user_id).await {
            log::error!(
                "new-app world: copy at sign-in for account {} failed (retried on the next request): {e}",
                session.user_id
            );
        }
    }
}

async fn persist_session_row(db: &DbPool, session_id: Uuid, session: &Session) {
    use diesel_async::RunQueryDsl; // scoped here so it doesn't shadow AtomicU64::load in `sync`
    let mut conn = match db.get().await {
        Ok(c) => c,
        Err(_) => {
            error!(
                "sessions: db pool unavailable (persist {})",
                crate::log_redact::opaque_tag(&session_id.to_string())
            );
            return;
        }
    };
    // The table is a restart-survival cache, not history. Production had 1,274
    // expired rows out of 1,296 because lookups filtered them but nothing ever
    // removed them. New-session creation is the natural bounded cleanup point.
    if let Err(e) = diesel::sql_query("DELETE FROM sessions WHERE expires_at <= now()")
        .execute(&mut conn)
        .await
    {
        error!("sessions: expired-row cleanup failed: {e}");
    }
    if let Err(e) = diesel::sql_query(
        "INSERT INTO sessions \
         (session_id, user_id, secret_user_id, extra_secret, expires_at, authenticated_at) \
         VALUES ($1, $2, $3, $4, to_timestamp($5), to_timestamp($6)) \
         ON CONFLICT (session_id) DO NOTHING",
    )
    .bind::<diesel::sql_types::Uuid, _>(session_id)
    .bind::<diesel::sql_types::Uuid, _>(session.user_id)
    .bind::<diesel::sql_types::Uuid, _>(session.secret_user_id)
    .bind::<diesel::sql_types::Uuid, _>(session.extra_secret)
    .bind::<diesel::sql_types::BigInt, _>(session.expire_unix_timestamp as i64)
    .bind::<diesel::sql_types::BigInt, _>(session.authenticated_at_unix as i64)
    .execute(&mut conn)
    .await
    {
        error!(
            "sessions: persist insert failed ({}): {e}",
            crate::log_redact::opaque_tag(&session_id.to_string())
        );
    }
    // A separate statement on purpose: folding the column into the INSERT above
    // would fail the whole insert on a database that has not had migration
    // 2026-11-23 applied, and then no session would survive a restart.
    if let Some(device_id) = session.device_id.as_deref()
        && let Err(e) =
            diesel::sql_query("UPDATE sessions SET device_id = $2 WHERE session_id = $1")
                .bind::<diesel::sql_types::Uuid, _>(session_id)
                .bind::<diesel::sql_types::Text, _>(device_id)
                .execute(&mut conn)
                .await
    {
        log::warn!(
            "sessions: could not record the device of session {}: {e}",
            crate::log_redact::opaque_tag(&session_id.to_string())
        );
    }
}

/// Reconstruct a session from the `sessions` table on a cold lookup (after a restart
/// emptied the in-memory map). Filters expired rows. request_count resets to 1;
/// matchmaking_ws is re-established when the client reconnects the rms WebSocket.
async fn load_persisted_session(db: &DbPool, session_id: Uuid) -> Option<Session> {
    use diesel_async::RunQueryDsl; // scoped (see persist_session)
    let mut conn = db.get().await.ok()?;
    let row: SessionRow = diesel::sql_query(LOAD_SESSION_SQL)
        .bind::<diesel::sql_types::Uuid, _>(session_id)
        .get_result(&mut conn)
        .await
        .ok()?;
    Some(Session {
        user_id: row.user_id,
        secret_user_id: row.secret_user_id,
        extra_secret: row.extra_secret,
        expire_unix_timestamp: row.expires_at_secs.max(0) as u64,
        authenticated_at_unix: row.authenticated_at_secs.max(0) as u64,
        request_count: AtomicU64::new(1),
        last_request_unix: AtomicU64::new(now_unix_secs()),
        matchmaking_ws: Mutex::new(None),
        client_gear_ratings: Default::default(),
        rms_feed: Default::default(),
        device_id: row.device_id.filter(|d| !d.is_empty()),
        new_app: std::sync::atomic::AtomicBool::new(row.realm.as_deref() == Some("new_app")),
    })
}

/// Remember in `sessions.realm` that this is a new-app session, so a restart
/// does not turn it back into a real-world one. Best-effort; a database
/// without the column (migration 2026-12-25 not applied) only loses the
/// restart survival, and client6 re-marks the session on its next request.
pub async fn persist_session_realm(db: &DbPool, session_id: Uuid) {
    use diesel_async::RunQueryDsl;
    let Ok(mut conn) = db.get_in(crate::realm::Realm::Real).await else {
        return;
    };
    if let Err(e) = diesel::sql_query("UPDATE sessions SET realm = 'new_app' WHERE session_id = $1")
        .bind::<diesel::sql_types::Uuid, _>(session_id)
        .execute(&mut conn)
        .await
    {
        log::warn!("sessions: could not record the new-app realm: {e}");
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SyncResponse {
    request_index: u64,
}

#[get("/blades.bgs.services/api/game/v1/public/sync")]
async fn sync(session: SessionLookedUpMaybe) -> Result<web::Json<SyncResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    Ok(web::Json(SyncResponse {
        request_index: session.session.current_request_index(),
    }))
}

/// Make `session_id` the only live session for this user, in memory and in the
/// `sessions` table.
///
/// Called on every path that mints a session. The DB half matters because
/// sessions are repopulated from that table after a restart — evicting only the
/// in-memory copy would bring the displaced device's session back to life on the
/// next deploy.
///
/// Best-effort on the DB, like `persist_session`: losing the row means the old
/// session could survive a restart, which is a far smaller problem than failing
/// a login.
pub async fn claim_account_for_this_device(
    store: &SessionStore,
    db: &DbPool,
    user_id: Uuid,
    session_id: Uuid,
) {
    claim_account_for_this_device_keeping(store, db, user_id, session_id, None).await
}

/// [`claim_account_for_this_device`] that also spares `same_device`: a session the
/// SAME device already holds for this account (the caller's own Authorization
/// session). Tracker #8: in-game Settings → link runs `/link` (conflict), then
/// `/auth/bnet/login`, then `/link/force` — all under the device's original
/// session. When that session already belonged to the account being logged into,
/// the login used to evict it as "another device", so `/link/force` presented a
/// dead session and 401'd before any credential was checked.
pub async fn claim_account_for_this_device_keeping(
    store: &SessionStore,
    db: &DbPool,
    user_id: Uuid,
    session_id: Uuid,
    same_device: Option<Uuid>,
) {
    // The world of the session being kept: a sign-in displaces only the other
    // sessions of its own world while the new world is on, so the retail app
    // and client6 each keep one ([`crate::realm::session_scope`]). Every login
    // path persists (and so marks) its session before claiming.
    let minted_new_app = store
        .get(session_id)
        .map(|s| s.is_new_app())
        .unwrap_or_else(|| crate::realm::current().is_new_app());
    let scope = crate::realm::current_session_scope(minted_new_app);
    claim_account_in_scope(store, db, user_id, session_id, same_device, scope).await
}

/// [`claim_account_for_this_device_keeping`] for an explicit world `scope`.
pub(crate) async fn claim_account_in_scope(
    store: &SessionStore,
    db: &DbPool,
    user_id: Uuid,
    session_id: Uuid,
    same_device: Option<Uuid>,
    scope: Option<crate::realm::Realm>,
) {
    let keep: Vec<Uuid> = std::iter::once(session_id).chain(same_device).collect();
    let evicted = store.evict_other_sessions_for_user_in(user_id, &keep, scope);
    if evicted.is_empty() {
        return;
    }
    log::info!(
        "session: user {user_id} signed in on a new device — evicted {} other live session(s) \
         ({}); the displaced device will reload from the start on its next request (no login needed)",
        evicted.len(),
        scope.map_or("every world", |r| r.as_str()),
    );

    use diesel_async::RunQueryDsl;
    let mut conn = match db.get().await {
        Ok(c) => c,
        Err(e) => {
            log::warn!("session: could not evict old sessions from the database: {e}");
            return;
        }
    };
    if let Err(e) = diesel::sql_query(EVICT_OTHER_SESSIONS_SQL)
    .bind::<diesel::sql_types::Uuid, _>(user_id)
    .bind::<diesel::sql_types::Uuid, _>(session_id)
    .bind::<diesel::sql_types::Uuid, _>(same_device.unwrap_or(session_id))
    .bind::<diesel::sql_types::Nullable<diesel::sql_types::Text>, _>(scope.map(|r| r.as_str()))
    .execute(&mut conn)
    .await
    {
        log::warn!("session: could not evict old sessions from the database: {e}");
    }
}

/// The persisted half of the one-session rule: delete the account's other rows,
/// only those of world `$4` when it is given (`real` / `new_app`, the values of
/// [`crate::realm::Realm::as_str`]; a NULL `sessions.realm` is a real session).
/// `realm` is read through `to_jsonb` like [`LOAD_SESSION_SQL`] does, so the
/// statement also runs on a table that predates the column.
pub(crate) const EVICT_OTHER_SESSIONS_SQL: &str = "DELETE FROM sessions s \
     WHERE s.user_id = $1 AND s.session_id <> $2 AND s.session_id <> $3 \
       AND ($4::text IS NULL OR COALESCE(to_jsonb(s)->>'realm', 'real') = $4)";

/// Drop every live session of `user_id` after its live character row was swapped
/// to another alt (`switch-alt`), in memory and in the `sessions` table.
///
/// Tracker #862: the switch rewrites the ONE live character row in place — same
/// character id — while the game may still be running on the outgoing alt. That
/// client keeps a valid token, so its next request went straight through: at
/// 21:11 it POSTed `/data`, writing the outgoing alt's `new-flags` (quest state,
/// session count) into the incoming alt, and the next three boots stalled after
/// `globalgifts`. With the session gone, that request 401s instead and the client
/// re-authenticates and reloads from the start on the alt now live — the same
/// "displaced device" path a second phone takes ([`claim_account_for_this_device`]).
///
/// Best-effort on the DB for the same reason as the login path.
///
/// Only the world the switch ran in: `switch-alt` rewrites that world's
/// character row (the web's import-token route runs in the real world), so a
/// client6 game holding the new world's copy is not disturbed by it.
pub async fn release_account_after_alt_switch(store: &SessionStore, db: &DbPool, user_id: Uuid) {
    let scope = crate::realm::current_session_scope(crate::realm::current().is_new_app());
    let evicted = store.evict_other_sessions_for_user_in(user_id, &[], scope);
    use diesel_async::RunQueryDsl;
    let mut conn = match db.get().await {
        Ok(c) => c,
        Err(e) => {
            log::warn!("session: could not drop sessions after an alt switch: {e}");
            return;
        }
    };
    match diesel::sql_query(EVICT_OTHER_SESSIONS_SQL)
        .bind::<diesel::sql_types::Uuid, _>(user_id)
        .bind::<diesel::sql_types::Uuid, _>(Uuid::nil())
        .bind::<diesel::sql_types::Uuid, _>(Uuid::nil())
        .bind::<diesel::sql_types::Nullable<diesel::sql_types::Text>, _>(scope.map(|r| r.as_str()))
        .execute(&mut conn)
        .await
    {
        Ok(rows) => {
            if !evicted.is_empty() || rows > 0 {
                log::info!(
                    "session: user {user_id} switched alt — dropped {} live session(s) \
                     ({rows} persisted); a running game reloads onto the new alt on its next request",
                    evicted.len(),
                );
            }
        }
        Err(e) => log::warn!("session: could not drop sessions after an alt switch: {e}"),
    }
}

/// One device owns the account.
///
/// Owner's rule, 2026-09-23: "I can play on device 1, go to main menu, lock
/// screen, then on device 2 open the app, load and play, lock screen. Then
/// opening device 1 automatically loads from the beginning, but it does not
/// need a login, or character transfer."
///
/// Dropping the displaced session is what produces that: its next request 401s,
/// the client re-authenticates on its own, and anonymous login resolves the
/// claimed device back to the same account.
#[cfg(test)]
mod one_device_owns_the_account {
    use super::{Session, SessionStore};
    use std::{sync::Arc, time::Duration};
    use uuid::Uuid;

    fn store() -> SessionStore {
        SessionStore::new(Duration::from_secs(3600))
    }

    /// Sessions are inserted under ids we choose rather than through
    /// `store_new_session`: these tests are about eviction by user, not about
    /// how ids are minted (see `store_new_session_keeps_a_session_from_the_first_second`).
    fn add(s: &SessionStore, id: Uuid, user: Uuid) -> Uuid {
        s.insert_existing(
            id,
            Arc::new(Session::new(
                user,
                Uuid::new_v4(),
                Duration::from_secs(3600),
            )),
        );
        id
    }

    /// A session stored in the store's first second must still be there. The
    /// old prune threshold compared it on random bytes and dropped about half
    /// of them, so 64 fresh stores all keeping theirs is a 2^-64 fluke at most.
    #[test]
    fn store_new_session_keeps_a_session_from_the_first_second() {
        for _ in 0..64 {
            let s = store();
            let id = s.store_new_session(Arc::new(Session::new(
                Uuid::new_v4(),
                Uuid::new_v4(),
                Duration::from_secs(3600),
            )));
            assert!(s.contains(id), "a fresh session was pruned on insert");
        }
    }

    /// Control: past the TTL the prune still runs, and only by the second.
    #[test]
    fn the_prune_threshold_orders_by_the_second_alone() {
        let s = SessionStore::new(Duration::from_secs(10));
        let base = s.time_base;
        assert_eq!(s.prune_threshold(base + Duration::from_secs(5)), None);
        let t = s.prune_threshold(base + Duration::from_secs(25)).unwrap();
        let at = |secs: u64| s.get_uuid_for_instant(&(base + Duration::from_secs(secs)));
        for _ in 0..64 {
            assert!(at(14) < t, "a session from second 14 is older than the TTL");
            assert!(at(15) >= t, "a session from second 15 is not");
        }
    }

    /// Tracker #8: `/auth/bnet/login` from a device that already holds a session for
    /// the same account must not evict that session — the in-game link flow sends
    /// `/link/force` under it right afterwards. Another device is still displaced.
    #[test]
    fn a_login_keeps_the_same_devices_session_but_still_evicts_other_devices() {
        let s = store();
        let user = Uuid::new_v4();
        let callers_own = add(&s, Uuid::new_v4(), user);
        let other_device = add(&s, Uuid::new_v4(), user);
        let fresh = add(&s, Uuid::new_v4(), user);

        let evicted = s.evict_other_sessions_for_user_keeping(user, &[fresh, callers_own]);

        assert_eq!(
            evicted,
            vec![other_device],
            "only the other device is displaced"
        );
        assert!(
            s.contains(callers_own),
            "the caller's own session survives the login"
        );
        assert!(s.contains(fresh));
        assert!(!s.contains(other_device));
    }

    /// Control: the single-id form still leaves exactly one live session.
    #[test]
    fn the_single_keep_form_still_evicts_everything_else() {
        let s = store();
        let user = Uuid::new_v4();
        let old = add(&s, Uuid::new_v4(), user);
        let fresh = add(&s, Uuid::new_v4(), user);

        let evicted = s.evict_other_sessions_for_user(user, fresh);

        assert_eq!(evicted, vec![old]);
        assert!(s.contains(fresh) && !s.contains(old));
    }

    /// The scenario, end to end: device 1, then device 2, then device 1 again.
    #[test]
    fn the_newest_device_wins_and_the_older_one_is_dropped() {
        let s = store();
        let user = Uuid::new_v4();

        let device1 = add(&s, Uuid::new_v4(), user);
        assert!(
            s.get(device1).is_some(),
            "device 1 is live after signing in"
        );

        let device2 = add(&s, Uuid::new_v4(), user);
        s.evict_other_sessions_for_user(user, device2);

        assert!(
            s.get(device2).is_some(),
            "the newest device keeps its session"
        );
        assert!(
            s.get(device1).is_none(),
            "the older device's session is gone — its next request 401s and it reloads"
        );

        // And back again: picking device 1 up displaces device 2, symmetrically.
        let device1_again = add(&s, Uuid::new_v4(), user);
        s.evict_other_sessions_for_user(user, device1_again);
        assert!(s.get(device1_again).is_some());
        assert!(s.get(device2).is_none());
    }

    /// CONTROL, and the one that would make this a catastrophe if wrong: a login
    /// must only ever evict the SAME user. Getting this backwards would sign out
    /// the whole server on every login.
    #[test]
    fn another_players_session_is_never_touched() {
        let s = store();
        let (me, them) = (Uuid::new_v4(), Uuid::new_v4());
        let their_session = add(&s, Uuid::new_v4(), them);
        let my_first = add(&s, Uuid::new_v4(), me);
        let my_second = add(&s, Uuid::new_v4(), me);

        let evicted = s.evict_other_sessions_for_user(me, my_second);

        assert_eq!(evicted, vec![my_first], "only my own older session goes");
        assert!(
            s.get(their_session).is_some(),
            "the other player is untouched"
        );
        assert!(s.get(my_second).is_some());
    }

    /// Signing in when nothing else is live evicts nothing — so the log line
    /// only appears when a device was actually displaced.
    #[test]
    fn a_first_login_displaces_nobody() {
        let s = store();
        let user = Uuid::new_v4();
        let only = add(&s, Uuid::new_v4(), user);
        assert!(s.evict_other_sessions_for_user(user, only).is_empty());
        assert!(s.get(only).is_some());
    }

    /// Three devices, one account: after the third signs in, exactly one lives.
    #[test]
    fn only_ever_one_session_survives() {
        let s = store();
        let user = Uuid::new_v4();
        let a = add(&s, Uuid::new_v4(), user);
        let b = add(&s, Uuid::new_v4(), user);
        let c = add(&s, Uuid::new_v4(), user);
        let evicted = s.evict_other_sessions_for_user(user, c);
        assert_eq!(evicted.len(), 2);
        for gone in [a, b] {
            assert!(s.get(gone).is_none());
        }
        assert!(s.get(c).is_some());
    }

    /// THE SEAM. The eviction is useless if the login paths do not call it, and
    /// they compile perfectly well without. Every path that mints a session must
    /// claim the account for that device.
    #[test]
    fn every_login_path_claims_the_account() {
        let src = include_str!("authentification.rs");
        let mints = src.matches("store_new_session(").count();
        let claims = src.matches("claim_account_for_this_device(").count()
            + src
                .matches("claim_account_for_this_device_keeping(")
                .count();
        assert!(mints > 0, "there is at least one login path");
        assert!(
            claims >= mints,
            "every path that mints a session must claim the account for that device \
             ({mints} mint(s), {claims} claim(s))"
        );
    }

    /// Tracker #862: an alt switch drops EVERY session of that user — the running
    /// game on the outgoing alt included — so its next request 401s and it reloads
    /// onto the new alt instead of writing the old alt's state into it.
    #[test]
    fn an_alt_switch_drops_every_session_of_that_user_only() {
        let s = store();
        let (me, them) = (Uuid::new_v4(), Uuid::new_v4());
        let their_session = add(&s, Uuid::new_v4(), them);
        let running_game = add(&s, Uuid::new_v4(), me);
        let second_phone = add(&s, Uuid::new_v4(), me);

        let mut evicted = s.evict_all_sessions_for_user(me);
        evicted.sort();
        let mut expected = vec![running_game, second_phone];
        expected.sort();

        assert_eq!(evicted, expected);
        assert!(!s.contains(running_game) && !s.contains(second_phone));
        assert!(
            s.contains(their_session),
            "another player's session is never touched"
        );
    }

    /// Control: a user with nothing live evicts nothing.
    #[test]
    fn an_alt_switch_with_no_game_open_evicts_nothing() {
        let s = store();
        let other = add(&s, Uuid::new_v4(), Uuid::new_v4());
        assert!(s.evict_all_sessions_for_user(Uuid::new_v4()).is_empty());
        assert!(s.contains(other));
    }

    /// THE SEAM for #862: the HTTP switch must call the release after a real
    /// switch, and the release must clear the persisted rows too (sessions are
    /// reloaded from that table after a restart).
    #[test]
    fn the_switch_alt_route_releases_the_account() {
        let admin = include_str!("admin.rs");
        let handler = admin
            .split("pub async fn switch_alt(")
            .nth(1)
            .and_then(|rest| rest.split("pub(crate) async fn apply_switch_alt(").next())
            .expect("the switch-alt handler exists");
        assert!(handler.contains("release_account_after_alt_switch("));
        assert!(handler.contains("if !out.noop"));

        let src = include_str!("session.rs");
        let body = src
            .split("pub async fn release_account_after_alt_switch(")
            .nth(1)
            .expect("the helper exists");
        assert!(body.contains("evict_other_sessions_for_user_in(user_id, &[], scope)"));
        assert!(body.contains("sql_query(EVICT_OTHER_SESSIONS_SQL)"));
    }

    /// The database half is not optional: sessions are repopulated from the
    /// `sessions` table after a restart, so evicting only the in-memory copy
    /// would resurrect the displaced device on the next deploy.
    #[test]
    fn the_eviction_also_clears_the_persisted_row() {
        let src = include_str!("session.rs");
        let body = src
            .split("pub async fn claim_account_for_this_device(")
            .nth(1)
            .expect("the helper exists");
        assert!(body.contains("sql_query(EVICT_OTHER_SESSIONS_SQL)"));
        assert!(super::EVICT_OTHER_SESSIONS_SQL.contains(
            "DELETE FROM sessions s WHERE s.user_id = $1 AND s.session_id <> $2"
        ));
    }
}

/// Owner, 2026-12-26: *"The two worlds and alts are separate, so they can be
/// signed into both apps at the same time, even active at the same time."*
///
/// While the new world is on, the one-session rule holds per (account, world).
/// Each test has a control that fails on the old rule (one session per account
/// across both worlds).
#[cfg(test)]
mod one_session_per_world {
    use super::{Session, SessionStore};
    use crate::realm::{Realm, session_scope};
    use std::{sync::Arc, time::Duration};
    use uuid::Uuid;

    fn store() -> SessionStore {
        SessionStore::new(Duration::from_secs(3600))
    }

    fn add(s: &SessionStore, user: Uuid, new_app: bool) -> Uuid {
        let session = Session::new(user, Uuid::new_v4(), Duration::from_secs(3600));
        if new_app {
            session.mark_new_app();
        }
        s.store_new_session(Arc::new(session))
    }

    /// What a sign-in does to the store, with the world switch `enabled`.
    fn sign_in(s: &SessionStore, user: Uuid, new_app: bool, enabled: bool) -> (Uuid, Vec<Uuid>) {
        let id = add(s, user, new_app);
        let evicted = s.evict_other_sessions_for_user_in(user, &[id], session_scope(enabled, new_app));
        (id, evicted)
    }

    #[test]
    fn a_client6_sign_in_does_not_sign_the_retail_app_out() {
        let s = store();
        let me = Uuid::new_v4();
        let (retail, _) = sign_in(&s, me, false, true);
        let (client6, evicted) = sign_in(&s, me, true, true);
        assert!(evicted.is_empty(), "nothing displaced: {evicted:?}");
        assert!(s.contains(retail) && s.contains(client6), "both live");
        // And the other way round: a retail sign-in keeps the client6 session.
        let (retail2, evicted) = sign_in(&s, me, false, true);
        assert_eq!(evicted, vec![retail], "only the older RETAIL session goes");
        assert!(s.contains(client6) && s.contains(retail2));

        // CONTROL: the old rule (one session per account, every world) signs the
        // retail app out at the client6 sign-in.
        let old = store();
        let retail = add(&old, me, false);
        let client6 = add(&old, me, true);
        assert_eq!(old.evict_other_sessions_for_user_keeping(me, &[client6]), vec![retail]);
    }

    #[test]
    fn inside_one_world_the_newest_sign_in_still_wins() {
        let s = store();
        let me = Uuid::new_v4();
        let (retail, _) = sign_in(&s, me, false, true);
        let (first6, _) = sign_in(&s, me, true, true);
        let (second6, evicted) = sign_in(&s, me, true, true);
        assert_eq!(evicted, vec![first6], "a second client6 device displaces the first");
        assert!(s.contains(second6) && s.contains(retail));
    }

    #[test]
    fn with_the_world_off_one_session_spans_both_apps_as_before() {
        // Off (or closed): both apps play the real world; two live sessions
        // would be two clients writing the same characters.
        let s = store();
        let me = Uuid::new_v4();
        let (marked, _) = sign_in(&s, me, true, true);
        let (retail, evicted) = sign_in(&s, me, false, false);
        assert_eq!(evicted, vec![marked]);
        assert!(s.contains(retail));
    }

    #[test]
    fn alts_stay_separate_accounts() {
        let s = store();
        let (main, alt) = (Uuid::new_v4(), Uuid::new_v4());
        let (main_retail, _) = sign_in(&s, main, false, true);
        let (alt_retail, evicted) = sign_in(&s, alt, false, true);
        assert!(evicted.is_empty());
        let (_alt6, evicted) = sign_in(&s, alt, true, true);
        assert!(evicted.is_empty());
        assert!(s.contains(main_retail) && s.contains(alt_retail));
    }

    #[test]
    fn an_alt_switch_in_the_real_world_leaves_the_client6_session() {
        let s = store();
        let me = Uuid::new_v4();
        let (retail, _) = sign_in(&s, me, false, true);
        let (client6, _) = sign_in(&s, me, true, true);
        let evicted = s.evict_other_sessions_for_user_in(me, &[], session_scope(true, false));
        assert_eq!(evicted, vec![retail]);
        assert!(s.contains(client6));
        // Control: with the world off the switch drops both, as before.
        let retail = add(&s, me, false);
        let mut all = s.evict_other_sessions_for_user_in(me, &[], session_scope(false, false));
        all.sort();
        let mut want = vec![retail, client6];
        want.sort();
        assert_eq!(all, want);
    }

    /// The whole claim, as every login path runs it: persisted (marked) first,
    /// then claimed, the world read off the kept session. Needs no database:
    /// the persisted half is best-effort and skipped when the pool is down.
    #[tokio::test]
    async fn the_claim_reads_the_world_off_the_kept_session() {
        let manager = diesel_async::pooled_connection::AsyncDieselConnectionManager::<
            diesel_async::AsyncPgConnection,
        >::new("postgres://127.0.0.1:1/none");
        let pool: crate::DbPool = bb8::Pool::builder()
            .max_size(1)
            .connection_timeout(Duration::from_millis(200))
            .build_unchecked(manager)
            .into();
        let s = store();
        let me = Uuid::new_v4();
        let retail = add(&s, me, false);
        let client6 = add(&s, me, true);
        super::claim_account_in_scope(&s, &pool, me, client6, None, session_scope(true, true))
            .await;
        assert!(s.contains(retail), "world on: retail survives the client6 claim");
        // Control: the same claim with the world off displaces it.
        super::claim_account_in_scope(&s, &pool, me, client6, None, session_scope(false, true))
            .await;
        assert!(!s.contains(retail));
        let _ = Realm::Real;
    }

    /// Both sessions answer at once: each stays a valid session in the store
    /// while the other makes requests (the request counter is per session).
    #[test]
    fn both_sessions_can_make_calls_at_the_same_time() {
        let s = Arc::new(store());
        let me = Uuid::new_v4();
        let (retail, _) = sign_in(&s, me, false, true);
        let (client6, _) = sign_in(&s, me, true, true);
        let handles: Vec<_> = [retail, client6]
            .into_iter()
            .map(|id| {
                let s = s.clone();
                std::thread::spawn(move || {
                    let start = s.get(id).unwrap().request_count.load(std::sync::atomic::Ordering::Relaxed);
                    for _ in 0..500 {
                        let sess = s.get(id).expect("still live");
                        sess.note_request();
                        sess.request_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    s.get(id).unwrap().request_count.load(std::sync::atomic::Ordering::Relaxed) - start
                })
            })
            .collect();
        for h in handles {
            assert_eq!(h.join().unwrap(), 500, "each session counts only its own calls");
        }
        assert!(s.contains(retail) && s.contains(client6));
    }
}
