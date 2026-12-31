//! Match registry — the capacity-bounded table linking matchmaker-issued
//! matches to live UDP peers.
//!
//! A **match** holds up to `capacity` players (1 = solo/bot, 2 = a PvP pair) and
//! one authoritative [`MatchInstance`]. The matchmaker `allocate`s a match
//! (bounded by a `Semaphore` = `ArenaConfig.max_concurrent_matches`), registering
//! the `playerSessionId`(s) it advertises in `MatchmakingSucceeded` against the
//! match's `gameSessionId`. When a client connects over UDP and presents its id,
//! the UDP layer `admit`s it: X25519 ECDH completes and the player joins the
//! match. Inbound game messages drive the shared FSM, whose s2c output is
//! **relayed to whichever player the FSM targets** (self and/or opponent),
//! encrypted under that target's own key. The capacity permit is held for the
//! match's lifetime (released when the last player leaves and the match is dropped).
//!
//! Concurrency: hot state is `std::sync::Mutex<HashMap>` locked only for short,
//! synchronous critical sections — never across an `.await` (the single UDP demux
//! task and the matchmaker task are the only callers). The `Semaphore` is the cap
//! gauge; `try_acquire_owned` gives clean reject-when-full.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use log::{error, info, warn};
use rand::RngExt;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use uuid::Uuid;

use arena_proto::{
    CryptoCtx, STREAM_PLAINTEXT_LEADS, chacha20_legacy_xor, first_opcode_in_plaintext,
    is_game_message_id, reconstruct_plaintext, x25519_public, x25519_shared,
};

use crate::arena::combat::{Loadout, MatchInstance};
use crate::arena::key_submit::KeySubmitter;
use crate::arena::ranking::MatchRankingContext;

/// A match whose clients never finish connecting holds its capacity permit
/// (acquired by the matchmaker in `allocate`); without a sweep that slot leaks
/// until the process restarts — observed 2026-06-16 as the registry stuck
/// "at capacity (2 matches)" after a couple of failed connects. `sweep_expired`
/// reclaims such matches. Conservative first values from the 1–2-player tests
/// (clients that connect do so within seconds of `Succeeded`); easy to tune.
///
/// 30 s, down from 45 (#375). Every client that dials at all does so within ~5 s of
/// `Succeeded` (74 of 74 paired arrivals on prod 2026-10-01..11); the rest of the
/// window only buys a replay over a reconnected rms socket (see
/// `Session::rms_feed`), which the client's 3–10 s reconnect backoff fits inside.
/// Past it the player who DID connect is told the match is off (see
/// [`ReclaimedPeer`]) instead of being left on "Connecting".
pub const CONNECT_DEADLINE: Duration = Duration::from_secs(30); // under-capacity → reclaim
const MATCH_MAX_AGE: Duration = Duration::from_secs(600); // absolute safety net
/// An abandoned (ticket-cancelled) match is still given this long before the sweep
/// takes it. A cancel can cross a `Succeeded` in flight: on 2026-10-01 19:38:03 a
/// client cancelled its 55-second-old ticket in the same second it was paired, then
/// connected two seconds later and played the match. Reclaiming on the cancel alone
/// would have killed that fight.
const ABANDONED_MIN_AGE: Duration = Duration::from_secs(10);
/// How long an address that left a match stays barred from being rebound into a
/// DIFFERENT match (#681). The retail client keeps one ENet CONNECT `data` word for
/// its whole process, so its old match's socket can dial again — seconds after that
/// match ended (prod 2026-11-28: 27 of 37 reconnect rebinds came from a socket the
/// player's previous match had used, all 72–182 s after that match's bind) — and,
/// carrying the same `data` and IP, used to pass for a reconnect into the player's
/// NEW match. Its slot then followed a dead socket and the player stood frozen. A
/// NAT handing the same port back for a genuine reconnect was seen only ~20 min
/// after release (176.60.22.7 cycling 15 ports; both sides played), so a few minutes
/// bars the zombie without touching that.
pub const STALE_SOCKET_TTL: Duration = Duration::from_secs(300);

/// Retail `BGS.Game.Network.Shared.DisconnectReason` values (il2cpp dump.cs,
/// TypeDefIndex 12558), passed as the ENet disconnect `data` so a client that reads
/// it can tell the player why the match ended.
pub mod disconnect_reason {
    /// `DisconnectReason.Timeout`.
    pub const TIMEOUT: u32 = 2;
    /// `DisconnectReason.NotEnoughPlayers` — the opponent never joined. What a retail
    /// game server sent the player left waiting when FlexMatch's other half no-showed.
    pub const NOT_ENOUGH_PLAYERS: u32 = 6;
}

/// A connected peer of a match the sweep just reclaimed, and the
/// [`disconnect_reason`] to disconnect it with.
///
/// Before #375 the sweep dropped the match and forgot its peers: the ENet connection
/// stayed up, nothing was ever sent on it again, and the player who had connected sat
/// on "Connecting" until they killed the game. The serve loop now disconnects these.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReclaimedPeer {
    pub addr: SocketAddr,
    pub reason: u32,
}

/// How long a full match waits for every peer's fighter slot to become
/// **authoritatively** known before it gives up and proceeds on the FIFO admission
/// order (loudly — see [`Match::slot_binding_ready`]).
///
/// Why a wait is needed at all: the round-start identity burst (spawns → avatars →
/// opponent profile) is built per viewer and addressed by FIGHTER SLOT; the registry
/// turns that slot into a peer. On the live ENet path the op-0x38 handshake carries
/// no `playerSessionId` (only a 6-byte conn id + the X25519 pubkey), so the slot is
/// unknown until the client's first identity-bearing message is decrypted. Emitting
/// the burst before then addresses it by admission order, and when admission order
/// differs from ticket order each client is handed the OTHER player's identity — the
/// "the opponent looks like me" bug.
///
/// Why 3 s is enough: the client uploads `PlayerInfo`/`PlayerLoadoutReady` within a
/// few hundred ms of the handshake, and retail's own round-start has ~2 s of slack
/// between `BackendMatchCreated` and the live round on top of the 1 s
/// `MATCH_SETUP_STAGGER` we already spend between the spawns and the avatars.
///
/// Why it is BOUNDED: a client that never sends an identity-bearing message must not
/// be able to wedge a match open forever. Past this window we commit the FIFO order —
/// possibly wrong, but deterministic and self-consistent — and log an `error!`.
const SLOT_BIND_GRACE: Duration = Duration::from_secs(3);

/// Cap on the authenticated source IPs remembered per fighter slot (#506). A phone
/// moves between two or three networks in a match; the cap only bounds memory.
const MAX_SEEN_IPS_PER_SLOT: usize = 8;

/// How long a CONNECT `data` word learned from an authoritative binding (#694)
/// may still bind a later connection to the same account.
///
/// Where the word comes from (libil2cpp RE, 2026-12-03): `NetworkClient.Initialize`
/// (RVA 0x1F7F17C) stores `UnityEngine.Random.Range(int.MinValue, int.MaxValue)`
/// into `_clientUniqueId` (+0x54), and `NetworkClient.Connect` (0x1F7B328) passes
/// that field as the `data` argument of `NetController.ClientStart`. Initialize
/// runs from `PvpClient.Initialize` ← `PvpClientManager.Initialize` — once per
/// arena session — so one phone keeps one random word for every match until it
/// leaves the arena, and the word never travels over HTTP. The server therefore
/// cannot know a word before it has seen it once; it CAN remember whose it was.
/// Prod 2026-11-29..12-03: 357 words bound by a unique ticket IP, none ever seen
/// on two characters. Arena sessions last minutes to an hour; a few hours is
/// comfortably more, and a stale entry can only name an account that is not in
/// the new match (then it is ignored).
const LEARNED_CONNECT_DATA_TTL: Duration = Duration::from_secs(6 * 3600);

/// Bound on remembered CONNECT words (#694). Prod sees well under 100 a day.
const MAX_LEARNED_CONNECT_DATA: usize = 4096;

/// What one ENet CONNECT `data` word is known to belong to (#694).
#[derive(Clone, Copy, Debug)]
struct LearnedConnectData {
    /// The account an authoritative binding put behind this word, or `None` once
    /// two different accounts were seen with it (a collision — never trusted).
    account: Option<Uuid>,
    learned_at: Instant,
}

/// The registry-wide CONNECT-word memory, shared with every [`Match`] so a
/// binding can teach it at the moment it is made. Lock order: taken while the
/// `matches` lock is held, never held while taking another lock.
type ConnectDataMemory = Arc<Mutex<HashMap<u32, LearnedConnectData>>>;

/// Remember that `data` belongs to `account` (#694). A word claimed by a second
/// account is poisoned rather than overwritten.
fn learn_connect_data(memory: &ConnectDataMemory, data: u32, account: Uuid, now: Instant) {
    if data == 0 {
        return;
    }
    let mut words = memory.lock().unwrap();
    words.retain(|_, w| now.saturating_duration_since(w.learned_at) < LEARNED_CONNECT_DATA_TTL);
    if let Some(w) = words.get_mut(&data) {
        if w.account.is_some() && w.account != Some(account) {
            warn!(
                "match registry: ENet CONNECT data {data:#010x} was bound to account {:?} and \
                 now to {account}; it will no longer identify anyone",
                w.account
            );
            w.account = None;
        }
        w.learned_at = now;
        return;
    }
    if words.len() >= MAX_LEARNED_CONNECT_DATA
        && let Some(oldest) = words
            .iter()
            .min_by_key(|(_, w)| w.learned_at)
            .map(|(&k, _)| k)
    {
        words.remove(&oldest);
    }
    words.insert(
        data,
        LearnedConnectData {
            account: Some(account),
            learned_at: now,
        },
    );
}

/// The account `data` is known to belong to, if any (#694).
fn learned_connect_data_account(
    memory: &ConnectDataMemory,
    data: u32,
    now: Instant,
) -> Option<Uuid> {
    if data == 0 {
        return None;
    }
    let words = memory.lock().unwrap();
    let w = words.get(&data)?;
    (now.saturating_duration_since(w.learned_at) < LEARNED_CONNECT_DATA_TTL)
        .then_some(w.account)
        .flatten()
}

/// How the registry treats a human peer that drops out of a live match (#506).
///
/// Tracker #506 (HauDrauf, 2026-11-13 10:34 UTC, match edceb0b5): his phone left
/// mobile data for Wi-Fi at fight start. The ENet peer from 109.42.48.34 dropped,
/// the match had no other human, so it was removed the same instant, and the
/// client's reconnect from 62.157.57.164 (same CONNECT data `0xd35d8a97`) one
/// moment later had nothing to join. #430's resume needed the same IP and a
/// match that still existed.
///
/// `grace`: keep the dropped player's slot (crypto, fighter slot, CONNECT data)
/// parked for this long instead of conceding at once. `None` = concede on drop.
///
/// `new_ip`: also accept a reconnect from a DIFFERENT IP, but only when it carries
/// the slot's ENet CONNECT data AND the slot's account has made an authenticated
/// HTTP request from that IP during this match (its matchmaking ticket counts).
/// That is the identity the server can actually check: the reconnecting ENet peer
/// sends nothing but its CONNECT data, and HauDrauf's ticket came from the very
/// Wi-Fi address his reconnect came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReconnectPolicy {
    pub grace: Option<Duration>,
    pub new_ip: bool,
}

impl ReconnectPolicy {
    /// Pre-#506 behaviour: concede on drop, same-IP resume only.
    pub const OFF: Self = Self {
        grace: None,
        new_ip: false,
    };

    /// `ARENA_RECONNECT_NEW_IP` (default on; `0`/`false`/`no`/`off` restores the
    /// pre-#506 behaviour entirely) and `ARENA_RECONNECT_GRACE_SECS` (default 20;
    /// `0` = no parking, the match still has to be alive for a reconnect).
    pub fn from_env_values(switch: Option<&str>, grace_secs: Option<&str>) -> Self {
        let on = switch.is_none_or(|v| {
            !matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            )
        });
        if !on {
            return Self::OFF;
        }
        let secs = grace_secs
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(20);
        Self {
            grace: (secs > 0).then(|| Duration::from_secs(secs)),
            new_ip: true,
        }
    }
}

/// A connected player within a match: its peer address + the agreed crypto.
struct PlayerConn {
    addr: SocketAddr,
    #[allow(dead_code)]
    player_session_id: String,
    crypto: CryptoCtx,
    /// Last carrier / nested UserMessage GameMessageId observed from this client.
    /// These are intentionally kept in-memory only and exposed solely through the
    /// token-gated debug route; they make a client stuck at "Setting Up" distinguishable
    /// from a server that merely advanced without the client.
    last_carrier: Option<u8>,
    last_user_message_gmid: Option<u8>,
    last_match_state_ack: Option<String>,
    /// Number of cryptographically-proven mobile source-port migrations in this
    /// match. A rebind resets ENet reliability, so the current replicated MatchState
    /// has to be replayed on the replacement peer.
    rebind_count: u32,
    /// Smoothed ENet RTT for this live peer. Stored on the connection until the
    /// authoritative fighter slot is known, then mirrored into the combat instance.
    rtt_ewma: Option<Duration>,
    /// The ENet CONNECT `data` this connection opened with (see
    /// `MatchRegistry::connect_data`). `None` on the psid harness path, which has
    /// no ENet connect.
    connect_data: Option<u32>,
    /// Set when this player's ENet peer dropped and its slot is parked for a
    /// reconnect (#506, see [`ReconnectPolicy`]). A parked player stays in
    /// `players` (its slot, crypto and CONNECT data are what a reconnect resumes)
    /// but not in `addr_index`; frames addressed to it go nowhere.
    dropped_at: Option<Instant>,
}

/// A live match: up to `capacity` players sharing one authoritative instance and
/// one capacity permit (released when the match is dropped — i.e. last player out).
struct Match {
    game_session_id: Uuid,
    /// Allocation order — `admit_connection` (the real op-0x38 handshake carries
    /// no playerSessionId on the wire) FIFO-binds a connection to the oldest
    /// match with a free slot.
    order: u64,
    capacity: usize,
    players: Vec<PlayerConn>,
    instance: MatchInstance,
    /// When `allocate` reserved this match — `sweep_expired` reclaims abandoned
    /// matches (clients never connected) so their capacity permit can't leak.
    created_at: Instant,
    /// Did every slot fill at least once?
    ///
    /// `sweep_expired`'s under-capacity rule is meant for a match nobody joined.
    /// Without this flag it also fires on a match IN PROGRESS whose peer dropped —
    /// deleting a live match out from under the player still in it, who is then
    /// stranded in an arena the server no longer ticks. Once a match has filled,
    /// "under capacity" means someone LEFT, which is not the leak the sweep exists
    /// to plug; MATCH_MAX_AGE and the empty-match path still bound its lifetime.
    reached_capacity: bool,
    /// A player of this not-yet-full match abandoned its ticket (cancel), so nobody is
    /// coming: the next sweep reclaims it without waiting out [`CONNECT_DEADLINE`].
    abandoned: bool,
    _permit: OwnedSemaphorePermit,
    /// `playerSessionId → fighter slot` — populated at allocation so that when the
    /// client's encrypted PlayerInfo (op20) arrives, we can bind its peer address to
    /// the correct fighter slot (rather than the FIFO admission order, which may not
    /// match ticket order — see arena-multiplayer Bug 4 / slot inversion).
    /// Example: psids[0] = Flappety's psid → slot 0, psids[1] = WolfWalker's psid → slot 1.
    psid_to_slot: HashMap<String, usize>,
    /// Trusted HTTP-ingress source address → ticket/fighter slot. Only unique
    /// addresses are retained; two clients behind one NAT remain ambiguous and use
    /// a later identity-bearing frame rather than being guessed here.
    expected_ip_to_slot: HashMap<IpAddr, usize>,
    /// Account (`users.id`) of each ticket/fighter slot, when the matchmaker said
    /// (#506). Bots have no entry.
    slot_accounts: Vec<Option<Uuid>>,
    /// Source IPs from which each slot's account made an authenticated request
    /// during this match, seeded with its matchmaking ticket's ingress IP (#506).
    /// A reconnect from a NEW IP is only accepted from one of these.
    slot_seen_ips: Vec<Vec<IpAddr>>,
    /// `peer address → fighter slot` — the **authoritative** addressing table, in both
    /// directions (inbound sender resolution and outbound target resolution). Populated
    /// as early as each path allows:
    ///   - [`admit`](MatchRegistry::admit) — immediately, from the presented psid;
    ///   - [`admit_connection`](MatchRegistry::admit_connection) — immediately when the
    ///     match has a single peer slot (only one possible assignment), otherwise by
    ///     elimination or from the first identity-bearing c2s frame
    ///     (`PlayerInfo`/`PlayerLoadoutReady`) in `handle_live_user_data`;
    ///   - as a bounded last resort, from the FIFO admission order after
    ///     [`SLOT_BIND_GRACE`] (logged as an error — see `slot_binding_ready`).
    ///
    /// Nothing that carries player IDENTITY may be addressed before this is complete;
    /// `tick_matches` holds the round-start burst until it is.
    peer_to_slot: HashMap<SocketAddr, usize>,
    /// First tick at which this match was full (`players.len() == capacity`) — the
    /// start of the [`SLOT_BIND_GRACE`] window. Set from the TICK clock (not
    /// wall-clock) so the deadline is deterministic under a virtual clock.
    full_at: Option<Instant>,
    /// Log-once latch: the grace window expired and we committed the FIFO order.
    fallback_logged: bool,
    /// Log-once latch: a frame had to be addressed with no authoritative binding.
    misaddress_logged: bool,
    /// The registry's CONNECT-word memory (#694): every authoritative binding
    /// teaches it the peer's word → the slot's account.
    connect_data_memory: ConnectDataMemory,
    /// First moment this match was seen decided (a winner set), i.e. past its final
    /// round. The anchor for the #871 post-match inbound log.
    decided_at: Option<Instant>,
}

impl Match {
    /// A fresh #871 post-match record for the peer at `addr`, named by its
    /// authoritative fighter slot (and that slot's account / character).
    fn post_match_peer(&self, addr: &SocketAddr) -> PostMatchPeer {
        let slot = self.peer_to_slot.get(addr).copied();
        PostMatchPeer {
            game_session_id: self.game_session_id,
            slot,
            account: slot.and_then(|s| self.slot_accounts.get(s).copied().flatten()),
            character_uuid: slot
                .map(|s| self.instance.fighter_character_uuid(s).to_string())
                .unwrap_or_default(),
            decided_at: self.decided_at,
            finished_at: None,
            crypto: None,
            logged: 0,
            cap_noted: false,
            loadout_noted: false,
        }
    }

    /// Latch the moment the match is first seen decided (#871).
    fn note_decided(&mut self, now: Instant) {
        if self.decided_at.is_none() && self.instance.is_decided() {
            self.decided_at = Some(now);
        }
    }

    /// An authoritative binding of `peer` to `slot` was just made: remember that
    /// the peer's ENet CONNECT word belongs to the slot's account (#694). Never
    /// called for the FIFO fallback, which is a guess.
    fn learn_connect_data(&self, peer: SocketAddr, slot: usize) {
        let Some(data) = self
            .players
            .iter()
            .find(|p| p.addr == peer)
            .and_then(|p| p.connect_data)
        else {
            return;
        };
        let Some(account) = self.slot_accounts.get(slot).copied().flatten() else {
            return;
        };
        learn_connect_data(&self.connect_data_memory, data, account, Instant::now());
    }

    /// The one still-unbound fighter slot held by `account`, if exactly one slot
    /// of this match is that account's (#694).
    fn free_slot_of_account(&self, account: Uuid) -> Option<usize> {
        let mut slots = (0..self.capacity)
            .filter(|&s| self.slot_accounts.get(s).copied().flatten() == Some(account));
        let slot = slots.next()?;
        if slots.next().is_some() || self.peer_to_slot.values().any(|&b| b == slot) {
            return None;
        }
        Some(slot)
    }

    /// Has the account holding `player`'s fighter slot made an authenticated
    /// request from `ip` during this match (#506)? False for a slot with no known
    /// account or no authoritative fighter binding.
    fn slot_account_seen_at(&self, player: &PlayerConn, ip: IpAddr) -> bool {
        let Some(&slot) = self.peer_to_slot.get(&player.addr) else {
            return false;
        };
        self.slot_accounts.get(slot).copied().flatten().is_some()
            && self
                .slot_seen_ips
                .get(slot)
                .is_some_and(|seen| seen.contains(&ip))
    }

    /// Whether this reservation may still accept a brand-new ENet connection.
    ///
    /// A match that filled once is never a matchmaking target again. After one
    /// player leaves it intentionally remains alive long enough to deliver the
    /// concession/result walk to the survivor, but its vacant peer slot is not a
    /// lobby seat. Admitting a re-queued client there mixes the previous match's
    /// crypto/state with the new ticket and strands the client at "Setting Up".
    fn accepts_new_connection(&self) -> bool {
        !self.reached_capacity
            && self.instance.is_connecting()
            && self.players.len() < self.capacity
    }

    /// True once every connected peer has an authoritative fighter slot (and the
    /// match is actually full — a half-connected match is the connect gate's problem,
    /// not this one's).
    fn all_slots_bound(&self) -> bool {
        self.players.len() >= self.capacity
            && self
                .players
                .iter()
                .all(|p| self.peer_to_slot.contains_key(&p.addr))
    }

    /// Bind `peer` to fighter `slot`. Idempotent. A **conflicting** re-bind is refused
    /// and logged as an error: once frames have gone out under a mapping, silently
    /// swapping a peer's identity mid-match is strictly worse than the original
    /// mistake. `how` names the evidence, for the log.
    ///
    /// The evidence names WHO the peer is (ticket IP, playerSessionId, a CONNECT
    /// word already learned), so the binding also teaches the CONNECT-word memory
    /// (#694). See [`Self::bind_slot_without_identity`] for the one that does not.
    fn bind_slot(&mut self, peer: SocketAddr, slot: usize, how: &str) -> bool {
        let bound = self.bind_slot_inner(peer, slot, how);
        if bound {
            self.learn_connect_data(peer, slot);
        }
        bound
    }

    /// [`Self::bind_slot`] for evidence about the SLOT only (a single-peer match has
    /// one possible slot, whoever connected): it must not teach the CONNECT-word
    /// memory that this peer is that slot's account.
    fn bind_slot_without_identity(&mut self, peer: SocketAddr, slot: usize, how: &str) -> bool {
        self.bind_slot_inner(peer, slot, how)
    }

    fn bind_slot_inner(&mut self, peer: SocketAddr, slot: usize, how: &str) -> bool {
        match self.peer_to_slot.get(&peer) {
            Some(&existing) if existing == slot => return false, // already known
            Some(&existing) => {
                error!(
                    "match registry: match {} — peer {peer} is bound to fighter slot {existing} \
                     but {how} says slot {slot}. REFUSING the re-bind (frames already sent used \
                     the old mapping). Identity addressing for this match is UNTRUSTWORTHY.",
                    self.game_session_id
                );
                return false;
            }
            None => {}
        }
        if let Some((holder, _)) = self.peer_to_slot.iter().find(|&(_, &s)| s == slot) {
            error!(
                "match registry: match {} — fighter slot {slot} is already held by peer {holder}; \
                 refusing to also bind {peer} ({how}).",
                self.game_session_id
            );
            return false;
        }
        self.peer_to_slot.insert(peer, slot);
        if let Some(rtt) = self
            .players
            .iter()
            .find(|p| p.addr == peer)
            .and_then(|p| p.rtt_ewma)
        {
            self.instance.set_slot_rtt(slot, rtt);
        }
        info!(
            "match registry: match {} — peer {peer} → fighter slot {slot} ({how}) [{}/{} bound]",
            self.game_session_id,
            self.peer_to_slot.len(),
            self.capacity,
        );
        self.bind_by_elimination();
        true
    }

    /// N peers, N fighter slots: once N−1 are bound the last one is determined. This
    /// is what lets a 2-player live-ENet match bind BOTH peers off a single identity
    /// message (or off the one peer whose psid we happened to learn).
    fn bind_by_elimination(&mut self) {
        if self.players.len() < self.capacity {
            return; // an unadmitted peer could still claim the free slot
        }
        let unbound: Vec<SocketAddr> = self
            .players
            .iter()
            .map(|p| p.addr)
            .filter(|a| !self.peer_to_slot.contains_key(a))
            .collect();
        if unbound.len() != 1 {
            return;
        }
        let free: Vec<usize> = (0..self.capacity)
            .filter(|s| !self.peer_to_slot.values().any(|&b| b == *s))
            .collect();
        if free.len() != 1 {
            return;
        }
        // Not taught to the CONNECT-word memory (#694): elimination knows the slot
        // only if this peer really belongs to this match, and the match was picked
        // by IP or allocation order — not by anything that names the peer.
        self.peer_to_slot.insert(unbound[0], free[0]);
        info!(
            "match registry: match {} — peer {} → fighter slot {} (by elimination: last free slot) \
             [{}/{} bound]",
            self.game_session_id,
            unbound[0],
            free[0],
            self.peer_to_slot.len(),
            self.capacity,
        );
    }

    /// May the round-start identity burst be emitted yet?
    ///
    /// `true` when every peer's fighter slot is authoritative — or when the bounded
    /// [`SLOT_BIND_GRACE`] has expired, in which case we commit the FIFO admission
    /// order (so the match proceeds rather than hanging) and shout about it.
    fn slot_binding_ready(&mut self, now: Instant) -> bool {
        // A single-peer match (solo / vs-bot) has exactly one possible assignment, so
        // admission order cannot be wrong. Nothing to wait for.
        if self.capacity <= 1 || self.all_slots_bound() {
            return true;
        }
        if self.players.len() < self.capacity {
            // Not everyone has even connected — the engine's own
            // `connected >= expected_peers` gate owns this case; don't start the clock.
            return false;
        }
        let full_at = *self.full_at.get_or_insert(now);
        if now.saturating_duration_since(full_at) < SLOT_BIND_GRACE {
            return false;
        }
        if !self.fallback_logged {
            self.fallback_logged = true;
            let unbound: Vec<SocketAddr> = self
                .players
                .iter()
                .map(|p| p.addr)
                .filter(|a| !self.peer_to_slot.contains_key(a))
                .collect();
            error!(
                "match registry: match {} — no identity-bearing frame (PlayerInfo/PlayerLoadoutReady) \
                 from {unbound:?} within {:?} of the match filling up. Proceeding on the FIFO \
                 ADMISSION ORDER so the match cannot hang — but if admission order ≠ ticket order \
                 these players' identities are SWAPPED (each sees the opponent wearing its own \
                 appearance). psid_to_slot = {:?}, bound so far = {:?}",
                self.game_session_id, SLOT_BIND_GRACE, self.psid_to_slot, self.peer_to_slot,
            );
        }
        self.commit_fifo_binding();
        true
    }

    /// Last-resort: write the FIFO admission order into `peer_to_slot`, preserving any
    /// binding already established. Making it explicit (rather than leaving peers
    /// unbound and re-deriving FIFO per frame) keeps the whole match self-consistent
    /// and makes a later contradicting `PlayerInfo` a loud conflict instead of a
    /// silent mid-match identity swap.
    fn commit_fifo_binding(&mut self) {
        let addrs: Vec<SocketAddr> = self.players.iter().map(|p| p.addr).collect();
        let mut taken: std::collections::HashSet<usize> =
            self.peer_to_slot.values().copied().collect();
        for (i, addr) in addrs.into_iter().enumerate() {
            if self.peer_to_slot.contains_key(&addr) {
                continue;
            }
            let slot = if i < self.capacity && !taken.contains(&i) {
                i
            } else {
                match (0..self.capacity).find(|s| !taken.contains(s)) {
                    Some(s) => s,
                    None => continue,
                }
            };
            taken.insert(slot);
            self.peer_to_slot.insert(addr, slot);
        }
    }

    /// Resolve an engine target FIGHTER SLOT to a connected peer address.
    ///
    /// The authoritative `peer_to_slot` map is the only correct answer. `None` for a
    /// slot with no peer is normal and silent (a bot fighter, or an opponent who has
    /// not connected — UDP-correct to drop). Falling back to the FIFO index for a slot
    /// that *does* have a peer is a **correctness violation**, so it is logged as an
    /// error (once per match, since it would otherwise repeat every frame).
    fn peer_for_slot(&mut self, slot: usize) -> Option<SocketAddr> {
        if let Some((addr, _)) = self.peer_to_slot.iter().find(|&(_, &s)| s == slot) {
            return Some(*addr);
        }
        // Once any peer has been authoritatively placed, a missing slot means that
        // fighter has no connected peer (a bot, not-yet-connected opponent, or a
        // departed player). `players` is compacted on departure, so indexing that
        // vector by fighter slot can otherwise redirect the departed slot's frames to
        // the survivor. That produces duplicate/conflicting result-state updates and
        // can strand the survivor instead of returning it to the lobby.
        if !self.peer_to_slot.is_empty() {
            return None;
        }
        let fallback = self.players.get(slot)?.addr;
        if !self.misaddress_logged {
            self.misaddress_logged = true;
            error!(
                "match registry: match {} — fighter slot {slot} has NO authoritative peer binding; \
                 addressing it by FIFO admission index → {fallback}. If admission order ≠ ticket \
                 order this frame is going to the WRONG player. peer_to_slot = {:?}, FIFO = {:?}",
                self.game_session_id,
                self.peer_to_slot,
                self.players.iter().map(|p| p.addr).collect::<Vec<_>>(),
            );
        }
        Some(fallback)
    }
}

pub struct MatchRegistry {
    semaphore: Arc<Semaphore>,
    pending: Mutex<HashMap<String, Uuid>>, // player_session_id -> game_session_id
    matches: Mutex<HashMap<Uuid, Match>>,  // game_session_id -> Match
    addr_index: Mutex<HashMap<SocketAddr, Uuid>>, // connected peer -> its match
    /// The ENet CONNECT `data` word each connected address presented (#430). The
    /// retail client puts a per-process value there and keeps it across its own
    /// mid-match transport reconnects (s257: one value on all 13 connections of a
    /// session, while the 6 bytes after `BE 38` are a constant shared by every
    /// client). Held here from the ENet Connect event until op-0x38 admission
    /// copies it onto the [`PlayerConn`]; dropped when the address disconnects.
    connect_data: Mutex<HashMap<SocketAddr, u32>>,
    /// #506 reconnect policy (grace parking + new-IP resume).
    reconnect: ReconnectPolicy,
    /// Set when an account sighting added a new IP to a live slot, so the ENet
    /// thread re-checks connected-but-unbound peers once (see
    /// [`MatchRegistry::recheck_reconnects`]).
    reconnect_recheck: std::sync::atomic::AtomicBool,
    next_order: std::sync::atomic::AtomicU64, // monotonic match-allocation order
    pub max_matches: usize,
    /// "Every slot is taken" episodes and the players they turned away
    /// ([`crate::arena::capacity`]). Read through [`MatchRegistry::observe_capacity`]
    /// so the episode always reflects the live permit count.
    pub capacity: crate::arena::capacity::CapacityWatch,
    /// When set, every admitted peer's per-match (key, nonce) is fire-and-forget
    /// POSTed to the capture platform so OUR-server matches become decryptable
    /// (see [`key_submit`](crate::arena::key_submit)). `None` in tests / when
    /// submission is disabled — then admit is unchanged.
    key_submitter: Option<Arc<KeySubmitter>>,
    /// **DEBUG/experimental** packet-injection queue (see
    /// [`crate::arena::debug_inject`]). Actix debug routes push raw decrypted s2c
    /// `user_data` here; the ENet serve loop drains it each tick via
    /// [`drain_debug_injections`](Self::drain_debug_injections), encrypting each
    /// under the TARGET peer's `CryptoCtx`. Empty + untouched in normal operation.
    debug_inject_queue: Mutex<Vec<DebugInjection>>,
    /// **DEBUG (`ARENA_DEBUG_HOLD`).** When set, `sweep_expired` will NOT reclaim a
    /// match for being under-capacity (a solo peer with no opponent) or for max-age
    /// — a single connected peer persists during the bounded debug window so we can
    /// hold it at the round-start and hand-inject s2c frames. A real ENet disconnect
    /// still removes the peer (`remove`), and expiry restores the sweep. OFF (false)
    /// in normal operation.
    debug_hold: bool,
    /// Monotonic end of a production hold. `None` is used only by the test-only
    /// forced hold constructor.
    debug_hold_expires_at: Option<Instant>,
    /// When the most recent human-vs-human match (two peer slots, both of which
    /// connected) left the registry — finished, swept, or emptied. The matchmaker's
    /// one-wait rule (#887) keeps AI fallback closed for
    /// `ArenaConfig::recent_window_secs` after this (one-wait rule, #887).
    last_pvp_end: Mutex<Option<Instant>>,
    /// When each recently retired match left the registry, by game session id —
    /// any match, bot or human. The matchmaker knows who played in which match, so
    /// this is how it learns when another player's fight ended (the one-wait rule: their
    /// end starts the cooldown). Pruned to the last hour.
    ended: Mutex<HashMap<Uuid, Instant>>,
    /// #871 diagnostics: per-address state for peers whose match is past its final
    /// round (decided, then retired as `Finished`), so their inbound frames can be
    /// logged — opcode and length only — until the ENet disconnect completes. The
    /// retired entries keep the peer's key so a frame that arrives after the match
    /// left the registry can still be named. Pruned after [`POST_MATCH_MEMORY`].
    /// Lock order: taken after `matches`, never the other way round.
    post_match: Mutex<HashMap<SocketAddr, PostMatchPeer>>,
    /// Which match each address last belonged to, and when it was bound to or
    /// released from it (#681). A reconnect rebind into another match is refused
    /// while that match still exists or for [`STALE_SOCKET_TTL`] after the address
    /// left it. Lock order: always taken last, never held while taking another.
    addr_owner: Mutex<HashMap<SocketAddr, (Uuid, Instant)>>,
    /// For a connected address whose ENet CONNECT arrived while it was still a
    /// stale socket of match X (see `addr_owner`): X, for as long as that ENet peer
    /// lives. The CONNECT is what decides; a zombie peer that idles past the TTL and
    /// is retried by [`MatchRegistry::recheck_reconnects`] stays refused (#681).
    /// Cleared when the address is admitted or rebound, dropped with `connect_data`.
    /// Lock order: a leaf, like `addr_owner`.
    connect_bar: Mutex<HashMap<SocketAddr, Uuid>>,
    /// ENet CONNECT `data` word → the account an authoritative binding put behind
    /// it (#694). Lets two phones on one public IP be told apart in their next
    /// matches of the same arena session (see [`LEARNED_CONNECT_DATA_TTL`]).
    connect_data_memory: ConnectDataMemory,
    /// #924: a NEW-IP address whose first ciphertext frame proved a slot (same
    /// CONNECT `data`, valid plaintext under the slot's key) → (match, the slot's
    /// address at the time, that frame). A second consecutive proven frame for the
    /// same slot completes the rebind; any refused frame clears the entry. Dropped
    /// with `connect_data`. Lock order: a leaf.
    cross_ip_pending: Mutex<HashMap<SocketAddr, (Uuid, SocketAddr, Vec<u8>)>>,
}

/// **DEBUG/experimental.** One queued packet injection: raw decrypted s2c
/// `user_data` (`0xBE ‖ MessageType ‖ body`) to encrypt under the target peer(s)'
/// key and send. `target` selects which connected peer(s) in the match receive it.
pub struct DebugInjection {
    pub gsid: Uuid,
    pub target: DebugTarget,
    pub plaintext: Vec<u8>,
}

/// **DEBUG.** Which connected peer(s) of a match an injection targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DebugTarget {
    /// A single slot (0 = first-admitted peer, 1 = second).
    Slot(usize),
    /// Every connected peer in the match.
    Both,
}

/// **DEBUG.** A snapshot of one live match + its peers, for the
/// `/arena/debug/peers` listing. Read-only; built under the registry lock.
pub struct DebugMatchView {
    pub game_session_id: Uuid,
    pub order: u64,
    pub capacity: usize,
    pub phase: &'static str,
    pub match_state: u8,
    pub setup_step: usize,
    pub peers: Vec<DebugPeerView>,
}

/// **DEBUG.** One connected peer within a [`DebugMatchView`].
pub struct DebugPeerView {
    pub slot: usize,
    pub addr: SocketAddr,
    pub player_session_id: String,
    /// Character display name from the fighter's loadout (empty if unknown).
    pub character_name: String,
    /// Hex of the 8-byte ChaCha20 nonce this peer's s2c stream uses. The cipher
    /// resets the counter to 0 **per command** (spec §4) — there is no stateful
    /// send-nonce counter; every frame (both directions) is encrypted under this
    /// fixed (key, nonce) at counter 0, so an injected frame can never desync the
    /// stream. Exposed here as the per-peer crypto identity, not a running counter.
    pub nonce_hex: String,
    pub last_carrier: Option<u8>,
    pub last_user_message_gmid: Option<u8>,
    pub last_match_state_ack: Option<String>,
    pub rebind_count: u32,
}

/// A cryptographically-proven mobile peer migration plus the authoritative state
/// frames that the replacement ENet generation must receive. The old generation's
/// reliable queue cannot follow the new PeerID, so relying on ENet retransmission
/// alone leaves Unity parked at the last MatchState it saw.
pub struct EncryptedPeerRebind {
    pub old_addr: SocketAddr,
    pub replay: Vec<(u8, Vec<u8>)>,
    /// Earlier ciphertext frames from the new address that were held back until
    /// the rebind was proven (#924: the first of the two frames a cross-IP rebind
    /// needs). The caller processes them, in order, before the triggering frame.
    pub held: Vec<Vec<u8>>,
}

/// **DEBUG.** What one injected frame produced: the peer it was sent to and the
/// ciphertext length (== plaintext length — XOR preserves length).
pub struct DebugInjectResult {
    pub slot: usize,
    pub addr: SocketAddr,
    pub nonce_hex: String,
    pub ciphertext_len: usize,
}

/// How long [`MatchRegistry::match_ended_at`] remembers a retired match.
const ENDED_MEMORY: Duration = Duration::from_secs(3600);

/// #871: at most this many post-match inbound lines per peer per match, so a chatty
/// client cannot flood journald.
pub(crate) const POST_MATCH_LOG_CAP: u32 = 50;

/// #871: how long a post-match peer is remembered after its match was decided or
/// retired. Comfortably past the ~13 s ENet timeout that follows `disconnect_later`.
const POST_MATCH_MEMORY: Duration = Duration::from_secs(60);

/// #871: one peer of a match that is past its final round. See
/// `MatchRegistry::post_match`.
struct PostMatchPeer {
    game_session_id: Uuid,
    slot: Option<usize>,
    account: Option<Uuid>,
    character_uuid: String,
    decided_at: Option<Instant>,
    /// Set when the match reached `Finished` and left the registry.
    finished_at: Option<Instant>,
    /// The peer's key, kept once the match is retired so later frames can be named.
    crypto: Option<CryptoCtx>,
    logged: u32,
    cap_noted: bool,
    loadout_noted: bool,
}

impl PostMatchPeer {
    fn anchor(&self) -> Option<Instant> {
        self.finished_at.or(self.decided_at)
    }
}

/// What the #871 post-match inbound path did with one frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostMatchNote {
    /// The INFO line was written (false once the per-peer cap is reached).
    pub logged: bool,
    /// The frame was a loadout op (op36/op56/op61) and its one-off line was written.
    pub loadout_logged: bool,
    pub gmid: Option<u8>,
}

/// Loadout-flow GameMessageIds whose arrival after match end #871 wants called out.
fn is_loadout_gmid(gmid: Option<u8>) -> bool {
    use arena_proto::GameMessageId as G;
    matches!(
        gmid.and_then(G::from_u8),
        Some(
            G::PlayerLoadoutReady
                | G::LoadoutClientBackendSynchronized
                | G::EquipAbilitiesAndConsumables
        )
    )
}

fn gmid_label(gmid: Option<u8>) -> String {
    match gmid {
        Some(g) => match arena_proto::GameMessageId::from_u8(g) {
            Some(name) => format!("{g}({name:?})"),
            None => format!("{g}(?)"),
        },
        None => "-".to_string(),
    }
}

fn ms_since(anchor: Option<Instant>, now: Instant) -> String {
    anchor.map_or_else(
        || "-".to_string(),
        |a| now.saturating_duration_since(a).as_millis().to_string(),
    )
}

/// The #871 post-match inbound line. Opcode and length only, never payload bytes.
#[allow(clippy::too_many_arguments)]
pub(crate) fn format_post_match_op(
    gsid: Uuid,
    peer: &SocketAddr,
    slot: Option<usize>,
    account: Option<Uuid>,
    character_uuid: &str,
    phase: &str,
    carrier: Option<u8>,
    gmid: Option<u8>,
    len: usize,
    ms_since_decided: &str,
    ms_since_finished: &str,
    n: u32,
) -> String {
    format!(
        "arena-postmatch-op #871: match={gsid} peer={peer} slot={} account={} char={} \
         phase={phase} carrier={} gmid={} len={len}B ms_since_decided={ms_since_decided} \
         ms_since_finished={ms_since_finished} n={n}/{POST_MATCH_LOG_CAP}",
        slot.map_or_else(|| "-".to_string(), |s| s.to_string()),
        account.map_or_else(|| "-".to_string(), |a| a.to_string()),
        if character_uuid.is_empty() {
            "-"
        } else {
            character_uuid
        },
        carrier.map_or_else(|| "-".to_string(), |c| format!("{c:#04x}")),
        gmid_label(gmid),
    )
}

/// Log one post-match inbound frame against `e`, respecting the cap, plus the
/// one-off loadout line. `action` describes what the server did with the frame.
fn record_post_match(
    e: &mut PostMatchPeer,
    peer: &SocketAddr,
    phase: &str,
    plain: &[u8],
    now: Instant,
    action: impl FnOnce() -> String,
) -> PostMatchNote {
    let carrier = plain.get(1).copied();
    let gmid = crate::arena::combat::messages::user_message_gmid(plain);
    let decided = ms_since(e.decided_at, now);
    let finished = ms_since(e.finished_at, now);
    let mut note = PostMatchNote {
        logged: false,
        loadout_logged: false,
        gmid,
    };
    if e.logged < POST_MATCH_LOG_CAP {
        e.logged += 1;
        info!(
            "{}",
            format_post_match_op(
                e.game_session_id,
                peer,
                e.slot,
                e.account,
                &e.character_uuid,
                phase,
                carrier,
                gmid,
                plain.len(),
                &decided,
                &finished,
                e.logged,
            )
        );
        note.logged = true;
    } else if !e.cap_noted {
        e.cap_noted = true;
        info!(
            "arena-postmatch-op #871: match={} peer={peer} reached {POST_MATCH_LOG_CAP} lines — \
             further post-match inbound from this peer is not logged",
            e.game_session_id
        );
    }
    if is_loadout_gmid(gmid) && !e.loadout_noted {
        e.loadout_noted = true;
        info!(
            "arena-postmatch-op #871: LOADOUT op gmid={} after match end — match={} peer={peer} \
             phase={phase} ms_since_decided={decided} ms_since_finished={finished} → {}",
            gmid_label(gmid),
            e.game_session_id,
            action(),
        );
        note.loadout_logged = true;
    }
    note
}

/// Whether an address that belonged to match `owner` (bound or released at `at`)
/// is still barred from other matches (#681): `owner` is still registered, or the
/// address left it under [`STALE_SOCKET_TTL`] ago.
fn still_bars(matches: &HashMap<Uuid, Match>, owner: Uuid, at: Instant, now: Instant) -> bool {
    matches.contains_key(&owner) || now.saturating_duration_since(at) < STALE_SOCKET_TTL
}

/// A match between humans: at least two peer slots, all of which filled once.
fn is_pvp(m: &Match) -> bool {
    m.capacity >= 2 && m.reached_capacity
}

impl MatchRegistry {
    /// Test/dev constructor: no key submission.
    pub fn new(max_matches: usize) -> Arc<Self> {
        Self::new_with_submitter(max_matches, None, ReconnectPolicy::OFF)
    }

    /// Test constructor with a given #506 reconnect policy.
    #[cfg(test)]
    pub fn new_with_reconnect(max_matches: usize, reconnect: ReconnectPolicy) -> Arc<Self> {
        Self::new_with_submitter(max_matches, None, reconnect)
    }

    /// Test-only: build a registry with the DEBUG-HOLD sweep-disable flag forced
    /// (the process env is never mutated by tests). Mirrors `ARENA_DEBUG_HOLD`.
    #[cfg(test)]
    pub fn new_with_debug_hold(max_matches: usize, hold: bool) -> Arc<Self> {
        Arc::new(MatchRegistry {
            semaphore: Arc::new(Semaphore::new(max_matches)),
            pending: Mutex::new(HashMap::new()),
            matches: Mutex::new(HashMap::new()),
            addr_index: Mutex::new(HashMap::new()),
            connect_data: Mutex::new(HashMap::new()),
            reconnect: ReconnectPolicy::OFF,
            reconnect_recheck: std::sync::atomic::AtomicBool::new(false),
            next_order: std::sync::atomic::AtomicU64::new(0),
            max_matches,
            key_submitter: None,
            debug_inject_queue: Mutex::new(Vec::new()),
            debug_hold: hold,
            debug_hold_expires_at: None,
            last_pvp_end: Mutex::new(None),
            ended: Mutex::new(HashMap::new()),
            post_match: Mutex::new(HashMap::new()),
            addr_owner: Mutex::new(HashMap::new()),
            connect_bar: Mutex::new(HashMap::new()),
            cross_ip_pending: Mutex::new(HashMap::new()),
            connect_data_memory: Arc::new(Mutex::new(HashMap::new())),
            capacity: crate::arena::capacity::CapacityWatch::default(),
        })
    }

    /// Test-only: force a hold that expires at a known monotonic instant.
    #[cfg(test)]
    pub fn new_with_debug_hold_until(max_matches: usize, expires_at: Instant) -> Arc<Self> {
        Arc::new(MatchRegistry {
            semaphore: Arc::new(Semaphore::new(max_matches)),
            pending: Mutex::new(HashMap::new()),
            matches: Mutex::new(HashMap::new()),
            addr_index: Mutex::new(HashMap::new()),
            connect_data: Mutex::new(HashMap::new()),
            reconnect: ReconnectPolicy::OFF,
            reconnect_recheck: std::sync::atomic::AtomicBool::new(false),
            next_order: std::sync::atomic::AtomicU64::new(0),
            max_matches,
            key_submitter: None,
            debug_inject_queue: Mutex::new(Vec::new()),
            debug_hold: true,
            debug_hold_expires_at: Some(expires_at),
            last_pvp_end: Mutex::new(None),
            ended: Mutex::new(HashMap::new()),
            post_match: Mutex::new(HashMap::new()),
            addr_owner: Mutex::new(HashMap::new()),
            connect_bar: Mutex::new(HashMap::new()),
            cross_ip_pending: Mutex::new(HashMap::new()),
            connect_data_memory: Arc::new(Mutex::new(HashMap::new())),
            capacity: crate::arena::capacity::CapacityWatch::default(),
        })
    }

    /// Production constructor: `key_submitter` (if `Some`) receives every
    /// admitted peer's per-match key for submission to the capture platform.
    pub fn new_with_submitter(
        max_matches: usize,
        key_submitter: Option<Arc<KeySubmitter>>,
        reconnect: ReconnectPolicy,
    ) -> Arc<Self> {
        let debug_hold_window = crate::arena::combat::debug_hold_window();
        let now = Instant::now();
        Arc::new(MatchRegistry {
            semaphore: Arc::new(Semaphore::new(max_matches)),
            pending: Mutex::new(HashMap::new()),
            matches: Mutex::new(HashMap::new()),
            addr_index: Mutex::new(HashMap::new()),
            connect_data: Mutex::new(HashMap::new()),
            reconnect,
            reconnect_recheck: std::sync::atomic::AtomicBool::new(false),
            next_order: std::sync::atomic::AtomicU64::new(0),
            max_matches,
            key_submitter,
            debug_inject_queue: Mutex::new(Vec::new()),
            // Read the DEBUG-HOLD freeze flag once at startup (off when unset → all
            // tests + normal operation). Same parse as the MatchInstance flag.
            debug_hold: debug_hold_window.is_some(),
            debug_hold_expires_at: debug_hold_window.map(|window| now + window),
            last_pvp_end: Mutex::new(None),
            ended: Mutex::new(HashMap::new()),
            post_match: Mutex::new(HashMap::new()),
            addr_owner: Mutex::new(HashMap::new()),
            connect_bar: Mutex::new(HashMap::new()),
            cross_ip_pending: Mutex::new(HashMap::new()),
            connect_data_memory: Arc::new(Mutex::new(HashMap::new())),
            capacity: crate::arena::capacity::CapacityWatch::default(),
        })
    }

    /// Fire-and-forget submit of an admitted peer's key+nonce (no-op when the
    /// submitter is absent). Called from both admit paths.
    fn submit_key(&self, crypto: &CryptoCtx, peer: SocketAddr) {
        if let Some(s) = &self.key_submitter {
            // The peer's VPN address is the only per-peer identity we have here;
            // the capture platform maps it back to the contributor whose session
            // holds the frames this key decrypts.
            s.submit(&crypto.key, &crypto.nonce, &peer.ip().to_string());
        }
    }

    /// Record that `addr` was bound to, or just released from, match `gsid` (#681).
    fn note_addr_owner(&self, addr: SocketAddr, gsid: Uuid, now: Instant) {
        let mut owners = self.addr_owner.lock().unwrap();
        // A live match keeps its addresses at most MATCH_MAX_AGE; past that plus the
        // TTL no entry can bar anything any more.
        owners.retain(|_, (_, at)| {
            now.saturating_duration_since(*at) < MATCH_MAX_AGE + STALE_SOCKET_TTL
        });
        owners.insert(addr, (gsid, now));
    }

    /// `addr` now belongs to a match by admission or rebind: whatever its CONNECT
    /// was barred from no longer applies (#681).
    fn clear_connect_bar(&self, addr: SocketAddr) {
        self.connect_bar.lock().unwrap().remove(&addr);
    }

    /// The match `addr` belonged to when that bars rebinding it into `target`: a
    /// different match that still exists, or one it left under [`STALE_SOCKET_TTL`]
    /// ago (#681). `matches` is the caller's locked registry.
    fn stale_owner(
        &self,
        matches: &HashMap<Uuid, Match>,
        addr: SocketAddr,
        target: Uuid,
        now: Instant,
    ) -> Option<Uuid> {
        let barred_at_connect = self
            .connect_bar
            .lock()
            .unwrap()
            .get(&addr)
            .copied()
            .filter(|bar| *bar != target);
        let mut owners = self.addr_owner.lock().unwrap();
        let entry = owners.get_mut(&addr);
        let by_owner = entry.as_ref().and_then(|&&mut (owner, at)| {
            (owner != target && still_bars(matches, owner, at, now)).then_some(owner)
        });
        let refused = by_owner.or(barred_at_connect);
        if let (Some(_), Some(entry)) = (refused, entry) {
            // A socket that keeps dialling in as a stale one stays barred, whichever
            // rule refused it this time.
            entry.1 = now;
        }
        refused
    }

    /// Test seam: pretend `addr` left its match `by` earlier than recorded (#681).
    #[cfg(test)]
    fn age_addr_owner_for_test(&self, addr: SocketAddr, by: Duration) {
        if let Some((_, at)) = self.addr_owner.lock().unwrap().get_mut(&addr) {
            *at = at.checked_sub(by).expect("Instant underflow in test");
        }
    }

    /// Test seam: end match `gsid` so the next [`Self::take_finished_peers`] retires
    /// it exactly as a completed post-match walk would.
    #[cfg(test)]
    pub(crate) fn finish_for_test(&self, game_session_id: Uuid) {
        if let Some(m) = self.matches.lock().unwrap().get_mut(&game_session_id) {
            m.instance.finish_for_test();
        }
    }

    /// Matchmaker: reserve ONE capacity slot for a new match and register the
    /// `playerSessionId`(s) it will advertise (1 = solo/bot, 2 = a paired PvP
    /// match) against `game_session_id`. Returns false at capacity.
    pub fn allocate(
        &self,
        player_session_ids: &[String],
        loadouts: Vec<Loadout>,
        game_session_id: Uuid,
    ) -> bool {
        self.allocate_with_bots(player_session_ids, loadouts, game_session_id, 0)
    }

    /// Like [`allocate`](Self::allocate), but the match gets `bots` extra
    /// server-driven fighters with NO UDP peer (a solo-vs-bot match). The combat
    /// instance has `real_peers + bots` FIGHTERS, but the round starts once the
    /// `real_peers` human peers connect (`expected_peers`) — the bot fighters are
    /// pre-present, so the match never hangs waiting for a peer that won't come.
    pub fn allocate_with_bots(
        &self,
        player_session_ids: &[String],
        loadouts: Vec<Loadout>,
        game_session_id: Uuid,
        bots: usize,
    ) -> bool {
        self.allocate_with_bots_and_peer_ips(
            player_session_ids,
            loadouts,
            game_session_id,
            bots,
            &[],
            MatchRankingContext::default(),
        )
    }

    /// Allocate while carrying each ticket's trusted HTTP source IP into the live
    /// UDP admission seam, closing the identity gap before the profile burst.
    pub fn allocate_with_bots_and_peer_ips(
        &self,
        player_session_ids: &[String],
        loadouts: Vec<Loadout>,
        game_session_id: Uuid,
        bots: usize,
        expected_peer_ips: &[Option<IpAddr>],
        ranking: MatchRankingContext,
    ) -> bool {
        let permit = match self.semaphore.clone().try_acquire_owned() {
            Ok(p) => p,
            Err(_) => {
                warn!(
                    "match registry: at capacity ({} concurrent matches)",
                    self.max_matches
                );
                return false;
            }
        };
        // `capacity` = real-peer admit slots (a bot has no UDP peer); the combat
        // instance gets `capacity + bots` fighters but waits for only `capacity`
        // real peers (expected_peers) before starting the round.
        let capacity = player_session_ids.len().max(1);
        let fighters = capacity + bots;
        let order = self
            .next_order
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut instance = MatchInstance::new_with_ranking_context(
            fighters,
            capacity,
            loadouts,
            Instant::now(),
            ranking,
        );
        // The Match net-object propId9 = gameSessionId (s506 obj 123 carried the
        // match's UUID here). Cosmetic to the binding gate (propId5 MatchState), but
        // sent for fidelity.
        instance.set_game_session_id(game_session_id.to_string());
        // psid → fighter slot: psids[i] was allocated for ticket[i] which becomes
        // fighter slot i. Store this so handle_live_user_data can remap the peer's
        // ENet slot (connection order) to the correct fighter slot once the psid
        // is extracted from the client's first encrypted PlayerInfo (op20) message.
        let psid_to_slot: HashMap<String, usize> = player_session_ids
            .iter()
            .enumerate()
            .map(|(i, psid)| (psid.clone(), i))
            .collect();
        let mut expected_ip_candidates: HashMap<IpAddr, (usize, usize)> = HashMap::new();
        for (slot, ip) in expected_peer_ips.iter().copied().enumerate().take(capacity) {
            let Some(ip) = ip else { continue };
            expected_ip_candidates
                .entry(ip)
                .and_modify(|(_, count)| *count += 1)
                .or_insert((slot, 1));
        }
        let expected_ip_to_slot: HashMap<IpAddr, usize> = expected_ip_candidates
            .into_iter()
            .filter_map(|(ip, (slot, count))| (count == 1).then_some((ip, slot)))
            .collect();
        self.matches.lock().unwrap().insert(
            game_session_id,
            Match {
                game_session_id,
                order,
                capacity,
                players: Vec::with_capacity(capacity),
                instance,
                created_at: Instant::now(),
                reached_capacity: false,
                abandoned: false,
                _permit: permit,
                psid_to_slot,
                expected_ip_to_slot,
                slot_accounts: vec![None; capacity],
                slot_seen_ips: (0..capacity)
                    .map(|slot| {
                        expected_peer_ips
                            .get(slot)
                            .copied()
                            .flatten()
                            .into_iter()
                            .collect()
                    })
                    .collect(),
                peer_to_slot: HashMap::new(),
                full_at: None,
                fallback_logged: false,
                misaddress_logged: false,
                connect_data_memory: self.connect_data_memory.clone(),
                decided_at: None,
            },
        );
        let mut pending = self.pending.lock().unwrap();
        for psid in player_session_ids {
            pending.insert(psid.clone(), game_session_id);
        }
        info!(
            "match registry: allocated match {game_session_id} ({capacity} peer slot(s), {fighters} fighter(s), {bots} bot(s)) — {} slot(s) free of {}",
            self.semaphore.available_permits(),
            self.max_matches
        );
        // Taking the last slot starts the full episode now, not whenever the next
        // reader happens to look.
        if self.free_slots() == 0 {
            self.observe_capacity(Instant::now());
        }
        true
    }

    /// UDP: a client presents its issued `playerSessionId` + X25519 pubkey. If it
    /// belongs to a reserved match with a free slot, complete ECDH, add the player,
    /// and return the `(server_pubkey, nonce)` for the handshake reply. `None` ⇒
    /// unknown id or the match is full.
    pub fn admit(
        &self,
        peer: SocketAddr,
        player_session_id: &str,
        client_pub: &[u8; 32],
    ) -> Option<([u8; 32], [u8; 8])> {
        let gsid = *self.pending.lock().unwrap().get(player_session_id)?;
        let mut matches = self.matches.lock().unwrap();
        let m = matches.get_mut(&gsid)?;
        if m.players.len() >= m.capacity {
            warn!("match registry: match {gsid} full; rejecting {peer}");
            return None;
        }
        // Commit: the psid is consumed only once we know the match can take it.
        self.pending.lock().unwrap().remove(player_session_id);

        let (server_sk, server_pk) = gen_keypair();
        let key = x25519_shared(&server_sk, client_pub);
        let nonce = gen_nonce();
        let crypto = CryptoCtx { key, nonce };
        // Submit this peer's key to the capture platform (fire-and-forget; no-op
        // when disabled) so the match's captured frames become decryptable.
        self.submit_key(&crypto, peer);
        // The ticket order is the ONLY authority on who is which fighter, and on this
        // path the client just presented the psid that names it. Bind NOW — not lazily
        // from a later PlayerInfo — so nothing (least of all the round-start identity
        // burst, which fires before any op20) is ever addressed by admission order.
        let ticket_slot = m.psid_to_slot.get(player_session_id).copied();
        m.players.push(PlayerConn {
            addr: peer,
            player_session_id: player_session_id.to_string(),
            crypto,
            last_carrier: None,
            last_user_message_gmid: None,
            last_match_state_ack: None,
            rebind_count: 0,
            rtt_ewma: None,
            connect_data: None,
            dropped_at: None,
        });
        if m.players.len() >= m.capacity {
            m.reached_capacity = true;
        }
        match ticket_slot {
            Some(slot) => {
                m.bind_slot(peer, slot, "playerSessionId presented at admit");
            }
            // Shouldn't happen: `pending` and `psid_to_slot` are written together in
            // `allocate`. If it ever does, say so — the peer will be addressed by FIFO.
            None => error!(
                "match registry: match {gsid} — admitted psess {player_session_id} is absent from \
                 psid_to_slot ({:?}); this peer has NO authoritative fighter slot.",
                m.psid_to_slot
            ),
        }
        self.addr_index.lock().unwrap().insert(peer, gsid);
        self.note_addr_owner(peer, gsid, Instant::now());
        self.clear_connect_bar(peer);
        info!(
            "match registry: admitted {peer} (psess {player_session_id}) into match {gsid} [{}/{}]",
            m.players.len(),
            m.capacity
        );
        Some((server_pk, nonce))
    }

    /// Live-host (real op-0x38 handshake) path. The retail connect handshake
    /// carries only the client's X25519 pubkey — the `playerSessionId` is NOT on
    /// the wire (it comes later, encrypted; spec §4.1/§9). So bind the connection
    /// to the reserved match whose trusted HTTP source IP matches, complete ECDH,
    /// and return `(server_pubkey, nonce)` for the reply. With no unique IP evidence
    /// (for example two clients behind one NAT), fall back to the oldest match and
    /// wait for a later identity-bearing frame. `None` ⇒ no free slot.
    pub fn admit_connection(
        &self,
        peer: SocketAddr,
        client_pub: &[u8; 32],
    ) -> Option<([u8; 32], [u8; 8])> {
        // A phone commonly reuses its UDP source address when it returns to the
        // lobby and queues again. The caller removes the old live generation before
        // reaching this method; excluding it here is a second guard against ever
        // appending the fresh key exchange to its previous match.
        let previous = self.addr_index.lock().unwrap().get(&peer).copied();
        let connect_data = self.connect_data.lock().unwrap().get(&peer).copied();
        // #694: a CONNECT word an earlier authoritative binding tied to an account
        // names this phone even when its public IP is shared with another player's.
        let known_account = connect_data.and_then(|d| {
            learned_connect_data_account(&self.connect_data_memory, d, Instant::now())
        });
        let mut matches = self.matches.lock().unwrap();
        let accepting = || {
            matches
                .values()
                .filter(|m| Some(m.game_session_id) != previous && m.accepts_new_connection())
        };
        // Two connecting matches both expecting this IP (two phones behind one NAT,
        // in different matches): an IP binding then rests on which match was picked,
        // so it must not teach the CONNECT-word memory.
        let ip_in_several_matches = accepting()
            .filter(|m| m.expected_ip_to_slot.contains_key(&peer.ip()))
            .count()
            > 1;
        let gsid = accepting()
            .min_by_key(|m| {
                (
                    known_account
                        .and_then(|a| m.free_slot_of_account(a))
                        .is_none(),
                    !m.expected_ip_to_slot.contains_key(&peer.ip()),
                    m.order,
                )
            })
            .map(|m| m.game_session_id)?;
        let m = matches.get_mut(&gsid).expect("just selected");

        let (server_sk, server_pk) = gen_keypair();
        let key = x25519_shared(&server_sk, client_pub);
        let nonce = gen_nonce();
        let crypto = CryptoCtx { key, nonce };
        // Submit this peer's key to the capture platform (fire-and-forget; no-op
        // when disabled) so the match's captured frames become decryptable.
        self.submit_key(&crypto, peer);
        m.players.push(PlayerConn {
            addr: peer,
            player_session_id: String::new(), // bound later if/when the psid arrives
            crypto,
            last_carrier: None,
            last_user_message_gmid: None,
            last_match_state_ack: None,
            rebind_count: 0,
            rtt_ewma: None,
            connect_data,
            dropped_at: None,
        });
        if m.players.len() >= m.capacity {
            m.reached_capacity = true;
        }
        // No psid on the wire — but these cases are still decidable right here:
        //   1. the ticket's trusted HTTP source IP is unique in this match;
        //   2. a single-peer match (solo / vs-bot) has exactly ONE possible fighter
        //      slot, so admission order cannot be wrong;
        //   3. the CONNECT word was learned from this account in an earlier match of
        //      the same arena session (#694 — two phones behind one NAT);
        //   4. if every other peer is already bound, this one is the last free slot.
        // Everything else waits for an identity-bearing c2s frame (or the bounded
        // SLOT_BIND_GRACE fallback); `tick_matches` holds the identity burst until then.
        let learned_slot = known_account.and_then(|a| m.free_slot_of_account(a));
        if let Some(slot) = m.expected_ip_to_slot.get(&peer.ip()).copied() {
            if ip_in_several_matches {
                m.bind_slot_without_identity(peer, slot, "trusted matchmaking HTTP source IP");
            } else {
                m.bind_slot(peer, slot, "trusted matchmaking HTTP source IP");
            }
        } else if m.capacity <= 1 {
            let slot = m.psid_to_slot.values().copied().min().unwrap_or(0);
            m.bind_slot_without_identity(
                peer,
                slot,
                "single-peer match — only one possible fighter slot",
            );
        } else if let Some(slot) = learned_slot {
            m.bind_slot(
                peer,
                slot,
                &format!(
                    "ENet CONNECT data {:#010x} learned from this account's earlier match",
                    connect_data.unwrap_or_default()
                ),
            );
        } else {
            m.bind_by_elimination();
        }
        if let Some(prev) = self.addr_index.lock().unwrap().insert(peer, gsid) {
            if prev != gsid {
                warn!(
                    "match registry: peer {peer} re-bound {prev} → {gsid} — possible \
                     docker-proxy SNAT source collision (two clients sharing one source addr)"
                );
            }
        }
        self.note_addr_owner(peer, gsid, Instant::now());
        self.clear_connect_bar(peer);
        info!(
            "match registry: connection {peer} bound to match {gsid} [{}/{}]",
            m.players.len(),
            m.capacity
        );
        Some((server_pk, nonce))
    }

    /// True when `peer` has a newly allocated reservation distinct from the match
    /// currently owning that address. Used by the live ENet host to distinguish a
    /// fresh plaintext op-0x38 key exchange from a duplicate frame belonging to the
    /// active generation.
    pub fn has_fresh_connection_reservation(&self, peer: SocketAddr) -> bool {
        let current = self.addr_index.lock().unwrap().get(&peer).copied();
        self.matches
            .lock()
            .unwrap()
            .values()
            .any(|m| Some(m.game_session_id) != current && m.accepts_new_connection())
    }

    /// Update the smoothed RTT for a live ENet peer and mirror it onto the peer's
    /// fighter slot once that slot is authoritative.
    pub fn observe_peer_rtt(&self, peer: SocketAddr, sample: Duration) {
        let Some(gsid) = self.addr_index.lock().unwrap().get(&peer).copied() else {
            return;
        };
        let mut matches = self.matches.lock().unwrap();
        let Some(m) = matches.get_mut(&gsid) else {
            return;
        };
        let Some(player) = m.players.iter_mut().find(|p| p.addr == peer) else {
            return;
        };
        let smoothed = match player.rtt_ewma {
            Some(prev) => {
                let ms = ((prev.as_millis() * 7) + sample.as_millis() + 7) / 8;
                Duration::from_millis(ms.min(u64::MAX as u128) as u64)
            }
            None => sample,
        };
        player.rtt_ewma = Some(smoothed);
        if let Some(slot) = m.peer_to_slot.get(&peer).copied() {
            m.instance.set_slot_rtt(slot, smoothed);
        }
    }

    /// Raw-socket dev path ([`udp::UdpServer`]). The whole ENet datagram is walked
    /// + decrypted here. Single-client harness: replies are ENet-framed and
    /// returned for the addressed peer. The live path is [`handle_live_user_data`].
    ///
    /// [`udp::UdpServer`]: crate::arena::udp::UdpServer
    /// [`handle_live_user_data`]: Self::handle_live_user_data
    pub fn handle_inbound(&self, peer: &SocketAddr, datagram: &[u8]) -> Option<InboundOutcome> {
        let gsid = *self.addr_index.lock().unwrap().get(peer)?;
        let mut matches = self.matches.lock().unwrap();
        let m = matches.get_mut(&gsid)?;
        let sender = m.players.iter().position(|p| &p.addr == peer)?;

        let pt = {
            let c = &m.players[sender].crypto;
            reconstruct_plaintext(datagram, &c.key, &c.nonce, None, false)
        };
        let opcode = pt.as_deref().and_then(first_opcode_in_plaintext);

        let now = Instant::now();
        let mut replies = Vec::new();
        if let Some(op) = opcode {
            // The raw dev path carries no message body, so synthesize a c2s
            // (marker ‖ op) — enough for opcode-only transitions (e.g. concede).
            // It can only answer the addressed peer (== all s2c for a solo match).
            let synth = [0x84u8, op];
            for (target, user_data) in m.instance.on_c2s(sender, &synth, now) {
                if target != sender {
                    continue;
                }
                let seq = m.instance.next_seq();
                let c = &m.players[sender].crypto;
                replies.push(crate::arena::udp::build_send_reliable(
                    0, seq, c, &user_data,
                ));
            }
        }
        Some(InboundOutcome {
            opcode,
            replies,
            state: m.instance.state_name(),
        })
    }

    /// Live-host (rusty_enet) path. rusty_enet has already deframed the datagram,
    /// so `user_data` is the raw SEND payload = `chacha20(marker ‖ opcode ‖ body)`.
    /// Decrypt with the SENDER's key, drive the shared FSM, and return the s2c
    /// replies as `(target peer addr, encrypted user-data)` — each encrypted under
    /// the TARGET player's key, ready to hand to that peer's `Peer::send`. This is
    /// where opponent relay happens (A's action → B's stream). `None` ⇒ the peer
    /// is not in an active match.
    pub fn handle_live_user_data(
        &self,
        peer: &SocketAddr,
        user_data: &[u8],
    ) -> Option<LiveOutcome> {
        let gsid = *self.addr_index.lock().unwrap().get(peer)?;
        let mut matches = self.matches.lock().unwrap();
        let m = matches.get_mut(&gsid)?;
        // ENet-admission index (FIFO connection order) — used to look up this peer's
        // crypto key. May NOT equal the fighter slot if connection order ≠ ticket order.
        let enet_slot = m.players.iter().position(|p| &p.addr == peer)?;

        // Each command resets the ChaCha20 counter to 0 — encrypt and decrypt are
        // the same XOR against a fresh keystream (spec §4). Decrypt with sender key.
        let mut plain = user_data.to_vec();
        {
            let c = &m.players[enet_slot].crypto;
            chacha20_legacy_xor(&mut plain, &c.key, &c.nonce);
        }
        let marker = plain.first().copied();
        let opcode = plain.get(1).copied(); // user_data[1] = carrier / MessageType
        let user_message_gmid = crate::arena::combat::messages::user_message_gmid(&plain);
        let player = &mut m.players[enet_slot];
        player.last_carrier = opcode;
        if let Some(gmid) = user_message_gmid {
            player.last_user_message_gmid = Some(gmid);
            if gmid == arena_proto::GameMessageId::MatchStateChangeAck as u8 {
                player.last_match_state_ack = Some(
                    match arena_proto::parse_netdata(&plain[2..]).string(4) {
                        Some("BackendMatchCreated") => "BackendMatchCreated",
                        Some("StateTimeout") => "StateTimeout",
                        Some("NextState") => "NextState",
                        Some("RoundEnd") => "RoundEnd",
                        Some(_) => "Other",
                        None => "Malformed",
                    }
                    .to_owned(),
                );
            }
        }

        // Fighter-slot resolution: if this peer isn't authoritatively bound yet, try to
        // extract its playerSessionId from an identity-bearing c2s frame (`PlayerInfo`
        // or `PlayerLoadoutReady`) and resolve it through `psid_to_slot` (built at
        // allocation: psids[i] → fighter slot i). On the live ENet path this is the
        // FIRST moment the psid exists on the wire at all — the op-0x38 handshake
        // carries none — so it is also what releases the held identity burst.
        if !m.peer_to_slot.contains_key(peer) {
            if let Some(slot) = extract_fighter_slot_from_playerinfo(&plain, &m.psid_to_slot) {
                m.bind_slot(
                    *peer,
                    slot,
                    "playerSessionId in an identity-bearing c2s frame",
                );
            }
        }
        // Use the authoritative fighter slot if available, else the FIFO index. (An
        // unbound sender only mis-resolves its OWN inputs, which is harmless before the
        // round is live; the identity burst — the part that matters — is held by
        // `tick_matches` until the binding exists.)
        let sender = m.peer_to_slot.get(peer).copied().unwrap_or(enet_slot);

        let now = Instant::now();
        // #871: is this match already past its final round? Checked BEFORE the frame
        // is applied, so the frame that decides the match is not itself counted.
        m.note_decided(now);
        let post_match = m.decided_at.is_some();
        let mut replies: Vec<(SocketAddr, u8, Vec<u8>)> = Vec::new();
        for (target, mut user_data) in m.instance.on_c2s(sender, &plain, now) {
            // Resolve the engine's target FIGHTER SLOT to a connected PEER (authoritative
            // map; loud FIFO fallback — see `Match::peer_for_slot`).
            let Some(target_addr) = m.peer_for_slot(target) else {
                continue; // target not connected yet (or a bot) — drop (UDP-correct)
            };
            let Some(tp) = m.players.iter().find(|p| p.addr == target_addr) else {
                continue;
            };
            // `user_data` is the full decrypted s2c payload (marker ‖ type ‖ body)
            // from the engine. Pick the retail ENet channel from the PLAINTEXT (by
            // carrier + GameMessageId — s506 map) BEFORE encrypting, then encrypt
            // under the TARGET's key (this is where the A→B relay happens).
            let channel = crate::arena::combat::messages::retail_channel(&user_data);
            log_round_start_timing(&m.game_session_id, target, channel, &user_data, "c2s-reply");
            chacha20_legacy_xor(&mut user_data, &tp.crypto.key, &tp.crypto.nonce);
            replies.push((tp.addr, channel, user_data));
        }
        if post_match {
            let state = m.instance.state_name();
            let n_replies = replies.len();
            let mut pm = self.post_match.lock().unwrap();
            let e = pm
                .entry(*peer)
                .and_modify(|e| {
                    if e.game_session_id != m.game_session_id {
                        *e = m.post_match_peer(peer);
                    }
                })
                .or_insert_with(|| m.post_match_peer(peer));
            record_post_match(e, peer, state, &plain, now, || {
                format!(
                    "fed to the match FSM in phase {state}: {n_replies} reply frame(s) \
                     (op36 is only acted on between rounds, in NextState)"
                )
            });
        }
        Some(LiveOutcome {
            opcode,
            marker,
            replies,
            state: m.instance.state_name(),
        })
    }

    pub fn is_active(&self, peer: &SocketAddr) -> bool {
        self.addr_index.lock().unwrap().contains_key(peer)
    }

    /// Recover an admitted connection after a mobile NAT/source-port rebind.
    ///
    /// The Blades client can establish a new ENet peer while it is already in the
    /// encrypted match handshake, so the replacement peer's first app payload is
    /// ciphertext rather than a second plaintext op-0x38 exchange. Treating that
    /// peer as wholly unknown strands the client on the arena loading spinner.
    ///
    /// A rebind is accepted only when exactly one existing peer from the same IP
    /// decrypts the payload to a valid Blades marker + GameMessageId under its
    /// per-connection key. This cryptographic proof avoids guessing by IP (several
    /// players may legitimately share a carrier NAT).
    ///
    /// #924 widens this, behind [`ReconnectPolicy::new_ip`]: the IP may differ (a
    /// phone moving between Wi-Fi and mobile data mid-match) when the new peer's
    /// ENet CONNECT `data` is non-zero and equals the slot's, the match is
    /// unfinished, and TWO consecutive frames from the new address pass the key
    /// proof. The first is held and handed back in [`EncryptedPeerRebind::held`].
    /// The #681 stale-socket refusal and the ambiguity refusal apply unchanged.
    pub fn rebind_encrypted_peer(
        &self,
        peer: SocketAddr,
        user_data: &[u8],
    ) -> Option<EncryptedPeerRebind> {
        let mut held_now = false;
        let rebind = self.rebind_encrypted_peer_inner(peer, user_data, &mut held_now);
        if rebind.is_none() && !held_now {
            // Whatever refused this frame, a held cross-IP frame no longer has a
            // CONSECUTIVE successor.
            self.cross_ip_pending.lock().unwrap().remove(&peer);
        }
        rebind
    }

    fn rebind_encrypted_peer_inner(
        &self,
        peer: SocketAddr,
        user_data: &[u8],
        held_now: &mut bool,
    ) -> Option<EncryptedPeerRebind> {
        // Read before the registry locks (note_connect takes it on its own too).
        let peer_data = self
            .connect_data
            .lock()
            .unwrap()
            .get(&peer)
            .copied()
            .filter(|d| *d != 0);
        let mut addr_index = self.addr_index.lock().unwrap();
        if addr_index.contains_key(&peer) {
            return None;
        }

        let mut matches = self.matches.lock().unwrap();
        let mut candidate: Option<(Uuid, usize, SocketAddr, bool)> = None;
        for (gsid, m) in matches.iter() {
            for (player_idx, player) in m.players.iter().enumerate() {
                if player.addr == peer {
                    continue;
                }
                let same_ip = player.addr.ip() == peer.ip();
                let cross_ip_ok = || {
                    self.reconnect.new_ip
                        && peer_data.is_some()
                        && player.connect_data == peer_data
                        && !m.instance.is_finished()
                };
                if !same_ip && !cross_ip_ok() {
                    continue;
                }
                let mut plain = user_data.to_vec();
                chacha20_legacy_xor(&mut plain, &player.crypto.key, &player.crypto.nonce);
                let valid = plain
                    .first()
                    .is_some_and(|b| STREAM_PLAINTEXT_LEADS.contains(b))
                    && plain.get(1).is_some_and(|b| is_game_message_id(*b));
                if !valid {
                    continue;
                }
                if candidate.is_some() {
                    warn!("match registry: refusing ambiguous encrypted peer rebind for {peer}");
                    return None;
                }
                candidate = Some((*gsid, player_idx, player.addr, same_ip));
            }
        }

        let (gsid, player_idx, old_peer, same_ip) = candidate?;
        let now = Instant::now();
        // The marker check is two bytes of plaintext, so a dead socket of another
        // match that keeps sending can eventually pass it by chance (#681).
        if let Some(owner) = self.stale_owner(&matches, peer, gsid, now) {
            warn!(
                "match registry: refusing encrypted peer rebind {old_peer} → {peer} in match \
                 {gsid}: {peer} belonged to match {owner} (stale socket)"
            );
            return None;
        }
        let mut held = Vec::new();
        if !same_ip {
            // Two consecutive proven frames: one chance pass of the short marker
            // check is not enough to move a slot to another IP (#924).
            let mut pending = self.cross_ip_pending.lock().unwrap();
            match pending.get(&peer) {
                Some((g, o, first)) if *g == gsid && *o == old_peer => {
                    if first.as_slice() == user_data {
                        // A retransmit of the held frame proves nothing new.
                        *held_now = true;
                        return None;
                    }
                    held.push(pending.remove(&peer).expect("just matched").2);
                }
                _ => {
                    *held_now = true;
                    pending.insert(peer, (gsid, old_peer, user_data.to_vec()));
                    drop(pending);
                    info!(
                        "match registry: #924 cross-IP frame from {peer} proves slot {old_peer} \
                         in match {gsid}; holding it until a second one"
                    );
                    return None;
                }
            }
        }
        let m = matches
            .get_mut(&gsid)
            .expect("rebind candidate match exists");
        if same_ip {
            info!("match registry: encrypted peer rebind {old_peer} → {peer} in match {gsid}");
        } else {
            let slot = m.peer_to_slot.get(&old_peer).copied().unwrap_or(player_idx);
            info!(
                "reconnect rebind #924: cross-IP via connect-data + key proof match={gsid} \
                 slot={slot} old={old_peer} new={peer}"
            );
        }
        let mut rebind = migrate_player(m, &mut addr_index, player_idx, peer);
        rebind.held = held;
        self.note_addr_owner(old_peer, gsid, now);
        self.note_addr_owner(peer, gsid, now);
        self.clear_connect_bar(peer);
        Some(rebind)
    }

    /// Record the ENet CONNECT `data` of a newly connected address and, when it is
    /// the retail client's transport reconnect into a match it is still playing,
    /// move that player's slot to the new address (#430).
    ///
    /// The retail client times its ENet peer out after a few seconds of silence and
    /// reconnects from a NEW socket (new source port) while keeping the
    /// application `Connection`: key, nonce, and the CONNECT `data` word. It sends
    /// no second op-0x38, and nothing else either; it waits for the server. Retail
    /// s257 (client port 58728 → 52036, gameLift 18.170.225.43) shows the server
    /// speaking first on the new peer, two seconds after the connect, under the old
    /// key. A server that waits for ciphertext (`rebind_encrypted_peer`) deadlocks
    /// with that client until the old peer times out, which concedes the match.
    ///
    /// Identity: the CONNECT `data` (per client process, constant across its
    /// reconnects) AND the source IP must both match exactly one connected player.
    /// Neither alone is enough. An IP is shared by a household or a carrier NAT (the
    /// #430 reporter's IP also carries another player's matches), and requiring the
    /// IP stops a guessed 32-bit value from claiming a stranger's slot. `data == 0`
    /// is never treated as identity.
    ///
    /// Left alone, because they are not reconnects: a match that has finished (a
    /// re-queue from the same process carries the same `data`), and an IP that a
    /// fresh reservation is waiting for (matchmaking just gave it a new match).
    ///
    /// #506 widens this, behind [`ReconnectPolicy::new_ip`]: the IP may differ when
    /// the slot's account has made an authenticated request from the new IP during
    /// this match (see [`ReconnectPolicy`]). The CONNECT `data` must still match,
    /// and the slot may be live or parked (its peer already dropped).
    pub fn note_connect(&self, peer: SocketAddr, data: u32) -> Option<EncryptedPeerRebind> {
        self.connect_data.lock().unwrap().insert(peer, data);
        self.note_connect_bar(peer, Instant::now());
        self.try_reconnect_rebind(peer, data)
    }

    /// Remember, for the lifetime of the ENet peer that just connected at `peer`,
    /// the match it was a stale socket of at CONNECT time, if any (#681).
    fn note_connect_bar(&self, peer: SocketAddr, now: Instant) {
        let bar = {
            let matches = self.matches.lock().unwrap();
            let owners = self.addr_owner.lock().unwrap();
            owners
                .get(&peer)
                .and_then(|&(owner, at)| still_bars(&matches, owner, at, now).then_some(owner))
        };
        let mut bars = self.connect_bar.lock().unwrap();
        match bar {
            Some(owner) => bars.insert(peer, owner),
            None => bars.remove(&peer),
        };
    }

    fn try_reconnect_rebind(&self, peer: SocketAddr, data: u32) -> Option<EncryptedPeerRebind> {
        if data == 0 {
            return None;
        }
        let mut addr_index = self.addr_index.lock().unwrap();
        if addr_index.contains_key(&peer) {
            return None;
        }
        let mut matches = self.matches.lock().unwrap();
        if matches
            .values()
            .any(|m| m.accepts_new_connection() && m.expected_ip_to_slot.contains_key(&peer.ip()))
        {
            return None;
        }
        let mut candidate: Option<(Uuid, usize, SocketAddr, bool)> = None;
        for (gsid, m) in matches.iter() {
            if m.instance.is_finished() {
                continue;
            }
            for (player_idx, player) in m.players.iter().enumerate() {
                if player.connect_data != Some(data) {
                    continue;
                }
                // The exact old address only comes back for a parked slot (its
                // address left `addr_index` when the peer dropped).
                if player.addr == peer && player.dropped_at.is_none() {
                    continue;
                }
                let same_ip = player.addr.ip() == peer.ip();
                if !same_ip && !(self.reconnect.new_ip && m.slot_account_seen_at(player, peer.ip()))
                {
                    continue;
                }
                if candidate.is_some() {
                    warn!("match registry: refusing ambiguous reconnect rebind for {peer}");
                    return None;
                }
                candidate = Some((*gsid, player_idx, player.addr, same_ip));
            }
        }
        let (gsid, player_idx, old_peer, same_ip) = candidate?;
        let now = Instant::now();
        // The CONNECT `data` word is per process, not per match: the socket of the
        // player's PREVIOUS match dialling again carries the same word from the same
        // IP. Rebinding to it strands the slot on a dead socket (#681).
        if let Some(owner) = self.stale_owner(&matches, peer, gsid, now) {
            warn!(
                "match registry: refusing reconnect rebind {old_peer} → {peer} in match {gsid}: \
                 {peer} belonged to match {owner} (stale socket of a previous match; same ENet \
                 connect data {data:#010x})"
            );
            return None;
        }
        let m = matches
            .get_mut(&gsid)
            .expect("reconnect candidate match exists");
        let parked = m.players[player_idx].dropped_at.is_some();
        info!(
            "match registry: reconnect rebind {old_peer} → {peer} in match {gsid} \
             (same ENet connect data {data:#010x}; {}{})",
            if same_ip {
                "same IP"
            } else {
                "new IP seen on the slot's authenticated account"
            },
            if parked { "; slot was parked" } else { "" },
        );
        let rebind = migrate_player(m, &mut addr_index, player_idx, peer);
        self.note_addr_owner(old_peer, gsid, now);
        self.note_addr_owner(peer, gsid, now);
        self.clear_connect_bar(peer);
        Some(rebind)
    }

    /// A WebSocket peer at `peer` opened for `player_session_id` (an authenticated
    /// upgrade, see `ws_transport`). When that id names a player already admitted
    /// into an unfinished match, this is the browser's mid-match resume: the
    /// client keeps its key and nonce, sends nothing, and waits for the server to
    /// speak (the WebSocket form of the #430 ENet reconnect). Move the slot here
    /// and return the current-state replay, encrypted under the existing key.
    ///
    /// Resumed: a parked slot (its socket dropped inside the reconnect grace), from
    /// either transport; and a slot still bound to an older WebSocket peer whose
    /// Disconnect the ENet thread has not drained yet. The older socket is then the
    /// abandoned generation and the caller closes it. A live ENet slot is never
    /// taken over by a socket.
    ///
    /// Not resumed (`None`, today's behaviour): an id with no admitted player (a
    /// fresh match still needs its op-0x38), a finished match, or an id that is
    /// already bound to `peer`.
    pub fn resume_ws(
        &self,
        peer: SocketAddr,
        player_session_id: &str,
    ) -> Option<EncryptedPeerRebind> {
        if player_session_id.is_empty() {
            return None;
        }
        let mut addr_index = self.addr_index.lock().unwrap();
        if addr_index.contains_key(&peer) {
            return None;
        }
        let mut matches = self.matches.lock().unwrap();
        let mut candidate: Option<(Uuid, usize)> = None;
        for (gsid, m) in matches.iter() {
            if m.instance.is_finished() {
                continue;
            }
            for (player_idx, player) in m.players.iter().enumerate() {
                if player.player_session_id != player_session_id {
                    continue;
                }
                let parked = player.dropped_at.is_some();
                if !parked && !crate::arena::ws_transport::is_ws_addr(&player.addr) {
                    continue;
                }
                if candidate.is_some() {
                    warn!(
                        "match registry: refusing ambiguous WebSocket resume for psess \
                         {player_session_id}"
                    );
                    return None;
                }
                candidate = Some((*gsid, player_idx));
            }
        }
        let (gsid, player_idx) = candidate?;
        let m = matches
            .get_mut(&gsid)
            .expect("resume candidate match exists");
        let old_peer = m.players[player_idx].addr;
        let parked = m.players[player_idx].dropped_at.is_some();
        info!(
            "match registry: WebSocket resume {old_peer} → {peer} in match {gsid} (psess \
             {player_session_id}; {})",
            if parked {
                "slot was parked"
            } else {
                "old socket not yet closed"
            },
        );
        let rebind = migrate_player(m, &mut addr_index, player_idx, peer);
        let now = Instant::now();
        self.note_addr_owner(old_peer, gsid, now);
        self.note_addr_owner(peer, gsid, now);
        Some(rebind)
    }

    /// The `playerSessionId` `account` holds in an unfinished match it has already
    /// joined, if any: what an arena socket upgrade binds to once the session's
    /// remembered `MatchmakingSucceeded` is gone (a reconnected matchmaking socket
    /// forgets a match that no longer awaits the player). Only a slot whose psid
    /// was admitted counts, so this never opens a fresh match to anyone.
    pub fn resumable_psid(&self, account: Uuid) -> Option<String> {
        let matches = self.matches.lock().unwrap();
        for m in matches.values() {
            if m.instance.is_finished() {
                continue;
            }
            for (slot, acc) in m.slot_accounts.iter().enumerate() {
                if *acc != Some(account) {
                    continue;
                }
                let Some((psid, _)) = m.psid_to_slot.iter().find(|(_, s)| **s == slot) else {
                    continue;
                };
                if m.players.iter().any(|p| &p.player_session_id == psid) {
                    return Some(psid.clone());
                }
            }
        }
        None
    }

    /// Record that `account` made an authenticated HTTP request from `ip` (#506).
    /// Only accounts holding a slot in an unfinished match are remembered, on that
    /// match, so this is a no-op for everyone not fighting. Called for every
    /// authenticated request, so it holds one short lock and allocates nothing in
    /// the common case.
    pub fn note_account_ip(&self, account: Uuid, ip: IpAddr) {
        if !self.reconnect.new_ip {
            return;
        }
        let mut added = false;
        for m in self.matches.lock().unwrap().values_mut() {
            if m.instance.is_finished() {
                continue;
            }
            for slot in 0..m.slot_accounts.len() {
                if m.slot_accounts[slot] != Some(account) {
                    continue;
                }
                let seen = &mut m.slot_seen_ips[slot];
                if !seen.contains(&ip) && seen.len() < MAX_SEEN_IPS_PER_SLOT {
                    seen.push(ip);
                    added = true;
                    info!(
                        "match registry: match {} slot {slot} account {account} seen at {ip}",
                        m.game_session_id
                    );
                }
            }
        }
        if added {
            self.reconnect_recheck
                .store(true, std::sync::atomic::Ordering::Release);
        }
    }

    /// Which fighter slots opted out of seeing Guffaw (tracker #678): slot `i` is
    /// ticket `i`, as for [`Self::set_slot_accounts`].
    pub fn set_slot_hides_guffaw(&self, game_session_id: Uuid, hides: &[bool]) {
        if let Some(m) = self.matches.lock().unwrap().get_mut(&game_session_id) {
            for (slot, hide) in hides.iter().enumerate() {
                m.instance.set_slot_hides_guffaw(slot, *hide);
            }
        }
    }

    /// Ping fairplay for match `game_session_id`: both switches and the
    /// parameters (the setting, read by the matchmaker at allocation —
    /// [`crate::arena::ping_fairplay`]).
    pub fn set_fairplay(
        &self,
        game_session_id: Uuid,
        fairplay: crate::arena::ping_fairplay::FairplaySwitches,
    ) {
        if let Some(m) = self.matches.lock().unwrap().get_mut(&game_session_id) {
            m.instance.set_fairplay_enabled(fairplay.enabled);
            m.instance.set_fairplay_ai_enabled(fairplay.ai_enabled);
            m.instance.set_fairplay_tuning(fairplay.tuning);
        }
    }

    /// Tell match `game_session_id` which account holds each ticket slot (#506),
    /// in ticket order (the order its `player_session_ids` were allocated in).
    pub fn set_slot_accounts(&self, game_session_id: Uuid, accounts: &[Option<Uuid>]) {
        if let Some(m) = self.matches.lock().unwrap().get_mut(&game_session_id) {
            for (slot, account) in accounts.iter().enumerate().take(m.slot_accounts.len()) {
                m.slot_accounts[slot] = *account;
            }
        }
    }

    /// After an account sighting added an IP (#506), retry every connected peer
    /// that is not in a match: its reconnect may have arrived before the request
    /// that proves who it is. Returns the new address with its rebind, for the ENet
    /// thread to apply exactly as a connect-time rebind. Cheap when nothing changed.
    pub fn recheck_reconnects(&self) -> Vec<(SocketAddr, EncryptedPeerRebind)> {
        if !self
            .reconnect_recheck
            .swap(false, std::sync::atomic::Ordering::AcqRel)
        {
            return Vec::new();
        }
        let waiting: Vec<(SocketAddr, u32)> = {
            let addr_index = self.addr_index.lock().unwrap();
            self.connect_data
                .lock()
                .unwrap()
                .iter()
                .filter(|(addr, data)| **data != 0 && !addr_index.contains_key(addr))
                .map(|(addr, data)| (*addr, *data))
                .collect()
        };
        waiting
            .into_iter()
            .filter_map(|(addr, data)| Some((addr, self.try_reconnect_rebind(addr, data)?)))
            .collect()
    }

    /// The ENet peer at `peer` dropped. When [`ReconnectPolicy::grace`] is set and
    /// it was a player in an unfinished match, park its slot instead of conceding
    /// (#506) and return true; the caller then skips [`Self::peer_departed`]. A
    /// parked slot is resumed by a reconnect or conceded by
    /// [`Self::expire_parked`] once the grace runs out.
    pub fn park_departed(&self, peer: &SocketAddr, now: Instant) -> bool {
        let Some(grace) = self.reconnect.grace else {
            return false;
        };
        let mut addr_index = self.addr_index.lock().unwrap();
        let Some(gsid) = addr_index.get(peer).copied() else {
            return false;
        };
        let mut matches = self.matches.lock().unwrap();
        let Some(m) = matches.get_mut(&gsid) else {
            return false;
        };
        if m.instance.is_finished() {
            return false;
        }
        let Some(player) = m.players.iter_mut().find(|p| &p.addr == peer) else {
            return false;
        };
        player.dropped_at = Some(now);
        addr_index.remove(peer);
        // The ENet peer at this address is gone; only a NEW connect may resume it.
        self.connect_data.lock().unwrap().remove(peer);
        self.connect_bar.lock().unwrap().remove(peer);
        info!(
            "match registry: {peer} dropped from match {gsid}; slot parked {grace:?} for a reconnect"
        );
        true
    }

    /// Concede every parked slot whose grace has run out (#506), exactly as an
    /// immediate departure would have. Returns the frames to send to survivors.
    pub fn expire_parked(&self, now: Instant) -> Vec<(SocketAddr, u8, Vec<u8>)> {
        let Some(grace) = self.reconnect.grace else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut matches = self.matches.lock().unwrap();
        let mut emptied = Vec::new();
        for (gsid, m) in matches.iter_mut() {
            let expired: Vec<SocketAddr> = m
                .players
                .iter()
                .filter(|p| {
                    p.dropped_at
                        .is_some_and(|at| now.saturating_duration_since(at) >= grace)
                })
                .map(|p| p.addr)
                .collect();
            // Only a match THIS expiry emptied is removed here. A match that has no
            // players because nobody has dialled yet is `sweep_expired`'s concern;
            // removing it made every fresh match vanish before its op-0x38 (#603
            // regression, prod 2026-11-15).
            if expired.is_empty() {
                continue;
            }
            for addr in expired {
                info!("match registry: {addr} did not reconnect to match {gsid} within {grace:?}");
                self.note_addr_owner(addr, *gsid, now);
                out.extend(depart_player(m, &addr, now));
            }
            if m.players.is_empty() {
                emptied.push(*gsid);
            }
        }
        for gsid in emptied {
            if let Some(m) = matches.remove(&gsid) {
                self.note_retired(&m, now);
            }
            info!("match registry: match {gsid} empty, removed");
        }
        out
    }

    /// Forget the CONNECT `data` of an address whose ENet peer is gone.
    pub fn forget_connect(&self, peer: &SocketAddr) {
        self.connect_data.lock().unwrap().remove(peer);
        self.connect_bar.lock().unwrap().remove(peer);
        self.cross_ip_pending.lock().unwrap().remove(peer);
    }

    /// Drop a peer from its match (disconnect). When the last player leaves, the
    /// match is removed and its capacity permit released.
    pub fn remove(&self, peer: &SocketAddr) {
        let Some(gsid) = self.addr_index.lock().unwrap().remove(peer) else {
            return;
        };
        self.note_addr_owner(*peer, gsid, Instant::now());
        let mut matches = self.matches.lock().unwrap();
        if let Some(m) = matches.get_mut(&gsid) {
            m.players.retain(|p| &p.addr != peer);
            if m.players.is_empty() {
                if let Some(m) = matches.remove(&gsid) {
                    // drops the permit → frees a Semaphore slot
                    self.note_retired(&m, Instant::now());
                }
                info!("match registry: match {gsid} empty, removed");
            } else {
                info!(
                    "match registry: {peer} left match {gsid} [{}/{}]",
                    m.players.len(),
                    m.capacity
                );
            }
        }
    }

    pub fn active_count(&self) -> usize {
        self.matches.lock().unwrap().len()
    }

    /// Match slots still free (permits not held by a live or lingering match).
    pub fn free_slots(&self) -> usize {
        self.semaphore.available_permits()
    }

    /// Whether every match slot is taken right now, folded into the capacity episode:
    /// returns when the current full stretch began (`None` when a slot is free).
    pub fn observe_capacity(&self, now: Instant) -> Option<Instant> {
        self.capacity.observe(self.free_slots() == 0, now)
    }

    /// How long every match slot has been taken (`None` when a slot is free).
    pub fn full_for(&self, now: Instant) -> Option<Duration> {
        self.capacity.full_for(self.free_slots() == 0, now)
    }

    pub fn has_match(&self, game_session_id: Uuid) -> bool {
        self.matches.lock().unwrap().contains_key(&game_session_id)
    }

    /// The match exists AND is still undecided. A matchmaking ticket stays bound to its
    /// match only this long: once the match has a winner the player is on the result
    /// screen, and a new `matches/create` is a new search, not a duplicate (#293).
    pub fn has_undecided_match(&self, game_session_id: Uuid) -> bool {
        self.matches
            .lock()
            .unwrap()
            .get(&game_session_id)
            .is_some_and(|m| !m.instance.is_decided() && !m.instance.is_setup_aborted())
    }

    /// The match is still filling and the fighter slot of `player_session_id` has no connection
    /// bound to it yet. A replayed `Succeeded` goes only to a player this is true for —
    /// never to one already connecting, whose client is past matchmaking.
    pub fn awaits_player(&self, game_session_id: Uuid, player_session_id: &str) -> bool {
        let matches = self.matches.lock().unwrap();
        let Some(m) = matches.get(&game_session_id) else {
            return false;
        };
        if m.reached_capacity || m.abandoned || m.players.len() >= m.capacity {
            return false;
        }
        // A connected peer whose fighter slot is not known yet (shared NAT, or a UDP
        // source that differs from the HTTP one) may well BE this player. Don't guess:
        // a duplicate `Succeeded` to a client that is already connecting is worse than
        // a missed replay, which the sweep still turns into a clean disconnect.
        if m.players
            .iter()
            .any(|p| !m.peer_to_slot.contains_key(&p.addr))
        {
            return false;
        }
        match m.psid_to_slot.get(player_session_id) {
            Some(slot) => !m.peer_to_slot.values().any(|s| s == slot),
            None => false,
        }
    }

    /// A player abandoned its ticket for this match (a `matches/{id}/cancel` after
    /// `Succeeded`). If the match never filled, nobody is coming: mark it so the sweep
    /// reclaims it (once it is [`ABANDONED_MIN_AGE`] old) and releases whoever is
    /// already waiting in it, rather than holding them for the rest of
    /// [`CONNECT_DEADLINE`]. A match that has filled is a
    /// fight in progress and is left alone (leaving it is a concession, handled on
    /// disconnect). Returns whether the match was marked.
    pub fn abandon_unfilled(&self, game_session_id: Uuid) -> bool {
        let mut matches = self.matches.lock().unwrap();
        match matches.get_mut(&game_session_id) {
            Some(m) if !m.reached_capacity => {
                m.abandoned = true;
                true
            }
            _ => false,
        }
    }

    #[cfg(test)]
    pub(crate) fn decide_for_test(&self, game_session_id: Uuid, winner: usize) {
        if let Some(m) = self.matches.lock().unwrap().get_mut(&game_session_id) {
            m.instance.decide_for_test(winner);
        }
    }

    /// An ENet peer disconnected. Like [`remove`](Self::remove), but first — if the
    /// peer left a LIVE match with an opponent still present — award that opponent the
    /// match by concession and return the immediate victory frames (already encrypted
    /// under the surviving peer's key, ready for the ENet send path). The match-end
    /// walk that follows rides `tick_matches` exactly as a normal win does; the
    /// surviving match stays alive (it reached capacity, so `sweep_expired` leaves it).
    ///
    /// Returns an empty vec for a normal end-of-match teardown disconnect (the engine
    /// no-ops when already ending) or a solo/bot match with no opponent to award.
    pub fn peer_departed(&self, peer: &SocketAddr, now: Instant) -> Vec<(SocketAddr, u8, Vec<u8>)> {
        let Some(gsid) = self.addr_index.lock().unwrap().remove(peer) else {
            return Vec::new();
        };
        self.note_addr_owner(*peer, gsid, now);
        let mut out = Vec::new();
        let mut matches = self.matches.lock().unwrap();
        if let Some(m) = matches.get_mut(&gsid) {
            out = depart_player(m, peer, now);
            if m.players.is_empty() {
                matches.remove(&gsid);
                info!("match registry: match {gsid} empty, removed");
            }
        }
        out
    }

    /// How many HUMANS are in a live match right now.
    ///
    /// Counts connected peers, because a bot never has one — a solo-vs-bot match
    /// contributes exactly 1. This is the matchmaker's "is anyone else actually
    /// playing" signal, and counting peers rather than logins is what makes it
    /// self-healing: a match that ends frees its peers immediately, and one that was
    /// allocated but never connected contributes 0, so nobody is ever made to wait
    /// on a ghost.
    pub fn live_human_count(&self) -> usize {
        self.matches
            .lock()
            .unwrap()
            .values()
            .map(|m| m.players.len())
            .sum()
    }
    /// Human-vs-human matches in progress: two (or more) peer slots, every one of
    /// which connected at least once, not yet through the post-match walk.
    ///
    /// The one-wait rule (#887)'s "people are fighting each other" signal. Distinct from
    /// [`live_human_count`](Self::live_human_count), which also counts a human in a bot
    /// match. An allocated pair whose opponent never connected is not counted — it is a
    /// reservation, not a fight, and the sweep reclaims it. Nor is a match with a
    /// player parked in the #506 reconnect grace: nobody is fighting there until the
    /// player comes back, and holding AI back from everyone else for it is wrong.
    pub fn live_pvp_count(&self) -> usize {
        self.matches
            .lock()
            .unwrap()
            .values()
            .filter(|m| {
                is_pvp(m)
                    && !m.instance.is_finished()
                    && m.players.iter().all(|p| p.dropped_at.is_none())
            })
            .count()
    }

    /// When match `game_session_id` left the registry, if it did within the last hour.
    pub fn match_ended_at(&self, game_session_id: Uuid) -> Option<Instant> {
        self.ended.lock().unwrap().get(&game_session_id).copied()
    }

    /// When the last human-vs-human match left the registry, if one has.
    pub fn last_pvp_end(&self) -> Option<Instant> {
        *self.last_pvp_end.lock().unwrap()
    }

    /// Record a retiring match's end for the one-wait rule (#887). Only a real
    /// human-vs-human fight counts; a solo-vs-bot match or a never-joined pair does not.
    fn note_retired(&self, m: &Match, now: Instant) {
        for p in &m.players {
            self.note_addr_owner(p.addr, m.game_session_id, now);
        }
        {
            let mut ended = self.ended.lock().unwrap();
            ended.retain(|_, at| now.saturating_duration_since(*at) < ENDED_MEMORY);
            ended.insert(m.game_session_id, now);
        }
        if is_pvp(m) {
            let mut last = self.last_pvp_end.lock().unwrap();
            if last.map_or(true, |t| t < now) {
                *last = Some(now);
            }
        }
    }

    /// Test seam: pretend a human-vs-human match ended at `at`.
    #[cfg(test)]
    pub(crate) fn set_last_pvp_end_for_test(&self, at: Option<Instant>) {
        *self.last_pvp_end.lock().unwrap() = at;
    }

    /// Every character uuid currently inside a live match.
    ///
    /// Owner's rule, 2026-09-23: a bot "should be a copy, not the character
    /// playing". `is_self_match` already stops a ghost being built from the
    /// human it is fighting; this is the wider case — someone ELSE's match. A
    /// character handed out as a bot while its owner is in a fight is the live
    /// character, not a copy of it, however careful the economy is afterwards.
    pub fn characters_in_live_matches(&self) -> std::collections::HashSet<String> {
        self.matches
            .lock()
            .unwrap()
            .values()
            .flat_map(|m| m.instance.fighter_character_uuids())
            .map(|u| u.to_lowercase())
            .collect()
    }

    /// Is `character_uuid` a HUMAN fighter in a live match? Bot copies do not count,
    /// and neither does a match that is already decided (#871): a loadout saved on
    /// the results screen has no next round to be adopted for.
    pub fn has_live_human(&self, character_uuid: &str) -> bool {
        self.matches
            .lock()
            .unwrap()
            .values()
            .any(|m| !m.instance.is_decided() && m.instance.human_slot_of(character_uuid).is_some())
    }

    /// Hand a loadout rebuilt from the character row to the live match that human is
    /// fighting in; it is adopted at the next between-rounds beat (report #232).
    /// False when that character is not a human in any live match.
    pub fn stage_between_rounds_loadout(&self, character_uuid: &str, lo: Loadout) -> bool {
        let mut matches = self.matches.lock().unwrap();
        match matches.values_mut().find(|m| {
            !m.instance.is_decided() && m.instance.human_slot_of(character_uuid).is_some()
        }) {
            Some(m) => m.instance.stage_between_rounds_loadout(character_uuid, lo),
            None => false,
        }
    }

    pub fn available_permits(&self) -> usize {
        self.semaphore.available_permits()
    }

    /// Whether the dangerous round-start freeze is active at this instant. Exposed
    /// in `/healthz` so a setup outage can be diagnosed without reading process
    /// environment or secrets from the host.
    pub fn debug_hold_active(&self) -> bool {
        self.debug_hold_active_at(Instant::now())
    }

    fn debug_hold_active_at(&self, now: Instant) -> bool {
        self.debug_hold
            && self
                .debug_hold_expires_at
                .map(|expires_at| now < expires_at)
                .unwrap_or(true)
    }

    /// Reclaim leaked/abandoned matches + their capacity permits — called
    /// periodically by the ENet serve loop. The matchmaker acquires a permit in
    /// `allocate`, but it is otherwise only released when the LAST player
    /// disconnects (`remove`); a paired match whose clients never ENet-connect
    /// would hold it forever. Reclaim when under-capacity past `CONNECT_DEADLINE`
    /// (an opponent never connected — the abandoned-`Succeeded` leak) or older than
    /// `MATCH_MAX_AGE` (safety net for a stuck full match). Dropping the `Match`
    /// frees its `Semaphore` slot. Collect-then-purge so the locks never nest.
    ///
    /// Returns the peers that WERE connected to a reclaimed match, so the ENet loop can
    /// disconnect them (#375) — see [`ReclaimedPeer`].
    pub fn sweep_expired(&self, now: Instant) -> Vec<ReclaimedPeer> {
        // DEBUG-HOLD: suspend cleanup only during the bounded injection window.
        // Once it expires, already-held matches become reclaimable on this same
        // process; no restart or environment edit is required.
        if self.debug_hold_active_at(now) {
            return Vec::new();
        }
        let mut reclaimed: Vec<(Uuid, usize, usize, &'static str, Vec<SocketAddr>)> = Vec::new();
        {
            let mut matches = self.matches.lock().unwrap();
            let dead: Vec<Uuid> = matches
                .values()
                .filter(|m| {
                    let age = now.saturating_duration_since(m.created_at);
                    (m.players.len() < m.capacity
                        && !m.reached_capacity
                        && (age > CONNECT_DEADLINE || (m.abandoned && age > ABANDONED_MIN_AGE)))
                        || m.instance.is_setup_aborted()
                        || age > MATCH_MAX_AGE
                })
                .map(|m| m.game_session_id)
                .collect();
            for gsid in dead {
                if let Some(m) = matches.remove(&gsid) {
                    self.note_retired(&m, now);
                    let reason = if m.instance.is_setup_aborted() {
                        "opponent left before the backend match existed"
                    } else if m.players.len() < m.capacity {
                        if m.abandoned {
                            "opponent never connected; ticket cancelled"
                        } else {
                            "opponent never connected"
                        }
                    } else {
                        "max age"
                    };
                    let addrs: Vec<SocketAddr> = m.players.iter().map(|p| p.addr).collect();
                    reclaimed.push((gsid, m.players.len(), m.capacity, reason, addrs));
                    // `m` (with its `_permit`) drops here → a Semaphore slot is freed.
                }
            }
        }
        if reclaimed.is_empty() {
            return Vec::new();
        }
        let dead_gsids: std::collections::HashSet<Uuid> =
            reclaimed.iter().map(|(g, ..)| *g).collect();
        {
            let mut addr_index = self.addr_index.lock().unwrap();
            for (_, _, _, _, addrs) in &reclaimed {
                for a in addrs {
                    addr_index.remove(a);
                }
            }
        }
        self.pending
            .lock()
            .unwrap()
            .retain(|_, gsid| !dead_gsids.contains(gsid));
        let mut released = Vec::new();
        for (gsid, connected, capacity, reason, addrs) in &reclaimed {
            warn!(
                "match registry: reclaimed match {gsid} ({reason}; {connected}/{capacity} connected) — {} slot(s) free of {}",
                self.semaphore.available_permits(),
                self.max_matches
            );
            let code = if connected < capacity {
                disconnect_reason::NOT_ENOUGH_PLAYERS
            } else {
                disconnect_reason::TIMEOUT
            };
            released.extend(
                addrs
                    .iter()
                    .map(|&addr| ReclaimedPeer { addr, reason: code }),
            );
        }
        released
    }

    /// Drive the per-match tick: server-initiated s2c (the flow-control state
    /// machine, plus DoT/cooldown/round logic in Phase C). Called once per ENet
    /// service-loop iteration. Returns `(target peer addr, encrypted user-data)`
    /// to send. Same lock discipline as `handle_live_user_data` — short,
    /// synchronous, never held across `.await`.
    pub fn tick_matches(&self, now: Instant) -> Vec<(SocketAddr, u8, Vec<u8>)> {
        let mut matches = self.matches.lock().unwrap();
        let mut out = Vec::new();
        for m in matches.values_mut() {
            m.note_decided(now);
            // IDENTITY GATE. The engine fires its whole round-start burst — spawns,
            // avatars, the opponent op54 profile — on the single tick where
            // `connected >= expected_peers`, and every frame in it is addressed by
            // FIGHTER SLOT. If a peer's slot is still unknown at that moment the burst
            // is addressed by admission order instead, and when admission order ≠ ticket
            // order the two players' identities are swapped for the whole match (each
            // renders the opponent with its own appearance). So while the FSM is still
            // in `Connecting`, report ZERO connected peers until every slot is bound —
            // holding the burst, not the match: `slot_binding_ready` gives up after a
            // bounded `SLOT_BIND_GRACE` and proceeds on FIFO with an `error!`.
            let ready = !m.instance.is_connecting() || m.slot_binding_ready(now);
            let connected = if ready { m.players.len() } else { 0 };
            for (target, mut user_data) in m.instance.on_tick(connected, now) {
                // Resolve fighter slot → peer addr (authoritative map; loud FIFO
                // fallback — same as `handle_live_user_data`).
                let Some(target_addr) = m.peer_for_slot(target) else {
                    continue;
                };
                let Some(tp) = m.players.iter().find(|p| p.addr == target_addr) else {
                    continue;
                };
                // Retail ENet channel from the PLAINTEXT (carrier + GMID, s506 map)
                // before encrypting under the TARGET's key.
                let channel = crate::arena::combat::messages::retail_channel(&user_data);
                log_round_start_timing(&m.game_session_id, target, channel, &user_data, "tick");
                let key = tp.crypto.key;
                let nonce = tp.crypto.nonce;
                let addr = tp.addr;
                chacha20_legacy_xor(&mut user_data, &key, &nonce);
                out.push((addr, channel, user_data));
            }
        }
        out
    }

    /// #871: keep each peer of a match that just reached `Finished` (key included)
    /// so frames it sends between now and the ENet disconnect can still be named.
    fn remember_retired_peers(&self, m: &Match, now: Instant) {
        let mut pm = self.post_match.lock().unwrap();
        pm.retain(|_, e| {
            e.anchor()
                .is_some_and(|a| now.saturating_duration_since(a) < POST_MATCH_MEMORY)
        });
        for p in &m.players {
            let e = pm
                .entry(p.addr)
                .and_modify(|e| {
                    if e.game_session_id != m.game_session_id {
                        *e = m.post_match_peer(&p.addr);
                    }
                })
                .or_insert_with(|| m.post_match_peer(&p.addr));
            e.decided_at = e.decided_at.or(m.decided_at);
            e.finished_at = Some(now);
            e.crypto = Some(p.crypto.clone());
        }
    }

    /// #871: an inbound frame from an address that is NOT in a live match. If the
    /// address belonged to a match that recently reached `Finished` and the frame
    /// decrypts under that peer's key, log it (capped) and report what was done:
    /// nothing — the match is gone, so no reply is sent. `None` when the address
    /// has no retired match or the frame is not that peer's ciphertext.
    pub fn note_retired_peer_inbound(
        &self,
        peer: &SocketAddr,
        data: &[u8],
        now: Instant,
    ) -> Option<PostMatchNote> {
        let mut pm = self.post_match.lock().unwrap();
        let e = pm.get_mut(peer)?;
        let fresh = e
            .finished_at
            .is_some_and(|f| now.saturating_duration_since(f) < POST_MATCH_MEMORY);
        if !fresh {
            return None;
        }
        let c = e.crypto.as_ref()?;
        let mut plain = data.to_vec();
        chacha20_legacy_xor(&mut plain, &c.key, &c.nonce);
        if plain.first() != Some(&0x84) {
            return None;
        }
        Some(record_post_match(e, peer, "retired", &plain, now, || {
            "dropped: the match already left the registry, no reply sent".to_string()
        }))
    }

    /// Collect + RETIRE every match whose FSM has reached the terminal
    /// `Finished` state (the post-match MatchState walk completed at
    /// `DisconnectingPlayersAfterMatch`(19)). Returns the peer addresses of those
    /// matches so the ENet loop can actively DISCONNECT them — which is what the
    /// `DisconnectingPlayersAfterMatch` state literally is, and what makes the
    /// client leave the result screen and return to the arena lobby. The match is
    /// removed here (freeing its `Semaphore` permit + the addr-index entries), so a
    /// re-FIGHT gets a fresh allocation. Idempotent: a finished match is taken once.
    /// Same short-lock discipline as `tick_matches`.
    pub fn take_finished_peers(&self) -> Vec<SocketAddr> {
        let mut matches = self.matches.lock().unwrap();
        let finished: Vec<Uuid> = matches
            .values()
            .filter(|m| m.instance.is_finished())
            .map(|m| m.game_session_id)
            .collect();
        if finished.is_empty() {
            return Vec::new();
        }
        let mut addrs = Vec::new();
        for gsid in &finished {
            if let Some(m) = matches.remove(gsid) {
                let now = Instant::now();
                self.note_retired(&m, now);
                self.remember_retired_peers(&m, now);
                for p in &m.players {
                    addrs.push(p.addr);
                }
                info!(
                    "match registry: match {gsid} Finished (post-match walk complete) — \
                     disconnecting {} peer(s), freeing the slot",
                    m.players.len(),
                );
                // `m` (+ its `_permit`) drops here → a Semaphore slot is freed.
            }
        }
        drop(matches);
        {
            let mut addr_index = self.addr_index.lock().unwrap();
            for a in &addrs {
                addr_index.remove(a);
            }
        }
        let dead: std::collections::HashSet<Uuid> = finished.into_iter().collect();
        self.pending
            .lock()
            .unwrap()
            .retain(|_, gsid| !dead.contains(gsid));
        addrs
    }

    // -----------------------------------------------------------------------
    // DEBUG / experimental packet-injection harness (crate::arena::debug_inject).
    // Token-gated actix routes use these to list live peers and to fire
    // hand-crafted, correctly-encrypted s2c frames into a LIVE peer so we can
    // observe which packet advances the stuck client. Inert in normal operation
    // (the queue is empty). Disable by removing the debug routes / not setting
    // ARENA_DEBUG_TOKEN. See docs in `debug_inject.rs`.
    // -----------------------------------------------------------------------

    /// **DEBUG.** Snapshot every live match + its connected peers (addr, slot,
    /// character name, the per-peer s2c nonce). Read-only; one short lock.
    pub fn debug_list(&self) -> Vec<DebugMatchView> {
        let matches = self.matches.lock().unwrap();
        let mut out: Vec<DebugMatchView> = matches
            .values()
            .map(|m| DebugMatchView {
                game_session_id: m.game_session_id,
                order: m.order,
                capacity: m.capacity,
                phase: m.instance.state_name(),
                match_state: m.instance.match_state_code(),
                setup_step: m.instance.setup_step(),
                peers: m
                    .players
                    .iter()
                    .enumerate()
                    .map(|(slot, p)| DebugPeerView {
                        slot,
                        addr: p.addr,
                        player_session_id: p.player_session_id.clone(),
                        character_name: m.instance.fighter_display_name(slot).to_string(),
                        nonce_hex: hex_lower(&p.crypto.nonce),
                        last_carrier: p.last_carrier,
                        last_user_message_gmid: p.last_user_message_gmid,
                        last_match_state_ack: p.last_match_state_ack.clone(),
                        rebind_count: p.rebind_count,
                    })
                    .collect(),
            })
            .collect();
        out.sort_by_key(|m| m.order); // stable display order (allocation order)
        out
    }

    /// **DEBUG.** Resolve a match by `gameSessionId` (exact). Returns `None` if no
    /// such live match. Used by the inject route to validate the target up-front.
    pub fn debug_match_exists(&self, gsid: &Uuid) -> bool {
        self.matches.lock().unwrap().contains_key(gsid)
    }

    /// **DEBUG.** Queue a raw decrypted s2c `user_data` for injection into a live
    /// match's peer(s) on the next ENet tick. Returns how many connected peers the
    /// target currently resolves to (so the caller can 404 an empty match), without
    /// sending yet — the ENet loop owns the encrypt+send (see
    /// [`drain_debug_injections`](Self::drain_debug_injections)). `None` ⇒ no such match.
    pub fn debug_enqueue(
        &self,
        gsid: Uuid,
        target: DebugTarget,
        plaintext: Vec<u8>,
    ) -> Option<usize> {
        let resolved = {
            let matches = self.matches.lock().unwrap();
            let m = matches.get(&gsid)?;
            match target {
                DebugTarget::Slot(s) => usize::from(s < m.players.len()),
                DebugTarget::Both => m.players.len(),
            }
        };
        self.debug_inject_queue
            .lock()
            .unwrap()
            .push(DebugInjection {
                gsid,
                target,
                plaintext,
            });
        Some(resolved)
    }

    /// **DEBUG.** Drain the injection queue, encrypting each queued frame under the
    /// TARGET peer's `CryptoCtx` — the SAME encrypt path as `tick_matches` /
    /// `handle_live_user_data` (ChaCha20, counter 0, the peer's fixed nonce). Returns
    /// `(target peer addr, encrypted user-data)` for the ENet loop to send (routed
    /// by length, like the normal paths), plus a per-frame [`DebugInjectResult`] for
    /// the log line. Called once per ENet serve-loop iteration; a no-op (no lock
    /// contention beyond an empty-vec check) when nothing is queued.
    pub fn drain_debug_injections(&self) -> Vec<(SocketAddr, u8, Vec<u8>, DebugInjectResult)> {
        let queued: Vec<DebugInjection> = {
            let mut q = self.debug_inject_queue.lock().unwrap();
            if q.is_empty() {
                return Vec::new();
            }
            std::mem::take(&mut *q)
        };
        let mut out = Vec::new();
        let matches = self.matches.lock().unwrap();
        for inj in queued {
            let Some(m) = matches.get(&inj.gsid) else {
                warn!(
                    "arena DEBUG inject: match {} gone before send — dropping {} B frame",
                    inj.gsid,
                    inj.plaintext.len()
                );
                continue;
            };
            let slots: Vec<usize> = match inj.target {
                DebugTarget::Slot(s) if s < m.players.len() => vec![s],
                DebugTarget::Slot(_) => Vec::new(),
                DebugTarget::Both => (0..m.players.len()).collect(),
            };
            // Retail ENet channel from the injected PLAINTEXT (carrier + GMID).
            let channel = crate::arena::combat::messages::retail_channel(&inj.plaintext);
            for slot in slots {
                let p = &m.players[slot];
                let mut ct = inj.plaintext.clone();
                chacha20_legacy_xor(&mut ct, &p.crypto.key, &p.crypto.nonce);
                let result = DebugInjectResult {
                    slot,
                    addr: p.addr,
                    nonce_hex: hex_lower(&p.crypto.nonce),
                    ciphertext_len: ct.len(),
                };
                out.push((p.addr, channel, ct, result));
            }
        }
        out
    }
}

/// Lowercase-hex a byte slice (DEBUG peer/nonce display; no extra dep).
fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// Random 32-byte X25519 secret + its public key (X25519 clamps internally).
pub(crate) fn gen_keypair() -> ([u8; 32], [u8; 32]) {
    let sk: [u8; 32] = rand::rng().random();
    let pk = x25519_public(&sk);
    (sk, pk)
}

/// Random 8-byte nonce (ChaCha20 counter stays 0; all variation is in the nonce).
pub(crate) fn gen_nonce() -> [u8; 8] {
    rand::rng().random()
}

/// What a decoded inbound datagram produced on the raw path: the decoded opcode
/// (for logging), the s2c reply datagrams to send to the addressed peer (already
/// ENet-framed + encrypted), and the match's resulting state name.
pub struct InboundOutcome {
    pub opcode: Option<u8>,
    pub replies: Vec<Vec<u8>>,
    pub state: &'static str,
}

/// What a decoded **live-host** (rusty_enet) SEND payload produced. Each reply is
/// `(target peer addr, encrypted user-data)` — the target may be the sender or the
/// opponent (relay); the ENet framing is rusty_enet's job, not ours.
pub struct LiveOutcome {
    pub opcode: Option<u8>,
    /// The decrypted marker byte (`0x84` c2s / `0xBE` s2c / `0xAC`); a value
    /// outside that set usually means a wrong key (handshake mismatch).
    pub marker: Option<u8>,
    /// `(target peer addr, retail ENet channel, encrypted user-data)`.
    pub replies: Vec<(SocketAddr, u8, Vec<u8>)>,
    pub state: &'static str,
}

/// Does this decrypted c2s frame plausibly carry the client's `playerSessionId`?
///
/// Two wire shapes are accepted, because binding EARLY is the whole point — the
/// identity burst is held until every peer is bound, so every frame we can legally
/// learn a psid from shortens that hold:
///   - **carrier byte == 20** — the flat dev/raw shape the existing tests use.
///   - **carrier `0x36` (`MSGTYPE_USERMESSAGE`, "op54") with GameMessageId 20 or 36**
///     — the retail shape. Byte 1 is the MessageType CARRIER, not the
///     `GameMessageId`; the GMID lives at NetData propId 3. `PlayerInfo`(20) is the
///     earliest identity-bearing c2s frame and `PlayerLoadoutReady`(36) the next, and
///     both are classified handshake (never combat) by
///     [`messages::is_noncombat_user_message`], so reading them here is free.
///
/// Deliberately NOT "scan every frame": a psid substring hit is unambiguous, but
/// restricting the scan to identity/handshake frames keeps a stray blob of client
/// data from ever being able to re-bind a player.
fn carries_player_session_id(plain: &[u8]) -> bool {
    if plain.get(1) == Some(&20) {
        return true;
    }
    matches!(
        crate::arena::combat::messages::user_message_gmid(plain),
        Some(20) | Some(36)
    )
}

/// Tracker #568 diagnostic: log when an opponent op54 PROFILE or an Avatar op50 SPAWN
/// is handed to ENet, with a millisecond wall clock, so the next affected match shows
/// whether the avatar (channel 0, one small frame) reaches the client before the
/// profile (channel 4, tens of KB, fragmented) that carries `HideHelmet`. No
/// behaviour change. (ENet acks of the last fragment are not observable through
/// rusty_enet 0.4's public API; `enet_host::send_to` logs the fragment estimate.)
fn log_round_start_timing(
    gsid: &Uuid,
    target_slot: usize,
    channel: u8,
    user_data: &[u8],
    path: &str,
) {
    use crate::arena::combat::messages::{TimingFrame, timing_frame};
    let Some(kind) = timing_frame(user_data) else {
        return;
    };
    let at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    match kind {
        TimingFrame::Profile {
            player_obj,
            hide_helmet,
        } => info!(
            "arena timing: gsid={gsid} to_slot={target_slot} frame=profile player_obj={player_obj} \
             hide_helmet={hide_helmet:?} channel={channel} bytes={} path={path} at_ms={at_ms}",
            user_data.len()
        ),
        TimingFrame::AvatarSpawn { avatar_obj, role } => info!(
            "arena timing: gsid={gsid} to_slot={target_slot} frame=avatar_spawn avatar_obj={avatar_obj} \
             role={role} channel={channel} bytes={} path={path} at_ms={at_ms}",
            user_data.len()
        ),
    }
}

/// Fighter-slot resolution from a decrypted identity-bearing c2s payload.
///
/// The client sends a GMID-20 PlayerInfo early in the session (carrier 0x84,
/// opcode byte = 20) that carries the playerSessionId as a string property.
/// By scanning the plaintext for a UTF-8 string that matches one of the keys in
/// `psid_to_slot` we can bind the peer's ENet admission slot → the correct
/// fighter slot (allocated by the matchmaker, which owns the psid→slot mapping).
///
/// The encoding used by Blades is a Pascal-style varint-length-prefixed UTF-8
/// string embedded in a serialised protobuf-like structure.  We do NOT have the
/// full schema, so instead we scan the payload for any substring that matches a
/// known psid exactly (they are 36-char UUIDs with dashes — unambiguous). If
/// found, return the fighter slot for that psid; otherwise None.
///
/// Safety: we hold the registry lock while this runs, so it is synchronous and
/// must be fast. The payload is at most a few hundred bytes — a linear scan is
/// perfectly acceptable.
fn extract_fighter_slot_from_playerinfo(
    plain: &[u8],
    psid_to_slot: &HashMap<String, usize>,
) -> Option<usize> {
    // Only attempt extraction on identity-bearing handshake frames (PlayerInfo /
    // PlayerLoadoutReady), in either the flat or the retail carrier-0x36 shape.
    if !carries_player_session_id(plain) {
        return None;
    }
    // psids are 36-char UUID strings ("xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx").
    // Scan the plaintext as a byte slice; look for each known psid as a substring.
    for (psid, &slot) in psid_to_slot {
        let needle = psid.as_bytes();
        if needle.len() > plain.len() {
            continue;
        }
        if plain.windows(needle.len()).any(|w| w == needle) {
            return Some(slot);
        }
    }
    None
}

/// Concede `peer`'s fighter slot to the opponent (if any) and drop the peer from
/// `m`. The caller removes `m` when it is left empty.
fn depart_player(m: &mut Match, peer: &SocketAddr, now: Instant) -> Vec<(SocketAddr, u8, Vec<u8>)> {
    let mut out = Vec::new();
    let gsid = m.game_session_id;
    let departed_slot = m.peer_to_slot.get(peer).copied();
    let opponent_present = m.players.iter().any(|p| &p.addr != peer);
    // Before the backend match exists there is no match to concede, bound slot or
    // not (a peer that never sent its PlayerInfo is unbound, and used to leave the
    // survivor in a dead match until MATCH_MAX_AGE). Retail aborts the setup: Match
    // → DisconnectingPlayersAfterMatch(19), no card, then a NotEnoughPlayers
    // disconnect, which `sweep_expired` sends. See `MatchInstance::abort_setup`.
    let aborted = if opponent_present {
        m.instance.abort_setup(now)
    } else {
        None
    };
    if let Some(frames) = aborted {
        for (target, mut user_data) in frames {
            let Some(target_addr) = m.peer_for_slot(target) else {
                continue;
            };
            if &target_addr == peer {
                continue;
            }
            let Some(tp) = m.players.iter().find(|p| p.addr == target_addr) else {
                continue;
            };
            let channel = crate::arena::combat::messages::retail_channel(&user_data);
            let (key, nonce, addr) = (tp.crypto.key, tp.crypto.nonce, tp.addr);
            chacha20_legacy_xor(&mut user_data, &key, &nonce);
            out.push((addr, channel, user_data));
        }
    } else if opponent_present {
        if let Some(slot) = departed_slot {
            for (target, mut user_data) in m.instance.concede_by_departure(slot, now) {
                let Some(target_addr) = m.peer_for_slot(target) else {
                    continue;
                };
                if &target_addr == peer {
                    continue; // never address the peer that just left
                }
                let Some(tp) = m.players.iter().find(|p| p.addr == target_addr) else {
                    continue;
                };
                let channel = crate::arena::combat::messages::retail_channel(&user_data);
                let (key, nonce, addr) = (tp.crypto.key, tp.crypto.nonce, tp.addr);
                chacha20_legacy_xor(&mut user_data, &key, &nonce);
                out.push((addr, channel, user_data));
            }
        }
    }
    // Drop the departed peer. The match survives on its remaining player(s).
    m.players.retain(|p| &p.addr != peer);
    m.peer_to_slot.remove(peer);
    if !m.players.is_empty() && m.instance.is_setup_aborted() {
        info!(
            "match registry: {peer} left match {gsid} [{}/{}] before the backend match \
             existed — setup aborted, the next sweep disconnects the survivor",
            m.players.len(),
            m.capacity
        );
    } else if !m.players.is_empty() {
        info!(
            "match registry: {peer} left match {gsid} [{}/{}] — opponent awarded the match",
            m.players.len(),
            m.capacity
        );
    }
    out
}

/// Move connected player `player_idx` of `m` to `peer`, keeping its crypto and
/// fighter slot, and build the current-state replay its new ENet generation needs.
fn migrate_player(
    m: &mut Match,
    addr_index: &mut HashMap<SocketAddr, Uuid>,
    player_idx: usize,
    peer: SocketAddr,
) -> EncryptedPeerRebind {
    let old_peer = m.players[player_idx].addr;
    m.players[player_idx].addr = peer;
    m.players[player_idx].dropped_at = None;
    m.players[player_idx].rebind_count = m.players[player_idx].rebind_count.saturating_add(1);
    if let Some(slot) = m.peer_to_slot.remove(&old_peer) {
        m.peer_to_slot.insert(peer, slot);
    }
    addr_index.remove(&old_peer);
    addr_index.insert(peer, m.game_session_id);
    // A reliable command is reliable only within one ENet peer generation. The
    // replacement PeerID has a new sequence space and cannot receive commands
    // queued on the old peer, so replay the CURRENT numeric MatchState plus its
    // flow trigger. This is deliberately a property UPDATE, not another object
    // spawn: Unity retains its replicated objects across the transport recovery,
    // and duplicate spawns can create a second opponent actor at a bad transform.
    let fighter_slot = m.peer_to_slot.get(&peer).copied().unwrap_or(player_idx);
    let mut replay = Vec::new();
    let key = m.players[player_idx].crypto.key;
    let nonce = m.players[player_idx].crypto.nonce;
    for mut plaintext in m.instance.replay_current_state(fighter_slot) {
        let channel = crate::arena::combat::messages::retail_channel(&plaintext);
        chacha20_legacy_xor(&mut plaintext, &key, &nonce);
        replay.push((channel, plaintext));
    }
    EncryptedPeerRebind {
        old_addr: old_peer,
        replay,
        held: Vec::new(),
    }
}

// The per-match state machine now lives in `crate::arena::combat::engine`
// (`MatchInstance`), driven by the real captured protocol (the flow-control
// stateName machine + authoritative combat). The placeholder FSM that used to
// live here — `PlayerLoadoutReady → PlayerWelcome + PlayerSpawnAvatar`,
// `PlayerCommand → PlayerStateChange`, `ConcedeMatch → MatchEndMatchMsg` — was
// removed: those opcodes never appear in real captures (see the combat module).

#[cfg(test)]
mod tests {
    use super::*;

    fn psid_map(pairs: &[(&str, usize)]) -> HashMap<String, usize> {
        pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect()
    }

    /// A fake op20 PlayerInfo plaintext: marker 0x84, GMID 20, then some bytes
    /// that embed the psid as a UTF-8 substring (simulating the wire encoding).
    fn fake_op20(psid: &str, extra_prefix: &[u8]) -> Vec<u8> {
        let mut buf = vec![0x84u8, 20u8];
        buf.extend_from_slice(extra_prefix);
        buf.extend_from_slice(psid.as_bytes());
        buf.extend_from_slice(b"\x00\x00trailing bytes");
        buf
    }

    /// **The signal the human-priority matchmaker runs on.** If this returns 0 while
    /// somebody is mid-match, the whole busy-fallback delay never triggers and two
    /// players keep getting bots — so it is worth pinning rather than assuming.
    ///
    /// Counting connected PEERS is what makes it right: a bot has no peer, so a
    /// solo-vs-bot match contributes exactly 1 (the human), and a match allocated but
    /// never connected contributes 0 so nobody waits on a ghost.
    #[test]
    fn live_human_count_counts_people_not_matches() {
        let reg = MatchRegistry::new(4);
        assert_eq!(reg.live_human_count(), 0, "empty arena");

        // A solo-vs-bot match: 1 peer slot, 2 fighters, 1 bot.
        let gsid = Uuid::new_v4();
        let psid = "aaaaaaaa-0000-0000-0000-000000000000";
        assert!(reg.allocate_with_bots(
            &[psid.to_string()],
            vec![Loadout::default(), Loadout::default()],
            gsid,
            1,
        ));
        assert_eq!(
            reg.live_human_count(),
            0,
            "allocated but nobody connected yet — a ghost must not make anyone wait"
        );

        // The human's ENet peer connects.
        let peer: SocketAddr = "10.0.0.1:5000".parse().unwrap();
        assert!(
            reg.admit(peer, psid, &[7u8; 32]).is_some(),
            "the peer should be admitted"
        );
        assert_eq!(
            reg.live_human_count(),
            1,
            "one human is now playing — the BOT in the same match must not be counted"
        );

        // They leave: the count must fall, or a departed player keeps delaying
        // everyone else forever.
        reg.remove(&peer);
        assert_eq!(
            reg.live_human_count(),
            0,
            "the count must fall when they leave"
        );
    }

    /// #430 identity rules for the connect-time reconnect rebind. The reporter's IP
    /// (84.130.178.201) also carried another player's matches that week, so an IP
    /// alone must never move a slot; the per-process ENet CONNECT `data` alone must
    /// not either. Only both together, and never `data == 0`.
    #[test]
    fn reconnect_rebind_needs_the_same_connect_data_and_ip() {
        const DATA: u32 = 0x76B7_F0F5; // retail s506's CONNECT data word
        let reg = MatchRegistry::new(4);
        assert!(reg.allocate_with_bots(
            &["solo".to_string()],
            vec![Loadout::default(), Loadout::default()],
            Uuid::new_v4(),
            1,
        ));
        let old: SocketAddr = "84.130.178.201:54465".parse().unwrap();
        assert!(
            reg.note_connect(old, DATA).is_none(),
            "first connect is no reconnect"
        );
        reg.admit_connection(old, &[3u8; 32]).expect("admitted");

        let housemate: SocketAddr = "84.130.178.201:40000".parse().unwrap();
        assert!(
            reg.note_connect(housemate, 0x1234_5678).is_none(),
            "same IP, another process: a housemate must not take the slot"
        );
        let stranger: SocketAddr = "10.99.0.48:38184".parse().unwrap();
        assert!(
            reg.note_connect(stranger, DATA).is_none(),
            "same data from another IP is not proof"
        );
        assert!(reg.is_active(&old), "nothing moved");

        let new: SocketAddr = "84.130.178.201:38184".parse().unwrap();
        let rebind = reg
            .note_connect(new, DATA)
            .expect("the client's own reconnect");
        assert_eq!(rebind.old_addr, old);
        assert!(reg.is_active(&new));
        assert!(!reg.is_active(&old));
        assert!(
            reg.peer_departed(&old, Instant::now()).is_empty(),
            "the abandoned generation's timeout no longer touches the match"
        );
        assert_eq!(
            reg.active_count(),
            1,
            "the match survives the old peer's timeout"
        );
        assert_eq!(reg.debug_list()[0].peers[0].rebind_count, 1);
    }

    #[test]
    fn a_zero_connect_data_word_is_not_identity() {
        let reg = MatchRegistry::new(4);
        assert!(reg.allocate_with_bots(
            &["solo".to_string()],
            vec![Loadout::default(), Loadout::default()],
            Uuid::new_v4(),
            1,
        ));
        let old: SocketAddr = "84.130.178.201:54465".parse().unwrap();
        reg.note_connect(old, 0);
        reg.admit_connection(old, &[3u8; 32]).expect("admitted");
        let new: SocketAddr = "84.130.178.201:38184".parse().unwrap();
        assert!(reg.note_connect(new, 0).is_none());
        assert!(reg.is_active(&old));
    }

    /// The same process re-queuing carries the same CONNECT `data`. When
    /// matchmaking has already reserved a fresh match for that IP, the new
    /// connection belongs there (its op-0x38 follows), not in the old match.
    #[test]
    fn reconnect_rebind_leaves_a_requeue_to_its_fresh_match() {
        const DATA: u32 = 0xABA5_AE1B; // retail s257
        let ip: IpAddr = "84.130.178.201".parse().unwrap();
        let reg = MatchRegistry::new(4);
        assert!(reg.allocate_with_bots(
            &["old".to_string()],
            vec![Loadout::default(), Loadout::default()],
            Uuid::new_v4(),
            1,
        ));
        let old = SocketAddr::new(ip, 54465);
        reg.note_connect(old, DATA);
        reg.admit_connection(old, &[3u8; 32]).expect("admitted");
        assert!(reg.allocate_with_bots_and_peer_ips(
            &["fresh".to_string()],
            vec![Loadout::default(), Loadout::default()],
            Uuid::new_v4(),
            1,
            &[Some(ip)],
            MatchRankingContext::default(),
        ));
        let new = SocketAddr::new(ip, 38184);
        assert!(reg.note_connect(new, DATA).is_none());
        assert!(reg.is_active(&old));
        assert!(!reg.is_active(&new));
    }

    #[test]
    fn encrypted_payload_rebinds_mobile_source_port() {
        let reg = MatchRegistry::new(4);
        let gsid = Uuid::new_v4();
        let psid = "aaaaaaaa-0000-0000-0000-000000000000";
        assert!(reg.allocate_with_bots(
            &[psid.to_string()],
            vec![Loadout::default(), Loadout::default()],
            gsid,
            1,
        ));

        let old_peer: SocketAddr = "109.56.118.105:44853".parse().unwrap();
        let new_peer: SocketAddr = "109.56.118.105:38510".parse().unwrap();
        let (client_sk, client_pk) = gen_keypair();
        let (server_pk, nonce) = reg
            .admit_connection(old_peer, &client_pk)
            .expect("old peer admitted");
        let key = x25519_shared(&client_sk, &server_pk);
        let mut encrypted = vec![0x84, 54, 0, 0, 0, 0];
        chacha20_legacy_xor(&mut encrypted, &key, &nonce);

        let rebound = reg
            .rebind_encrypted_peer(new_peer, &encrypted)
            .expect("the encrypted payload proves the replacement peer");
        assert_eq!(rebound.old_addr, old_peer);
        assert!(!reg.is_active(&old_peer));
        assert!(reg.is_active(&new_peer));
    }

    /// A source-port migration creates a brand-new ENet reliable sequence space.
    /// Prove the registry does not merely move the address: once the authoritative
    /// FSM is live, it also gives the replacement peer the current InRound Match
    /// property and StateTimeout flow trigger, encrypted under that peer's key.
    #[test]
    fn live_rebind_replays_current_match_state_and_records_client_ack() {
        let reg = MatchRegistry::new(4);
        let gsid = Uuid::new_v4();
        assert!(reg.allocate_with_bots(
            &["aaaaaaaa-0000-0000-0000-000000000000".to_string()],
            vec![Loadout::default(), Loadout::default()],
            gsid,
            1,
        ));

        let old_peer: SocketAddr = "109.56.118.105:44853".parse().unwrap();
        let new_peer: SocketAddr = "109.56.118.105:38510".parse().unwrap();
        let (client_sk, client_pk) = gen_keypair();
        let (server_pk, nonce) = reg
            .admit_connection(old_peer, &client_pk)
            .expect("old peer admitted");
        let key = x25519_shared(&client_sk, &server_pk);

        let t0 = Instant::now();
        for i in 0..=320 {
            reg.tick_matches(t0 + Duration::from_millis(100 * i));
        }
        assert_eq!(reg.debug_list()[0].phase, "StateTimeout");

        let mut ack = crate::arena::combat::messages::match_state_change_ack(560, "StateTimeout");
        ack[0] = 0x84;
        let mut encrypted_ack = ack.clone();
        chacha20_legacy_xor(&mut encrypted_ack, &key, &nonce);

        let rebound = reg
            .rebind_encrypted_peer(new_peer, &encrypted_ack)
            .expect("ciphertext proves the replacement peer");
        assert_eq!(rebound.old_addr, old_peer);
        assert_eq!(rebound.replay.len(), 2, "numeric MatchState + flow trigger");

        let replay_plain: Vec<Vec<u8>> = rebound
            .replay
            .into_iter()
            .map(|(_, mut bytes)| {
                chacha20_legacy_xor(&mut bytes, &key, &nonce);
                bytes
            })
            .collect();
        assert_eq!(
            replay_plain[0][1], 0x35,
            "first repair is an op55 property update"
        );
        assert_eq!(
            arena_proto::parse_netdata(&replay_plain[0][2..]).int(5),
            Some(crate::arena::combat::state::MatchState::InRound as i64),
        );
        assert!(replay_plain[1].ends_with(b"StateTimeout"));

        // The real ENet path processes the same triggering ciphertext after the
        // migration. Pin the diagnostic evidence used to distinguish a client that
        // received/ACKed StateTimeout from one still parked before it.
        reg.handle_live_user_data(&new_peer, &encrypted_ack)
            .expect("replacement peer is now active");
        let peer = &reg.debug_list()[0].peers[0];
        assert_eq!(peer.rebind_count, 1);
        assert_eq!(peer.last_user_message_gmid, Some(80));
        assert_eq!(peer.last_match_state_ack.as_deref(), Some("StateTimeout"));
    }

    #[test]
    fn invalid_ciphertext_does_not_rebind_peer() {
        let reg = MatchRegistry::new(4);
        let gsid = Uuid::new_v4();
        let psid = "aaaaaaaa-0000-0000-0000-000000000000";
        assert!(reg.allocate_with_bots(
            &[psid.to_string()],
            vec![Loadout::default(), Loadout::default()],
            gsid,
            1,
        ));
        let old_peer: SocketAddr = "109.56.118.105:44853".parse().unwrap();
        reg.admit_connection(old_peer, &[7u8; 32])
            .expect("old peer admitted");
        let new_peer: SocketAddr = "109.56.118.105:38510".parse().unwrap();

        assert!(
            reg.rebind_encrypted_peer(new_peer, &[0x6b, 0xde, 0, 0, 0, 0])
                .is_none()
        );
        assert!(reg.is_active(&old_peer));
        assert!(!reg.is_active(&new_peer));
    }

    /// Once a match has filled, a later vacancy belongs to its result/concession
    /// walk. It must never become the oldest "free slot" selected for somebody's
    /// next matchmaking ticket.
    #[test]
    fn departed_filled_match_is_not_reused_for_a_new_connection() {
        let reg = MatchRegistry::new(4);
        let old_gsid = Uuid::new_v4();
        assert!(reg.allocate(
            &["old-a".to_string(), "old-b".to_string()],
            vec![Loadout::default(), Loadout::default()],
            old_gsid,
        ));
        let a: SocketAddr = "10.99.0.47:41000".parse().unwrap();
        let b: SocketAddr = "10.99.0.48:42000".parse().unwrap();
        reg.admit_connection(a, &[3u8; 32]).expect("old A admitted");
        reg.admit_connection(b, &[5u8; 32]).expect("old B admitted");
        reg.peer_departed(&b, Instant::now());

        let new_gsid = Uuid::new_v4();
        assert!(reg.allocate_with_bots(
            &["new-b".to_string()],
            vec![Loadout::default(), Loadout::default()],
            new_gsid,
            1,
        ));
        reg.admit_connection(b, &[7u8; 32]).expect("new B admitted");

        let addr_index = reg.addr_index.lock().unwrap();
        assert_eq!(
            addr_index.get(&b),
            Some(&new_gsid),
            "the re-queued peer must enter its fresh reservation, not the vacant old match"
        );
        drop(addr_index);
        let matches = reg.matches.lock().unwrap();
        assert_eq!(matches.get(&old_gsid).unwrap().players.len(), 1);
        assert_eq!(matches.get(&new_gsid).unwrap().players.len(), 1);
    }

    /// A fresh op-0x38 may arrive from the exact address still indexing a stuck
    /// previous match. The live host uses this predicate to retire the old generation
    /// before admitting the new key exchange.
    #[test]
    fn active_address_detects_and_enters_a_fresh_reservation() {
        let reg = MatchRegistry::new(4);
        let old_gsid = Uuid::new_v4();
        let addr: SocketAddr = "109.56.118.105:44853".parse().unwrap();
        assert!(reg.allocate_with_bots(
            &["old".to_string()],
            vec![Loadout::default(), Loadout::default()],
            old_gsid,
            1,
        ));
        reg.admit_connection(addr, &[3u8; 32])
            .expect("old peer admitted");

        let new_gsid = Uuid::new_v4();
        assert!(reg.allocate_with_bots(
            &["new".to_string()],
            vec![Loadout::default(), Loadout::default()],
            new_gsid,
            1,
        ));
        assert!(
            reg.has_fresh_connection_reservation(addr),
            "the active address must recognize the separately allocated next match"
        );

        reg.peer_departed(&addr, Instant::now());
        reg.admit_connection(addr, &[5u8; 32])
            .expect("re-queued peer admitted");
        assert_eq!(reg.active_count(), 1, "the empty stuck match is retired");
        assert_eq!(reg.addr_index.lock().unwrap().get(&addr), Some(&new_gsid));
    }

    #[test]
    fn departed_fighter_slot_is_not_redirected_to_the_survivor() {
        let reg = MatchRegistry::new(4);
        let gsid = Uuid::new_v4();
        assert!(reg.allocate(
            &["slot-zero".to_string(), "slot-one".to_string()],
            vec![Loadout::default(), Loadout::default()],
            gsid,
        ));
        let departed: SocketAddr = "10.99.0.47:41000".parse().unwrap();
        let survivor: SocketAddr = "10.99.0.48:42000".parse().unwrap();
        reg.admit(departed, "slot-zero", &[3u8; 32])
            .expect("slot 0 admitted");
        reg.admit(survivor, "slot-one", &[5u8; 32])
            .expect("slot 1 admitted");
        reg.peer_departed(&departed, Instant::now());

        let mut matches = reg.matches.lock().unwrap();
        let m = matches.get_mut(&gsid).unwrap();
        assert_eq!(
            m.peer_for_slot(0),
            None,
            "slot 0 left; compacting players must not make slot 1 receive its frames"
        );
        assert_eq!(m.peer_for_slot(1), Some(survivor));
    }

    /// A match that FILLED and then lost one player must not be reclaimed as if
    /// its opponent had never connected.
    ///
    /// `sweep_expired` exists to reclaim matches nobody ever joined. Its rule is
    /// `players.len() < capacity && age > CONNECT_DEADLINE`, which cannot tell that
    /// case apart from a match in progress whose peer just dropped — so it deletes a
    /// live match out from under the player who is still there. The server then stops
    /// ticking it and goes silent mid-sequence, leaving the remaining client frozen in
    /// the arena with no way out (cancel does nothing: there is no match to cancel).
    ///
    /// Observed 2026-08-25: after a legitimate 2-0 match end at 19:25:24 the server
    /// owed two more state broadcasts (PostMatch, DisconnectingPlayers) and sent
    /// nothing further to EITHER player.
    #[test]
    fn a_filled_match_survives_one_player_leaving() {
        let reg = MatchRegistry::new(4);
        let gsid = Uuid::new_v4();
        let psid_a = "aaaaaaaa-0000-0000-0000-000000000000";
        let psid_b = "bbbbbbbb-1111-1111-1111-111111111111";
        assert!(reg.allocate(
            &[psid_a.to_string(), psid_b.to_string()],
            vec![Loadout::default(), Loadout::default()],
            gsid,
        ));

        let a: SocketAddr = "10.99.0.47:5000".parse().unwrap();
        let b: SocketAddr = "10.99.0.37:5000".parse().unwrap();
        assert!(reg.admit(a, psid_a, &[7u8; 32]).is_some());
        assert!(reg.admit(b, psid_b, &[8u8; 32]).is_some());
        assert_eq!(reg.active_count(), 1, "the match is allocated and full");

        // One peer drops at the end of the match — the other is still connected.
        reg.remove(&b);

        // A sweep runs, well past CONNECT_DEADLINE but far inside MATCH_MAX_AGE.
        // (The real match was ~77 s old against a 45 s deadline.)
        reg.sweep_expired(Instant::now() + CONNECT_DEADLINE + Duration::from_secs(35));

        assert_eq!(
            reg.active_count(),
            1,
            "a match that was FULL must survive one player leaving — reclaiming it \
             strands the remaining player in a match the server no longer ticks"
        );
        assert!(
            reg.is_active(&a),
            "the player who stayed must still be routable to their match"
        );
    }

    /// The behaviour the sweep is actually FOR must keep working: a match whose
    /// opponent never turned up is still reclaimed, so its capacity permit cannot leak.
    #[test]
    fn a_match_that_never_filled_is_still_reclaimed() {
        let reg = MatchRegistry::new(4);
        let gsid = Uuid::new_v4();
        let psid_a = "cccccccc-2222-2222-2222-222222222222";
        let psid_b = "dddddddd-3333-3333-3333-333333333333";
        assert!(reg.allocate(
            &[psid_a.to_string(), psid_b.to_string()],
            vec![Loadout::default(), Loadout::default()],
            gsid,
        ));
        let a: SocketAddr = "10.99.0.50:5000".parse().unwrap();
        assert!(reg.admit(a, psid_a, &[7u8; 32]).is_some());
        // psid_b never connects.
        reg.sweep_expired(Instant::now() + CONNECT_DEADLINE + Duration::from_secs(35));
        assert_eq!(
            reg.active_count(),
            0,
            "an abandoned match must still be reclaimed or its permit leaks"
        );
    }

    fn half_joined(reg: &MatchRegistry) -> (Uuid, SocketAddr, Instant) {
        let gsid = Uuid::new_v4();
        assert!(reg.allocate(
            &["psess-came".to_string(), "psess-never".to_string()],
            vec![Loadout::default(), Loadout::default()],
            gsid,
        ));
        let at = Instant::now();
        let a: SocketAddr = "93.165.250.244:50976".parse().unwrap();
        assert!(reg.admit(a, "psess-came", &[7u8; 32]).is_some());
        (gsid, a, at)
    }

    /// #375: the sweep hands back the player who DID connect, with retail's
    /// `NotEnoughPlayers`, so the ENet loop can release them. It used to return
    /// nothing and leave them on "Connecting".
    #[test]
    fn reclaiming_a_no_show_match_releases_the_player_who_came() {
        let reg = MatchRegistry::new(4);
        let (_gsid, a, at) = half_joined(&reg);
        let released = reg.sweep_expired(at + CONNECT_DEADLINE + Duration::from_secs(1));
        assert_eq!(
            released,
            vec![ReclaimedPeer {
                addr: a,
                reason: disconnect_reason::NOT_ENOUGH_PLAYERS
            }]
        );
        assert!(!reg.is_active(&a));
    }

    /// Every client that dials does so within ~5 s of `Succeeded`; the waiting player
    /// must not sit 45 s on "Connecting" first (Flappety killed the game at ~50 s).
    #[test]
    fn a_no_show_is_given_up_on_within_half_a_minute() {
        let reg = MatchRegistry::new(4);
        let (_gsid, _a, at) = half_joined(&reg);
        assert!(reg.sweep_expired(at + Duration::from_secs(20)).is_empty());
        assert_eq!(
            reg.active_count(),
            1,
            "still inside the window an opponent may dial in"
        );
        assert_eq!(reg.sweep_expired(at + Duration::from_secs(31)).len(), 1);
        assert_eq!(reg.active_count(), 0);
    }

    /// A cancelled ticket means its player is not coming — but a cancel can cross a
    /// `Succeeded` in flight (2026-10-01 19:38:03: cancel and pairing in the same
    /// second, the client connected 2 s later and played). So an abandoned match is
    /// released early, not instantly.
    #[test]
    fn an_abandoned_match_is_released_early_but_not_instantly() {
        let reg = MatchRegistry::new(4);
        let (gsid, a, at) = half_joined(&reg);
        assert!(reg.abandon_unfilled(gsid));
        assert!(
            reg.sweep_expired(at + Duration::from_secs(5)).is_empty(),
            "a cancel that crossed the Succeeded must not kill the match outright"
        );
        assert_eq!(
            reg.sweep_expired(at + ABANDONED_MIN_AGE + Duration::from_secs(1)),
            vec![ReclaimedPeer {
                addr: a,
                reason: disconnect_reason::NOT_ENOUGH_PLAYERS
            }],
            "well before CONNECT_DEADLINE"
        );
    }

    /// Leaving a FULL match is a concession, not a no-show: cancel never touches it.
    #[test]
    fn a_full_match_cannot_be_abandoned() {
        let reg = MatchRegistry::new(4);
        let (gsid, _a, at) = half_joined(&reg);
        let b: SocketAddr = "5.91.28.0:31781".parse().unwrap();
        assert!(reg.admit(b, "psess-never", &[8u8; 32]).is_some());
        assert!(!reg.abandon_unfilled(gsid));
        assert!(
            reg.sweep_expired(at + ABANDONED_MIN_AGE + Duration::from_secs(1))
                .is_empty()
        );
        assert_eq!(reg.active_count(), 1);
    }

    /// A replayed `Succeeded` is for a player the match is still waiting for — never
    /// for one already connecting.
    #[test]
    fn awaits_player_is_per_fighter_slot() {
        let reg = MatchRegistry::new(4);
        let (gsid, _a, _at) = half_joined(&reg);
        assert!(!reg.awaits_player(gsid, "psess-came"), "already connected");
        assert!(reg.awaits_player(gsid, "psess-never"), "still expected");
        assert!(!reg.awaits_player(gsid, "psess-unknown"));
        assert!(
            !reg.awaits_player(Uuid::new_v4(), "psess-never"),
            "no such match"
        );
        let b: SocketAddr = "5.91.28.0:31781".parse().unwrap();
        assert!(reg.admit(b, "psess-never", &[8u8; 32]).is_some());
        assert!(
            !reg.awaits_player(gsid, "psess-never"),
            "a full match awaits nobody"
        );
    }

    #[test]
    fn psid_in_op20_resolves_correct_slot() {
        let psid0 = "aaaaaaaa-0000-0000-0000-000000000000";
        let psid1 = "bbbbbbbb-1111-1111-1111-111111111111";
        let map = psid_map(&[(psid0, 0), (psid1, 1)]);

        let plain = fake_op20(psid1, b"\x01\x02\x03");
        let slot = extract_fighter_slot_from_playerinfo(&plain, &map);
        assert_eq!(slot, Some(1), "psid1 should map to fighter slot 1");
    }

    #[test]
    fn psid_in_op20_slot0_works() {
        let psid0 = "cccccccc-2222-2222-2222-222222222222";
        let psid1 = "dddddddd-3333-3333-3333-333333333333";
        let map = psid_map(&[(psid0, 0), (psid1, 1)]);

        let plain = fake_op20(psid0, &[]);
        let slot = extract_fighter_slot_from_playerinfo(&plain, &map);
        assert_eq!(slot, Some(0), "psid0 should map to fighter slot 0");
    }

    #[test]
    fn non_op20_returns_none() {
        let psid = "eeeeeeee-4444-4444-4444-444444444444";
        let map = psid_map(&[(psid, 0)]);

        // GMID = 22, not 20 — should NOT extract even if psid is present
        let mut plain = fake_op20(psid, &[]);
        plain[1] = 22;
        let slot = extract_fighter_slot_from_playerinfo(&plain, &map);
        assert_eq!(slot, None, "non-op20 messages should return None");
    }

    #[test]
    fn unknown_psid_returns_none() {
        let known_psid = "ffffffff-5555-5555-5555-555555555555";
        let map = psid_map(&[(known_psid, 0)]);

        // op20 but carries a DIFFERENT psid not in the map
        let other_psid = "00000000-9999-9999-9999-999999999999";
        let plain = fake_op20(other_psid, &[]);
        let slot = extract_fighter_slot_from_playerinfo(&plain, &map);
        assert_eq!(slot, None, "unknown psid should return None");
    }

    #[test]
    fn empty_payload_returns_none() {
        let map = psid_map(&[("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa", 0)]);
        let slot = extract_fighter_slot_from_playerinfo(&[], &map);
        assert_eq!(slot, None);
    }

    // -----------------------------------------------------------------------
    // Phase 0.4 — ENet admission order must NOT decide the fighter slot.
    //
    // `allocate` owns the authoritative ticket order (`psids[i]` → fighter slot
    // `i`) and stores it in `psid_to_slot`. But the peer→slot binding is only
    // ever populated LATER, from the client's first decrypted op20 `PlayerInfo`
    // (`handle_live_user_data`). Everything before that — including the entire
    // round-start identity burst, which `engine.rs` fires the moment
    // `connected >= expected_peers` (i.e. right after the two op-0x38
    // handshakes) — is routed by `m.players.get(target)`, the FIFO ADMISSION
    // order. When ENet admission order ≠ ticket order the burst is delivered to
    // the wrong peers: each client gets the other's spawn set and the other's
    // op54 profile, and renders the opponent with its own character's appearance.
    //
    // This test drives `admit` — the psid-BEARING admission path — deliberately:
    // it is the strongest possible statement of the defect, because there the
    // registry is handed the disambiguating playerSessionId and STILL binds FIFO.
    // The live ENet path (`admit_connection`, enet_host.rs) has it worse: op-0x38
    // carries no psid at all, so a correct fix there must either defer the
    // identity burst until each peer's op20 PlayerInfo has landed, or get the
    // psid onto the connection some other way. Phase 2's problem — not this one's.
    // -----------------------------------------------------------------------

    const PSID_A: &str = "aaaaaaaa-1111-4111-8111-aaaaaaaaaaaa";
    const PSID_B: &str = "bbbbbbbb-2222-4222-8222-bbbbbbbbbbbb";
    const UUID_A: &str = "11111111-1111-4111-8111-111111111111";
    const UUID_B: &str = "22222222-2222-4222-8222-222222222222";

    /// A fighter with a distinct identity + a non-empty profile (so the round-start
    /// op54 PROFILE is actually broadcast and we can see WHERE it lands).
    fn ident_loadout(name: &str, uuid: &str) -> Loadout {
        let mut l = crate::arena::combat::loadout::starter();
        l.display_name = name.to_string();
        l.character_uuid = uuid.to_string();
        l.profile_equipped_json = r#"{"equippedItems":{}}"#.to_string();
        l.profile_character_json = format!(r#"{{"id":"{uuid}","name":"{name}"}}"#);
        l
    }

    #[test]
    fn admission_order_reversed_still_binds_correctly() {
        let reg = MatchRegistry::new(4);
        let gsid = Uuid::new_v4();
        // Ticket order: psid A → fighter slot 0 (Alpha), psid B → fighter slot 1 (Bravo).
        assert!(reg.allocate(
            &[PSID_A.to_string(), PSID_B.to_string()],
            vec![
                ident_loadout("Alpha", UUID_A),
                ident_loadout("Bravo", UUID_B)
            ],
            gsid,
        ));

        let addr_a: SocketAddr = "127.0.0.1:41000".parse().unwrap();
        let addr_b: SocketAddr = "127.0.0.1:41001".parse().unwrap();
        // *** B connects FIRST *** — ENet admission order is the REVERSE of ticket
        // order. Nothing about the network guarantees they agree.
        reg.admit(addr_b, PSID_B, &[7u8; 32]).expect("B admitted");
        reg.admit(addr_a, PSID_A, &[9u8; 32]).expect("A admitted");

        // Both halves below are checked, then reported TOGETHER — the slot binding
        // and the frame routing are two faces of the same defect and we want the
        // whole picture in one run, not just whichever assert fires first.
        let mut failures: Vec<String> = Vec::new();

        // ---- (1) peer → fighter slot must follow the TICKET, not the handshake --
        {
            let matches = reg.matches.lock().unwrap();
            let m = matches.get(&gsid).expect("match still live");
            assert_eq!(m.psid_to_slot.get(PSID_A), Some(&0), "allocation invariant");
            assert_eq!(m.psid_to_slot.get(PSID_B), Some(&1), "allocation invariant");
            if m.peer_to_slot.get(&addr_a) != Some(&0) {
                failures.push(format!(
                    "(1) BINDING: peer A → fighter slot {:?}, want Some(0). A presented psid \
                     {PSID_A} at admit — the registry ALREADY knows it is fighter slot 0 \
                     (psid_to_slot) — yet peer_to_slot was never populated, so every frame \
                     before A's op20 PlayerInfo is routed by the FIFO admission index. \
                     peer_to_slot = {:?}, FIFO players = {:?}",
                    m.peer_to_slot.get(&addr_a),
                    m.peer_to_slot,
                    m.players.iter().map(|p| p.addr).collect::<Vec<_>>(),
                ));
            }
            if m.peer_to_slot.get(&addr_b) != Some(&1) {
                failures.push(format!(
                    "(1) BINDING: peer B → fighter slot {:?}, want Some(1). B connected FIRST, \
                     so the FIFO index makes it slot 0, but its ticket (psid {PSID_B}) is \
                     fighter slot 1.",
                    m.peer_to_slot.get(&addr_b),
                ));
            }
        }

        // ---- (2) end-to-end: the round-start identity burst must reach the right
        //          peers. Each viewer gets exactly ONE op54 PROFILE = its OPPONENT's,
        //          so peer A (slot 0) must receive Bravo's and peer B slot 0's Alpha's.
        //          This is the frame the client builds the opponent actor from.
        let crypto: Vec<(SocketAddr, [u8; 32], [u8; 8])> = {
            let matches = reg.matches.lock().unwrap();
            let m = matches.get(&gsid).unwrap();
            m.players
                .iter()
                .map(|p| (p.addr, p.crypto.key, p.crypto.nonce))
                .collect()
        };
        let t0 = Instant::now();
        let mut per_peer_profiles: HashMap<SocketAddr, Vec<String>> = HashMap::new();
        for i in 0..=60u32 {
            for (addr, _channel, ct) in reg.tick_matches(t0 + Duration::from_millis(100) * i) {
                let (_, key, nonce) = crypto
                    .iter()
                    .find(|(a, _, _)| *a == addr)
                    .copied()
                    .expect("reply addressed to a peer of this match");
                let mut plain = ct.clone();
                chacha20_legacy_xor(&mut plain, &key, &nonce);
                // op54 PROFILE: marker 0xBE, carrier 0x36, NetData propId3 == 35;
                // propId5 carries the character JSON.
                if plain.len() > 2 && plain[0] == 0xBE && plain[1] == 0x36 {
                    let nd = arena_proto::parse_netdata(&plain[2..]);
                    if nd.int(3) == Some(35) {
                        if let Some(json) = nd.string(5) {
                            per_peer_profiles
                                .entry(addr)
                                .or_default()
                                .push(json.to_string());
                        }
                    }
                }
            }
        }

        for (peer, who, want_name, want_uuid, own_uuid) in [
            (addr_a, "A (ticket slot 0, Alpha)", "Bravo", UUID_B, UUID_A),
            (addr_b, "B (ticket slot 1, Bravo)", "Alpha", UUID_A, UUID_B),
        ] {
            let got = per_peer_profiles.get(&peer).cloned().unwrap_or_default();
            if got.len() != 1 {
                failures.push(format!(
                    "(2) ROUTING: peer {who} received {} op54 opponent profiles, want exactly \
                     1: {got:?}",
                    got.len(),
                ));
                continue;
            }
            if !(got[0].contains(want_name) && got[0].contains(want_uuid)) {
                failures.push(format!(
                    "(2) ROUTING: peer {who} received the WRONG opponent profile. It must be \
                     {want_name} ({want_uuid}); the round-start burst was routed by ENet \
                     admission order instead of ticket order. Got: {}",
                    got[0],
                ));
            }
            if got[0].contains(own_uuid) {
                failures.push(format!(
                    "(2) ROUTING: peer {who} was handed a profile carrying its OWN character \
                     UUID ({own_uuid}) — this is the 'the opponent looks like me' bug. Got: {}",
                    got[0],
                ));
            }
        }

        assert!(
            failures.is_empty(),
            "ENet admission order ≠ ticket order must NOT change who is which fighter.\n  {}",
            failures.join("\n  "),
        );
    }

    // ── #694: two phones behind one public IP ───────────────────────────────────
    // Prod 2026-12-01: Diablo and Viventus share 76.35.86.156. Their CONNECT words
    // (random per arena session, see LEARNED_CONNECT_DATA_TTL) were each bound by a
    // unique ticket IP in a match against someone else, then their next match
    // against each other (f353b0f5, 06:05) fell back to FIFO and swapped them.

    const HOME_IP: &str = "76.35.86.156";
    const DIABLO_DATA: u32 = 0xb563_670a;
    const VIVENTUS_DATA: u32 = 0xd98d_2a4c;

    /// Allocate a 2-human match whose ticket `i` is `accounts[i]` from `ips[i]`.
    fn pvp_match(reg: &MatchRegistry, accounts: [Uuid; 2], ips: [&str; 2]) -> Uuid {
        let gsid = Uuid::new_v4();
        let ips: Vec<Option<IpAddr>> = ips.iter().map(|ip| Some(ip.parse().unwrap())).collect();
        assert!(reg.allocate_with_bots_and_peer_ips(
            &[Uuid::new_v4().to_string(), Uuid::new_v4().to_string()],
            vec![
                ident_loadout("Slot0", UUID_A),
                ident_loadout("Slot1", UUID_B)
            ],
            gsid,
            0,
            &ips,
            MatchRankingContext::default(),
        ));
        reg.set_slot_accounts(gsid, &[Some(accounts[0]), Some(accounts[1])]);
        gsid
    }

    /// An arena socket upgrade whose session forgot its `MatchmakingSucceeded` binds
    /// to the slot its account already holds, but only once that slot was admitted
    /// (never a fresh match), only for that account, and never after the match ended.
    #[test]
    fn resumable_psid_names_only_an_admitted_slot_of_the_account() {
        let reg = MatchRegistry::new(4);
        let gsid = Uuid::new_v4();
        let (me, them) = (Uuid::new_v4(), Uuid::new_v4());
        assert!(reg.allocate(&["ps-me".into(), "ps-them".into()], Vec::new(), gsid));
        reg.set_slot_accounts(gsid, &[Some(me), Some(them)]);
        assert_eq!(
            reg.resumable_psid(me),
            None,
            "not admitted yet: fresh match"
        );
        let ws: SocketAddr = "[100::7]:1".parse().unwrap();
        reg.admit(ws, "ps-me", &[9u8; 32]).expect("admitted");
        assert_eq!(reg.resumable_psid(me).as_deref(), Some("ps-me"));
        assert_eq!(reg.resumable_psid(them), None, "their slot is not admitted");
        assert_eq!(reg.resumable_psid(Uuid::new_v4()), None, "a stranger");
        // A second socket for the same psid supersedes the live WebSocket slot…
        let ws2: SocketAddr = "[100::8]:1".parse().unwrap();
        let rebind = reg.resume_ws(ws2, "ps-me").expect("resumed");
        assert_eq!(rebind.old_addr, ws);
        assert!(reg.is_active(&ws2) && !reg.is_active(&ws));
        // …but an unknown psid, or one bound to the asking address, is not a resume.
        assert!(
            reg.resume_ws("[100::9]:1".parse().unwrap(), "ps-them")
                .is_none()
        );
        assert!(reg.resume_ws(ws2, "ps-me").is_none());
    }

    /// A live ENet slot is never taken over by a WebSocket presenting its psid.
    #[test]
    fn resume_ws_leaves_a_live_enet_slot_alone() {
        let reg = MatchRegistry::new(4);
        assert!(reg.allocate(&["ps-enet".into()], Vec::new(), Uuid::new_v4()));
        let enet: SocketAddr = "10.99.0.5:5000".parse().unwrap();
        reg.admit(enet, "ps-enet", &[9u8; 32]).expect("admitted");
        assert!(
            reg.resume_ws("[100::a]:1".parse().unwrap(), "ps-enet")
                .is_none()
        );
        assert!(reg.is_active(&enet));
    }

    /// The ENet CONNECT event, then the op-0x38 key exchange.
    fn connect(reg: &MatchRegistry, addr: &str, data: u32) -> SocketAddr {
        let addr: SocketAddr = addr.parse().unwrap();
        reg.note_connect(addr, data);
        reg.admit_connection(addr, &[9u8; 32]).expect("admitted");
        addr
    }

    fn slot_of(reg: &MatchRegistry, gsid: Uuid, addr: SocketAddr) -> Option<usize> {
        reg.matches
            .lock()
            .unwrap()
            .get(&gsid)
            .unwrap()
            .peer_to_slot
            .get(&addr)
            .copied()
    }

    /// Diablo vs HauDrauf, then Viventus vs HauDrauf: each household phone is the
    /// only ticket from the home IP, so the IP binds it — and teaches its word.
    fn household_plays_others_first(reg: &MatchRegistry, diablo: Uuid, viventus: Uuid) {
        let haudrauf = Uuid::new_v4();
        let m1 = pvp_match(reg, [diablo, haudrauf], [HOME_IP, "62.157.57.164"]);
        let hd = connect(reg, "62.157.57.164:38568", 0xcd43_f510);
        let d = connect(reg, "76.35.86.156:47265", DIABLO_DATA);
        assert_eq!(
            slot_of(reg, m1, d),
            Some(0),
            "unique ticket IP binds Diablo"
        );
        reg.remove(&hd);
        reg.remove(&d);

        let m2 = pvp_match(reg, [haudrauf, viventus], ["62.157.57.164", HOME_IP]);
        let hd = connect(reg, "62.157.57.164:37325", 0xcd43_f510);
        let v = connect(reg, "76.35.86.156:47266", VIVENTUS_DATA);
        assert_eq!(
            slot_of(reg, m2, v),
            Some(1),
            "unique ticket IP binds Viventus"
        );
        reg.remove(&hd);
        reg.remove(&v);
    }

    /// f353b0f5: Diablo (ticket 0) and Viventus (ticket 1), both from the home IP,
    /// Viventus's phone connects first. Their CONNECT words, learned in their
    /// previous matches, must bind each to its own fighter at admit — before the
    /// identity burst, without the FIFO fallback that swapped them on prod.
    #[test]
    fn shared_ip_pair_is_bound_by_connect_data_learned_in_earlier_matches() {
        let reg = MatchRegistry::new(4);
        let (diablo, viventus) = (Uuid::new_v4(), Uuid::new_v4());
        household_plays_others_first(&reg, diablo, viventus);

        let gsid = pvp_match(&reg, [diablo, viventus], [HOME_IP, HOME_IP]);
        let v = connect(&reg, "76.35.86.156:47267", VIVENTUS_DATA);
        assert_eq!(
            slot_of(&reg, gsid, v),
            Some(1),
            "Viventus connected first, but its CONNECT word names ticket 1 — FIFO would \
             have made it slot 0 and handed each player the other's character"
        );
        let d = connect(&reg, "76.35.86.156:47268", DIABLO_DATA);
        assert_eq!(slot_of(&reg, gsid, d), Some(0), "Diablo → ticket 0");
        let matches = reg.matches.lock().unwrap();
        let m = matches.get(&gsid).unwrap();
        assert!(m.all_slots_bound(), "bound at admit: no grace wait");
        assert!(!m.fallback_logged, "no FIFO fallback");
    }

    /// Control: a word seen only in a match that fell back to FIFO is a guess, not
    /// evidence. b01a7032 (06:20) was the first match of fresh arena sessions —
    /// words never seen before — and must still wait, then fall back, as today.
    #[test]
    fn connect_data_from_a_fifo_fallback_is_never_learned() {
        let reg = MatchRegistry::new(4);
        let (diablo, viventus) = (Uuid::new_v4(), Uuid::new_v4());
        let first = pvp_match(&reg, [diablo, viventus], [HOME_IP, HOME_IP]);
        let a = connect(&reg, "76.35.86.156:47277", 0xc1b9_2c5b);
        let b = connect(&reg, "76.35.86.156:47278", 0x12ec_b5da);
        assert_eq!(
            slot_of(&reg, first, a),
            None,
            "unknown words: nothing to go on"
        );
        let t0 = Instant::now();
        for i in 0..=40u32 {
            reg.tick_matches(t0 + Duration::from_millis(100) * i);
        }
        assert_eq!(slot_of(&reg, first, a), Some(0), "FIFO fallback committed");
        reg.remove(&a);
        reg.remove(&b);

        // Same phones, same session, same pairing, reversed order.
        let second = pvp_match(&reg, [diablo, viventus], [HOME_IP, HOME_IP]);
        let b2 = connect(&reg, "76.35.86.156:47279", 0x12ec_b5da);
        assert_eq!(
            slot_of(&reg, second, b2),
            None,
            "the FIFO guess from the previous match must not become an identity"
        );
    }

    /// A word an authoritative binding put behind two different accounts identifies
    /// nobody (32 random bits make this a collision, not a phone).
    #[test]
    fn connect_data_claimed_by_two_accounts_is_not_trusted() {
        let reg = MatchRegistry::new(4);
        let (diablo, viventus) = (Uuid::new_v4(), Uuid::new_v4());
        household_plays_others_first(&reg, diablo, viventus);
        // Someone else's phone, elsewhere, presents Diablo's word under its own ticket IP.
        let (other, opp) = (Uuid::new_v4(), Uuid::new_v4());
        let m = pvp_match(&reg, [other, opp], ["198.51.100.7", "203.0.113.9"]);
        let o = connect(&reg, "198.51.100.7:4000", DIABLO_DATA);
        let p = connect(&reg, "203.0.113.9:4000", 0x0bad_f00d);
        assert_eq!(slot_of(&reg, m, o), Some(0));
        reg.remove(&o);
        reg.remove(&p);

        let gsid = pvp_match(&reg, [diablo, viventus], [HOME_IP, HOME_IP]);
        let d = connect(&reg, "76.35.86.156:47300", DIABLO_DATA);
        assert_eq!(
            slot_of(&reg, gsid, d),
            None,
            "a poisoned word binds nothing"
        );
        // Viventus's word is still good, and elimination then places Diablo.
        let v = connect(&reg, "76.35.86.156:47301", VIVENTUS_DATA);
        assert_eq!(slot_of(&reg, gsid, v), Some(1));
        assert_eq!(slot_of(&reg, gsid, d), Some(0), "by elimination");
    }

    /// Regression for the Yaskrava/Flappety match: ticket slot 0 used WireGuard,
    /// ticket slot 1 used the public endpoint, and the public peer reached ENet first.
    /// Trusted ticket source addresses must win over FIFO admission order.
    #[test]
    fn trusted_ticket_ips_override_reversed_live_enet_admission_order() {
        let reg = MatchRegistry::new(4);
        let gsid = Uuid::new_v4();
        let vpn_ip: IpAddr = "10.99.0.102".parse().unwrap();
        let public_ip: IpAddr = "93.165.250.244".parse().unwrap();
        assert!(reg.allocate_with_bots_and_peer_ips(
            &[PSID_A.to_string(), PSID_B.to_string()],
            vec![
                ident_loadout("Yaskrava", UUID_A),
                ident_loadout("Flappety", UUID_B)
            ],
            gsid,
            0,
            &[Some(vpn_ip), Some(public_ip)],
            MatchRankingContext::default(),
        ));

        let public_peer: SocketAddr = "93.165.250.244:33565".parse().unwrap();
        let vpn_peer: SocketAddr = "10.99.0.102:46358".parse().unwrap();
        reg.admit_connection(public_peer, &[3u8; 32])
            .expect("public peer admitted");
        reg.admit_connection(vpn_peer, &[5u8; 32])
            .expect("VPN peer admitted");

        let matches = reg.matches.lock().unwrap();
        let m = matches.get(&gsid).unwrap();
        assert_eq!(
            m.peer_to_slot.get(&vpn_peer),
            Some(&0),
            "Yaskrava ticket → slot 0"
        );
        assert_eq!(
            m.peer_to_slot.get(&public_peer),
            Some(&1),
            "Flappety ticket → slot 1"
        );
        assert!(
            m.all_slots_bound(),
            "identity must be known before the profile burst"
        );
        assert!(
            !m.fallback_logged,
            "trusted ingress identity must avoid FIFO entirely"
        );
    }

    /// Phase 2 — the LIVE ENet path (`admit_connection`), where op-0x38 carries no
    /// psid, plus a client that never sends an identity-bearing frame.
    ///
    /// Two properties, and they pull against each other, which is why they are one
    /// test: the identity burst must be HELD while a peer's fighter slot is unknown
    /// (otherwise it is addressed by admission order — the appearance-swap bug), and
    /// the hold must be BOUNDED (otherwise one silent client wedges the match open
    /// forever and both players sit at "Setting up…" until the sweep reclaims them).
    #[test]
    fn unbound_peers_hold_the_burst_then_fall_back_within_the_grace_window() {
        let reg = MatchRegistry::new(4);
        let gsid = Uuid::new_v4();
        assert!(reg.allocate(
            &[PSID_A.to_string(), PSID_B.to_string()],
            vec![
                ident_loadout("Alpha", UUID_A),
                ident_loadout("Bravo", UUID_B)
            ],
            gsid,
        ));

        let addr_a: SocketAddr = "127.0.0.1:42000".parse().unwrap();
        let addr_b: SocketAddr = "127.0.0.1:42001".parse().unwrap();
        // The real ENet handshake: pubkey only, no psid. Neither peer can be bound.
        reg.admit_connection(addr_a, &[3u8; 32])
            .expect("A admitted");
        reg.admit_connection(addr_b, &[5u8; 32])
            .expect("B admitted");
        {
            let matches = reg.matches.lock().unwrap();
            let m = matches.get(&gsid).unwrap();
            assert!(
                m.peer_to_slot.is_empty(),
                "op-0x38 carries no psid, so neither peer can be bound at admit yet: {:?}",
                m.peer_to_slot,
            );
        }

        // --- Held: inside the grace window, with no identity frame, NOTHING goes out.
        // The FSM stays in Connecting because tick_matches reports 0 connected peers.
        let t0 = Instant::now();
        let mut early = 0usize;
        for i in 0..=25u32 {
            // t0 .. t0 + 2.5 s (< SLOT_BIND_GRACE = 3 s)
            early += reg.tick_matches(t0 + Duration::from_millis(100) * i).len();
        }
        assert_eq!(
            early, 0,
            "the round-start identity burst must be HELD while a peer's fighter slot is \
             unknown — emitting it now would address it by ENet admission order"
        );
        {
            let matches = reg.matches.lock().unwrap();
            assert_eq!(
                matches.get(&gsid).unwrap().instance.state_name(),
                "Connecting",
                "still waiting for authoritative slot binding"
            );
        }

        // --- Bounded: past SLOT_BIND_GRACE the registry commits the FIFO order (loudly)
        // and the match proceeds. A silent client must never be able to hang a match.
        let mut later = 0usize;
        for i in 26..=90u32 {
            later += reg.tick_matches(t0 + Duration::from_millis(100) * i).len();
        }
        assert!(
            later > 0,
            "past the {SLOT_BIND_GRACE:?} grace the match must PROCEED on the FIFO fallback, \
             not hang forever waiting for a PlayerInfo that is never coming"
        );

        let matches = reg.matches.lock().unwrap();
        let m = matches.get(&gsid).unwrap();
        assert!(
            m.fallback_logged,
            "the fallback is a correctness violation and must have been logged as an error"
        );
        // The fallback is committed explicitly, so the rest of the match is at least
        // SELF-CONSISTENT: two peers, two distinct slots, nothing left implicit.
        assert_eq!(
            m.peer_to_slot.get(&addr_a),
            Some(&0),
            "FIFO: A admitted first → slot 0"
        );
        assert_eq!(
            m.peer_to_slot.get(&addr_b),
            Some(&1),
            "FIFO: B admitted second → slot 1"
        );
        assert_ne!(
            m.instance.state_name(),
            "Connecting",
            "the match left the connect gate"
        );
    }

    /// A single-peer match (solo / vs-bot) has exactly ONE possible assignment, so it
    /// must be bound at admit and must NOT pay the grace window — the gate is for
    /// disambiguating two peers, and a solo player should see no added latency.
    #[test]
    fn single_peer_match_binds_at_admit_and_is_never_held() {
        let reg = MatchRegistry::new(4);
        let gsid = Uuid::new_v4();
        assert!(reg.allocate_with_bots(
            &[PSID_A.to_string()],
            vec![
                ident_loadout("Alpha", UUID_A),
                ident_loadout("Botty", UUID_B)
            ],
            gsid,
            1, // one bot fighter, one real peer slot
        ));
        let addr_a: SocketAddr = "127.0.0.1:43000".parse().unwrap();
        reg.admit_connection(addr_a, &[11u8; 32]).expect("admitted");
        {
            let matches = reg.matches.lock().unwrap();
            let m = matches.get(&gsid).unwrap();
            assert_eq!(
                m.peer_to_slot.get(&addr_a),
                Some(&0),
                "one peer slot ⇒ only one possible fighter slot ⇒ bind it at admit"
            );
        }
        // First tick already produces the burst — no grace window paid.
        let t0 = Instant::now();
        assert!(
            !reg.tick_matches(t0).is_empty(),
            "a solo match must start on the first tick after its peer connects"
        );
    }

    // ---- #506: grace parking + reconnect from a new IP -------------------------

    const D45: ReconnectPolicy = ReconnectPolicy {
        grace: Some(Duration::from_secs(20)),
        new_ip: true,
    };
    /// HauDrauf's match edceb0b5 (2026-11-13 10:34 UTC): ticket from his Wi-Fi,
    /// match connection from mobile data, reconnect from the Wi-Fi.
    const HD_DATA: u32 = 0xd35d_8a97;
    fn hd_wifi_ip() -> IpAddr {
        "62.157.57.164".parse().unwrap()
    }
    fn hd_mobile() -> SocketAddr {
        "109.42.48.34:56397".parse().unwrap()
    }
    fn hd_wifi() -> SocketAddr {
        "62.157.57.164:38494".parse().unwrap()
    }

    /// A solo-vs-bot match for `account`, whose ticket came from `ticket_ip`, with
    /// the human connected from `addr` under `data`.
    fn hd_match(
        reg: &MatchRegistry,
        account: Uuid,
        ticket_ip: IpAddr,
        addr: SocketAddr,
        data: u32,
    ) {
        let gsid = Uuid::new_v4();
        assert!(reg.allocate_with_bots_and_peer_ips(
            &["hd".to_string()],
            vec![Loadout::default(), Loadout::default()],
            gsid,
            1,
            &[Some(ticket_ip)],
            MatchRankingContext::default(),
        ));
        reg.set_slot_accounts(gsid, &[Some(account)]);
        assert!(reg.note_connect(addr, data).is_none(), "first connect");
        reg.admit_connection(addr, &[3u8; 32]).expect("admitted");
    }

    // ---- #924: cross-IP rebind proven by CONNECT data + two key-proven frames --

    /// Dagmar's Hexe match: CONNECT data word on both connections.
    const T924_DATA: u32 = 0xf215_98db;
    fn t924_wifi() -> SocketAddr {
        "93.184.216.34:51000".parse().unwrap()
    }
    fn t924_mobile() -> SocketAddr {
        "198.51.100.23:40123".parse().unwrap()
    }

    /// A solo-vs-bot match with the human admitted from `addr` under `data`, using
    /// a real key exchange. Returns (match, key, nonce).
    fn t924_match(reg: &MatchRegistry, addr: SocketAddr, data: u32) -> (Uuid, [u8; 32], [u8; 8]) {
        let gsid = Uuid::new_v4();
        assert!(reg.allocate_with_bots(
            &[format!("psess-{gsid}")],
            vec![Loadout::default(), Loadout::default()],
            gsid,
            1,
        ));
        assert!(reg.note_connect(addr, data).is_none(), "first connect");
        let (client_sk, client_pk) = gen_keypair();
        let (server_pk, nonce) = reg.admit_connection(addr, &client_pk).expect("admitted");
        (gsid, x25519_shared(&client_sk, &server_pk), nonce)
    }

    fn t924_frame(key: &[u8; 32], nonce: &[u8; 8], seq: u8) -> Vec<u8> {
        let mut frame = vec![0x84, 54, seq, 0, 0, 0];
        chacha20_legacy_xor(&mut frame, key, nonce);
        frame
    }

    #[test]
    fn cross_ip_rebind_needs_matching_connect_data_and_two_proven_frames() {
        let reg = MatchRegistry::new_with_reconnect(4, D45);
        let (gsid, key, nonce) = t924_match(&reg, t924_wifi(), T924_DATA);
        // The new IP's CONNECT: no HTTP sighting, so the #506 connect path refuses.
        assert!(reg.note_connect(t924_mobile(), T924_DATA).is_none());

        let first = t924_frame(&key, &nonce, 1);
        assert!(
            reg.rebind_encrypted_peer(t924_mobile(), &first).is_none(),
            "one proven frame is held, not trusted"
        );
        assert!(reg.is_active(&t924_wifi()));
        assert!(
            reg.rebind_encrypted_peer(t924_mobile(), &first).is_none(),
            "a retransmit of the held frame is not a second proof"
        );
        assert!(!reg.is_active(&t924_mobile()));

        let second = t924_frame(&key, &nonce, 2);
        let rebind = reg
            .rebind_encrypted_peer(t924_mobile(), &second)
            .expect("the second proven frame completes the rebind");
        assert_eq!(rebind.old_addr, t924_wifi());
        assert_eq!(rebind.held, vec![first], "the held frame is handed back");
        assert!(reg.is_active(&t924_mobile()));
        assert!(!reg.is_active(&t924_wifi()));
        assert_eq!(reg.debug_list()[0].game_session_id, gsid);
        assert_eq!(reg.debug_list()[0].peers[0].rebind_count, 1);
        reg.handle_live_user_data(&t924_mobile(), &second)
            .expect("the new address is live");
    }

    #[test]
    fn cross_ip_rebind_also_resumes_a_parked_slot() {
        let reg = MatchRegistry::new_with_reconnect(4, D45);
        let (_, key, nonce) = t924_match(&reg, t924_wifi(), T924_DATA);
        assert!(reg.park_departed(&t924_wifi(), Instant::now()));
        reg.forget_connect(&t924_wifi());
        reg.note_connect(t924_mobile(), T924_DATA);
        assert!(
            reg.rebind_encrypted_peer(t924_mobile(), &t924_frame(&key, &nonce, 1))
                .is_none()
        );
        let rebind = reg
            .rebind_encrypted_peer(t924_mobile(), &t924_frame(&key, &nonce, 2))
            .expect("parked slot resumed");
        assert_eq!(rebind.old_addr, t924_wifi());
        assert!(
            reg.expire_parked(Instant::now() + Duration::from_secs(60))
                .is_empty()
        );
    }

    #[test]
    fn cross_ip_rebind_refuses_another_or_zero_connect_data_word() {
        for (word, connect) in [(0x1234_5678, true), (0, true), (0, false)] {
            let reg = MatchRegistry::new_with_reconnect(4, D45);
            let (_, key, nonce) = t924_match(&reg, t924_wifi(), T924_DATA);
            if connect {
                reg.note_connect(t924_mobile(), word);
            }
            for seq in 1..=4 {
                assert!(
                    reg.rebind_encrypted_peer(t924_mobile(), &t924_frame(&key, &nonce, seq))
                        .is_none()
                );
            }
            assert!(reg.is_active(&t924_wifi()));
            assert!(!reg.is_active(&t924_mobile()));
        }
        // A zero word on the slot is no identity either.
        let reg = MatchRegistry::new_with_reconnect(4, D45);
        let (_, key, nonce) = t924_match(&reg, t924_wifi(), 0);
        reg.note_connect(t924_mobile(), 0);
        for seq in 1..=4 {
            assert!(
                reg.rebind_encrypted_peer(t924_mobile(), &t924_frame(&key, &nonce, seq))
                    .is_none()
            );
        }
        assert!(reg.is_active(&t924_wifi()));
    }

    #[test]
    fn cross_ip_rebind_refuses_invalid_ciphertext_and_needs_consecutive_proofs() {
        let reg = MatchRegistry::new_with_reconnect(4, D45);
        let (_, key, nonce) = t924_match(&reg, t924_wifi(), T924_DATA);
        reg.note_connect(t924_mobile(), T924_DATA);
        let garbage = [0x6b, 0xde, 0, 0, 0, 0];
        assert!(reg.rebind_encrypted_peer(t924_mobile(), &garbage).is_none());
        assert!(reg.rebind_encrypted_peer(t924_mobile(), &garbage).is_none());
        // A wrong key is invalid ciphertext too.
        let other_key = [9u8; 32];
        assert!(
            reg.rebind_encrypted_peer(t924_mobile(), &t924_frame(&other_key, &nonce, 1))
                .is_none()
        );
        assert!(
            reg.rebind_encrypted_peer(t924_mobile(), &t924_frame(&other_key, &nonce, 2))
                .is_none()
        );
        assert!(reg.is_active(&t924_wifi()));

        // valid, invalid, valid: the invalid frame breaks the run.
        assert!(
            reg.rebind_encrypted_peer(t924_mobile(), &t924_frame(&key, &nonce, 1))
                .is_none()
        );
        assert!(reg.rebind_encrypted_peer(t924_mobile(), &garbage).is_none());
        assert!(
            reg.rebind_encrypted_peer(t924_mobile(), &t924_frame(&key, &nonce, 2))
                .is_none()
        );
        assert!(reg.is_active(&t924_wifi()), "no two CONSECUTIVE proofs yet");
        assert!(
            reg.rebind_encrypted_peer(t924_mobile(), &t924_frame(&key, &nonce, 3))
                .is_some()
        );
        assert!(reg.is_active(&t924_mobile()));
    }

    #[test]
    fn cross_ip_rebind_is_behind_the_new_ip_switch() {
        let reg = MatchRegistry::new_with_reconnect(4, ReconnectPolicy::OFF);
        let (_, key, nonce) = t924_match(&reg, t924_wifi(), T924_DATA);
        reg.note_connect(t924_mobile(), T924_DATA);
        for seq in 1..=4 {
            assert!(
                reg.rebind_encrypted_peer(t924_mobile(), &t924_frame(&key, &nonce, seq))
                    .is_none()
            );
        }
        assert!(reg.is_active(&t924_wifi()));
    }

    #[test]
    fn cross_ip_rebind_refuses_a_finished_match() {
        let reg = MatchRegistry::new_with_reconnect(4, D45);
        let (gsid, key, nonce) = t924_match(&reg, t924_wifi(), T924_DATA);
        reg.finish_for_test(gsid);
        reg.note_connect(t924_mobile(), T924_DATA);
        for seq in 1..=4 {
            assert!(
                reg.rebind_encrypted_peer(t924_mobile(), &t924_frame(&key, &nonce, seq))
                    .is_none()
            );
        }
        assert!(!reg.is_active(&t924_mobile()));
    }

    /// #681 still applies: the socket of the player's PREVIOUS match (another IP,
    /// same per-process word) cannot take the next match's slot, even if its
    /// frames happened to pass the key proof.
    #[test]
    fn cross_ip_rebind_refuses_a_stale_socket_of_a_previous_match() {
        let reg = MatchRegistry::new_with_reconnect(4, D45);
        let (first, _, _) = t924_match(&reg, t924_mobile(), T924_DATA);
        reg.finish_for_test(first);
        assert_eq!(reg.take_finished_peers(), vec![t924_mobile()]);
        reg.forget_connect(&t924_mobile());
        let (next, key, nonce) = t924_match(&reg, t924_wifi(), T924_DATA);

        // The old socket dials in again with the same word.
        assert!(reg.note_connect(t924_mobile(), T924_DATA).is_none());
        for seq in 1..=4 {
            assert!(
                reg.rebind_encrypted_peer(t924_mobile(), &t924_frame(&key, &nonce, seq))
                    .is_none()
            );
        }
        assert!(
            reg.is_active(&t924_wifi()),
            "the slot keeps its live socket"
        );
        assert_eq!(reg.debug_list()[0].game_session_id, next);
        assert_eq!(reg.debug_list()[0].peers[0].rebind_count, 0);
    }

    /// Same-IP recovery is untouched: one proven frame, nothing held.
    #[test]
    fn same_ip_encrypted_rebind_is_unchanged_with_the_switch_on() {
        let reg = MatchRegistry::new_with_reconnect(4, D45);
        let (_, key, nonce) = t924_match(&reg, t924_wifi(), T924_DATA);
        let fresh: SocketAddr = "93.184.216.34:52000".parse().unwrap();
        let rebind = reg
            .rebind_encrypted_peer(fresh, &t924_frame(&key, &nonce, 1))
            .expect("same IP: one proof is enough");
        assert_eq!(rebind.old_addr, t924_wifi());
        assert!(rebind.held.is_empty());
        assert!(reg.is_active(&fresh));
    }

    /// The #506 failure, replayed: with the pre-#506 behaviour the drop removed the
    /// match and the Wi-Fi reconnect had nothing to join.
    #[test]
    fn without_the_switch_a_dropped_solo_match_is_gone_and_the_new_ip_cannot_rejoin() {
        let reg = MatchRegistry::new_with_reconnect(4, ReconnectPolicy::OFF);
        hd_match(&reg, Uuid::new_v4(), hd_wifi_ip(), hd_mobile(), HD_DATA);
        assert!(!reg.park_departed(&hd_mobile(), Instant::now()));
        reg.peer_departed(&hd_mobile(), Instant::now());
        assert_eq!(reg.active_count(), 0);
        assert!(reg.note_connect(hd_wifi(), HD_DATA).is_none());
    }

    #[test]
    fn new_ip_reconnect_with_the_slots_account_rejoins_the_parked_match() {
        let reg = MatchRegistry::new_with_reconnect(4, D45);
        let account = Uuid::new_v4();
        hd_match(&reg, account, hd_wifi_ip(), hd_mobile(), HD_DATA);
        let t0 = Instant::now();
        assert!(
            reg.park_departed(&hd_mobile(), t0),
            "the drop parks the slot"
        );
        assert!(!reg.is_active(&hd_mobile()));
        assert_eq!(reg.active_count(), 1, "the match survives the drop");
        assert!(reg.expire_parked(t0 + Duration::from_secs(9)).is_empty());

        let rebind = reg
            .note_connect(hd_wifi(), HD_DATA)
            .expect("same CONNECT data, from an IP his account's ticket came from");
        assert_eq!(rebind.old_addr, hd_mobile());
        assert!(reg.is_active(&hd_wifi()));
        assert!(
            reg.expire_parked(t0 + Duration::from_secs(60)).is_empty(),
            "a resumed slot is no longer parked"
        );
        assert_eq!(reg.active_count(), 1);
        assert_eq!(reg.debug_list()[0].peers[0].rebind_count, 1);
    }

    /// The reconnect can also beat the old peer's timeout: the slot is still live.
    #[test]
    fn new_ip_reconnect_also_takes_over_a_slot_whose_old_peer_has_not_timed_out() {
        let reg = MatchRegistry::new_with_reconnect(4, D45);
        hd_match(&reg, Uuid::new_v4(), hd_wifi_ip(), hd_mobile(), HD_DATA);
        let rebind = reg.note_connect(hd_wifi(), HD_DATA).expect("rebind");
        assert_eq!(rebind.old_addr, hd_mobile());
        assert!(reg.is_active(&hd_wifi()));
        assert!(!reg.is_active(&hd_mobile()));
        assert!(
            reg.peer_departed(&hd_mobile(), Instant::now()).is_empty(),
            "the abandoned peer's late timeout does not touch the match"
        );
        assert_eq!(reg.active_count(), 1);
    }

    #[test]
    fn new_ip_reconnect_seen_only_on_another_account_is_refused() {
        let reg = MatchRegistry::new_with_reconnect(4, D45);
        let account = Uuid::new_v4();
        let stranger = Uuid::new_v4();
        // Ticket from mobile this time, so the Wi-Fi IP is not yet tied to him.
        hd_match(&reg, account, hd_mobile().ip(), hd_mobile(), HD_DATA);
        assert!(reg.park_departed(&hd_mobile(), Instant::now()));
        reg.note_account_ip(stranger, hd_wifi_ip());
        assert!(
            reg.note_connect(hd_wifi(), HD_DATA).is_none(),
            "same CONNECT data, but the slot's account was never seen at this IP"
        );
        assert!(reg.recheck_reconnects().is_empty());
        assert!(!reg.is_active(&hd_wifi()));

        // A different CONNECT data word is refused even with the right account.
        let other: SocketAddr = "62.157.57.164:40001".parse().unwrap();
        reg.note_account_ip(account, hd_wifi_ip());
        assert!(reg.note_connect(other, 0x1234_5678).is_none());

        // ...while the parked reconnect that arrived first resumes as soon as his
        // own authenticated request from the Wi-Fi shows up.
        let resumed = reg.recheck_reconnects();
        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed[0].0, hd_wifi());
        assert_eq!(resumed[0].1.old_addr, hd_mobile());
        assert!(reg.is_active(&hd_wifi()));
        assert!(!reg.is_active(&other));
    }

    #[test]
    fn after_the_grace_the_parked_match_is_gone() {
        let reg = MatchRegistry::new_with_reconnect(4, D45);
        hd_match(&reg, Uuid::new_v4(), hd_wifi_ip(), hd_mobile(), HD_DATA);
        let t0 = Instant::now();
        assert!(reg.park_departed(&hd_mobile(), t0));
        reg.expire_parked(t0 + Duration::from_secs(19));
        assert_eq!(reg.active_count(), 1, "still inside the 20 s grace");
        reg.expire_parked(t0 + Duration::from_secs(20));
        assert_eq!(
            reg.active_count(),
            0,
            "grace over: the solo match is removed"
        );
        assert!(reg.note_connect(hd_wifi(), HD_DATA).is_none());
        assert_eq!(reg.available_permits(), 4, "its capacity permit is freed");
    }

    /// PvP: the opponent is not awarded the match on the drop, only when the
    /// grace runs out.
    #[test]
    fn a_pvp_drop_concedes_only_when_the_grace_expires() {
        let reg = MatchRegistry::new_with_reconnect(4, D45);
        let gsid = Uuid::new_v4();
        assert!(reg.allocate(
            &["slot-zero".to_string(), "slot-one".to_string()],
            vec![Loadout::default(), Loadout::default()],
            gsid,
        ));
        let dropped: SocketAddr = "10.99.0.47:41000".parse().unwrap();
        let survivor: SocketAddr = "10.99.0.48:42000".parse().unwrap();
        reg.admit(dropped, "slot-zero", &[3u8; 32]).unwrap();
        reg.admit(survivor, "slot-one", &[5u8; 32]).unwrap();
        let t0 = Instant::now();
        assert!(reg.park_departed(&dropped, t0));
        assert_eq!(reg.matches.lock().unwrap()[&gsid].players.len(), 2);
        reg.expire_parked(t0 + Duration::from_secs(20));
        let matches = reg.matches.lock().unwrap();
        let m = &matches[&gsid];
        assert_eq!(m.players.len(), 1, "the dropped player is gone");
        assert_eq!(m.players[0].addr, survivor);
        assert!(!m.peer_to_slot.contains_key(&dropped));
    }

    /// #430's same-IP resume is unchanged with the switch on, and needs no account.
    #[test]
    fn same_ip_reconnect_is_unchanged_with_the_switch_on() {
        let reg = MatchRegistry::new_with_reconnect(4, D45);
        assert!(reg.allocate_with_bots(
            &["solo".to_string()],
            vec![Loadout::default(), Loadout::default()],
            Uuid::new_v4(),
            1,
        ));
        let old: SocketAddr = "84.130.178.201:54465".parse().unwrap();
        assert!(reg.note_connect(old, HD_DATA).is_none());
        reg.admit_connection(old, &[3u8; 32]).expect("admitted");
        let housemate: SocketAddr = "84.130.178.201:40000".parse().unwrap();
        assert!(reg.note_connect(housemate, 0x1234_5678).is_none());
        let stranger: SocketAddr = "10.99.0.48:38184".parse().unwrap();
        assert!(
            reg.note_connect(stranger, HD_DATA).is_none(),
            "same data from another IP, no account proof: refused as before"
        );
        let new: SocketAddr = "84.130.178.201:38184".parse().unwrap();
        assert_eq!(reg.note_connect(new, HD_DATA).unwrap().old_addr, old);
        assert!(reg.is_active(&new));
    }

    /// A parked slot can come back on its exact old address.
    #[test]
    fn a_parked_slot_resumes_on_its_old_address() {
        let reg = MatchRegistry::new_with_reconnect(4, D45);
        hd_match(&reg, Uuid::new_v4(), hd_wifi_ip(), hd_mobile(), HD_DATA);
        assert!(reg.park_departed(&hd_mobile(), Instant::now()));
        let rebind = reg.note_connect(hd_mobile(), HD_DATA).expect("resume");
        assert_eq!(rebind.old_addr, hd_mobile());
        assert!(reg.is_active(&hd_mobile()));
    }

    /// Regression from #603 (prod 2026-11-15 00:25 UTC): `expire_parked` runs every
    /// ENet loop and removed EVERY match with no players, including one just
    /// allocated whose peers had not dialled yet, so every op-0x38 found "NO fresh
    /// match has a free slot". A match nobody has joined is the sweep's business.
    #[test]
    fn the_parked_sweep_leaves_a_fresh_match_for_its_players() {
        let reg = MatchRegistry::new_with_reconnect(4, D45);
        let gsid = Uuid::new_v4();
        assert!(reg.allocate_with_bots_and_peer_ips(
            &["a".to_string(), "b".to_string()],
            vec![Loadout::default(), Loadout::default()],
            gsid,
            0,
            &[None, None],
            MatchRankingContext::default(),
        ));
        reg.set_slot_accounts(gsid, &[Some(Uuid::new_v4()), Some(Uuid::new_v4())]);
        let now = Instant::now();
        for i in 0..50 {
            assert!(
                reg.expire_parked(now + Duration::from_millis(2 * i))
                    .is_empty()
            );
        }
        assert_eq!(
            reg.active_count(),
            1,
            "the fresh match must survive the sweep"
        );
        let a: SocketAddr = "10.99.0.47:41000".parse().unwrap();
        let b: SocketAddr = "10.99.0.48:42000".parse().unwrap();
        assert!(reg.admit_connection(a, &[3u8; 32]).is_some());
        assert!(reg.admit_connection(b, &[5u8; 32]).is_some());
        assert!(reg.is_active(&a) && reg.is_active(&b));
    }

    /// Tracker #678: each ticket's "hide Guffaw" choice lands on its own fighter
    /// slot (ticket `i` = slot `i`), and an unknown match is ignored.
    #[test]
    fn hide_guffaw_choices_land_on_their_own_slots() {
        let reg = MatchRegistry::new(4);
        let gsid = Uuid::new_v4();
        assert!(reg.allocate(
            &["a".to_string(), "b".to_string()],
            vec![Loadout::default(), Loadout::default()],
            gsid,
        ));
        reg.set_slot_hides_guffaw(gsid, &[false, true]);
        reg.set_slot_hides_guffaw(Uuid::new_v4(), &[true, true]);
        let matches = reg.matches.lock().unwrap();
        let instance = &matches.get(&gsid).unwrap().instance;
        assert!(!instance.slot_hides_guffaw(0));
        assert!(instance.slot_hides_guffaw(1));
    }

    /// Humans first (#610) must not treat a reconnect-grace match as a live
    /// human-vs-human fight; once the grace concedes it, its end starts the cooldown.
    #[test]
    fn a_parked_pvp_match_is_not_live_h2h_for_humans_first() {
        let reg = MatchRegistry::new_with_reconnect(4, D45);
        let gsid = Uuid::new_v4();
        assert!(reg.allocate(
            &["slot-zero".to_string(), "slot-one".to_string()],
            vec![Loadout::default(), Loadout::default()],
            gsid,
        ));
        let a: SocketAddr = "10.99.0.47:41000".parse().unwrap();
        let b: SocketAddr = "10.99.0.48:42000".parse().unwrap();
        reg.admit(a, "slot-zero", &[3u8; 32]).unwrap();
        reg.admit(b, "slot-one", &[5u8; 32]).unwrap();
        assert_eq!(reg.live_pvp_count(), 1, "both connected: a live h2h fight");
        let t0 = Instant::now();
        assert!(reg.park_departed(&a, t0));
        assert_eq!(
            reg.live_pvp_count(),
            0,
            "a parked match is not a live fight"
        );
        assert!(reg.park_departed(&b, t0));
        assert_eq!(reg.last_pvp_end(), None);
        reg.expire_parked(t0 + Duration::from_secs(20));
        assert_eq!(reg.active_count(), 0);
        assert_eq!(
            reg.last_pvp_end(),
            Some(t0 + Duration::from_secs(20)),
            "the conceded h2h match counts as a human seen lately"
        );
        assert!(reg.match_ended_at(gsid).is_some());
    }

    /// Resuming the parked player makes the match live h2h again.
    #[test]
    fn a_resumed_pvp_match_counts_as_live_h2h_again() {
        let reg = MatchRegistry::new_with_reconnect(4, D45);
        let gsid = Uuid::new_v4();
        assert!(reg.allocate(
            &["slot-zero".to_string(), "slot-one".to_string()],
            vec![Loadout::default(), Loadout::default()],
            gsid,
        ));
        let a: SocketAddr = "84.130.178.201:41000".parse().unwrap();
        let b: SocketAddr = "10.99.0.48:42000".parse().unwrap();
        assert!(reg.note_connect(a, HD_DATA).is_none());
        reg.admit_connection(a, &[3u8; 32]).unwrap();
        reg.admit_connection(b, &[5u8; 32]).unwrap();
        assert!(reg.park_departed(&a, Instant::now()));
        assert_eq!(reg.live_pvp_count(), 0);
        let new: SocketAddr = "84.130.178.201:41999".parse().unwrap();
        assert!(reg.note_connect(new, HD_DATA).is_some());
        assert_eq!(reg.live_pvp_count(), 1);
    }

    #[test]
    fn reconnect_policy_env_values() {
        assert_eq!(ReconnectPolicy::from_env_values(None, None), D45);
        assert_eq!(
            ReconnectPolicy::from_env_values(Some("0"), Some("20")),
            ReconnectPolicy::OFF
        );
        assert_eq!(
            ReconnectPolicy::from_env_values(Some("off"), None),
            ReconnectPolicy::OFF
        );
        assert_eq!(
            ReconnectPolicy::from_env_values(Some("1"), Some("45")).grace,
            Some(Duration::from_secs(45))
        );
        let no_park = ReconnectPolicy::from_env_values(None, Some("0"));
        assert_eq!(no_park.grace, None);
        assert!(no_park.new_ip);
    }

    // ---- #681: a previous match's socket must not take the new match's slot ----

    const S681_DATA: u32 = 0x1999_c77d; // prod 2026-11-28, match dfdaded5
    fn s681_ip() -> IpAddr {
        "62.157.57.164".parse().unwrap()
    }

    /// A solo-vs-bot match whose ticket came from `s681_ip()`, with the human
    /// connected from `addr` under [`S681_DATA`].
    fn s681_match(reg: &MatchRegistry, addr: SocketAddr) -> Uuid {
        let gsid = Uuid::new_v4();
        assert!(reg.allocate_with_bots_and_peer_ips(
            &[format!("psess-{gsid}")],
            vec![Loadout::default(), Loadout::default()],
            gsid,
            1,
            &[Some(s681_ip())],
            MatchRankingContext::default(),
        ));
        assert!(reg.note_connect(addr, S681_DATA).is_none(), "first connect");
        reg.admit_connection(addr, &[3u8; 32]).expect("admitted");
        gsid
    }

    /// Match b428d97b ends with the player on :44004; he is paired again at once
    /// and joins dfdaded5 from :49378. The old process's :44004 socket then dials
    /// in again with the same CONNECT data from the same IP.
    fn s681_previous_then_next(reg: &MatchRegistry) -> (SocketAddr, SocketAddr, Uuid) {
        let previous: SocketAddr = "62.157.57.164:44004".parse().unwrap();
        let live: SocketAddr = "62.157.57.164:49378".parse().unwrap();
        let first = s681_match(reg, previous);
        reg.finish_for_test(first);
        assert_eq!(reg.take_finished_peers(), vec![previous]);
        let next = s681_match(reg, live);
        (previous, live, next)
    }

    /// The #681 hijack, replayed: the rebind used to move dfdaded5's slot onto the
    /// dead :44004 socket, so the player's live traffic on :49378 went nowhere.
    #[test]
    fn a_previous_matchs_socket_cannot_rebind_into_the_next_match() {
        for policy in [ReconnectPolicy::OFF, D45] {
            let reg = MatchRegistry::new_with_reconnect(4, policy);
            let (previous, live, next) = s681_previous_then_next(&reg);
            assert!(
                reg.note_connect(previous, S681_DATA).is_none(),
                "the previous match's socket is not a reconnect into the next one"
            );
            assert!(reg.is_active(&live), "the slot keeps its live socket");
            assert!(!reg.is_active(&previous));
            assert_eq!(reg.debug_list()[0].peers[0].addr, live);
            assert_eq!(reg.debug_list()[0].peers[0].rebind_count, 0);

            // A genuine reconnect of the same match (Wi-Fi flap → a fresh port)
            // still moves the slot.
            let fresh: SocketAddr = "62.157.57.164:51234".parse().unwrap();
            let rebind = reg
                .note_connect(fresh, S681_DATA)
                .expect("a fresh port of the same match is a reconnect");
            assert_eq!(rebind.old_addr, live);
            assert!(reg.is_active(&fresh));
            assert_eq!(reg.debug_list()[0].game_session_id, next);
        }
    }

    /// A refused stale socket that keeps trying (an account sighting re-runs every
    /// unbound connect) stays refused, even across what would have been its TTL.
    #[test]
    fn a_refused_stale_socket_stays_refused_on_recheck() {
        let reg = MatchRegistry::new_with_reconnect(4, D45);
        let (previous, live, _) = s681_previous_then_next(&reg);
        let account = Uuid::new_v4();
        reg.set_slot_accounts(reg.debug_list()[0].game_session_id, &[Some(account)]);
        let almost = STALE_SOCKET_TTL - Duration::from_secs(1);
        assert!(reg.note_connect(previous, S681_DATA).is_none());
        reg.age_addr_owner_for_test(previous, almost);
        reg.note_account_ip(account, "10.1.2.3".parse().unwrap());
        assert!(reg.recheck_reconnects().is_empty(), "still inside the TTL");
        reg.age_addr_owner_for_test(previous, almost);
        // Nearly two TTLs after the match ended, but the last refusal refreshed it.
        reg.note_account_ip(account, "10.1.2.4".parse().unwrap());
        assert!(
            reg.recheck_reconnects().is_empty(),
            "the refusal refreshed the bar"
        );
        assert!(reg.is_active(&live));
    }

    /// Past the TTL the address is just an address: a NAT that hands a long-ago
    /// port back for a genuine reconnect (176.60.22.7 cycling 15 ports, ~20 min
    /// apart, both sides playing) must still rebind.
    #[test]
    fn an_old_matchs_socket_rebinds_again_once_the_ttl_has_passed() {
        let reg = MatchRegistry::new(4);
        let (previous, live, _) = s681_previous_then_next(&reg);
        reg.age_addr_owner_for_test(previous, STALE_SOCKET_TTL);
        let rebind = reg
            .note_connect(previous, S681_DATA)
            .expect("past the TTL the port is free to come back");
        assert_eq!(rebind.old_addr, live);
        assert!(reg.is_active(&previous));
    }

    /// The ciphertext proof is two plaintext bytes, so the previous match's socket
    /// must not win the slot that way either; a fresh port still does.
    #[test]
    fn a_previous_matchs_socket_cannot_take_the_slot_by_ciphertext() {
        let reg = MatchRegistry::new(4);
        let previous: SocketAddr = "62.157.57.164:44004".parse().unwrap();
        let live: SocketAddr = "62.157.57.164:49378".parse().unwrap();
        let first = s681_match(&reg, previous);
        reg.finish_for_test(first);
        reg.take_finished_peers();

        let gsid = Uuid::new_v4();
        assert!(reg.allocate_with_bots_and_peer_ips(
            &["psess-next".to_string()],
            vec![Loadout::default(), Loadout::default()],
            gsid,
            1,
            &[Some(s681_ip())],
            MatchRankingContext::default(),
        ));
        let (client_sk, client_pk) = gen_keypair();
        let (server_pk, nonce) = reg.admit_connection(live, &client_pk).expect("admitted");
        let key = x25519_shared(&client_sk, &server_pk);
        let mut encrypted = vec![0x84, 54, 0, 0, 0, 0];
        chacha20_legacy_xor(&mut encrypted, &key, &nonce);

        assert!(reg.rebind_encrypted_peer(previous, &encrypted).is_none());
        assert!(reg.is_active(&live));
        let fresh: SocketAddr = "62.157.57.164:51234".parse().unwrap();
        let rebind = reg
            .rebind_encrypted_peer(fresh, &encrypted)
            .expect("a fresh port with valid ciphertext is the client");
        assert_eq!(rebind.old_addr, live);
    }

    /// The zombie can also dial in while its player is still in the lobby (no
    /// match to refuse it from yet) and idle there. The CONNECT decided it was a
    /// stale socket, so a later account sighting must not hand it the next match's
    /// slot, however long after the TTL that comes.
    #[test]
    fn a_zombie_that_connected_in_the_lobby_stays_barred_past_the_ttl() {
        let reg = MatchRegistry::new_with_reconnect(4, D45);
        let previous: SocketAddr = "62.157.57.164:44004".parse().unwrap();
        let live: SocketAddr = "62.157.57.164:49378".parse().unwrap();
        let first = s681_match(&reg, previous);
        reg.finish_for_test(first);
        reg.take_finished_peers();
        assert!(
            reg.note_connect(previous, S681_DATA).is_none(),
            "nothing to join"
        );
        reg.age_addr_owner_for_test(previous, STALE_SOCKET_TTL * 2);

        let next = s681_match(&reg, live);
        let account = Uuid::new_v4();
        reg.set_slot_accounts(next, &[Some(account)]);
        reg.note_account_ip(account, "10.1.2.3".parse().unwrap());
        assert!(reg.recheck_reconnects().is_empty());
        assert!(reg.is_active(&live));

        // The connect bar dies with that ENet peer; the refusal above refreshed the
        // address bar, so only once THAT lapses is a new connect on the port free.
        reg.forget_connect(&previous);
        reg.age_addr_owner_for_test(previous, STALE_SOCKET_TTL);
        assert!(reg.note_connect(previous, S681_DATA).is_some());
    }

    /// The address's match is still running (the player left a PvP match whose
    /// opponent fights on): it is barred however long ago it was bound.
    #[test]
    fn an_address_of_a_match_still_running_cannot_rebind_elsewhere() {
        let reg = MatchRegistry::new(4);
        let previous: SocketAddr = "62.157.57.164:44004".parse().unwrap();
        let opponent: SocketAddr = "5.195.212.19:44196".parse().unwrap();
        let live: SocketAddr = "62.157.57.164:49378".parse().unwrap();
        let first = Uuid::new_v4();
        assert!(reg.allocate_with_bots_and_peer_ips(
            &["p-a".to_string(), "p-b".to_string()],
            vec![Loadout::default(), Loadout::default()],
            first,
            2,
            &[Some(s681_ip()), Some(opponent.ip())],
            MatchRankingContext::default(),
        ));
        reg.note_connect(previous, S681_DATA);
        reg.admit_connection(previous, &[3u8; 32])
            .expect("admitted");
        reg.admit_connection(opponent, &[4u8; 32])
            .expect("admitted");
        reg.peer_departed(&previous, Instant::now());
        reg.forget_connect(&previous);
        reg.age_addr_owner_for_test(previous, STALE_SOCKET_TTL * 2);

        s681_match(&reg, live);
        assert!(reg.note_connect(previous, S681_DATA).is_none());
        assert!(reg.is_active(&live));
    }

    /// The TTL runs from when the previous match ENDED, not from when the address
    /// joined it: a long match must not age its sockets out while it is played.
    #[test]
    fn the_ttl_runs_from_the_previous_matchs_end() {
        for parked_out in [false, true] {
            let reg = MatchRegistry::new_with_reconnect(4, D45);
            let previous: SocketAddr = "62.157.57.164:44004".parse().unwrap();
            let live: SocketAddr = "62.157.57.164:49378".parse().unwrap();
            let first = s681_match(&reg, previous);
            // Bound well over a TTL ago, then the match ends now.
            reg.age_addr_owner_for_test(previous, STALE_SOCKET_TTL * 2);
            if parked_out {
                let t0 = Instant::now();
                assert!(reg.park_departed(&previous, t0));
                reg.expire_parked(t0 + Duration::from_secs(21));
                assert_eq!(reg.active_count(), 0, "the expiry retired the match");
            } else {
                reg.finish_for_test(first);
                reg.take_finished_peers();
            }
            s681_match(&reg, live);
            assert!(
                reg.note_connect(previous, S681_DATA).is_none(),
                "parked_out={parked_out}: just released"
            );
            assert!(reg.is_active(&live));
        }
    }

    /// A zombie refused by its CONNECT-time bar, that then reconnects as a new ENet
    /// peer, is judged by the address bar; every refusal must have refreshed it.
    #[test]
    fn a_zombie_refused_by_its_connect_bar_keeps_the_address_barred() {
        let reg = MatchRegistry::new_with_reconnect(4, D45);
        let (previous, live, next) = s681_previous_then_next(&reg);
        let account = Uuid::new_v4();
        reg.set_slot_accounts(next, &[Some(account)]);
        assert!(reg.note_connect(previous, S681_DATA).is_none());
        reg.age_addr_owner_for_test(previous, STALE_SOCKET_TTL - Duration::from_secs(1));
        reg.note_account_ip(account, "10.1.2.3".parse().unwrap());
        assert!(reg.recheck_reconnects().is_empty());
        reg.age_addr_owner_for_test(previous, Duration::from_secs(2));
        reg.forget_connect(&previous);
        assert!(reg.note_connect(previous, S681_DATA).is_none());
        assert!(reg.is_active(&live));
    }

    // ---- A player who leaves before the backend match exists (no-card endings) ----
    //
    // Retail, from the combat captures: a player who leaves while the Match is at
    // WaitingForPlayers(3) or InitialPlayerSetup(4) ends the match with NO card. The
    // Match goes straight to DisconnectingPlayersAfterMatch(19) with a player count of
    // one, and ~5 s later the survivor is ENet-disconnected with data 6
    // (`DisconnectReason.NotEnoughPlayers`). s385 2686091 → 2686140 → 2686177 (and
    // a38f6042, 04fd5518, 100e3c6d in the same session). The fork used to leave the
    // survivor in a match nobody ticks forward (unbound leaver) or play a departure
    // victory card it never earned (bound leaver).

    const NC_PSID_A: &str = "aaaaaaaa-5555-5555-5555-555555555555";
    const NC_PSID_B: &str = "bbbbbbbb-6666-6666-6666-666666666666";

    fn full_pair(reg: &MatchRegistry, bind: bool) -> (Uuid, SocketAddr, SocketAddr) {
        let gsid = Uuid::new_v4();
        assert!(reg.allocate(
            &[NC_PSID_A.to_string(), NC_PSID_B.to_string()],
            vec![Loadout::default(), Loadout::default()],
            gsid,
        ));
        let a: SocketAddr = "10.99.1.10:5000".parse().unwrap();
        let b: SocketAddr = "10.99.1.11:5000".parse().unwrap();
        if bind {
            assert!(reg.admit(a, NC_PSID_A, &[7u8; 32]).is_some());
            assert!(reg.admit(b, NC_PSID_B, &[8u8; 32]).is_some());
        } else {
            reg.admit_connection(a, &[7u8; 32]).expect("A admitted");
            reg.admit_connection(b, &[8u8; 32]).expect("B admitted");
        }
        (gsid, a, b)
    }

    fn crypto_of(reg: &MatchRegistry, gsid: Uuid, addr: SocketAddr) -> ([u8; 32], [u8; 8]) {
        let matches = reg.matches.lock().unwrap();
        let p = matches[&gsid]
            .players
            .iter()
            .find(|p| p.addr == addr)
            .unwrap();
        (p.crypto.key, p.crypto.nonce)
    }

    /// Decrypt `frames` addressed to `addr` and describe the Match updates and cards:
    /// `M<state>/<count>/<timeout rounded>` and `op49`.
    fn nc_describe(
        frames: &[(SocketAddr, u8, Vec<u8>)],
        addr: SocketAddr,
        crypto: ([u8; 32], [u8; 8]),
    ) -> Vec<String> {
        let mut out = Vec::new();
        for (to, _, ct) in frames {
            if *to != addr {
                continue;
            }
            let mut plain = ct.clone();
            chacha20_legacy_xor(&mut plain, &crypto.0, &crypto.1);
            if plain.len() < 3 || plain[0] != 0xBE {
                continue;
            }
            let nd = arena_proto::parse_netdata(&plain[2..]);
            if nd.int(1) == Some(54) && nd.int(3) == Some(49) {
                out.push("op49".to_string());
            } else if nd.int(1) == Some(54) && nd.string(9).is_some() && nd.int(5).is_some() {
                let t = match nd.get(6) {
                    Some(arena_proto::NetDataValue::Float(f)) => f.round() as i64,
                    _ => -1,
                };
                out.push(format!(
                    "M{}/{}/{}",
                    nd.int(5).unwrap(),
                    nd.int(4).unwrap_or(-1),
                    t
                ));
            }
        }
        out
    }

    /// The reported gap: a peer that leaves before its fighter slot is bound (no
    /// PlayerInfo yet). It used to be dropped silently; the survivor stayed in a full
    /// match whose FSM waits for a second peer forever, until MATCH_MAX_AGE (10 min).
    /// Retail ends it at once with NotEnoughPlayers.
    #[test]
    fn a_peer_leaving_before_slot_binding_releases_the_survivor_with_not_enough_players() {
        let reg = MatchRegistry::new(4);
        let (gsid, a, b) = full_pair(&reg, false);
        let t0 = Instant::now();
        // Inside SLOT_BIND_GRACE: the engine is still Connecting, nothing is bound.
        let early = reg.tick_matches(t0 + Duration::from_millis(500));
        assert!(
            early.is_empty(),
            "the identity burst is held while slots are unbound"
        );
        assert!(
            !reg.matches.lock().unwrap()[&gsid]
                .peer_to_slot
                .contains_key(&b)
        );

        let frames = reg.peer_departed(&b, t0 + Duration::from_secs(1));
        assert!(
            frames.is_empty(),
            "no Match object exists yet, so nothing to update"
        );
        // Nothing more is ever sent to the survivor: no card, no walk.
        for i in 1..=40u64 {
            assert!(
                reg.tick_matches(t0 + Duration::from_millis(1000 + 250 * i))
                    .is_empty(),
                "tick {i} sent the survivor something after an aborted setup"
            );
        }
        let released = reg.sweep_expired(t0 + Duration::from_secs(2));
        assert_eq!(
            released,
            vec![ReclaimedPeer {
                addr: a,
                reason: disconnect_reason::NOT_ENOUGH_PLAYERS
            }],
            "the next sweep releases the survivor with NotEnoughPlayers (retail data 6)"
        );
        assert_eq!(reg.active_count(), 0, "the permit is freed");
    }

    /// A bound leaver during the Spawning hold, with the Match at InitialPlayerSetup(4):
    /// retail s385 2686091 → 2686140 — Match → 19, count 1, the rest of the 30 s
    /// timeout, no card — then NotEnoughPlayers. The fork used to run the departure
    /// walk (17 → 15 + an op49 OtherPlayerTimedOut card and a win) for a match whose
    /// backend never existed.
    #[test]
    fn a_leave_at_initial_player_setup_ends_with_disconnecting_and_no_card() {
        let reg = MatchRegistry::new(4);
        let (gsid, a, b) = full_pair(&reg, true);
        let crypto = crypto_of(&reg, gsid, a);
        let t0 = Instant::now();
        let mut before = Vec::new();
        before.extend(reg.tick_matches(t0));
        before.extend(reg.tick_matches(t0 + Duration::from_millis(1100)));
        let seen = nc_describe(&before, a, crypto);
        assert_eq!(
            seen.last().map(String::as_str),
            Some("M4/2/30"),
            "setup reached InitialPlayerSetup: {seen:?}"
        );

        let frames = reg.peer_departed(&b, t0 + Duration::from_secs(2));
        assert_eq!(
            nc_describe(&frames, a, crypto),
            vec!["M19/1/29"],
            "retail: straight to DisconnectingPlayersAfterMatch, one player, the state's \
             remaining timeout, and nothing else"
        );
        let mut after = Vec::new();
        for i in 1..=120u64 {
            after.extend(
                reg.tick_matches(t0 + Duration::from_secs(2) + Duration::from_millis(250 * i)),
            );
        }
        assert_eq!(
            nc_describe(&after, a, crypto),
            Vec::<String>::new(),
            "no BackendMatchCreation, no BackendMatchEnd/Victory, no op49 card"
        );
        assert_eq!(
            reg.sweep_expired(t0 + Duration::from_secs(5)),
            vec![ReclaimedPeer {
                addr: a,
                reason: disconnect_reason::NOT_ENOUGH_PLAYERS
            }],
        );
        assert!(!reg.is_active(&a));
    }

    /// The control: once BackendMatchCreated is out (s593 4241309 left at
    /// OpponentFoundFeedback), a leave is a departure and the survivor gets the
    /// OtherPlayerTimedOut card — not an abort.
    #[test]
    fn a_leave_after_backend_match_creation_is_still_a_departure_with_a_card() {
        let reg = MatchRegistry::new(4);
        let (gsid, a, b) = full_pair(&reg, true);
        let crypto = crypto_of(&reg, gsid, a);
        let t0 = Instant::now();
        let mut before = Vec::new();
        for ms in [0u64, 1100, 4100] {
            before.extend(reg.tick_matches(t0 + Duration::from_millis(ms)));
        }
        assert!(
            nc_describe(&before, a, crypto)
                .iter()
                .any(|s| s.starts_with("M5/")),
            "BackendMatchCreation reached"
        );
        let leave = t0 + Duration::from_millis(4500);
        let mut frames = reg.peer_departed(&b, leave);
        for i in 1..=120u64 {
            frames.extend(reg.tick_matches(leave + Duration::from_millis(250 * i)));
        }
        let seen = nc_describe(&frames, a, crypto);
        assert!(!seen.iter().any(|s| s.starts_with("M19/1/29")), "{seen:?}");
        assert!(seen.iter().any(|s| s.starts_with("M17/1/")), "{seen:?}");
        assert!(
            seen.contains(&"op49".to_string()),
            "the survivor gets its card: {seen:?}"
        );
        assert!(reg.sweep_expired(leave + Duration::from_secs(1)).is_empty());
    }

    /// Retail: the player still waiting when nobody else ever arrives gets NO card
    /// either (s447 3035545 → 3035643 → 3035672, s385 2685868 → 2686018 → 2686067:
    /// WaitingForPlayers(3) with count 1 → 19 at the 20 s timeout → DISCONNECT data 6).
    /// The sweep's reclaim already disconnects with NotEnoughPlayers; pin that it never
    /// grows a card.
    #[test]
    fn a_match_whose_opponent_never_arrives_ends_without_a_card() {
        let reg = MatchRegistry::new(4);
        let gsid = Uuid::new_v4();
        assert!(reg.allocate(
            &[NC_PSID_A.to_string(), NC_PSID_B.to_string()],
            vec![Loadout::default(), Loadout::default()],
            gsid,
        ));
        let a: SocketAddr = "10.99.1.20:5000".parse().unwrap();
        assert!(reg.admit(a, NC_PSID_A, &[7u8; 32]).is_some());
        let crypto = crypto_of(&reg, gsid, a);
        let t0 = Instant::now();
        let mut sent = Vec::new();
        for i in 0..=140u64 {
            sent.extend(reg.tick_matches(t0 + Duration::from_millis(250 * i)));
        }
        assert!(!nc_describe(&sent, a, crypto).contains(&"op49".to_string()));
        assert_eq!(
            reg.sweep_expired(t0 + CONNECT_DEADLINE + Duration::from_secs(1)),
            vec![ReclaimedPeer {
                addr: a,
                reason: disconnect_reason::NOT_ENOUGH_PLAYERS
            }],
        );
    }

    // ---- #871: post-match inbound diagnostics ---------------------------------

    /// A solo-vs-bot match whose human (character `char_uuid`) connected from
    /// `addr` with a real key exchange. Returns the gsid and the client's crypto.
    fn post_match_fixture(
        reg: &MatchRegistry,
        addr: SocketAddr,
        char_uuid: &str,
    ) -> (Uuid, CryptoCtx) {
        let gsid = Uuid::new_v4();
        let mut human = crate::arena::combat::loadout::starter();
        human.character_uuid = char_uuid.to_string();
        assert!(reg.allocate_with_bots_and_peer_ips(
            &[format!("psess-{gsid}")],
            vec![human, Loadout::default()],
            gsid,
            1,
            &[None],
            MatchRankingContext::default(),
        ));
        let (client_sk, client_pk) = gen_keypair();
        let (server_pk, nonce) = reg.admit_connection(addr, &client_pk).expect("admitted");
        (
            gsid,
            CryptoCtx {
                key: x25519_shared(&client_sk, &server_pk),
                nonce,
            },
        )
    }

    /// An encrypted c2s UserMessage carrying `gmid`, as the client sends it.
    fn c2s_gmid(c: &CryptoCtx, gmid: u8) -> Vec<u8> {
        let mut w = arena_proto::NetDataWriter::new();
        w.int(0, 7).byte(1, 55).byte(2, 3).byte(3, gmid);
        let mut f = crate::arena::combat::messages::frame_for_test(w.finish());
        f[0] = 0x84;
        chacha20_legacy_xor(&mut f, &c.key, &c.nonce);
        f
    }

    fn post_match_logged(reg: &MatchRegistry, addr: &SocketAddr) -> Option<u32> {
        reg.post_match.lock().unwrap().get(addr).map(|e| e.logged)
    }

    #[test]
    fn a_retired_peers_frames_are_named_and_capped() {
        let reg = MatchRegistry::new(4);
        let addr: SocketAddr = "10.9.8.7:40001".parse().unwrap();
        let (gsid, c) = post_match_fixture(&reg, addr, "c0ffee00-0000-0000-0000-000000000001");
        reg.finish_for_test(gsid);
        assert_eq!(reg.take_finished_peers(), vec![addr]);
        assert!(!reg.is_active(&addr));
        let now = Instant::now();

        let first = reg
            .note_retired_peer_inbound(&addr, &c2s_gmid(&c, 36), now)
            .expect("a retired peer's own ciphertext is recognised");
        assert_eq!(
            first,
            PostMatchNote {
                logged: true,
                loadout_logged: true,
                gmid: Some(36)
            }
        );
        // The loadout line is once per peer per match.
        let again = reg
            .note_retired_peer_inbound(&addr, &c2s_gmid(&c, 36), now)
            .unwrap();
        assert!(again.logged && !again.loadout_logged);

        for _ in 2..POST_MATCH_LOG_CAP {
            assert!(
                reg.note_retired_peer_inbound(&addr, &c2s_gmid(&c, 23), now)
                    .unwrap()
                    .logged
            );
        }
        assert_eq!(post_match_logged(&reg, &addr), Some(POST_MATCH_LOG_CAP));
        let over = reg
            .note_retired_peer_inbound(&addr, &c2s_gmid(&c, 23), now)
            .unwrap();
        assert!(!over.logged, "the cap holds");
        assert_eq!(post_match_logged(&reg, &addr), Some(POST_MATCH_LOG_CAP));

        // Someone else's ciphertext, another address, or a stale entry: not ours.
        let stranger = CryptoCtx {
            key: [9; 32],
            nonce: [1; 8],
        };
        assert!(
            reg.note_retired_peer_inbound(&addr, &c2s_gmid(&stranger, 36), now)
                .is_none()
        );
        let other: SocketAddr = "10.9.8.7:40002".parse().unwrap();
        assert!(
            reg.note_retired_peer_inbound(&other, &c2s_gmid(&c, 36), now)
                .is_none()
        );
        assert!(
            reg.note_retired_peer_inbound(&addr, &c2s_gmid(&c, 36), now + POST_MATCH_MEMORY)
                .is_none()
        );
    }

    #[test]
    fn a_decided_matchs_inbound_is_logged_but_a_live_one_is_not() {
        let reg = MatchRegistry::new(4);
        let addr: SocketAddr = "10.9.8.6:40001".parse().unwrap();
        let (gsid, c) = post_match_fixture(&reg, addr, "c0ffee00-0000-0000-0000-000000000002");
        reg.handle_live_user_data(&addr, &c2s_gmid(&c, 23))
            .expect("live");
        assert_eq!(
            post_match_logged(&reg, &addr),
            None,
            "mid-match frames are not logged here"
        );

        reg.decide_for_test(gsid, 0);
        for _ in 0..POST_MATCH_LOG_CAP + 5 {
            reg.handle_live_user_data(&addr, &c2s_gmid(&c, 36))
                .expect("still registered");
        }
        assert_eq!(post_match_logged(&reg, &addr), Some(POST_MATCH_LOG_CAP));

        // Retirement keeps the same counter: the cap is per peer per match.
        reg.finish_for_test(gsid);
        reg.take_finished_peers();
        let n = reg
            .note_retired_peer_inbound(&addr, &c2s_gmid(&c, 36), Instant::now())
            .unwrap();
        assert!(!n.logged && !n.loadout_logged);
    }

    #[test]
    fn a_decided_match_no_longer_takes_a_between_rounds_loadout() {
        let reg = MatchRegistry::new(4);
        let addr: SocketAddr = "10.9.8.5:40001".parse().unwrap();
        let ch = "c0ffee00-0000-0000-0000-000000000003";
        let (gsid, _) = post_match_fixture(&reg, addr, ch);
        assert!(reg.has_live_human(ch));
        reg.decide_for_test(gsid, 1);
        assert!(
            !reg.has_live_human(ch),
            "a save on the results screen is not staged"
        );
        assert!(!reg.stage_between_rounds_loadout(ch, Loadout::default()));
    }

    #[test]
    fn the_post_match_line_names_the_op_and_never_the_payload() {
        let gsid = Uuid::nil();
        let peer: SocketAddr = "1.2.3.4:5".parse().unwrap();
        assert_eq!(
            format_post_match_op(
                gsid,
                &peer,
                Some(0),
                None,
                "abc",
                "retired",
                Some(0x36),
                Some(36),
                12,
                "2100",
                "40",
                3
            ),
            "arena-postmatch-op #871: match=00000000-0000-0000-0000-000000000000 peer=1.2.3.4:5 \
             slot=0 account=- char=abc phase=retired carrier=0x36 gmid=36(PlayerLoadoutReady) \
             len=12B ms_since_decided=2100 ms_since_finished=40 n=3/50"
        );
    }
}
