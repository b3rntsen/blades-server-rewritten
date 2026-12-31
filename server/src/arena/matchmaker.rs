//! Matchmaker actor + the matchmaking REST surface.
//!
//! Flow (confirmed from captured prod traffic):
//!   1. client POSTs `matches/create` → we mint a ticketId, enqueue it, and
//!      return `{match:{ticketId,status:"QUEUED",port:0}}`.
//!   2. the matchmaker pushes three frames over the client's RMS WebSocket:
//!      `Searching` → `PotentialMatch` → `Succeeded{address,port,...}`.
//!   3. (cancellation) client POSTs `matches/{ticketId}/cancel` → `null`.
//!
//! v1 is solo + bot: a single ticket forms a match immediately and `Succeeded`
//! points at our configured arena UDP endpoint. Real pairing + the live UDP
//! match instance land in milestone (c)/(d).

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use actix_web::{
    HttpResponse,
    http::StatusCode,
    post,
    web::{self, Json},
};
use diesel::{ExpressionMethods, OptionalExtension, QueryDsl, SelectableHelper};
use diesel_async::pooled_connection::bb8::PooledConnection;
use diesel_async::{AsyncPgConnection, RunQueryDsl, scoped_futures::ScopedFutureExt};
use futures_util::FutureExt;
use log::{error, info, warn};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use uuid::Uuid;

use crate::{
    BladeApiError, DbPool, ServerGlobal,
    arena::{
        MatchmakingMessage, arena_season, capacity,
        config::ArenaConfig,
        key_submit::{KeySubmitConfig, KeySubmitter},
        match_registry::MatchRegistry,
        ranking::{self, MatchRankingContext, RankingConfig},
        season_store,
    },
    models::CharacterDbEntryCharacterWalletInventory,
    schema::{arena_ai_mimic_control, arena_ai_mimics, arena_seasons, characters, sessions},
    session::{PendingMatch, Session, SessionLookedUpMaybe},
};

/// How the matchmaker reaches a ticket's client over its RMS WebSocket.
///
/// The RMS sender is NOT captured once at enqueue time. The client reconnects its
/// rms WS repeatedly (each reconnect overwrites `Session.matchmaking_ws`), so a sender
/// cloned at `create_match` time can be a STALE channel the client no longer reads —
/// `Succeeded` sent into it silently vanishes and the client hangs at "determining
/// server" forever (the 2026-07 stale-sender race). Instead we hold the `Arc<Session>`
/// and re-fetch the CURRENT live sender at every send, so a client that reconnected
/// still receives the address.
///
/// `Direct` is the unit-test variant: an `UnboundedSender` with no backing session
/// (the matchmaker tests have no `SessionStore`), behaving as before.
pub enum RmsHandle {
    /// Production: re-fetch `session.matchmaking_ws` live on each access.
    Session(Arc<Session>),
    /// Tests: a fixed sender (no session store to re-fetch from).
    Direct(UnboundedSender<MatchmakingMessage>),
}

impl RmsHandle {
    fn current_request_index(&self) -> i64 {
        match self {
            RmsHandle::Session(s) => s.current_request_index().min(i64::MAX as u64) as i64,
            RmsHandle::Direct(_) => 0,
        }
    }

    /// Snapshot the CURRENT live sender (None if the client has no rms WS open right
    /// now). For `Session` this reads `matchmaking_ws` under its async lock, so a
    /// reconnect since enqueue is picked up.
    async fn current(&self) -> Option<UnboundedSender<MatchmakingMessage>> {
        match self {
            RmsHandle::Session(s) => s.matchmaking_ws.lock().await.clone(),
            RmsHandle::Direct(tx) => Some(tx.clone()),
        }
    }

    /// True iff the client has really left: it has had no live rms socket for longer
    /// than [`RMS_RECONNECT_GRACE`] (or never had one). Used to drop a waiting ticket
    /// instead of pairing it.
    ///
    /// A client merely BETWEEN sockets is not gone. It reconnects the rms socket
    /// roughly once a minute and after every pause, and now that a dead socket is
    /// released the moment it closes (`matchmaking::matchmaking_ws`), "no sender right
    /// now" is an ordinary state for a player who is still on the search screen. Its
    /// `Succeeded` is remembered and replayed on the next socket (#375).
    async fn is_gone(&self) -> bool {
        match self {
            RmsHandle::Session(s) => s
                .rms_down_for(Instant::now())
                .await
                .is_some_and(|down| down > RMS_RECONNECT_GRACE),
            RmsHandle::Direct(tx) => tx.is_closed(),
        }
    }

    /// Send a `Succeeded`, remembering it on the session (atomically with the send) so
    /// a client that is between sockets still gets it on the next one.
    async fn send_succeeded(&self, msg: MatchmakingMessage) -> Result<(), ()> {
        match self {
            RmsHandle::Session(s) => s.send_matchmaking(msg).await,
            RmsHandle::Direct(tx) => tx.send(msg).map_err(|_| ()),
        }
    }

    /// Send `msg` to the client's CURRENT live sender. `Ok(())` on success; `Err(())`
    /// when there is no live sender or the send failed (logged by the caller).
    async fn send(&self, msg: MatchmakingMessage) -> Result<(), ()> {
        match self.current().await {
            Some(tx) => tx.send(msg).map_err(|_| ()),
            None => Err(()),
        }
    }
}

/// How long a ticket's client may be without an rms socket and still count as
/// waiting. The client's own reconnect backoff is 3–10 s (`RmsManager`
/// RECONNECTION_ATTEMPT_MIN/MAX_SECONDS) behind a 10 s socket timeout.
pub const RMS_RECONNECT_GRACE: Duration = Duration::from_secs(30);

/// How long after `Succeeded` a replay may still go out. Short of
/// [`CONNECT_DEADLINE`](crate::arena::match_registry::CONNECT_DEADLINE) by a margin
/// that covers the client's dial: a replay that lands just before the sweep would
/// produce a connect just after it, into a match that no longer exists — and
/// `admit_connection` would then seat it in whatever other match is open.
pub const REPLAY_CUTOFF: Duration =
    Duration::from_secs(crate::arena::match_registry::CONNECT_DEADLINE.as_secs() - 8);

/// Whether a remembered `MatchmakingSucceeded` is still worth sending again: its
/// match is still waiting for this very player, and it is young enough that the
/// client can dial before the sweep gives the match up.
///
/// Asked when a new rms socket opens and when a client repeats `matches/create` for
/// a ticket that already has a match — the two moments a client that missed its
/// `Succeeded` shows itself (#375: on 2026-10-11 20:37:17 Eugene's client re-created
/// while the match it had been paired into at 20:36:40 was still holding Flappety; we
/// answered with the old ticket and no frames, and both players sat until the sweep).
pub fn match_still_wants(pending: &PendingMatch, registry: &MatchRegistry, now: Instant) -> bool {
    let MatchmakingMessage::Succeeded {
        player_session_id, ..
    } = &pending.message
    else {
        return false;
    };
    now.saturating_duration_since(pending.sent_at) <= REPLAY_CUTOFF
        && registry.awaits_player(pending.game_session_id, player_session_id)
}

/// Abandon the match a cancelled ticket was resolved into, if it never filled, and
/// release the ticket so the player's next `matches/create` starts a fresh search
/// rather than being handed back the dead one. Returns the abandoned match.
fn abandon_matched_ticket(
    active_tickets: &ActiveTickets,
    registry: &MatchRegistry,
    user_id: Uuid,
    ticket_id: Uuid,
) -> Option<Uuid> {
    let game_session_id = active_tickets.matched_game_session(user_id, ticket_id)?;
    if !registry.abandon_unfilled(game_session_id) {
        return None;
    }
    active_tickets.remove(user_id, ticket_id);
    Some(game_session_id)
}

/// The cancel path, with the #496 cooldown: abandon the match a cancelled ticket was
/// resolved into (see [`abandon_matched_ticket`]) and, if that match was against a
/// HUMAN and never started, hold this player's next search for
/// `prefight_cancel_cooldown_secs`. Returns the abandoned match and the cooldown's end,
/// if one was started.
///
/// Free cases, on purpose: a cancel while still searching (no match yet), a cancel of
/// a bot match (nobody else was kept waiting), and a cancel once the fight filled
/// (`abandon_unfilled` refuses — leaving a fight is a concession, already a loss).
fn cancel_matched_ticket(
    active_tickets: &ActiveTickets,
    registry: &MatchRegistry,
    cooldown_secs: u64,
    user_id: Uuid,
    ticket_id: Uuid,
    now: Instant,
) -> Option<(Uuid, Option<Instant>)> {
    let vs_human = active_tickets.matched_vs_human(user_id, ticket_id);
    let game_session_id = abandon_matched_ticket(active_tickets, registry, user_id, ticket_id)?;
    let cooldown = (vs_human && cooldown_secs > 0).then(|| {
        let until = now + Duration::from_secs(cooldown_secs);
        active_tickets.start_cooldown(user_id, until);
        until
    });
    Some((game_session_id, cooldown))
}

/// When a lone ticket that started waiting at `since` may first be handed a BOT
/// (#496, decision d40). `u` is a uniform draw in `[0, 1)`; the result is uniform over
/// `[bot_delay_min_secs, bot_delay_max_secs]` after `since`.
///
/// `bot_delay_max_secs == 0` turns it off: the floor is `since` itself, i.e. no
/// constraint beyond the tier deadline — exactly the behaviour before #496. A harness
/// user (`ARENA_IMMEDIATE_BOT_USERS`) is never held either.
fn bot_floor(config: &ArenaConfig, since: Instant, immediate: bool, u: f64) -> Instant {
    if immediate || config.bot_delay_max_secs == 0 {
        return since;
    }
    let lo = config.bot_delay_min_secs.min(config.bot_delay_max_secs) as f64;
    let hi = config.bot_delay_max_secs as f64;
    let u = u.clamp(0.0, 1.0);
    since + Duration::from_secs_f64(lo + (hi - lo) * u)
}

/// A command handed to the matchmaker actor over its single channel. Cancellation is
/// routed through the SAME channel as enqueue so the actor (the sole owner of the
/// `waiting` slot) can actually DEQUEUE a cancelled ticket — a `cancel` handler can't
/// touch `waiting` directly (no shared lock), which is why the old cancel was a no-op
/// and a cancelled ticket still zombie-resolved on the fallback timer.
pub enum MatchmakerCommand {
    /// Enqueue a new ticket.
    Enqueue(TicketRequest),
    /// Remove a ticket from the queue (client cancelled) — never zombie-resolves.
    Cancel { ticket_id: Uuid, user_id: Uuid },
    /// Stop matchmaking for a deployment and fail every ticket that has not yet
    /// resolved. The acknowledgement is sent only after `waiting` is empty, so the
    /// deploy watcher cannot race a zero-active sample against an unseen queued user.
    Drain {
        ack: tokio::sync::oneshot::Sender<usize>,
    },
    /// Re-open the actor after a deployment was deferred or failed. The caller does
    /// not advertise availability again until this acknowledgement arrives.
    Resume {
        ack: tokio::sync::oneshot::Sender<()>,
    },
}

/// A queued matchmaking ticket handed to the matchmaker actor. Carries an [`RmsHandle`]
/// so the matchmaker re-fetches the requesting client's CURRENT rms sender at send time
/// (surviving rms-WS reconnects), rather than a stale sender captured at enqueue.
/// Which address to hand a client for the match's UDP endpoint.
///
/// `public_advertise_host` unset ⇒ everyone gets the tunnel address, i.e. the
/// behaviour from before the VPN-free build existed. Deliberate: a deployment
/// that forgets to configure the public path should keep working for tunnel
/// players rather than start publishing an address it does not serve.
pub fn advertise_host_for(config: &crate::arena::config::ArenaConfig, via_vpn: bool) -> String {
    if via_vpn {
        return config.advertise_host.clone();
    }
    config
        .public_advertise_host
        .clone()
        .unwrap_or_else(|| config.advertise_host.clone())
}

/// The client's source IP as trusted ingress reports it: the VPN path's
/// `X-Newblades-Device-Ip` (edge nginx erases it on the public path), else the
/// public path's `X-Real-IP` (edge nginx overwrites it), else the socket peer.
pub fn trusted_client_ip(req: &actix_web::HttpRequest) -> Option<IpAddr> {
    ["X-Newblades-Device-Ip", "X-Real-IP"]
        .into_iter()
        .find_map(|name| {
            req.headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<IpAddr>().ok())
        })
        .or_else(|| req.peer_addr().map(|addr| addr.ip()))
}

pub struct TicketRequest {
    /// The data world this player queued from ([`crate::realm`]). Tickets of
    /// different worlds are never paired with each other, and a match is
    /// loaded from and persisted to its tickets' world.
    pub realm: crate::realm::Realm,
    pub ticket_id: Uuid,
    pub user_id: Uuid,
    /// The character this player is queueing AS.
    ///
    /// The client tells us, in `matches/create`'s `playerId` — capture-confirmed: that
    /// UUID appears 3,198 times in `/characters/{id}/...` paths in the corpus and zero
    /// times where an account id belongs. We used to bind the request body to `_body`
    /// and throw it away, then load `characters WHERE user_id = ?` and take whatever row
    /// Postgres happened to return first. An account with more than one character
    /// therefore fought as an ARBITRARY one — wrong gear, wrong name, wrong stats — and
    /// the choice could change between queries. Reported after the first human-vs-human
    /// match: "I changed to dwarven mail and frost, but it looked like I was fighting
    /// flappety in dragon bone... I may have fought you in my equipment too."
    ///
    /// `None` only when the client omitted it; the loader then falls back to the
    /// player's strongest character, which is at least deterministic and agrees with
    /// [`load_skill`].
    pub character_id: Option<Uuid>,
    pub rms: RmsHandle,
    /// Did this player reach us through the WireGuard tunnel?
    ///
    /// Decides which address we tell them to dial for the match. A tunnel client
    /// must get the tunnel address (10.99.0.1): it is what they can route to,
    /// and it is what keeps their arena traffic inside the capture path. A
    /// client on the open internet cannot reach an RFC1918 address at all.
    ///
    /// Per TICKET, not per server, because the two players in one match can
    /// arrive by different roads. `Succeeded` is already sent per ticket, so
    /// each gets the address that works for them.
    pub via_vpn: bool,
    /// UDP source address expected for this ticket, learned from trusted ingress.
    /// The live ENet key exchange carries no playerSessionId, so this binds identity
    /// before player-specific profiles or inputs are routed. Public nginx overwrites
    /// `X-Real-IP`; the VPN path supplies `X-Newblades-Device-Ip`.
    pub expected_udp_ip: Option<IpAddr>,
    /// What we know about this player's strength, for the pairing bracket.
    /// `None` when the lookup failed or the player has no character yet — an
    /// unknown player is never blocked from matching, only from being used as a
    /// reason to block someone else.
    pub skill: Option<Skill>,
    /// A regular human-vs-human player (`ArenaConfig::active_min_h2h`)? They wait
    /// longer for a human before an AI (humans first).
    pub active: bool,
    /// The alt's "Fight AI" setting ([`crate::arena::fight_ai`]). `false` = never an AI
    /// opponent: the ticket waits for a human however long that takes.
    pub fights_ai: bool,
    /// "AI opponent after a short wait" ([`crate::arena::quick_ai`], #783): `Some(cap)`
    /// = the ticket gets an opponent by `since + cap` — the human standing in the
    /// queue if there is one (last call), else the AI. `None` = the ordinary wait.
    /// Never overrides Fight AI off or an arena event window.
    pub quick_ai: Option<Duration>,
}

/// A queued player's strength, read once at enqueue.
///
/// WHY THIS EXISTS (tracker #19)
///
/// Matchmaking held ONE waiting ticket and paired it with whoever queued next,
/// with no regard for how strong either player was. Taheen, level 43, was matched
/// against a level 66 and lost 0-2 in under a minute. It is also why his "the
/// damage feels off" could not be judged: a 23-level gap swamps any question about
/// damage numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Skill {
    pub level: i32,
    /// `character.matchmakingPvpTrophies` — retail's own matchmaking rating, which
    /// is why it is preferred over level as the primary signal.
    pub trophies: i64,
}

/// How far apart two players may be, given how long the LONGER-WAITING of them has
/// been queued. Widens in steps, then gives up and allows anyone.
///
/// The numbers are chosen against our own data rather than invented: recorded
/// arena trophies span roughly 30-850 and levels 1-100, and the pairing that
/// prompted this was 23 levels apart. A 5-level opening bracket refuses that
/// immediately; by 30 seconds anyone will do, because on a server with a handful
/// of players a perfect match is worth less than a match.
///
/// Returns `(max level gap, max trophy gap)`. `None` means unlimited.
pub fn bracket_for(waited: Duration) -> Option<(i32, i64)> {
    match waited.as_secs() {
        0..=9 => Some(BRACKET_STEPS[0]),
        10..=19 => Some(BRACKET_STEPS[1]),
        20..=29 => Some(BRACKET_STEPS[2]),
        _ => None,
    }
}

/// The bounded widening steps of the bracket, TIGHTEST FIRST — `(max level gap,
/// max trophy gap)`.
///
/// [`bracket_for`] walks these by how long a human has waited. [`pick_bot_index`]
/// walks the same table by *preference*, because a bot draw has no arrival time to
/// wait out: the whole candidate pool is visible at once, so it takes the tightest
/// step that has anybody in it. Sharing one table is the point — a bot must not be
/// allowed to be a worse match than a human would have been.
pub const BRACKET_STEPS: [(i32, i64); 3] = [(5, 150), (10, 300), (20, 600)];

/// How many bot candidates a bracket step must offer before it is taken.
///
/// [`pick_bot_index`] used to take the TIGHTEST step with anybody in it, which is
/// the best single match — and, when that step held exactly one character, meant
/// the same opponent every match for ever. Measured on production: of six ranked
/// players, three drew from a pool of one and two of those three drew the SAME
/// character, because the roster is small and the tightest step that contained
/// anyone contained only them.
///
/// So a step must offer real variety to be taken, and the ladder keeps walking
/// until one does. Tightest-first is unchanged, so this gives up as little match
/// quality as possible: the tightest step that offers a choice wins.
///
/// It stays a preference. If no step reaches three the widest set is used anyway —
/// and if the roster itself holds fewer than three eligible characters, that is
/// what a player gets. The fix for that is more roster, not a worse match, and
/// **never** a character whose owner has not opted in: see [`should_widen`], where
/// a managed roster is a consent boundary rather than a curation preference.
pub const MIN_BOT_POOL: usize = 3;

/// Are these two inside one specific bracket step? The single level/trophy
/// comparison in this module — [`compatible`] and [`pick_bot_index`] both go
/// through it so the human and bot paths cannot drift apart.
fn within_step(a: Skill, b: Skill, step: (i32, i64)) -> bool {
    (a.level - b.level).abs() <= step.0 && (a.trophies - b.trophies).abs() <= step.1
}

/// May these two be paired right now?
///
/// An unknown skill on either side returns true: a failed lookup must not strand a
/// player in the queue forever. The bracket is a preference we enforce while we
/// can, not a gate that can deadlock the arena.
pub fn compatible(a: Option<Skill>, b: Option<Skill>, waited: Duration) -> bool {
    let Some(step) = bracket_for(waited) else {
        return true;
    };
    match (a, b) {
        (Some(x), Some(y)) => within_step(x, y, step),
        _ => true,
    }
}

/// At the fallback deadline, pick a human to pair with instead of a bot — **ignoring
/// the bracket**.
///
/// The bracket ([`bracket_for`]) is a preference, not a gate, and it was silently
/// outliving the thing it shares a queue with. `solo_fallback_secs` is 4 s; the first
/// bracket step lasts 10 s. So two players outside [`BRACKET_STEPS`]`[0]` could sit in
/// `waiting` *together* and both be handed a bot before the bracket ever widened once —
/// the later steps were unreachable in a two-player arena. Observed with two testers
/// pressing Fight seconds apart and never meeting.
///
/// The deadline is the moment the choice stops being "good match vs. better match" and
/// becomes "this human vs. a bot". A lopsided human fight beats a bot, so at last call
/// the bracket is dropped entirely.
///
/// Among those present it takes the CLOSEST in trophies, tie-broken by longest
/// waiting. Last call always serves the queue's OLDEST ticket, so this is the same
/// rule as [`pairing_round`]: the longest waiter is paired, with its best match.
///
/// NEVER THE SAME ACCOUNT. Two tickets from one user — a second phone, or a
/// re-queue whose old ticket has not been reaped — would otherwise be paired
/// with each other. That is not a free win: both clients resolve the SAME
/// character UUID, so `PvpEncounter.SpawnOpponent` never fires and the match
/// hangs at "Connecting" for both. `pick_bot_index` has refused this since the
/// ghost work (`is_self_match`); the human path never did, which is the hole.
///
/// Returns the index into `candidates`, or `None` if nobody else is waiting.
fn last_call_partner(
    candidates: &[(Option<Skill>, Instant, Uuid)],
    lone: Option<Skill>,
    lone_user: Uuid,
    now: Instant,
) -> Option<usize> {
    let mut best: Option<(usize, i64, Duration)> = None;
    for (i, (skill, since, user)) in candidates.iter().enumerate() {
        // A ticket still under a pre-fight-cancel cooldown (#496) is held: its `since`
        // is the cooldown's end, in the future.
        if *user == lone_user || *since > now {
            continue;
        }
        let waited = now.saturating_duration_since(*since);
        let gap = match (skill, lone) {
            (Some(a), Some(b)) => (a.trophies - b.trophies).abs(),
            _ => i64::MAX,
        };
        let better = match best {
            None => true,
            Some((_, best_gap, best_waited)) => {
                gap < best_gap || (gap == best_gap && waited > best_waited)
            }
        };
        if better {
            best = Some((i, gap, waited));
        }
    }
    best.map(|(i, _, _)| i)
}

/// One pairing round over the queue (owner, 2026-11-15): *"Longest-waiter is more
/// important than closest match. If there are multiple (>3), then make the better
/// match, as long as the longest waiting get one at the same time."*
///
/// 1. The OLDEST ticket that anybody is allowed to meet is paired first, with its best
///    match — the closest in trophies among those it may meet, ties to the longer wait.
/// 2. Everyone left pairs greedily by closest trophies, best pair first.
///
/// "Allowed to meet" is [`compatible`] at the LONGER of the two waits (the bracket a
/// waiting ticket has earned is not taken away by a newcomer), never the same account,
/// never a cooldown-held ticket (#496: `since` in the future). A ticket nobody may
/// meet yet stays queued; its deadline is last call, which drops the bracket.
///
/// Before this, a newcomer took the closest waiting ticket, so two players fresh from a
/// fight — similar ratings, re-queuing seconds apart — re-paired ahead of someone
/// already standing in the queue.
///
/// Returns index pairs into `queue`, the first of each the older ticket.
fn pairing_round(queue: &[(Option<Skill>, Instant, Uuid)], now: Instant) -> Vec<(usize, usize)> {
    pairing_round_avoiding(queue, now, &[])
}

/// [`pairing_round`], with pairs to put LAST (owner, 2026-11-24): a developer's
/// test character (" (TST)") and an opponent it fought recently. Never a refusal —
/// with nobody else it may meet, the repeat is still made rather than no match.
fn pairing_round_avoiding(
    queue: &[(Option<Skill>, Instant, Uuid)],
    now: Instant,
    avoid: &[(Uuid, Uuid)],
) -> Vec<(usize, usize)> {
    let repeat = |i: usize, j: usize| {
        let (a, b) = (queue[i].2, queue[j].2);
        avoid
            .iter()
            .any(|&(x, y)| (x, y) == (a, b) || (x, y) == (b, a))
    };
    let gap = |i: usize, j: usize| match (queue[i].0, queue[j].0) {
        (Some(a), Some(b)) => (a.trophies - b.trophies).abs(),
        _ => i64::MAX,
    };
    let may_meet = |i: usize, j: usize| {
        let (a, b) = (&queue[i], &queue[j]);
        let waited = now
            .saturating_duration_since(a.1)
            .max(now.saturating_duration_since(b.1));
        a.2 != b.2 && compatible(a.0, b.0, waited)
    };
    let mut free: Vec<usize> = (0..queue.len()).filter(|&i| queue[i].1 <= now).collect();
    free.sort_by_key(|&i| queue[i].1);
    let mut pairs = Vec::new();

    // 1. The longest waiter who has any partner gets one, its best.
    let first = free.iter().enumerate().find_map(|(pos, &o)| {
        free.iter()
            .filter(|&&j| j != o && may_meet(o, j))
            .min_by_key(|&&j| (repeat(o, j), gap(o, j), queue[j].1))
            .map(|&j| (pos, o, j))
    });
    if let Some((_, o, j)) = first {
        pairs.push((o, j));
        free.retain(|&k| k != o && k != j);
    }

    // 2. The rest by best match.
    loop {
        let mut best: Option<(bool, i64, Instant, usize, usize)> = None;
        for (x, &i) in free.iter().enumerate() {
            for &j in &free[x + 1..] {
                if !may_meet(i, j) {
                    continue;
                }
                // `free` is in age order, so `i` is the older; ties go to the older pair.
                let key = (repeat(i, j), gap(i, j), queue[i].1, i, j);
                if best.is_none_or(|b| (key.0, key.1, key.2) < (b.0, b.1, b.2)) {
                    best = Some(key);
                }
            }
        }
        let Some((_, _, _, i, j)) = best else { break };
        pairs.push((i, j));
        free.retain(|&k| k != i && k != j);
    }
    pairs
}

/// What OTHER humans have been doing, for the humans-first gate: is one of them in a
/// match right now (bot or human — they will be free soon), and when were they last
/// seen otherwise (their latest queue, or the end of their latest match)?
///
/// `match_users` is the matchmaker's own record of who it put into which match; the
/// registry says which of those are still live and when the others ended. A match
/// whose only human is `me` is not someone else matching.
fn others_activity(
    arrivals: &[(Uuid, Instant)],
    match_users: &std::collections::HashMap<Uuid, Vec<Uuid>>,
    registry: &MatchRegistry,
    me: Uuid,
) -> (bool, Option<Instant>) {
    let mut live = false;
    let mut last = arrivals
        .iter()
        .filter(|(u, _)| *u != me)
        .map(|(_, at)| *at)
        .max();
    for (gsid, users) in match_users {
        if !users.iter().any(|u| *u != me) {
            continue;
        }
        if registry.has_match(*gsid) {
            live = true;
        } else if let Some(end) = registry.match_ended_at(*gsid) {
            last = last.max(Some(end));
        }
    }
    // A human-vs-human fight the matchmaker did not see start (e.g. before a restart)
    // still counts.
    if registry.live_pvp_count() > 0 {
        live = true;
    }
    (live, last.max(registry.last_pvp_end()))
}

/// **Humans first** (owner, 2026-11-15): while humans are matching, nobody gets an AI.
/// *"We want to optimise for human vs human fights. Active players will want a bit
/// longer wait instead of getting AI."*
///
/// "Matching" is another human in a match right now (`others_live`), or another human
/// seen — queueing, or finishing a match — less than the cooldown ago. The cooldown is
/// [`ArenaConfig::humans_first_cooldown_secs`] (60 s) for a casual player and
/// [`ArenaConfig::humans_first_active_cooldown_secs`] (180 s) for an `active` one. A
/// second human standing in the queue needs no gate: the pairing round or last call
/// pairs them.
///
/// Returns `Some(t)` while an AI is not allowed — re-check no earlier than `t` — and
/// `None` when the ordinary tiered fallback may proceed. Never holds a ticket past the
/// safety valve (`humans_first_max_wait_secs` 300 s / `…_active_…` 600 s; 0 = none).
fn humans_matching_until(
    config: &ArenaConfig,
    active: bool,
    others_live: bool,
    last_other_activity: Option<Instant>,
    since: Instant,
    now: Instant,
) -> Option<Instant> {
    let (cooldown, max_wait) = if active {
        (
            config.humans_first_active_cooldown_secs,
            config.humans_first_active_max_wait_secs,
        )
    } else {
        (
            config.humans_first_cooldown_secs,
            config.humans_first_max_wait_secs,
        )
    };
    if cooldown == 0 {
        return None;
    }
    let valve = (max_wait > 0).then(|| since + Duration::from_secs(max_wait));
    if valve.is_some_and(|v| now >= v) {
        return None;
    }
    let until = if others_live {
        // Nobody knows when a fight ends; look again shortly.
        now + FALLBACK_REEVALUATE
    } else {
        let open = last_other_activity? + Duration::from_secs(cooldown);
        if now >= open {
            return None;
        }
        open
    };
    Some(valve.map_or(until, |v| until.min(v)))
}

/// Whether this ticket may be handed an AI opponent at `unix_secs`: its alt's
/// "Fight AI" setting, and never while an arena event window is open (tracker
/// #526, HauDrauf: "komplett ohne KI Gegner"). Inside a window every ticket
/// behaves exactly like a Fight-AI-off ticket — it waits for a human, past every
/// fallback and valve; after the window the ordinary fallback applies again.
fn ticket_fights_ai(t: &TicketRequest, unix_secs: i64) -> bool {
    t.fights_ai && !crate::arena::arena_event::ai_off_at(unix_secs)
}

/// **Fight AI off** (per alt, [`crate::arena::fight_ai`]): the queue's next deadline
/// when its oldest ticket refuses an AI.
///
/// With somebody else it could be paired with, the deadline is unchanged — at last call
/// it meets that human like anyone else. With nobody, there is nothing a deadline could
/// lead to except a bot, so it never fires: the loop just looks again every
/// [`FALLBACK_REEVALUATE`]. Every other ticket keeps its own deadline untouched.
fn no_ai_deadline(
    fights_ai: bool,
    waiting_others: usize,
    deadline: Instant,
    now: Instant,
) -> Instant {
    if fights_ai || waiting_others > 0 {
        deadline
    } else {
        now + FALLBACK_REEVALUATE
    }
}

/// **AI opponent after a short wait** (per account, [`crate::arena::quick_ai`], #783):
/// the queue's next deadline when its oldest ticket opted in.
///
/// The cap only ever brings a deadline FORWARD, to `since + cap`; an earlier ordinary
/// deadline (a lone player's 4 s) is kept. What happens AT the deadline is unchanged:
/// last call pairs with any human standing in the queue first, so a searching human
/// is still preferred to the AI. `None` (the switch off) returns `deadline` untouched.
fn quick_ai_deadline(cap: Option<Duration>, since: Instant, deadline: Instant) -> Instant {
    match cap {
        Some(cap) => deadline.min(since + cap),
        None => deadline,
    }
}

/// Has an opted-in ticket waited its cap? Then neither the randomised bot floor (#496)
/// nor the humans-first gate may push its AI back again at the moment of handing it
/// out. Always `false` with the switch off.
fn quick_ai_due(cap: Option<Duration>, since: Instant, now: Instant) -> bool {
    cap.is_some_and(|cap| now >= since + cap)
}

/// Status of a recorded matchmaking ticket, for the web /arena activity feed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RecentStatus {
    /// Queued, waiting for an opponent (or the solo-fallback timer).
    Searching,
    /// Resolved into a match (solo/bot or a PvP pair).
    Matched,
}

/// A JSON view of a recent ticket (what the dev `recent-matches` endpoint — and
/// thus the web /arena page — sees). The requesting user is shown only as an
/// opaque short tag (first 8 hex of the arena user id), never full identity.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecentTicketView {
    pub ticket_id: Uuid,
    pub user_tag: String,
    pub status: RecentStatus,
    pub paired: bool,
    pub game_session_id: Option<Uuid>,
    pub age_seconds: u64,
    /// True when this ticket's user == the `userId` query filter (i.e. "you").
    pub mine: bool,
}

/// A row of the durable `arena_matches` table (migration 2026-06-16_add_arena_matches),
/// read back for the `recent-matches` endpoint. `age_seconds` is computed in SQL
/// (`now() - recorded_at`) so it survives restarts — unlike the old in-memory Instant.
#[derive(diesel::QueryableByName)]
struct ArenaMatchRow {
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    ticket_id: Uuid,
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    user_id: Uuid,
    #[diesel(sql_type = diesel::sql_types::Text)]
    status: String,
    #[diesel(sql_type = diesel::sql_types::Bool)]
    paired: bool,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
    game_session_id: Option<Uuid>,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    age_seconds: i64,
}

/// Record a newly-queued ticket as `searching` in `arena_matches`. Best-effort:
/// matchmaking must not block on (or fail from) the DB, so pool/SQL errors are
/// logged and swallowed. No-op when `db` is None (the unit test has no DB).
async fn record_match_queued(db: &Option<DbPool>, ticket_id: Uuid, user_id: Uuid) {
    let Some(db) = db else { return };
    let Ok(mut conn) = db.get().await else {
        warn!("arena_matches: db pool unavailable (queued {ticket_id})");
        return;
    };
    if let Err(e) = diesel::sql_query(
        "INSERT INTO arena_matches (ticket_id, user_id, status, recorded_at) \
         VALUES ($1, $2, 'searching', now()) ON CONFLICT (ticket_id) DO NOTHING",
    )
    .bind::<diesel::sql_types::Uuid, _>(ticket_id)
    .bind::<diesel::sql_types::Uuid, _>(user_id)
    .execute(&mut conn)
    .await
    {
        warn!("arena_matches: insert failed ({ticket_id}): {e}");
    }
}

/// Mark a ticket `matched` (solo or paired) in `arena_matches`. Best-effort.
async fn record_match_resolved(
    db: &Option<DbPool>,
    ticket_id: Uuid,
    game_session_id: Uuid,
    paired: bool,
) {
    let Some(db) = db else { return };
    let Ok(mut conn) = db.get().await else { return };
    let _ = diesel::sql_query(
        "UPDATE arena_matches SET status='matched', game_session_id=$2, paired=$3, \
         resolved_at=now() WHERE ticket_id=$1",
    )
    .bind::<diesel::sql_types::Uuid, _>(ticket_id)
    .bind::<diesel::sql_types::Uuid, _>(game_session_id)
    .bind::<diesel::sql_types::Bool, _>(paired)
    .execute(&mut conn)
    .await;
}

/// Load a player's combat loadout (equipped abilities + weapon damage enchants)
/// from their character row. Awaited on the matchmaker actor only under a bounded
/// `tokio::time::timeout` per player: awaiting it unbounded once hung all
/// matchmaking (see `resolve`).
///
/// With `arena_fight_gift::weapon_on_result_card()` on, also reads the account's
/// finished-fight count, so the match-end card can show the every-25th-fight
/// weapon. A failed read leaves it unknown and the milestone falls back to a
/// claimable gift.
async fn load_loadout(
    db: &Option<DbPool>,
    user_id: Uuid,
    character_id: Option<Uuid>,
) -> crate::arena::combat::Loadout {
    let mut lo = load_character_loadout(db, user_id, character_id).await;
    // The Sigil-per-fight rehearsal (tracker #499): only with the switch on, and
    // only for a marked test character. A failed read rehearses nothing.
    if crate::arena::arena_bonus_rewards::fight_sigil_rehearsal_enabled()
        && let Ok(id) = Uuid::parse_str(&lo.character_uuid)
        && let Some(db) = db
        && let Ok(mut conn) = db.get().await
    {
        lo.fight_sigil_rehearsal = crate::testchar::live_alt_is_test(&mut conn, id)
            .await
            .unwrap_or(false);
    }
    // An arena event open or about to open (tracker #526): the account's event
    // count, so the result card can show the event Sigil. Unknown on a failed
    // read — the card then shows none and the writer still credits it.
    if !lo.character_uuid.is_empty()
        && let Some(event) =
            crate::arena::arena_event::event_near(crate::arena::arena_fight_gift::unix_now())
        && let Some(db) = db
        && let Ok(mut conn) = db.get().await
    {
        match crate::arena::arena_event::account_event_fights(&mut conn, event, user_id).await {
            Ok(n) => lo.arena_event_fights = Some(n),
            Err(e) => warn!(
                "matchmaker: arena event count for user {user_id} unreadable ({e}); \
                 the card shows no event Sigil"
            ),
        }
    }
    // Only the result-card delivery needs the count (#401); while it is off the
    // milestone is decided by the writer alone, as in #539.
    if lo.character_uuid.is_empty() || !crate::arena::arena_fight_gift::weapon_on_result_card() {
        return lo;
    }
    if let Some(db) = db
        && let Ok(mut conn) = db.get().await
    {
        match crate::arena::arena_fight_gift::account_fights(&mut conn, user_id).await {
            Ok(n) => lo.account_arena_fights = Some(n),
            Err(e) => warn!(
                "matchmaker: account fight count for user {user_id} unreadable ({e}); \
                 a weapon milestone this match becomes a claimable gift"
            ),
        }
        // #660: only a fight due the weapon reads the classes the player ticked
        // for it. A failed read leaves all three (the default).
        if crate::arena::arena_fight_gift::weapon_due_on_card(lo.account_arena_fights) {
            match crate::arena::weapon_gift_classes::get_classes(&mut conn, user_id).await {
                Ok(c) => lo.weapon_gift_classes = c,
                Err(e) => warn!(
                    "matchmaker: weapon-gift classes for user {user_id} unreadable ({e}); \
                     the card's weapon draws from every class"
                ),
            }
        }
    }
    lo
}

async fn load_character_loadout(
    db: &Option<DbPool>,
    user_id: Uuid,
    character_id: Option<Uuid>,
) -> crate::arena::combat::Loadout {
    use crate::arena::combat::loadout;
    let Some(db) = db else {
        return loadout::starter();
    };
    let Ok(mut conn) = db.get().await else {
        return loadout::starter();
    };
    // ALWAYS scoped by user_id, even when the client named a character: `playerId`
    // arrives from the client and is not trustworthy on its own. Filtering on both means
    // a forged id selects nothing and we fall back, rather than loading somebody else's
    // character into the arena.
    let rows = characters::table
        .filter(characters::user_id.eq(user_id))
        .select(CharacterDbEntryCharacterWalletInventory::as_select())
        .load(&mut conn)
        .await
        .ok()
        .unwrap_or_default();
    let Some(mut row) = pick_character(rows, character_id) else {
        return loadout::starter();
    };

    // Repair characters imported after the bulk season-start reset before their
    // loadout becomes the match's trophy baseline. This is the recovery path for
    // rows already imported by an older build; the import endpoint prevents new
    // stale rows. The update is deliberately guarded by pvpSeasonId through
    // `roll_character_into`, so an ordinary same-season queue does no write.
    let active_season: Option<season_store::SeasonRow> = arena_seasons::table
        .filter(arena_seasons::status.eq("active"))
        .select(season_store::SeasonRow::as_select())
        .order(arena_seasons::starts_at.desc())
        .first(&mut conn)
        .await
        .optional()
        .unwrap_or(None);
    if let Some(active_season) = active_season {
        let inherited_trophies = row.character.0.pvp_trophies;
        let inherited_matches = row.character.0.number_pvp_match_played;
        let mut aligned = row.character.0.clone();
        let outcome = arena_season::roll_character_into(&mut aligned, &active_season.config());
        if outcome.reset {
            let aligned_json = match serde_json::to_value(&aligned) {
                Ok(value) => value,
                Err(error) => {
                    warn!(
                        "matchmaker: could not serialize season-aligned character {}: {error}",
                        row.id,
                    );
                    return loadout_from_row(&row);
                }
            };
            let updated = diesel::sql_query(
                "UPDATE characters SET character = $1, \
                 server_state = server_state - 'arenaPromotionLootGrants' \
                     - 'arenaPromotionItemRepairs' WHERE id = $2",
            )
            .bind::<diesel::sql_types::Jsonb, _>(aligned_json)
            .bind::<diesel::sql_types::Uuid, _>(row.id)
            .execute(&mut conn)
            .await;
            match updated {
                Ok(_) => {
                    info!(
                        "matchmaker: repaired stale season baseline for character {} — removed inherited cups {} and matches {} from live counters for season {}{}",
                        row.id,
                        inherited_trophies,
                        inherited_matches,
                        active_season.id,
                        if outcome.avatar_cleared {
                            "; avatar cleared for a fresh pick"
                        } else {
                            ""
                        },
                    );
                    row.character.0 = aligned;
                }
                Err(error) => warn!(
                    "matchmaker: could not repair stale season baseline for character {}: {error}",
                    row.id,
                ),
            }
        }
    }

    loadout_from_row(&row)
}

/// Build a full combat [`Loadout`] from a loaded `characters` row: the parsed combat
/// stats PLUS the identity the round-start emit needs — `character_uuid` (op50 spawn
/// `p4` / avatar propId4) and the op54 PROFILE JSON. Shared by [`load_loadout`] (the
/// human) and [`load_bot_loadout`] (the solo bot), so a bot gets the SAME non-empty
/// profile a human does — the op54 PROFILE (GameMessageId 35) is the frame that makes
/// the opponent VISIBLE and bindable. An empty starter profile → invisible/unkillable
/// bot + a match-end hang (the 2026-07-03 solo-bot bug).
///
/// The profile MUST include `data.customization` (the opponent's avatar visual) or the
/// client's resource-load hangs at "Connecting"; `build_profile_character_json` also
/// trims it to retail's exact schema (dropping keys retail never sends, which the
/// client's deserializer would reject). `equippedItems` now carries retail's per-item
/// `grade` and `arcaneTier` (`Item`), both omitted when absent so an item that has
/// neither serializes byte-identically to before they were modelled.
/// Choose which of the player's characters enters the arena.
///
/// Named character wins. Otherwise the STRONGEST by (trophies, level) — the same
/// ordering [`load_skill`] uses, so the character you are bracketed as is the character
/// you actually fight as. Previously these disagreed: skill took the max, the loadout
/// took an arbitrary row, so a player could be matched against opponents chosen for
/// their best character while fighting as their worst.
fn pick_character(
    rows: Vec<CharacterDbEntryCharacterWalletInventory>,
    character_id: Option<Uuid>,
) -> Option<CharacterDbEntryCharacterWalletInventory> {
    if let Some(want) = character_id {
        if let Some(hit) = rows.iter().position(|r| r.id == want) {
            return rows.into_iter().nth(hit);
        }
        // Fall through: the id named a character this user does not own, or one that has
        // since been deleted. Better a deterministic fallback than no match at all.
    }
    rows.into_iter()
        .max_by_key(|r| (r.character.0.matchmaking_pvp_trophies, r.character.0.level))
}

fn loadout_from_row(r: &CharacterDbEntryCharacterWalletInventory) -> crate::arena::combat::Loadout {
    use crate::arena::combat::loadout;
    let mut lo = loadout::from_character(&r.character.0, &r.inventory.0);
    loadout::apply_racial_innates_from_customization(&mut lo, &r.data.0.customization);
    lo.character_uuid = r.id.to_string();
    lo.profile_equipped_json =
        serde_json::json!({ "equippedItems": &r.inventory.0.loadout.equipped_items }).to_string();
    lo.profile_character_json = fit_profile_to_retail_transport_envelope(
        build_profile_character_json(&r.data.0, r.id, &r.character.0),
        &lo.profile_equipped_json,
        r.id,
    );
    let gold = uuid::Uuid::parse_str(crate::arena::combat::messages::ARENA_GOLD_CURRENCY_UUID)
        .expect("arena gold currency is a valid UUID");
    lo.wallet_gold = r.wallet.0.balance(gold);
    lo.wallet_gems = r.wallet.0.balance(blades_lib::economy::GEMS);
    lo.wallet_sigil = r.wallet.0.balance(blades_lib::economy::SIGIL);
    lo.character_experience = r.character.0.experience;
    lo.backpack_version = r.inventory.0.backpack_version;
    lo.treasury_version = r.inventory.0.treasury_version;
    lo.pvp_season_id = r.character.0.pvp_season_id;
    lo.owned_promotion_item_ids = crate::arena::arena_ladder::owned_promotion_item_ids(
        r.id,
        r.character.0.pvp_season_id,
        &r.inventory.0,
    );
    lo.next_treasury_chest_id = r.inventory.0.next_chest_id();
    lo.stackable_counts = r.inventory.0.backpack.stackable_items.counts().collect();
    lo.arena_chests_earned = r.server_state.0.arena_chests_earned;
    // #568: the client only reports its hide-helmet toggle between rounds (op61), so
    // start from the value it reported in its last match; op61 still overrides it.
    lo.hide_helmet = r.server_state.0.arena_hide_helmet.unwrap_or(false);
    lo.arena_last_elder_one_chest_at_secs = r.server_state.0.arena_last_elder_one_chest_at_secs;
    lo.arena_last_elder_two_chest_at_secs = r.server_state.0.arena_last_elder_two_chest_at_secs;
    lo.arena_last_legendary_chest_at_secs = r.server_state.0.arena_last_legendary_chest_at_secs;

    // DIAGNOSTIC for "no ability buttons in a match", reported 2026-08-01 by two
    // players (Taheen, Swanne) while a third (Flappety) is unaffected.
    //
    // Ruled out from the stored data already: all three have 6 equipped abilities
    // with identical slot-keyed shape, no equipped ability is missing from the
    // owned map, loadout profiles / inventory / customization are structurally the
    // same, ability RANKS are not out of range, and every one of the 13 distinct
    // equipped UUIDs is known to both this server and reference/game-defs.
    //
    // So the difference is not the character row. The remaining candidates are all
    // per-match and need a live match to distinguish: how many abilities survive
    // into the Loadout, and how big the profile is — retail's op54 profile is
    // ~17 KB / 16 ENet fragments, and ours was 31 KB / 26 before trimming, so a
    // player whose profile is unusually large is a real suspect. Log both, per
    // fighter, so the next match by an affected player produces the evidence
    // rather than requiring them to be online while someone watches.
    info!(
        "arena loadout: char {} \"{}\" — equipped_abilities={} profile_json={}B equipped_json={}B",
        r.id,
        lo.display_name,
        lo.abilities.len(),
        lo.profile_character_json.len(),
        lo.profile_equipped_json.len(),
    );

    lo
}

/// Report #232: the client saves the loadout picked on the between-rounds
/// `ChooseLoadout` screen with `POST /loadouts/current`. When that character is a human
/// in a live match, rebuild its combat loadout from the committed row and stage it
/// for the match; the engine adopts it before the next round. Best-effort: any
/// failure leaves the match on the loadout it already has.
pub(crate) async fn stage_live_match_loadout(
    db: &DbPool,
    registry: &MatchRegistry,
    user_id: Uuid,
    character_id: Uuid,
) {
    let character_uuid = character_id.to_string();
    if !registry.has_live_human(&character_uuid) {
        return;
    }
    let Ok(mut conn) = db.get().await else { return };
    let row = characters::table
        .filter(characters::id.eq(character_id))
        .filter(characters::user_id.eq(user_id))
        .select(CharacterDbEntryCharacterWalletInventory::as_select())
        .first(&mut conn)
        .await
        .optional();
    let row = match row {
        Ok(Some(row)) => row,
        Ok(None) => return,
        Err(e) => {
            warn!("arena: between-rounds loadout for {character_uuid} not reloaded: {e}");
            return;
        }
    };
    let mut lo = loadout_from_row(&row);
    // A between-rounds reload replaces the fighter's loadout: keep the mark.
    mark_if_test_account(&mut lo, user_id);
    let staged = registry.stage_between_rounds_loadout(&character_uuid, lo);
    info!("arena: between-rounds loadout for {character_uuid} staged={staged}");
}

/// Build the op54 round-start PROFILE character JSON, **trimmed to retail's
/// schema**. Retail's opponent profile is rejected by the client's deserializer
/// when it carries keys retail never sends (capture-proven by the field-diff of
/// session 506: the client then never loads the opponent's resources and the
/// match hangs at "Connecting").
///
/// We serialize the same `CompleteCharacterWithIdAndData` the rest of the server
/// uses (the structs ARE the camelCase wire format — see `blades_lib`), then
/// post-process the JSON `Value` so the profile is schema-identical to retail —
/// WITHOUT touching the global structs (they back GET /character, transfers,
/// initial sync, etc.; this transform is profile-specific):
///   - drop the top-level `challengeSeason` key (retail's profile has none);
///   - replace `data` with an object containing ONLY `customization` — drop
///     `dialog` and `new-flags` entirely (retail's `data` is customization-only;
///     `customization.CharacterUID` = the opponent's avatar appearance and is
///     preserved verbatim).
///
/// On any (unexpected) serialize/shape error this returns whatever serialized,
/// matching the previous `unwrap_or_default()` behaviour (never panics the actor).
fn build_profile_character_json(
    data: &blades_lib::user_data::CompleteCharacterData,
    id: Uuid,
    character: &blades_lib::user_data::CompleteCharacter,
) -> String {
    let serialized =
        match serde_json::to_string(&blades_lib::user_data::CompleteCharacterWithIdAndData {
            data: data.clone(),
            id,
            character: character.clone(),
        }) {
            Ok(s) => s,
            Err(_) => return String::new(),
        };
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&serialized) else {
        return serialized;
    };
    if let Some(obj) = value.as_object_mut() {
        // retail's profile has no `challengeSeason`, `completedQuests`,
        // `globalShopOffers`, or top-level `highestLevelArenaReachedTimeSecs` —
        // capture-proven from the reassembled op54 PROFILEs in sessions 486/506
        // (including the 39,532-byte largest captured frame). The timestamp DOES
        // belong inside each pvpSeasonHistory entry; it does not belong at profile
        // top level.
        // The client's profile deserializer rejects an opponent profile that carries
        // keys retail never sends, so `OnUserMessage` never fires, the opponent's
        // loadout/appearance never loads, and the match hangs at "Connecting". Our
        // profile was 31047 B (34700 B on the wire, 26 ENet fragments) vs retail's
        // 17008 B (20776 B, 16 fragments); `completedQuests` (~4.9 KB) was the bulk of
        // the divergence. Dropping these matches retail's exact profile schema.
        // [diffed live 2026-06-19: WolfWalker s2c op54 vs retail s506 op54 char "Blank".]
        obj.remove("challengeSeason");
        obj.remove("completedQuests");
        obj.remove("globalShopOffers");
        obj.remove("highestLevelArenaReachedTimeSecs");
        // retail's `data` is `customization`-only — rebuild it from scratch so
        // `dialog` / `new-flags` are dropped, not blanked.
        let customization = obj
            .get("data")
            .and_then(|d| d.get("customization"))
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));
        obj.insert(
            "data".to_string(),
            serde_json::json!({ "customization": customization }),
        );
    }
    serde_json::to_string(&value).unwrap_or(serialized)
}

/// Largest complete retail op54 PROFILE frame in the reassembled capture corpus.
/// Session 486 carries this exact 39,532-byte frame: 36,158 bytes of character JSON,
/// 3,354 bytes of equipped-items JSON, and the 20-byte NetData/frame envelope.
///
/// This is a transport envelope, not a save-data cap. Report #163's two human matches
/// isolated the distinction: the viewer receiving a 40,788-byte opponent profile
/// completed the setup handshake but never produced combat input, while the other
/// viewer received 27,680 bytes and fought normally. The same split repeated twice.
/// Keep the stored character intact and trim only the oldest archived season snapshots
/// from the opponent-only wire projection when it exceeds retail's proven envelope.
const RETAIL_MAX_OP54_PROFILE_BYTES: usize = 39_532;

fn profile_frame_len(character_json: &str, equipped_json: &str) -> usize {
    crate::arena::combat::messages::player_profile(0, equipped_json, character_json, false).len()
}

fn fit_profile_to_retail_transport_envelope(
    character_json: String,
    equipped_json: &str,
    character_id: Uuid,
) -> String {
    let original_len = profile_frame_len(&character_json, equipped_json);
    if original_len <= RETAIL_MAX_OP54_PROFILE_BYTES {
        return character_json;
    }

    let Ok(mut profile) = serde_json::from_str::<serde_json::Value>(&character_json) else {
        warn!(
            "arena profile: character {character_id} is {original_len} B on wire but its JSON \
             cannot be parsed for the retail transport envelope"
        );
        return character_json;
    };

    // Retail's history values carry the within-season timestamp. Oldest first; a
    // missing timestamp sorts as zero. UUID tie-breaking keeps the projection stable.
    let mut oldest: Vec<(String, i64)> = profile
        .get("pvpSeasonHistory")
        .and_then(|v| v.as_object())
        .map(|history| {
            history
                .iter()
                .map(|(season_id, snapshot)| {
                    (
                        season_id.clone(),
                        snapshot
                            .get("highestLevelArenaReachedTimeSecs")
                            .and_then(|v| v.as_i64())
                            .unwrap_or(0),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    oldest.sort_by(|a, b| (a.1, &a.0).cmp(&(b.1, &b.0)));

    let mut candidate = character_json;
    let mut removed = 0usize;
    for (season_id, _) in oldest {
        let Some(history) = profile
            .get_mut("pvpSeasonHistory")
            .and_then(|v| v.as_object_mut())
        else {
            break;
        };
        history.remove(&season_id);
        removed += 1;
        let Ok(serialized) = serde_json::to_string(&profile) else {
            break;
        };
        let new_len = profile_frame_len(&serialized, equipped_json);
        candidate = serialized;
        if new_len <= RETAIL_MAX_OP54_PROFILE_BYTES {
            warn!(
                "arena profile: character {character_id} was {original_len} B on wire; omitted \
                 {removed} oldest archived season snapshot(s) from op54 only → {new_len} B \
                 (stored save remains unchanged)"
            );
            return candidate;
        }
    }

    let final_len = profile_frame_len(&candidate, equipped_json);
    warn!(
        "arena profile: character {character_id} remains {final_len} B after omitting {removed} \
         archived season snapshot(s); no live combat/profile field was removed"
    );
    candidate
}

/// True iff the ghost would be a **self-match** against the human — i.e. they
/// resolve to the SAME (non-empty) character UUID. The client links each Avatar
/// net-object to its Player by this UUID (the op50 spawn `p4`), so a ghost whose
/// `CharacterUID` equals the local player's cannot be built as a *distinct*
/// opponent actor: `PvpEncounter.SpawnOpponent`/`OnOpponentLoaded` never fires and
/// the match hangs at "Connecting" even though both players' resources load.
/// (Empty UUIDs — a starter loadout — never count as a self-match.)
fn is_self_match(human_char_uuid: &str, ghost_char_uuid: &str) -> bool {
    !ghost_char_uuid.is_empty() && ghost_char_uuid == human_char_uuid
}

/// True iff a loaded `characters` row has a non-empty `data.customization` — the
/// opponent avatar's appearance. A bot WITHOUT it renders nothing and the client's
/// resource-load hangs at "Connecting", so solo-bot selection filters on this.
fn row_has_customization(r: &CharacterDbEntryCharacterWalletInventory) -> bool {
    serde_json::to_value(&r.data.0)
        .ok()
        .and_then(|v| v.get("customization").cloned())
        .and_then(|c| c.as_object().map(|o| !o.is_empty()))
        .unwrap_or(false)
}

/// True iff a loaded `characters` row has anything equipped.
///
/// Tracker #409 (2026-10-17): a new player's first Arena fight was against a
/// level-1 AI with an EMPTY loadout — no weapon, no armour. The client draws such
/// a fighter bare-handed, and with no weapon there is no wind-up to read, so the
/// player cannot see when to raise the shield. The roster row ("cfff") was an
/// unplayed starter shell; 13 players drew it 39 times in 30 days. Retail never
/// matched anyone against an unequipped fighter, because every real opponent had
/// at least the tutorial gear on.
///
/// Tracker #977 (2026-12-31): "anything equipped" was not enough. An AI copy in
/// full armour with no weapon (empty hands on the reporter's screenshot; the
/// server swinging its level fallback, Slashing only) passed, was drawn three
/// times in one night, and stood still with empty hands while it hit people.
/// Armed means a weapon in the weapon slot.
fn row_has_gear(r: &CharacterDbEntryCharacterWalletInventory) -> bool {
    let weapon_slot = Uuid::parse_str(WEAPON_SLOT).expect("the weapon slot is a valid UUID");
    r.inventory
        .0
        .loadout
        .equipped_items
        .0
        .contains_key(&weapon_slot)
}

/// The equipment slot that holds the weapon (`character_ops` maps it, type 2).
pub(crate) const WEAPON_SLOT: &str = "417e79de-c810-42f8-8273-f9759df6ae25";

/// A row a bot may be built from: it renders (customization) and it is armed
/// (a weapon). Every bot-eligibility check goes through this one predicate so the
/// draw and the recent-opponent guard cannot disagree about who is eligible.
fn row_is_presentable(r: &CharacterDbEntryCharacterWalletInventory) -> bool {
    row_has_customization(r) && row_has_gear(r)
}

/// The strength of a loaded `characters` row, for the bot draw's bracket.
///
/// Reads the SAME two fields `load_skill` reads for a queueing human —
/// `character.level` and `character.matchmakingPvpTrophies` — but off the already
/// loaded row rather than a second query, since `pick_bot_loadout` has the whole
/// pool in hand. `None` is impossible today (both are non-optional on
/// `CompleteCharacter`) and is kept as the shape so a future nullable column
/// degrades to "unknown, don't block" rather than to a level of 0.
fn skill_of_row(r: &CharacterDbEntryCharacterWalletInventory) -> Option<Skill> {
    Some(Skill {
        level: r.character.0.level as i32,
        trophies: r.character.0.matchmaking_pvp_trophies,
    })
}

/// Has this character ever actually fought, so its rating means anything?
///
/// A character that has never played carries `matchmakingPvpTrophies: 0`, and 0 on
/// that axis is indistinguishable from "the weakest fighter on the server". It is
/// not the same claim: one is unrated, the other is measured.
///
/// It matters because every fresh mimic is unrated. Measured on production
/// 2026-09-18: of 16 complete, never-played characters at level 68-100 — the exact
/// pool a strong player should be sparring against — all 16 sat at 0, so the
/// highest-rated human on the server (883) could not be bracketed against a single
/// one of them however many were opted in. Adding roster would not have fixed it.
fn is_rated(r: &CharacterDbEntryCharacterWalletInventory) -> bool {
    r.character.0.number_pvp_match_played > 0
}

/// One row of the bot pool, as [`pick_bot_index`] sees it: the candidate's
/// character UUID, whether its profile is COMPLETE enough to render, and its
/// strength (`None` when the row's level/trophies could not be read).
/// One row of the bot pool: character UUID, whether the profile is COMPLETE
/// enough to render, its strength, and whether that strength is MEASURED — see
/// [`is_rated`]. An unrated candidate is bracketed on level alone.
pub type BotCandidate = (String, bool, Option<Skill>, bool);

/// The outcome of a bot draw.
///
/// `step` is the bracket the chosen candidate satisfied, or `None` when no tier
/// had anybody and the draw fell back to "any eligible opponent". Callers need
/// that distinction: a fallback draw is a mismatch we tolerate to start a match
/// at all, and tracker #49 showed it happening silently for months.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BotDraw {
    pub index: usize,
    pub step: Option<(i32, i64)>,
}

/// How AI opponents are picked — level first, variety second, cups last.
///
/// Tracker #945 / decision td-945 (owner, 2026-12-29: "yes — match by level").
/// Tim (level 48, ~1,400 cups) had 34 AI fights in 7 days against only 16
/// different opponents, the top three four times each, many of them level
/// 72-78. The draw walked the human bracket ([`BRACKET_STEPS`]), which gates
/// rated bots on cups AND level, so a mid-level player with many cups was
/// pushed towards high-level bots with similar cups, and the tightest step that
/// offered three was all he ever saw.
///
/// Now level distance is the main criterion and cups are only a tie-break (the
/// nearest-bot fallback ranks by level gap, then cup gap). The economy is not
/// affected: a bot is priced at the human's own cups (`price_bot_profile_for_match`),
/// whatever its own count. The fight's difficulty-by-cups scaling (#842/#898,
/// `combat::bot_strength`) reads the human's cups too, so it is unchanged.
///
/// Every number here is a lever; to revert td-945, set `pool_target` to
/// [`MIN_BOT_POOL`] and `recent_fights` to 3 (the old `avoid_recent_opponents`
/// default).
pub struct AiPickTuning {
    /// Level windows (± levels from the player), tightest first. The widest is
    /// the human bracket's widest level gap — a bot never sits further away than
    /// a human could have, while anyone is inside it.
    pub level_windows: &'static [i32],
    /// Widen until a window holds this many fresh candidates (td-945 option A:
    /// "at least ~30").
    pub pool_target: usize,
    /// When no window reaches `pool_target`, the widest window up to this gap
    /// that still offers [`MIN_BOT_POOL`] is used — variety alone never pulls the
    /// draw further than this from the player's level.
    pub comfort_window: i32,
    /// AI opponents from the player's last this-many solo fights are skipped
    /// (td-945: "prefer ones the player hasn't met in their last 10 fights").
    pub recent_fights: usize,
}

pub const AI_PICK: AiPickTuning = AiPickTuning {
    level_windows: &[3, 6, 10, 15, 20],
    pool_target: 30,
    comfort_window: 10,
    recent_fights: 10,
};

/// The tightest human-bracket step this candidate satisfies against the player,
/// or `None`. Reporting only (logs, `should_widen`): a rated candidate is held
/// to both axes, an unrated one to level alone (see [`is_rated`]).
fn bracket_step_of(h: Skill, c: &BotCandidate) -> Option<(i32, i64)> {
    let skill = c.2?;
    BRACKET_STEPS.into_iter().find(|&step| {
        if c.3 {
            within_step(h, skill, step)
        } else {
            (h.level - skill.level).abs() <= step.0
        }
    })
}

/// Choose the level tier to draw from. `pool` is already filtered to eligible,
/// fresh candidates. Returns the tier (indices into `candidates`) and whether it
/// is inside the widest level window.
fn level_tier(candidates: &[BotCandidate], pool: &[usize], h: Skill) -> (Vec<usize>, bool) {
    let within = |w: i32| -> Vec<usize> {
        pool.iter()
            .copied()
            .filter(|&i| {
                candidates[i]
                    .2
                    .is_some_and(|c| (h.level - c.level).abs() <= w)
            })
            .collect()
    };
    let tiers: Vec<(i32, Vec<usize>)> = AI_PICK
        .level_windows
        .iter()
        .map(|&w| (w, within(w)))
        .collect();
    // 1. The tightest window with a full pool to rotate through.
    if let Some((_, t)) = tiers.iter().find(|(_, t)| t.len() >= AI_PICK.pool_target) {
        return (t.clone(), true);
    }
    // 2. Otherwise the WIDEST window inside the comfort gap that offers a choice —
    //    as much variety as we can have without leaving the player's level band.
    if let Some((_, t)) = tiers
        .iter()
        .rev()
        .find(|(w, t)| *w <= AI_PICK.comfort_window && t.len() >= MIN_BOT_POOL)
    {
        return (t.clone(), true);
    }
    // 3. Beyond the comfort gap: the tightest window that offers a choice, else
    //    the widest non-empty one (tracker #49: never leave the bracket while
    //    somebody is inside it).
    if let Some((_, t)) = tiers.iter().find(|(_, t)| t.len() >= MIN_BOT_POOL) {
        return (t.clone(), true);
    }
    if let Some((_, t)) = tiers.iter().rev().find(|(_, t)| !t.is_empty()) {
        return (t.clone(), true);
    }
    // 4. Nobody inside even the widest window: the MIN_BOT_POOL nearest by level
    //    gap, then cup gap for rated rows (tracker #409 — a level-6 player drew
    //    81, 93 and 86 while 28, 40 and 43 were eligible). Unreadable rows last.
    let mut nearest = pool.to_vec();
    nearest.sort_by_key(|&i| match candidates[i].2 {
        Some(c) => (
            0u8,
            (h.level - c.level).abs(),
            if candidates[i].3 {
                (h.trophies - c.trophies).abs()
            } else {
                0
            },
        ),
        None => (1u8, i32::MAX, i64::MAX),
    });
    nearest.truncate(MIN_BOT_POOL);
    (nearest, false)
}

/// [`pick_bot_index_avoiding`] with no fight history — the shape the older
/// tests were written against.
#[cfg(test)]
fn pick_bot_index(
    candidates: &[BotCandidate],
    human_char_uuid: &str,
    human: Option<Skill>,
    gsid: Uuid,
) -> Option<BotDraw> {
    pick_bot_index_avoiding(candidates, human_char_uuid, human, gsid, &[])
}

/// Pure selection: from the candidate pool, choose a bot that is COMPLETE
/// (renders), distinct from the human (not a self-match), NEAR THE HUMAN'S LEVEL,
/// and not one of the human's recent AI opponents. Returns `None` only if no
/// candidate is complete and distinct.
///
/// `recent` lists the character UUIDs of the player's recent AI opponents, most
/// recent first. See [`AI_PICK`] for the rule and its levers (tracker #945).
///
/// History of the rule, which the tests still pin:
/// * tracker #24 / #49 — bots used to ignore level entirely (a level-43 player
///   drew 89, 93, 66, 89); the draw never leaves the level bracket while somebody
///   is inside it.
/// * tracker #409 — with nobody inside, take one of the NEAREST, not anyone.
/// * 2026-09-18 — a tier must offer a choice ([`MIN_BOT_POOL`]), or one character
///   is fought for ever.
/// * tracker #945 — level, not cups, is the criterion; widen for a pool of
///   ~30 inside the comfort band; skip the last 10 opponents.
///
/// It is a PREFERENCE, never a gate: an unfair or repeated bot beats no opponent.
/// Freshness yields to level: if skipping recent opponents would push the draw
/// outside every level window, the history is shortened (10 → 5 → 2 → 1 → 0)
/// until a near-level opponent is available again — a rematch at your level beats
/// a stranger 30 levels above you.
fn pick_bot_index_avoiding(
    candidates: &[BotCandidate],
    human_char_uuid: &str,
    human: Option<Skill>,
    gsid: Uuid,
    recent: &[String],
) -> Option<BotDraw> {
    let eligible: Vec<usize> = candidates
        .iter()
        .enumerate()
        .filter(|(_, (uuid, complete, _, _))| *complete && !is_self_match(human_char_uuid, uuid))
        .map(|(i, _)| i)
        .collect();
    if eligible.is_empty() {
        return None;
    }
    // Rotate by the (random) gsid's first byte → variety across matches, deterministic
    // for a given match. No RNG (Date/rand are unavailable/undesired in this actor).
    let seed = gsid.as_bytes()[0] as usize;
    let rotate = |pool: &[usize]| pool[seed % pool.len()];

    let recent = &recent[..recent.len().min(AI_PICK.recent_fights)];
    let mut keep = recent.len();
    let mut last: Option<Vec<usize>> = None;
    loop {
        let avoid = &recent[..keep];
        let fresh: Vec<usize> = eligible
            .iter()
            .copied()
            .filter(|&i| {
                !avoid
                    .iter()
                    .any(|r| r.eq_ignore_ascii_case(&candidates[i].0))
            })
            .collect();
        if !fresh.is_empty() {
            let Some(h) = human else {
                return Some(BotDraw {
                    index: rotate(&fresh),
                    step: None,
                });
            };
            let (tier, in_band) = level_tier(candidates, &fresh, h);
            if in_band || keep == 0 {
                // With history fully dropped and still nobody in band, the
                // nearest-of-everyone tier is the answer.
                let tier = if in_band { tier } else { last.unwrap_or(tier) };
                let index = rotate(&tier);
                return Some(BotDraw {
                    index,
                    step: bracket_step_of(h, &candidates[index]),
                });
            }
            // Out of band with history applied: remember the first (freshest)
            // fallback, in case shortening the history finds nobody in band either.
            last.get_or_insert(tier);
        }
        if keep == 0 {
            // Unreachable: `eligible` is non-empty, so `fresh` is too at keep 0.
            return None;
        }
        keep /= 2;
    }
}

/// Load a SOLO-match bot opponent: a real, COMPLETE, distinct character so the bot has a
/// non-empty op54 PROFILE (a visible/bindable/killable opponent + a resolvable match-end
/// card — the 2026-07-03 solo-bot fix). Pool = the checkbox-managed
/// `arena_ai_mimics` roster after its first management write; before that, the
/// configured `ARENA_BOT_USER_IDS` roster is retained for a safe rollout. With
/// neither configured, any OTHER character in the DB remains the legacy fallback.
/// Filters to complete + non-self and rotates by gsid.
/// The suffix a bot opponent's name carries so a player can tell at a glance that
/// they are not fighting a person.
///
/// Requested 2026-08-03. It matters for a reason beyond politeness: a solo match
/// loads a REAL, complete character from the bot roster, so the opponent shows a
/// real player's name, gear and appearance. Without a marker there is no way to
/// know whether you just beat a human or a script — and no way to know whether a
/// loss is worth taking personally.
const BOT_NAME_SUFFIX: &str = " (AI)";

/// What the engine calls a fighter with no name (`engine.rs`, the op50 Player
/// spawn). Duplicated deliberately and named, so the two cannot silently diverge
/// into "Fighter" on one path and " (AI)" on the other.
const BOT_FALLBACK_NAME: &str = "Fighter";

/// Mark a loadout as a bot's, everywhere the client reads a name.
///
/// The name reaches the client TWICE and they must agree, or the HUD and the
/// match-end card disagree about who you fought:
///   * `display_name` — the op50 Player spawn's name field (`engine.rs`), and what
///     `fighter_display_name` feeds into the match-end result card;
///   * `name` inside `profile_character_json` — the op54 PROFILE, which is what the
///     client actually renders for the opponent's plate.
///
/// Idempotent: `load_bot_loadout` has two return paths and a future third would
/// otherwise be able to produce "Blank (AI) (AI)".
/// Whether this loadout is one of ours, not a player's.
///
/// The marker is the display-name suffix [`BOT_NAME_SUFFIX`] that
/// [`mark_loadout_as_bot`] applies — there is no separate flag on the wire, and
/// the suffix is what the player sees, so it is the honest definition. Reading
/// it through this function rather than re-spelling the suffix is what keeps
/// the two from drifting; `the_bot_marker_round_trips` pins that.
pub fn is_bot_loadout(lo: &crate::arena::combat::Loadout) -> bool {
    lo.display_name.ends_with(BOT_NAME_SUFFIX)
}

/// The suffix a developer's device-locked alt carries (owner, 2026-11-24): it
/// meets real players, and they must be able to tell it is a test character.
/// Parentheses are reserved for these system labels — no player name has one.
pub(crate) const TEST_NAME_SUFFIX: &str = " (TST)";

/// Whether this fighter is a developer's device-locked alt. The single source
/// for "this fight moves no cups and is not head-to-head": the flag is set from
/// the ACCOUNT ([`mark_loadout_as_test`]), so renaming a character cannot make
/// it count, and stripping the label cannot make a test fight rank.
pub fn is_test_loadout(lo: &crate::arena::combat::Loadout) -> bool {
    lo.dev_test
}

/// Whether to fight as (TST). The account decides; when it cannot be read
/// (pool or query failure) this FAILS CLOSED on the stored label: parentheses
/// are reserved, so only a lock writes " (TST)" into a name, and a test
/// character must never fight for cups because a read failed.
fn is_test_fighter(by_account: Option<bool>, stored_name: &str) -> bool {
    by_account.unwrap_or_else(|| {
        stored_name
            .trim_end()
            .ends_with(TEST_NAME_SUFFIX.trim_start())
    })
}

/// [`mark_loadout_as_test`] when `user_id` is a lock child (in-memory account
/// list, falling back to the stored label when that is not loaded).
fn mark_if_test_account(lo: &mut crate::arena::combat::Loadout, user_id: Uuid) {
    if is_test_fighter(crate::dev_alt_lock::known_child(user_id), &lo.display_name) {
        mark_loadout_as_test(lo);
    }
}

/// Mark a loadout as a test character's: the account flag, and " (TST)" on both
/// places the client reads a name (op50 `display_name`, op54 profile `name`).
/// Idempotent — the lock already stores the suffix in the character's name.
pub(crate) fn mark_loadout_as_test(lo: &mut crate::arena::combat::Loadout) {
    lo.dev_test = true;
    if lo.display_name.is_empty() {
        lo.display_name = format!("{BOT_FALLBACK_NAME}{TEST_NAME_SUFFIX}");
    } else if !lo.display_name.ends_with(TEST_NAME_SUFFIX) {
        lo.display_name.push_str(TEST_NAME_SUFFIX);
    }
    if let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&lo.profile_character_json) {
        if let Some(name) = v.get_mut("name").and_then(|n| n.as_str().map(String::from)) {
            if !name.ends_with(TEST_NAME_SUFFIX) {
                v["name"] = serde_json::Value::String(format!("{name}{TEST_NAME_SUFFIX}"));
                lo.profile_character_json = v.to_string();
            }
        }
    }
}

fn mark_loadout_as_bot(lo: &mut crate::arena::combat::Loadout) {
    if lo.display_name.is_empty() {
        // The `starter()` fallback carries no name, and the engine substitutes
        // "Fighter" for an empty one when it writes the op50 Player spawn. Appending
        // to "" would make the field non-empty and defeat that, putting a bare
        // " (AI)" on screen — so spell out the same fallback here.
        lo.display_name = format!("{BOT_FALLBACK_NAME}{BOT_NAME_SUFFIX}");
    } else if !lo.display_name.ends_with(BOT_NAME_SUFFIX) {
        lo.display_name.push_str(BOT_NAME_SUFFIX);
    }
    // The profile is JSON we built ourselves a moment ago, so a parse failure here
    // means it was already malformed; leave it alone rather than replacing a broken
    // profile with a differently broken one — an unnamed opponent still fights.
    if let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&lo.profile_character_json) {
        if let Some(name) = v.get_mut("name").and_then(|n| n.as_str().map(String::from)) {
            if !name.ends_with(BOT_NAME_SUFFIX) {
                v["name"] = serde_json::Value::String(format!("{name}{BOT_NAME_SUFFIX}"));
                lo.profile_character_json = v.to_string();
            }
        }
    }
}

fn price_bot_profile_for_match(
    lo: &mut crate::arena::combat::Loadout,
    config: &RankingConfig,
    human: Option<Skill>,
    human_live_trophies: Option<i64>,
    gsid: Uuid,
) {
    let Some(human) = human else { return };
    let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&lo.profile_character_json) else {
        return;
    };
    let mimic_matchmaking = v
        .get("matchmakingPvpTrophies")
        .and_then(|x| x.as_i64())
        .unwrap_or(0);
    let own_trophies = human_live_trophies.unwrap_or(human.trophies);
    let price = ranking::bot_pricing_trophies(config, own_trophies, mimic_matchmaking, gsid, 0);
    if let Some(obj) = v.as_object_mut() {
        obj.insert("pvpTrophies".into(), serde_json::Value::from(price));
        obj.insert(
            "matchmakingPvpTrophies".into(),
            serde_json::Value::from(price),
        );
    }
    lo.profile_character_json = v.to_string();
}

fn live_pvp_trophies_from_loadout(lo: &crate::arena::combat::Loadout) -> Option<i64> {
    serde_json::from_str::<serde_json::Value>(&lo.profile_character_json)
        .ok()
        .and_then(|v| v.get("pvpTrophies").and_then(|x| x.as_i64()))
}

async fn recent_bot_opponents(
    conn: &mut PooledConnection<'_, AsyncPgConnection>,
    human_char_uuid: &str,
    limit: usize,
) -> Vec<Uuid> {
    if limit == 0 {
        return Vec::new();
    }
    let Ok(human_id) = Uuid::parse_str(human_char_uuid) else {
        return Vec::new();
    };
    #[derive(diesel::QueryableByName)]
    struct Row {
        #[diesel(sql_type = diesel::sql_types::Uuid)]
        opponent_character_id: Uuid,
    }
    diesel::sql_query(
        "SELECT r.opponent_character_id \
         FROM arena_match_results r \
         WHERE r.character_id = $1 AND r.opponent_character_id IS NOT NULL \
           AND r.is_h2h = false \
         ORDER BY r.recorded_at DESC, r.id DESC LIMIT $2",
    )
    .bind::<diesel::sql_types::Uuid, _>(human_id)
    .bind::<diesel::sql_types::BigInt, _>(limit as i64)
    .get_results::<Row>(conn)
    .await
    .map(|rows| rows.into_iter().map(|r| r.opponent_character_id).collect())
    .unwrap_or_default()
}

/// Whether the match is human vs human, for the daily h2h counts.
fn h2h_pair_matches_today_applies<T>(paired: bool, bots: usize, loadouts: &[T]) -> bool {
    paired && bots == 0 && loadouts.len() >= 2
}

async fn pair_daily_h2h_count(db: &Option<DbPool>, a: &str, b: &str) -> usize {
    let (Some(db), Ok(a), Ok(b)) = (db, Uuid::parse_str(a), Uuid::parse_str(b)) else {
        return 0;
    };
    let Ok(mut conn) = db.get().await else {
        return 0;
    };
    #[derive(diesel::QueryableByName)]
    struct CountRow {
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        count: i64,
    }
    let count = diesel::sql_query(
        "SELECT COUNT(DISTINCT r.game_session_id) AS count \
         FROM arena_match_results r \
         WHERE ((r.character_id = $1 AND r.opponent_character_id = $2) \
             OR (r.character_id = $2 AND r.opponent_character_id = $1)) \
           AND r.is_h2h = true \
           AND r.recorded_at >= (date_trunc('day', now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC')",
    )
    .bind::<diesel::sql_types::Uuid, _>(a)
    .bind::<diesel::sql_types::Uuid, _>(b)
    .get_result::<CountRow>(&mut conn)
    .await
    .map(|r| r.count.max(0) as usize)
    .unwrap_or(0);
    count
}

/// Load a bot opponent and ALWAYS mark it. A thin wrapper over
/// [`pick_bot_loadout`] for one reason: that function has four return paths
/// (no DB, no connection, a picked row, the starter fallback) and an unmarked one
/// ships a bot wearing a real player's name. Marking here instead of at each
/// return makes an unmarked path impossible to write.
async fn load_bot_loadout(
    db: &Option<DbPool>,
    human_char_uuid: &str,
    human: Option<Skill>,
    config: &ArenaConfig,
    ranking_config: &RankingConfig,
    human_live_trophies: Option<i64>,
    gsid: Uuid,
    // Characters currently inside a live match — never drawn as a bot.
    busy: &std::collections::HashSet<String>,
) -> crate::arena::combat::Loadout {
    let mut lo = pick_bot_loadout(db, human_char_uuid, human, config, gsid, busy).await;
    mark_loadout_as_bot(&mut lo);
    price_bot_profile_for_match(&mut lo, ranking_config, human, human_live_trophies, gsid);
    lo
}

/// The checkbox-managed AI roster: every character listed in `arena_ai_mimics`
/// (each an isolated copy, see `ai_mimic_alt`). Split out so a database test
/// can prove what the matchmaker actually loads, not a re-spelling of it.
async fn load_managed_roster(
    conn: &mut AsyncPgConnection,
) -> Result<Vec<CharacterDbEntryCharacterWalletInventory>, diesel::result::Error> {
    characters::table
        .inner_join(arena_ai_mimics::table)
        .select(CharacterDbEntryCharacterWalletInventory::as_select())
        .load(conn)
        .await
}

async fn pick_bot_loadout(
    db: &Option<DbPool>,
    human_char_uuid: &str,
    human: Option<Skill>,
    config: &ArenaConfig,
    gsid: Uuid,
    busy: &std::collections::HashSet<String>,
) -> crate::arena::combat::Loadout {
    use crate::arena::combat::loadout;
    let Some(db) = db else {
        return loadout::starter();
    };
    let Ok(mut conn) = db.get().await else {
        return loadout::starter();
    };

    let managed = arena_ai_mimic_control::table
        .filter(arena_ai_mimic_control::singleton.eq(true))
        .select(arena_ai_mimic_control::managed)
        .first::<bool>(&mut conn)
        .await
        .unwrap_or_else(|error| {
            // Fail closed: once checkbox consent exists, a transient control-table
            // read error must not widen matchmaking back to arbitrary characters.
            warn!("matchmaker: AI mimic control read failed; using the managed pool: {error}");
            true
        });
    let source = roster_source(managed, !config.bot_user_ids.is_empty());
    let mut rows: Vec<CharacterDbEntryCharacterWalletInventory> = match source {
        BotRosterSource::Managed => load_managed_roster(&mut conn).await.unwrap_or_default(),
        BotRosterSource::LegacyEnv => characters::table
            .filter(characters::user_id.eq_any(config.bot_user_ids.clone()))
            .select(CharacterDbEntryCharacterWalletInventory::as_select())
            .load(&mut conn)
            .await
            .unwrap_or_default(),
        BotRosterSource::WideFallback => load_wide_pool(&mut conn, human_char_uuid).await,
    };

    // A BOT IS A COPY, NEVER THE CHARACTER SOMEBODY IS PLAYING.
    //
    // Owner's rule, 2026-09-23. `is_self_match` already refuses a ghost built
    // from the human it is fighting; this is the wider case — a character in
    // SOMEONE ELSE's live match. Handing that out as a bot is not a copy of a
    // character, it is the character, being fought in two places at once.
    //
    // Dropped before the draw rather than after, so a busy character cannot win
    // the bracket and then be discarded, leaving a worse fight than the pool
    // could have given.
    rows.retain(|r| !busy.contains(&r.id.to_string().to_lowercase()));
    // ...AND NEVER THE ROW OF SOMEONE WHO IS LOGGED IN (tracker #577).
    //
    // `busy` only covers characters inside a live match. The roster also held rows
    // whose owners play them every day (Shoyr, st1wkr, LagorPing, Huge Goober on
    // 2026-11-21): the legacy `ARENA_BOT_USER_IDS` migration seeded original rows,
    // not copies. A user with an unexpired game session is playing that row, so it
    // is not a copy and must not be drawn. Their mimic copies stay eligible.
    let logged_in = users_with_live_sessions(&mut conn).await;
    drop_rows_of_logged_in_users(&mut rows, &logged_in);
    // Nor a developer's lock child: it would come out as "X (TST) (AI)", a copy
    // of a test copy of a real alt.
    let lock_children = crate::dev_alt_lock::lock_child_users(&mut conn)
        .await
        .unwrap_or_default();
    drop_rows_of_logged_in_users(&mut rows, &lock_children);
    // The player's recent AI opponents, skipped by the draw (tracker #945). The
    // ranking config's `avoid_recent_opponents` can lengthen the history but not
    // shorten it below `AI_PICK.recent_fights`.
    let ranking_config = ranking::load(db).await.config;
    let recent: Vec<String> = recent_bot_opponents(
        &mut conn,
        human_char_uuid,
        AI_PICK
            .recent_fights
            .max(ranking_config.bot.avoid_recent_opponents),
    )
    .await
    .iter()
    .map(Uuid::to_string)
    .collect();

    let mut candidates: Vec<BotCandidate> = rows.iter().map(candidate_of_row).collect();
    let mut draw = pick_bot_index_avoiding(&candidates, human_char_uuid, human, gsid, &recent);

    // THE ROSTER IS A PREFERENCE, NOT A CAGE (tracker #49).
    //
    // A curated `ARENA_BOT_USER_IDS` roster keeps opponents complete and
    // presentable, but it is small. When nobody in it is inside even the widest
    // bracket step, honouring the roster means handing the player a wildly
    // mismatched fight — the reported case was a level 43 / 49-trophy player drawn
    // against a level 68 / 790-trophy bot, 25 levels and 741 trophies above him,
    // while three characters within the TIGHTEST step existed outside the roster.
    //
    // Two preferences collided and the roster silently won. The bracket is the one
    // the player feels, so when the roster cannot satisfy it, widen to the whole
    // character pool and take a bracketed opponent from there. Completeness is not
    // sacrificed: the wider pool goes through the same `row_is_presentable`
    // filter, so an unrenderable or unarmed character still cannot be drawn.
    //
    // Only ever a widening — if the wider pool has nobody bracketed either, the
    // roster draw stands.
    if should_widen(source, human, draw) {
        let mut wide_rows = load_wide_pool(&mut conn, human_char_uuid).await;
        wide_rows.retain(|r| !busy.contains(&r.id.to_string().to_lowercase()));
        drop_rows_of_logged_in_users(&mut wide_rows, &logged_in);
        drop_rows_of_logged_in_users(&mut wide_rows, &lock_children);
        let wide_candidates: Vec<BotCandidate> = wide_rows.iter().map(candidate_of_row).collect();
        if let Some(d) =
            pick_bot_index_avoiding(&wide_candidates, human_char_uuid, human, gsid, &recent)
            && d.step.is_some()
        {
            info!(
                "matchmaker: the {}-character legacy bot roster had nobody inside the bracket for \
                     this player — widened to the full character pool ({} candidates) and drew a \
                     bracketed opponent instead",
                candidates.len(),
                wide_candidates.len(),
            );
            rows = wide_rows;
            candidates = wide_candidates;
            draw = Some(d);
        }
    }

    match draw {
        Some(d) => {
            if let (Some(h), Some(b)) = (human, candidates[d.index].2) {
                let (dl, dt) = ((b.level - h.level).abs(), (b.trophies - h.trophies).abs());
                if d.step.is_some() {
                    info!(
                        "matchmaker: bot drawn at level {} / {} trophies vs the player's {} / {} \
                         (level gap {}, trophy gap {}) from a pool of {}",
                        b.level,
                        b.trophies,
                        h.level,
                        h.trophies,
                        dl,
                        dt,
                        candidates.len(),
                    );
                } else {
                    // Previously silent. This is the line that would have explained
                    // tracker #49 the first time it happened instead of months later.
                    warn!(
                        "matchmaker: NO bracketed opponent anywhere for a player at level {} / {} \
                         trophies — drew level {} / {} (level gap {}, trophy gap {}) from a pool \
                         of {}. The widest step is {:?}; this match is a known mismatch. Transfer \
                         a character near this player's strength to fix it.",
                        h.level,
                        h.trophies,
                        b.level,
                        b.trophies,
                        dl,
                        dt,
                        candidates.len(),
                        BRACKET_STEPS[BRACKET_STEPS.len() - 1],
                    );
                }
            }
            loadout_from_row(&rows[d.index])
        }
        None => {
            warn!(
                "matchmaker: no COMPLETE distinct bot character available (pool {}) — returning \
                 the empty sentinel so the allocation guard can reject this match. Select a \
                 complete character with the Mimic as AI checkbox.",
                candidates.len()
            );
            loadout::starter()
        }
    }
}

/// Should a roster draw be widened to the whole character pool?
///
/// Split out from [`pick_bot_loadout`] so the decision is testable without a
/// database — the bug in tracker #49 was entirely in this condition being absent,
/// and a condition only reachable through a live Postgres is a condition nobody
/// tests.
///
/// True only when all three hold: a roster is actually configured (otherwise we
/// are already looking at the whole pool), the player's strength is known
/// (otherwise there is no bracket to satisfy), and the draw did not satisfy any
/// bracket step (including "no draw at all").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BotRosterSource {
    /// Database checkboxes are authoritative. Never escape this consent list.
    Managed,
    /// Transitional `ARENA_BOT_USER_IDS`; retains tracker #49's widening rule.
    LegacyEnv,
    /// No configured roster yet, so the whole character table is already in use.
    WideFallback,
}

fn roster_source(managed: bool, has_legacy_env: bool) -> BotRosterSource {
    if managed {
        BotRosterSource::Managed
    } else if has_legacy_env {
        BotRosterSource::LegacyEnv
    } else {
        BotRosterSource::WideFallback
    }
}

fn should_widen(source: BotRosterSource, human: Option<Skill>, draw: Option<BotDraw>) -> bool {
    // A manually managed roster is a consent boundary, not merely a curation
    // preference. Never draw an unchecked player's character to improve a match.
    if source != BotRosterSource::LegacyEnv || human.is_none() {
        return false;
    }
    match draw {
        None => true,
        Some(d) => d.step.is_none(),
    }
}

/// One bot-pool row as [`pick_bot_index`] sees it.
fn candidate_of_row(r: &CharacterDbEntryCharacterWalletInventory) -> BotCandidate {
    (
        r.id.to_string(),
        row_is_presentable(r),
        skill_of_row(r),
        is_rated(r),
    )
}

/// Every OTHER character, capped. The pool used when no roster is configured, and
/// the widening the roster path falls back to when the bracket cannot be met.
/// Users holding an unexpired game session — i.e. people currently playing their
/// own character. Fail open to an empty set: a transient read error must not
/// empty the bot pool (the in-match `busy` filter still applies).
async fn users_with_live_sessions(conn: &mut AsyncPgConnection) -> std::collections::HashSet<Uuid> {
    sessions::table
        .filter(sessions::expires_at.gt(chrono::Utc::now()))
        .select(sessions::user_id)
        .load::<Uuid>(conn)
        .await
        .map(|v| v.into_iter().collect())
        .unwrap_or_else(|error| {
            warn!("matchmaker: live-session read failed; not filtering logged-in owners: {error}");
            Default::default()
        })
}

/// Drop every candidate row owned by a logged-in user (tracker #577).
fn drop_rows_of_logged_in_users(
    rows: &mut Vec<CharacterDbEntryCharacterWalletInventory>,
    logged_in: &std::collections::HashSet<Uuid>,
) {
    rows.retain(|r| !logged_in.contains(&r.user_id));
}

async fn load_wide_pool(
    conn: &mut PooledConnection<'_, AsyncPgConnection>,
    human_char_uuid: &str,
) -> Vec<CharacterDbEntryCharacterWalletInventory> {
    let mut q = characters::table
        .select(CharacterDbEntryCharacterWalletInventory::as_select())
        .limit(200)
        .into_boxed();
    if let Ok(h) = Uuid::parse_str(human_char_uuid) {
        q = q.filter(characters::id.ne(h));
    }
    q.load(conn).await.unwrap_or_default()
}

#[cfg(test)]
mod human_priority_tests {
    use super::*;

    fn cfg() -> ArenaConfig {
        ArenaConfig {
            public_advertise_host: None,
            advertise_host: "127.0.0.1".into(),
            udp_port: 7777,
            max_concurrent_matches: 4,
            max_queued_players: 64,
            full_grace_secs: 15,
            solo_fallback_secs: 4,
            debug_ghost_user_id: None,
            bot_user_ids: Vec::new(),
            immediate_bot_users: Vec::new(),
            ai_only_users: Vec::new(),
            busy_fallback_secs: 230,
            recent_fallback_secs: 30,
            recent_window_secs: 300,
            bot_delay_min_secs: 0,
            bot_delay_max_secs: 0,
            prefight_cancel_cooldown_secs: 0,
            humans_first_cooldown_secs: 0,
            humans_first_max_wait_secs: 0,
            humans_first_active_cooldown_secs: 0,
            humans_first_active_max_wait_secs: 0,
            active_min_h2h: 0,
            active_window_days: 28,
            reconnect: crate::arena::match_registry::ReconnectPolicy::OFF,
        }
    }

    /// Tier ordering. Someone standing in the queue beats everything: the deadline is
    /// then just "stop honouring the bracket", not "wait for a maybe".
    #[test]
    fn the_tiers_are_ordered_waiting_then_live_then_recent_then_solo() {
        let c = cfg();
        let secs = |d: Duration| d.as_secs();
        assert_eq!(
            secs(fallback_delay(&c, 0, 0, 0)),
            c.solo_fallback_secs,
            "alone"
        );
        assert_eq!(
            secs(fallback_delay(&c, 0, 1, 0)),
            c.recent_fallback_secs,
            "seen lately"
        );
        assert_eq!(
            secs(fallback_delay(&c, 1, 1, 0)),
            c.busy_fallback_secs,
            "mid-match wins over recent"
        );
        assert_eq!(
            secs(fallback_delay(&c, 1, 1, 1)),
            c.solo_fallback_secs,
            "somebody queued RIGHT NOW outranks both — pair them, do not hold the door"
        );
    }

    /// The recent tier must clear a whole fight plus the results card, or two players
    /// trading fights drop out of each other's window mid-cycle.
    #[test]
    fn the_recent_window_outlasts_a_human_ai_match() {
        let c = cfg();
        // The five measured human-vs-AI matches from the 2026-08-03 prod trace in
        // `ArenaConfig::busy_fallback_secs`.
        let longest = *[81u64, 110, 78, 110, 84].iter().max().expect("non-empty");
        assert!(
            c.recent_window_secs > longest * 2,
            "recent window {}s must comfortably span a fight ({}s) plus a re-queue",
            c.recent_window_secs,
            longest
        );
        assert!(
            c.recent_fallback_secs > c.solo_fallback_secs,
            "the recent tier has to actually be longer than the solo one"
        );
    }

    /// 30 s is not arbitrary: it is the first deadline at which the whole bracket
    /// schedule is reachable. Below it the later widening steps are unreachable, which
    /// is the defect this PR is about — pinned so a tuning change has to see it.
    #[test]
    fn the_recent_tier_lets_the_bracket_fully_widen() {
        let c = cfg();
        let unlimited_at = (0..600)
            .find(|s| bracket_for(Duration::from_secs(*s)).is_none())
            .expect("the bracket gives up eventually");
        assert!(
            c.recent_fallback_secs >= unlimited_at,
            "recent tier {}s should reach the bracket's give-up point ({}s)",
            c.recent_fallback_secs,
            unlimited_at
        );
    }

    /// A player's own arrivals must not put them in the recent tier — that would mean a
    /// genuinely lone player waits 30 s for nobody.
    #[test]
    fn my_own_arrivals_do_not_count_as_company() {
        let now = Instant::now();
        let me = Uuid::new_v4();
        let log = vec![
            (me, now - Duration::from_secs(10)),
            (me, now - Duration::from_secs(200)),
        ];
        assert_eq!(
            others_recent(&log, me, Duration::from_secs(300), now),
            0,
            "queueing repeatedly alone must stay the solo tier"
        );
    }

    /// Distinct others are counted once; anyone outside the window is forgotten.
    #[test]
    fn others_recent_dedupes_and_expires() {
        let now = Instant::now();
        let me = Uuid::new_v4();
        let other = Uuid::new_v4();
        let ancient = Uuid::new_v4();
        let log = vec![
            (other, now - Duration::from_secs(30)),
            (other, now - Duration::from_secs(60)),
            (ancient, now - Duration::from_secs(3600)),
            (me, now),
        ];
        assert_eq!(
            others_recent(&log, me, Duration::from_secs(300), now),
            1,
            "one distinct other inside the window; the hour-old one is gone"
        );
    }

    /// THE CASE THE OWNER DESCRIBED: "if one is fighting an AI, let them finish before
    /// matching the other human to an AI, so they _will_ always match."
    ///
    /// B has been holding the queue open through A's fight (busy tier, 230 s). A's match
    /// ends, so `live_human_count()` drops and the tier falls to `recent`. Naively the
    /// deadline recomputes to `B.since + 30 s` — which, 100 s in, is 70 s IN THE PAST, so
    /// B is handed a bot at the exact moment A becomes free. B must instead get a fresh
    /// 30 s in which A can re-queue.
    #[test]
    fn a_deadline_never_jumps_into_the_past_when_the_arena_empties() {
        let now = Instant::now();
        let since = now - Duration::from_secs(100);
        let recent_delay = Duration::from_secs(30);

        let naive = since + recent_delay;
        assert!(
            naive < now,
            "precondition: the naive deadline is already behind us"
        );

        // Tier falls 2 (busy) -> 1 (recent).
        let floor = next_floor(
            since + Duration::from_secs(230),
            2,
            1,
            since,
            recent_delay,
            now,
        );
        assert!(
            floor > now,
            "the ticket must get a fresh grace window, not be botted the instant the \
             other player becomes available"
        );
        assert_eq!(
            floor,
            now + recent_delay,
            "the grace is the new tier's full delay, from now"
        );
    }

    /// A rising tier extends the deadline and never shortens it.
    #[test]
    fn a_rising_tier_only_ever_extends() {
        let now = Instant::now();
        let since = now - Duration::from_secs(3);
        let short = since + Duration::from_secs(4);
        let floor = next_floor(short, 0, 2, since, Duration::from_secs(230), now);
        assert_eq!(
            floor,
            since + Duration::from_secs(230),
            "solo -> busy extends"
        );
        assert!(floor > short);
    }

    /// A steady tier is stable — the floor must not creep forward every pass, or a
    /// ticket in a quiet arena would never fall back at all.
    #[test]
    fn a_steady_tier_does_not_creep() {
        let now = Instant::now();
        let since = now - Duration::from_secs(2);
        let delay = Duration::from_secs(4);
        let first = next_floor(since + delay, 0, 0, since, delay, now);
        let second = next_floor(first, 0, 0, since, delay, now + Duration::from_millis(500));
        assert_eq!(first, second, "same tier, same floor — no creep");
        assert_eq!(first, since + delay);
    }

    /// THE REPORTED BUG, second half. After the first human-vs-human match:
    /// "I changed to dwarven mail and frost, but it looked like I was fighting flappety
    /// in dragon bone... I think I may have fought you in my equipment too."
    ///
    /// An account can own several characters. `load_loadout` used to run
    /// `characters WHERE user_id = ?` and take `rows.into_iter().next()` — whatever
    /// Postgres returned first, with no ORDER BY. So the arena fought as an ARBITRARY
    /// character: wrong gear, wrong name, wrong stats, and the choice free to change
    /// between queries.
    ///
    /// The client tells us which character is queueing, in `matches/create`'s
    /// `playerId`. We bound the body to `_body` and threw it away.
    #[test]
    fn the_named_character_is_the_one_that_enters_the_arena() {
        let wanted = Uuid::new_v4();
        let rows = vec![
            character_row(Uuid::new_v4(), 900, 100), // strongest, and NOT the one playing
            character_row(wanted, 120, 41),          // the character actually queueing
        ];
        let picked = pick_character(rows, Some(wanted)).expect("a row is returned");
        assert_eq!(
            picked.id, wanted,
            "the arena must field the character the client named, not the best one on \
             the account"
        );
    }

    /// `playerId` arrives from the client, so it is not trusted on its own — the query
    /// is always scoped by user_id as well. Here the named id is simply not among this
    /// user's rows, which is what a forged or stale id looks like by the time it reaches
    /// the picker: fall back rather than return nothing.
    #[test]
    fn an_unknown_character_id_falls_back_instead_of_stranding_the_player() {
        let mine = Uuid::new_v4();
        let rows = vec![character_row(mine, 300, 55)];
        let picked = pick_character(rows, Some(Uuid::new_v4())).expect("falls back");
        assert_eq!(
            picked.id, mine,
            "an id this user does not own must not select it"
        );
    }

    /// No character named: deterministic, and the SAME ordering `load_skill` uses. These
    /// used to disagree — skill took the max across all characters, the loadout took an
    /// arbitrary row — so a player could be bracketed as their strongest character and
    /// fight as another.
    #[test]
    fn the_fallback_is_the_strongest_character_not_an_arbitrary_row() {
        let best = Uuid::new_v4();
        let rows = vec![
            character_row(Uuid::new_v4(), 100, 90),
            character_row(best, 850, 60), // highest trophies wins, as load_skill does
            character_row(Uuid::new_v4(), 300, 99),
        ];
        assert_eq!(pick_character(rows, None).expect("a row").id, best);
    }

    /// Trophies first, level only as the tie-break — matching `load_skill`'s
    /// `max_by_key(|s| (s.trophies, s.level))` exactly.
    #[test]
    fn the_fallback_breaks_trophy_ties_by_level() {
        let higher_level = Uuid::new_v4();
        let rows = vec![
            character_row(Uuid::new_v4(), 400, 30),
            character_row(higher_level, 400, 80),
        ];
        assert_eq!(pick_character(rows, None).expect("a row").id, higher_level);
    }

    /// An account with no characters must not panic — matchmaking degrades to the
    /// starter loadout rather than refusing to queue.
    #[test]
    fn no_characters_is_none_not_a_panic() {
        assert!(pick_character(Vec::new(), Some(Uuid::new_v4())).is_none());
        assert!(pick_character(Vec::new(), None).is_none());
    }

    fn character_row(
        id: Uuid,
        trophies: i64,
        level: u16,
    ) -> crate::models::CharacterDbEntryCharacterWalletInventory {
        use crate::json_db::JsonDbWrapper;
        let mut c = blades_lib::user_data::CompleteCharacter::default();
        c.matchmaking_pvp_trophies = trophies;
        c.level = level;
        crate::models::CharacterDbEntryCharacterWalletInventory {
            id,
            user_id: Uuid::new_v4(),
            character: JsonDbWrapper(c),
            data: JsonDbWrapper(Default::default()),
            wallet: JsonDbWrapper(Default::default()),
            inventory: JsonDbWrapper(blades_lib::user_data::CompleteInventory {
                backpack: Default::default(),
                loadout: Default::default(),
                treasury: Default::default(),
                overflow_treasury: Default::default(),
                backpack_version: 1,
                treasury_version: 0,
            }),
            server_state: JsonDbWrapper(Default::default()),
        }
    }

    /// THE REPORTED BUG. Two testers press Fight seconds apart and never meet.
    ///
    /// The bracket and the solo fallback were designed independently and their
    /// constants disagree: the opening bracket (5 levels / 150 trophies) lasts 10 s,
    /// but a lone player falls back to a bot after 4 s. So a pair outside that opening
    /// bracket sits in `waiting` together and BOTH are handed a bot six seconds before
    /// the bracket would first have widened. The later bracket steps are unreachable in
    /// a two-player arena.
    ///
    /// Fails on the pre-fix code: the deadline branch resolved to a bot without ever
    /// looking at `waiting`.
    #[test]
    fn two_humans_outside_the_bracket_still_meet_at_last_call() {
        let now = Instant::now();
        // 18 levels and 400 trophies apart — refused by every bracket step until 20 s.
        let me = Some(Skill {
            level: 62,
            trophies: 610,
        });
        let adventurer = Some(Skill {
            level: 44,
            trophies: 210,
        });

        // They ARE mutually refused for the whole window before the bot fires.
        let solo = Duration::from_secs(cfg().solo_fallback_secs);
        assert!(
            !compatible(me, adventurer, solo),
            "precondition: the bracket still refuses this pair when the bot deadline fires"
        );

        // At last call the bracket is dropped and the human is taken.
        let me_user = Uuid::new_v4();
        let waiting = [(adventurer, now - Duration::from_secs(2), Uuid::new_v4())];
        assert_eq!(
            last_call_partner(&waiting, me, me_user, now),
            Some(0),
            "a human out of bracket must beat a bot at the deadline"
        );
    }

    /// The constant relationship that caused the bug, pinned so a future edit to either
    /// side has to look at the other. If the solo fallback ever outlives the opening
    /// bracket step this assertion stops being interesting — and the last-call path
    /// stops being load-bearing.
    #[test]
    fn the_opening_bracket_outlives_the_solo_fallback() {
        let solo = cfg().solo_fallback_secs;
        let opening_step_ends = (0..)
            .find(|s| bracket_for(Duration::from_secs(*s)) != bracket_for(Duration::ZERO))
            .expect("the bracket widens at some point");
        assert!(
            solo < opening_step_ends,
            "solo fallback {solo}s vs first widening at {opening_step_ends}s — if the \
             fallback no longer fires inside the opening bracket, revisit last_call_partner"
        );
    }

    /// Last call still prefers the closest opponent — it drops the bracket, not the
    /// ordering. Otherwise a third player joining would make pairings arbitrary.
    #[test]
    fn last_call_takes_the_closest_human() {
        let now = Instant::now();
        let me = Some(Skill {
            level: 50,
            trophies: 400,
        });
        let far = Some(Skill {
            level: 90,
            trophies: 900,
        });
        let near = Some(Skill {
            level: 58,
            trophies: 480,
        });
        let me_user = Uuid::new_v4();
        let waiting = [
            (far, now - Duration::from_secs(9), Uuid::new_v4()),
            (near, now - Duration::from_secs(1), Uuid::new_v4()),
        ];
        assert_eq!(
            last_call_partner(&waiting, me, me_user, now),
            Some(1),
            "closest in trophies wins even though the other waited longer"
        );
    }

    /// Equal gaps fall back to whoever has waited longest, so nobody is starved.
    #[test]
    fn last_call_breaks_ties_by_waiting_longest() {
        let now = Instant::now();
        let me = Some(Skill {
            level: 50,
            trophies: 400,
        });
        let a = Some(Skill {
            level: 55,
            trophies: 500,
        });
        let b = Some(Skill {
            level: 45,
            trophies: 300,
        });
        let me_user = Uuid::new_v4();
        let waiting = [
            (a, now - Duration::from_secs(1), Uuid::new_v4()),
            (b, now - Duration::from_secs(8), Uuid::new_v4()),
        ];
        assert_eq!(
            last_call_partner(&waiting, me, me_user, now),
            Some(1),
            "same 100-trophy gap either way — the longer wait breaks it"
        );
    }

    /// NEVER YOURSELF, EVEN AT LAST CALL.
    ///
    /// Two devices signed into one account both queue. The bracket refuses
    /// nobody at last call, so before this guard the queue would hand the
    /// player their own ticket — and because both sides resolve the same
    /// character UUID, `PvpEncounter.SpawnOpponent` never fires and the match
    /// hangs at "Connecting" for both. The bot path has refused this since the
    /// ghost work (`is_self_match`); the human path did not.
    ///
    /// The owner described retail's rule from the other side: opening the same
    /// alt on a second device logged the first one out, so the situation could
    /// not arise there.
    #[test]
    fn last_call_never_pairs_an_account_with_itself() {
        let now = Instant::now();
        let me_user = Uuid::new_v4();
        let me = Some(Skill {
            level: 50,
            trophies: 400,
        });

        // My own second ticket is the ONLY thing waiting: a bot, not a mirror.
        let mine = [(me, now - Duration::from_secs(9), me_user)];
        assert_eq!(
            last_call_partner(&mine, me, me_user, now),
            None,
            "my own second device must not be offered as my opponent"
        );

        // CONTROL: the identical shape from a different account IS taken, so
        // the guard is refusing the account and not the skill or the wait.
        let theirs = [(me, now - Duration::from_secs(9), Uuid::new_v4())];
        assert_eq!(
            last_call_partner(&theirs, me, me_user, now),
            Some(0),
            "the control: a different account with the same skill still pairs"
        );
    }

    /// And with a real opponent also waiting, my own ticket is skipped rather
    /// than the whole queue being abandoned — even when mine is the closer
    /// match on trophies and has waited longer, which is when a naive guard
    /// would still pick it.
    #[test]
    fn last_call_skips_my_own_ticket_and_takes_the_other_human() {
        let now = Instant::now();
        let me_user = Uuid::new_v4();
        let me = Some(Skill {
            level: 50,
            trophies: 400,
        });
        let distant = Some(Skill {
            level: 90,
            trophies: 900,
        });
        let waiting = [
            // Mine: identical trophies (gap 0) and the longest wait.
            (me, now - Duration::from_secs(20), me_user),
            (distant, now - Duration::from_secs(1), Uuid::new_v4()),
        ];
        assert_eq!(
            last_call_partner(&waiting, me, me_user, now),
            Some(1),
            "the far stranger beats my own perfectly-matched ticket"
        );
    }

    /// An empty queue must still yield a bot. The whole point of the fallback is that a
    /// lone tester gets a fight; last call must not strand them.
    #[test]
    fn last_call_with_nobody_waiting_still_falls_back_to_a_bot() {
        let me = Some(Skill {
            level: 50,
            trophies: 400,
        });
        assert_eq!(
            last_call_partner(&[], me, Uuid::new_v4(), Instant::now()),
            None,
            "nobody waiting -> no partner -> the bot path stays reachable"
        );
    }

    /// An unknown skill on either side must not exclude someone from last call — the
    /// same rule `compatible` follows. A failed lookup should cost pairing quality, not
    /// the match.
    #[test]
    fn last_call_accepts_an_unknown_skill() {
        let now = Instant::now();
        let waiting = [(None, now - Duration::from_secs(3), Uuid::new_v4())];
        assert_eq!(
            last_call_partner(
                &waiting,
                Some(Skill {
                    level: 50,
                    trophies: 400
                }),
                Uuid::new_v4(),
                now
            ),
            Some(0),
            "unknown skill still beats a bot"
        );
        assert_eq!(
            last_call_partner(
                &[(
                    Some(Skill {
                        level: 1,
                        trophies: 0
                    }),
                    now,
                    Uuid::new_v4()
                )],
                None,
                Uuid::new_v4(),
                now
            ),
            Some(0),
            "and the lone player's own unknown skill must not strand them either"
        );
    }

    /// Alone in the arena → a bot straight away. This is the case the 4 s fallback
    /// was written for and it must not regress: one tester must never sit in
    /// "Searching".
    #[test]
    fn a_lone_player_still_gets_a_bot_fast() {
        assert_eq!(fallback_delay(&cfg(), 0, 0, 0), Duration::from_secs(4));
    }

    /// Somebody else is mid-match → hold the queue open for them.
    #[test]
    fn a_busy_arena_makes_the_bot_wait() {
        assert_eq!(fallback_delay(&cfg(), 1, 0, 0), Duration::from_secs(230));
        assert_eq!(fallback_delay(&cfg(), 7, 0, 0), Duration::from_secs(230));
    }

    /// **The reason for the number.** Prod 2026-08-03: two players shared the arena
    /// for six minutes and never met, because their cycles were offset by ~50 s and
    /// the fallback was 4 s. Measured human-vs-AI matches were 81, 110, 78, 110 and
    /// 84 seconds — mean 92.6, longest 110.
    ///
    /// For the second player to arrive while the first is still queued, the wait has
    /// to outlast a whole match plus the menu time before a re-queue. One match is
    /// not enough; this asserts the default clears the LONGEST observed match with
    /// room to spare, which is what "100-200 % longer" buys.
    #[test]
    fn the_busy_wait_outlasts_a_whole_human_ai_match() {
        const OBSERVED_MATCH_SECS: &[u64] = &[81, 110, 78, 110, 84];
        let mean = OBSERVED_MATCH_SECS.iter().sum::<u64>() / OBSERVED_MATCH_SECS.len() as u64;
        let longest = *OBSERVED_MATCH_SECS.iter().max().unwrap();
        let busy = cfg().busy_fallback_secs;

        assert!(
            busy >= mean * 2,
            "the busy wait ({busy}s) must be at least 100% longer than the mean \
             human-vs-AI match ({mean}s), or two offset players still miss each other"
        );
        assert!(
            busy <= mean * 3,
            "…and at most 200% longer ({}s), or a player whose opponent quietly left \
             waits absurdly long before the deadline collapses",
            mean * 3
        );
        assert!(
            busy > longest,
            "it must clear the LONGEST observed match ({longest}s), not just the mean"
        );
    }

    /// **The wiring.** Everything above passes even if the loop never asks the
    /// registry how many people are playing — so this drives the seam that actually
    /// reads it, with a real registry and a real admitted peer.
    #[test]
    fn the_deadline_reflects_who_is_actually_playing() {
        use crate::arena::combat::Loadout;
        let reg = MatchRegistry::new(4);
        let config = cfg();
        let since = Instant::now();

        // Empty arena → the fast deadline.
        assert_eq!(
            fallback_deadline(&config, &reg, since, 0, 0, false, None, Instant::now()).0,
            since + Duration::from_secs(4),
            "nobody else is playing, so a lone player must not be made to wait"
        );

        // One human mid-match → the long deadline.
        let psid = "aaaaaaaa-0000-0000-0000-000000000000";
        assert!(reg.allocate_with_bots(
            &[psid.to_string()],
            vec![Loadout::default(), Loadout::default()],
            Uuid::new_v4(),
            1,
        ));
        let peer: std::net::SocketAddr = "10.0.0.1:5000".parse().unwrap();
        assert!(reg.admit(peer, psid, &[7u8; 32]).is_some());
        assert_eq!(
            fallback_deadline(&config, &reg, since, 0, 0, false, None, Instant::now()).0,
            since + Duration::from_secs(230),
            "somebody is mid-match — hold the queue open for them"
        );

        // They leave → back to the fast deadline, so a departed player cannot strand
        // whoever is waiting.
        reg.remove(&peer);
        assert_eq!(
            fallback_deadline(&config, &reg, since, 0, 0, false, None, Instant::now()).0,
            since + Duration::from_secs(4),
            "the delay must collapse when the arena empties"
        );
    }

    /// The delay must be reachable from the environment without a code change — the
    /// right number is a matter of how many people are actually playing, and that
    /// changes without us.
    #[test]
    fn the_busy_wait_is_configurable_and_defaults_sanely() {
        // Defaults come from `from_env`; assert the default here rather than mutating
        // process env (which races other tests in the same binary).
        assert_eq!(cfg().busy_fallback_secs, 230);
        assert!(cfg().busy_fallback_secs > cfg().solo_fallback_secs);
    }

    /// CRE-HARNESS-BOT: a user on `ArenaConfig::immediate_bot_users` (env
    /// `ARENA_IMMEDIATE_BOT_USERS`) must get the bot the instant their ticket is
    /// looked at — no human wait at all, regardless of what else is going on in the
    /// arena. This is the scripted test-harness account's exemption, so 60-100
    /// automated arena runs are not each paying up to `recent_fallback_secs` (or
    /// `busy_fallback_secs` while a human is mid-match) waiting for an opponent that
    /// will never show up.
    #[test]
    fn immediate_bot_users_get_zero_wait() {
        let harness_user = Uuid::new_v4();
        let mut config = cfg();
        config.immediate_bot_users = vec![harness_user];
        assert!(is_immediate_bot_user(&config, harness_user));

        let reg = MatchRegistry::new(4);
        let since = Instant::now();
        let (deadline, _tier) =
            fallback_deadline(&config, &reg, since, 0, 0, true, None, Instant::now());
        assert_eq!(
            deadline, since,
            "an exempt user must get the bot with zero wait"
        );
    }

    /// The control: a normal (non-exempt) user must keep paying exactly the
    /// ordinary configured wait, even while somebody else is on the exemption
    /// list. The per-user exemption must never leak into anyone else's timing.
    #[test]
    fn non_exempt_users_keep_the_configured_wait() {
        let normal_user = Uuid::new_v4();
        let mut config = cfg();
        config.immediate_bot_users = vec![Uuid::new_v4()]; // somebody ELSE is exempt
        assert!(!is_immediate_bot_user(&config, normal_user));

        let reg = MatchRegistry::new(4);
        let since = Instant::now();
        let (deadline, _tier) =
            fallback_deadline(&config, &reg, since, 0, 0, false, None, Instant::now());
        assert_eq!(
            deadline,
            since + Duration::from_secs(config.solo_fallback_secs),
            "a normal user's wait must be untouched by someone else's exemption"
        );
    }

    /// An empty exemption list (the default, and what every deployment has today)
    /// must reproduce today's behaviour byte-for-byte. This is what makes the
    /// change safe to ship: nobody is exempt until the owner deliberately adds a
    /// UUID to `ARENA_IMMEDIATE_BOT_USERS`.
    #[test]
    fn empty_exemption_list_changes_nothing() {
        let config = cfg();
        assert!(
            config.immediate_bot_users.is_empty(),
            "the default roster is empty"
        );
        let anyone = Uuid::new_v4();
        assert!(!is_immediate_bot_user(&config, anyone));

        let reg = MatchRegistry::new(4);
        let since = Instant::now();
        assert_eq!(
            fallback_deadline(&config, &reg, since, 0, 0, false, None, Instant::now()).0,
            since + Duration::from_secs(config.solo_fallback_secs),
            "an empty exemption list must reproduce today's ordinary solo-fallback wait"
        );
    }
}

#[cfg(test)]
mod bot_pick_tests {
    use super::*;

    /// One equipped item in `slot`.
    fn equipped_in(loadout: &mut blades_lib::user_data::Loadout, slot: Uuid) {
        let item: blades_lib::user_data::SingleEquippedItem =
            serde_json::from_value(serde_json::json!({
                "id": Uuid::new_v4(),
                "slot": slot,
                "itemTemplateId": Uuid::new_v4(),
            }))
            .expect("a minimal equipped item deserializes");
        loadout.equipped_items.0.insert(slot, item);
    }

    /// A weapon in the weapon slot, so a test row counts as armed (`row_has_gear`).
    fn one_equipped_item() -> blades_lib::user_data::Loadout {
        let mut loadout = blades_lib::user_data::Loadout::default();
        equipped_in(&mut loadout, Uuid::parse_str(WEAPON_SLOT).unwrap());
        loadout
    }

    /// Armour in every other slot and nothing in the weapon slot: Sheogorath's AI
    /// copy as tracker #977 met it.
    fn armour_without_a_weapon() -> blades_lib::user_data::Loadout {
        let mut loadout = blades_lib::user_data::Loadout::default();
        for slot in [
            "48021ab1-a1a6-487b-80a4-ca472a4d0c77", // helmet
            "897a600c-91d6-4449-af09-173da88a907e", // chest
            "58b6d121-2e23-4fa4-b892-c92ae2e2c4c5", // gauntlets
            "e273a4d7-fb87-4f7e-8f1e-398be59afbcb", // boots
            "959c1931-bf85-4587-92ec-8ecaa58b06d5", // ring
            "36d141e4-7783-466c-9565-6f90f09de428", // necklace
        ] {
            equipped_in(&mut loadout, Uuid::parse_str(slot).unwrap());
        }
        loadout
    }

    /// Tracker #977: a copy in full armour with empty hands is not armed. Fails on
    /// the pre-fix predicate, which accepted any equipped item.
    #[test]
    fn armour_without_a_weapon_is_not_bot_eligible() {
        let mut empty_handed = renderable_row(Uuid::new_v4());
        empty_handed.inventory.0.loadout = armour_without_a_weapon();
        assert!(
            !row_is_presentable(&empty_handed),
            "a fighter with no weapon has no wind-up to read"
        );
        assert!(
            !candidate_of_row(&empty_handed).1,
            "the draw sees the same verdict"
        );
        assert!(row_is_presentable(&renderable_row(Uuid::new_v4())));
    }

    fn renderable_row(id: Uuid) -> CharacterDbEntryCharacterWalletInventory {
        use crate::json_db::JsonDbWrapper;
        let mut character = blades_lib::user_data::CompleteCharacter::default();
        character.level = 50;
        character.matchmaking_pvp_trophies = 500;
        CharacterDbEntryCharacterWalletInventory {
            id,
            user_id: Uuid::new_v4(),
            character: JsonDbWrapper(character),
            data: JsonDbWrapper(blades_lib::user_data::CompleteCharacterData {
                customization: serde_json::json!({"CharacterUID": id.to_string()}),
                new_flags: serde_json::json!({}),
                dialog: serde_json::json!({}),
            }),
            wallet: JsonDbWrapper(Default::default()),
            inventory: JsonDbWrapper(blades_lib::user_data::CompleteInventory {
                backpack: Default::default(),
                loadout: one_equipped_item(),
                treasury: Default::default(),
                overflow_treasury: Default::default(),
                backpack_version: 1,
                treasury_version: 0,
            }),
            server_state: JsonDbWrapper(Default::default()),
        }
    }

    /// Tracker #568: the round-1 profile is built from the loadout BEFORE the client
    /// can report its hide-helmet toggle (op61 arrives between rounds only), so the
    /// loadout must start from the value remembered on the character.
    #[test]
    fn the_loadout_starts_with_the_remembered_hide_helmet() {
        let mut hider = renderable_row(Uuid::new_v4());
        hider.server_state.0.arena_hide_helmet = Some(true);
        assert!(loadout_from_row(&hider).hide_helmet);

        let mut shower = renderable_row(Uuid::new_v4());
        shower.server_state.0.arena_hide_helmet = Some(false);
        assert!(!loadout_from_row(&shower).hide_helmet);
        assert!(
            !loadout_from_row(&renderable_row(Uuid::new_v4())).hide_helmet,
            "never reported: helmet shown, as before"
        );
    }

    /// Tracker #409: an unequipped character is never drawn as a bot, even when
    /// it is the only one inside the bracket. Fails on the pre-fix code, which
    /// only asked for customization.
    #[test]
    fn an_unarmed_character_is_not_bot_eligible() {
        let armed = renderable_row(Uuid::new_v4());
        let mut naked = renderable_row(Uuid::new_v4());
        naked.inventory.0.loadout = Default::default();

        assert!(row_is_presentable(&armed));
        assert!(
            !row_is_presentable(&naked),
            "an empty loadout must not be eligible"
        );
        assert!(candidate_of_row(&armed).1);
        assert!(
            !candidate_of_row(&naked).1,
            "the draw sees the same verdict"
        );
    }

    /// The draw itself, not just the predicate: with an armed and an unarmed row
    /// side by side, every gsid picks the armed one.
    #[test]
    fn the_draw_never_lands_on_the_unarmed_row() {
        let armed = renderable_row(Uuid::new_v4());
        let mut naked = renderable_row(Uuid::new_v4());
        naked.inventory.0.loadout = Default::default();
        let candidates = vec![candidate_of_row(&naked), candidate_of_row(&armed)];
        let human = Some(Skill {
            level: 50,
            trophies: 500,
        });
        for _ in 0..64 {
            let index = pick_bot_index(&candidates, "", human, Uuid::new_v4())
                .expect("the armed row is eligible");
            assert_eq!(index, 1, "drew the unarmed row");
        }
    }

    /// Tracker #409: with nobody inside any bracket step, the draw still takes
    /// one of the nearest bots. The reported case: a level-6 player drew levels
    /// 81, 93 and 86 while 28, 40 and 43 were eligible. Fails on the pre-fix code,
    /// which rotated over the whole eligible set.
    #[test]
    fn out_of_bracket_draw_takes_the_nearest_bots() {
        let levels = [81u16, 93, 28, 86, 40, 100, 43, 94];
        let rows: Vec<_> = levels
            .iter()
            .map(|&l| {
                let mut r = renderable_row(Uuid::new_v4());
                r.character.0.level = l;
                r.character.0.matchmaking_pvp_trophies = 0;
                r
            })
            .collect();
        let candidates: Vec<BotCandidate> = rows.iter().map(candidate_of_row).collect();
        let human = Some(Skill {
            level: 6,
            trophies: 32,
        });
        let mut drawn = std::collections::BTreeSet::new();
        for b in 0..=255u8 {
            let mut bytes = [0u8; 16];
            bytes[0] = b;
            let d = super::pick_bot_index(&candidates, "", human, Uuid::from_bytes(bytes))
                .expect("eligible bots exist");
            assert!(d.step.is_none(), "nobody is inside a bracket step");
            drawn.insert(levels[d.index]);
        }
        assert_eq!(
            drawn,
            [28u16, 40, 43].into_iter().collect(),
            "only the three nearest"
        );
    }

    /// A bot opponent must be identifiable as one, in BOTH places the client
    /// reads a name. Requested 2026-08-03: a solo match loads a real character
    /// from the bot roster, so without this the opponent wears a real player's
    /// name and there is no way to tell a script from a person.
    #[test]
    fn bot_loadout_is_marked_ai_in_both_name_fields() {
        let mut lo = crate::arena::combat::loadout::starter();
        lo.display_name = "Blank".into();
        lo.profile_character_json = r#"{"id":"abc","name":"Blank","tagId":7}"#.to_string();

        mark_loadout_as_bot(&mut lo);

        assert_eq!(lo.display_name, "Blank (AI)", "the op50 Player spawn name");
        let v: serde_json::Value =
            serde_json::from_str(&lo.profile_character_json).expect("profile stays valid JSON");
        assert_eq!(
            v["name"], "Blank (AI)",
            "the op54 PROFILE name the HUD renders"
        );
        // Everything else in the profile survives untouched — this is a rename,
        // not a rebuild.
        assert_eq!(v["id"], "abc");
        assert_eq!(v["tagId"], 7);
    }

    /// **The wiring, not just the helper.** The unit tests above pass even if
    /// nothing ever CALLS `mark_loadout_as_bot` — which is exactly how a fix ships
    /// green and does nothing. This drives the real entry point.
    ///
    /// The no-database path is the one testable without a pool, and it was also
    /// one of the two early returns the first version of this change forgot: a bot
    /// loaded with no DB came back wearing an unmarked name.
    #[test]
    fn load_bot_loadout_marks_even_the_no_database_path() {
        let config = ArenaConfig {
            public_advertise_host: None,
            advertise_host: "127.0.0.1".into(),
            udp_port: 7777,
            max_concurrent_matches: 4,
            max_queued_players: 64,
            full_grace_secs: 15,
            solo_fallback_secs: 15,
            debug_ghost_user_id: None,
            bot_user_ids: Vec::new(),
            immediate_bot_users: Vec::new(),
            ai_only_users: Vec::new(),
            busy_fallback_secs: 230,
            recent_fallback_secs: 30,
            recent_window_secs: 300,
            bot_delay_min_secs: 0,
            bot_delay_max_secs: 0,
            prefight_cancel_cooldown_secs: 0,
            humans_first_cooldown_secs: 0,
            humans_first_max_wait_secs: 0,
            humans_first_active_cooldown_secs: 0,
            humans_first_active_max_wait_secs: 0,
            active_min_h2h: 0,
            active_window_days: 28,
            reconnect: crate::arena::match_registry::ReconnectPolicy::OFF,
        };
        // No DB pool → the function's first early return. `block_on` because the
        // path never awaits anything real once `db` is None.
        let lo = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(load_bot_loadout(
                &None,
                "00000000-0000-0000-0000-000000000000",
                None,
                &config,
                &RankingConfig::default(),
                None,
                Uuid::nil(),
                &std::collections::HashSet::new(),
            ));
        assert!(
            lo.display_name.ends_with(" (AI)"),
            "a bot loaded without a database must still be marked, got {:?}",
            lo.display_name
        );
    }

    #[test]
    fn bot_profile_pricing_uses_live_human_trophies_not_matchmaking_high_water() {
        let mut lo = crate::arena::combat::loadout::starter();
        lo.profile_character_json =
            r#"{"name":"Blank","pvpTrophies":40,"matchmakingPvpTrophies":700}"#.to_string();
        let human = Some(Skill {
            level: 86,
            trophies: 2500,
        });

        price_bot_profile_for_match(
            &mut lo,
            &RankingConfig::default(),
            human,
            Some(120),
            Uuid::nil(),
        );

        let v: serde_json::Value = serde_json::from_str(&lo.profile_character_json).unwrap();
        assert_eq!(v["pvpTrophies"], 120);
        assert_eq!(v["matchmakingPvpTrophies"], 120);
    }

    #[test]
    fn debug_ghost_path_marks_and_prices_the_injected_bot() {
        let src = include_str!("matchmaker.rs");
        let debug_body = src
            .split("if bots > 0 {\n        if let Some(ghost_id) = config.debug_ghost_user_id")
            .nth(1)
            .expect("debug ghost branch exists")
            .split("// PRODUCTION BOT FILL")
            .next()
            .expect("debug ghost branch is before production bot fill");
        assert!(debug_body.contains("mark_loadout_as_bot(&mut lo)"));
        assert!(debug_body.contains("price_bot_profile_for_match("));
        assert!(debug_body.contains("human_live_trophies"));
        assert!(debug_body.contains("loadouts.push(lo)"));
    }

    // ── tracker #945 / td-945: match AI by level, spread the opponents ─────────

    /// Tim's pool as the decision described it: plenty of bots near his level
    /// (most of them with far fewer cups than his ~1,400) and a crowd of level
    /// 72-78 bots whose cups sit right next to his.
    fn tims_pool() -> Vec<BotCandidate> {
        let mut pool = Vec::new();
        for i in 0..30u32 {
            // Levels 38..=58, cups 250..=830: near his level, far below his cups.
            let level = 38 + (i % 21) as i32;
            pool.push(cand_at(
                &format!("aaaaaaaa-0000-0000-0000-{i:012}"),
                level,
                250 + 20 * i as i64,
            ));
        }
        for i in 0..40u32 {
            // Levels 72..=78, cups 1300..=1495: the ones he kept drawing.
            pool.push(cand_at(
                &format!("bbbbbbbb-0000-0000-0000-{i:012}"),
                72 + (i % 7) as i32,
                1300 + 5 * i as i64,
            ));
        }
        pool
    }

    fn tim() -> Option<Skill> {
        Some(Skill {
            level: 48,
            trophies: 1400,
        })
    }

    /// Plays `fights` solo fights in a row, feeding each opponent back into the
    /// history the way `recent_bot_opponents` does (most recent first).
    fn simulate(pool: &[BotCandidate], me: &str, who: Option<Skill>, fights: usize) -> Vec<usize> {
        let mut history: Vec<String> = Vec::new();
        let mut drawn = Vec::new();
        for f in 0..fights {
            // A spread of gsid first bytes, as random gsids would give.
            let seed = ((f * 97 + 13) % 256) as u8;
            let d =
                super::pick_bot_index_avoiding(pool, me, who, gsid_with_first_byte(seed), &history)
                    .expect("a draw");
            history.insert(0, pool[d.index].0.clone());
            drawn.push(d.index);
        }
        drawn
    }

    #[test]
    fn tims_case_draws_near_level_opponents() {
        let drawn = simulate(&tims_pool(), NOBODY, tim(), 34);
        let pool = tims_pool();
        let near = drawn
            .iter()
            .filter(|&&i| (pool[i].2.unwrap().level - 48).abs() <= AI_PICK.comfort_window)
            .count();
        assert!(
            near * 10 >= drawn.len() * 9,
            "at least 90% of Tim's fights must be within ±{} levels, got {near}/{}",
            AI_PICK.comfort_window,
            drawn.len()
        );
        assert!(
            drawn.iter().all(|&i| pool[i].2.unwrap().level < 72),
            "with 30 bots near his level available, no level 72-78 bot is drawn"
        );
    }

    #[test]
    fn the_repeat_penalty_spreads_34_fights_over_at_least_25_opponents() {
        let pool = tims_pool();
        let drawn = simulate(&pool, NOBODY, tim(), 34);
        let distinct: std::collections::BTreeSet<_> = drawn.iter().collect();
        assert!(
            distinct.len() >= 25,
            "34 fights should meet at least 25 different AI, met {}",
            distinct.len()
        );
        // And nobody is met twice within 10 fights while the pool allows it.
        for w in drawn.windows(AI_PICK.recent_fights + 1) {
            let first = w[0];
            assert!(
                !w[1..].contains(&first),
                "opponent {first} repeated within {} fights: {drawn:?}",
                AI_PICK.recent_fights
            );
        }
    }

    /// THE CONTROL for the repeat penalty: with no history the same draw is free
    /// to repeat, which is what the old 3-fight history allowed Tim.
    #[test]
    fn without_history_the_draw_repeats() {
        let pool = tims_pool();
        let first = super::pick_bot_index(&pool, NOBODY, tim(), gsid_with_first_byte(5))
            .unwrap()
            .index;
        let again = super::pick_bot_index(&pool, NOBODY, tim(), gsid_with_first_byte(5))
            .unwrap()
            .index;
        assert_eq!(first, again);
        let avoided = super::pick_bot_index_avoiding(
            &pool,
            NOBODY,
            tim(),
            gsid_with_first_byte(5),
            &[pool[first].0.clone()],
        )
        .unwrap()
        .index;
        assert_ne!(avoided, first, "the history must change the draw");
    }

    /// A tiny pool whose every member is in the history still yields a match,
    /// and still prefers the one met longest ago.
    #[test]
    fn a_tiny_pool_falls_back_to_a_rematch() {
        let pool = vec![
            cand_at("cccccccc-0000-0000-0000-000000000001", 48, 1400),
            cand_at("cccccccc-0000-0000-0000-000000000002", 49, 1390),
        ];
        let history = vec![pool[0].0.clone(), pool[1].0.clone()];
        for seed in 0u8..=255 {
            let d = super::pick_bot_index_avoiding(
                &pool,
                NOBODY,
                tim(),
                gsid_with_first_byte(seed),
                &history,
            )
            .expect("a two-bot pool must still give a match");
            assert_eq!(
                d.index, 1,
                "seed {seed}: the most recent opponent is skipped first"
            );
        }
        let one = vec![pool[0].clone()];
        assert_eq!(
            super::pick_bot_index_avoiding(&one, NOBODY, tim(), gsid_with_first_byte(0), &history)
                .map(|d| d.index),
            Some(0),
            "a one-bot pool rematches rather than refuses"
        );
    }

    /// Freshness yields to level: if the only near-level bots are recent ones, a
    /// rematch at your level beats a stranger 30 levels away.
    #[test]
    fn freshness_never_pushes_the_draw_out_of_the_level_band() {
        let pool = vec![
            cand_at("dddddddd-0000-0000-0000-000000000001", 48, 1400),
            cand_at("dddddddd-0000-0000-0000-000000000002", 78, 1400),
            cand_at("dddddddd-0000-0000-0000-000000000003", 80, 1400),
        ];
        let history = vec![pool[0].0.clone()];
        for seed in 0u8..=255 {
            let d = super::pick_bot_index_avoiding(
                &pool,
                NOBODY,
                tim(),
                gsid_with_first_byte(seed),
                &history,
            )
            .unwrap();
            assert_eq!(d.index, 0, "seed {seed}");
        }
    }

    /// The history never lets the player fight themselves, and the case of the
    /// candidate UUID does not matter.
    #[test]
    fn self_match_is_refused_even_with_history() {
        let me = "eeeeeeee-0000-0000-0000-000000000001";
        let pool = vec![
            cand_at(me, 48, 1400),
            cand_at("EEEEEEEE-0000-0000-0000-000000000002", 60, 1400),
        ];
        let history = vec!["eeeeeeee-0000-0000-0000-000000000002".to_string()];
        for seed in 0u8..=255 {
            let d = super::pick_bot_index_avoiding(
                &pool,
                me,
                tim(),
                gsid_with_first_byte(seed),
                &history,
            );
            assert_eq!(d.map(|d| d.index), Some(1), "seed {seed}");
        }
        assert!(
            super::pick_bot_index_avoiding(&pool[..1], me, tim(), gsid_with_first_byte(0), &[])
                .is_none(),
            "a pool holding only yourself has no opponent"
        );
    }

    /// The widest AI level window is the human bracket's widest level gap, so a
    /// bot is never further from the player than a human could be.
    #[test]
    fn the_ai_windows_end_at_the_human_bracket() {
        assert_eq!(
            AI_PICK.level_windows.last().copied(),
            Some(BRACKET_STEPS[BRACKET_STEPS.len() - 1].0)
        );
        assert!(AI_PICK.level_windows.windows(2).all(|w| w[0] < w[1]));
        assert!(AI_PICK.level_windows.contains(&AI_PICK.comfort_window));
    }

    /// `load_bot_loadout` has several return paths and could grow another. Marking
    /// twice must not produce "Blank (AI) (AI)".
    #[test]
    fn marking_a_bot_twice_does_not_stack_the_suffix() {
        let mut lo = crate::arena::combat::loadout::starter();
        lo.display_name = "Blank".into();
        lo.profile_character_json = r#"{"name":"Blank"}"#.to_string();
        mark_loadout_as_bot(&mut lo);
        mark_loadout_as_bot(&mut lo);
        assert_eq!(lo.display_name, "Blank (AI)");
        let v: serde_json::Value = serde_json::from_str(&lo.profile_character_json).unwrap();
        assert_eq!(v["name"], "Blank (AI)");
    }

    /// The `starter()` fallback has NO name, and the engine substitutes "Fighter"
    /// for an empty one. Appending to "" would make it non-empty and put a bare
    /// " (AI)" on screen instead.
    #[test]
    fn a_nameless_bot_becomes_fighter_ai_not_just_ai() {
        let mut lo = crate::arena::combat::loadout::starter();
        assert_eq!(lo.display_name, "", "precondition: starter has no name");
        mark_loadout_as_bot(&mut lo);
        assert_eq!(lo.display_name, "Fighter (AI)");
    }

    /// A malformed or empty profile must not be replaced by a differently broken
    /// one — an unnamed opponent still has to be able to fight.
    #[test]
    fn a_profile_that_is_not_json_is_left_alone() {
        let mut lo = crate::arena::combat::loadout::starter();
        lo.display_name = "Blank".into();
        lo.profile_character_json = "not json at all".to_string();
        mark_loadout_as_bot(&mut lo);
        assert_eq!(lo.display_name, "Blank (AI)", "the name still gets marked");
        assert_eq!(
            lo.profile_character_json, "not json at all",
            "a broken profile is left exactly as it was"
        );
    }

    fn gsid_with_first_byte(b: u8) -> Uuid {
        let mut bytes = [0u8; 16];
        bytes[0] = b;
        Uuid::from_bytes(bytes)
    }

    /// A candidate whose strength is unknown — the shape these tests used before the
    /// bot bracket existed, so they keep asserting exactly what they asserted then.
    fn cand(uuid: &str, complete: bool) -> BotCandidate {
        (uuid.to_string(), complete, None, true)
    }

    /// A candidate at a known level / trophy count.
    /// A candidate at a known level / trophy count, RATED — its trophy count is
    /// measured, so both bracket axes apply.
    fn cand_at(uuid: &str, level: i32, trophies: i64) -> BotCandidate {
        (
            uuid.to_string(),
            true,
            Some(Skill { level, trophies }),
            true,
        )
    }

    /// A candidate that has never fought: its 0 trophies mean "unrated", so only
    /// the level axis gates it. See [`super::is_rated`].
    fn cand_unrated(uuid: &str, level: i32) -> BotCandidate {
        (
            uuid.to_string(),
            true,
            Some(Skill { level, trophies: 0 }),
            false,
        )
    }

    /// These tests assert WHICH candidate is drawn. The bracket step that justified
    /// the draw is asserted separately, by the tests below that care about it, so
    /// the index-only assertions stay readable.
    fn pick_bot_index(
        candidates: &[BotCandidate],
        human_char_uuid: &str,
        human: Option<Skill>,
        gsid: Uuid,
    ) -> Option<usize> {
        super::pick_bot_index(candidates, human_char_uuid, human, gsid).map(|d| d.index)
    }

    /// The bracket step a draw satisfied, or `None` for a fallback draw.
    fn drawn_step(
        candidates: &[BotCandidate],
        human: Option<Skill>,
        seed: u8,
    ) -> Option<(i32, i64)> {
        super::pick_bot_index(candidates, NOBODY, human, gsid_with_first_byte(seed))
            .expect("a candidate was available")
            .step
    }

    // -------------------------------------------------------------------
    // tracker #49: the roster is a preference, not a cage
    // -------------------------------------------------------------------

    /// The bot roster exactly as production had it on 2026-08-21, minus the
    /// reporter's own character (self-matches are filtered before the bracket).
    fn production_roster() -> Vec<BotCandidate> {
        vec![
            cand_at("11111111-0000-0000-0000-000000000001", 16, 145), // Prki
            cand_at("22222222-0000-0000-0000-000000000002", 68, 790), // Meryl Andra
            cand_at("33333333-0000-0000-0000-000000000003", 89, 776), // WolfWalker
            cand_at("44444444-0000-0000-0000-000000000004", 91, 1568), // Ivan
            cand_at("55555555-0000-0000-0000-000000000005", 93, 777), // Shoyr
        ]
    }

    /// N'wah, the reporting player: level 43, 49 trophies.
    fn nwah() -> Option<Skill> {
        Some(Skill {
            level: 43,
            trophies: 49,
        })
    }

    /// THE reported match. Against the real roster nobody is inside even the widest
    /// step — Prki is 27 levels away, everyone else is 25+ levels AND 700+ trophies
    /// away — so the draw is a fallback and must SAY so. Before this it was silent,
    /// which is why the mismatch went unexplained.
    #[test]
    fn the_production_roster_cannot_bracket_a_level_43_player() {
        for seed in [0u8, 1, 2, 3, 4, 200] {
            assert_eq!(
                drawn_step(&production_roster(), nwah(), seed),
                None,
                "seed {seed}: no roster member is within {:?}",
                BRACKET_STEPS[BRACKET_STEPS.len() - 1],
            );
        }
    }

    /// …and the fix: three characters OUTSIDE the roster (also production, same
    /// day) sit inside the TIGHTEST step. Widening finds them, so the mismatch was
    /// never necessary.
    #[test]
    fn the_full_pool_brackets_the_same_player_at_the_tightest_step() {
        let mut wide = production_roster();
        wide.extend([
            cand_at("66666666-0000-0000-0000-000000000006", 38, 56), // Ruukoto
            cand_at("77777777-0000-0000-0000-000000000007", 40, 157), // Ma'dami
            cand_at("88888888-0000-0000-0000-000000000008", 47, 70), // Ulvoch
        ]);
        for seed in [0u8, 1, 2, 3, 4, 200] {
            assert_eq!(
                drawn_step(&wide, nwah(), seed),
                Some(BRACKET_STEPS[0]),
                "seed {seed}: the near-level characters must win over the roster",
            );
            let i = super::pick_bot_index(&wide, NOBODY, nwah(), gsid_with_first_byte(seed))
                .unwrap()
                .index;
            assert!(
                i >= 5,
                "seed {seed}: drew index {i}, expected one of the three near ones"
            );
        }
    }

    /// A draw that DID satisfy a bracket reports which one — otherwise the caller
    /// cannot tell a good draw from a tolerated mismatch, and would widen (or warn)
    /// on every match.
    #[test]
    fn a_bracketed_draw_reports_its_step() {
        let near = vec![cand_at("99999999-0000-0000-0000-000000000009", 45, 100)];
        assert_eq!(drawn_step(&near, nwah(), 0), Some(BRACKET_STEPS[0]));

        // 20 levels / 500 trophies apart: too far for steps 0 and 1, inside step 2.
        let middling = vec![cand_at("99999999-0000-0000-0000-00000000000a", 63, 549)];
        assert_eq!(drawn_step(&middling, nwah(), 0), Some(BRACKET_STEPS[2]));
    }

    /// Widening must never smuggle in an opponent that cannot render — that is the
    /// invisible-bot bug the roster was introduced to prevent. A perfectly
    /// bracketed but INCOMPLETE candidate stays excluded, and the draw stays a
    /// fallback rather than silently becoming "bracketed".
    #[test]
    fn widening_does_not_relax_the_completeness_filter() {
        let mut wide = production_roster();
        wide.push((
            "aaaaaaaa-0000-0000-0000-00000000000b".to_string(),
            false, // incomplete: an invisible opponent
            Some(Skill {
                level: 43,
                trophies: 49,
            }), // a perfect bracket match
            true,
        ));
        assert_eq!(
            drawn_step(&wide, nwah(), 0),
            None,
            "an unrenderable character must not be drawn, however well it brackets",
        );
    }

    #[test]
    fn widen_only_when_the_roster_failed_the_bracket() {
        let bracketed = Some(BotDraw {
            index: 0,
            step: Some(BRACKET_STEPS[0]),
        });
        let fallback = Some(BotDraw {
            index: 0,
            step: None,
        });

        assert!(
            should_widen(BotRosterSource::LegacyEnv, nwah(), fallback),
            "roster missed the bracket, so widen"
        );
        assert!(
            should_widen(BotRosterSource::LegacyEnv, nwah(), None),
            "roster had nobody at all, so widen"
        );
        assert!(
            !should_widen(BotRosterSource::LegacyEnv, nwah(), bracketed),
            "a bracketed roster draw is what we wanted, so no second query"
        );
        assert!(
            !should_widen(BotRosterSource::WideFallback, nwah(), fallback),
            "no roster configured, so the draw already came from the whole pool"
        );
        assert!(
            !should_widen(BotRosterSource::LegacyEnv, None, fallback),
            "unknown player strength, so there is no bracket to satisfy"
        );
        assert!(
            !should_widen(BotRosterSource::Managed, nwah(), fallback),
            "a checkbox-managed roster is a consent boundary and must never widen"
        );
    }

    #[test]
    fn managed_roster_takes_precedence_over_the_legacy_environment() {
        assert_eq!(roster_source(true, true), BotRosterSource::Managed);
        assert_eq!(roster_source(true, false), BotRosterSource::Managed);
        assert_eq!(roster_source(false, true), BotRosterSource::LegacyEnv);
        assert_eq!(roster_source(false, false), BotRosterSource::WideFallback);
    }

    #[test]
    fn pick_bot_index_prefers_complete_and_distinct() {
        let human = "aaaaaaaa-0000-0000-0000-000000000001";
        let cands = vec![
            cand(human, true),                                   // self-match → excluded
            cand("bbbbbbbb-0000-0000-0000-000000000002", false), // incomplete → excluded
            cand("cccccccc-0000-0000-0000-000000000003", true),  // the only eligible
        ];
        assert_eq!(
            pick_bot_index(&cands, human, None, gsid_with_first_byte(0)),
            Some(2)
        );
        assert_eq!(
            pick_bot_index(&cands, human, None, gsid_with_first_byte(123)),
            Some(2)
        );
    }

    #[test]
    fn pick_bot_index_none_when_no_complete_distinct() {
        let human = "aaaaaaaa-0000-0000-0000-000000000001";
        let cands = vec![
            cand(human, true),                                   // self
            cand("dddddddd-0000-0000-0000-000000000004", false), // incomplete
        ];
        assert_eq!(
            pick_bot_index(&cands, human, None, gsid_with_first_byte(0)),
            None
        );
    }

    // -------------------------------------------------------------------
    // tracker #24: the bot draw goes through the human bracket
    // -------------------------------------------------------------------

    const NOBODY: &str = "zzzzzzzz-0000-0000-0000-000000000009";

    /// THE reported case. Level 43, and the pool holds the four bot levels he
    /// actually drew (89, 93, 66, 89) plus one bot near him. The near one must win
    /// regardless of the gsid rotation — before this, every seed was equally likely
    /// to hand him the level 93.
    #[test]
    fn a_level_43_player_draws_the_bot_near_his_level() {
        let taheen = Some(Skill {
            level: 43,
            trophies: 240,
        });
        let cands = vec![
            cand_at("11111111-0000-0000-0000-000000000001", 89, 700),
            cand_at("22222222-0000-0000-0000-000000000002", 93, 810),
            cand_at("33333333-0000-0000-0000-000000000003", 66, 520),
            cand_at("44444444-0000-0000-0000-000000000004", 89, 690),
            cand_at("55555555-0000-0000-0000-000000000005", 45, 300), // the fair one
        ];
        for seed in 0u8..=255 {
            assert_eq!(
                pick_bot_index(&cands, NOBODY, taheen, gsid_with_first_byte(seed)),
                Some(4),
                "seed {seed} must still draw the level-45 bot, not one of the 66-93s",
            );
        }
        // And the old behaviour really did hand him the far ones: with no skill on
        // either side the rotation walks the whole pool.
        let blind: Vec<Option<usize>> = (0u8..5)
            .map(|s| pick_bot_index(&cands, NOBODY, None, gsid_with_first_byte(s)))
            .collect();
        assert_eq!(blind, vec![Some(0), Some(1), Some(2), Some(3), Some(4)]);
    }

    /// The ladder is walked TIGHTEST FIRST, and it is the human bracket's own
    /// table — but a step must now offer a CHOICE to be taken (`MIN_BOT_POOL`).
    ///
    /// This test used to assert that a lone step-0 candidate "wins outright". That
    /// was the right rule when the only goal was match quality, and it is what
    /// produced the reported bug: a player whose tightest step held exactly one
    /// character fought that same character every match, for ever. The rule was
    /// changed deliberately on 2026-09-18 — variety is now worth a step of match
    /// quality — so the assertion is inverted here rather than deleted, because the
    /// old behaviour is what a future reader would otherwise reintroduce.
    ///
    /// What did NOT change: the draw never leaves the bracket while somebody is
    /// inside it (tracker #49), and tighter steps still win when they have enough.
    #[test]
    fn a_step_must_offer_a_choice_before_the_ladder_stops_at_it() {
        let me = Some(Skill {
            level: 50,
            trophies: 400,
        });
        // One candidate per step, plus one outside every step.
        let cands = vec![
            cand_at("00000000-0000-0000-0000-00000000000f", 90, 2000), // outside all
            cand_at("00000000-0000-0000-0000-000000000003", 68, 970),  // step 2
            cand_at("00000000-0000-0000-0000-000000000002", 59, 690),  // step 1
            cand_at("00000000-0000-0000-0000-000000000001", 53, 500),  // step 0
        ];
        // No step holds three, so the draw comes from the widest BRACKETED tier —
        // indices 1, 2 and 3 — and varies. Index 0 is outside every step and must
        // never appear while those three exist.
        let drawn: std::collections::BTreeSet<Option<usize>> = [0u8, 1, 7, 128, 255]
            .into_iter()
            .map(|s| pick_bot_index(&cands, NOBODY, me, gsid_with_first_byte(s)))
            .collect();
        assert!(
            !drawn.contains(&Some(0)),
            "the out-of-bracket candidate must never be drawn while bracketed ones \
             exist — that is tracker #49: {drawn:?}"
        );
        assert!(
            drawn.len() > 1,
            "a lone tight candidate must no longer win outright: {drawn:?}"
        );

        // Three inside step 0 → the tightest step wins again, as it always did.
        let tight = vec![
            cand_at("00000000-0000-0000-0000-000000000001", 53, 500),
            cand_at("00000000-0000-0000-0000-000000000002", 52, 450),
            cand_at("00000000-0000-0000-0000-000000000004", 51, 420),
            cand_at("00000000-0000-0000-0000-00000000000f", 90, 2000),
        ];
        for seed in [0u8, 1, 7, 128, 255] {
            let got = pick_bot_index(&tight, NOBODY, me, gsid_with_first_byte(seed));
            assert!(
                got != Some(3),
                "step 0 has three candidates, so the far one is unreachable"
            );
            assert_eq!(
                drawn_step(&tight, me, seed),
                Some(BRACKET_STEPS[0]),
                "and the draw reports the tightest step"
            );
        }

        // Only the far one left: a bad match still beats no match.
        let far_only = vec![cand_at("00000000-0000-0000-0000-00000000000f", 90, 2000)];
        assert_eq!(
            pick_bot_index(&far_only, NOBODY, me, gsid_with_first_byte(0)),
            Some(0)
        );
    }

    /// The bracket is a PREFERENCE, never a gate. An unusable pool must still yield
    /// an opponent rather than strand the player at "determining server".
    #[test]
    fn the_bot_bracket_never_refuses_to_start_a_match() {
        let me = Some(Skill {
            level: 5,
            trophies: 10,
        });
        let far = vec![cand_at("00000000-0000-0000-0000-000000000001", 100, 5000)];
        assert_eq!(
            pick_bot_index(&far, NOBODY, me, gsid_with_first_byte(0)),
            Some(0),
            "nobody in any step → still pick the far bot",
        );
        // Unknown human skill (a failed `load_skill`) → the pre-#24 rotation.
        assert_eq!(
            pick_bot_index(&far, NOBODY, None, gsid_with_first_byte(0)),
            Some(0)
        );
        // Unknown CANDIDATE skill → it cannot satisfy a step, but it can still be drawn.
        let unknown = vec![cand("00000000-0000-0000-0000-000000000002", true)];
        assert_eq!(
            pick_bot_index(&unknown, NOBODY, me, gsid_with_first_byte(0)),
            Some(0)
        );
        // And an INCOMPLETE candidate is still excluded — the render guard outranks
        // the bracket, because an invisible opponent hangs the client at "Connecting".
        let incomplete = vec![(
            "00000000-0000-0000-0000-000000000003".to_string(),
            false,
            Some(Skill {
                level: 5,
                trophies: 10,
            }),
            true,
        )];
        assert_eq!(
            pick_bot_index(&incomplete, NOBODY, me, gsid_with_first_byte(0)),
            None
        );
    }

    /// Variety across matches must survive inside a tier: two bots equally close to
    /// the player still rotate by gsid, as they did before the bracket existed.
    #[test]
    fn the_gsid_rotation_still_varies_within_a_tier() {
        let me = Some(Skill {
            level: 50,
            trophies: 400,
        });
        let cands = vec![
            cand_at("00000000-0000-0000-0000-000000000001", 48, 350),
            cand_at("00000000-0000-0000-0000-000000000002", 52, 450),
            cand_at("00000000-0000-0000-0000-000000000003", 95, 3000), // outside every step
        ];
        assert_eq!(
            pick_bot_index(&cands, NOBODY, me, gsid_with_first_byte(0)),
            Some(0)
        );
        assert_eq!(
            pick_bot_index(&cands, NOBODY, me, gsid_with_first_byte(1)),
            Some(1)
        );
        assert_eq!(
            pick_bot_index(&cands, NOBODY, me, gsid_with_first_byte(2)),
            Some(0),
            "the rotation wraps within the tier and never reaches the level-95 bot",
        );
    }

    /// A self-match is excluded before the bracket is consulted — it is the
    /// "opponent actor never instantiates" hang, not a fairness question.
    #[test]
    fn a_perfectly_matched_self_is_still_refused() {
        let human = "aaaaaaaa-0000-0000-0000-000000000001";
        let me = Some(Skill {
            level: 50,
            trophies: 400,
        });
        let cands = vec![
            (
                human.to_string(),
                true,
                Some(Skill {
                    level: 50,
                    trophies: 400,
                }),
                true,
            ),
            cand_at("00000000-0000-0000-0000-000000000002", 95, 3000),
        ];
        assert_eq!(
            pick_bot_index(&cands, human, me, gsid_with_first_byte(0)),
            Some(1),
            "the far bot beats fighting yourself",
        );
    }

    /// The human and bot paths must share one table. If `bracket_for` and
    /// `BRACKET_STEPS` ever diverge, a bot could be a worse match than a human
    /// would have been allowed to be — the exact defect this fixes.
    #[test]
    fn the_human_bracket_and_the_bot_ladder_are_the_same_table() {
        for (i, secs) in [0u64, 10, 20].iter().enumerate() {
            assert_eq!(
                bracket_for(Duration::from_secs(*secs)),
                Some(BRACKET_STEPS[i]),
                "bracket step {i} must be BRACKET_STEPS[{i}]",
            );
        }
        // Tightest first, and monotonically widening.
        for w in BRACKET_STEPS.windows(2) {
            assert!(
                w[1].0 >= w[0].0 && w[1].1 >= w[0].1,
                "the ladder must not narrow"
            );
        }
    }

    /// The pairing that produced tracker #19: Taheen at level 43 against a level
    /// 66. It must be refused on arrival and allowed only once the queue has
    /// widened — a server with a handful of players cannot hold out forever.
    #[test]
    fn the_reported_mismatch_is_refused_at_first_and_allowed_later() {
        let taheen = Some(Skill {
            level: 43,
            trophies: 240,
        });
        let trickster = Some(Skill {
            level: 66,
            trophies: 720,
        });

        assert!(
            !compatible(taheen, trickster, Duration::from_secs(0)),
            "43 vs 66 must not pair immediately — this is the reported bug"
        );
        assert!(!compatible(taheen, trickster, Duration::from_secs(15)));
        assert!(!compatible(taheen, trickster, Duration::from_secs(25)));
        assert!(
            compatible(taheen, trickster, Duration::from_secs(30)),
            "after 30s a match beats no match"
        );
    }

    #[test]
    fn a_close_pairing_goes_through_at_once() {
        let a = Some(Skill {
            level: 45,
            trophies: 300,
        });
        let b = Some(Skill {
            level: 47,
            trophies: 380,
        });
        assert!(compatible(a, b, Duration::from_secs(0)));
    }

    /// Level and trophies are BOTH gates, not either/or. A player who is close on
    /// one and far on the other is not a fair match.
    #[test]
    fn both_dimensions_are_enforced() {
        let base = Some(Skill {
            level: 50,
            trophies: 400,
        });
        let same_level_far_trophies = Some(Skill {
            level: 51,
            trophies: 900,
        });
        let same_trophies_far_level = Some(Skill {
            level: 80,
            trophies: 410,
        });
        assert!(!compatible(
            base,
            same_level_far_trophies,
            Duration::from_secs(0)
        ));
        assert!(!compatible(
            base,
            same_trophies_far_level,
            Duration::from_secs(0)
        ));
    }

    /// A failed skill lookup must never strand someone in the queue. The bracket is
    /// a preference, not a gate that can deadlock the arena.
    #[test]
    fn unknown_skill_never_blocks_a_match() {
        let known = Some(Skill {
            level: 1,
            trophies: 0,
        });
        let wildly_different = Some(Skill {
            level: 100,
            trophies: 5000,
        });
        assert!(compatible(None, wildly_different, Duration::from_secs(0)));
        assert!(compatible(known, None, Duration::from_secs(0)));
        assert!(compatible(None, None, Duration::from_secs(0)));
    }

    /// The bracket must actually widen, or the first step is the only step.
    #[test]
    fn the_bracket_widens_then_gives_up() {
        let steps: Vec<Option<(i32, i64)>> = [0u64, 10, 20, 30]
            .iter()
            .map(|s| bracket_for(Duration::from_secs(*s)))
            .collect();
        assert_eq!(steps[0], Some((5, 150)));
        assert_eq!(steps[1], Some((10, 300)));
        assert_eq!(steps[2], Some((20, 600)));
        assert_eq!(steps[3], None, "eventually anyone will do");
        // Monotonic: a longer wait is never stricter.
        for w in [(0u64, 10u64), (10, 20)] {
            let (a, b) = (
                bracket_for(Duration::from_secs(w.0)).unwrap(),
                bracket_for(Duration::from_secs(w.1)).unwrap(),
            );
            assert!(
                b.0 >= a.0 && b.1 >= a.1,
                "bracket must not narrow with time"
            );
        }
    }

    // ── a bracket step must offer a choice (MIN_BOT_POOL) ────────────────────

    /// THE REPORTED BUG. The tightest step held exactly one character, so that
    /// player fought the same opponent every single match.
    ///
    /// Measured on production: of six ranked players, three drew from a pool of
    /// one, and two of those three drew the SAME character. Rotation was working
    /// perfectly — `gsid % 1` is always 0.
    #[test]
    fn a_step_holding_one_candidate_is_widened_rather_than_repeated() {
        let human = "aaaaaaaa-0000-0000-0000-000000000001";
        let me = Some(Skill {
            level: 86,
            trophies: 883,
        });
        // One character inside the tightest step, three more further out.
        let cands = vec![
            cand_at("cccccccc-0000-0000-0000-00000000000a", 86, 900), // step 0 alone
            cand_at("cccccccc-0000-0000-0000-00000000000b", 80, 640), // step 2
            cand_at("cccccccc-0000-0000-0000-00000000000c", 78, 600), // step 2
            cand_at("cccccccc-0000-0000-0000-00000000000d", 76, 560), // step 2
        ];

        // Across many matches the draw must not be constant.
        let drawn: std::collections::BTreeSet<usize> = (0u8..64)
            .map(|b| {
                let mut raw = [0u8; 16];
                // Consecutive first bytes. (This used `b * 4`, which aliases with
                // a four-wide tier — since #945 all four sit inside ±10 levels.)
                raw[0] = b;
                super::pick_bot_index(&cands, human, me, Uuid::from_bytes(raw))
                    .expect("a draw")
                    .index
            })
            .collect();
        assert!(
            drawn.len() >= MIN_BOT_POOL,
            "the player must see at least {MIN_BOT_POOL} different opponents, saw {}: {drawn:?}",
            drawn.len()
        );
    }

    /// …and the widening is only as far as it needs to be. The tightest step that
    /// offers a choice wins, so match quality is given up a step at a time.
    #[test]
    fn the_tightest_step_that_offers_a_choice_is_the_one_taken() {
        let human = "aaaaaaaa-0000-0000-0000-000000000001";
        let me = Some(Skill {
            level: 50,
            trophies: 500,
        });
        let cands = vec![
            cand_at("cccccccc-0000-0000-0000-00000000000a", 50, 500),
            cand_at("cccccccc-0000-0000-0000-00000000000b", 52, 520),
            cand_at("cccccccc-0000-0000-0000-00000000000c", 48, 480),
            cand_at("cccccccc-0000-0000-0000-00000000000d", 65, 1000), // far away
        ];
        let draw = super::pick_bot_index(&cands, human, me, Uuid::from_u128(7)).expect("a draw");
        assert_eq!(
            draw.step,
            Some(BRACKET_STEPS[0]),
            "three candidates sit inside the tightest step, so it must not widen"
        );
        assert_ne!(
            draw.index, 3,
            "the far candidate must not be reachable at step 0"
        );
    }

    /// THE CONTROL: this is a preference, not a gate. A roster too small to offer
    /// three still produces a match rather than refusing one — the fix for a thin
    /// roster is more roster, never a missing opponent.
    #[test]
    fn a_roster_smaller_than_the_minimum_still_yields_an_opponent() {
        let human = "aaaaaaaa-0000-0000-0000-000000000001";
        let me = Some(Skill {
            level: 50,
            trophies: 500,
        });
        let two = vec![
            cand_at("cccccccc-0000-0000-0000-00000000000a", 50, 500),
            cand_at("cccccccc-0000-0000-0000-00000000000b", 51, 510),
        ];
        let draw = super::pick_bot_index(&two, human, me, Uuid::from_u128(3));
        assert!(draw.is_some(), "two candidates must still give a match");

        let one = vec![cand_at("cccccccc-0000-0000-0000-00000000000a", 50, 500)];
        assert!(
            super::pick_bot_index(&one, human, me, Uuid::from_u128(3)).is_some(),
            "even one candidate must still give a match"
        );
    }

    /// A thin-but-bracketed draw still reports its step, so `should_widen` does not
    /// mistake it for an unbracketed fallback and fire a second query it cannot use.
    #[test]
    fn a_thin_draw_still_reports_the_bracket_it_satisfied() {
        let human = "aaaaaaaa-0000-0000-0000-000000000001";
        let me = Some(Skill {
            level: 50,
            trophies: 500,
        });
        let two = vec![
            cand_at("cccccccc-0000-0000-0000-00000000000a", 50, 500),
            cand_at("cccccccc-0000-0000-0000-00000000000b", 51, 510),
        ];
        let draw = super::pick_bot_index(&two, human, me, Uuid::from_u128(3)).expect("a draw");
        assert_eq!(
            draw.step,
            Some(BRACKET_STEPS[0]),
            "both sit inside the tightest step; the draw is thin, not unbracketed"
        );
    }

    /// Nobody bracketed at all is still an unbracketed fallback — unchanged.
    #[test]
    fn nobody_in_any_step_is_still_an_unbracketed_draw() {
        let human = "aaaaaaaa-0000-0000-0000-000000000001";
        let me = Some(Skill {
            level: 5,
            trophies: 10,
        });
        let far = vec![
            cand_at("cccccccc-0000-0000-0000-00000000000a", 90, 2000),
            cand_at("cccccccc-0000-0000-0000-00000000000b", 95, 2200),
        ];
        let draw = super::pick_bot_index(&far, human, me, Uuid::from_u128(3)).expect("a draw");
        assert_eq!(draw.step, None, "no step contained anyone");
    }

    // ── an unrated candidate is bracketed on level alone ─────────────────────

    /// THE OTHER HALF OF THE REPORTED BUG, and the one more roster could not fix.
    ///
    /// A character that has never fought carries `matchmakingPvpTrophies: 0`, and
    /// the bracket read that as "the weakest fighter on the server" rather than
    /// "unrated". Measured on production 2026-09-18: 16 complete, never-played
    /// characters at level 68-100 — exactly the sparring pool a strong player
    /// needs — all sat at 0, so the highest-rated human (883) could not be
    /// bracketed against one of them. Opting in more characters would have changed
    /// nothing.
    #[test]
    fn a_strong_player_can_draw_unrated_opponents_at_their_own_level() {
        let human = "aaaaaaaa-0000-0000-0000-000000000001";
        let flappety = Some(Skill {
            level: 86,
            trophies: 883,
        });
        let never_played = vec![
            cand_unrated("cccccccc-0000-0000-0000-00000000000a", 89), // Scarlet
            cand_unrated("cccccccc-0000-0000-0000-00000000000b", 86), // Bagos
            cand_unrated("cccccccc-0000-0000-0000-00000000000c", 84), // Huracan
        ];
        let draw = super::pick_bot_index(&never_played, human, flappety, Uuid::from_u128(1))
            .expect("an unrated opponent at his own level is a fair fight");
        assert_eq!(
            draw.step,
            Some(BRACKET_STEPS[0]),
            "all three are within 5 levels, so this is the TIGHTEST step — an \
             unrated rating must not push the pairing outwards"
        );

        // …and with the rating gate applied it would have been unreachable.
        let as_if_rated = vec![
            cand_at("cccccccc-0000-0000-0000-00000000000a", 89, 0),
            cand_at("cccccccc-0000-0000-0000-00000000000b", 86, 0),
            cand_at("cccccccc-0000-0000-0000-00000000000c", 84, 0),
        ];
        assert_eq!(
            super::pick_bot_index(&as_if_rated, human, flappety, Uuid::from_u128(1))
                .expect("a fallback draw")
                .step,
            None,
            "THE CONTROL: treating 0 as a measured rating puts all three outside \
             every step, which is the bug"
        );
    }

    /// Unrated is NOT a free pass. Level is still enforced, which is what keeps
    /// tracker #49's level-43 player away from a level-68 opponent.
    #[test]
    fn being_unrated_does_not_excuse_a_level_mismatch() {
        let human = "aaaaaaaa-0000-0000-0000-000000000001";
        let low = Some(Skill {
            level: 43,
            trophies: 49,
        });
        let far = vec![
            cand_unrated("cccccccc-0000-0000-0000-00000000000a", 68),
            cand_unrated("cccccccc-0000-0000-0000-00000000000b", 89),
        ];
        assert_eq!(
            super::pick_bot_index(&far, human, low, Uuid::from_u128(1))
                .expect("a match still starts")
                .step,
            None,
            "25 and 46 levels away is outside every step, rated or not"
        );

        // One at his own level is reachable, and preferred.
        let mixed = vec![
            cand_unrated("cccccccc-0000-0000-0000-00000000000a", 68),
            cand_unrated("cccccccc-0000-0000-0000-00000000000c", 45),
        ];
        let draw = super::pick_bot_index(&mixed, human, low, Uuid::from_u128(1)).expect("a draw");
        assert_eq!(draw.index, 1, "the level-45 one, not the level-68 one");
        assert_eq!(draw.step, Some(BRACKET_STEPS[0]));
    }

    /// A RATED candidate is unchanged — both axes still apply, so a genuinely
    /// weak-but-measured opponent is still kept away from a strong player.
    #[test]
    fn a_measured_rating_still_gates_both_axes() {
        let human = "aaaaaaaa-0000-0000-0000-000000000001";
        let strong = Some(Skill {
            level: 86,
            trophies: 883,
        });
        let measured_weak = vec![cand_at("cccccccc-0000-0000-0000-00000000000a", 86, 10)];
        assert_eq!(
            super::pick_bot_index(&measured_weak, human, strong, Uuid::from_u128(1))
                .expect("a match still starts")
                .step,
            None,
            "873 trophies apart is outside every step, even at the same level"
        );
    }

    #[test]
    fn pick_bot_index_rotates_across_matches() {
        let human = "zzzzzzzz-0000-0000-0000-000000000009";
        let cands = vec![
            cand("11111111-0000-0000-0000-000000000001", true),
            cand("22222222-0000-0000-0000-000000000002", true),
            cand("33333333-0000-0000-0000-000000000003", true),
        ];
        // Three eligible → gsid first-byte selects eligible[b % 3]; distinct seeds differ.
        assert_eq!(
            pick_bot_index(&cands, human, None, gsid_with_first_byte(0)),
            Some(0)
        );
        assert_eq!(
            pick_bot_index(&cands, human, None, gsid_with_first_byte(1)),
            Some(1)
        );
        assert_eq!(
            pick_bot_index(&cands, human, None, gsid_with_first_byte(2)),
            Some(2)
        );
    }
}

/// Derive one `playerSessionId` per player for a match, sharing the `gameSessionId`.
///
/// playerSessionId shape (retail GameLift, capture-confirmed s506
/// `psess-0a7c4b72-0a1c-b2c9-6599-05c28c5ed98e`): the first three UUID groups are
/// DERIVED FROM the shared `gameSessionId`, so paired players' psess share a common
/// `psess-<gsid g1>-<gsid g2>-<gsid g3>-…` prefix, and only the last two groups (the
/// per-player suffix) differ. We previously minted a fully-independent `psess-<new
/// uuid>` per player, so paired players shared no prefix — a divergence from retail
/// that any server-side gsid↔psess correlation (e.g. session lookup) would miss.
/// [docs/arena-journey-log.md §7]
fn derive_player_session_ids(game_session_id: Uuid, count: usize) -> Vec<String> {
    let gsid = game_session_id.to_string(); // canonical 8-4-4-4-12 lowercase hyphenated
    let gsid_prefix: String = gsid.splitn(4, '-').take(3).collect::<Vec<_>>().join("-");
    (0..count)
        .map(|_| {
            // Per-player suffix = the last two groups of a fresh UUID (4 + 12 hex).
            let suffix: String = {
                let u = Uuid::new_v4().to_string();
                u.splitn(4, '-').skip(3).collect::<Vec<_>>().join("-")
            };
            format!("psess-{gsid_prefix}-{suffix}")
        })
        .collect()
}

/// Validate a REAL-PAIRED (human-vs-human) match's per-fighter binding UUIDs before
/// allocation — the appearance-swap guard (`docs/arena-appearance-bug-spec.md`).
///
/// The client binds each opponent's APPEARANCE entirely by the avatar net-object's
/// `propId4` character-UUID (`PvpClientManager.GetPvpPlayer(<avatar.propId4>)` →
/// that player's op54 customization), but binds NAMES off the Player object directly
/// — so a broken avatar→player UUID binding corrupts appearance while leaving names
/// intact (exactly the reported symptom). The binding collapses (both avatars resolve
/// to the LOCAL `PvpPlayer`) whenever the two fighters carry the SAME — or an EMPTY —
/// `character_uuid`:
///   - **two equal non-empty UUIDs** (both peers resolved to the same `characters`
///     row) → `GetPvpPlayer` returns the first-registered (local) player for BOTH
///     avatars → each client renders the opponent with its OWN appearance;
///   - **an empty UUID** (a `starter()` fallback on a slow/missing `load_loadout`)
///     → `spawn_avatar` emits `propId4 = ""`, which can't bind a distinct opponent
///     AND drops the opponent profile (the round-start relay skips empty profiles).
///
/// Mirrors the existing ghost-path [`is_self_match`] guard, but for the human pair.
/// `Ok(())` when every fighter has a distinct, non-empty `character_uuid`; otherwise
/// `Err(reason)` so the caller can refuse to ship a known-collapsed match. Bots are
/// excluded (a solo-vs-bot match is the ghost path's concern, not this one).
fn check_paired_uuids_distinct(loadouts: &[crate::arena::combat::Loadout]) -> Result<(), String> {
    for (i, lo) in loadouts.iter().enumerate() {
        if lo.character_uuid.is_empty() {
            return Err(format!(
                "fighter {i} (\"{}\") has an EMPTY character_uuid — its avatar's propId4 would \
                 be \"\", which can't bind a distinct opponent (appearance collapses to the local \
                 char) and drops its op54 profile. A paired fighter must carry its own non-empty \
                 character UUID before round-start.",
                lo.display_name,
            ));
        }
        for (j, other) in loadouts.iter().enumerate().skip(i + 1) {
            if lo.character_uuid == other.character_uuid {
                return Err(format!(
                    "fighters {i} (\"{}\") and {j} (\"{}\") share character_uuid {} — both avatars' \
                     propId4 would be identical, so GetPvpPlayer collapses both onto the local \
                     PvpPlayer and each client renders the opponent with its OWN appearance \
                     (names stay correct). The two peers resolved to the SAME characters row.",
                    lo.display_name, other.display_name, lo.character_uuid,
                ));
            }
        }
    }
    Ok(())
}

/// The symmetric half of [`check_paired_uuids_distinct`], for the op54 PROFILE.
///
/// `character_uuid` is the KEY the client binds appearance by; `profile_character_json`
/// is the VALUE it dresses the avatar from. A distinct key with a missing or shared
/// value collapses identity just as thoroughly, and it fails in a way that is easy to
/// ship by accident, because [`loadout::starter`] — the fallback whenever a character
/// load is slow, errors, or the row is missing — has an EMPTY profile:
///   - **empty** → the profile relay skips that fighter, so the opponent never gets
///     an op54 profile at all and the client leaves the opponent body wearing whatever
///     it already has (the local character's customization);
///   - **identical** → both clients dress both avatars from the same blob.
///
/// `Ok(())` when every fighter has a non-empty, distinct `profile_character_json`.
/// Kept separate from the UUID guard so each failure names its own cause (and so the
/// UUID guard's own unit test can keep using bare `starter()` loadouts).
fn check_paired_profiles_present_and_distinct(
    loadouts: &[crate::arena::combat::Loadout],
) -> Result<(), String> {
    for (i, lo) in loadouts.iter().enumerate() {
        if lo.profile_character_json.is_empty() {
            return Err(format!(
                "fighter {i} (\"{}\", char {}) has an EMPTY profile_character_json — a degraded \
                 loadout::starter() fallback. The profile relay skips empty profiles, so the \
                 opponent never receives this fighter's op54 PROFILE and renders its body with \
                 the LOCAL character's appearance.",
                lo.display_name, lo.character_uuid,
            ));
        }
        for (j, other) in loadouts.iter().enumerate().skip(i + 1) {
            if lo.profile_character_json == other.profile_character_json {
                return Err(format!(
                    "fighters {i} (\"{}\") and {j} (\"{}\") share an IDENTICAL \
                     profile_character_json ({} B) — both clients would dress both avatars from \
                     the same customization blob.",
                    lo.display_name,
                    other.display_name,
                    lo.profile_character_json.len(),
                ));
            }
        }
    }
    Ok(())
}

/// Refuse a solo match whose server-controlled opponent cannot be rendered.
///
/// `loadout::starter()` is a useful gameplay fallback, but it is not a valid Arena
/// opponent: it has neither the character UUID used to bind the opponent avatar nor
/// the op54 PROFILE used to dress it. Allocating that loadout makes the client enter
/// the arena with a zoomed-out camera and wait at "Setting Up" forever. This is the
/// last line of defence when the bot roster is empty, its schema is missing, or its
/// database read times out.
fn check_bot_loadouts_renderable(
    loadouts: &[crate::arena::combat::Loadout],
    human_count: usize,
) -> Result<(), String> {
    let bots = loadouts.get(human_count..).unwrap_or_default();
    if bots.is_empty() {
        return Err("no bot loadout was produced".to_string());
    }
    for (offset, bot) in bots.iter().enumerate() {
        let slot = human_count + offset;
        if bot.character_uuid.is_empty() {
            return Err(format!(
                "bot slot {slot} (\"{}\") has an EMPTY character_uuid; the opponent avatar cannot bind",
                bot.display_name,
            ));
        }
        if bot.profile_character_json.is_empty() {
            return Err(format!(
                "bot slot {slot} (\"{}\", char {}) has an EMPTY profile_character_json; op54 PROFILE would not broadcast",
                bot.display_name, bot.character_uuid,
            ));
        }
    }
    Ok(())
}

/// Newest-first view of `arena_matches`, capped at `limit`, marking `mine`
/// against `filter`. Backs the dev `recent-matches` endpoint; durable across
/// restarts (#NB-3). Returns empty on a DB error (the endpoint stays up).
pub async fn query_recent_matches(
    db: &DbPool,
    limit: i64,
    filter: Option<Uuid>,
) -> Vec<RecentTicketView> {
    let Ok(mut conn) = db.get().await else {
        return Vec::new();
    };
    let rows: Vec<ArenaMatchRow> = diesel::sql_query(
        "SELECT ticket_id, user_id, status, paired, game_session_id, \
         CAST(EXTRACT(epoch FROM (now() - recorded_at)) AS BIGINT) AS age_seconds \
         FROM arena_matches ORDER BY recorded_at DESC LIMIT $1",
    )
    .bind::<diesel::sql_types::BigInt, _>(limit)
    .get_results(&mut conn)
    .await
    .unwrap_or_default();
    rows.into_iter()
        .map(|r| {
            let id_str = r.user_id.to_string();
            RecentTicketView {
                ticket_id: r.ticket_id,
                user_tag: id_str[..8].to_string(),
                status: if r.status == "matched" {
                    RecentStatus::Matched
                } else {
                    RecentStatus::Searching
                },
                paired: r.paired,
                game_session_id: r.game_session_id,
                age_seconds: r.age_seconds.max(0) as u64,
                mine: filter.map(|f| f == r.user_id).unwrap_or(false),
            }
        })
        .collect()
}

/// Shared arena state (hung off `ServerGlobal`). Cloning the `UnboundedSender`
/// is the only thing request handlers touch — the queue itself lives inside the
/// single-owner matchmaker task.
pub struct ArenaGlobal {
    pub config: ArenaConfig,
    pub matchmaker_tx: UnboundedSender<MatchmakerCommand>,
    pub registry: Arc<MatchRegistry>,
    pub active_tickets: Arc<ActiveTickets>,
    /// False only while the host deploy watcher is draining the old process. Checked
    /// before enqueue so no new ticket can slip in after the drain acknowledgement.
    pub accepting_matches: AtomicBool,
}

#[derive(Clone, Copy)]
struct ActiveTicket {
    ticket_id: Uuid,
    game_session_id: Option<Uuid>,
    /// The match this ticket was resolved into has a HUMAN opponent (not a bot).
    /// Only such a match makes a pre-fight cancel cost a cooldown (#496).
    vs_human: bool,
}

#[derive(Default)]
pub struct ActiveTickets {
    by_user: Mutex<HashMap<Uuid, ActiveTicket>>,
    /// Users who cancelled after being paired with a human, and until when their
    /// next search is held (`ArenaConfig::prefight_cancel_cooldown_secs`, #496).
    cooldowns: Mutex<HashMap<Uuid, Instant>>,
}

impl ActiveTickets {
    /// Drop reservations whose match no longer needs them. A matched ticket is kept
    /// only while its match is still being fought: once it is decided, the post-match
    /// walk keeps the match registered for ~12 s, and reusing the old ticket during that
    /// window handed the player's NEXT search a ticket that can never match again — the
    /// client sat on "waiting for opponent" after every first fight (#293).
    fn prune_locked(by_user: &mut HashMap<Uuid, ActiveTicket>, registry: &MatchRegistry) {
        by_user.retain(|_, ticket| {
            ticket
                .game_session_id
                .map(|gsid| registry.has_undecided_match(gsid))
                .unwrap_or(true)
        });
    }

    fn reserve_or_existing(
        &self,
        user_id: Uuid,
        ticket_id: Uuid,
        registry: &MatchRegistry,
    ) -> Uuid {
        let mut by_user = self.by_user.lock().unwrap();
        Self::prune_locked(&mut by_user, registry);
        match by_user.get(&user_id) {
            Some(ticket) => ticket.ticket_id,
            None => {
                by_user.insert(
                    user_id,
                    ActiveTicket {
                        ticket_id,
                        game_session_id: None,
                        vs_human: false,
                    },
                );
                ticket_id
            }
        }
    }

    fn mark_matched(&self, user_id: Uuid, ticket_id: Uuid, game_session_id: Uuid) {
        self.mark_matched_with(user_id, ticket_id, game_session_id, false);
    }

    /// [`mark_matched`](Self::mark_matched) for a human-vs-human pairing.
    fn mark_matched_vs_human(&self, user_id: Uuid, ticket_id: Uuid, game_session_id: Uuid) {
        self.mark_matched_with(user_id, ticket_id, game_session_id, true);
    }

    fn mark_matched_with(
        &self,
        user_id: Uuid,
        ticket_id: Uuid,
        game_session_id: Uuid,
        vs_human: bool,
    ) {
        let mut by_user = self.by_user.lock().unwrap();
        if matches!(by_user.get(&user_id), Some(ticket) if ticket.ticket_id == ticket_id) {
            by_user.insert(
                user_id,
                ActiveTicket {
                    ticket_id,
                    game_session_id: Some(game_session_id),
                    vs_human,
                },
            );
        }
    }

    /// Was `ticket_id` (this user's live ticket) paired with a human?
    fn matched_vs_human(&self, user_id: Uuid, ticket_id: Uuid) -> bool {
        let by_user = self.by_user.lock().unwrap();
        by_user
            .get(&user_id)
            .is_some_and(|t| t.ticket_id == ticket_id && t.vs_human)
    }

    fn start_cooldown(&self, user_id: Uuid, until: Instant) {
        self.cooldowns.lock().unwrap().insert(user_id, until);
    }

    /// Until when this user's searches are held, if a cooldown is running at `now`.
    fn cooldown_until(&self, user_id: Uuid, now: Instant) -> Option<Instant> {
        let mut cooldowns = self.cooldowns.lock().unwrap();
        cooldowns.retain(|_, until| *until > now);
        cooldowns.get(&user_id).copied()
    }

    /// The match this user's live ticket was resolved into, if `ticket_id` is that
    /// ticket and it has one.
    fn matched_game_session(&self, user_id: Uuid, ticket_id: Uuid) -> Option<Uuid> {
        let by_user = self.by_user.lock().unwrap();
        by_user
            .get(&user_id)
            .filter(|ticket| ticket.ticket_id == ticket_id)
            .and_then(|ticket| ticket.game_session_id)
    }

    /// Players holding a ticket that is still searching (not yet matched).
    pub fn searching_count(&self) -> usize {
        self.by_user
            .lock()
            .unwrap()
            .values()
            .filter(|t| t.game_session_id.is_none())
            .count()
    }

    fn remove_queued(&self, user_id: Uuid, ticket_id: Uuid) {
        let mut by_user = self.by_user.lock().unwrap();
        if matches!(
            by_user.get(&user_id),
            Some(ticket) if ticket.ticket_id == ticket_id && ticket.game_session_id.is_none()
        ) {
            by_user.remove(&user_id);
        }
    }

    fn remove(&self, user_id: Uuid, ticket_id: Uuid) {
        let mut by_user = self.by_user.lock().unwrap();
        if matches!(by_user.get(&user_id), Some(ticket) if ticket.ticket_id == ticket_id) {
            by_user.remove(&user_id);
        }
    }
}

impl ArenaGlobal {
    /// Build the arena subsystem and spawn the matchmaker actor on the current
    /// arbiter. Returns the shared handle to store in `ServerGlobal`.
    pub fn start(config: ArenaConfig, db_pool: DbPool) -> Arc<Self> {
        // Build the per-match key submitter (captures the current tokio runtime
        // handle — `start` runs under the actix/tokio runtime). `None` when
        // submission is disabled / unconfigured, in which case admit is a no-op.
        let key_submitter = KeySubmitter::from_config(KeySubmitConfig::from_env()).map(Arc::new);
        info!(
            "arena: mid-match reconnect policy {:?} (#506)",
            config.reconnect
        );
        let registry = MatchRegistry::new_with_submitter(
            config.max_concurrent_matches,
            key_submitter,
            config.reconnect,
        );

        let (tx, rx) = unbounded_channel::<MatchmakerCommand>();
        let active_tickets = Arc::new(ActiveTickets::default());
        let mm_cfg = config.clone();
        let mm_reg = registry.clone();
        let mm_active_tickets = active_tickets.clone();
        actix_web::rt::spawn(async move {
            // A closed receiver makes every future `/matches/create` fail as
            // 503-4-2 while `/healthz` and the rest of HTTP keep returning 200.
            // There is no useful degraded mode: the sender stored in ArenaGlobal
            // cannot be attached to a replacement receiver. Treat either a panic or
            // an unexpected clean exit as a process-level failure so Docker's
            // `restart: always` starts a coherent arena again. The panic hook retains
            // the original panic and backtrace in journald before this branch runs.
            let outcome = std::panic::AssertUnwindSafe(matchmaker_loop(
                rx,
                mm_cfg,
                mm_reg,
                mm_active_tickets,
                Some(db_pool),
            ))
            .catch_unwind()
            .await;
            match outcome {
                Ok(()) => error!(
                    "matchmaker: actor exited while the arena process was still alive; terminating process for a clean restart"
                ),
                Err(_) => {
                    error!("matchmaker: actor panicked; terminating process for a clean restart")
                }
            }
            // 70 = EX_SOFTWARE. `process::exit` is intentional here: this task is
            // the only owner of the receiver, so continuing can only serve permanent
            // 503-4-2 responses until an operator happens to restart the container.
            std::process::exit(70);
        });
        // The live ENet arena host (tokio-enet) is spawned from main() once
        // ServerGlobal exists (it needs the shared Arc). `udp.rs`'s raw-socket
        // UdpServer is the dev/test reference for the crypto + FSM unit tests.

        Arc::new(ArenaGlobal {
            config,
            matchmaker_tx: tx,
            registry,
            active_tickets,
            accepting_matches: AtomicBool::new(true),
        })
    }
}

/// How often the fallback branch re-checks whether anyone else is playing, while a
/// ticket waits. Short enough that the deadline collapses promptly when the last other
/// player leaves; long enough to be free (it only ticks while someone is queued).
const FALLBACK_REEVALUATE: Duration = Duration::from_secs(2);

/// How long a waiting ticket may hold out for a human, given how many other humans
/// are in a live match right now.
///
/// Pulled out of the loop so the rule is testable without spinning a matchmaker, a
/// registry and a clock — the loop then has no decision left to get wrong.
fn fallback_delay(
    config: &ArenaConfig,
    others_live: usize,
    others_recent: usize,
    others_waiting: usize,
) -> Duration {
    if others_waiting > 0 {
        // Somebody else is standing in the queue RIGHT NOW. Nothing is gained by
        // holding longer — the only thing keeping these two apart is the bracket, and
        // the deadline is precisely where `last_call_partner` stops honouring it.
        // Waiting the `recent` tier here would make two coordinated players stare at
        // "determining server" for 30 s to reach a pairing available at 4.
        Duration::from_secs(config.solo_fallback_secs)
    } else if others_live > 0 {
        // Somebody is mid-match and about to be free.
        Duration::from_secs(config.busy_fallback_secs)
    } else if others_recent > 0 {
        // Nobody is playing right now, but somebody else queued inside the recent
        // window — they are between fights, not gone. Hold the queue open long enough
        // that a Discord-coordinated pair cannot miss each other.
        Duration::from_secs(config.recent_fallback_secs)
    } else {
        // Genuinely alone. Never make this player wait.
        Duration::from_secs(config.solo_fallback_secs)
    }
}

/// Distinct OTHER humans seen queuing inside `recent_window_secs`.
///
/// "Other" is load-bearing: the caller's own arrivals are in the log too, and counting
/// them would put a lone player permanently in the recent tier — a 30 s stare at
/// "determining server" for someone with nobody to match against.
fn others_recent(log: &[(Uuid, Instant)], me: Uuid, window: Duration, now: Instant) -> usize {
    let mut seen: Vec<Uuid> = Vec::new();
    for (user, at) in log {
        if *user != me && now.saturating_duration_since(*at) <= window && !seen.contains(user) {
            seen.push(*user);
        }
    }
    seen.len()
}

fn tier_rank(others_live: usize, others_recent: usize, others_waiting: usize) -> u8 {
    if others_waiting > 0 {
        3
    } else if others_live > 0 {
        2
    } else if others_recent > 0 {
        1
    } else {
        0
    }
}

/// The earliest a ticket may fall back, given what just changed.
///
/// **A deadline must never jump into the past.** Without this, the moment the player we
/// were holding the queue open for finishes their match, `live_human_count()` drops and
/// the deadline recomputes to `since + <shorter delay>` — which, for anyone who has
/// already waited longer than that, is a time that has passed. They are handed a bot in
/// the same instant the human became available. That is the reverse of the intent: the
/// point of waiting through someone else's fight is to be there when it ends.
///
/// So when the tier FALLS, the shorter delay is granted **from now** — a fresh grace
/// window in which the other player can re-queue. When it rises we extend. The grace is
/// self-limiting: once the other player drops out of `recent_window_secs` the tier falls
/// to solo and the next grace is only `solo_fallback_secs`.
fn next_floor(
    current: Instant,
    previous_tier: u8,
    tier: u8,
    since: Instant,
    delay: Duration,
    now: Instant,
) -> Instant {
    if tier < previous_tier {
        now + delay
    } else {
        current.max(since + delay)
    }
}

/// Tier name for the log line that explains a deadline. The difference between "why did
/// I get a bot" being one grep or an afternoon.
fn fallback_tier(others_live: usize, others_recent: usize, others_waiting: usize) -> &'static str {
    if others_waiting > 0 {
        "paired-at-deadline (another human is queued)"
    } else if others_live > 0 {
        "busy (someone is mid-match)"
    } else if others_recent > 0 {
        "recent (someone queued lately)"
    } else {
        "solo (nobody else around)"
    }
}

/// Is `user_id` on the harness/test-account exemption roster
/// (`ArenaConfig::immediate_bot_users`, env `ARENA_IMMEDIATE_BOT_USERS`)?
///
/// A one-line seam so [`fallback_deadline`]'s exemption path is driven by the same
/// lookup the loop actually performs, rather than a hand-set `bool` in a test that
/// could silently drift from what production does.
fn is_immediate_bot_user(config: &ArenaConfig, user_id: Uuid) -> bool {
    config.immediate_bot_users.contains(&user_id)
}

/// Is `user_id` a test account that only ever fights the AI
/// (`ArenaConfig::ai_only_users`, env `ARENA_AI_ONLY_USERS`)? Such a ticket never
/// meets a human, in either direction: see [`humans_in_queue`].
fn is_ai_only_user(config: &ArenaConfig, user_id: Uuid) -> bool {
    config.ai_only_users.contains(&user_id)
}

/// Indices of the tickets in `waiting` that may be paired with a human: every one
/// except an AI-only test account's ([`is_ai_only_user`]). Every human-pairing path
/// (the pairing round, last call, and the "is anyone else waiting" count) goes
/// through this, so an AI-only ticket can neither be picked nor pick.
fn humans_in_queue(config: &ArenaConfig, waiting: &[(TicketRequest, Instant)]) -> Vec<usize> {
    (0..waiting.len())
        .filter(|&i| !is_ai_only_user(config, waiting[i].0.user_id))
        .collect()
}

/// Hand an AI-only test account's ticket its bot now. Not recorded in `match_users`,
/// so the humans-first gate never treats a test run as another human matching.
async fn resolve_ai_only(
    req: TicketRequest,
    registry: &MatchRegistry,
    config: &ArenaConfig,
    db: &Option<DbPool>,
    active_tickets: &ActiveTickets,
) {
    let (user_id, ticket_id) = (req.user_id, req.ticket_id);
    if req.rms.is_gone().await {
        active_tickets.remove_queued(user_id, ticket_id);
        info!("matchmaker: AI-only ticket {ticket_id} abandoned (RMS gone) — dropped");
        return;
    }
    info!(
        "matchmaker: ticket {ticket_id} (user {user_id}) is AI-only (ARENA_AI_ONLY_USERS) — \
         vs bot now, never a human"
    );
    if let Some(game_session_id) = resolve(registry, config, db, &[req], 1).await {
        active_tickets.mark_matched(user_id, ticket_id, game_session_id);
    } else {
        active_tickets.remove(user_id, ticket_id);
    }
}

/// When a ticket that started waiting at `since` may fall back to a bot.
///
/// The seam that READS the arena's state. Split from [`fallback_delay`] so a test can
/// pin the wiring — a test of `fallback_delay` alone passes even if the loop never
/// asks the registry anything, which is how this feature would ship green and do
/// nothing at all.
fn fallback_deadline(
    config: &ArenaConfig,
    registry: &MatchRegistry,
    since: Instant,
    recent: usize,
    waiting_others: usize,
    immediate: bool,
    prev: Option<(Instant, u8)>,
    now: Instant,
) -> (Instant, u8) {
    // Harness/test-account exemption (`ArenaConfig::immediate_bot_users`, env
    // `ARENA_IMMEDIATE_BOT_USERS`). Checked before anything else and ignores
    // `registry`/`recent`/`waiting_others` on purpose: a scripted harness run has no
    // real human to wait for, so it gets the bot the instant its ticket is looked at.
    // `IMMEDIATE_TIER` is a sentinel above every real tier purely so the "log only on
    // change" comparison below still works; nothing else reads its value. This branch
    // is only ever taken for a UUID on the exemption list — empty (the default) means
    // it is never taken and every other player's wait is exactly as before.
    const IMMEDIATE_TIER: u8 = u8::MAX;
    if immediate {
        if prev.map(|(_, t)| t) != Some(IMMEDIATE_TIER) {
            log::info!(
                "matchmaker: fallback tier -> immediate (harness-exempt user, \
                 ARENA_IMMEDIATE_BOT_USERS) — bot with no wait"
            );
        }
        return (since, IMMEDIATE_TIER);
    }

    let live = registry.live_human_count();
    let delay = fallback_delay(config, live, recent, waiting_others);
    let tier = tier_rank(live, recent, waiting_others);
    let floor = match prev {
        // Another human is standing in the queue: the deadline is last call, which
        // pairs them, so it is `since + solo` whatever floor an earlier tier left
        // behind. `next_floor` treats this tier as a RISE and would keep that floor —
        // on 2026-11-15 a 230 s busy floor kept Flappety and HauDrauf queued side by
        // side, out of bracket, until Flappety gave up.
        Some(_) if waiting_others > 0 => since + delay,
        None => since + delay,
        Some((current, previous_tier)) => {
            next_floor(current, previous_tier, tier, since, delay, now)
        }
    };

    // Say WHY this deadline is what it is, but only when it moves. `fallback_tier`
    // was written for this line and then never called — the compiler had been
    // reporting it as dead code, and a player noticed before we did (tracker #84).
    //
    // Logging every pass would bury it: the loop recomputes constantly. Logging on a
    // tier change is the moment the answer to "why did I get a bot" actually changes.
    if prev.map(|(_, t)| t) != Some(tier) {
        log::info!(
            "matchmaker: fallback tier -> {} (delay {:?}, live {}, recent {}, waiting {})",
            fallback_tier(live, recent, waiting_others),
            delay,
            live,
            recent,
            waiting_others,
        );
    }

    (floor, tier)
}

/// The matchmaker actor. Single owner of the ticket queue — no locks.
///
/// A lone ticket waits for a human opponent to PAIR with; if none arrives before its
/// deadline it falls back to a solo match against a server-driven bot, so a single
/// tester always gets a fight instead of being stuck "Searching".
///
/// **HUMANS GET FIRST REFUSAL.** The deadline is not one number. While another human
/// is in a live match it is `busy_fallback_secs` (≈2.5 human-vs-AI matches); when
/// nobody else is playing it is `solo_fallback_secs` (4 s). Without that split, two
/// players can share the arena for minutes and never meet — their cycles sit offset by
/// tens of seconds and a 4 s fallback cannot bridge the gap, so each is handed a bot
/// before the other can finish. Observed on prod 2026-08-03; the trace is in
/// `ArenaConfig::busy_fallback_secs`.
///
/// The delay is only ever paid when it can buy something. It applies solely while
/// somebody else is mid-match, and it is recomputed every pass — so if that player
/// finishes and does not return, the deadline drops back to the solo one instead of
/// stranding whoever is waiting.
fn oldest_ticket_active(waiting: &[(TicketRequest, Instant)]) -> bool {
    waiting
        .iter()
        .min_by_key(|(_, s)| *s)
        .is_some_and(|(t, _)| t.active)
}

async fn matchmaker_loop(
    mut rx: UnboundedReceiver<MatchmakerCommand>,
    config: ArenaConfig,
    registry: Arc<MatchRegistry>,
    active_tickets: Arc<ActiveTickets>,
    db: Option<DbPool>,
) {
    info!(
        "matchmaker: started (advertise {}:{}, max {} matches)",
        config.advertise_host, config.udp_port, registry.max_matches
    );

    // Tickets waiting for an opponent, each with WHEN it started waiting. The
    // instant lives alongside the ticket rather than in a parallel structure so the
    // two cannot drift apart.
    //
    // This was a single `Option` — one waiting ticket, paired with whoever queued
    // next regardless of strength. A bracket needs somewhere to put the player you
    // decline to pair, so it needs a list (tracker #19). In practice this holds one
    // or two entries; the arena has a handful of players, not a lobby.
    let mut waiting: Vec<(TicketRequest, Instant)> = Vec::new();
    // Who queued recently, for the middle fallback tier. Not the same as `waiting`: a
    // player who queued, got a bot and is now mid-fight has LEFT `waiting` but is
    // exactly the person the next queuer should hold the door for.
    let mut arrivals: Vec<(Uuid, Instant)> = Vec::new();
    // Per-ticket earliest-fallback floor and the tier that set it, so a deadline can
    // never move backwards into the past when the arena empties out. See [`next_floor`].
    let mut floors: std::collections::HashMap<Uuid, (Instant, u8)> =
        std::collections::HashMap::new();
    // Per-ticket earliest moment a BOT may be handed out (#496, [`bot_floor`]): drawn
    // once, the first time the ticket's deadline is looked at, so it does not re-roll.
    let mut bot_floors: std::collections::HashMap<Uuid, Instant> = std::collections::HashMap::new();
    // Which users the matchmaker put into which match (game session id), so the
    // humans-first gate can tell another player's fight from this player's own.
    let mut match_users: std::collections::HashMap<Uuid, Vec<Uuid>> =
        std::collections::HashMap::new();
    // Tickets currently held by the humans-first gate, so its log line fires on change.
    let mut gated: std::collections::HashSet<Uuid> = std::collections::HashSet::new();
    // The HTTP admission flag prevents normal arrivals during a deploy, while this
    // actor-owned flag closes the smaller race where a handler passed that check just
    // before the drain started and sends Enqueue just after the drain command.
    let mut draining = false;
    loop {
        // If a ticket is already waiting, race the next command against its fallback
        // deadline; otherwise just block for the next command.
        // The queue's next deadline is the OLDEST waiting ticket's — it is the one
        // that has earned a fallback first.
        // Prune the arrival log before anyone reads it, so a long-idle arena cannot
        // keep quoting a player who left an hour ago.
        let window = Duration::from_secs(config.recent_window_secs);
        let cutoff = Instant::now();
        // Keep arrivals as long as either reader needs them: the recent tier, or the
        // humans-first cooldown (which can be longer for an active player).
        let keep = window.max(Duration::from_secs(
            config
                .humans_first_cooldown_secs
                .max(config.humans_first_active_cooldown_secs),
        ));
        arrivals.retain(|(_, at)| cutoff.saturating_duration_since(*at) <= keep);
        match_users.retain(|gsid, _| {
            registry.has_match(*gsid)
                || registry
                    .match_ended_at(*gsid)
                    .is_some_and(|end| cutoff.saturating_duration_since(end) <= keep)
        });
        // ARENA FULL ([`capacity`]): every match slot is taken, so neither pairing nor
        // a fallback deadline can produce a match. Hold the queue, and answer each
        // ticket once it has waited `full_grace_secs` on the full arena.
        let full_since = if !draining && !waiting.is_empty() {
            registry.observe_capacity(cutoff)
        } else {
            None
        };
        // Brackets widen while tickets wait, so two that could not meet a moment ago
        // may meet now. Cheap: the queue holds a handful of tickets.
        if !draining && full_since.is_none() && waiting.len() >= 2 {
            let paired = run_pairing_round(
                &mut waiting,
                &registry,
                &config,
                &db,
                &active_tickets,
                &mut match_users,
            )
            .await;
            // That round may have taken the last free slot. Re-gate before the
            // fallback branch below, or its last call / bot match would fail to
            // allocate and refuse those players with no grace at all.
            if !paired.is_empty() && !waiting.is_empty() && registry.free_slots() == 0 {
                continue;
            }
        }
        floors.retain(|tid, _| waiting.iter().any(|(t, _)| t.ticket_id == *tid));
        bot_floors.retain(|tid, _| waiting.iter().any(|(t, _)| t.ticket_id == *tid));
        gated.retain(|tid| waiting.iter().any(|(t, _)| t.ticket_id == *tid));

        let oldest_ticket = waiting.iter().min_by_key(|(_, s)| *s);
        let oldest = oldest_ticket.map(|(_, s)| *s);
        let oldest_user = oldest_ticket.map(|(t, _)| t.user_id);
        let oldest_tid = oldest_ticket.map(|(t, _)| t.ticket_id);
        let next = if draining {
            rx.recv().await
        } else if let Some(full_since) = full_since {
            let grace = Duration::from_secs(config.full_grace_secs);
            let next_due = refuse_full_tickets(
                &mut waiting,
                full_since,
                grace,
                &registry,
                &active_tickets,
                cutoff,
            )
            .await;
            match next_due {
                // Wake for the next grace to run out, and at least every
                // FALLBACK_REEVALUATE to notice a match ending and freeing a slot.
                Some(due) => {
                    tokio::select! {
                        r = rx.recv() => r,
                        _ = tokio::time::sleep(due.min(FALLBACK_REEVALUATE)) => continue,
                    }
                }
                None => rx.recv().await,
            }
        } else if let Some(since) = oldest {
            // HUMANS FIRST. While anyone else is in a live match they are, by
            // definition, about to be free — so hold the queue open long enough to
            // catch them, rather than handing this player a bot they did not ask for.
            //
            // Recomputed on every pass, which is the point: if that other player
            // finishes and does NOT come back, `live_human_count()` drops to 0 and the
            // deadline collapses to `solo_fallback_secs`. Nobody is left waiting
            // minutes for a player who left.
            let recent = oldest_user
                .map(|me| others_recent(&arrivals, me, window, cutoff))
                .unwrap_or(0);
            let now = Instant::now();
            let tid = oldest_tid.expect("waiting is non-empty");
            // Everyone in `waiting` this ticket could actually be paired with: not
            // itself, not its own account, and not held by a #496 cooldown (a held
            // ticket's `since` is the cooldown's end, in the future).
            // An AI-only ticket (left over from a deploy drain) has nobody to wait for,
            // and is nobody a human may wait for.
            // Nor a ticket of the other data world ([`crate::realm`]): pairing never
            // crosses worlds, so counting it would send a Fight-AI-off ticket to last
            // call on every pass with nobody to pair — a busy loop.
            let oldest_realm = waiting
                .iter()
                .find(|(t, _)| t.ticket_id == tid)
                .map(|(t, _)| t.realm)
                .unwrap_or_default();
            let oldest_ai_only = oldest_user.is_some_and(|u| is_ai_only_user(&config, u));
            let waiting_others = if oldest_ai_only {
                0
            } else {
                humans_in_queue(&config, &waiting)
                    .into_iter()
                    .map(|i| &waiting[i])
                    .filter(|(t, s)| {
                        t.ticket_id != tid
                            && Some(t.user_id) != oldest_user
                            && t.realm == oldest_realm
                            && *s <= now
                    })
                    .count()
            };
            let others_live = registry.live_human_count();
            let immediate = oldest_ai_only
                || oldest_user
                    .map(|u| is_immediate_bot_user(&config, u))
                    .unwrap_or(false);
            let (floor, tier) = fallback_deadline(
                &config,
                &registry,
                since,
                recent,
                waiting_others,
                immediate,
                floors.get(&tid).copied(),
                now,
            );
            floors.insert(tid, (floor, tier));
            // #496: the bot is never handed out before this ticket's randomised bot
            // floor, so the wait no longer says "bot" (4-8 s) vs "human" (~30 s). Only
            // while nobody else is waiting — a human present is paired at `floor`, and a
            // human arriving meanwhile pairs on enqueue, both unaffected.
            let bot_at = *bot_floors
                .entry(tid)
                .or_insert_with(|| bot_floor(&config, since, immediate, rand::random::<f64>()));
            // Humans first: while people are fighting each other (or just did), no AI.
            // Only gates the bot; a human in the queue is still paired at `floor`.
            let oldest_active = oldest_ticket_active(&waiting);
            let (others_fighting, others_seen) = others_activity(
                &arrivals,
                &match_users,
                &registry,
                oldest_user.expect("waiting"),
            );
            let gate = if oldest_ai_only {
                None
            } else {
                humans_matching_until(
                    &config,
                    oldest_active,
                    others_fighting,
                    others_seen,
                    since,
                    now,
                )
            };
            if gate.is_some() != gated.contains(&tid) {
                if gate.is_some() {
                    gated.insert(tid);
                    info!(
                        "matchmaker: holding ticket {tid} for a human — humans are matching \
                         (other in a match: {others_fighting}, active player: {oldest_active}) — no AI",
                    );
                } else {
                    gated.remove(&tid);
                    info!(
                        "matchmaker: ticket {tid} — no other human seen inside the cooldown (or \
                         past the max wait; active player: {oldest_active}); ordinary fallback applies",
                    );
                }
            }
            let deadline = if waiting_others == 0 {
                floor.max(bot_at).max(gate.unwrap_or(floor))
            } else {
                floor
            };
            // #783: an opted-in ticket gets its opponent by `since + cap` — the human in
            // the queue at last call if there is one, else the AI.
            let deadline =
                quick_ai_deadline(oldest_ticket.and_then(|(t, _)| t.quick_ai), since, deadline);
            let oldest_fights_ai = oldest_ai_only
                || oldest_ticket
                    .map(|(t, _)| ticket_fights_ai(t, crate::arena::arena_event::now_secs()))
                    .unwrap_or(true);
            // A Fight-AI-off ticket alone never reaches the deadline branch, where a gone
            // client is noticed — so notice it here, or a player who closed the app keeps
            // a ticket (and its reservation) that a later search would be handed.
            if !oldest_fights_ai && waiting_others == 0 {
                let gone = match oldest_ticket {
                    Some((t, _)) => t.rms.is_gone().await,
                    None => false,
                };
                if gone {
                    waiting.retain(|(t, _)| t.ticket_id != tid);
                    if let Some(user) = oldest_user {
                        active_tickets.remove_queued(user, tid);
                    }
                    info!("matchmaker: Fight-AI-off ticket {tid} abandoned (RMS gone) — dropped");
                    continue;
                }
            }
            let deadline = no_ai_deadline(oldest_fights_ai, waiting_others, deadline, now);
            if now >= deadline {
                // Pop the oldest — the one whose deadline just fired.
                let idx = waiting
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, (_, s))| *s)
                    .map(|(i, _)| i)
                    .expect("waiting is non-empty");
                let (lone, since) = waiting.remove(idx);
                let waited = since.elapsed();
                if is_ai_only_user(&config, lone.user_id) {
                    resolve_ai_only(lone, &registry, &config, &db, &active_tickets).await;
                    continue;
                }
                // Don't spin up a bot match for a client that's already gone.
                if lone.rms.is_gone().await {
                    info!(
                        "matchmaker: waiting ticket {} abandoned (RMS gone) — dropped, no fallback",
                        lone.ticket_id
                    );
                    continue;
                }
                // LAST CALL. Before minting a bot, look at who is actually standing in
                // the queue. The bracket said "not yet" to these two; the deadline says
                // "now or never", and a human out of bracket beats a bot.
                //
                // Stale tickets are pruned on Enqueue but not here — nothing arrived to
                // trigger that pass — so re-check liveness, or we mint a ghost match
                // against a client that has gone.
                let mut live_tickets: Vec<(TicketRequest, Instant)> =
                    Vec::with_capacity(waiting.len());
                for (t, s) in std::mem::take(&mut waiting) {
                    if t.rms.is_gone().await {
                        info!(
                            "matchmaker: discarded stale waiting ticket {} (RMS gone)",
                            t.ticket_id
                        );
                    } else {
                        live_tickets.push((t, s));
                    }
                }
                waiting = live_tickets;

                // Last call stays inside the lone ticket's data world.
                let humans: Vec<usize> = humans_in_queue(&config, &waiting)
                    .into_iter()
                    .filter(|&i| waiting[i].0.realm == lone.realm)
                    .collect();
                let shape: Vec<(Option<Skill>, Instant, Uuid)> = humans
                    .iter()
                    .map(|&i| (waiting[i].0.skill, waiting[i].1, waiting[i].0.user_id))
                    .collect();
                if let Some(idx) =
                    last_call_partner(&shape, lone.skill, lone.user_id, Instant::now())
                {
                    let (partner, partner_since) = waiting.remove(humans[idx]);
                    info!(
                        "matchmaker: last call for ticket {} after {:.1}s — pairing with HUMAN {} out of bracket (they waited {:.1}s) rather than a bot",
                        lone.ticket_id,
                        waited.as_secs_f32(),
                        partner.ticket_id,
                        partner_since.elapsed().as_secs_f32(),
                    );
                    resolve_pair(
                        partner,
                        lone,
                        &registry,
                        &config,
                        &db,
                        &active_tickets,
                        &mut match_users,
                    )
                    .await;
                    continue;
                }

                // Fight AI off for this alt: nobody to pair, so back in the queue — no
                // valve, no tier ever hands this player an AI. No spin: with nobody
                // else waiting, the next pass's deadline is `no_ai_deadline`'s re-check.
                if !ticket_fights_ai(&lone, crate::arena::arena_event::now_secs()) {
                    waiting.push((lone, since));
                    continue;
                }
                // The human we were going to pair with turned out to be gone. Too early
                // for a bot (#496): back in the queue until the bot floor. No spin — the
                // stale ticket is dropped, so the next pass waits on `bot_at`.
                // #783: past an opted-in ticket's cap nothing holds the AI back any more.
                let quick_due = quick_ai_due(lone.quick_ai, since, Instant::now());
                if Instant::now() < bot_at && !quick_due {
                    waiting.push((lone, since));
                    continue;
                }
                // Humans first, re-checked at the moment of handing out the AI: the
                // partner last call expected may have vanished while others still fight.
                let (fighting_now, seen_last) =
                    others_activity(&arrivals, &match_users, &registry, lone.user_id);
                if !quick_due
                    && humans_matching_until(
                        &config,
                        lone.active,
                        fighting_now,
                        seen_last,
                        since,
                        Instant::now(),
                    )
                    .is_some()
                {
                    // No spin: with the stale partner dropped, the next pass sees
                    // nobody waiting and folds the gate into the deadline.
                    waiting.push((lone, since));
                    continue;
                }

                info!(
                    "matchmaker: no human opponent for ticket {} after {:.1}s ({} other human(s) in a live match) — solo fallback (vs bot){}",
                    lone.ticket_id,
                    waited.as_secs_f32(),
                    others_live,
                    if quick_due {
                        " [AI opponent after a short wait, #783]"
                    } else {
                        ""
                    },
                );
                let lone_user_id = lone.user_id;
                let lone_ticket_id = lone.ticket_id;
                if let Some(game_session_id) = resolve(&registry, &config, &db, &[lone], 1).await {
                    active_tickets.mark_matched(lone_user_id, lone_ticket_id, game_session_id);
                    match_users.insert(game_session_id, vec![lone_user_id]);
                } else {
                    active_tickets.remove(lone_user_id, lone_ticket_id);
                }
                continue;
            }
            // Sleep to the deadline, but wake at least every FALLBACK_REEVALUATE so the
            // branch above can react to matches starting and ending. Also fixes a
            // latent bug: this used to be `sleep(solo_fallback_secs)` created fresh on
            // every iteration, so ANY unrelated command — another player's enqueue, a
            // cancel — silently restarted the timer. At 4 s that was invisible; at 230 s
            // it would mean a busy queue never falls back at all.
            let nap = (deadline - now).min(FALLBACK_REEVALUATE);
            tokio::select! {
                r = rx.recv() => r,
                _ = tokio::time::sleep(nap) => continue,
            }
        } else {
            rx.recv().await
        };
        let Some(cmd) = next else { break };

        let req = match cmd {
            MatchmakerCommand::Enqueue(req) if draining => {
                info!(
                    "matchmaker: holding ticket {} while deployment drain is active",
                    req.ticket_id
                );
                req
            }
            MatchmakerCommand::Enqueue(req) => req,
            // Cancellation is routed through the actor so the ONLY owner of `waiting`
            // can dequeue the cancelled ticket. Before this, cancel was a no-op and a
            // cancelled ticket still zombie-resolved into a bot match on the fallback
            // timer — the client saw a `Succeeded` for a match it had abandoned. Match
            // on both ticket_id AND user_id so a cancel can only drop THAT user's ticket.
            MatchmakerCommand::Cancel { ticket_id, user_id } => {
                let before = waiting.len();
                waiting.retain(|(t, _)| !(t.ticket_id == ticket_id && t.user_id == user_id));
                if waiting.len() < before {
                    active_tickets.remove_queued(user_id, ticket_id);
                    info!(
                        "matchmaker: cancelled waiting ticket {ticket_id} (user {user_id}) — dequeued"
                    );
                } else {
                    info!(
                        "matchmaker: cancel for ticket {ticket_id} — not in the queue (already resolved/gone)"
                    );
                }
                continue;
            }
            MatchmakerCommand::Drain { ack } => {
                draining = true;
                let count = waiting.len();
                info!(
                    "matchmaker: deployment drain acknowledged — holding {count} waiting ticket(s)"
                );
                let _ = ack.send(count);
                continue;
            }
            MatchmakerCommand::Resume { ack } => {
                draining = false;
                info!("matchmaker: deployment drain cancelled — accepting tickets again");
                let _ = ack.send(());
                continue;
            }
        };

        info!(
            "matchmaker: ticket {} (user {})",
            req.ticket_id, req.user_id
        );
        let live_ticket_id =
            active_tickets.reserve_or_existing(req.user_id, req.ticket_id, &registry);
        if live_ticket_id != req.ticket_id {
            info!(
                "matchmaker: duplicate create for user {} — returning existing live ticket {} instead of allocating {}",
                req.user_id, live_ticket_id, req.ticket_id
            );
            let _ = req
                .rms
                .send(MatchmakingMessage::Searching {
                    ticket_id: live_ticket_id,
                })
                .await;
            let _ = req
                .rms
                .send(MatchmakingMessage::PotentialMatch {
                    ticket_id: live_ticket_id,
                })
                .await;
            continue;
        }
        // #496: a player in the pre-fight-cancel cooldown is not someone the others
        // should hold the queue open for — they cannot be paired until it ends.
        // An AI-only test account is not a human anyone should wait for, and it is
        // never paired with one, so it has no pre-fight-cancel cooldown either.
        let ai_only = is_ai_only_user(&config, req.user_id);
        let hold = if ai_only {
            None
        } else {
            active_tickets.cooldown_until(req.user_id, Instant::now())
        };
        if hold.is_none() && !ai_only {
            arrivals.push((req.user_id, Instant::now()));
        }
        crate::realm::scope(
            req.realm,
            record_match_queued(&db, req.ticket_id, req.user_id),
        )
        .await;
        if let Some(cap) = req.quick_ai.filter(|_| req.fights_ai) {
            info!(
                "matchmaker: ticket {} — AI opponent after a short wait is on: a human if one \
                 is found within {}s, else the AI",
                req.ticket_id,
                cap.as_secs()
            );
        }
        if !req.fights_ai {
            info!(
                "matchmaker: ticket {} — Fight AI is off for this alt: waits for a human, never an AI",
                req.ticket_id
            );
        }
        // Push the captured 3-frame progression's first two frames now; the
        // `Succeeded` frame follows once the match resolves (pair or fallback). Sent to
        // the client's CURRENT live rms sender (re-fetched by `RmsHandle::send`).
        let _ = req
            .rms
            .send(MatchmakingMessage::Searching {
                ticket_id: req.ticket_id,
            })
            .await;
        let _ = req
            .rms
            .send(MatchmakingMessage::PotentialMatch {
                ticket_id: req.ticket_id,
            })
            .await;

        if draining {
            waiting.push((req, Instant::now()));
            continue;
        }

        // AI-only test account: its bot now. It never enters the pairing round below.
        if ai_only {
            resolve_ai_only(req, &registry, &config, &db, &active_tickets).await;
            continue;
        }

        // #496: a player who cancelled after being paired with a human waits out the
        // cooldown. The ticket is accepted and stays "searching" — what retail sent for
        // any queued ticket — but is neither paired nor given a bot until it ends: its
        // `since` is the cooldown's end, which every pairing path treats as not-yet-here.
        if let Some(until) = hold {
            info!(
                "matchmaker: ticket {} (user {}) held {:.0}s — pre-fight cancel cooldown",
                req.ticket_id,
                req.user_id,
                until
                    .saturating_duration_since(Instant::now())
                    .as_secs_f32(),
            );
            waiting.push((req, until));
            continue;
        }

        // Drop any waiting ticket whose client has gone. Pairing against a stale
        // ticket mints a ghost match the opponent never connects to — the emu-vs-pixel
        // failure where each device kept pairing with the other's cancelled ticket.
        let mut live: Vec<(TicketRequest, Instant)> = Vec::with_capacity(waiting.len());
        for (t, since) in std::mem::take(&mut waiting) {
            if t.rms.is_gone().await {
                info!(
                    "matchmaker: discarded stale waiting ticket {} (RMS gone)",
                    t.ticket_id
                );
            } else {
                live.push((t, since));
            }
        }
        waiting = live;

        // Into the queue, then one pairing round over everybody standing in it: the
        // longest waiter first with its best match, then the rest by best match
        // (`pairing_round`). A player fresh from a fight cannot jump the queue.
        let (new_tid, others) = (req.ticket_id, waiting.len());
        waiting.push((req, Instant::now()));
        let paired = run_pairing_round(
            &mut waiting,
            &registry,
            &config,
            &db,
            &active_tickets,
            &mut match_users,
        )
        .await;
        if !paired.contains(&new_tid) && others > 0 {
            info!(
                "matchmaker: {new_tid} queued — {others} other(s) waiting but none paired with it yet"
            );
        }
    }
    warn!("matchmaker: queue closed, actor exiting");
}

/// The full gate's work: every waiting ticket whose grace on the full arena is spent
/// gets `MatchmakingFailed` (the client shows "Timed out, retrying in N s" and posts a
/// fresh `create` 2-10 s later — see [`capacity`]) and leaves the queue. Returns how
/// long until the next remaining ticket's grace runs out, or `None` if none remain.
async fn refuse_full_tickets(
    waiting: &mut Vec<(TicketRequest, Instant)>,
    full_since: Instant,
    grace: Duration,
    registry: &MatchRegistry,
    active_tickets: &ActiveTickets,
    now: Instant,
) -> Option<Duration> {
    let mut next_due: Option<Duration> = None;
    let mut keep = Vec::with_capacity(waiting.len());
    for (t, since) in std::mem::take(waiting) {
        let blocked = capacity::blocked_since(since, full_since);
        if !capacity::grace_spent(blocked, grace, now) {
            let due = (blocked + grace).saturating_duration_since(now);
            next_due = Some(next_due.map_or(due, |d| d.min(due)));
            keep.push((t, since));
            continue;
        }
        if t.rms.is_gone().await {
            active_tickets.remove_queued(t.user_id, t.ticket_id);
            info!(
                "matchmaker: arena full — waiting ticket {} abandoned (RMS gone), dropped",
                t.ticket_id
            );
            continue;
        }
        // Between sockets (an ordinary state — the client reconnects its RMS feed
        // about once a minute): only `Succeeded` is replayed on the next socket, so a
        // `Failed` sent now would be lost and the player left searching. Keep the
        // ticket and try again on the next pass; `is_gone` drops it after 30 s.
        if t.rms
            .send(MatchmakingMessage::Failed {
                ticket_id: t.ticket_id,
            })
            .await
            .is_err()
        {
            info!(
                "matchmaker: arena full — ticket {} has no live RMS socket; Failed deferred",
                t.ticket_id
            );
            next_due = Some(next_due.map_or(FALLBACK_REEVALUATE, |d| d.min(FALLBACK_REEVALUATE)));
            keep.push((t, since));
            continue;
        }
        active_tickets.remove_queued(t.user_id, t.ticket_id);
        registry.capacity.note_refusal();
        warn!(
            "matchmaker: arena FULL ({} slots in use, full for {:.0}s) — ticket {} (user {}) \
             → MatchmakingFailed after {:.0}s; the client retries, and a retry while still \
             full gets 503-402-4 (\"Matchmaking servers are currently offline.\")",
            registry.max_matches,
            now.saturating_duration_since(full_since).as_secs_f32(),
            t.ticket_id,
            t.user_id,
            now.saturating_duration_since(blocked).as_secs_f32(),
        );
    }
    *waiting = keep;
    next_due
}

/// `matches/create` on an arena that has been full for at least the grace: refuse it
/// with 503-402-4, which the client shows as "Communication error — Matchmaking
/// servers are currently offline." and returns the player to the main menu
/// ([`capacity`]). Inside the grace the ticket queues as usual.
pub(crate) fn capacity_refusal(
    registry: &MatchRegistry,
    config: &ArenaConfig,
    now: Instant,
) -> Option<BladeApiError> {
    let full_for = registry.full_for(now);
    if !capacity::refuse_create(full_for, Duration::from_secs(config.full_grace_secs)) {
        return None;
    }
    registry.capacity.note_refusal();
    warn!(
        "matchmaker: arena FULL ({} slots in use for {:.0}s) — refusing create with \
         503-402-4 (client: \"Matchmaking servers are currently offline.\", back to menu)",
        registry.max_matches,
        full_for.unwrap_or_default().as_secs_f32(),
    );
    Some(BladeApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        capacity::FULL_SERVICE_ID,
        capacity::FULL_ERROR_CODE,
    ))
}

/// Resolve a human pair and record who is in the match (humans first reads it).
async fn resolve_pair(
    first: TicketRequest,
    second: TicketRequest,
    registry: &MatchRegistry,
    config: &ArenaConfig,
    db: &Option<DbPool>,
    active_tickets: &ActiveTickets,
    match_users: &mut std::collections::HashMap<Uuid, Vec<Uuid>>,
) {
    let (u1, t1, u2, t2) = (
        first.user_id,
        first.ticket_id,
        second.user_id,
        second.ticket_id,
    );
    if let Some(game_session_id) = resolve(registry, config, db, &[first, second], 0).await {
        active_tickets.mark_matched_vs_human(u1, t1, game_session_id);
        active_tickets.mark_matched_vs_human(u2, t2, game_session_id);
        match_users.insert(game_session_id, vec![u1, u2]);
    } else {
        active_tickets.remove(u1, t1);
        active_tickets.remove(u2, t2);
    }
}

/// (test account, recent opponent) pairs among `users`; empty on any failure,
/// which only loses the preference, never a match.
async fn recent_test_opponents(db: &Option<DbPool>, users: &[Uuid]) -> Vec<(Uuid, Uuid)> {
    let Some(db) = db else { return Vec::new() };
    let Ok(mut conn) = db.get().await else {
        return Vec::new();
    };
    // This runs in the single matchmaker loop: bound it on the server side, in
    // its own transaction so the limit cannot outlive it on a pooled connection.
    let users = users.to_vec();
    diesel_async::AsyncConnection::transaction::<_, diesel::result::Error, _>(&mut *conn, |conn| {
        async move {
            diesel::sql_query("SET LOCAL statement_timeout = '250ms'")
                .execute(conn)
                .await?;
            crate::dev_alt_lock::recent_test_opponents(conn, &users).await
        }
        .scope_boxed()
    })
    .await
    .unwrap_or_default()
}

/// Run [`pairing_round`] over `waiting` and resolve every pair it returns. Returns the
/// ticket ids that were paired.
async fn run_pairing_round(
    waiting: &mut Vec<(TicketRequest, Instant)>,
    registry: &MatchRegistry,
    config: &ArenaConfig,
    db: &Option<DbPool>,
    active_tickets: &ActiveTickets,
    match_users: &mut std::collections::HashMap<Uuid, Vec<Uuid>>,
) -> Vec<Uuid> {
    let now = Instant::now();
    // AI-only test accounts sit out every pairing round (they get a bot instead).
    let (ai_only, humans): (Vec<_>, Vec<_>) = std::mem::take(waiting)
        .into_iter()
        .partition(|(t, _)| is_ai_only_user(config, t.user_id));
    *waiting = humans;
    let paired = pair_humans(
        waiting,
        registry,
        config,
        db,
        active_tickets,
        match_users,
        now,
    )
    .await;
    waiting.extend(ai_only);
    paired
}

/// [`run_pairing_round`] over a queue holding only tickets that may meet a human.
///
/// One round per data world ([`crate::realm`]): a new-app ticket is only ever
/// paired with another new-app ticket, a real one with a real one.
async fn pair_humans(
    waiting: &mut Vec<(TicketRequest, Instant)>,
    registry: &MatchRegistry,
    config: &ArenaConfig,
    db: &Option<DbPool>,
    active_tickets: &ActiveTickets,
    match_users: &mut std::collections::HashMap<Uuid, Vec<Uuid>>,
    now: Instant,
) -> Vec<Uuid> {
    let (new_app, real): (Vec<_>, Vec<_>) = std::mem::take(waiting)
        .into_iter()
        .partition(|(t, _)| t.realm.is_new_app());
    let mut paired = Vec::new();
    for mut group in [real, new_app] {
        if group.len() >= 2 {
            paired.extend(
                pair_humans_in_one_realm(
                    &mut group,
                    registry,
                    config,
                    db,
                    active_tickets,
                    match_users,
                    now,
                )
                .await,
            );
        }
        waiting.extend(group);
    }
    paired
}

/// [`pair_humans`] over tickets of ONE data world.
async fn pair_humans_in_one_realm(
    waiting: &mut Vec<(TicketRequest, Instant)>,
    registry: &MatchRegistry,
    config: &ArenaConfig,
    db: &Option<DbPool>,
    active_tickets: &ActiveTickets,
    match_users: &mut std::collections::HashMap<Uuid, Vec<Uuid>>,
    now: Instant,
) -> Vec<Uuid> {
    let shape: Vec<(Option<Skill>, Instant, Uuid)> = waiting
        .iter()
        .map(|(t, s)| (t.skill, *s, t.user_id))
        .collect();
    // A test character's recent opponents, only when there is a choice to make.
    let avoid = if shape.len() >= 3 {
        recent_test_opponents(db, &shape.iter().map(|q| q.2).collect::<Vec<_>>()).await
    } else {
        Vec::new()
    };
    let pairs = pairing_round_avoiding(&shape, now, &avoid);
    if pairs.is_empty() {
        return Vec::new();
    }
    let mut slots: Vec<Option<(TicketRequest, Instant)>> =
        std::mem::take(waiting).into_iter().map(Some).collect();
    let mut paired = Vec::new();
    for (i, j) in pairs {
        let (Some((a, a_since)), Some((b, b_since))) = (slots[i].take(), slots[j].take()) else {
            continue;
        };
        // No slot for this pair: both keep waiting, under the loop's full gate.
        if registry.free_slots() == 0 {
            slots[i] = Some((a, a_since));
            slots[j] = Some((b, b_since));
            continue;
        }
        let gap = match (a.skill, b.skill) {
            (Some(x), Some(y)) => (x.trophies - y.trophies).abs(),
            _ => -1,
        };
        info!(
            "matchmaker: paired {} (waited {:.1}s) with {} (waited {:.1}s), trophy gap {}",
            a.ticket_id,
            now.saturating_duration_since(a_since).as_secs_f32(),
            b.ticket_id,
            now.saturating_duration_since(b_since).as_secs_f32(),
            gap,
        );
        paired.push(a.ticket_id);
        paired.push(b.ticket_id);
        resolve_pair(a, b, registry, config, db, active_tickets, match_users).await;
    }
    *waiting = slots.into_iter().flatten().collect();
    paired
}

/// Allocate ONE match for these tickets (1 = solo/bot, 2 = a PvP pair) and push
/// `MatchmakingSucceeded` to each — all sharing one `gameSessionId`, each with its
/// own `playerSessionId` (the id the UDP layer admits it under).
async fn resolve(
    registry: &MatchRegistry,
    config: &ArenaConfig,
    db: &Option<DbPool>,
    tickets: &[TicketRequest],
    bots: usize,
) -> Option<Uuid> {
    let game_session_id = Uuid::new_v4();
    let paired = tickets.len() >= 2;
    // The match's data world: its tickets' ([`crate::realm`]). Pairing never
    // mixes worlds, so every ticket agrees; the players' characters are read
    // from it and the result is written back to it. A bot is a copy drawn from
    // the real roster either way and is never written to.
    let realm = tickets.first().map(|t| t.realm).unwrap_or_default();
    debug_assert!(tickets.iter().all(|t| t.realm == realm));
    // #580: `cups_rule` resolved for the active season, so a season's rule is
    // what its matches pay.
    let ranking_config = match db {
        Some(pool) => ranking::load_for_match(pool).await,
        None => RankingConfig::default(),
    };
    // playerSessionId shape (retail GameLift, capture-confirmed s506
    // `psess-0a7c4b72-0a1c-b2c9-6599-05c28c5ed98e`): the first three UUID groups are
    // DERIVED FROM the shared `gameSessionId`, so paired players' psess share a common
    // `psess-<gsid g1>-<gsid g2>-<gsid g3>-…` prefix, and only the last two groups (the
    // per-player suffix) differ. We previously minted a fully-independent `psess-<new
    // uuid>` per player, so paired players shared no prefix — a divergence from retail
    // that any server-side gsid↔psess correlation (e.g. session lookup) would miss.
    // [docs/arena-journey-log.md §7]
    let psids: Vec<String> = derive_player_session_ids(game_session_id, tickets.len());

    // Each player's loadout (name/UUID for the round-start op50 spawn + combat stats)
    // is loaded here, but BOUNDED by a short timeout per player: awaiting an unbounded
    // `characters` query inline once stalled the single matchmaker actor and hung ALL
    // matchmaking (regression 2026-06-16). On timeout we degrade to the starter loadout
    // so a slow query never hangs matchmaking. (Low-volume today; if this becomes hot,
    // move to a spawned task that injects the loadout before match-start, or a cache.)
    let mut loadouts: Vec<crate::arena::combat::Loadout> = Vec::with_capacity(tickets.len() + bots);
    for t in tickets {
        let mut lo = match tokio::time::timeout(
            std::time::Duration::from_millis(1500),
            crate::realm::scope(t.realm, load_loadout(db, t.user_id, t.character_id)),
        )
        .await
        {
            Ok(lo) => lo,
            Err(_) => {
                warn!(
                    "matchmaker: loadout load timed out (user {}) — starter",
                    t.user_id
                );
                crate::arena::combat::loadout::starter()
            }
        };
        // A developer's device-locked alt fights as " (TST)" on EVERY path —
        // the timed-out starter included — decided from memory, so no second
        // database read sits inside the timeout above.
        mark_if_test_account(&mut lo, t.user_id);
        lo.current_request_index = t.rms.current_request_index();
        loadouts.push(lo);
    }

    // DEBUG GHOST (`ARENA_DEBUG_GHOST`): in the solo-fallback path (bots >= 1) the
    // bot fighter(s) otherwise fall back to `loadout::starter()`, whose
    // `profile_character_json` is EMPTY → the engine's profile relay skips it
    // → the client never receives the opponent's op54 PROFILE (GameMessageId 35) →
    // `ClientChecklist.OpponentLoadoutReady` never flips → "Connecting…" forever.
    // When a ghost user_id is configured, load THAT real character into the bot
    // slot(s) so the 2nd fighter has a NON-EMPTY profile and the existing emit path
    // broadcasts the full opponent burst (spawns + op54 PROFILE + stat/state +
    // channeling). Capture-proven fix; see docs/arena-ghost-gap-analysis.md. Each
    // load is bounded by the same 1.5s timeout (a slow query must never hang the
    // single matchmaker actor — regression 2026-06-16). No-op when unset / not a
    // solo-fallback (bots == 0) → today's empty-starter bot.
    //
    // SELF-MATCH GUARD (the 2026-06-19 gate): the opponent ACTOR never instantiates
    // — `PvpEncounter.SpawnOpponent`/`OnOpponentLoaded` never fires + the
    // `ClientChecklist` never advances — when the ghost is the **same character** as
    // the lone human. The client links each Avatar net-object to its Player by the
    // character UUID (the op50 spawn `p4`, identical for self+ghost when both load the
    // same row), so an opponent whose `CharacterUID` equals the local player's can't be
    // built as a *distinct* actor → it collapses onto the local one and the match hangs
    // at "Connecting" even though both players' resources load (frida-confirmed:
    // OnPlayerResourceLoaded ×2, OnOpponentLoaded never). It is NOT a missing relayed
    // user-message — retail sends no s2c GMID 22/36 (capture-proven from s506). This is
    // the documented "self-match spins forever" mode (memory: emulator_character_swap).
    // So if the configured ghost would load the SAME character UUID as the lone human,
    // SKIP it (loud warn) rather than ship a known-broken self-match — point
    // `ARENA_DEBUG_GHOST` at a DIFFERENT character (e.g. Taheen, CharacterUID
    // 33e66455…, retail s506's actual opponent "Blank"). Compares the loaded
    // `character_uuid` (= the row id), so it catches the user-id collision AND any two
    // distinct users that resolve to the same character row.
    if bots > 0 {
        if let Some(ghost_id) = config.debug_ghost_user_id {
            // The lone human's character UUID (slot 0), to reject a self-match ghost.
            // (Index, not `.first()`: diesel's `QueryDsl` is in scope and shadows the
            // slice method on `Vec`.)
            let human_char_uuid: Option<String> = loadouts.get(0).map(|l| l.character_uuid.clone());
            let human_live_trophies = loadouts.get(0).and_then(live_pvp_trophies_from_loadout);
            let human_skill = tickets.first().and_then(|t| t.skill);
            for i in 0..bots {
                let mut lo = match tokio::time::timeout(
                    std::time::Duration::from_millis(1500),
                    load_loadout(db, ghost_id, None),
                )
                .await
                {
                    Ok(lo) => lo,
                    Err(_) => {
                        warn!(
                            "matchmaker: DEBUG ghost loadout load timed out (user {ghost_id}) — starter"
                        );
                        crate::arena::combat::loadout::starter()
                    }
                };
                // Reject a ghost that is the SAME character as the human (self-match):
                // a non-empty char UUID that equals slot 0's → the client can't build a
                // distinct opponent actor and hangs at "Connecting". Skip it loudly.
                if let Some(human) = &human_char_uuid {
                    if is_self_match(human, &lo.character_uuid) {
                        warn!(
                            "matchmaker: DEBUG ghost SELF-MATCH rejected — ghost user {ghost_id} \
                             resolves to the SAME character ({}) as the lone human (\"{}\"). The \
                             opponent actor would never instantiate (OnOpponentLoaded never fires); \
                             point ARENA_DEBUG_GHOST at a DIFFERENT character. Slot {} left as the \
                             empty-starter bot.",
                            lo.character_uuid,
                            lo.display_name,
                            tickets.len() + i,
                        );
                        continue;
                    }
                }
                mark_loadout_as_bot(&mut lo);
                price_bot_profile_for_match(
                    &mut lo,
                    &ranking_config,
                    human_skill,
                    human_live_trophies,
                    game_session_id,
                );
                info!(
                    "matchmaker: DEBUG ghost — injected bot slot {} loadout for user {ghost_id} \
                     (\"{}\", char {}, profile_character_json {} B → opponent op54 PROFILE will broadcast)",
                    tickets.len() + i,
                    lo.display_name,
                    lo.character_uuid,
                    lo.profile_character_json.len()
                );
                loadouts.push(lo);
            }
        }
    }

    // PRODUCTION BOT FILL (2026-07-03 solo-bot fix). Any bot slot NOT filled by a
    // configured debug ghost gets a REAL, COMPLETE, DISTINCT opponent character. A real
    // character has a non-empty op54 PROFILE, so the engine's broadcast emits the
    // opponent → the client RENDERS + BINDS the NPC (visible), dispatches the player's
    // attacks against it (killable), and the match-end result card carries a resolvable
    // winner (no post-match "stuck on loading" hang). Without this the bot slot falls to
    // loadout::starter() (empty profile) → the invisible/unkillable-bot bug. Bounded by
    // the same 1.5s timeout so a slow query never hangs the single matchmaker actor.
    if bots > 0 && loadouts.len() < tickets.len() + bots {
        let human_char_uuid = loadouts
            .get(0)
            .map(|l| l.character_uuid.clone())
            .unwrap_or_default();
        // The lone human's strength, so the bot is drawn from the same bracket a
        // human opponent would have had to satisfy (tracker #24). Read at enqueue by
        // `load_skill`; `None` when that lookup failed, which `pick_bot_index`
        // degrades to "any eligible bot" rather than refusing to start a match.
        let human_skill = tickets.first().and_then(|t| t.skill);
        let human_live_trophies = loadouts.get(0).and_then(live_pvp_trophies_from_loadout);
        while loadouts.len() < tickets.len() + bots {
            // Report #827: a draw that does not finish inside its budget is retried
            // once before the ticket is failed. Successful draws take ~0.07 s (p99
            // 0.11 s over 5 days of prod logs), but about one in ten stalled past the
            // 1.5 s cap and the player got "matchmaking failed" for a fight the next
            // search started fine. A stall is not a verdict on the roster.
            let busy = registry.characters_in_live_matches();
            let bot = match first_within(BOT_LOAD_ATTEMPTS, BOT_LOAD_BUDGET, |attempt| {
                if attempt > 0 {
                    warn!(
                        "matchmaker: bot loadout load timed out — retrying (attempt {} of {})",
                        attempt + 1,
                        BOT_LOAD_ATTEMPTS
                    );
                }
                load_bot_loadout(
                    db,
                    &human_char_uuid,
                    human_skill,
                    config,
                    &ranking_config,
                    human_live_trophies,
                    game_session_id,
                    &busy,
                )
            })
            .await
            {
                Some(b) => b,
                None => {
                    warn!(
                        "matchmaker: bot loadout load timed out {BOT_LOAD_ATTEMPTS} times — returning the empty sentinel for rejection"
                    );
                    crate::arena::combat::loadout::starter()
                }
            };
            info!(
                "matchmaker: solo bot slot {} → \"{}\" (char {}, profile {} B → {})",
                loadouts.len(),
                bot.display_name,
                bot.character_uuid,
                bot.profile_character_json.len(),
                if bot.profile_character_json.is_empty() {
                    "UNRENDERABLE (allocation will be rejected)"
                } else {
                    "opponent op54 PROFILE will broadcast"
                },
            );
            loadouts.push(bot);
        }
    }

    // APPEARANCE GUARD (docs/arena-appearance-bug-spec.md). Log each fighter's
    // binding UUID at allocation — the client binds opponent appearance by the
    // avatar's propId4 = this `character_uuid`, so distinctness here is what keeps the
    // two avatars from collapsing onto one PvpPlayer (the appearance-swap bug). Logged
    // for EVERY match (paired or bot) so a collision is visible on the wire during
    // bring-up (the spec's verification path).
    let uuids: Vec<&str> = loadouts.iter().map(|l| l.character_uuid.as_str()).collect();
    info!(
        "matchmaker: allocating gsid {game_session_id} — loadouts[*].character_uuid = {uuids:?} \
         ({} fighter(s): {} player(s) + {bots} bot(s))",
        loadouts.len(),
        tickets.len(),
    );

    // Never hand the client an empty server-controlled opponent. The engine cannot
    // turn a starter loadout into a distinct avatar: there is no character UUID to
    // bind and no op54 PROFILE to render, so the camera zooms out and "Setting Up"
    // never completes. This exact fallback was reached in production when the
    // arena_ai_mimics migration was absent. Fail visibly and release capacity instead
    // of allocating a match that neither the player nor the server can quit cleanly.
    if bots > 0 {
        if let Err(reason) = check_bot_loadouts_renderable(&loadouts, tickets.len()) {
            warn!(
                "matchmaker: SOLO-BOT SETUP rejected (gsid {game_session_id}) — {reason}. \
                 Sending MatchmakingFailed; select a complete Mimic as AI character and verify \
                 the arena_ai_mimics migration before retrying."
            );
            for t in tickets {
                warn!(
                    "matchmaker: ticket {} → MatchmakingFailed (unrenderable bot guard)",
                    t.ticket_id
                );
                let _ = t
                    .rms
                    .send(MatchmakingMessage::Failed {
                        ticket_id: t.ticket_id,
                    })
                    .await;
            }
            return None;
        }
    }

    // For a REAL PAIRED (human-vs-human) match, refuse to ship a known-collapsed
    // appearance: two fighters with the same — or an empty — `character_uuid` make
    // every per-peer opponent-avatar `propId4` equal the local avatar's, so the client
    // dresses the opponent body in the LOCAL char's customization (names stay correct).
    // Mirror the ghost path's `is_self_match` skip, but for the human pair: drop the
    // match rather than ship the swap (the two devices can't be visually distinguished).
    // Bots are excluded (`bots == 0` on the paired path; the solo-vs-bot collapse is
    // the ARENA_DEBUG_GHOST guard's concern). [Fix 1 + Fix 2 of the spec.]
    //
    // FIX 2 — UN-STICK on same-char rejection: previously the two tickets were left
    // silently unresolved, so each client hung at "determining server" until the 600s
    // solo-fallback timer fired (the `waiting` slot is empty after pairing, so neither
    // ticket stays in the actor — they just vanish). Now we send `MatchmakingFailed`
    // (ticketStatus "MatchmakingFailed", il2cpp-confirmed dump.cs 484188) to each
    // client immediately. The client's `RmsMatchmakingEvent.HasFailed()` / the
    // `PvpClientStatsCollector.MatchmakingFailed()` path surfaces this as an error
    // on the matchmaking screen, so the player sees a clear failure rather than an
    // infinite wait. Root cause of the same-char collapse is Fix 1 (device→char
    // binding instability); Fix 2 is the safety net when Fix 1's binding is still
    // incomplete (e.g. the prod DB hasn't been migrated yet or a device has never
    // been bound).
    if paired && bots == 0 {
        // Both halves of the identity are checked: the binding KEY (character_uuid,
        // what the client's GetPvpPlayer looks the avatar up by) and the VALUE it
        // dresses that avatar from (profile_character_json). Either one collapsing is
        // the same visible bug, so both are hard failures.
        let identity_check = check_paired_uuids_distinct(&loadouts)
            .and_then(|()| check_paired_profiles_present_and_distinct(&loadouts));
        if let Err(reason) = identity_check {
            warn!(
                "matchmaker: PAIRED-MATCH APPEARANCE COLLAPSE rejected (gsid {game_session_id}) — {reason} \
                 Sending MatchmakingFailed to both clients (Fix 2 un-stick). Root cause: two peers \
                 resolved to the SAME characters row — re-link each device to its own character via \
                 /arena (or wait for the source_wg_ip Fix 1 migration to restore lost bindings)."
            );
            for t in tickets {
                warn!(
                    "matchmaker: ticket {} → MatchmakingFailed (paired-match appearance guard, same char UUID)",
                    t.ticket_id
                );
                // Best-effort: if the client's RMS feed is already closed this is a no-op.
                let _ = t
                    .rms
                    .send(MatchmakingMessage::Failed {
                        ticket_id: t.ticket_id,
                    })
                    .await;
            }
            return None;
        }
    }

    let expected_udp_ips: Vec<Option<IpAddr>> = tickets
        .iter()
        .map(|ticket| ticket.expected_udp_ip)
        .collect();
    let h2h_pair_matches_today = if h2h_pair_matches_today_applies(paired, bots, &loadouts) {
        crate::realm::scope(
            realm,
            pair_daily_h2h_count(db, &loadouts[0].character_uuid, &loadouts[1].character_uuid),
        )
        .await
    } else {
        0
    };
    // #949: under the 8000 rule each player's daily +15 counts their own fights
    // vs humans today, so look it up per slot (same realm and bounds as above).
    let h2h_bonus_fights_today: Vec<usize> =
        if h2h_pair_matches_today_applies(paired, bots, &loadouts)
            && ranking_config.cups_rule == crate::arena::ranking::CupsRule::Haudrauf8000
        {
            let boundary = ranking_config.boundary_rule.boundary;
            let mut counts = Vec::with_capacity(loadouts.len());
            for lo in loadouts.iter() {
                counts.push(
                    tokio::time::timeout(
                        Duration::from_millis(1500),
                        crate::realm::scope(
                            realm,
                            crate::arena::boundary_rule::bonus_fights_today(
                                db,
                                &lo.character_uuid,
                                boundary,
                            ),
                        ),
                    )
                    .await
                    .unwrap_or(0),
                );
            }
            counts
        } else {
            Vec::new()
        };
    // Tracker #678: each player's "hide Guffaw" choice, read here (before the
    // match exists) so the engine never waits on the database. Only a human
    // opponent can emote, so a bot match skips the read; bounded like the
    // loadout reads so a starved pool cannot stall the matchmaker loop.
    let mut hides_guffaw = vec![false; tickets.len()];
    if bots == 0 {
        for (slot, t) in tickets.iter().enumerate() {
            hides_guffaw[slot] = tokio::time::timeout(
                Duration::from_millis(1500),
                crate::realm::scope(
                    t.realm,
                    crate::arena::hide_guffaw::hides_guffaw(db, t.user_id),
                ),
            )
            .await
            // A timed-out read falls back to the default, which is hidden.
            .unwrap_or(true);
        }
    }
    // Ping fairplay (two admin switches, both default on): read here for the same
    // reason as the Guffaw choice. Humans are held only in human-vs-human matches;
    // the AI switch applies to bot matches.
    let fairplay = tokio::time::timeout(
        Duration::from_millis(1500),
        crate::arena::ping_fairplay::fairplay_switches(db),
    )
    .await
    .unwrap_or_default();
    if !registry.allocate_with_bots_and_peer_ips(
        &psids,
        loadouts,
        game_session_id,
        bots,
        &expected_udp_ips,
        MatchRankingContext {
            config: ranking_config,
            h2h_pair_matches_today,
            h2h_bonus_fights_today,
            realm,
        },
    ) {
        // Lost a race for the last slot (the loop's full gate normally holds tickets
        // before they get here). Never leave the ticket silently unresolved — the
        // player would search until they gave up. `MatchmakingFailed` makes the client
        // retry on its own in 2-10 s, and that retry meets the full gate / 503-402-4.
        for t in tickets {
            warn!(
                "matchmaker: at capacity — ticket {} → MatchmakingFailed (client retries)",
                t.ticket_id
            );
            registry.capacity.note_refusal();
            let _ = t
                .rms
                .send(MatchmakingMessage::Failed {
                    ticket_id: t.ticket_id,
                })
                .await;
        }
        return None;
    }
    // #506: which account holds each ticket slot, so a reconnect from a new IP can
    // be checked against that account's authenticated requests.
    let slot_accounts: Vec<Option<Uuid>> = tickets.iter().map(|t| Some(t.user_id)).collect();
    registry.set_slot_accounts(game_session_id, &slot_accounts);
    registry.set_slot_hides_guffaw(game_session_id, &hides_guffaw);
    registry.set_fairplay(game_session_id, fairplay);
    info!(
        "matchmaker: resolved {} ({} player(s), gsid {game_session_id}, world {}) — clients dial {}:{}",
        if paired { "PAIR" } else { "solo/bot" },
        tickets.len(),
        realm.as_str(),
        config.advertise_host,
        config.udp_port
    );

    for (t, psid) in tickets.iter().zip(psids.iter()) {
        let succeeded = MatchmakingMessage::Succeeded {
            ticket_id: t.ticket_id,
            player_session_id: psid.clone(),
            game_session_id,
            address: advertise_host_for(config, t.via_vpn),
            port: config.udp_port,
        };
        // Send to the client's CURRENT live rms sender (re-fetched here, not the sender
        // captured at enqueue): the client reconnects its rms WS repeatedly, so a
        // captured sender would be a stale channel it no longer reads → the ONLY frame
        // carrying the arena address vanishes → permanent "determining server".
        //
        // And remember it: a client between sockets has no sender at all right now,
        // and one whose socket died a moment ago may never read this frame. The next
        // socket it opens gets it replayed (`Session::replay_pending_match`).
        if t.rms.send_succeeded(succeeded).await.is_err() {
            warn!(
                "matchmaker: ticket {} — no live client RMS sender for Succeeded (between sockets); held for replay on reconnect",
                t.ticket_id
            );
        }
        // Record the resolution so the web /arena page can show "matched".
        crate::realm::scope(
            t.realm,
            record_match_resolved(db, t.ticket_id, game_session_id, paired),
        )
        .await;
    }
    Some(game_session_id)
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)] // accepted for wire-compat; not used by the v1 solo+bot matcher
pub struct CreateMatchRequest {
    #[serde(default)]
    player_id: Option<Uuid>,
    #[serde(default)]
    fleet_key: Option<String>,
    #[serde(default)]
    player_region_latencies: Option<serde_json::Value>,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct CreateMatchResponse {
    r#match: MatchTicket,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct MatchTicket {
    ticket_id: Uuid,
    status: &'static str,
    port: u16,
}

const DRAIN_CREATE_WAIT: Duration = Duration::from_secs(5);
const DRAIN_CREATE_POLL: Duration = Duration::from_millis(50);

/// Paired (human-vs-human) tickets `user_id` queued in the last `days` days.
async fn recent_h2h_tickets(
    conn: &mut diesel_async::AsyncPgConnection,
    user_id: Uuid,
    days: u64,
) -> u64 {
    use diesel_async::RunQueryDsl;
    #[derive(diesel::QueryableByName)]
    struct CountRow {
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        count: i64,
    }
    diesel::sql_query(
        "SELECT COUNT(*) AS count FROM arena_matches \
         WHERE user_id = $1 AND paired \
           AND recorded_at > now() - make_interval(days => $2)",
    )
    .bind::<diesel::sql_types::Uuid, _>(user_id)
    .bind::<diesel::sql_types::Integer, _>(days.min(3650) as i32)
    .get_result::<CountRow>(conn)
    .await
    .map(|r| r.count.max(0) as u64)
    .unwrap_or(0)
}

/// Is this player ACTIVE — a regular at human-vs-human fights? At least
/// `ArenaConfig::active_min_h2h` paired tickets in the last `active_window_days`.
/// Humans first gives an active player a longer wait for a human before an AI.
///
/// `arena_matches` is the human-only ticket log and is indexed on `recorded_at`, so
/// the window bounds the scan. A failed lookup is "casual": the shorter wait, which is
/// today's behaviour.
async fn load_active(app_state: &Arc<ServerGlobal>, user_id: Uuid) -> bool {
    let config = &app_state.arena.config;
    if config.active_min_h2h == 0 {
        return false;
    }
    let Ok(mut conn) = app_state.db_pool.get().await else {
        return false;
    };
    let count = recent_h2h_tickets(&mut conn, user_id, config.active_window_days).await;
    count >= config.active_min_h2h
}

/// The queueing player's level and trophies, for the pairing bracket.
///
/// Returns `None` rather than an error on any failure — no character, no database,
/// a malformed row. Matchmaking must degrade to "pair anyone" rather than refuse
/// to queue someone because a lookup went wrong.
async fn load_skill(
    app_state: &Arc<ServerGlobal>,
    user_id: Uuid,
    character_id: Option<Uuid>,
) -> Option<Skill> {
    use crate::schema::characters;
    use diesel::{ExpressionMethods, QueryDsl};
    use diesel_async::RunQueryDsl;

    let mut conn = app_state.db_pool.get().await.ok()?;
    let rows: Vec<(Uuid, serde_json::Value)> = characters::table
        .filter(characters::user_id.eq(user_id))
        .select((characters::id, characters::character))
        .load(&mut conn)
        .await
        .ok()?;
    let active_season_id: Option<Uuid> = arena_seasons::table
        .filter(arena_seasons::status.eq("active"))
        .select(arena_seasons::id)
        .order(arena_seasons::starts_at.desc())
        .first(&mut conn)
        .await
        .optional()
        .ok()
        .flatten();
    let skill_of = |c: &serde_json::Value| {
        let character_season_id = c
            .get("pvpSeasonId")
            .and_then(|value| value.as_str())
            .and_then(|value| Uuid::parse_str(value).ok());
        // Late imports from a different season are reset in `load_loadout` before
        // the fight. Bracket them at that effective zero here as well, rather than
        // pairing one last match using the inherited retail total.
        let stale_season = active_season_id
            .map(|active| character_season_id != Some(active))
            .unwrap_or(false);
        Some(Skill {
            level: c.get("level")?.as_i64()? as i32,
            trophies: if stale_season {
                0
            } else {
                c.get("matchmakingPvpTrophies")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0)
            },
        })
    };
    // The request DOES say which character is queueing — `matches/create`'s `playerId`.
    // Bracket on that one, so the character you are matched as is the character you
    // fight as. This used to take the max across all of a player's characters while
    // `load_loadout` took an arbitrary row, so the two could disagree.
    if let Some(want) = character_id {
        if let Some((_, c)) = rows.iter().find(|(id, _)| *id == want) {
            return skill_of(c);
        }
    }
    // No character named (or it is not this user's): strongest, matching
    // `pick_character`'s fallback so the two stay in agreement.
    rows.into_iter()
        .filter_map(|(_, c)| skill_of(&c))
        .max_by_key(|s| (s.trophies, s.level))
}

#[post("/blades.bgs.services/api/matchmaking/v1/public/matches/create")]
pub async fn create_match(
    req: actix_web::HttpRequest,
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    body: web::Json<CreateMatchRequest>,
) -> Result<Json<CreateMatchResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    // A deployment drain is often cancelled within a moment when the replacement
    // process wins readiness. The client does not retry a 503 here, so wait briefly
    // for the normal path to reopen instead of stranding it on the matchmaking screen.
    if !AtomicBool::load(&app_state.arena.accepting_matches, Ordering::Acquire) {
        let deadline = tokio::time::Instant::now() + DRAIN_CREATE_WAIT;
        while !AtomicBool::load(&app_state.arena.accepting_matches, Ordering::Acquire)
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(DRAIN_CREATE_POLL).await;
        }
    }
    // The RMS WebSocket must already be open — the client holds it from login. We
    // require it open at enqueue (so a client without a feed can't queue), but we hand
    // the matchmaker the `Arc<Session>` (not a cloned sender): the client reconnects
    // its rms WS repeatedly, so the matchmaker must re-fetch the CURRENT live sender at
    // resolve time (`RmsHandle::Session`) or `Succeeded` lands in a stale channel and
    // the client hangs at "determining server" (the stale-sender race).
    // 409-4-1 when there is no feed. NOTE: this being empty is not always the
    // client's fault — until 2026-07-30 a reconnecting socket's predecessor
    // blind-cleared the slot on teardown, so a client with a perfectly healthy
    // WebSocket got 409-4-1 on every match for the rest of its session. See
    // Session::clear_matchmaking_ws_if_owner.
    //
    // A client BETWEEN sockets is still accepted (#375). Now that a closed socket
    // releases the slot immediately instead of ~20 s later, refusing every create
    // that lands in a reconnect gap would turn a routine reconnect into a 409; the
    // ticket's `Succeeded` is remembered and replayed on the next socket anyway.
    if session
        .session
        .rms_down_for(Instant::now())
        .await
        .is_some_and(|down| down > RMS_RECONNECT_GRACE)
    {
        log::warn!(
            "matchmaker: refusing ticket for user {} — no rms feed registered",
            session.session.user_id
        );
        return Err(BladeApiError::new(StatusCode::CONFLICT, 4, 1));
    }

    let new_ticket_id = Uuid::new_v4();
    let ticket_id = app_state.arena.active_tickets.reserve_or_existing(
        session.session.user_id,
        new_ticket_id,
        &app_state.arena.registry,
    );
    if ticket_id != new_ticket_id {
        // The same player asking again while their ticket is live. If that ticket is
        // already matched and the match is still waiting for them, the client missed
        // its `Succeeded` — send it again rather than a bare QUEUED that nothing will
        // ever follow (#375).
        let registry = &app_state.arena.registry;
        let now = Instant::now();
        // Forced: the repeat itself says the client did not act on the frame, even
        // when it went to this very socket (board item 38).
        if session
            .session
            .resend_pending_match(|p| {
                p.ticket_id == ticket_id && match_still_wants(p, registry, now)
            })
            .await
        {
            info!(
                "matchmaker: repeated create for matched ticket {ticket_id} (user {}) — replayed MatchmakingSucceeded (forced resend)",
                session.session.user_id
            );
        }
        return Ok(Json(CreateMatchResponse {
            r#match: MatchTicket {
                ticket_id,
                status: "QUEUED",
                port: 0,
            },
        }));
    }

    // A full arena, past the grace: tell the player now instead of queueing them
    // behind matches that cannot start. (A repeated create for a live ticket returned
    // above — that player already holds a ticket or a match.)
    if let Some(refusal) = capacity_refusal(
        &app_state.arena.registry,
        &app_state.arena.config,
        Instant::now(),
    ) {
        app_state
            .arena
            .active_tickets
            .remove_queued(session.session.user_id, ticket_id);
        return Err(refusal);
    }

    // A brand-new search: whatever match an earlier ticket was sent is not this one.
    session.session.clear_pending_match(None);

    // Read the player's strength once, here, so the matchmaker actor stays
    // synchronous over its queue and never blocks pairing on a database round trip.
    // A failed lookup is not fatal: `compatible` treats an unknown skill as
    // matchable, so the worst case is the old behaviour for that one player.
    // `playerId` is the CHARACTER queueing, not the account — capture-confirmed: that
    // UUID appears 3,198 times in `/characters/{id}/...` paths in the corpus and never
    // where an account id belongs. We used to bind this body to `_body` and discard it.
    let character_id = body.player_id;
    let skill = load_skill(&app_state, session.session.user_id, character_id).await;
    let active = load_active(&app_state, session.session.user_id).await;
    // The alt's "Fight AI" setting, read here for the same reason as the skill.
    let fights_ai =
        crate::arena::fight_ai::fights_ai(&app_state.db_pool, session.session.user_id).await;
    // The account's "AI opponent after a short wait" switch (#783), same reason.
    let quick_ai =
        crate::arena::quick_ai::quick_ai_cap(&app_state.db_pool, session.session.user_id).await;

    let via_vpn = req.headers().get("X-Newblades-Device-Ip").is_some();
    let expected_udp_ip = trusted_client_ip(&req);

    app_state
        .arena
        .matchmaker_tx
        .send(MatchmakerCommand::Enqueue(TicketRequest {
            // The request's realm (the middleware set it): a new-app session
            // queues in the new world's pool.
            realm: crate::realm::current(),
            ticket_id,
            user_id: session.session.user_id,
            character_id,
            rms: RmsHandle::Session(session.session.clone()),
            active,
            skill,
            // The mitm addon stamps X-Newblades-Device-Ip from the client's
            // WireGuard peer IP; edge-nginx ERASES it on the public path
            // precisely so it cannot be spoofed from the internet. Its presence
            // is therefore a trustworthy "came through the tunnel" signal — the
            // same erasure identity already depends on.
            //
            // Absent ⇒ public. The safe direction: a tunnel client wrongly told
            // the public address can still reach it (full tunnel routes out),
            // whereas a public client told 10.99.0.1 can reach nothing.
            via_vpn,
            expected_udp_ip,
            fights_ai,
            quick_ai,
        }))
        .map_err(|_| {
            app_state
                .arena
                .active_tickets
                .remove_queued(session.session.user_id, ticket_id);
            BladeApiError::new(StatusCode::SERVICE_UNAVAILABLE, 4, 2)
        })?;

    Ok(Json(CreateMatchResponse {
        r#match: MatchTicket {
            ticket_id,
            status: "QUEUED",
            port: 0,
        },
    }))
}

#[post("/blades.bgs.services/api/matchmaking/v1/public/matches/{ticket_id}/cancel")]
pub async fn cancel_match(
    path: web::Path<Uuid>,
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
) -> Result<HttpResponse, BladeApiError> {
    let session = session.get_session_or_error()?;
    let ticket_id = path.into_inner();
    info!("matchmaker: cancel ticket {ticket_id}");
    session.session.clear_pending_match(Some(ticket_id));
    // A cancel for a ticket that already has a match: this player is not coming. If
    // the match never filled, let the sweep release whoever is waiting in it now
    // instead of after the full connect deadline (#375: on 2026-10-01 21:11:01 the
    // no-show cancelled seven seconds after being paired; the opponent waited 41 more).
    if let Some((game_session_id, cooldown)) = cancel_matched_ticket(
        &app_state.arena.active_tickets,
        &app_state.arena.registry,
        app_state.arena.config.prefight_cancel_cooldown_secs,
        session.session.user_id,
        ticket_id,
        Instant::now(),
    ) {
        info!(
            "matchmaker: ticket {ticket_id} cancelled after it was matched — match {game_session_id} will be released{}",
            if cooldown.is_some() {
                " (paired with a human: next search held by the pre-fight cancel cooldown, #496)"
            } else {
                ""
            }
        );
    }
    app_state
        .arena
        .active_tickets
        .remove_queued(session.session.user_id, ticket_id);
    // Route the cancel INTO the matchmaker actor so it actually DEQUEUES the ticket
    // from `waiting`. This was previously an acknowledged no-op, so a cancelled ticket
    // still zombie-resolved into a bot match on the solo-fallback timer (the client got
    // a `Succeeded`/"determining server" for a match it had abandoned). Scoped to this
    // user's id so a cancel can only drop that user's own waiting ticket. Best-effort:
    // if the actor's channel is gone the ticket can't be in-queue anyway.
    let _ = app_state
        .arena
        .matchmaker_tx
        .send(MatchmakerCommand::Cancel {
            ticket_id,
            user_id: session.session.user_id,
        });
    // Captured behavior: 200 with a literal `null` body.
    Ok(HttpResponse::Ok()
        .content_type("application/json")
        .body("null"))
}

/// How long one bot draw may take before it is abandoned (report #827).
const BOT_LOAD_BUDGET: std::time::Duration = std::time::Duration::from_millis(1500);
/// How many times a bot draw is tried before the ticket fails (report #827).
const BOT_LOAD_ATTEMPTS: u32 = 2;

/// Run `attempt(n)` up to `tries` times, each bounded by `per_try`, and return the
/// first result that arrives in time; `None` when every try timed out.
///
/// The matchmaker is a single actor, so every await in it is bounded. One stalled
/// draw used to fail the player's search outright (report #827); a second bounded
/// try recovers the stall without ever waiting unbounded.
async fn first_within<T, F, Fut>(
    tries: u32,
    per_try: std::time::Duration,
    mut attempt: F,
) -> Option<T>
where
    F: FnMut(u32) -> Fut,
    Fut: std::future::Future<Output = T>,
{
    for n in 0..tries {
        if let Ok(v) = tokio::time::timeout(per_try, attempt(n)).await {
            return Some(v);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    /// Report #827: a stalled first bot draw is retried instead of failing the search.
    #[tokio::test]
    async fn a_stalled_bot_draw_is_retried_once() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let calls = AtomicU32::new(0);
        let got = first_within(2, std::time::Duration::from_millis(50), |n| {
            calls.fetch_add(1, Ordering::SeqCst);
            async move {
                if n == 0 {
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                }
                n
            }
        })
        .await;
        assert_eq!(got, Some(1), "the second, prompt try is used");
        assert_eq!(AtomicU32::load(&calls, Ordering::SeqCst), 2);

        let calls = AtomicU32::new(0);
        let never = first_within(2, std::time::Duration::from_millis(50), |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            async {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            }
        })
        .await;
        assert_eq!(never, None, "two stalls still fail, bounded");
        assert_eq!(AtomicU32::load(&calls, Ordering::SeqCst), 2);

        let calls = AtomicU32::new(0);
        let fast = first_within(2, std::time::Duration::from_millis(50), |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            async { 7 }
        })
        .await;
        assert_eq!(fast, Some(7));
        assert_eq!(
            AtomicU32::load(&calls, Ordering::SeqCst),
            1,
            "a prompt draw is not repeated"
        );
    }

    fn advertise_test_config() -> ArenaConfig {
        ArenaConfig {
            public_advertise_host: None,
            advertise_host: "127.0.0.1".into(),
            udp_port: 7777,
            max_concurrent_matches: 4,
            max_queued_players: 64,
            full_grace_secs: 15,
            solo_fallback_secs: 15,
            debug_ghost_user_id: None,
            bot_user_ids: Vec::new(),
            immediate_bot_users: Vec::new(),
            ai_only_users: Vec::new(),
            busy_fallback_secs: 230,
            recent_fallback_secs: 30,
            recent_window_secs: 300,
            bot_delay_min_secs: 0,
            bot_delay_max_secs: 0,
            prefight_cancel_cooldown_secs: 0,
            humans_first_cooldown_secs: 0,
            humans_first_max_wait_secs: 0,
            humans_first_active_cooldown_secs: 0,
            humans_first_active_max_wait_secs: 0,
            active_min_h2h: 0,
            active_window_days: 28,
            reconnect: crate::arena::match_registry::ReconnectPolicy::OFF,
        }
    }

    /// Which address a player is told to dial IS the VPN-free arena fix, and
    /// getting it backwards fails silently: the client simply never connects,
    /// with nothing logged on our side because nothing ever reaches us.
    #[test]
    fn tunnel_and_public_clients_get_different_addresses() {
        let mut cfg = advertise_test_config();
        cfg.advertise_host = "10.99.0.1".into();
        cfg.public_advertise_host = Some("203.0.113.7".into());

        // A tunnel client keeps the tunnel address: it is what they can route
        // to, AND what keeps their arena traffic inside the capture path.
        assert_eq!(advertise_host_for(&cfg, true), "10.99.0.1");
        // A public client cannot reach an RFC1918 address at all.
        assert_eq!(advertise_host_for(&cfg, false), "203.0.113.7");
    }

    /// A deployment that has not configured a public path must behave exactly as
    /// it did before the VPN-free build existed — not publish an address it does
    /// not serve.
    #[test]
    fn without_a_public_host_nothing_changes_for_anyone() {
        let mut cfg = advertise_test_config();
        cfg.advertise_host = "10.99.0.1".into();
        cfg.public_advertise_host = None;
        assert_eq!(advertise_host_for(&cfg, true), "10.99.0.1");
        assert_eq!(advertise_host_for(&cfg, false), "10.99.0.1");
    }

    /// An empty ARENA_ADVERTISE_HOST_PUBLIC is a configuration slip, not a
    /// hostname. `from_env` filters it to None; without that every public client
    /// would be told to dial "".
    #[test]
    fn an_empty_public_host_is_filtered_to_none() {
        unsafe { std::env::set_var("ARENA_ADVERTISE_HOST_PUBLIC", "   ") };
        let cfg = ArenaConfig::from_env();
        unsafe { std::env::remove_var("ARENA_ADVERTISE_HOST_PUBLIC") };
        assert_eq!(cfg.public_advertise_host, None, "blank must read as unset");
    }
    use super::*;
    use crate::arena::config::ArenaConfig;
    use tokio::sync::mpsc::unbounded_channel;

    /// playerSessionId derivation (Gap 3 + retail s506 shape): all players in a match
    /// share the gameSessionId-derived first-three-group prefix, differ only in the
    /// per-player suffix, and each is a well-formed `psess-`+UUID. Pure (no DB / actor),
    /// so it covers the psess contract independently of the matchmaker loop (which, for a
    /// real PAIR, now needs distinct non-empty character UUIDs — see
    /// `pairs_two_distinct_tickets` / the appearance guard).
    #[test]
    fn psess_derived_from_gsid() {
        let gsid = Uuid::new_v4();
        let psids = derive_player_session_ids(gsid, 2);
        assert_eq!(psids.len(), 2);
        let (psid_a, psid_b) = (&psids[0], &psids[1]);
        assert_ne!(
            psid_a, psid_b,
            "each player gets a distinct playerSessionId"
        );

        let gsid_s = gsid.to_string();
        let want_prefix = format!(
            "psess-{}",
            gsid_s.splitn(4, '-').take(3).collect::<Vec<_>>().join("-")
        );
        assert!(
            psid_a.starts_with(&want_prefix) && psid_b.starts_with(&want_prefix),
            "both psess derive their first 3 groups from the gsid: prefix {want_prefix}, got {psid_a} / {psid_b}"
        );
        for (label, psid) in [("A", psid_a), ("B", psid_b)] {
            let body = psid.strip_prefix("psess-").expect("psess- prefix");
            assert_eq!(
                body.split('-').count(),
                5,
                "psess {label} is a well-formed UUID body (8-4-4-4-12): {psid}"
            );
        }
        let suffix = |p: &str| p.splitn(4, '-').skip(3).collect::<Vec<_>>().join("-");
        assert_ne!(
            suffix(psid_a),
            suffix(psid_b),
            "per-player suffixes are distinct"
        );
    }

    /// Two tickets enqueued back-to-back form ONE shared match — but a DB-less pair
    /// (both `load_loadout`s fall back to the empty-UUID `starter()`) is now REFUSED by
    /// the paired-match appearance guard (`docs/arena-appearance-bug-spec.md`): two
    /// empty `character_uuid`s would collapse both avatars onto the local PvpPlayer
    /// (the appearance-swap bug). No `Succeeded` is sent; capacity is returned. The
    /// un-stick test below (`same_char_pair_gets_failed_not_hung`) covers Fix 2 (the
    /// `Failed` message sent on the rejection path).
    #[tokio::test]
    async fn pairs_two_tickets_refused_when_uuids_collapse() {
        let registry = MatchRegistry::new(4);
        let config = ArenaConfig {
            public_advertise_host: None,
            advertise_host: "127.0.0.1".into(),
            udp_port: 7777,
            max_concurrent_matches: 4,
            max_queued_players: 64,
            full_grace_secs: 15,
            solo_fallback_secs: 15,
            debug_ghost_user_id: None,
            bot_user_ids: Vec::new(),
            immediate_bot_users: Vec::new(),
            ai_only_users: Vec::new(),
            busy_fallback_secs: 230,
            recent_fallback_secs: 30,
            recent_window_secs: 300,
            bot_delay_min_secs: 0,
            bot_delay_max_secs: 0,
            prefight_cancel_cooldown_secs: 0,
            humans_first_cooldown_secs: 0,
            humans_first_max_wait_secs: 0,
            humans_first_active_cooldown_secs: 0,
            humans_first_active_max_wait_secs: 0,
            active_min_h2h: 0,
            active_window_days: 28,
            reconnect: crate::arena::match_registry::ReconnectPolicy::OFF,
        };
        let (tx, rx) = unbounded_channel::<MatchmakerCommand>();
        tokio::spawn(matchmaker_loop(
            rx,
            config,
            registry.clone(),
            Arc::new(ActiveTickets::default()),
            None,
        ));

        let (rms_a, mut recv_a) = unbounded_channel();
        let (rms_b, mut recv_b) = unbounded_channel();
        tx.send(MatchmakerCommand::Enqueue(TicketRequest {
            realm: crate::realm::Realm::Real,
            via_vpn: true,
            expected_udp_ip: None,
            ticket_id: Uuid::new_v4(),
            user_id: Uuid::new_v4(),
            character_id: None,
            rms: RmsHandle::Direct(rms_a),
            active: false,
            skill: None,
            fights_ai: true,
            quick_ai: None,
        }))
        .unwrap();
        tx.send(MatchmakerCommand::Enqueue(TicketRequest {
            realm: crate::realm::Realm::Real,
            via_vpn: true,
            expected_udp_ip: None,
            ticket_id: Uuid::new_v4(),
            user_id: Uuid::new_v4(),
            character_id: None,
            rms: RmsHandle::Direct(rms_b),
            active: false,
            skill: None,
            fights_ai: true,
            quick_ai: None,
        }))
        .unwrap();

        // No `Succeeded` arrives on either channel (the empty-UUID pair is refused).
        // (The `Failed` frames arrive before this timeout — see `same_char_pair_gets_failed_not_hung`.)
        let no_succeeded = |r: &Result<Option<MatchmakingMessage>, _>| {
            !matches!(r, Ok(Some(MatchmakingMessage::Succeeded { .. })))
        };
        // Drain up to 3 messages per side (Searching + PotentialMatch + Failed) and
        // confirm no Succeeded sneaks through.
        for _ in 0..3 {
            let got_a = tokio::time::timeout(Duration::from_millis(200), recv_a.recv()).await;
            assert!(
                no_succeeded(&got_a),
                "no Succeeded for an empty-UUID paired match (appearance guard)"
            );
            if matches!(got_a, Err(_)) {
                break;
            } // timeout = no more messages
        }
        for _ in 0..3 {
            let got_b = tokio::time::timeout(Duration::from_millis(200), recv_b.recv()).await;
            assert!(
                no_succeeded(&got_b),
                "no Succeeded for an empty-UUID paired match (appearance guard)"
            );
            if matches!(got_b, Err(_)) {
                break;
            }
        }
        // The capacity permit was returned (no match allocated), so all 4 are free.
        assert_eq!(
            registry.available_permits(),
            4,
            "the refused pair holds no capacity permit"
        );
    }

    /// Fix 2 — un-stick on same-char rejection: when the appearance guard rejects
    /// a same-character pair (both tickets resolve to the same empty-UUID starter
    /// loadout, as in the no-DB unit environment), each client must receive a
    /// `MatchmakingFailed` frame (ticketStatus "MatchmakingFailed",
    /// il2cpp-confirmed dump.cs 484188) rather than being left silently unresolved
    /// and hanging at "determining server" until the 600s solo-fallback timer.
    #[tokio::test]
    async fn same_char_pair_gets_failed_not_hung() {
        let registry = MatchRegistry::new(4);
        let config = ArenaConfig {
            public_advertise_host: None,
            advertise_host: "127.0.0.1".into(),
            udp_port: 7777,
            max_concurrent_matches: 4,
            max_queued_players: 64,
            full_grace_secs: 15,
            solo_fallback_secs: 600, // long fallback — the Failed must arrive BEFORE it
            debug_ghost_user_id: None,
            bot_user_ids: Vec::new(),
            immediate_bot_users: Vec::new(),
            ai_only_users: Vec::new(),
            busy_fallback_secs: 230,
            recent_fallback_secs: 30,
            recent_window_secs: 300,
            bot_delay_min_secs: 0,
            bot_delay_max_secs: 0,
            prefight_cancel_cooldown_secs: 0,
            humans_first_cooldown_secs: 0,
            humans_first_max_wait_secs: 0,
            humans_first_active_cooldown_secs: 0,
            humans_first_active_max_wait_secs: 0,
            active_min_h2h: 0,
            active_window_days: 28,
            reconnect: crate::arena::match_registry::ReconnectPolicy::OFF,
        };
        let (tx, rx) = unbounded_channel::<MatchmakerCommand>();
        tokio::spawn(matchmaker_loop(
            rx,
            config,
            registry.clone(),
            Arc::new(ActiveTickets::default()),
            None,
        ));

        let tid_a = Uuid::new_v4();
        let tid_b = Uuid::new_v4();
        let (rms_a, mut recv_a) = unbounded_channel();
        let (rms_b, mut recv_b) = unbounded_channel();
        tx.send(MatchmakerCommand::Enqueue(TicketRequest {
            realm: crate::realm::Realm::Real,
            via_vpn: true,
            expected_udp_ip: None,
            ticket_id: tid_a,
            user_id: Uuid::new_v4(),
            character_id: None,
            rms: RmsHandle::Direct(rms_a),
            active: false,
            skill: None,
            fights_ai: true,
            quick_ai: None,
        }))
        .unwrap();
        tx.send(MatchmakerCommand::Enqueue(TicketRequest {
            realm: crate::realm::Realm::Real,
            via_vpn: true,
            expected_udp_ip: None,
            ticket_id: tid_b,
            user_id: Uuid::new_v4(),
            character_id: None,
            rms: RmsHandle::Direct(rms_b),
            active: false,
            skill: None,
            fights_ai: true,
            quick_ai: None,
        }))
        .unwrap();

        // Drain until Failed arrives or 1 s elapses (Searching + PotentialMatch come first).
        let failed_a = {
            let mut found: Option<MatchmakingMessage> = None;
            loop {
                match tokio::time::timeout(Duration::from_millis(1000), recv_a.recv()).await {
                    Ok(Some(msg)) if matches!(msg, MatchmakingMessage::Failed { .. }) => {
                        found = Some(msg);
                        break;
                    }
                    Ok(Some(_)) => {} // Searching / PotentialMatch — keep draining
                    _ => break,       // timeout or channel closed
                }
            }
            found
        };
        let failed_b = {
            let mut found: Option<MatchmakingMessage> = None;
            loop {
                match tokio::time::timeout(Duration::from_millis(1000), recv_b.recv()).await {
                    Ok(Some(msg)) if matches!(msg, MatchmakingMessage::Failed { .. }) => {
                        found = Some(msg);
                        break;
                    }
                    Ok(Some(_)) => {}
                    _ => break,
                }
            }
            found
        };
        assert!(
            matches!(failed_a, Some(MatchmakingMessage::Failed { ticket_id }) if ticket_id == tid_a),
            "client A must receive Failed (appearance guard un-stick, Fix 2); got {failed_a:?}"
        );
        assert!(
            matches!(failed_b, Some(MatchmakingMessage::Failed { ticket_id }) if ticket_id == tid_b),
            "client B must receive Failed (appearance guard un-stick, Fix 2); got {failed_b:?}"
        );
        // No match was allocated.
        assert_eq!(
            registry.available_permits(),
            4,
            "same-char rejection must not consume a capacity permit"
        );
    }

    /// CRE-SOAK — `ARENA_IMMEDIATE_BOT_USERS` through the REAL matchmaker actor, not
    /// the `fallback_deadline` helper: an exempt ticket reaches the bot fallback at
    /// once, and the same ticket from a user who is NOT on the list does not, with a
    /// 600 s solo fallback so the timer itself can never fire inside the test.
    ///
    /// DB-less, the bot fallback has no character to field and answers `Failed` (the
    /// unrenderable-bot guard), so `Failed` arriving is the observable proof that the
    /// loop took the solo-fallback branch. Returns whether it arrived within `window`.
    async fn bot_fallback_fires_within(roster: Vec<Uuid>, user: Uuid, window: Duration) -> bool {
        let registry = MatchRegistry::new(4);
        let config = ArenaConfig {
            public_advertise_host: None,
            advertise_host: "127.0.0.1".into(),
            udp_port: 7777,
            max_concurrent_matches: 4,
            max_queued_players: 64,
            full_grace_secs: 15,
            solo_fallback_secs: 600,
            debug_ghost_user_id: None,
            bot_user_ids: Vec::new(),
            immediate_bot_users: roster,
            ai_only_users: Vec::new(),
            busy_fallback_secs: 600,
            recent_fallback_secs: 600,
            recent_window_secs: 300,
            bot_delay_min_secs: 0,
            bot_delay_max_secs: 0,
            prefight_cancel_cooldown_secs: 0,
            humans_first_cooldown_secs: 0,
            humans_first_max_wait_secs: 0,
            humans_first_active_cooldown_secs: 0,
            humans_first_active_max_wait_secs: 0,
            active_min_h2h: 0,
            active_window_days: 28,
            reconnect: crate::arena::match_registry::ReconnectPolicy::OFF,
        };
        let (tx, rx) = unbounded_channel::<MatchmakerCommand>();
        tokio::spawn(matchmaker_loop(
            rx,
            config,
            registry.clone(),
            Arc::new(ActiveTickets::default()),
            None,
        ));
        let (rms, mut recv) = unbounded_channel();
        let ticket_id = Uuid::new_v4();
        tx.send(MatchmakerCommand::Enqueue(TicketRequest {
            realm: crate::realm::Realm::Real,
            via_vpn: true,
            expected_udp_ip: None,
            ticket_id,
            user_id: user,
            character_id: None,
            rms: RmsHandle::Direct(rms),
            active: false,
            skill: None,
            fights_ai: true,
            quick_ai: None,
        }))
        .unwrap();
        let deadline = tokio::time::Instant::now() + window;
        loop {
            match tokio::time::timeout_at(deadline, recv.recv()).await {
                Ok(Some(MatchmakingMessage::Failed { ticket_id: t })) => {
                    assert_eq!(t, ticket_id);
                    return true;
                }
                Ok(Some(_)) => {} // Searching / PotentialMatch
                _ => return false,
            }
        }
    }

    #[tokio::test]
    async fn an_exempt_user_reaches_the_bot_fallback_through_the_real_loop() {
        let harness = Uuid::new_v4();
        assert!(
            bot_fallback_fires_within(vec![harness], harness, Duration::from_millis(1500)).await,
            "an ARENA_IMMEDIATE_BOT_USERS ticket must hit the bot fallback at once, not after 600 s"
        );
    }

    #[tokio::test]
    async fn a_user_not_on_the_roster_keeps_the_ordinary_wait_through_the_real_loop() {
        let harness = Uuid::new_v4();
        let someone = Uuid::new_v4();
        // Somebody else is exempt, and the roster is empty: neither shortens this wait.
        assert!(
            !bot_fallback_fires_within(vec![harness], someone, Duration::from_millis(1500)).await
        );
        assert!(!bot_fallback_fires_within(Vec::new(), someone, Duration::from_millis(1500)).await);
    }

    /// A waiting ticket whose client has gone (its RMS feed closed — cancelled, timed
    /// out + retried, or disconnected) must NOT be bot-matched on the solo-fallback
    /// timer (nor paired against). Before the liveness fix it lingered in `waiting`, so
    /// the next ticket paired with the dead one → a ghost match the opponent never
    /// connected to (the emu-vs-pixel "opponent never connected; 1/2" failure).
    #[tokio::test]
    async fn stale_waiting_ticket_is_dropped_not_bot_matched() {
        let registry = MatchRegistry::new(4);
        let config = ArenaConfig {
            public_advertise_host: None,
            advertise_host: "127.0.0.1".into(),
            udp_port: 7777,
            max_concurrent_matches: 4,
            max_queued_players: 64,
            full_grace_secs: 15,
            solo_fallback_secs: 1,
            debug_ghost_user_id: None,
            bot_user_ids: Vec::new(),
            immediate_bot_users: Vec::new(),
            ai_only_users: Vec::new(),
            busy_fallback_secs: 230,
            recent_fallback_secs: 30,
            recent_window_secs: 300,
            bot_delay_min_secs: 0,
            bot_delay_max_secs: 0,
            prefight_cancel_cooldown_secs: 0,
            humans_first_cooldown_secs: 0,
            humans_first_max_wait_secs: 0,
            humans_first_active_cooldown_secs: 0,
            humans_first_active_max_wait_secs: 0,
            active_min_h2h: 0,
            active_window_days: 28,
            reconnect: crate::arena::match_registry::ReconnectPolicy::OFF,
        };
        let (tx, rx) = unbounded_channel::<MatchmakerCommand>();
        tokio::spawn(matchmaker_loop(
            rx,
            config,
            registry.clone(),
            Arc::new(ActiveTickets::default()),
            None,
        ));

        // The client goes away immediately: drop the RMS receiver so is_closed() == true.
        let (rms_a, recv_a) = unbounded_channel();
        drop(recv_a);
        tx.send(MatchmakerCommand::Enqueue(TicketRequest {
            realm: crate::realm::Realm::Real,
            via_vpn: true,
            expected_udp_ip: None,
            ticket_id: Uuid::new_v4(),
            user_id: Uuid::new_v4(),
            character_id: None,
            rms: RmsHandle::Direct(rms_a),
            active: false,
            skill: None,
            fights_ai: true,
            quick_ai: None,
        }))
        .unwrap();

        // Past the solo-fallback timer: the dead ticket is dropped, not bot-matched, so
        // no capacity permit is consumed.
        tokio::time::sleep(Duration::from_millis(1400)).await;
        assert_eq!(
            registry.available_permits(),
            4,
            "a dead waiting ticket must not consume a match permit (dropped, not bot-matched)"
        );
    }

    /// WIRING TEST for the reported bug — drives the real actor, not the helper.
    ///
    /// `last_call_partner` passing in isolation proves nothing: this file already warns
    /// that "a test of `fallback_delay` alone passes even if the loop never asks the
    /// registry anything, which is how this feature would ship green and do nothing at
    /// all." So assert on the frames the loop actually PUSHED.
    ///
    /// Two players outside the opening bracket (18 levels / 400 trophies apart) press
    /// Fight 800 ms apart, and the solo fallback is 3 s — the shape the testers hit,
    /// where the bracket has not widened once before the bot deadline arrives.
    ///
    /// With no DB both players resolve to the nil character UUID, so the *paired* path
    /// is refused by the appearance guard and pushes `Failed`. An empty bot is now also
    /// refused, so sample BETWEEN the two solo deadlines:
    ///   - fixed:   A's last call pairs them -> `Failed` on both at A's deadline;
    ///   - pre-fix: A bots and fails alone; B has no terminal response yet.
    #[tokio::test]
    async fn two_humans_queueing_together_get_each_other_not_two_bots() {
        let registry = MatchRegistry::new(4);
        let config = ArenaConfig {
            public_advertise_host: None,
            advertise_host: "127.0.0.1".into(),
            udp_port: 7777,
            max_concurrent_matches: 4,
            max_queued_players: 64,
            full_grace_secs: 15,
            solo_fallback_secs: 3,
            debug_ghost_user_id: None,
            bot_user_ids: Vec::new(),
            immediate_bot_users: Vec::new(),
            ai_only_users: Vec::new(),
            busy_fallback_secs: 230,
            recent_fallback_secs: 30,
            recent_window_secs: 300,
            bot_delay_min_secs: 0,
            bot_delay_max_secs: 0,
            prefight_cancel_cooldown_secs: 0,
            humans_first_cooldown_secs: 0,
            humans_first_max_wait_secs: 0,
            humans_first_active_cooldown_secs: 0,
            humans_first_active_max_wait_secs: 0,
            active_min_h2h: 0,
            active_window_days: 28,
            reconnect: crate::arena::match_registry::ReconnectPolicy::OFF,
        };
        let (tx, rx) = unbounded_channel::<MatchmakerCommand>();
        tokio::spawn(matchmaker_loop(
            rx,
            config,
            registry.clone(),
            Arc::new(ActiveTickets::default()),
            None,
        ));

        let (rms_a, mut recv_a) = unbounded_channel();
        let (rms_b, mut recv_b) = unbounded_channel();

        tx.send(MatchmakerCommand::Enqueue(TicketRequest {
            realm: crate::realm::Realm::Real,
            via_vpn: true,
            expected_udp_ip: None,
            ticket_id: Uuid::new_v4(),
            user_id: Uuid::new_v4(),
            character_id: None,
            rms: RmsHandle::Direct(rms_a),
            active: false,
            skill: Some(Skill {
                level: 62,
                trophies: 610,
            }),
            fights_ai: true,
            quick_ai: None,
        }))
        .unwrap();

        tokio::time::sleep(Duration::from_millis(800)).await;

        tx.send(MatchmakerCommand::Enqueue(TicketRequest {
            realm: crate::realm::Realm::Real,
            via_vpn: true,
            expected_udp_ip: None,
            ticket_id: Uuid::new_v4(),
            user_id: Uuid::new_v4(),
            character_id: None,
            rms: RmsHandle::Direct(rms_b),
            active: false,
            skill: Some(Skill {
                level: 44,
                trophies: 210,
            }),
            fights_ai: true,
            quick_ai: None,
        }))
        .unwrap();

        fn drain(
            rx: &mut tokio::sync::mpsc::UnboundedReceiver<MatchmakingMessage>,
        ) -> (bool, bool) {
            let (mut failed, mut succeeded) = (false, false);
            while let Ok(message) = rx.try_recv() {
                match message {
                    MatchmakingMessage::Failed { .. } => failed = true,
                    MatchmakingMessage::Succeeded { .. } => succeeded = true,
                    _ => {} // Searching / PotentialMatch
                }
            }
            (failed, succeeded)
        }

        // 3.4 s after A queued: comfortably after A's 3 s deadline, still 400 ms
        // before B's. Only a last-call human pairing can resolve BOTH by now.
        tokio::time::sleep(Duration::from_millis(2600)).await;
        let (failed_a, succeeded_a) = drain(&mut recv_a);
        let (failed_b, succeeded_b) = drain(&mut recv_b);

        assert!(
            failed_a && failed_b && !succeeded_a && !succeeded_b,
            "A's last call did not pair both waiting humans (Failed a={failed_a} b={failed_b}, \
             Succeeded a={succeeded_a} b={succeeded_b}); B's own bot deadline has not arrived"
        );
    }

    /// WIRING TEST for the recent tier. `others_recent` passing in isolation says
    /// nothing about whether the loop keeps an arrival log or ever reads it.
    ///
    /// A queues and takes a bot, so A is neither waiting nor in a live match — the hole
    /// between `solo` and `busy` where two Discord-coordinated players kept missing each
    /// other. B then queues alone. Under the old two-tier rule B is handed a bot after
    /// `solo_fallback_secs`; with the arrival log wired, B holds for
    /// `recent_fallback_secs` instead, which is the window A needs to come back.
    #[tokio::test]
    async fn a_recently_seen_player_makes_the_next_queuer_hold_the_door() {
        let registry = MatchRegistry::new(4);
        let config = ArenaConfig {
            public_advertise_host: None,
            advertise_host: "127.0.0.1".into(),
            udp_port: 7777,
            max_concurrent_matches: 4,
            max_queued_players: 64,
            full_grace_secs: 15,
            solo_fallback_secs: 1,
            debug_ghost_user_id: None,
            bot_user_ids: Vec::new(),
            immediate_bot_users: Vec::new(),
            ai_only_users: Vec::new(),
            busy_fallback_secs: 230,
            recent_fallback_secs: 6,
            recent_window_secs: 300,
            bot_delay_min_secs: 0,
            bot_delay_max_secs: 0,
            prefight_cancel_cooldown_secs: 0,
            humans_first_cooldown_secs: 0,
            humans_first_max_wait_secs: 0,
            humans_first_active_cooldown_secs: 0,
            humans_first_active_max_wait_secs: 0,
            active_min_h2h: 0,
            active_window_days: 28,
            reconnect: crate::arena::match_registry::ReconnectPolicy::OFF,
        };
        let (tx, rx) = unbounded_channel::<MatchmakerCommand>();
        tokio::spawn(matchmaker_loop(
            rx,
            config,
            registry.clone(),
            Arc::new(ActiveTickets::default()),
            None,
        ));

        let (rms_a, _keep_a) = unbounded_channel();
        tx.send(MatchmakerCommand::Enqueue(TicketRequest {
            realm: crate::realm::Realm::Real,
            via_vpn: true,
            expected_udp_ip: None,
            ticket_id: Uuid::new_v4(),
            user_id: Uuid::new_v4(),
            character_id: None,
            rms: RmsHandle::Direct(rms_a),
            active: false,
            skill: Some(Skill {
                level: 50,
                trophies: 400,
            }),
            fights_ai: true,
            quick_ai: None,
        }))
        .unwrap();

        // A falls back to a bot and leaves the queue. A is now "recent" but neither
        // waiting nor (with no connected ENet peer) live.
        tokio::time::sleep(Duration::from_millis(1500)).await;

        let (rms_b, mut recv_b) = unbounded_channel();
        tx.send(MatchmakerCommand::Enqueue(TicketRequest {
            realm: crate::realm::Realm::Real,
            via_vpn: true,
            expected_udp_ip: None,
            ticket_id: Uuid::new_v4(),
            user_id: Uuid::new_v4(),
            character_id: None,
            rms: RmsHandle::Direct(rms_b),
            active: false,
            skill: Some(Skill {
                level: 50,
                trophies: 400,
            }),
            fights_ai: true,
            quick_ai: None,
        }))
        .unwrap();

        // Comfortably past B's solo deadline (1 s), comfortably inside the recent one (6 s).
        tokio::time::sleep(Duration::from_millis(3000)).await;

        let mut succeeded = false;
        while let Ok(msg) = recv_b.try_recv() {
            if matches!(msg, MatchmakingMessage::Succeeded { .. }) {
                succeeded = true;
            }
        }
        assert!(
            !succeeded,
            "B was handed a bot after ~1 s despite another human having queued moments \
             earlier — the arrival log is not reaching the deadline calculation"
        );
    }

    /// A CANCEL routed into the actor must DEQUEUE the waiting ticket so it never
    /// zombie-resolves on the solo-fallback timer. Before the fix, cancel was a no-op:
    /// the cancelled ticket stayed in `waiting` and still bot-matched after the timer,
    /// pushing a `Succeeded` for a match the client had abandoned. Here the waiting
    /// ticket is cancelled BEFORE the (short) fallback fires; past the timer no match
    /// was allocated (no permit consumed) and no `Succeeded` was sent.
    #[tokio::test]
    async fn cancel_dequeues_waiting_ticket() {
        let registry = MatchRegistry::new(4);
        let config = ArenaConfig {
            public_advertise_host: None,
            advertise_host: "127.0.0.1".into(),
            udp_port: 7777,
            max_concurrent_matches: 4,
            max_queued_players: 64,
            full_grace_secs: 15,
            solo_fallback_secs: 1,
            debug_ghost_user_id: None,
            bot_user_ids: Vec::new(),
            immediate_bot_users: Vec::new(),
            ai_only_users: Vec::new(),
            busy_fallback_secs: 230,
            recent_fallback_secs: 30,
            recent_window_secs: 300,
            bot_delay_min_secs: 0,
            bot_delay_max_secs: 0,
            prefight_cancel_cooldown_secs: 0,
            humans_first_cooldown_secs: 0,
            humans_first_max_wait_secs: 0,
            humans_first_active_cooldown_secs: 0,
            humans_first_active_max_wait_secs: 0,
            active_min_h2h: 0,
            active_window_days: 28,
            reconnect: crate::arena::match_registry::ReconnectPolicy::OFF,
        };
        let (tx, rx) = unbounded_channel::<MatchmakerCommand>();
        tokio::spawn(matchmaker_loop(
            rx,
            config,
            registry.clone(),
            Arc::new(ActiveTickets::default()),
            None,
        ));

        let tid = Uuid::new_v4();
        let uid = Uuid::new_v4();
        let (rms, mut recv) = unbounded_channel();
        tx.send(MatchmakerCommand::Enqueue(TicketRequest {
            realm: crate::realm::Realm::Real,
            via_vpn: true,
            expected_udp_ip: None,
            ticket_id: tid,
            user_id: uid,
            character_id: None,
            rms: RmsHandle::Direct(rms),
            active: false,
            skill: None,
            fights_ai: true,
            quick_ai: None,
        }))
        .unwrap();

        // Let Searching/PotentialMatch enqueue, then cancel BEFORE the 1s fallback.
        tokio::time::sleep(Duration::from_millis(100)).await;
        tx.send(MatchmakerCommand::Cancel {
            ticket_id: tid,
            user_id: uid,
        })
        .unwrap();

        // Past the fallback timer: the cancelled ticket must NOT have bot-matched.
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert_eq!(
            registry.available_permits(),
            4,
            "a cancelled ticket must not consume a match permit (dequeued, not zombie-resolved)"
        );
        // Drain the channel: only Searching + PotentialMatch, never a Succeeded.
        while let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(50), recv.recv()).await
        {
            assert!(
                !matches!(msg, MatchmakingMessage::Succeeded { .. }),
                "a cancelled ticket must never receive a Succeeded frame; got {msg:?}"
            );
        }
    }

    #[tokio::test]
    async fn normal_create_still_queues_searching_then_potential() {
        let registry = MatchRegistry::new(4);
        let config = ArenaConfig {
            public_advertise_host: None,
            advertise_host: "127.0.0.1".into(),
            udp_port: 7777,
            max_concurrent_matches: 4,
            max_queued_players: 64,
            full_grace_secs: 15,
            solo_fallback_secs: 600,
            debug_ghost_user_id: None,
            bot_user_ids: Vec::new(),
            immediate_bot_users: Vec::new(),
            ai_only_users: Vec::new(),
            busy_fallback_secs: 600,
            recent_fallback_secs: 600,
            recent_window_secs: 300,
            bot_delay_min_secs: 0,
            bot_delay_max_secs: 0,
            prefight_cancel_cooldown_secs: 0,
            humans_first_cooldown_secs: 0,
            humans_first_max_wait_secs: 0,
            humans_first_active_cooldown_secs: 0,
            humans_first_active_max_wait_secs: 0,
            active_min_h2h: 0,
            active_window_days: 28,
            reconnect: crate::arena::match_registry::ReconnectPolicy::OFF,
        };
        let (tx, rx) = unbounded_channel::<MatchmakerCommand>();
        tokio::spawn(matchmaker_loop(
            rx,
            config,
            registry.clone(),
            Arc::new(ActiveTickets::default()),
            None,
        ));

        let ticket_id = Uuid::new_v4();
        let (rms, mut recv) = unbounded_channel();
        tx.send(MatchmakerCommand::Enqueue(TicketRequest {
            realm: crate::realm::Realm::Real,
            via_vpn: true,
            expected_udp_ip: None,
            ticket_id,
            user_id: Uuid::new_v4(),
            character_id: None,
            rms: RmsHandle::Direct(rms),
            active: false,
            skill: None,
            fights_ai: true,
            quick_ai: None,
        }))
        .unwrap();

        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), recv.recv()).await,
            Ok(Some(MatchmakingMessage::Searching { ticket_id: id })) if id == ticket_id
        ));
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), recv.recv()).await,
            Ok(Some(MatchmakingMessage::PotentialMatch { ticket_id: id })) if id == ticket_id
        ));
        assert!(matches!(
            tokio::time::timeout(Duration::from_millis(200), recv.recv()).await,
            Err(_)
        ));
        assert_eq!(registry.available_permits(), 4);
    }

    /// A deployment drain pauses ticket resolution, but it must not terminally fail
    /// creates that race the drain. The client does not retry `matches/create` after
    /// a 503/terminal failure, so the ticket has to remain live and resume normally.
    #[tokio::test]
    async fn deployment_drain_holds_create_until_resume() {
        let registry = MatchRegistry::new(4);
        let config = ArenaConfig {
            public_advertise_host: None,
            advertise_host: "127.0.0.1".into(),
            udp_port: 7777,
            max_concurrent_matches: 4,
            max_queued_players: 64,
            full_grace_secs: 15,
            solo_fallback_secs: 1,
            debug_ghost_user_id: None,
            bot_user_ids: Vec::new(),
            immediate_bot_users: Vec::new(),
            ai_only_users: Vec::new(),
            busy_fallback_secs: 230,
            recent_fallback_secs: 30,
            recent_window_secs: 300,
            bot_delay_min_secs: 0,
            bot_delay_max_secs: 0,
            prefight_cancel_cooldown_secs: 0,
            humans_first_cooldown_secs: 0,
            humans_first_max_wait_secs: 0,
            humans_first_active_cooldown_secs: 0,
            humans_first_active_max_wait_secs: 0,
            active_min_h2h: 0,
            active_window_days: 28,
            reconnect: crate::arena::match_registry::ReconnectPolicy::OFF,
        };
        let active_tickets = Arc::new(ActiveTickets::default());
        let (tx, rx) = unbounded_channel::<MatchmakerCommand>();
        tokio::spawn(matchmaker_loop(
            rx,
            config,
            registry.clone(),
            active_tickets,
            None,
        ));

        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        tx.send(MatchmakerCommand::Drain { ack: ack_tx }).unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), ack_rx)
                .await
                .expect("drain acknowledgement timed out")
                .expect("matchmaker dropped drain acknowledgement"),
            0
        );

        let ticket_id = Uuid::new_v4();
        let (rms, mut recv) = unbounded_channel();
        tx.send(MatchmakerCommand::Enqueue(TicketRequest {
            realm: crate::realm::Realm::Real,
            via_vpn: true,
            expected_udp_ip: None,
            ticket_id,
            user_id: Uuid::new_v4(),
            character_id: None,
            rms: RmsHandle::Direct(rms),
            active: false,
            skill: None,
            fights_ai: true,
            quick_ai: None,
        }))
        .unwrap();

        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), recv.recv()).await,
            Ok(Some(MatchmakingMessage::Searching { ticket_id: id })) if id == ticket_id
        ));
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), recv.recv()).await,
            Ok(Some(MatchmakingMessage::PotentialMatch { ticket_id: id })) if id == ticket_id
        ));
        assert!(matches!(
            tokio::time::timeout(Duration::from_millis(300), recv.recv()).await,
            Err(_)
        ));

        let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
        tx.send(MatchmakerCommand::Resume { ack: resume_tx })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), resume_rx)
            .await
            .expect("resume acknowledgement timed out")
            .expect("matchmaker dropped resume acknowledgement");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let mut failed_after_resume = false;
        loop {
            match tokio::time::timeout_at(deadline, recv.recv()).await {
                Ok(Some(MatchmakingMessage::Failed { ticket_id: id })) if id == ticket_id => {
                    failed_after_resume = true;
                    break;
                }
                Ok(Some(msg)) => assert!(
                    !matches!(msg, MatchmakingMessage::Succeeded { .. }),
                    "no-DB test bot is unrenderable, so resume should fail visibly, not allocate"
                ),
                _ => break,
            }
        }
        assert!(
            failed_after_resume,
            "the held ticket was not processed after resume"
        );
        assert_eq!(
            registry.available_permits(),
            4,
            "the rejected empty-bot fallback must not consume capacity"
        );
    }

    #[tokio::test]
    async fn duplicate_create_for_same_user_reuses_the_live_ticket() {
        let registry = MatchRegistry::new(4);
        let config = ArenaConfig {
            public_advertise_host: None,
            advertise_host: "127.0.0.1".into(),
            udp_port: 7777,
            max_concurrent_matches: 4,
            max_queued_players: 64,
            full_grace_secs: 15,
            solo_fallback_secs: 600,
            debug_ghost_user_id: None,
            bot_user_ids: Vec::new(),
            immediate_bot_users: Vec::new(),
            ai_only_users: Vec::new(),
            busy_fallback_secs: 600,
            recent_fallback_secs: 600,
            recent_window_secs: 300,
            bot_delay_min_secs: 0,
            bot_delay_max_secs: 0,
            prefight_cancel_cooldown_secs: 0,
            humans_first_cooldown_secs: 0,
            humans_first_max_wait_secs: 0,
            humans_first_active_cooldown_secs: 0,
            humans_first_active_max_wait_secs: 0,
            active_min_h2h: 0,
            active_window_days: 28,
            reconnect: crate::arena::match_registry::ReconnectPolicy::OFF,
        };
        let active_tickets = Arc::new(ActiveTickets::default());
        let (tx, rx) = unbounded_channel::<MatchmakerCommand>();
        tokio::spawn(matchmaker_loop(
            rx,
            config,
            registry.clone(),
            active_tickets,
            None,
        ));

        let user_id = Uuid::new_v4();
        let first_ticket = Uuid::new_v4();
        let duplicate_ticket = Uuid::new_v4();
        let (rms_a, mut recv_a) = unbounded_channel();
        let (rms_dup, mut recv_dup) = unbounded_channel();
        tx.send(MatchmakerCommand::Enqueue(TicketRequest {
            realm: crate::realm::Realm::Real,
            via_vpn: true,
            expected_udp_ip: None,
            ticket_id: first_ticket,
            user_id,
            character_id: None,
            rms: RmsHandle::Direct(rms_a),
            active: false,
            skill: None,
            fights_ai: true,
            quick_ai: None,
        }))
        .unwrap();
        tx.send(MatchmakerCommand::Enqueue(TicketRequest {
            realm: crate::realm::Realm::Real,
            via_vpn: true,
            expected_udp_ip: None,
            ticket_id: duplicate_ticket,
            user_id,
            character_id: None,
            rms: RmsHandle::Direct(rms_dup),
            active: false,
            skill: None,
            fights_ai: true,
            quick_ai: None,
        }))
        .unwrap();

        for recv in [&mut recv_a, &mut recv_dup] {
            let mut seen = 0;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
            loop {
                match tokio::time::timeout_at(deadline, recv.recv()).await {
                    Ok(Some(MatchmakingMessage::Searching { ticket_id }))
                    | Ok(Some(MatchmakingMessage::PotentialMatch { ticket_id })) => {
                        assert_eq!(
                            ticket_id, first_ticket,
                            "duplicate create must be tied back to the first live ticket"
                        );
                        seen += 1;
                    }
                    Ok(Some(msg)) => panic!("duplicate create produced terminal frame: {msg:?}"),
                    _ => break,
                }
            }
            assert!(
                seen >= 2,
                "each caller should see the live ticket's queued progression"
            );
        }

        tx.send(MatchmakerCommand::Cancel {
            ticket_id: first_ticket,
            user_id,
        })
        .unwrap();
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert_eq!(
            registry.available_permits(),
            4,
            "the duplicate ticket must not remain queued and allocate its own match"
        );
    }

    #[test]
    fn active_ticket_reservation_expires_after_the_match_is_gone() {
        let registry = MatchRegistry::new(4);
        let active = ActiveTickets::default();
        let user_id = Uuid::new_v4();
        let first_ticket = Uuid::new_v4();
        let duplicate_ticket = Uuid::new_v4();
        assert_eq!(
            active.reserve_or_existing(user_id, first_ticket, &registry),
            first_ticket
        );
        assert_eq!(
            active.reserve_or_existing(user_id, duplicate_ticket, &registry),
            first_ticket
        );

        let game_session_id = Uuid::new_v4();
        assert!(registry.allocate_with_bots(
            &["psess-active".to_string()],
            vec![
                crate::arena::combat::loadout::starter(),
                crate::arena::combat::loadout::starter()
            ],
            game_session_id,
            1,
        ));
        active.mark_matched(user_id, first_ticket, game_session_id);
        assert_eq!(
            active.reserve_or_existing(user_id, Uuid::new_v4(), &registry),
            first_ticket
        );

        registry.sweep_expired(Instant::now() + Duration::from_secs(46));
        let next_ticket = Uuid::new_v4();
        assert_eq!(
            active.reserve_or_existing(user_id, next_ticket, &registry),
            next_ticket
        );
    }

    /// #293: the next search, started from the result screen while the finished match
    /// is still walking its post-match states, must get a NEW ticket. Reusing the old
    /// one (whose match is decided) left the client waiting forever after fight one.
    #[test]
    fn a_new_search_after_a_decided_match_gets_a_fresh_ticket() {
        let registry = MatchRegistry::new(4);
        let active = ActiveTickets::default();
        let user_id = Uuid::new_v4();
        let first_ticket = Uuid::new_v4();
        active.reserve_or_existing(user_id, first_ticket, &registry);

        let game_session_id = Uuid::new_v4();
        assert!(registry.allocate_with_bots(
            &["psess-decided".to_string()],
            vec![
                crate::arena::combat::loadout::starter(),
                crate::arena::combat::loadout::starter()
            ],
            game_session_id,
            1,
        ));
        active.mark_matched(user_id, first_ticket, game_session_id);

        // Control: mid-fight, a duplicate create still reuses the live ticket.
        assert_eq!(
            active.reserve_or_existing(user_id, Uuid::new_v4(), &registry),
            first_ticket
        );

        // The deciding blow lands; the match stays registered for its post-match walk.
        registry.decide_for_test(game_session_id, 0);
        assert!(
            registry.has_match(game_session_id),
            "still walking post-match states"
        );

        let next_ticket = Uuid::new_v4();
        assert_eq!(
            active.reserve_or_existing(user_id, next_ticket, &registry),
            next_ticket,
            "a decided match must not pin the player's next search to the old ticket"
        );
    }

    /// A cancel that does NOT match the waiting ticket's (ticket_id, user_id) must
    /// leave the waiting ticket in place — a cancel can only drop its OWN ticket. Here
    /// user A queues, a spurious cancel for a different ticket/user arrives, and A still
    /// reaches the bot fallback. With no DB that fallback is rejected by the
    /// unrenderable-bot guard, so its `Failed` response proves the ticket survived the
    /// unrelated cancel without requiring a deliberately broken match to be allocated.
    #[tokio::test]
    async fn cancel_does_not_drop_a_different_users_ticket() {
        let registry = MatchRegistry::new(4);
        let config = ArenaConfig {
            public_advertise_host: None,
            advertise_host: "127.0.0.1".into(),
            udp_port: 7777,
            max_concurrent_matches: 4,
            max_queued_players: 64,
            full_grace_secs: 15,
            solo_fallback_secs: 1,
            debug_ghost_user_id: None,
            bot_user_ids: Vec::new(),
            immediate_bot_users: Vec::new(),
            ai_only_users: Vec::new(),
            busy_fallback_secs: 230,
            recent_fallback_secs: 30,
            recent_window_secs: 300,
            bot_delay_min_secs: 0,
            bot_delay_max_secs: 0,
            prefight_cancel_cooldown_secs: 0,
            humans_first_cooldown_secs: 0,
            humans_first_max_wait_secs: 0,
            humans_first_active_cooldown_secs: 0,
            humans_first_active_max_wait_secs: 0,
            active_min_h2h: 0,
            active_window_days: 28,
            reconnect: crate::arena::match_registry::ReconnectPolicy::OFF,
        };
        let (tx, rx) = unbounded_channel::<MatchmakerCommand>();
        tokio::spawn(matchmaker_loop(
            rx,
            config,
            registry.clone(),
            Arc::new(ActiveTickets::default()),
            None,
        ));

        let tid = Uuid::new_v4();
        let uid = Uuid::new_v4();
        let (rms, mut recv) = unbounded_channel();
        tx.send(MatchmakerCommand::Enqueue(TicketRequest {
            realm: crate::realm::Realm::Real,
            via_vpn: true,
            expected_udp_ip: None,
            ticket_id: tid,
            user_id: uid,
            character_id: None,
            rms: RmsHandle::Direct(rms),
            active: false,
            skill: None,
            fights_ai: true,
            quick_ai: None,
        }))
        .unwrap();

        tokio::time::sleep(Duration::from_millis(100)).await;
        // A cancel for someone else's ticket must not touch A's waiting ticket.
        tx.send(MatchmakerCommand::Cancel {
            ticket_id: Uuid::new_v4(),
            user_id: Uuid::new_v4(),
        })
        .unwrap();

        // Past the fallback timer: A still reaches resolution. With no DB the bot is
        // empty, so the safety guard sends Failed. If the unrelated cancel had removed
        // A, there would be no terminal response at all.
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let mut failed = false;
        while let Ok(msg) = recv.try_recv() {
            if matches!(msg, MatchmakingMessage::Failed { ticket_id } if ticket_id == tid) {
                failed = true;
            }
        }
        assert!(
            failed,
            "a spurious cancel dequeued another user's ticket before bot fallback"
        );
        assert_eq!(
            registry.available_permits(),
            4,
            "the rejected empty-bot fallback must not consume capacity"
        );
    }

    /// A missing/empty bot must fail before registry allocation. This is the
    /// production "Opponent Found: Setting Up" regression: the client received a
    /// `starter()` opponent with no UUID/profile, zoomed out, and could neither play
    /// nor quit. `resolve` must send Failed instead of Succeeded and return capacity.
    #[tokio::test]
    async fn empty_bot_gets_failed_instead_of_an_unrenderable_match() {
        let registry = MatchRegistry::new(4);
        let config = ArenaConfig {
            public_advertise_host: None,
            advertise_host: "127.0.0.1".into(),
            udp_port: 7777,
            max_concurrent_matches: 4,
            max_queued_players: 64,
            full_grace_secs: 15,
            solo_fallback_secs: 1,
            debug_ghost_user_id: None,
            bot_user_ids: Vec::new(),
            immediate_bot_users: Vec::new(),
            ai_only_users: Vec::new(),
            busy_fallback_secs: 230,
            recent_fallback_secs: 30,
            recent_window_secs: 300,
            bot_delay_min_secs: 0,
            bot_delay_max_secs: 0,
            prefight_cancel_cooldown_secs: 0,
            humans_first_cooldown_secs: 0,
            humans_first_max_wait_secs: 0,
            humans_first_active_cooldown_secs: 0,
            humans_first_active_max_wait_secs: 0,
            active_min_h2h: 0,
            active_window_days: 28,
            reconnect: crate::arena::match_registry::ReconnectPolicy::OFF,
        };
        let ticket_id = Uuid::new_v4();
        let (rms, mut recv) = unbounded_channel();
        let tickets = vec![TicketRequest {
            realm: crate::realm::Realm::Real,
            via_vpn: true,
            expected_udp_ip: None,
            ticket_id,
            user_id: Uuid::new_v4(),
            character_id: None,
            rms: RmsHandle::Direct(rms),
            active: false,
            skill: None,
            fights_ai: true,
            quick_ai: None,
        }];

        // No DB makes both load calls return starter(); the bot guard is what turns
        // that degraded data into a visible matchmaking failure.
        resolve(&registry, &config, &None, &tickets, 1).await;

        let got = tokio::time::timeout(Duration::from_millis(200), recv.recv())
            .await
            .expect("resolve sends a result immediately");
        assert!(
            matches!(got, Some(MatchmakingMessage::Failed { ticket_id: id }) if id == ticket_id),
            "an empty bot must produce MatchmakingFailed, got {got:?}"
        );
        assert_eq!(
            registry.available_permits(),
            4,
            "an unrenderable bot match must not consume capacity"
        );
    }

    /// The bot guard checks both pieces the client needs: UUID for avatar binding and
    /// op54 PROFILE for appearance. Human loadouts are outside its slice.
    #[test]
    fn bot_renderability_guard_requires_uuid_and_profile() {
        use crate::arena::combat::loadout::starter;
        let bot = |uuid: &str, profile: &str| {
            let mut loadout = starter();
            loadout.display_name = "Yaskrava (AI)".to_string();
            loadout.character_uuid = uuid.to_string();
            loadout.profile_character_json = profile.to_string();
            loadout
        };
        let human = starter();
        let uuid = "1131a037-716c-49cc-b165-32d8ddc14f49";

        assert!(
            check_bot_loadouts_renderable(
                &[human.clone(), bot(uuid, r#"{"name":"Yaskrava (AI)"}"#)],
                1,
            )
            .is_ok()
        );

        let err = check_bot_loadouts_renderable(&[human.clone(), bot("", "{}")], 1)
            .expect_err("an empty bot UUID must be rejected");
        assert!(err.contains("EMPTY character_uuid"), "wrong reason: {err}");

        let err = check_bot_loadouts_renderable(&[human, bot(uuid, "")], 1)
            .expect_err("an empty bot profile must be rejected");
        assert!(
            err.contains("EMPTY profile_character_json"),
            "wrong reason: {err}"
        );
    }

    /// The DEBUG-ghost self-match guard: a ghost that resolves to the SAME
    /// character UUID as the lone human is rejected (the opponent actor would never
    /// instantiate on the client → permanent "Connecting"); a DIFFERENT character is
    /// accepted; and an empty UUID (starter loadout) is never treated as a self-match.
    #[test]
    fn ghost_self_match_is_detected() {
        let human = "3ef856f9-a624-400a-81f4-0bb3f7238b34"; // WolfWalker (the emu's char)
        // Same character (the 2026-06-19 self-match bug: ghost == bound human char).
        assert!(is_self_match(human, human), "same char UUID ⇒ self-match");
        // A distinct opponent (e.g. Taheen) is fine.
        assert!(
            !is_self_match(human, "e0939d05-fc71-5f5e-a79d-fd1cb465efcb"),
            "different char UUID ⇒ not a self-match"
        );
        // An empty ghost UUID (starter loadout / no character) is never a self-match,
        // even against an empty human UUID — don't reject the legitimate bot fallback.
        assert!(
            !is_self_match(human, ""),
            "empty ghost UUID ⇒ not a self-match"
        );
        assert!(!is_self_match("", ""), "two empty UUIDs ⇒ not a self-match");
    }

    /// The PAIRED-match appearance guard (docs/arena-appearance-bug-spec.md): two
    /// real fighters must have DISTINCT, non-empty `character_uuid`s, or the client's
    /// avatar→PvpPlayer binding collapses both avatars onto the local player (the
    /// appearance-swap bug; names stay correct). `check_paired_uuids_distinct` accepts
    /// distinct non-empty UUIDs and rejects (a) two equal UUIDs and (b) any empty UUID.
    #[test]
    fn paired_uuid_distinctness_guard() {
        use crate::arena::combat::loadout::starter;
        let with_uuid = |uuid: &str, name: &str| {
            let mut l = starter();
            l.character_uuid = uuid.to_string();
            l.display_name = name.to_string();
            l
        };

        // Distinct, non-empty UUIDs → OK (the WolfWalker-vs-Blank happy path).
        let ok = vec![
            with_uuid("38c987fd-c42b-4ea6-b869-c8d4c03055f9", "Flappety"),
            with_uuid("1131a037-716c-49cc-b165-32d8ddc14f49", "Blank"),
        ];
        assert!(
            check_paired_uuids_distinct(&ok).is_ok(),
            "distinct non-empty UUIDs must pass"
        );

        // Two equal non-empty UUIDs → rejected (both peers resolved to the same row →
        // appearance collapse). This is the WolfWalker-vs-Flappety reported symptom.
        let same = vec![
            with_uuid("38c987fd-c42b-4ea6-b869-c8d4c03055f9", "WolfWalker"),
            with_uuid("38c987fd-c42b-4ea6-b869-c8d4c03055f9", "Flappety"),
        ];
        let err = check_paired_uuids_distinct(&same).expect_err("shared UUID must be rejected");
        assert!(
            err.contains("share character_uuid"),
            "rejection names the shared-UUID collapse: {err}"
        );

        // An empty UUID (a starter() fallback on a slow load_loadout) → rejected: its
        // avatar propId4 would be "" → can't bind a distinct opponent, drops the profile.
        let empty = vec![
            with_uuid("38c987fd-c42b-4ea6-b869-c8d4c03055f9", "Flappety"),
            with_uuid("", "DegradedToStarter"),
        ];
        let err = check_paired_uuids_distinct(&empty).expect_err("empty UUID must be rejected");
        assert!(
            err.contains("EMPTY character_uuid"),
            "rejection names the empty-UUID collapse: {err}"
        );
    }

    /// The symmetric half of the guard: distinct `character_uuid`s are necessary but
    /// NOT sufficient. The op54 PROFILE is the blob the client dresses the avatar
    /// from, and a bare `loadout::starter()` fallback carries an EMPTY one — which
    /// the round-start profile relay skips, so the opponent's body keeps the local character's
    /// appearance even though every UUID was distinct.
    #[test]
    fn paired_profile_presence_guard() {
        use crate::arena::combat::loadout::starter;
        let fighter = |uuid: &str, name: &str, profile: &str| {
            let mut l = starter();
            l.character_uuid = uuid.to_string();
            l.display_name = name.to_string();
            l.profile_character_json = profile.to_string();
            l
        };
        const U1: &str = "38c987fd-c42b-4ea6-b869-c8d4c03055f9";
        const U2: &str = "1131a037-716c-49cc-b165-32d8ddc14f49";

        // Distinct UUIDs AND distinct non-empty profiles → OK.
        let ok = vec![
            fighter(U1, "Flappety", r#"{"id":"38c987fd","name":"Flappety"}"#),
            fighter(U2, "Blank", r#"{"id":"1131a037","name":"Blank"}"#),
        ];
        assert!(check_paired_profiles_present_and_distinct(&ok).is_ok());

        // Distinct UUIDs but one profile EMPTY (a degraded starter() fallback) →
        // rejected: this passes the UUID guard yet still collapses appearance.
        let degraded = vec![
            fighter(U1, "Flappety", r#"{"id":"38c987fd","name":"Flappety"}"#),
            fighter(U2, "DegradedToStarter", ""),
        ];
        assert!(
            check_paired_uuids_distinct(&degraded).is_ok(),
            "the UUID guard alone does NOT catch this — that is the point of the second guard"
        );
        let err = check_paired_profiles_present_and_distinct(&degraded)
            .expect_err("an empty profile must be rejected");
        assert!(
            err.contains("EMPTY profile_character_json"),
            "rejection names the empty-profile collapse: {err}"
        );

        // Two identical profiles → both clients dress both avatars from one blob.
        let shared = vec![
            fighter(U1, "Flappety", r#"{"id":"38c987fd","name":"Flappety"}"#),
            fighter(U2, "WolfWalker", r#"{"id":"38c987fd","name":"Flappety"}"#),
        ];
        let err = check_paired_profiles_present_and_distinct(&shared)
            .expect_err("an identical profile must be rejected");
        assert!(
            err.contains("IDENTICAL profile_character_json"),
            "rejection names the shared-profile collapse: {err}"
        );
    }

    /// The op54 round-start PROFILE character JSON must be schema-identical to
    /// retail: for a character WITH a `challenge_season` and a non-empty `data`
    /// (customization + dialog + new-flags), the built JSON must have NO
    /// top-level `challengeSeason` key, and its `data` must contain ONLY
    /// `customization` (no `dialog`, no `new-flags`) — with the customization
    /// (the avatar appearance / CharacterUID) preserved verbatim. Capture-proven
    /// by the field-diff of session 506.
    #[test]
    fn profile_character_json_matches_retail_schema() {
        use blades_lib::user_data::{
            CharacterChallengeSeason, CompleteCharacter, CompleteCharacterData,
        };
        use serde_json::json;

        // A leveled character WITH a (non-default) challenge_season + the
        // `completed_quests` / `global_shop_offers` fields populated — exactly the
        // top-level keys our profile used to over-emit but retail's profile never
        // carries (capture-proven: 0/830 retail op54 profile frames have them).
        let mut character = CompleteCharacter::default();
        character.name = "Opponent".into();
        character.level = 86;
        character.completed_quests =
            json!({ "q1": { "completed": true }, "q2": { "completed": true } });
        character.global_shop_offers = json!([{ "offerId": "x", "price": 100 }]);
        character.challenge_season = CharacterChallengeSeason {
            current_season_id: Some(Uuid::new_v4()),
            rank: 7,
            rank_rewarded: 3,
            points: 1234,
            season_year: 2026,
            premium: true,
        };

        // A non-empty `data`: customization (with a CharacterUID) + dialog +
        // new-flags — exactly the keys our profile used to over-emit.
        let customization = json!({
            "CharacterUID": "11111111-2222-3333-4444-555555555555",
            "appearance": { "hair": 3, "skinTone": 7 }
        });
        let data = CompleteCharacterData {
            customization: customization.clone(),
            new_flags: json!({ "seenTutorial": true }),
            dialog: json!({ "npc_a": { "stage": 4 } }),
        };

        let id = Uuid::new_v4();
        let out = build_profile_character_json(&data, id, &character);
        let v: serde_json::Value =
            serde_json::from_str(&out).expect("profile character JSON must parse");
        let obj = v.as_object().expect("profile is a JSON object");

        // No top-level profile-only keys (capture-proven from reassembled s486/s506).
        // The arena timestamp remains inside each pvpSeasonHistory entry, where retail
        // sends it; it is absent at the character-profile top level.
        for forbidden in [
            "challengeSeason",
            "completedQuests",
            "globalShopOffers",
            "highestLevelArenaReachedTimeSecs",
        ] {
            assert!(
                !obj.contains_key(forbidden),
                "{forbidden} must be trimmed from the op54 profile; got keys: {:?}",
                obj.keys().collect::<Vec<_>>()
            );
        }

        // `data` is customization-ONLY.
        let data_obj = obj
            .get("data")
            .and_then(|d| d.as_object())
            .expect("`data` must be a JSON object");
        let data_keys: Vec<&String> = data_obj.keys().collect();
        assert_eq!(
            data_keys,
            vec![&"customization".to_string()],
            "`data` must contain ONLY `customization`; got {:?}",
            data_keys
        );
        assert!(!data_obj.contains_key("dialog"), "`dialog` must be dropped");
        assert!(
            !data_obj.contains_key("new-flags"),
            "`new-flags` must be dropped"
        );

        // customization (avatar appearance / CharacterUID) preserved VERBATIM.
        assert_eq!(
            data_obj.get("customization"),
            Some(&customization),
            "customization must be preserved verbatim"
        );

        // Sanity: the rest of the profile still serialized (id + a real field).
        assert_eq!(
            obj.get("id").and_then(|i| i.as_str()),
            Some(id.to_string().as_str())
        );
        assert_eq!(obj.get("name").and_then(|n| n.as_str()), Some("Opponent"));
    }

    /// Report #163 produced the same asymmetric human-match failure twice: the peer
    /// sent a 40,788-byte opponent profile completed setup but never entered combat;
    /// its opponent received 27,680 bytes and fought. Retail's largest reassembled
    /// op54 PROFILE is 39,532 bytes. Bound only the transient opponent projection by
    /// removing oldest archived seasons; keep current combat/loadout/appearance data.
    #[test]
    fn oversized_profile_drops_only_oldest_history_until_it_fits_retail() {
        use blades_lib::user_data::{CompleteCharacter, CompleteCharacterData};
        use serde_json::{Map, json};

        let mut history = Map::new();
        let mut season_ids = Vec::new();
        for n in 1..=72u128 {
            let season_id = Uuid::from_u128(n).to_string();
            season_ids.push(season_id.clone());
            history.insert(
                season_id,
                json!({
                    "highestArenaReached": 6,
                    "highestLevelArenaReached": 15,
                    "highestLevelArenaReachedTimeSecs": 1_700_000_000i64 + n as i64,
                    "matchmakingPvpTrophies": 2500,
                    "numberPvpMatchPlayed": 219,
                    "pvpChestMeter": 2,
                    "pvpExceptionEasierMatchRemaining": 0,
                    "pvpExceptionHarderMatchRemaining": 0,
                    "pvpTrophies": 2500,
                    "pvpWinningStreak": 2,
                    "trophyCountModifier": -40
                }),
            );
        }

        let mut character = CompleteCharacter::default();
        character.name = "Sheogorath-sized".into();
        character.abilities = json!({ "payload": "a".repeat(1_600) });
        character.equipped_abilities = json!({ "payload": "e".repeat(260) });
        character.loadout_profiles = json!([{ "payload": "l".repeat(7_300) }]);
        character.pvp_season_history = serde_json::Value::Object(history);
        let data = CompleteCharacterData {
            customization: json!({ "payload": "c".repeat(6_300) }),
            ..Default::default()
        };
        let equipped = json!({ "equippedItems": { "payload": "g".repeat(3_250) } }).to_string();
        let id = Uuid::new_v4();
        let full = build_profile_character_json(&data, id, &character);
        assert!(
            profile_frame_len(&full, &equipped) > RETAIL_MAX_OP54_PROFILE_BYTES,
            "fixture must reproduce the oversized op54 class"
        );

        let fitted = fit_profile_to_retail_transport_envelope(full, &equipped, id);
        assert!(
            profile_frame_len(&fitted, &equipped) <= RETAIL_MAX_OP54_PROFILE_BYTES,
            "op54 must fit the largest capture-proven retail envelope"
        );
        let value: serde_json::Value = serde_json::from_str(&fitted).unwrap();
        let remaining = value["pvpSeasonHistory"].as_object().unwrap();
        assert!(
            remaining.len() < 72,
            "at least one archived season must be omitted"
        );
        assert!(
            !remaining.contains_key(&season_ids[0]),
            "the oldest archived season is omitted first"
        );
        assert!(
            remaining.contains_key(&season_ids[71]),
            "the newest archived season must survive"
        );
        assert_eq!(
            value["loadoutProfiles"], character.loadout_profiles,
            "live loadout data is not a transport-budget casualty"
        );
        assert_eq!(
            value["data"]["customization"], data.customization,
            "appearance data is not a transport-budget casualty"
        );
    }

    /// Ordinary profiles are byte-stable: the envelope is an oversized-profile
    /// repair, not a general rewrite of every opponent payload.
    #[test]
    fn profile_inside_retail_envelope_is_unchanged() {
        use blades_lib::user_data::{CompleteCharacter, CompleteCharacterData};

        let id = Uuid::new_v4();
        let profile = build_profile_character_json(
            &CompleteCharacterData::default(),
            id,
            &CompleteCharacter::default(),
        );
        let equipped = r#"{"equippedItems":{}}"#;
        assert!(profile_frame_len(&profile, equipped) < RETAIL_MAX_OP54_PROFILE_BYTES);
        assert_eq!(
            fit_profile_to_retail_transport_envelope(profile.clone(), equipped, id),
            profile
        );
    }
}

/// The AI marker has one definition, and both halves of it agree.
#[cfg(test)]
mod bot_marker_is_one_definition {
    use super::*;

    fn loadout_named(name: &str) -> crate::arena::combat::Loadout {
        let mut lo = crate::arena::combat::loadout::starter();
        lo.display_name = name.to_string();
        lo
    }

    /// Marking a loadout as a bot must make `is_bot_loadout` say so. These are
    /// the writer and the reader of the same convention, in the same file, and
    /// a literal suffix in either would let them drift — which is how the cup
    /// policy would silently stop applying.
    #[test]
    fn the_bot_marker_round_trips() {
        for name in ["Meryl Andra", "Aurora", ""] {
            let mut lo = loadout_named(name);
            assert!(!is_bot_loadout(&lo) || name.is_empty());
            mark_loadout_as_bot(&mut lo);
            assert!(
                is_bot_loadout(&lo),
                "marked as a bot but not read back as one: {:?}",
                lo.display_name
            );
        }
    }

    /// A real player is not a bot, including one whose name merely contains the
    /// suffix text somewhere other than the end.
    #[test]
    fn a_player_is_not_a_bot() {
        assert!(!is_bot_loadout(&loadout_named("Flappety")));
        assert!(!is_bot_loadout(&loadout_named("Fighter (AI) of the Keep")));
    }

    /// Marking twice must not double the suffix — the name is player-visible.
    #[test]
    fn marking_twice_does_not_double_the_suffix() {
        let mut lo = loadout_named("Aurora");
        mark_loadout_as_bot(&mut lo);
        mark_loadout_as_bot(&mut lo);
        assert_eq!(lo.display_name, format!("Aurora{BOT_NAME_SUFFIX}"));
    }
}

/// A bot is a COPY, never the character somebody is playing.
///
/// Owner's rule, 2026-09-23: "Any character can be used as an AI, but it should
/// be a copy, not the character playing. The AI should always have (AI) added
/// to its name."
#[cfg(test)]
mod a_bot_is_a_copy {
    /// THE SEAM. The busy filter sits inside a selection function that needs a
    /// database and a registry to drive, and deleting it compiles cleanly —
    /// bots simply start being drawn from people who are mid-fight again. So
    /// the call site is pinned in source.
    #[test]
    fn bot_selection_excludes_characters_in_a_live_match() {
        let src = include_str!("matchmaker.rs");
        let pick = src
            .split("async fn pick_bot_loadout(")
            .nth(1)
            .expect("the picker exists");
        let body = &pick[..pick.find("\nasync fn ").unwrap_or(pick.len())];
        // Filtered BEFORE the draw, not after: a busy character must not win the
        // bracket and then be discarded, leaving a worse fight than the pool
        // could have given.
        let retain = body
            .find("rows.retain(|r| !busy.contains(")
            .expect("the primary pool is filtered");
        let draw = body
            .find("pick_bot_index_avoiding(&candidates")
            .expect("the draw happens");
        assert!(retain < draw, "the filter must run BEFORE the draw");
        assert!(
            body.contains("wide_rows.retain(|r| !busy.contains("),
            "the widened fallback pool must be filtered too — it is the path that \
             reaches outside the roster, so it is the one most likely to reach a \
             character who is playing"
        );
    }

    /// Tracker #577: the roster held original rows their owners play daily. A row
    /// owned by a user with a live session is that user's own character, not a
    /// copy, so both pools drop it before the draw.
    #[test]
    fn bot_selection_excludes_rows_of_logged_in_users() {
        let src = include_str!("matchmaker.rs");
        let pick = src
            .split("async fn pick_bot_loadout(")
            .nth(1)
            .expect("the picker exists");
        let body = &pick[..pick.find("\nasync fn ").unwrap_or(pick.len())];
        let primary = body
            .find("drop_rows_of_logged_in_users(&mut rows, &logged_in)")
            .expect("the primary pool drops logged-in owners");
        let draw = body
            .find("pick_bot_index_avoiding(&candidates")
            .expect("the draw happens");
        assert!(primary < draw, "the filter must run BEFORE the draw");
        assert!(
            body.contains("drop_rows_of_logged_in_users(&mut wide_rows, &logged_in)"),
            "the widened pool must drop logged-in owners too"
        );
    }

    /// And the registry is what supplies it — an empty set would disable the
    /// rule silently.
    #[test]
    fn the_live_match_set_comes_from_the_registry() {
        let src = include_str!("matchmaker.rs");
        assert!(
            src.contains("&registry.characters_in_live_matches()"),
            "production must pass the real live-match set, not an empty one"
        );
    }

    /// The other half of the owner's rule: the name always carries the suffix.
    #[test]
    fn every_bot_is_marked_before_it_leaves_the_loader() {
        let src = include_str!("matchmaker.rs");
        let loader = src
            .split("async fn load_bot_loadout(")
            .nth(1)
            .expect("the loader exists");
        let body = &loader[..loader.find("\nasync fn ").unwrap_or(loader.len())];
        assert!(body.contains("mark_loadout_as_bot(&mut lo)"));
    }
}

/// #375 — "Played Shoyr a few times. Then stuck on connecting."
///
/// Five paired matches on prod (2026-10-01..11) never got their second player. In
/// every one the missing player was the ticket that had been WAITING in the queue,
/// never the one whose arrival made the pair; in three of them that player's rms
/// socket had closed 5–11 s before the pairing, so its `MatchmakingSucceeded` went
/// into a socket nobody read.
#[cfg(test)]
mod no_show_375 {
    use super::*;
    use crate::arena::match_registry::CONNECT_DEADLINE;
    use std::time::Duration as StdDuration;

    fn session() -> Arc<Session> {
        Arc::new(Session::new(
            Uuid::new_v4(),
            Uuid::new_v4(),
            StdDuration::from_secs(3600),
        ))
    }

    /// A session whose rms socket has just closed — the client is reconnecting.
    async fn between_sockets() -> Arc<Session> {
        let s = session();
        let (tx, _rx) = unbounded_channel();
        s.set_matchmaking_ws(tx.clone()).await;
        assert!(s.clear_matchmaking_ws_if_owner(&tx).await);
        s
    }

    fn succeeded(ticket_id: Uuid, game_session_id: Uuid, psid: &str) -> MatchmakingMessage {
        MatchmakingMessage::Succeeded {
            ticket_id,
            player_session_id: psid.to_string(),
            game_session_id,
            address: "203.0.113.7".into(),
            port: 7777,
        }
    }

    /// A player between rms sockets is still on the search screen; only one that has
    /// stayed away past the grace has left.
    #[tokio::test]
    async fn a_client_between_rms_sockets_is_not_gone() {
        let s = between_sockets().await;
        let handle = RmsHandle::Session(s.clone());
        assert!(
            !handle.is_gone().await,
            "a socket that closed a moment ago is a reconnect, not a departure"
        );

        s.rms_feed.lock().unwrap().lost_at =
            Some(Instant::now() - RMS_RECONNECT_GRACE - StdDuration::from_secs(1));
        assert!(handle.is_gone().await, "away past the grace: really gone");

        let (tx, _rx) = unbounded_channel();
        s.set_matchmaking_ws(tx).await;
        assert!(!handle.is_gone().await, "a fresh socket brings it back");

        assert!(
            RmsHandle::Session(session()).is_gone().await,
            "a client that never opened a socket cannot be reached"
        );
    }

    /// The actor end of it: a waiting player who is merely reconnecting its socket is
    /// still paired with the next arrival, not discarded as stale. (DB-less, so the
    /// pair is then refused by the appearance guard and both get `Failed` — which is
    /// how the test sees that they were paired at all; discarded, B would wait out
    /// its 15 s solo fallback instead.)
    #[tokio::test]
    async fn a_waiting_player_mid_reconnect_is_still_paired() {
        let registry = MatchRegistry::new(4);
        let config = ArenaConfig {
            public_advertise_host: None,
            advertise_host: "127.0.0.1".into(),
            udp_port: 7777,
            max_concurrent_matches: 4,
            max_queued_players: 64,
            full_grace_secs: 15,
            solo_fallback_secs: 15,
            debug_ghost_user_id: None,
            bot_user_ids: Vec::new(),
            immediate_bot_users: Vec::new(),
            ai_only_users: Vec::new(),
            busy_fallback_secs: 230,
            recent_fallback_secs: 30,
            recent_window_secs: 300,
            bot_delay_min_secs: 0,
            bot_delay_max_secs: 0,
            prefight_cancel_cooldown_secs: 0,
            humans_first_cooldown_secs: 0,
            humans_first_max_wait_secs: 0,
            humans_first_active_cooldown_secs: 0,
            humans_first_active_max_wait_secs: 0,
            active_min_h2h: 0,
            active_window_days: 28,
            reconnect: crate::arena::match_registry::ReconnectPolicy::OFF,
        };
        let (tx, rx) = unbounded_channel::<MatchmakerCommand>();
        tokio::spawn(matchmaker_loop(
            rx,
            config,
            registry.clone(),
            Arc::new(ActiveTickets::default()),
            None,
        ));

        let a = between_sockets().await;
        tx.send(MatchmakerCommand::Enqueue(TicketRequest {
            realm: crate::realm::Realm::Real,
            via_vpn: false,
            expected_udp_ip: None,
            ticket_id: Uuid::new_v4(),
            user_id: a.user_id,
            character_id: None,
            rms: RmsHandle::Session(a),
            active: false,
            skill: None,
            fights_ai: true,
            quick_ai: None,
        }))
        .unwrap();
        tokio::time::sleep(StdDuration::from_millis(150)).await;

        let (rms_b, mut recv_b) = unbounded_channel();
        let ticket_b = Uuid::new_v4();
        tx.send(MatchmakerCommand::Enqueue(TicketRequest {
            realm: crate::realm::Realm::Real,
            via_vpn: false,
            expected_udp_ip: None,
            ticket_id: ticket_b,
            user_id: Uuid::new_v4(),
            character_id: None,
            rms: RmsHandle::Direct(rms_b),
            active: false,
            skill: None,
            fights_ai: true,
            quick_ai: None,
        }))
        .unwrap();

        let deadline = tokio::time::Instant::now() + StdDuration::from_secs(2);
        let mut paired = false;
        while let Ok(Some(msg)) = tokio::time::timeout_at(deadline, recv_b.recv()).await {
            if matches!(msg, MatchmakingMessage::Failed { ticket_id } if ticket_id == ticket_b) {
                paired = true;
                break;
            }
        }
        assert!(
            paired,
            "B must be paired with the reconnecting A, not left alone in the queue"
        );
    }

    /// What the rms handler does when a socket opens.
    async fn open_socket(
        s: &Session,
        registry: &MatchRegistry,
        now: Instant,
    ) -> (
        UnboundedSender<MatchmakingMessage>,
        tokio::sync::mpsc::UnboundedReceiver<MatchmakingMessage>,
        bool,
    ) {
        let (tx, rx) = unbounded_channel();
        let replayed = s
            .replay_pending_match(Some(tx.clone()), |p| match_still_wants(p, registry, now))
            .await;
        (tx, rx, replayed)
    }

    fn two_slot_match(registry: &MatchRegistry) -> Uuid {
        let gsid = Uuid::new_v4();
        assert!(registry.allocate(
            &["psess-flappety".to_string(), "psess-eugene".to_string()],
            Vec::new(),
            gsid
        ));
        gsid
    }

    /// A `Succeeded` sent while the client had no socket is remembered and handed to
    /// the next socket, for as long as the match is still waiting for this player.
    #[tokio::test]
    async fn a_succeeded_sent_between_sockets_reaches_the_next_socket() {
        let registry = MatchRegistry::new(4);
        let gsid = two_slot_match(&registry);
        let eugene = between_sockets().await;
        let ticket = Uuid::new_v4();
        let handle = RmsHandle::Session(eugene.clone());

        // What `resolve` does for every ticket.
        assert!(
            handle
                .send_succeeded(succeeded(ticket, gsid, "psess-eugene"))
                .await
                .is_err(),
            "no socket: the live send is lost"
        );

        // The client reconnects.
        let (_tx, mut rx, replayed) = open_socket(&eugene, &registry, Instant::now()).await;
        assert!(replayed, "the match is still waiting for Eugene: replay it");
        assert!(matches!(
            rx.try_recv(),
            Ok(MatchmakingMessage::Succeeded { ticket_id, game_session_id, .. })
                if ticket_id == ticket && game_session_id == gsid
        ));

        // Once Eugene has connected there is nothing left to replay.
        let peer: std::net::SocketAddr = "174.196.197.55:2997".parse().unwrap();
        assert!(registry.admit(peer, "psess-eugene", &[9u8; 32]).is_some());
        let (_tx, _rx, replayed) = open_socket(&eugene, &registry, Instant::now()).await;
        assert!(!replayed);
        assert!(
            eugene.pending_match().is_none(),
            "a spent replay is forgotten"
        );
    }

    /// Review follow-up 1: a socket never gets the same `Succeeded` twice — not the
    /// socket `resolve` already wrote it to, and not one that already had the replay.
    #[tokio::test]
    async fn a_socket_never_gets_the_same_succeeded_twice() {
        let registry = MatchRegistry::new(4);
        let gsid = two_slot_match(&registry);
        let s = session();
        let (live, mut rx) = unbounded_channel();
        s.set_matchmaking_ws(live).await;
        let ticket = Uuid::new_v4();
        assert!(
            RmsHandle::Session(s.clone())
                .send_succeeded(succeeded(ticket, gsid, "psess-eugene"))
                .await
                .is_ok()
        );
        assert!(rx.try_recv().is_ok(), "delivered live");

        // The plain replay (what a socket opening does) never re-sends onto the socket
        // that already had the frame; only a repeated create forces that.
        let now = Instant::now();
        assert!(
            !s.replay_pending_match(None, |p| p.ticket_id == ticket
                && match_still_wants(p, &registry, now))
                .await
        );
        assert!(
            rx.try_recv().is_err(),
            "no second copy on the socket that had it"
        );

        // A new socket gets it once, and only once.
        let (new_tx, mut new_rx, replayed) = open_socket(&s, &registry, now).await;
        assert!(replayed);
        assert!(new_rx.try_recv().is_ok());
        assert!(
            !s.replay_pending_match(None, |p| match_still_wants(p, &registry, now))
                .await
        );
        assert!(new_rx.try_recv().is_err());
        drop(new_tx);
    }

    /// What `create_match` does for a repeated create on a live ticket.
    async fn repeated_create(
        s: &Session,
        registry: &MatchRegistry,
        ticket: Uuid,
        now: Instant,
    ) -> bool {
        s.resend_pending_match(|p| p.ticket_id == ticket && match_still_wants(p, registry, now))
            .await
    }

    /// A live socket that has already been sent `Succeeded` for `ticket`.
    async fn matched_on_live_socket(
        registry: &MatchRegistry,
    ) -> (
        Arc<Session>,
        Uuid,
        Uuid,
        tokio::sync::mpsc::UnboundedReceiver<MatchmakingMessage>,
    ) {
        let gsid = two_slot_match(registry);
        let s = session();
        let (live, mut rx) = unbounded_channel();
        s.set_matchmaking_ws(live).await;
        let ticket = Uuid::new_v4();
        assert!(
            RmsHandle::Session(s.clone())
                .send_succeeded(succeeded(ticket, gsid, "psess-eugene"))
                .await
                .is_ok()
        );
        assert!(rx.try_recv().is_ok(), "delivered live");
        (s, ticket, gsid, rx)
    }

    /// Board item 38: a client that re-creates on the SAME socket never acted on the
    /// `Succeeded` it was sent there. The repeat gets it again, so it dials instead of
    /// sitting on a bare QUEUED until the 30 s deadline.
    #[tokio::test]
    async fn a_repeated_create_on_the_same_socket_resends_succeeded() {
        let registry = MatchRegistry::new(4);
        let (s, ticket, gsid, mut rx) = matched_on_live_socket(&registry).await;
        let now = Instant::now();
        assert!(repeated_create(&s, &registry, ticket, now).await);
        assert!(matches!(
            rx.try_recv(),
            Ok(MatchmakingMessage::Succeeded { ticket_id, game_session_id, .. })
                if ticket_id == ticket && game_session_id == gsid
        ));
        // Every repeat asks again, and is answered again while the match waits.
        assert!(repeated_create(&s, &registry, ticket, now).await);
        assert!(rx.try_recv().is_ok());
        // A repeat for some other ticket gets nothing.
        assert!(!repeated_create(&s, &registry, Uuid::new_v4(), now).await);
        assert!(rx.try_recv().is_err());
    }

    /// Once this player has connected, the match no longer waits for them: nothing.
    #[tokio::test]
    async fn a_repeated_create_after_the_match_is_claimed_sends_nothing() {
        let registry = MatchRegistry::new(4);
        let (s, ticket, _gsid, mut rx) = matched_on_live_socket(&registry).await;
        let peer: std::net::SocketAddr = "174.196.197.55:2997".parse().unwrap();
        assert!(registry.admit(peer, "psess-eugene", &[9u8; 32]).is_some());
        assert!(!repeated_create(&s, &registry, ticket, Instant::now()).await);
        assert!(rx.try_recv().is_err());
        assert!(s.pending_match().is_none(), "a spent match is forgotten");
    }

    /// A match the sweep has reclaimed is gone: nothing.
    #[tokio::test]
    async fn a_repeated_create_after_the_match_is_reclaimed_sends_nothing() {
        let registry = MatchRegistry::new(4);
        let (s, ticket, _gsid, mut rx) = matched_on_live_socket(&registry).await;
        let later = Instant::now()
            + crate::arena::match_registry::CONNECT_DEADLINE
            + StdDuration::from_secs(1);
        let _ = registry.sweep_expired(later);
        assert!(!repeated_create(&s, &registry, ticket, Instant::now()).await);
        assert!(rx.try_recv().is_err());
    }

    /// Past the replay cutoff a resend could only produce a dial after the sweep: nothing.
    #[tokio::test]
    async fn a_repeated_create_past_the_replay_cutoff_sends_nothing() {
        let registry = MatchRegistry::new(4);
        let (s, ticket, _gsid, mut rx) = matched_on_live_socket(&registry).await;
        let late = Instant::now() + REPLAY_CUTOFF + StdDuration::from_secs(1);
        assert!(!repeated_create(&s, &registry, ticket, late).await);
        assert!(rx.try_recv().is_err());
    }

    /// An abandoned match awaits nobody: nothing.
    #[tokio::test]
    async fn a_repeated_create_after_the_match_is_abandoned_sends_nothing() {
        let registry = MatchRegistry::new(4);
        let (s, ticket, gsid, mut rx) = matched_on_live_socket(&registry).await;
        assert!(registry.abandon_unfilled(gsid));
        assert!(!repeated_create(&s, &registry, ticket, Instant::now()).await);
        assert!(rx.try_recv().is_err());
    }

    /// Review follow-up 1: a connected peer whose slot is still unknown may be this
    /// very player (shared NAT / UDP source ≠ HTTP source) — no replay then.
    #[tokio::test]
    async fn no_replay_while_a_connected_peer_is_unidentified() {
        let registry = MatchRegistry::new(4);
        let gsid = two_slot_match(&registry);
        let s = between_sockets().await;
        let _ = RmsHandle::Session(s.clone())
            .send_succeeded(succeeded(Uuid::new_v4(), gsid, "psess-eugene"))
            .await;
        // Live ENet path, no trusted IP: the peer is admitted but its slot is unknown.
        let peer: std::net::SocketAddr = "93.165.250.244:50976".parse().unwrap();
        assert!(registry.admit_connection(peer, &[3u8; 32]).is_some());
        let (_tx, _rx, replayed) = open_socket(&s, &registry, Instant::now()).await;
        assert!(
            !replayed,
            "that peer may be Eugene himself, already connecting"
        );
    }

    /// Review follow-up 2: never replay so late that the dial lands after the sweep.
    #[tokio::test]
    async fn a_succeeded_is_not_replayed_near_the_reclaim_deadline() {
        let registry = MatchRegistry::new(4);
        let gsid = two_slot_match(&registry);
        let s = between_sockets().await;
        let _ = RmsHandle::Session(s.clone())
            .send_succeeded(succeeded(Uuid::new_v4(), gsid, "psess-eugene"))
            .await;
        let near_deadline = Instant::now() + CONNECT_DEADLINE - StdDuration::from_secs(5);
        let (_tx, _rx, replayed) = open_socket(&s, &registry, near_deadline).await;
        assert!(
            !replayed,
            "5 s before the sweep is too late to start a dial"
        );
        assert!(s.pending_match().is_none());
    }

    /// Review follow-up 3: an abandoned match wants nobody.
    #[tokio::test]
    async fn an_abandoned_match_is_not_replayed() {
        let registry = MatchRegistry::new(4);
        let gsid = two_slot_match(&registry);
        let s = between_sockets().await;
        let _ = RmsHandle::Session(s.clone())
            .send_succeeded(succeeded(Uuid::new_v4(), gsid, "psess-eugene"))
            .await;
        assert!(registry.abandon_unfilled(gsid));
        let (_tx, _rx, replayed) = open_socket(&s, &registry, Instant::now()).await;
        assert!(!replayed);
    }

    /// Never replay a match the registry no longer holds.
    #[tokio::test]
    async fn a_vanished_match_is_not_replayed() {
        let registry = MatchRegistry::new(4);
        let s = between_sockets().await;
        let _ = RmsHandle::Session(s.clone())
            .send_succeeded(succeeded(Uuid::new_v4(), Uuid::new_v4(), "psess-b"))
            .await;
        let (_tx, _rx, replayed) = open_socket(&s, &registry, Instant::now()).await;
        assert!(!replayed);
        assert!(s.pending_match().is_none());
    }

    /// Cancel and re-create clear what is remembered; cancel only for its own ticket.
    #[tokio::test]
    async fn pending_match_is_cleared_per_ticket() {
        let s = between_sockets().await;
        let h = RmsHandle::Session(s.clone());
        let mine = Uuid::new_v4();
        let _ = h
            .send_succeeded(succeeded(mine, Uuid::new_v4(), "psess-x"))
            .await;
        s.clear_pending_match(Some(Uuid::new_v4()));
        assert!(
            s.pending_match().is_some(),
            "another ticket's cancel leaves it"
        );
        s.clear_pending_match(Some(mine));
        assert!(s.pending_match().is_none());
        let _ = h
            .send_succeeded(succeeded(mine, Uuid::new_v4(), "psess-x"))
            .await;
        s.clear_pending_match(None);
        assert!(
            s.pending_match().is_none(),
            "a new search forgets everything"
        );
        let _ = s
            .send_matchmaking(MatchmakingMessage::Searching { ticket_id: mine })
            .await;
        assert!(
            s.pending_match().is_none(),
            "only Succeeded is worth replaying"
        );
    }

    /// Review follow-up 4: cancelling a matched ticket whose match never filled frees
    /// the ticket, so the next create is a fresh search, not the dead ticket again.
    #[test]
    fn cancel_then_recreate_gets_a_fresh_ticket() {
        let registry = MatchRegistry::new(4);
        let active = ActiveTickets::default();
        let gsid = two_slot_match(&registry);
        let (user, ticket) = (Uuid::new_v4(), Uuid::new_v4());
        active.reserve_or_existing(user, ticket, &registry);
        active.mark_matched(user, ticket, gsid);
        assert_eq!(
            abandon_matched_ticket(&active, &registry, user, ticket),
            Some(gsid)
        );
        let next = Uuid::new_v4();
        assert_eq!(
            active.reserve_or_existing(user, next, &registry),
            next,
            "a re-create after the cancel must not be handed the abandoned ticket"
        );
    }

    /// …but a cancel during a match that FILLED changes nothing (it is a fight).
    #[test]
    fn cancel_during_a_full_match_keeps_the_ticket() {
        let registry = MatchRegistry::new(4);
        let active = ActiveTickets::default();
        let gsid = two_slot_match(&registry);
        for (i, psid) in ["psess-flappety", "psess-eugene"].iter().enumerate() {
            let peer: std::net::SocketAddr = format!("10.0.0.{}:5000", i + 1).parse().unwrap();
            assert!(registry.admit(peer, psid, &[i as u8; 32]).is_some());
        }
        let (user, ticket) = (Uuid::new_v4(), Uuid::new_v4());
        active.reserve_or_existing(user, ticket, &registry);
        active.mark_matched(user, ticket, gsid);
        assert_eq!(
            abandon_matched_ticket(&active, &registry, user, ticket),
            None
        );
        assert_eq!(
            active.reserve_or_existing(user, Uuid::new_v4(), &registry),
            ticket
        );
    }

    /// The cancel handler finds the match a cancelled ticket was resolved into.
    #[test]
    fn a_matched_ticket_names_its_match_for_the_cancel_path() {
        let registry = MatchRegistry::new(4);
        let active = ActiveTickets::default();
        let (user, ticket, gsid) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        assert!(registry.allocate(&["p0".into(), "p1".into()], Vec::new(), gsid));
        active.reserve_or_existing(user, ticket, &registry);
        assert_eq!(
            active.matched_game_session(user, ticket),
            None,
            "still queued"
        );
        active.mark_matched(user, ticket, gsid);
        assert_eq!(active.matched_game_session(user, ticket), Some(gsid));
        assert_eq!(active.matched_game_session(user, Uuid::new_v4()), None);
        assert_eq!(active.matched_game_session(Uuid::new_v4(), ticket), None);
    }
}

/// Tracker #496, decision d40: make quitting a human match before it starts pointless.
/// (A) the bot's arrival time is randomised over the human range, so the wait no longer
/// says which is coming; (C) cancelling after being paired with a human holds the next
/// search for a cooldown.
#[cfg(test)]
mod pre_fight_quits_496 {
    use super::*;
    use std::time::Duration as StdDuration;

    fn config(solo: u64, bot_min: u64, bot_max: u64, cooldown: u64) -> ArenaConfig {
        ArenaConfig {
            public_advertise_host: None,
            advertise_host: "127.0.0.1".into(),
            udp_port: 7777,
            max_concurrent_matches: 4,
            max_queued_players: 64,
            full_grace_secs: 15,
            solo_fallback_secs: solo,
            debug_ghost_user_id: None,
            bot_user_ids: Vec::new(),
            immediate_bot_users: Vec::new(),
            ai_only_users: Vec::new(),
            busy_fallback_secs: 230,
            // The "someone queued lately" tier is not under test here; 0 keeps the
            // timings about the feature itself.
            recent_fallback_secs: 0,
            recent_window_secs: 300,
            bot_delay_min_secs: bot_min,
            bot_delay_max_secs: bot_max,
            prefight_cancel_cooldown_secs: cooldown,
            humans_first_cooldown_secs: 0,
            humans_first_max_wait_secs: 0,
            humans_first_active_cooldown_secs: 0,
            humans_first_active_max_wait_secs: 0,
            active_min_h2h: 0,
            active_window_days: 28,
            reconnect: crate::arena::match_registry::ReconnectPolicy::OFF,
        }
    }

    fn ticket(
        user_id: Uuid,
        skill: Option<Skill>,
    ) -> (
        TicketRequest,
        tokio::sync::mpsc::UnboundedReceiver<MatchmakingMessage>,
    ) {
        let (tx, rx) = unbounded_channel();
        (
            TicketRequest {
                realm: crate::realm::Realm::Real,
                via_vpn: false,
                expected_udp_ip: None,
                ticket_id: Uuid::new_v4(),
                user_id,
                character_id: None,
                rms: RmsHandle::Direct(tx),
                active: false,
                skill,
                fights_ai: true,
                quick_ai: None,
            },
            rx,
        )
    }

    /// The first frame that RESOLVES a ticket (DB-less, both a bot and a human pair end
    /// in `Failed` from resolve's guards), or `None` if none arrives by `within`.
    async fn resolution(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<MatchmakingMessage>,
        within: StdDuration,
    ) -> Option<StdDuration> {
        let start = tokio::time::Instant::now();
        let deadline = start + within;
        while let Ok(Some(msg)) = tokio::time::timeout_at(deadline, rx.recv()).await {
            if matches!(
                msg,
                MatchmakingMessage::Failed { .. } | MatchmakingMessage::Succeeded { .. }
            ) {
                return Some(start.elapsed());
            }
        }
        None
    }

    fn spawn(
        config: ArenaConfig,
        active: Arc<ActiveTickets>,
    ) -> UnboundedSender<MatchmakerCommand> {
        let (tx, rx) = unbounded_channel::<MatchmakerCommand>();
        tokio::spawn(matchmaker_loop(
            rx,
            config,
            MatchRegistry::new(4),
            active,
            None,
        ));
        tx
    }

    #[test]
    fn the_bot_floor_spans_the_configured_range() {
        let c = config(4, 4, 35, 0);
        let t0 = Instant::now();
        assert_eq!(
            bot_floor(&c, t0, false, 0.0),
            t0 + StdDuration::from_secs(4)
        );
        assert_eq!(
            bot_floor(&c, t0, false, 1.0),
            t0 + StdDuration::from_secs(35)
        );
        let mid = bot_floor(&c, t0, false, 0.5) - t0;
        assert!((mid.as_secs_f64() - 19.5).abs() < 1e-6, "{mid:?}");
        assert_eq!(
            bot_floor(&c, t0, true, 0.9),
            t0,
            "the harness is never held"
        );
        assert_eq!(
            bot_floor(&config(4, 4, 0, 0), t0, false, 0.9),
            t0,
            "max 0 = off: no floor, today's behaviour"
        );
    }

    /// A lone player is not handed a bot at the tier deadline any more, but at the
    /// randomised bot floor — the 4-8 s "bot" tell is gone.
    #[tokio::test]
    async fn a_lone_player_gets_the_bot_no_earlier_than_the_floor() {
        let tx = spawn(config(0, 2, 2, 0), Arc::new(ActiveTickets::default()));
        let (t, mut rx) = ticket(Uuid::new_v4(), None);
        tx.send(MatchmakerCommand::Enqueue(t)).unwrap();
        let at = resolution(&mut rx, StdDuration::from_secs(5))
            .await
            .expect("the bot still comes");
        assert!(
            at >= StdDuration::from_millis(1900),
            "bot handed out after {at:?}, before the 2 s floor"
        );
    }

    /// …and a human who shows up during that window still wins — even one outside the
    /// bracket, who is paired at last call instead of waiting for the bot floor.
    #[tokio::test]
    async fn a_human_found_during_the_bot_window_still_wins() {
        let tx = spawn(config(0, 30, 30, 0), Arc::new(ActiveTickets::default()));
        let (a, mut rx_a) = ticket(
            Uuid::new_v4(),
            Some(Skill {
                level: 10,
                trophies: 0,
            }),
        );
        tx.send(MatchmakerCommand::Enqueue(a)).unwrap();
        tokio::time::sleep(StdDuration::from_millis(300)).await;
        let (b, mut rx_b) = ticket(
            Uuid::new_v4(),
            Some(Skill {
                level: 70,
                trophies: 3000,
            }),
        );
        tx.send(MatchmakerCommand::Enqueue(b)).unwrap();
        assert!(
            resolution(&mut rx_a, StdDuration::from_secs(4))
                .await
                .is_some(),
            "A must be paired with the human, not held for the 30 s bot floor"
        );
        assert!(
            resolution(&mut rx_b, StdDuration::from_secs(1))
                .await
                .is_some()
        );
    }

    fn two_slot_match(registry: &MatchRegistry) -> Uuid {
        let gsid = Uuid::new_v4();
        assert!(registry.allocate(
            &["psess-a".to_string(), "psess-b".to_string()],
            Vec::new(),
            gsid
        ));
        gsid
    }

    #[test]
    fn only_a_cancel_after_a_human_pairing_starts_the_cooldown() {
        let registry = MatchRegistry::new(4);
        let now = Instant::now();

        // Paired with a human, match not started: cooldown.
        let active = ActiveTickets::default();
        let (user, t) = (Uuid::new_v4(), Uuid::new_v4());
        active.reserve_or_existing(user, t, &registry);
        let gsid = two_slot_match(&registry);
        active.mark_matched_vs_human(user, t, gsid);
        let (_, until) = cancel_matched_ticket(&active, &registry, 120, user, t, now).unwrap();
        assert_eq!(until, Some(now + StdDuration::from_secs(120)));
        assert_eq!(active.cooldown_until(user, now), until);
        assert_eq!(
            active.cooldown_until(user, now + StdDuration::from_secs(121)),
            None,
            "it ends"
        );

        // Paired with a bot: free.
        let active = ActiveTickets::default();
        let (user, t) = (Uuid::new_v4(), Uuid::new_v4());
        active.reserve_or_existing(user, t, &registry);
        active.mark_matched(user, t, two_slot_match(&registry));
        let (_, until) = cancel_matched_ticket(&active, &registry, 120, user, t, now).unwrap();
        assert_eq!(until, None);
        assert_eq!(active.cooldown_until(user, now), None);

        // Still searching (not matched): free.
        let active = ActiveTickets::default();
        let (user, t) = (Uuid::new_v4(), Uuid::new_v4());
        active.reserve_or_existing(user, t, &registry);
        assert!(cancel_matched_ticket(&active, &registry, 120, user, t, now).is_none());
        assert_eq!(active.cooldown_until(user, now), None);

        // Switched off.
        let active = ActiveTickets::default();
        let (user, t) = (Uuid::new_v4(), Uuid::new_v4());
        active.reserve_or_existing(user, t, &registry);
        active.mark_matched_vs_human(user, t, two_slot_match(&registry));
        let (_, until) = cancel_matched_ticket(&active, &registry, 0, user, t, now).unwrap();
        assert_eq!(until, None, "0 = off");
    }

    /// A player in the cooldown is accepted and left "searching": not paired with the
    /// next human, not given a bot, until it ends — then matched as normal.
    #[tokio::test]
    async fn a_player_in_the_cooldown_is_held_then_matched() {
        let active = Arc::new(ActiveTickets::default());
        let quitter = Uuid::new_v4();
        active.start_cooldown(quitter, Instant::now() + StdDuration::from_secs(2));
        let tx = spawn(config(0, 0, 0, 120), active.clone());

        let (q, mut rx_q) = ticket(quitter, None);
        tx.send(MatchmakerCommand::Enqueue(q)).unwrap();
        tokio::time::sleep(StdDuration::from_millis(200)).await;
        let (other, mut rx_o) = ticket(Uuid::new_v4(), None);
        tx.send(MatchmakerCommand::Enqueue(other)).unwrap();

        assert!(
            resolution(&mut rx_o, StdDuration::from_secs(1))
                .await
                .is_some(),
            "the other player is not kept waiting on someone in a cooldown"
        );
        assert_eq!(
            resolution(&mut rx_q, StdDuration::from_millis(1200)).await,
            None,
            "the quitter must not be paired or given a bot during the cooldown"
        );
        assert!(
            resolution(&mut rx_q, StdDuration::from_secs(3))
                .await
                .is_some(),
            "after the cooldown the search resolves as normal"
        );
    }
}

/// Humans first (owner, 2026-11-15): "If there are other humans matching, then there
/// should be no AI matches, give it a cool down of 1 minute after the last matching …
/// make sure there is a fair chance for the one that have not yet matched."
///
/// On prod that morning Flappety was handed three AIs in a row right after a human
/// match. These pin the rule: no AI while a human-vs-human match runs or for
/// `humans_first_cooldown_secs` after one ends; the longest waiter is the next partner.
#[cfg(test)]
mod humans_first_tests {
    use super::*;
    use crate::arena::combat::Loadout;
    use std::net::SocketAddr;
    use std::time::Duration as StdDuration;

    fn config(cooldown: u64, max_wait: u64) -> ArenaConfig {
        ArenaConfig {
            public_advertise_host: None,
            advertise_host: "127.0.0.1".into(),
            udp_port: 7777,
            max_concurrent_matches: 8,
            max_queued_players: 64,
            full_grace_secs: 15,
            solo_fallback_secs: 1,
            debug_ghost_user_id: None,
            bot_user_ids: Vec::new(),
            immediate_bot_users: Vec::new(),
            ai_only_users: Vec::new(),
            // Every ordinary tier is short, so any hold seen here is the gate's.
            busy_fallback_secs: 1,
            recent_fallback_secs: 1,
            recent_window_secs: 300,
            bot_delay_min_secs: 0,
            bot_delay_max_secs: 0,
            prefight_cancel_cooldown_secs: 0,
            humans_first_cooldown_secs: cooldown,
            humans_first_max_wait_secs: max_wait,
            humans_first_active_cooldown_secs: cooldown,
            humans_first_active_max_wait_secs: max_wait,
            active_min_h2h: 10,
            active_window_days: 28,
            reconnect: crate::arena::match_registry::ReconnectPolicy::OFF,
        }
    }

    fn ticket(
        user_id: Uuid,
        trophies: i64,
    ) -> (
        TicketRequest,
        tokio::sync::mpsc::UnboundedReceiver<MatchmakingMessage>,
    ) {
        let (tx, rx) = unbounded_channel();
        (
            TicketRequest {
                realm: crate::realm::Realm::Real,
                via_vpn: false,
                expected_udp_ip: None,
                ticket_id: Uuid::new_v4(),
                user_id,
                character_id: None,
                rms: RmsHandle::Direct(tx),
                active: false,
                skill: Some(Skill {
                    level: 50,
                    trophies,
                }),
                fights_ai: true,
                quick_ai: None,
            },
            rx,
        )
    }

    /// DB-less, a bot and a human pair both end in `Failed` from resolve's guards.
    async fn resolved(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<MatchmakingMessage>,
        within: StdDuration,
    ) -> bool {
        let deadline = tokio::time::Instant::now() + within;
        while let Ok(Some(msg)) = tokio::time::timeout_at(deadline, rx.recv()).await {
            if matches!(
                msg,
                MatchmakingMessage::Failed { .. } | MatchmakingMessage::Succeeded { .. }
            ) {
                return true;
            }
        }
        false
    }

    fn spawn(
        config: ArenaConfig,
        registry: Arc<MatchRegistry>,
    ) -> UnboundedSender<MatchmakerCommand> {
        let (tx, rx) = unbounded_channel::<MatchmakerCommand>();
        tokio::spawn(matchmaker_loop(
            rx,
            config,
            registry,
            Arc::new(ActiveTickets::default()),
            None,
        ));
        tx
    }

    /// Two humans connected to one match: a human-vs-human fight in progress.
    /// Returns the two peers, so the test can end the fight by disconnecting them.
    fn start_pvp(registry: &MatchRegistry, port: u16) -> [SocketAddr; 2] {
        let psids = [Uuid::new_v4().to_string(), Uuid::new_v4().to_string()];
        assert!(registry.allocate(
            &psids,
            vec![Loadout::default(), Loadout::default()],
            Uuid::new_v4()
        ));
        let peers: [SocketAddr; 2] = [
            format!("10.9.0.1:{port}").parse().unwrap(),
            format!("10.9.0.2:{port}").parse().unwrap(),
        ];
        for (peer, psid) in peers.iter().zip(psids.iter()) {
            assert!(registry.admit(*peer, psid, &[7u8; 32]).is_some());
        }
        peers
    }

    fn end_pvp(registry: &MatchRegistry, peers: [SocketAddr; 2]) {
        for p in peers {
            registry.remove(&p);
        }
    }

    // ---- the registry signal ------------------------------------------------------

    #[test]
    fn a_human_match_is_live_until_it_ends_and_then_starts_the_cooldown() {
        let registry = MatchRegistry::new(4);
        assert_eq!(registry.live_pvp_count(), 0);
        assert_eq!(registry.last_pvp_end(), None);
        let peers = start_pvp(&registry, 5000);
        assert_eq!(registry.live_pvp_count(), 1);
        assert_eq!(registry.last_pvp_end(), None, "still fighting");
        end_pvp(&registry, peers);
        assert_eq!(registry.live_pvp_count(), 0);
        assert!(
            registry.last_pvp_end().is_some(),
            "the end starts the cooldown"
        );
    }

    #[test]
    fn a_bot_match_or_a_never_joined_pair_is_not_humans_matching() {
        let registry = MatchRegistry::new(4);
        // Solo vs bot, connected.
        let psid = Uuid::new_v4().to_string();
        assert!(registry.allocate_with_bots(
            std::slice::from_ref(&psid),
            vec![Loadout::default(), Loadout::default()],
            Uuid::new_v4(),
            1,
        ));
        let peer: SocketAddr = "10.9.1.1:5000".parse().unwrap();
        assert!(registry.admit(peer, &psid, &[7u8; 32]).is_some());
        // A pair where only one side ever connected.
        let psids = [Uuid::new_v4().to_string(), Uuid::new_v4().to_string()];
        assert!(registry.allocate(
            &psids,
            vec![Loadout::default(), Loadout::default()],
            Uuid::new_v4()
        ));
        let half: SocketAddr = "10.9.1.2:5000".parse().unwrap();
        assert!(registry.admit(half, &psids[0], &[7u8; 32]).is_some());
        assert_eq!(registry.live_pvp_count(), 0);
        registry.remove(&peer);
        registry.remove(&half);
        assert_eq!(
            registry.last_pvp_end(),
            None,
            "neither was a human-vs-human fight"
        );
    }

    // ---- the gate, as a pure rule -------------------------------------------------

    #[test]
    fn the_gate_closes_for_a_live_match_and_for_the_cooldown_after_it() {
        let c = config(60, 300);
        let since = Instant::now();
        let now = since + StdDuration::from_secs(10);
        assert!(
            humans_matching_until(&c, false, true, None, since, now).is_some(),
            "live h2h"
        );
        let ended = now - StdDuration::from_secs(20);
        assert_eq!(
            humans_matching_until(&c, false, false, Some(ended), since, now),
            Some(ended + StdDuration::from_secs(60)),
            "ended 20 s ago: closed until 60 s after the end"
        );
        let long_ago = now - StdDuration::from_secs(61);
        assert_eq!(
            humans_matching_until(&c, false, false, Some(long_ago), since, now),
            None
        );
        assert_eq!(
            humans_matching_until(&c, false, false, None, since, now),
            None,
            "never fought"
        );
    }

    #[test]
    fn the_safety_valve_opens_the_gate_after_the_max_wait() {
        let c = config(60, 300);
        let since = Instant::now();
        let now = since + StdDuration::from_secs(301);
        assert_eq!(
            humans_matching_until(&c, false, true, None, since, now),
            None
        );
        // And it never holds a waiter past the valve.
        let early = since + StdDuration::from_secs(290);
        let until = humans_matching_until(&c, false, false, Some(early), since, early).unwrap();
        assert_eq!(until, since + StdDuration::from_secs(300));
    }

    #[test]
    fn a_zero_cooldown_turns_the_gate_off() {
        let c = config(0, 300);
        let now = Instant::now();
        assert_eq!(
            humans_matching_until(&c, false, true, Some(now), now, now),
            None
        );
        assert_eq!(
            ArenaConfig::from_env().humans_first_cooldown_secs,
            60,
            "default"
        );
        assert_eq!(
            ArenaConfig::from_env().humans_first_max_wait_secs,
            300,
            "default"
        );
    }

    // ---- FIFO -----------------------------------------------------------------------

    fn sk(trophies: i64) -> Option<Skill> {
        Some(Skill {
            level: 50,
            trophies,
        })
    }

    /// Owner: "Longest-waiter is more important than closest match." The oldest ticket
    /// is paired this round, with ITS best match — even when the two younger ones would
    /// suit each other better.
    #[test]
    fn the_longest_waiter_is_paired_first_with_its_best_match() {
        let now = Instant::now();
        let ago = |s: u64| now - StdDuration::from_secs(s);
        let shape = vec![
            (sk(500), ago(40), Uuid::new_v4()), // oldest
            (sk(400), ago(5), Uuid::new_v4()),
            (sk(410), now, Uuid::new_v4()), // newcomer
        ];
        let pairs = pairing_round(&shape, now);
        assert_eq!(
            pairs,
            vec![(0, 2)],
            "oldest takes its closest (410), 400 waits"
        );
    }

    /// The (TST) marker fails closed: an unreadable account falls back to the
    /// stored label, and the account wins whenever it is known.
    #[test]
    fn the_test_marker_fails_closed_on_an_unreadable_account() {
        assert!(is_test_fighter(None, "Pixelle (TST)"));
        assert!(!is_test_fighter(None, "Pixelle"));
        assert!(is_test_fighter(Some(true), "Pixelle"));
        assert!(!is_test_fighter(Some(false), "Pixelle"));
    }

    /// A lock child is marked (TST) on the timed-out starter loadout too — the
    /// path that used to fight unmarked for real cups.
    #[test]
    fn a_lock_child_is_marked_even_on_the_starter_loadout() {
        let child = Uuid::new_v4();
        crate::dev_alt_lock::remember_child_for_tests(child);
        let mut starter = crate::arena::combat::loadout::starter();
        mark_if_test_account(&mut starter, child);
        assert!(is_test_loadout(&starter));
        let mut normal = crate::arena::combat::loadout::starter();
        mark_if_test_account(&mut normal, Uuid::new_v4());
        assert!(!is_test_loadout(&normal));
    }

    /// Owner, 2026-11-24: a (TST) character avoids the same normal character
    /// again when another opponent is available, and falls back to a repeat
    /// rather than no match.
    #[test]
    fn a_test_character_prefers_a_new_opponent_but_still_repeats_when_alone() {
        let now = Instant::now();
        let ago = |s: u64| now - StdDuration::from_secs(s);
        let (tst, rival, other) = (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3));
        // The rival is the closer match.
        let shape = vec![
            (sk(500), ago(40), tst),
            (sk(505), ago(20), rival),
            (sk(560), ago(10), other),
        ];
        let avoid = [(rival, tst)];
        assert_eq!(
            pairing_round_avoiding(&shape, now, &avoid),
            vec![(0, 2)],
            "the test character meets someone new"
        );
        // Control: without the history the closest match wins.
        assert_eq!(pairing_round_avoiding(&shape, now, &[]), vec![(0, 1)]);
        // Only the rival is there: a repeat beats no match.
        let two = vec![(sk(500), ago(40), tst), (sk(505), ago(20), rival)];
        assert_eq!(pairing_round_avoiding(&two, now, &avoid), vec![(0, 1)]);
    }

    /// "If there are multiple (>3), then make the better match, as long as the longest
    /// waiting get one at the same time."
    #[test]
    fn with_more_than_three_the_rest_pair_by_best_match() {
        let now = Instant::now();
        let ago = |s: u64| now - StdDuration::from_secs(s);
        let shape = vec![
            (sk(1000), ago(90), Uuid::new_v4()), // oldest
            (sk(100), ago(60), Uuid::new_v4()),
            (sk(900), ago(50), Uuid::new_v4()),
            (sk(110), ago(40), Uuid::new_v4()),
        ];
        let mut pairs = pairing_round(&shape, now);
        pairs.sort();
        assert_eq!(pairs, vec![(0, 2), (1, 3)]);
    }

    /// An oldest ticket nobody is allowed to meet yet does not block the others; last
    /// call will pair it at its deadline.
    #[test]
    fn an_unmatchable_oldest_does_not_block_the_rest() {
        let now = Instant::now();
        let ago = |s: u64| now - StdDuration::from_secs(s);
        let shape = vec![
            (sk(5000), ago(3), Uuid::new_v4()),
            (sk(400), ago(2), Uuid::new_v4()),
            (sk(410), now, Uuid::new_v4()),
        ];
        assert_eq!(pairing_round(&shape, now), vec![(1, 2)]);
    }

    #[test]
    fn a_round_never_pairs_an_account_with_itself() {
        let now = Instant::now();
        let me = Uuid::new_v4();
        let shape = vec![(sk(400), now, me), (sk(400), now, me)];
        assert!(pairing_round(&shape, now).is_empty());
    }

    // ---- humans first, generalised: any other human's recent activity ----------------

    #[test]
    fn an_active_player_waits_longer_than_a_casual_one() {
        let mut c = config(60, 300);
        c.humans_first_active_cooldown_secs = 180;
        c.humans_first_active_max_wait_secs = 600;
        let since = Instant::now();
        let now = since + StdDuration::from_secs(10);
        let seen = now - StdDuration::from_secs(70);
        assert_eq!(
            humans_matching_until(&c, false, false, Some(seen), since, now),
            None
        );
        assert_eq!(
            humans_matching_until(&c, true, false, Some(seen), since, now),
            Some(seen + StdDuration::from_secs(180))
        );
        let late = since + StdDuration::from_secs(400);
        assert_eq!(
            humans_matching_until(&c, false, true, None, since, late),
            None
        );
        assert!(humans_matching_until(&c, true, true, None, since, late).is_some());
    }

    /// Another player's queue or fight counts; your own does not, and neither does a
    /// match whose only human is you.
    #[test]
    fn others_activity_reads_queues_and_matches_of_other_players_only() {
        let registry = MatchRegistry::new(4);
        let (me, other) = (Uuid::new_v4(), Uuid::new_v4());
        let now = Instant::now();
        let t = |s: u64| now - StdDuration::from_secs(s);
        let arrivals = vec![(me, t(1)), (other, t(50))];
        let mut match_users: std::collections::HashMap<Uuid, Vec<Uuid>> = Default::default();
        assert_eq!(
            others_activity(&arrivals, &match_users, &registry, me),
            (false, Some(t(50)))
        );
        // The other player is in a (bot) match right now.
        let psid = Uuid::new_v4().to_string();
        let gsid = Uuid::new_v4();
        assert!(registry.allocate_with_bots(
            std::slice::from_ref(&psid),
            vec![Loadout::default(), Loadout::default()],
            gsid,
            1,
        ));
        let peer: SocketAddr = "10.9.2.1:5000".parse().unwrap();
        assert!(registry.admit(peer, &psid, &[7u8; 32]).is_some());
        match_users.insert(gsid, vec![other]);
        assert!(others_activity(&arrivals, &match_users, &registry, me).0);
        assert!(
            !others_activity(&[], &match_users, &registry, other).0,
            "my own bot match is not someone else matching"
        );
        // It ends: the end is their latest activity.
        registry.remove(&peer);
        let (live, last) = others_activity(&arrivals, &match_users, &registry, me);
        assert!(!live);
        assert!(
            last.unwrap() > t(1),
            "the match end is newer than their queue"
        );
    }

    /// The 2026-11-15 08:16-08:21 case. LagorPing queues and is handed an AI (nobody
    /// else around). RonnieRaider — an active player — queues while LagorPing fights it,
    /// and LagorPing re-queues a little later: the two humans are paired, not two AIs.
    #[tokio::test]
    async fn two_regulars_searching_apart_are_paired_instead_of_two_ais() {
        let mut c = config(1, 0);
        c.humans_first_active_cooldown_secs = 6;
        let tx = spawn(c, MatchRegistry::new(8));
        let (l1, mut rx_l1) = ticket(Uuid::new_v4(), 1600);
        let lagor = l1.user_id;
        tx.send(MatchmakerCommand::Enqueue(l1)).unwrap();
        assert!(
            resolved(&mut rx_l1, StdDuration::from_millis(2500)).await,
            "L alone: AI"
        );
        let (mut r, mut rx_r) = ticket(Uuid::new_v4(), 1700);
        r.active = true;
        tx.send(MatchmakerCommand::Enqueue(r)).unwrap();
        assert!(
            !resolved(&mut rx_r, StdDuration::from_millis(2500)).await,
            "R (active) handed an AI seconds after another human searched"
        );
        let (l2, mut rx_l2) = ticket(lagor, 1600);
        tx.send(MatchmakerCommand::Enqueue(l2)).unwrap();
        assert!(resolved(&mut rx_r, StdDuration::from_millis(1500)).await);
        assert!(
            resolved(&mut rx_l2, StdDuration::from_millis(200)).await,
            "paired"
        );
    }

    /// The same, for a casual player: the short cooldown runs out and they get the AI
    /// before the other comes back.
    #[tokio::test]
    async fn a_casual_player_keeps_the_short_wait() {
        let mut c = config(1, 0);
        c.humans_first_active_cooldown_secs = 6;
        let tx = spawn(c, MatchRegistry::new(8));
        let (l1, mut rx_l1) = ticket(Uuid::new_v4(), 1600);
        tx.send(MatchmakerCommand::Enqueue(l1)).unwrap();
        assert!(resolved(&mut rx_l1, StdDuration::from_millis(2500)).await);
        let (r, mut rx_r) = ticket(Uuid::new_v4(), 1700);
        tx.send(MatchmakerCommand::Enqueue(r)).unwrap();
        assert!(resolved(&mut rx_r, StdDuration::from_millis(2500)).await);
    }

    #[test]
    fn active_defaults() {
        let c = ArenaConfig::from_env();
        assert_eq!(
            (
                c.humans_first_active_cooldown_secs,
                c.humans_first_active_max_wait_secs,
                c.active_min_h2h,
                c.active_window_days
            ),
            (180, 600, 10, 28)
        );
    }

    /// A queued human who has waited past their deadline beats the bracket: that is
    /// last call, and the humans-first gate is what kept them there.
    #[test]
    fn a_waiter_held_for_a_human_is_paired_at_their_deadline() {
        let c = config(60, 0);
        let since = Instant::now();
        let registry = MatchRegistry::new(4);
        // Inherited a long busy floor before the second human arrived.
        let prev = Some((since + StdDuration::from_secs(230), 2u8));
        let (floor, _) = fallback_deadline(&c, &registry, since, 0, 1, false, prev, since);
        assert_eq!(
            floor,
            since + StdDuration::from_secs(c.solo_fallback_secs),
            "a human standing in the queue cuts an inherited busy wait to last call"
        );
    }

    // ---- through the real loop ------------------------------------------------------

    #[tokio::test]
    async fn no_ai_while_a_human_match_is_running() {
        let registry = MatchRegistry::new(8);
        let _fight = start_pvp(&registry, 5100);
        let tx = spawn(config(60, 0), registry.clone());
        let (t, mut rx) = ticket(Uuid::new_v4(), 400);
        tx.send(MatchmakerCommand::Enqueue(t)).unwrap();
        assert!(
            !resolved(&mut rx, StdDuration::from_millis(3500)).await,
            "handed an AI while two humans were fighting each other"
        );
    }

    #[tokio::test]
    async fn no_ai_within_the_cooldown_then_ai_after_it() {
        let registry = MatchRegistry::new(8);
        registry.set_last_pvp_end_for_test(Some(Instant::now()));
        let tx = spawn(config(3, 0), registry.clone());
        let (t, mut rx) = ticket(Uuid::new_v4(), 400);
        tx.send(MatchmakerCommand::Enqueue(t)).unwrap();
        assert!(
            !resolved(&mut rx, StdDuration::from_millis(2000)).await,
            "handed an AI inside the cooldown after a human match"
        );
        assert!(
            resolved(&mut rx, StdDuration::from_millis(3500)).await,
            "after the cooldown with nobody around, the ordinary fallback applies"
        );
    }

    #[tokio::test]
    async fn ai_comes_promptly_once_nobody_has_fought_for_the_cooldown() {
        let registry = MatchRegistry::new(8);
        registry.set_last_pvp_end_for_test(Some(Instant::now() - StdDuration::from_secs(10)));
        let tx = spawn(config(3, 0), registry.clone());
        let (t, mut rx) = ticket(Uuid::new_v4(), 400);
        tx.send(MatchmakerCommand::Enqueue(t)).unwrap();
        assert!(resolved(&mut rx, StdDuration::from_millis(2500)).await);
    }

    #[tokio::test]
    async fn the_safety_valve_hands_out_the_ai_after_the_max_wait() {
        let registry = MatchRegistry::new(8);
        let _fight = start_pvp(&registry, 5200);
        let tx = spawn(config(60, 2), registry.clone());
        let (t, mut rx) = ticket(Uuid::new_v4(), 400);
        tx.send(MatchmakerCommand::Enqueue(t)).unwrap();
        assert!(resolved(&mut rx, StdDuration::from_millis(4500)).await);
    }

    /// The owner's fairness case. C waits while A and B fight. When their match ends,
    /// A re-queues first, then B: C — who was already waiting — is A's partner, and B
    /// (who just finished) waits rather than jumping ahead. A and B are close in
    /// trophies and C is not, which is exactly when "closest" used to re-pair A and B.
    #[tokio::test]
    async fn the_waiting_player_is_paired_before_a_just_finished_one() {
        let registry = MatchRegistry::new(8);
        let fight = start_pvp(&registry, 5300);
        let tx = spawn(config(60, 0), registry.clone());
        let (c, mut rx_c) = ticket(Uuid::new_v4(), 2000);
        tx.send(MatchmakerCommand::Enqueue(c)).unwrap();
        tokio::time::sleep(StdDuration::from_millis(1500)).await;
        end_pvp(&registry, fight);
        let (a, mut rx_a) = ticket(Uuid::new_v4(), 400);
        let (b, mut rx_b) = ticket(Uuid::new_v4(), 410);
        tx.send(MatchmakerCommand::Enqueue(a)).unwrap();
        tx.send(MatchmakerCommand::Enqueue(b)).unwrap();
        assert!(
            resolved(&mut rx_c, StdDuration::from_millis(1500)).await,
            "C left waiting"
        );
        assert!(
            resolved(&mut rx_a, StdDuration::from_millis(200)).await,
            "A is C's partner"
        );
        assert!(
            !resolved(&mut rx_b, StdDuration::from_millis(1500)).await,
            "B, fresh from a fight, jumped ahead of C (or was handed an AI in the cooldown)"
        );
    }

    /// Three humans, two seats: over three rounds nobody sits out twice in a row.
    /// The waiting player is always in the next fight; the AI never appears.
    #[tokio::test]
    async fn no_starvation_in_a_three_player_loop() {
        let registry = MatchRegistry::new(8);
        let tx = spawn(config(60, 0), registry.clone());
        let users = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
        // Round 0: users 0 and 1 are fighting; 2 waits.
        let mut fight = start_pvp(&registry, 6000);
        let mut fighters = [0usize, 1usize];
        let mut waiter = 2usize;
        let (t, mut waiter_rx) = ticket(users[waiter], 100 + 900 * waiter as i64);
        tx.send(MatchmakerCommand::Enqueue(t)).unwrap();
        for round in 1..=3u16 {
            tokio::time::sleep(StdDuration::from_millis(1300)).await;
            end_pvp(&registry, fight);
            // Both fighters re-queue, winner first.
            let mut rxs = Vec::new();
            for &f in &fighters {
                let (t, rx) = ticket(users[f], 100 + 900 * f as i64);
                tx.send(MatchmakerCommand::Enqueue(t)).unwrap();
                rxs.push((f, rx));
            }
            assert!(
                resolved(&mut waiter_rx, StdDuration::from_millis(1500)).await,
                "round {round}: user {waiter} was still waiting"
            );
            let (first, mut first_rx) = rxs.remove(0);
            let (second, second_rx) = rxs.remove(0);
            assert!(
                resolved(&mut first_rx, StdDuration::from_millis(300)).await,
                "round {round}: the first to re-queue should take the waiter"
            );
            // The new fight: old waiter vs first re-queuer; the second waits.
            fight = start_pvp(&registry, 6000 + round);
            fighters = [waiter, first];
            waiter = second;
            waiter_rx = second_rx;
        }
        assert!(
            !resolved(&mut waiter_rx, StdDuration::from_millis(1500)).await,
            "the last waiter was handed an AI while others fought"
        );
    }

    /// The "active" lookup counts only this player's PAIRED tickets inside the window.
    #[tokio::test]
    async fn recent_h2h_tickets_counts_paired_tickets_in_the_window() {
        use diesel_async::{AsyncConnection, AsyncPgConnection, SimpleAsyncConnection};
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
            eprintln!("SKIP: TEST_DATABASE_URL unset — active-player lookup NOT verified");
            return;
        };
        let mut conn = AsyncPgConnection::establish(&url).await.expect("test db");
        conn.begin_test_transaction()
            .await
            .expect("test transaction");
        let schema = format!("t{}", Uuid::new_v4().simple());
        conn.batch_execute(&format!(
            "CREATE SCHEMA {schema}; SET LOCAL search_path TO {schema};
             CREATE TABLE arena_matches (
                 ticket_id UUID PRIMARY KEY, user_id UUID NOT NULL,
                 status TEXT NOT NULL, paired BOOLEAN NOT NULL DEFAULT FALSE,
                 recorded_at TIMESTAMPTZ NOT NULL DEFAULT now(), resolved_at TIMESTAMPTZ);"
        ))
        .await
        .unwrap();
        let (me, other) = (Uuid::new_v4(), Uuid::new_v4());
        conn.batch_execute(&format!(
            "INSERT INTO arena_matches (ticket_id, user_id, status, paired, recorded_at) VALUES
               (gen_random_uuid(), '{me}', 'matched', true,  now() - interval '1 day'),
               (gen_random_uuid(), '{me}', 'matched', true,  now() - interval '27 days'),
               (gen_random_uuid(), '{me}', 'matched', true,  now() - interval '40 days'),
               (gen_random_uuid(), '{me}', 'matched', false, now()),
               (gen_random_uuid(), '{other}', 'matched', true, now());"
        ))
        .await
        .unwrap();
        assert_eq!(recent_h2h_tickets(&mut conn, me, 28).await, 2);
        assert_eq!(recent_h2h_tickets(&mut conn, me, 60).await, 3);
    }
}

/// Fight AI off (per alt, owner 2026-11-15): "People can then choose to queue up, and
/// if anyone pops in, they get human fights, no AI fights."
#[cfg(test)]
mod fight_ai_off_tests {
    use super::*;
    use std::time::Duration as StdDuration;

    /// Every fallback as short as it goes and the humans-first gate off (or its valve
    /// at 1 s), so any wait seen here is the Fight AI setting's.
    fn config(humans_first_cooldown: u64, valve: u64) -> ArenaConfig {
        ArenaConfig {
            solo_fallback_secs: 0,
            busy_fallback_secs: 0,
            recent_fallback_secs: 0,
            bot_delay_min_secs: 0,
            bot_delay_max_secs: 0,
            prefight_cancel_cooldown_secs: 0,
            immediate_bot_users: Vec::new(),
            ai_only_users: Vec::new(),
            humans_first_cooldown_secs: humans_first_cooldown,
            humans_first_max_wait_secs: valve,
            ..ArenaConfig::from_env()
        }
    }

    fn ticket(
        fights_ai: bool,
        level: i32,
        trophies: i64,
    ) -> (
        TicketRequest,
        tokio::sync::mpsc::UnboundedReceiver<MatchmakingMessage>,
    ) {
        let (tx, rx) = unbounded_channel();
        (
            TicketRequest {
                realm: crate::realm::Realm::Real,
                ticket_id: Uuid::new_v4(),
                user_id: Uuid::new_v4(),
                character_id: None,
                rms: RmsHandle::Direct(tx),
                via_vpn: false,
                expected_udp_ip: None,
                skill: Some(Skill { level, trophies }),
                active: false,
                fights_ai,
                quick_ai: None,
            },
            rx,
        )
    }

    /// DB-less, a bot and a human pair both END in `Failed` from resolve's guards, so
    /// "resolved" is the observable. A Fight-AI-off ticket alone must never resolve.
    async fn resolved(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<MatchmakingMessage>,
        within: StdDuration,
    ) -> bool {
        let deadline = tokio::time::Instant::now() + within;
        while let Ok(Some(msg)) = tokio::time::timeout_at(deadline, rx.recv()).await {
            if matches!(
                msg,
                MatchmakingMessage::Failed { .. } | MatchmakingMessage::Succeeded { .. }
            ) {
                return true;
            }
        }
        false
    }

    fn spawn(
        config: ArenaConfig,
        registry: Arc<MatchRegistry>,
    ) -> UnboundedSender<MatchmakerCommand> {
        let (tx, rx) = unbounded_channel::<MatchmakerCommand>();
        tokio::spawn(matchmaker_loop(
            rx,
            config,
            registry,
            Arc::new(ActiveTickets::default()),
            None,
        ));
        tx
    }

    #[test]
    fn the_deadline_never_fires_for_a_lone_no_ai_ticket() {
        let now = Instant::now();
        let due = now - StdDuration::from_secs(600);
        assert!(no_ai_deadline(false, 0, due, now) > now, "alone: never due");
        assert_eq!(
            no_ai_deadline(false, 1, due, now),
            due,
            "a human waiting: last call as usual"
        );
        assert_eq!(
            no_ai_deadline(true, 0, due, now),
            due,
            "Fight AI on: unchanged"
        );
    }

    /// The control for the tests below: the same config hands a default player an AI
    /// at once, so a silent no-AI ticket is the setting, not a slow fallback.
    #[tokio::test]
    async fn a_default_player_still_gets_the_ai_promptly() {
        let tx = spawn(config(0, 0), MatchRegistry::new(8));
        let (t, mut rx) = ticket(true, 50, 400);
        tx.send(MatchmakerCommand::Enqueue(t)).unwrap();
        assert!(
            resolved(&mut rx, StdDuration::from_millis(3000)).await,
            "default (Fight AI on) behaviour changed: no AI fallback"
        );
    }

    /// ARENA EVENT (tracker #526): inside the Happy Hour window a DEFAULT player —
    /// Fight AI on — is handed no AI under the very config that hands one at
    /// once outside it; two players inside the window still pair with each other.
    #[tokio::test]
    async fn no_ai_for_anyone_inside_an_arena_event_window() {
        use crate::arena::arena_event::{HAPPY_HOUR_2026_11_28 as E, TEST_CLOCK};
        TEST_CLOCK.with(|c| c.set(Some(E.opens_at_secs + 600)));
        let tx = spawn(config(0, 0), MatchRegistry::new(8));
        let (a, mut rx_a) = ticket(true, 50, 400);
        tx.send(MatchmakerCommand::Enqueue(a)).unwrap();
        assert!(
            !resolved(&mut rx_a, StdDuration::from_millis(3000)).await,
            "a default player was handed an AI during the event"
        );
        let (b, mut rx_b) = ticket(true, 50, 400);
        tx.send(MatchmakerCommand::Enqueue(b)).unwrap();
        assert!(
            resolved(&mut rx_b, StdDuration::from_millis(3000)).await,
            "B not paired"
        );
        assert!(
            resolved(&mut rx_a, StdDuration::from_millis(500)).await,
            "A not paired"
        );
        TEST_CLOCK.with(|c| c.set(None));
    }

    /// CONTROL for the test above: one second after the window closes, the same
    /// default player gets the AI at once again.
    #[tokio::test]
    async fn the_ai_is_back_the_second_the_event_window_closes() {
        use crate::arena::arena_event::{HAPPY_HOUR_2026_11_28 as E, TEST_CLOCK};
        TEST_CLOCK.with(|c| c.set(Some(E.closes_at_secs)));
        let tx = spawn(config(0, 0), MatchRegistry::new(8));
        let (t, mut rx) = ticket(true, 50, 400);
        tx.send(MatchmakerCommand::Enqueue(t)).unwrap();
        assert!(
            resolved(&mut rx, StdDuration::from_millis(3000)).await,
            "no AI after the event window"
        );
        TEST_CLOCK.with(|c| c.set(None));
    }

    /// Past every fallback tier AND the humans-first safety valve (1 s here, with a
    /// human match just ended so the gate engages and then opens): still no AI.
    #[tokio::test]
    async fn a_no_ai_player_never_gets_a_bot_past_every_fallback_and_valve() {
        let registry = MatchRegistry::new(8);
        registry.set_last_pvp_end_for_test(Some(Instant::now()));
        let tx = spawn(config(60, 1), registry);
        let (t, mut rx) = ticket(false, 50, 400);
        tx.send(MatchmakerCommand::Enqueue(t)).unwrap();
        assert!(
            !resolved(&mut rx, StdDuration::from_millis(5000)).await,
            "a Fight-AI-off player was handed an AI"
        );
    }

    /// Two no-AI players far outside each other's bracket still meet: nothing else
    /// could resolve them, so a resolution is the pairing.
    #[tokio::test]
    async fn two_no_ai_players_pair_with_each_other() {
        let tx = spawn(config(0, 0), MatchRegistry::new(8));
        let (a, mut rx_a) = ticket(false, 10, 0);
        tx.send(MatchmakerCommand::Enqueue(a)).unwrap();
        assert!(
            !resolved(&mut rx_a, StdDuration::from_millis(2500)).await,
            "A got an AI"
        );
        let (b, mut rx_b) = ticket(false, 90, 5000);
        tx.send(MatchmakerCommand::Enqueue(b)).unwrap();
        assert!(
            resolved(&mut rx_b, StdDuration::from_millis(3000)).await,
            "B not paired"
        );
        assert!(
            resolved(&mut rx_a, StdDuration::from_millis(500)).await,
            "A not paired"
        );
    }

    /// "If anyone pops in, they get human fights": a default player arriving while a
    /// no-AI player waits is paired with them, not given a bot of their own.
    #[tokio::test]
    async fn a_default_player_who_pops_in_takes_the_waiting_human() {
        let tx = spawn(config(0, 0), MatchRegistry::new(8));
        let (a, mut rx_a) = ticket(false, 50, 400);
        tx.send(MatchmakerCommand::Enqueue(a)).unwrap();
        assert!(
            !resolved(&mut rx_a, StdDuration::from_millis(2500)).await,
            "A got an AI"
        );
        let (b, mut rx_b) = ticket(true, 50, 420);
        tx.send(MatchmakerCommand::Enqueue(b)).unwrap();
        assert!(
            resolved(&mut rx_b, StdDuration::from_millis(3000)).await,
            "B not resolved"
        );
        assert!(
            resolved(&mut rx_a, StdDuration::from_millis(500)).await,
            "B was given something other than the waiting human"
        );
    }

    /// A no-AI player whose client has gone (channel closed) is dropped with its
    /// reservation — otherwise the next search from that account would be handed the
    /// dead ticket. (Alone, the ticket never reaches the deadline branch that notices.)
    #[tokio::test]
    async fn an_abandoned_no_ai_ticket_releases_its_reservation() {
        let registry = MatchRegistry::new(8);
        let active = Arc::new(ActiveTickets::default());
        let (cmd_tx, cmd_rx) = unbounded_channel::<MatchmakerCommand>();
        tokio::spawn(matchmaker_loop(
            cmd_rx,
            config(0, 0),
            registry.clone(),
            active.clone(),
            None,
        ));
        let (a, rx_a) = ticket(false, 50, 400);
        let (user, tid) = (a.user_id, a.ticket_id);
        cmd_tx.send(MatchmakerCommand::Enqueue(a)).unwrap();
        tokio::time::sleep(StdDuration::from_millis(300)).await;
        let probe = Uuid::new_v4();
        assert_eq!(
            active.reserve_or_existing(user, probe, &registry),
            tid,
            "control: while the client is there its ticket is the live one"
        );
        drop(rx_a);
        tokio::time::sleep(StdDuration::from_millis(2600)).await;
        assert_eq!(
            active.reserve_or_existing(user, probe, &registry),
            probe,
            "the gone client's ticket still holds the account's reservation"
        );
    }
}

/// AI-only test accounts (`ArenaConfig::ai_only_users`, env `ARENA_AI_ONLY_USERS`):
/// on 2026-11-24 client6 gate tickets on prod were paired with real players twice.
/// These pin the wall in both directions, through the real matchmaker actor.
#[cfg(test)]
mod ai_only_tests {
    use super::*;
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

    fn config(ai_only: Vec<Uuid>, solo_fallback_secs: u64) -> ArenaConfig {
        ArenaConfig {
            public_advertise_host: None,
            advertise_host: "127.0.0.1".into(),
            udp_port: 7777,
            max_concurrent_matches: 4,
            max_queued_players: 64,
            full_grace_secs: 15,
            solo_fallback_secs,
            debug_ghost_user_id: None,
            bot_user_ids: Vec::new(),
            immediate_bot_users: Vec::new(),
            ai_only_users: ai_only,
            busy_fallback_secs: 230,
            // Long, so a human that is wrongly put in the recent tier visibly waits.
            recent_fallback_secs: 30,
            recent_window_secs: 300,
            bot_delay_min_secs: 0,
            bot_delay_max_secs: 0,
            prefight_cancel_cooldown_secs: 0,
            // On: an AI-only arrival must not count as "humans are matching".
            humans_first_cooldown_secs: 60,
            humans_first_max_wait_secs: 0,
            humans_first_active_cooldown_secs: 60,
            humans_first_active_max_wait_secs: 0,
            active_min_h2h: 0,
            active_window_days: 28,
            reconnect: crate::arena::match_registry::ReconnectPolicy::OFF,
        }
    }

    fn ticket(
        user_id: Uuid,
        fights_ai: bool,
    ) -> (TicketRequest, UnboundedReceiver<MatchmakingMessage>) {
        let (tx, rx) = unbounded_channel();
        let t = TicketRequest {
            realm: crate::realm::Realm::Real,
            via_vpn: true,
            expected_udp_ip: None,
            ticket_id: Uuid::new_v4(),
            user_id,
            character_id: None,
            rms: RmsHandle::Direct(tx),
            active: false,
            skill: Some(Skill {
                level: 50,
                trophies: 400,
            }),
            fights_ai,
            quick_ai: None,
        };
        (t, rx)
    }

    /// (resolved, Succeeded seen). Without a DB the bot loadout is the unrenderable
    /// starter, so a bot match ends in `Failed` from the bot guard; either frame means
    /// the ticket was resolved, which is what these tests time.
    fn outcome(rx: &mut UnboundedReceiver<MatchmakingMessage>) -> (bool, bool) {
        let (mut resolved, mut succeeded) = (false, false);
        while let Ok(m) = rx.try_recv() {
            match m {
                MatchmakingMessage::Succeeded { .. } => {
                    resolved = true;
                    succeeded = true;
                }
                MatchmakingMessage::Failed { .. } => resolved = true,
                _ => {}
            }
        }
        (resolved, succeeded)
    }

    fn spawn(config: ArenaConfig) -> (UnboundedSender<MatchmakerCommand>, Arc<MatchRegistry>) {
        let registry = MatchRegistry::new(4);
        let (tx, rx) = unbounded_channel::<MatchmakerCommand>();
        tokio::spawn(matchmaker_loop(
            rx,
            config,
            registry.clone(),
            Arc::new(ActiveTickets::default()),
            None,
        ));
        (tx, registry)
    }

    #[test]
    fn humans_in_queue_leaves_out_only_ai_only_accounts() {
        let test_account = Uuid::new_v4();
        let cfg = config(vec![test_account], 4);
        let human = Uuid::new_v4();
        let q: Vec<(TicketRequest, Instant)> = [human, test_account, Uuid::new_v4()]
            .into_iter()
            .map(|u| (ticket(u, true).0, Instant::now()))
            .collect();
        assert_eq!(humans_in_queue(&cfg, &q), vec![0, 2]);
        assert!(is_ai_only_user(&cfg, test_account));
        assert!(!is_ai_only_user(&cfg, human));
        // Empty roster (every deployment today): nobody is left out.
        assert_eq!(humans_in_queue(&config(Vec::new(), 4), &q), vec![0, 1, 2]);
    }

    /// The 11-24 incident: a real player (Fight AI off) is already waiting silently
    /// when the test account queues. The test account gets its bot; the human is not
    /// touched. Before the wall the two were paired at once.
    #[tokio::test]
    async fn an_ai_only_account_is_never_paired_with_a_waiting_human() {
        let test_account = Uuid::new_v4();
        let (tx, _reg) = spawn(config(vec![test_account], 4));
        let (human, mut human_rx) = ticket(Uuid::new_v4(), false);
        tx.send(MatchmakerCommand::Enqueue(human)).unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        let (test, mut test_rx) = ticket(test_account, true);
        tx.send(MatchmakerCommand::Enqueue(test)).unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;

        let (test_resolved, _) = outcome(&mut test_rx);
        let (human_resolved, _) = outcome(&mut human_rx);
        assert!(
            test_resolved,
            "the AI-only account is resolved (vs bot) at once"
        );
        assert!(
            !human_resolved,
            "the waiting human must not be matched with (or failed by) the test account"
        );
    }

    /// The other direction, through the one path where an AI-only ticket can sit in
    /// the queue (held by a deploy drain): a human queued beside it is not paired
    /// with it when the queue reopens.
    #[tokio::test]
    async fn a_human_is_never_paired_with_a_queued_ai_only_account() {
        let test_account = Uuid::new_v4();
        let (tx, _reg) = spawn(config(vec![test_account], 4));
        let (ack, ack_rx) = tokio::sync::oneshot::channel();
        tx.send(MatchmakerCommand::Drain { ack }).unwrap();
        ack_rx.await.unwrap();
        let (test, mut test_rx) = ticket(test_account, true);
        let (human, mut human_rx) = ticket(Uuid::new_v4(), false);
        tx.send(MatchmakerCommand::Enqueue(test)).unwrap();
        tx.send(MatchmakerCommand::Enqueue(human)).unwrap();
        let (ack, ack_rx) = tokio::sync::oneshot::channel();
        tx.send(MatchmakerCommand::Resume { ack }).unwrap();
        ack_rx.await.unwrap();
        tokio::time::sleep(Duration::from_millis(700)).await;

        let (test_resolved, _) = outcome(&mut test_rx);
        let (human_resolved, _) = outcome(&mut human_rx);
        assert!(
            test_resolved,
            "the drained AI-only ticket is resolved (vs bot) after resume"
        );
        assert!(
            !human_resolved,
            "the human must not be paired with the AI-only ticket that shared its queue"
        );
    }

    /// A test run must not hold a real player back either: an AI-only arrival is not
    /// "another human queueing" for the recent tier or the humans-first gate, so the
    /// human still gets the plain solo fallback (1 s here) instead of 30-60 s.
    #[tokio::test]
    async fn an_ai_only_arrival_does_not_delay_a_real_players_ai() {
        let test_account = Uuid::new_v4();
        let (tx, _reg) = spawn(config(vec![test_account], 1));
        let (test, _test_rx) = ticket(test_account, true);
        tx.send(MatchmakerCommand::Enqueue(test)).unwrap();
        // Past the 1 s solo fallback, so the test account has left the queue either
        // way and the human cannot simply be paired with it.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let (human, mut human_rx) = ticket(Uuid::new_v4(), true);
        tx.send(MatchmakerCommand::Enqueue(human)).unwrap();
        tokio::time::sleep(Duration::from_millis(2500)).await;

        let (human_resolved, _) = outcome(&mut human_rx);
        assert!(
            human_resolved,
            "the real player was held for a human because a test account had queued"
        );
    }
}

/// A full arena (every `ARENA_MAX_MATCHES` slot taken) answers the player instead of
/// leaving the ticket searching forever ([`capacity`]).
#[cfg(test)]
mod arena_full_tests {
    use super::*;
    use crate::arena::combat::Loadout;
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

    fn config(max: usize, grace_secs: u64) -> ArenaConfig {
        ArenaConfig {
            public_advertise_host: None,
            advertise_host: "127.0.0.1".into(),
            udp_port: 7777,
            max_concurrent_matches: max,
            max_queued_players: 64,
            full_grace_secs: grace_secs,
            // Short fallback: on a NOT-full arena the ticket would resolve at once.
            solo_fallback_secs: 0,
            debug_ghost_user_id: None,
            bot_user_ids: Vec::new(),
            immediate_bot_users: Vec::new(),
            ai_only_users: Vec::new(),
            busy_fallback_secs: 0,
            recent_fallback_secs: 0,
            recent_window_secs: 300,
            bot_delay_min_secs: 0,
            bot_delay_max_secs: 0,
            prefight_cancel_cooldown_secs: 0,
            humans_first_cooldown_secs: 0,
            humans_first_max_wait_secs: 0,
            humans_first_active_cooldown_secs: 0,
            humans_first_active_max_wait_secs: 0,
            active_min_h2h: 0,
            active_window_days: 28,
            reconnect: crate::arena::match_registry::ReconnectPolicy::OFF,
        }
    }

    fn spawn(
        config: ArenaConfig,
        registry: Arc<MatchRegistry>,
    ) -> (UnboundedSender<MatchmakerCommand>, Arc<ActiveTickets>) {
        let (tx, rx) = unbounded_channel::<MatchmakerCommand>();
        let active = Arc::new(ActiveTickets::default());
        tokio::spawn(matchmaker_loop(rx, config, registry, active.clone(), None));
        (tx, active)
    }

    fn enqueue(
        tx: &UnboundedSender<MatchmakerCommand>,
        user_id: Uuid,
    ) -> (Uuid, UnboundedReceiver<MatchmakingMessage>) {
        let ticket_id = Uuid::new_v4();
        let (rms, recv) = unbounded_channel();
        tx.send(MatchmakerCommand::Enqueue(TicketRequest {
            realm: crate::realm::Realm::Real,
            via_vpn: true,
            expected_udp_ip: None,
            ticket_id,
            user_id,
            character_id: None,
            rms: RmsHandle::Direct(rms),
            active: false,
            skill: None,
            fights_ai: true,
            quick_ai: None,
        }))
        .unwrap();
        (ticket_id, recv)
    }

    /// Everything the client has been sent so far: (saw Failed for `tid`, saw Succeeded).
    fn drain(recv: &mut UnboundedReceiver<MatchmakingMessage>, tid: Uuid) -> (bool, bool) {
        let (mut failed, mut succeeded) = (false, false);
        while let Ok(msg) = recv.try_recv() {
            match msg {
                MatchmakingMessage::Failed { ticket_id } if ticket_id == tid => failed = true,
                MatchmakingMessage::Succeeded { .. } => succeeded = true,
                _ => {}
            }
        }
        (failed, succeeded)
    }

    fn occupy_one_slot(registry: &MatchRegistry) {
        assert!(registry.allocate(
            &["psess-occupant".to_string()],
            vec![Loadout::default()],
            Uuid::new_v4(),
        ));
    }

    /// The reported bug: "at capacity — ticket left unresolved", the player searching
    /// until they gave up. Now: held through the grace, then `MatchmakingFailed`.
    #[tokio::test]
    async fn a_ticket_on_a_full_arena_is_answered_after_the_grace_not_left_searching() {
        let registry = MatchRegistry::new(1);
        occupy_one_slot(&registry);
        let (tx, active) = spawn(config(1, 1), registry.clone());
        let user = Uuid::new_v4();
        let (tid, mut recv) = enqueue(&tx, user);

        // Inside the grace: still searching — a slot might free up.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            drain(&mut recv, tid),
            (false, false),
            "refused inside the grace"
        );
        assert_eq!(active.searching_count(), 1);

        // Past the grace: told, and the reservation released so the retry is fresh.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(
            drain(&mut recv, tid),
            (true, false),
            "a ticket on a full arena must get MatchmakingFailed after the grace"
        );
        assert_eq!(
            active.searching_count(),
            0,
            "the refused ticket still holds a reservation"
        );
        let snap = registry.capacity.snapshot();
        assert_eq!(snap.refusals, 1);
        assert_eq!(snap.episodes, 1);
        assert!(snap.full_since_unix.is_some());
        assert_eq!(registry.active_count(), 1, "only the occupant holds a slot");
    }

    /// A momentary fullness bounces nobody: a slot freeing inside the grace lets the
    /// ticket resolve normally (DB-less, the resolution itself ends in the unrenderable-
    /// bot guard's `Failed` — which is why the proof is the refusal counter).
    #[tokio::test]
    async fn a_slot_freeing_inside_the_grace_resolves_the_ticket_without_a_refusal() {
        let registry = MatchRegistry::new(1);
        occupy_one_slot(&registry);
        let (tx, _active) = spawn(config(1, 5), registry.clone());
        let (tid, mut recv) = enqueue(&tx, Uuid::new_v4());

        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(drain(&mut recv, tid), (false, false));
        // The occupant never connects; reclaiming it frees the slot.
        registry.sweep_expired(
            Instant::now()
                + crate::arena::match_registry::CONNECT_DEADLINE
                + Duration::from_secs(35),
        );
        assert_eq!(registry.free_slots(), 1);

        // The loop re-checks every FALLBACK_REEVALUATE (2 s) — well inside the 5 s grace.
        tokio::time::sleep(Duration::from_millis(2600)).await;
        let (resolved, _) = drain(&mut recv, tid);
        assert!(resolved, "the ticket was not resolved once a slot freed");
        assert_eq!(
            registry.capacity.snapshot().refusals,
            0,
            "a player was refused for capacity although a slot freed inside the grace"
        );
        assert_eq!(registry.capacity.snapshot().full_since_unix, None);
    }

    /// Two humans on a full arena are not paired into a match that cannot be allocated
    /// (which used to drop both silently) — both wait out the grace and are told.
    #[tokio::test]
    async fn two_humans_on_a_full_arena_are_both_told_not_silently_dropped() {
        let registry = MatchRegistry::new(1);
        occupy_one_slot(&registry);
        let (tx, active) = spawn(config(1, 1), registry.clone());
        let (ta, mut ra) = enqueue(&tx, Uuid::new_v4());
        let (tb, mut rb) = enqueue(&tx, Uuid::new_v4());

        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(
            active.searching_count(),
            2,
            "a pair was formed on a full arena"
        );

        tokio::time::sleep(Duration::from_millis(1800)).await;
        assert_eq!(drain(&mut ra, ta), (true, false));
        assert_eq!(drain(&mut rb, tb), (true, false));
        assert_eq!(registry.capacity.snapshot().refusals, 2);
    }

    /// `create` on an arena full for at least the grace is refused with the client's
    /// MATCHMAKING_OFFLINE row (503-402-4) — the one with ClientAction ReturnToMainMenu.
    #[test]
    fn create_is_refused_with_503_402_4_once_full_for_the_grace() {
        use actix_web::ResponseError;
        let registry = MatchRegistry::new(1);
        let cfg = config(1, 15);
        let t0 = Instant::now();
        // A free slot: never refused.
        assert!(capacity_refusal(&registry, &cfg, t0).is_none());

        occupy_one_slot(&registry);
        assert!(
            capacity_refusal(&registry, &cfg, t0 + Duration::from_secs(1)).is_none(),
            "a create was refused the moment the arena filled — no grace"
        );
        let full_since = registry.observe_capacity(t0).expect("full");
        let err = capacity_refusal(&registry, &cfg, full_since + Duration::from_secs(15))
            .expect("full for the grace must refuse");
        assert_eq!(err.status_code(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(err.service_id(), 402);
        assert_eq!(err.error_code(), 4);
        assert_eq!(registry.capacity.snapshot().refusals, 1);
    }

    #[test]
    fn a_freed_slot_ends_the_episode_so_the_next_create_queues() {
        let registry = MatchRegistry::new(1);
        let cfg = config(1, 0);
        occupy_one_slot(&registry);
        assert!(capacity_refusal(&registry, &cfg, Instant::now()).is_some());
        registry.sweep_expired(
            Instant::now()
                + crate::arena::match_registry::CONNECT_DEADLINE
                + Duration::from_secs(35),
        );
        assert!(capacity_refusal(&registry, &cfg, Instant::now()).is_none());
        assert_eq!(registry.capacity.snapshot().full_since_unix, None);
        assert_eq!(registry.capacity.snapshot().episodes, 1);
    }
}

/// Tracker #783 (HauDrauf-approved on #827): "AI opponent after a short wait".
/// Opted in, a ticket gets an opponent by its cap — a queued human first, else the
/// AI; opted out, nothing changes. The loop tests use a 1 s cap (the ticket carries
/// it) against ordinary waits of 30 s and more, so the cap is the only thing that
/// can resolve a ticket inside their windows.
#[cfg(test)]
mod quick_ai_tests {
    use super::*;
    use std::time::Duration as StdDuration;

    const CAP: StdDuration = StdDuration::from_secs(1);

    /// A lone player's ordinary wait is 30 s, no randomised bot delay, and the
    /// humans-first gate (60 s, valve 300 s, as on production) on.
    fn config() -> ArenaConfig {
        ArenaConfig {
            solo_fallback_secs: 30,
            busy_fallback_secs: 230,
            recent_fallback_secs: 30,
            recent_window_secs: 300,
            bot_delay_min_secs: 0,
            bot_delay_max_secs: 0,
            prefight_cancel_cooldown_secs: 0,
            immediate_bot_users: Vec::new(),
            ai_only_users: Vec::new(),
            humans_first_cooldown_secs: 60,
            humans_first_max_wait_secs: 300,
            humans_first_active_cooldown_secs: 180,
            humans_first_active_max_wait_secs: 600,
            ..ArenaConfig::from_env()
        }
    }

    fn ticket(
        quick_ai: Option<StdDuration>,
        fights_ai: bool,
        level: i32,
        trophies: i64,
    ) -> (TicketRequest, UnboundedReceiver<MatchmakingMessage>) {
        let (tx, rx) = unbounded_channel();
        (
            TicketRequest {
                realm: crate::realm::Realm::Real,
                ticket_id: Uuid::new_v4(),
                user_id: Uuid::new_v4(),
                character_id: None,
                rms: RmsHandle::Direct(tx),
                via_vpn: false,
                expected_udp_ip: None,
                skill: Some(Skill { level, trophies }),
                active: false,
                fights_ai,
                quick_ai,
            },
            rx,
        )
    }

    /// DB-less, a bot match and a human pair both end in `Failed` from resolve's
    /// guards, so "resolved" (any terminal frame) is the observable.
    async fn resolved(rx: &mut UnboundedReceiver<MatchmakingMessage>, within: StdDuration) -> bool {
        let deadline = tokio::time::Instant::now() + within;
        while let Ok(Some(msg)) = tokio::time::timeout_at(deadline, rx.recv()).await {
            if matches!(
                msg,
                MatchmakingMessage::Failed { .. } | MatchmakingMessage::Succeeded { .. }
            ) {
                return true;
            }
        }
        false
    }

    fn spawn(config: ArenaConfig) -> UnboundedSender<MatchmakerCommand> {
        let (tx, rx) = unbounded_channel::<MatchmakerCommand>();
        tokio::spawn(matchmaker_loop(
            rx,
            config,
            MatchRegistry::new(8),
            Arc::new(ActiveTickets::default()),
            None,
        ));
        tx
    }

    /// The deadline rule at the real 15 s: every longer ordinary wait (busy 230 s,
    /// humans-first 300 s valve, recent 30 s, a 35 s bot delay) is cut to 15 s; a
    /// shorter one (a lone player's 4 s) is kept; the switch off changes nothing.
    #[test]
    fn the_cap_cuts_long_waits_to_fifteen_seconds_and_never_lengthens() {
        let since = Instant::now();
        let cap = crate::arena::quick_ai::cap_for(true);
        let at = |s: u64| since + StdDuration::from_secs(s);
        for ordinary in [230, 300, 600, 30, 35] {
            assert_eq!(quick_ai_deadline(cap, since, at(ordinary)), at(15));
        }
        assert_eq!(quick_ai_deadline(cap, since, at(4)), at(4), "never longer");
        for ordinary in [4, 30, 230, 600] {
            assert_eq!(
                quick_ai_deadline(crate::arena::quick_ai::cap_for(false), since, at(ordinary)),
                at(ordinary),
                "switch off: the ordinary deadline, untouched"
            );
        }
        assert!(!quick_ai_due(cap, since, at(14)));
        assert!(quick_ai_due(cap, since, at(15)));
        assert!(!quick_ai_due(None, since, at(10_000)), "off: never due");
    }

    /// Opted in and alone: the AI comes at the cap, not after the 30 s ordinary wait.
    /// The control (same config, switch off) is still waiting at the same moment.
    #[tokio::test]
    async fn an_opted_in_player_gets_the_ai_at_the_cap() {
        let tx = spawn(config());
        let (quick, mut quick_rx) = ticket(Some(CAP), true, 50, 400);
        tx.send(MatchmakerCommand::Enqueue(quick)).unwrap();
        assert!(
            !resolved(&mut quick_rx, StdDuration::from_millis(700)).await,
            "not before the cap"
        );
        assert!(
            resolved(&mut quick_rx, StdDuration::from_millis(2500)).await,
            "opted in: an opponent (the AI) by the cap"
        );
    }

    #[tokio::test]
    async fn an_opted_out_player_waits_exactly_as_before() {
        let tx = spawn(config());
        let (plain, mut plain_rx) = ticket(None, true, 50, 400);
        tx.send(MatchmakerCommand::Enqueue(plain)).unwrap();
        assert!(
            !resolved(&mut plain_rx, StdDuration::from_millis(3500)).await,
            "opted out: the 30 s ordinary wait is unchanged"
        );
    }

    /// The case Dagmar reported: somebody else was just around, so humans-first holds
    /// everyone for a minute (up to 300 s). An opted-in player is no longer held past
    /// the cap; an opted-out one still is.
    #[tokio::test]
    async fn the_humans_first_hold_does_not_keep_an_opted_in_player_past_the_cap() {
        let tx = spawn(config());
        // Another human queues and leaves: they count as "seen" for 60 s.
        let (other, _other_rx) = ticket(None, true, 50, 400);
        let (other_tid, other_uid) = (other.ticket_id, other.user_id);
        tx.send(MatchmakerCommand::Enqueue(other)).unwrap();
        tokio::time::sleep(StdDuration::from_millis(100)).await;
        tx.send(MatchmakerCommand::Cancel {
            ticket_id: other_tid,
            user_id: other_uid,
        })
        .unwrap();
        tokio::time::sleep(StdDuration::from_millis(100)).await;

        let (plain, mut plain_rx) = ticket(None, true, 50, 400);
        let (quick, mut quick_rx) = ticket(Some(CAP), true, 50, 400);
        // Out of each other's bracket would not matter: they would pair at last call.
        // Queue them apart in time so they are never in the queue together.
        tx.send(MatchmakerCommand::Enqueue(quick)).unwrap();
        assert!(
            resolved(&mut quick_rx, StdDuration::from_millis(2500)).await,
            "opted in: the humans-first hold ends at the cap"
        );
        tx.send(MatchmakerCommand::Enqueue(plain)).unwrap();
        assert!(
            !resolved(&mut plain_rx, StdDuration::from_millis(2500)).await,
            "opted out: still held for a human"
        );
    }

    /// A searching human is preferred: an opted-in player and an opted-out human,
    /// far outside each other's bracket, meet at the opted-in player's cap. Had the
    /// opted-in player been handed a bot, the human — alone, with a 30 s wait and the
    /// humans-first hold — could not have been resolved inside this window.
    #[tokio::test]
    async fn a_queued_human_is_paired_with_an_opted_in_player_before_any_ai() {
        let tx = spawn(config());
        let (quick, mut quick_rx) = ticket(Some(CAP), true, 10, 0);
        let (human, mut human_rx) = ticket(None, true, 90, 2000);
        tx.send(MatchmakerCommand::Enqueue(quick)).unwrap();
        tokio::time::sleep(StdDuration::from_millis(100)).await;
        tx.send(MatchmakerCommand::Enqueue(human)).unwrap();
        assert!(
            !resolved(&mut human_rx, StdDuration::from_millis(500)).await,
            "precondition: out of bracket, so no instant pair"
        );
        assert!(resolved(&mut quick_rx, StdDuration::from_millis(2500)).await);
        assert!(
            resolved(&mut human_rx, StdDuration::from_millis(500)).await,
            "the human was the opted-in player's opponent, not left waiting behind a bot"
        );
    }

    /// Two opted-in players inside the bracket pair the moment the second arrives —
    /// long before either cap — rather than each getting an AI.
    #[tokio::test]
    async fn two_opted_in_players_pair_with_each_other_at_once() {
        let tx = spawn(config());
        let (a, mut rx_a) = ticket(Some(StdDuration::from_secs(5)), true, 50, 400);
        let (b, mut rx_b) = ticket(Some(StdDuration::from_secs(5)), true, 51, 410);
        tx.send(MatchmakerCommand::Enqueue(a)).unwrap();
        tx.send(MatchmakerCommand::Enqueue(b)).unwrap();
        assert!(resolved(&mut rx_a, StdDuration::from_millis(1000)).await);
        assert!(resolved(&mut rx_b, StdDuration::from_millis(1000)).await);
    }

    /// Fight AI off (or an arena event) is a refusal and still wins: alone, an
    /// opted-in ticket with Fight AI off never gets an AI.
    #[tokio::test]
    async fn fight_ai_off_still_means_no_ai() {
        let tx = spawn(config());
        let (t, mut rx) = ticket(Some(CAP), false, 50, 400);
        tx.send(MatchmakerCommand::Enqueue(t)).unwrap();
        assert!(!resolved(&mut rx, StdDuration::from_millis(3000)).await);
    }

    /// The AI an opted-in player gets is the ordinary one: the quick path mints no
    /// bot of its own, it reaches the same `resolve(.., 1)` whose loadout always
    /// carries "(AI)" — pinned here on the no-database path the loop tests take.
    #[tokio::test]
    async fn the_quick_ai_is_the_ordinary_marked_copy() {
        let human = Uuid::new_v4().to_string();
        let bot = load_bot_loadout(
            &None,
            &human,
            Some(Skill {
                level: 50,
                trophies: 400,
            }),
            &config(),
            &RankingConfig::default(),
            Some(400),
            Uuid::new_v4(),
            &std::collections::HashSet::new(),
        )
        .await;
        assert!(
            bot.display_name.ends_with(" (AI)"),
            "got {:?}",
            bot.display_name
        );
        assert!(is_bot_loadout(&bot));
    }
}

/// The new-app world ([`crate::realm`]): a new-app ticket never meets a real one.
#[cfg(test)]
mod realm_separation_tests {
    use super::*;
    use crate::realm::Realm;

    fn cfg() -> ArenaConfig {
        ArenaConfig {
            public_advertise_host: None,
            advertise_host: "127.0.0.1".into(),
            udp_port: 7777,
            max_concurrent_matches: 4,
            max_queued_players: 64,
            full_grace_secs: 15,
            // Long: within the test window nobody is handed a bot, so the only
            // way a ticket resolves is by being paired.
            solo_fallback_secs: 600,
            debug_ghost_user_id: None,
            bot_user_ids: Vec::new(),
            immediate_bot_users: Vec::new(),
            ai_only_users: Vec::new(),
            busy_fallback_secs: 600,
            recent_fallback_secs: 600,
            recent_window_secs: 300,
            bot_delay_min_secs: 0,
            bot_delay_max_secs: 0,
            prefight_cancel_cooldown_secs: 0,
            humans_first_cooldown_secs: 0,
            humans_first_max_wait_secs: 0,
            humans_first_active_cooldown_secs: 0,
            humans_first_active_max_wait_secs: 0,
            active_min_h2h: 0,
            active_window_days: 28,
            reconnect: crate::arena::match_registry::ReconnectPolicy::OFF,
        }
    }

    fn ticket(realm: Realm, rms: UnboundedSender<MatchmakingMessage>) -> TicketRequest {
        TicketRequest {
            realm,
            via_vpn: true,
            expected_udp_ip: None,
            ticket_id: Uuid::new_v4(),
            user_id: Uuid::new_v4(),
            character_id: None,
            rms: RmsHandle::Direct(rms),
            active: false,
            skill: None,
            fights_ai: true,
            quick_ai: None,
        }
    }

    /// Did the pair get RESOLVED within the window? DB-less, a pairing ends in
    /// `Failed` (the paired-match appearance guard: both starter loadouts have an
    /// empty character UUID), so a `Failed` — or a `Succeeded` — means "paired".
    async fn resolved_within(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<MatchmakingMessage>,
        within: Duration,
    ) -> bool {
        let deadline = tokio::time::Instant::now() + within;
        loop {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Some(MatchmakingMessage::Failed { .. }))
                | Ok(Some(MatchmakingMessage::Succeeded { .. })) => return true,
                Ok(Some(_)) => continue,
                _ => return false,
            }
        }
    }

    async fn two_tickets(a: Realm, b: Realm) -> (bool, bool) {
        let (tx, rx) = unbounded_channel::<MatchmakerCommand>();
        tokio::spawn(matchmaker_loop(
            rx,
            cfg(),
            MatchRegistry::new(4),
            Arc::new(ActiveTickets::default()),
            None,
        ));
        let (rms_a, mut recv_a) = unbounded_channel();
        let (rms_b, mut recv_b) = unbounded_channel();
        tx.send(MatchmakerCommand::Enqueue(ticket(a, rms_a)))
            .unwrap();
        tx.send(MatchmakerCommand::Enqueue(ticket(b, rms_b)))
            .unwrap();
        let window = Duration::from_millis(1500);
        let ra = resolved_within(&mut recv_a, window).await;
        let rb = resolved_within(&mut recv_b, window).await;
        (ra, rb)
    }

    #[tokio::test]
    async fn two_real_tickets_are_paired_the_control() {
        assert_eq!(two_tickets(Realm::Real, Realm::Real).await, (true, true));
    }

    #[tokio::test]
    async fn two_new_app_tickets_are_paired_with_each_other() {
        assert_eq!(
            two_tickets(Realm::NewApp, Realm::NewApp).await,
            (true, true)
        );
    }

    #[tokio::test]
    async fn a_new_app_ticket_is_never_paired_with_a_real_one() {
        assert_eq!(
            two_tickets(Realm::NewApp, Realm::Real).await,
            (false, false),
            "both keep waiting: the pools are separate"
        );
    }

    /// Last call (the fallback deadline drops the bracket and takes ANY waiting
    /// human before an AI) must stay inside the lone ticket's world too.
    #[tokio::test]
    async fn last_call_does_not_cross_worlds() {
        let mut c = cfg();
        c.solo_fallback_secs = 1;
        c.busy_fallback_secs = 1;
        c.recent_fallback_secs = 1;
        // Fight AI off on both, so the only thing last call can do is pair.
        let (tx, rx) = unbounded_channel::<MatchmakerCommand>();
        tokio::spawn(matchmaker_loop(
            rx,
            c,
            MatchRegistry::new(4),
            Arc::new(ActiveTickets::default()),
            None,
        ));
        let (rms_a, mut recv_a) = unbounded_channel();
        let (rms_b, mut recv_b) = unbounded_channel();
        let mut a = ticket(Realm::NewApp, rms_a);
        let mut b = ticket(Realm::Real, rms_b);
        a.fights_ai = false;
        b.fights_ai = false;
        tx.send(MatchmakerCommand::Enqueue(a)).unwrap();
        tx.send(MatchmakerCommand::Enqueue(b)).unwrap();
        let window = Duration::from_millis(3500);
        assert!(!resolved_within(&mut recv_a, window).await);
        assert!(!resolved_within(&mut recv_b, Duration::from_millis(200)).await);
    }
}

/// Decision td-board7 (owner, 2026-12-29): the AI roster had nobody at level
/// 10-27, so a mid-level player drew from the widest bracket or the "nearest
/// three" fallback. Copies of real level 11-26 players are added through the
/// "Mimic as AI" route (`script/board7_lowlevel_ai_copies.sh`); these tests pin
/// that such copies (a) carry "(AI)", (b) are copies with their own ids, and
/// (c) are what a level-20 player now draws, at the tightest bracket step.
#[cfg(test)]
mod low_level_ai_copies_tests {
    use super::*;
    use crate::ai_mimic_alt::{ArenaAltAiMimicRequest, apply_arena_alt_ai_mimic};
    use crate::json_db::JsonDbWrapper;
    use diesel_async::{AsyncConnection, SimpleAsyncConnection};

    /// The roster's level shape on production when td-board7 was decided: 40 at
    /// 50+, 8 at 40-49, 4 at 28-34 and 9 below 10 (61 copies).
    const PROD_ROSTER_LEVELS: [u16; 61] = [
        1, 1, 1, 1, 1, 1, 5, 5, 9, 28, 30, 31, 34, 40, 42, 44, 45, 46, 47, 48, 49, 50, 52, 55, 58,
        60, 62, 64, 66, 68, 70, 71, 72, 73, 74, 75, 76, 78, 80, 81, 82, 83, 84, 85, 86, 87, 88, 89,
        90, 91, 92, 93, 94, 95, 96, 97, 98, 99, 100, 100, 100,
    ];
    /// The levels of the copies the script adds (Zyrus .. LtVictory).
    const ADDED_LEVELS: [u16; 8] = [11, 12, 15, 16, 17, 20, 22, 26];

    fn equipped() -> blades_lib::user_data::Loadout {
        let slot = Uuid::parse_str(WEAPON_SLOT).unwrap();
        let item: blades_lib::user_data::SingleEquippedItem =
            serde_json::from_value(serde_json::json!({
                "id": Uuid::new_v4(), "slot": slot, "itemTemplateId": Uuid::new_v4(),
            }))
            .unwrap();
        let mut lo = blades_lib::user_data::Loadout::default();
        lo.equipped_items.0.insert(slot, item);
        lo
    }

    fn row(name: &str, level: u16) -> CharacterDbEntryCharacterWalletInventory {
        let mut c = blades_lib::user_data::CompleteCharacter::default();
        c.name = name.to_string();
        c.level = level;
        let id = Uuid::new_v4();
        CharacterDbEntryCharacterWalletInventory {
            id,
            user_id: Uuid::new_v4(),
            character: JsonDbWrapper(c),
            data: JsonDbWrapper(blades_lib::user_data::CompleteCharacterData {
                customization: serde_json::json!({"CharacterUID": id.to_string()}),
                new_flags: serde_json::json!({}),
                dialog: serde_json::json!({}),
            }),
            wallet: JsonDbWrapper(Default::default()),
            inventory: JsonDbWrapper(blades_lib::user_data::CompleteInventory {
                backpack: Default::default(),
                loadout: equipped(),
                treasury: Default::default(),
                overflow_treasury: Default::default(),
                backpack_version: 1,
                treasury_version: 0,
            }),
            server_state: JsonDbWrapper(Default::default()),
        }
    }

    const LEVEL_20: Skill = Skill {
        level: 20,
        trophies: 0,
    };

    /// Every draw a level-20 player can get (one per gsid seed byte).
    fn draws(rows: &[CharacterDbEntryCharacterWalletInventory]) -> Vec<BotDraw> {
        let candidates: Vec<BotCandidate> = rows.iter().map(candidate_of_row).collect();
        (0u8..=255)
            .map(|b| {
                let mut gsid = [0u8; 16];
                gsid[0] = b;
                pick_bot_index(
                    &candidates,
                    &Uuid::new_v4().to_string(),
                    Some(LEVEL_20),
                    Uuid::from_bytes(gsid),
                )
                .expect("a draw")
            })
            .collect()
    }

    /// Intent (td-board7): before the 8 copies, a level-20 player's draw had to
    /// leave the `comfort_window` band and never met anyone within 5 levels; with
    /// them, every draw is inside the band. Under #945 (`AI_PICK`) the draw does not take the
    /// TIGHTEST window that offers a choice: with no window reaching
    /// `pool_target`, it takes the WIDEST window up to `comfort_window` that
    /// offers `MIN_BOT_POOL` — here ±10, which holds all 8 new copies plus the
    /// level-28 and level-30 ones.
    #[test]
    fn a_level_20_player_left_the_comfort_band_before_and_stays_inside_it_now() {
        let comfort = AI_PICK.comfort_window;
        let gap = |r: &CharacterDbEntryCharacterWalletInventory| {
            (r.character.0.level as i32 - LEVEL_20.level).abs()
        };
        let prod_roster = || -> Vec<_> {
            PROD_ROSTER_LEVELS
                .iter()
                .enumerate()
                .map(|(i, &l)| row(&format!("old{i}"), l))
                .collect()
        };
        let before = prod_roster();
        let mut widest_before = 0;
        for d in draws(&before) {
            let g = gap(&before[d.index]);
            assert!(g > 5, "precondition: nobody within 5 levels, got gap {g}");
            assert_ne!(d.step, Some(BRACKET_STEPS[0]));
            widest_before = widest_before.max(g);
        }
        // Only 28 and 30 sat within ±10 — fewer than MIN_BOT_POOL — so the draw
        // had to widen past the comfort band (±15: levels 5, 5, 28, 30, 31, 34).
        assert!(
            widest_before > comfort,
            "precondition: the draw left the comfort band (widest gap {widest_before})"
        );

        let mut after = prod_roster();
        after.extend(ADDED_LEVELS.iter().map(|&l| row(&format!("new{l}"), l)));
        let mut drawn = std::collections::HashSet::new();
        let mut drawn_new = std::collections::HashSet::new();
        for d in draws(&after) {
            let picked = &after[d.index];
            assert!(
                gap(picked) <= comfort,
                "every draw is now inside the comfort band: {} (level {})",
                picked.character.0.name,
                picked.character.0.level
            );
            assert!(
                d.step.is_some_and(|s| s.0 <= comfort),
                "reported as an in-bracket draw: {:?}",
                d.step
            );
            drawn.insert(picked.id);
            if picked.character.0.name.starts_with("new") {
                drawn_new.insert(picked.id);
            }
        }
        // The new copies are what made the band reachable, and every one of them
        // is in rotation — variety, not one opponent for ever (MIN_BOT_POOL).
        assert_eq!(
            drawn_new.len(),
            ADDED_LEVELS.len(),
            "every new copy is drawn"
        );
        assert!(drawn.len() >= MIN_BOT_POOL, "drew {} distinct", drawn.len());
    }

    const SCHEMA: &str = "
        CREATE TABLE users (id UUID PRIMARY KEY, secret_id UUID UNIQUE NOT NULL, data JSONB NOT NULL);
        CREATE TABLE characters (
            id UUID PRIMARY KEY, user_id UUID NOT NULL UNIQUE REFERENCES users(id),
            character JSONB NOT NULL, data JSONB NOT NULL, inventory JSONB NOT NULL,
            wallet JSONB NOT NULL, town JSONB, server_state JSONB NOT NULL DEFAULT '{}'::jsonb,
            source_alt_uuid UUID);
        CREATE TABLE character_versions (
            id UUID PRIMARY KEY, character_id UUID NOT NULL, user_id UUID NOT NULL,
            source_alt_uuid UUID, name TEXT NOT NULL DEFAULT '', level INTEGER NOT NULL DEFAULT 0,
            character JSONB NOT NULL, data JSONB NOT NULL, inventory JSONB NOT NULL,
            wallet JSONB NOT NULL, town JSONB, server_state JSONB NOT NULL,
            reason TEXT NOT NULL DEFAULT 'import', saved_at BIGINT NOT NULL);
        CREATE TABLE device_bindings (
            device_id TEXT PRIMARY KEY, user_id UUID, last_seen TIMESTAMPTZ NOT NULL DEFAULT now(),
            bound_at TIMESTAMPTZ, active_alt_uuid UUID);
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
            include_str!("../../../migrations/2026-09-12-000000-0000_add_arena_ai_mimics/up.sql"),
            include_str!(
                "../../../migrations/2026-11-16-000000-0000_unique_character_names/up.sql"
            ),
            include_str!(
                "../../../migrations/2026-11-16-000001-0000_unique_names_holder_check/up.sql"
            ),
            include_str!("../../../migrations/2026-11-16-000002-0000_ai_copy_users/up.sql"),
        ] {
            conn.batch_execute(ddl).await.unwrap();
        }
        Some(conn)
    }

    /// A real player's live row holding `alt`, built from the same structs the
    /// matchmaker deserialises, so the copy loads back as a full roster row.
    async fn seed_player(
        conn: &mut AsyncPgConnection,
        name: &str,
        level: u16,
    ) -> (Uuid, Uuid, Uuid) {
        let r = row(name, level);
        let alt = Uuid::new_v4();
        let j = |v: serde_json::Value| v.to_string().replace('\'', "''");
        conn.batch_execute(&format!(
            "INSERT INTO users VALUES ('{u}', '{s}', '{{}}');
             INSERT INTO characters (id, user_id, character, data, inventory, wallet, server_state, source_alt_uuid)
             VALUES ('{id}', '{u}', '{c}', '{d}', '{i}', '{w}', '{{}}', '{alt}');",
            u = r.user_id,
            s = Uuid::new_v4(),
            id = r.id,
            c = j(serde_json::to_value(&r.character.0).unwrap()),
            d = j(serde_json::to_value(&r.data.0).unwrap()),
            i = j(serde_json::to_value(&r.inventory.0).unwrap()),
            w = j(serde_json::to_value(&r.wallet.0).unwrap()),
        ))
        .await
        .unwrap();
        (r.user_id, r.id, alt)
    }

    #[tokio::test]
    async fn the_added_copies_are_marked_copies_a_level_20_player_draws() {
        let Some(mut conn) = fixture().await else {
            eprintln!("SKIP: TEST_DATABASE_URL unset — td-board7 AI copies NOT verified");
            return;
        };
        // One high-level copy already on the roster, as on production.
        let (old_owner, _, old_alt) = seed_player(&mut conn, "Veteran", 90).await;
        apply_arena_alt_ai_mimic(
            &mut conn,
            &[],
            &ArenaAltAiMimicRequest {
                owner_user_id: old_owner,
                alt_uuid: old_alt,
                mimic_user_id: Uuid::new_v4(),
                enabled: true,
            },
        )
        .await
        .unwrap();

        let mut live_ids = std::collections::HashSet::new();
        let mut names = std::collections::HashMap::new();
        for (i, &level) in ADDED_LEVELS.iter().enumerate() {
            let name = format!("Player{i}");
            let (owner, live_id, alt) = seed_player(&mut conn, &name, level).await;
            let before: String = diesel::sql_query(
                "SELECT character::text || data::text || inventory::text AS t FROM characters WHERE id = $1",
            )
            .bind::<diesel::sql_types::Uuid, _>(live_id)
            .get_result::<TextRow>(&mut conn)
            .await
            .unwrap()
            .t;
            let out = apply_arena_alt_ai_mimic(
                &mut conn,
                &[],
                &ArenaAltAiMimicRequest {
                    owner_user_id: owner,
                    alt_uuid: alt,
                    mimic_user_id: Uuid::new_v4(),
                    enabled: true,
                },
            )
            .await
            .unwrap();
            let copy_id = out.character_id.unwrap();
            assert_ne!(copy_id, live_id, "a copy, never the live row");
            let after: String = diesel::sql_query(
                "SELECT character::text || data::text || inventory::text AS t FROM characters WHERE id = $1",
            )
            .bind::<diesel::sql_types::Uuid, _>(live_id)
            .get_result::<TextRow>(&mut conn)
            .await
            .unwrap()
            .t;
            assert_eq!(before, after, "the player's row is untouched");
            live_ids.insert(live_id);
            names.insert(copy_id, (name, level));
        }

        // What the matchmaker loads for the managed roster.
        let roster = load_managed_roster(&mut conn).await.unwrap();
        assert_eq!(roster.len(), ADDED_LEVELS.len() + 1);
        assert!(
            roster.iter().all(|r| !live_ids.contains(&r.id)),
            "no live row is listed"
        );

        let mut seen = std::collections::HashSet::new();
        // #945: no window reaches `pool_target`, so the draw rotates through the
        // widest window up to `comfort_window` (±10) — all 8 copies, never the 90.
        for d in draws(&roster) {
            assert!(
                d.step.is_some_and(|s| s.0 <= AI_PICK.comfort_window),
                "{:?}",
                d.step
            );
            let picked = &roster[d.index];
            let (name, level) = names.get(&picked.id).expect("one of the added copies");
            assert!((*level as i32 - LEVEL_20.level).abs() <= AI_PICK.comfort_window);
            // The copy is an AI-copy account, so every bot path names it "(AI)".
            assert!(
                crate::character_names::is_ai_copy_user(&mut conn, picked.user_id)
                    .await
                    .unwrap()
            );
            let mut lo = loadout_from_row(picked);
            mark_loadout_as_bot(&mut lo);
            assert_eq!(lo.display_name, format!("{name} (AI)"));
            assert!(is_bot_loadout(&lo));
            let profile: serde_json::Value =
                serde_json::from_str(&lo.profile_character_json).unwrap();
            assert_eq!(profile["name"], format!("{name} (AI)"));
            assert_eq!(lo.character_uuid, picked.id.to_string());
            seen.insert(picked.id);
        }
        assert_eq!(
            seen.len(),
            ADDED_LEVELS.len(),
            "every added copy is in rotation"
        );
    }

    #[derive(diesel::QueryableByName)]
    struct TextRow {
        #[diesel(sql_type = diesel::sql_types::Text)]
        t: String,
    }
}
