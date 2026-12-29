//! The per-match combat engine — replaces the old placeholder `MatchInstance`.
//!
//! Owns a [`MatchCombat`] (authoritative state) and exposes the two entry points
//! the match layer drives:
//!   - [`MatchInstance::on_c2s`] — an inbound decrypted client message.
//!   - [`MatchInstance::on_tick`] — the per-loop tick (server-initiated messages:
//!     the flow-control state machine, plus DoT/cooldown/round logic in Phase C).
//!
//! Both return `(target_slot, full_user_data)` pairs — the **complete** decrypted
//! s2c payload (`0xBE ‖ MessageType ‖ body`), which the match layer encrypts under
//! the target peer's key. (The old tuple returned a bare body + a separate op byte;
//! returning the full payload is honest about MessageType-vs-GameMessageId and lets
//! `messages::*` builders own the framing.)

use std::time::{Duration, Instant};

// `GameMessageId` is used only by the tests below; importing it here made every
// release build warn. See report #169.
#[cfg(test)]
use arena_proto::GameMessageId;
use arena_proto::NetDataValue;
use log::{debug, info};

use super::messages;
use super::resolve;
use super::state::{Fighter, FlowState, Loadout, MatchCombat, MatchState, NetRole};
use crate::arena::ranking::{self, MatchRankingContext};

/// DIAGNOSTIC: lowercase-hex a byte slice for the op58/op54 wire-byte logging.
fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// DIAGNOSTIC: render the parsed op58 NetData as `propId=value` Longs (hex+dec) so
/// the live c2s op58 can be diffed against the retail clock0/token decode.
fn fmt_netdata_longs(p: &arena_proto::NetDataParse) -> String {
    let mut parts = Vec::new();
    for (pid, v) in &p.props {
        match v {
            NetDataValue::Long(x) => parts.push(format!("p{pid}=Long(0x{:016x}={x})", *x as u64)),
            other => parts.push(format!("p{pid}={other:?}")),
        }
    }
    format!("[{}] ok={}", parts.join(", "), p.ok)
}

/// Carrier MessageType (`user_data[1]`) of the op58 match-CLOCK message — the
/// round-start clock-sync. The client SENDS this c2s on connect (two Longs:
/// `[clock0=0, token]`) and BLOCKS in MatchState `AwaitingClientBackendSynchronization`
/// until the server replies `op58 [server_clock_ticks, token]` echoing the SAME
/// token back to that one client — only then does it upload its loadout (op54).
/// Our prior bug shipped op58 only as an UNSOLICITED broadcast (no token echo) and
/// dropped the client's c2s op58 in `resolve` (early-return off StateTimeout), so
/// the client hung at "Connecting…". [capture-proven from s506.]
const CARRIER_CLOCK: u8 = 0x3a; // 58
/// Cadence of the `StateTimeout` flow heartbeat (server→client keepalive while a
/// phase runs). Captured cadence is sub-second; tunable.
const HEARTBEAT: Duration = Duration::from_millis(500);
/// A live PvP round lasts 120 seconds. This is the same value advertised to the
/// client in `MatchState::InRound`; unlike the other setup-state timeouts, it is
/// also an authoritative gameplay deadline. Without enforcing it here, two human
/// players whose clients desynchronised could remain in `StateTimeout` until the
/// registry's unrelated 10-minute leak-reclamation sweep dropped the match.
const ROUND_TIMEOUT_SECS: u64 = 120;
const ROUND_TIMEOUT: Duration = Duration::from_secs(ROUND_TIMEOUT_SECS);
const ROUND_TIMEOUT_WIRE: f32 = ROUND_TIMEOUT_SECS as f32;
/// Hold in the `Spawning` phase between the spawn/profile burst and the
/// `BackendMatchCreated` flow state. Retail staggers these ~4s (s506: spawns
/// 05:05:36, BackendMatchCreated 05:05:40); announcing the match in the same tick as
/// the spawns preempts the client's loadout-upload handshake → "Connecting" hang.
const SPAWN_HANDSHAKE_HOLD: Duration = Duration::from_secs(4);
/// Stagger between the Match-object spawn (`WaitingForPlayers`=3) and the
/// `InitialPlayerSetup`(4) update. Retail s506 obj 123: state 3 @05:05:36 → state 4
/// @05:05:37 (~1s). Both 3 and 4 must be SEEN by the client (it binds players across
/// them); a small hold lets it process the spawn before the 4 update.
const MATCH_SETUP_STAGGER: Duration = Duration::from_secs(1);
/// `CurrentMatchStateTimeout` (Match propId6) sent with the `WaitingForPlayers`(3)
/// spawn / `InitialPlayerSetup`(4) update — capture values from s506 (20s / 30s). The
/// client uses it for the lobby countdown only; not the binding gate.
const MATCH_STATE_WAIT_TIMEOUT: f32 = 20.0;
const MATCH_STATE_SETUP_TIMEOUT: f32 = 30.0;
/// `CurrentMatchStateTimeout` sent with the `BackendMatchCreation`(5) update (s506: 10s).
const MATCH_STATE_BACKEND_TIMEOUT: f32 = 10.0;

/// The retail round-0 `MatchState` progression AFTER `BackendMatchCreation`(5) —
/// the path the client walks from "Setting up…" into the live fight. Each entry is
/// `(state, hold_before_this_state, state_timeout_secs)`: `hold_before` is how long
/// to wait (since entering the *previous* state) before sending this state's op55
/// update; `state_timeout_secs` is the `CurrentMatchStateTimeout` value (Match
/// propId6) the client shows as the countdown for that state.
///
/// **Capture-proven against s506 obj 123 (round 0), 2026-06-19** — the decoded op55
/// (carrier 0x35) MatchState updates and their wall-clock deltas:
/// ```text
///  5 BackendMatchCreation    05:05:40  (10s)   ← entered by the FSM (Spawning→BackendMatchCreated)
///  6 OpponentFoundFeedback   05:05:40  (1.5s)  +0s  (same tick as 5)
///  7 PreMatch                05:05:42  (3.0s)  +2s
/// 11 OpponentShowcase        05:05:45  (12.0s) +3s  (round 0 SKIPS 8/9/10 — those are the
///                                                     between-rounds loadout re-choice, seen
///                                                     only in round 1)
/// 12 PreRound                05:05:57  (4.0s)  +12s (== the OpponentShowcase timeout)
/// 13 InRound                 05:06:02  (120s)  +5s  ← THE FIGHT (client enters the combat scene)
/// ```
/// Every transition is **server-timer-driven** (each inter-state gap ≈ the prior
/// state's `CurrentMatchStateTimeout`); none waits on a specific client message. The
/// client uploads its loadout EARLY (c2s op54 PlayerLoadoutReady/gmid20 + gmid36 during
/// states 3→5, before this sequence) and emits periodic op80 `MatchStateChangeAck`
/// flow echoes (handled as a no-op in `on_c2s`/`resolve`), so the server simply walks
/// the states on its own clock. Combat inputs (op37/op46) begin only after InRound(13).
/// The holds below are rounded from the s506 deltas (6:+0s, 7:+2s, 11:+3s, 12:+12s,
/// 13:+5s); the timeouts are the exact captured propId6 values.
const MATCH_STATE_ROUND0_PROGRESSION: &[(MatchState, Duration, f32)] = &[
    (
        MatchState::OpponentFoundFeedback,
        Duration::from_secs(0),
        1.5,
    ),
    (MatchState::PreMatch, Duration::from_secs(2), 3.0),
    (MatchState::OpponentShowcase, Duration::from_secs(3), 12.0),
    (MatchState::PreRound, Duration::from_secs(12), 4.0),
    (
        MatchState::InRound,
        Duration::from_secs(5),
        ROUND_TIMEOUT_WIRE,
    ),
];

/// The retail post-match `MatchState` walk AFTER a round-ending death — the path the
/// client follows from the kill to a clean result screen + lobby return. Each entry is
/// `(state, hold_before_this_state, state_timeout_secs)`, same shape as
/// [`MATCH_STATE_ROUND0_PROGRESSION`]: `hold_before` is the wait (since the PREVIOUS
/// state was entered) before this state's op55 update; `state_timeout_secs` is the
/// `CurrentMatchStateTimeout` (Match propId6) the client shows.
///
/// **Capture-proven against s506 obj 123 (the FINAL round of a best-of-3), 2026-06-19**
/// — decoded from prod `arena_udp_frames`. `PostRound`(14) is emitted by `resolve` at
/// the death itself (with op29 + op79 RoundEnd + op48 result); THIS table is the walk
/// the FSM does AFTER PostRound:
/// ```text
/// 14 PostRound             05:07:01  (3.0)         ← emitted at the death (resolve.rs)
///    op79 "StateTimeout"   05:07:04  (flow heartbeat, +3s after PostRound)
/// 17 BackendMatchEnd       05:07:05  (20.0)  +4s   (from PostRound)
/// 16 PostMatch             05:07:11  (5.0)   +6s
/// 19 DisconnectingPlayers… 05:07:16  (~0)    +5s   ← terminal → match Finished
/// ```
/// Notable: retail emits **Victory(15)** (an earlier note here claimed it skipped
/// it — the captures disagree: 15 appears in s615/s616/s506/s293, and never in any
/// of ours) and emits **BackendMatchEnd(17) BEFORE
/// PostMatch(16)** (the enum order is not the wire order). The inter-state gaps are the
/// observed wall-clock deltas (4/6/5 s); the timeouts are the exact captured propId6
/// values. We send an op79 `StateTimeout` flow heartbeat between PostRound and
/// BackendMatchEnd to mirror the s506 +3s heartbeat (kept simple — the periodic
/// StateTimeout heartbeat is suppressed in RoundEnd, so this is the only one).
const MATCH_STATE_MATCHEND_PROGRESSION: &[(MatchState, Duration, f32)] = &[
    (MatchState::BackendMatchEnd, Duration::from_secs(4), 20.0),
    // Victory(15) — the victory screen. We used to skip it on the belief that
    // retail did too; the captures say otherwise. Measured s615/s616/s506/s293:
    // the terminal order is PostRound(14) → BackendMatchEnd(17) → Victory(15) →
    // PostMatch(16) → Disconnecting(19), with Victory's own
    // CurrentMatchStateTimeout unanimously 5.0 across 33 samples. Retail's
    // 17 → 15 gap is ~1 s (observed +1 s and +0 s in s615's two matches).
    (MatchState::Victory, Duration::from_secs(1), 5.0),
    (MatchState::PostMatch, Duration::from_secs(6), 5.0),
    (
        MatchState::DisconnectingPlayersAfterMatch,
        Duration::from_secs(5),
        0.0,
    ),
];

/// The op49/op48 result_code (s506 = 3; near-constant, ≈ maxRounds/result enum).
const MATCH_END_RESULT_CODE: i32 = 3;

/// How a match ended early, as retail tells the two apart (C6-CONCEDE-CORPUS).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ending {
    /// The op28 exit button: a round result (op48) when it happens in a round, and an
    /// op49 with `MatchConceded`.
    Concession,
    /// An ENet departure: never an op48, and an op49 with `DisconnectReason` 24.
    Departure,
}

/// The pre-match PvP counters a recipient's op49 card has to advance, read off the
/// character snapshot the matchmaker loaded (`Loadout::profile_character_json`).
///
/// Phase 5 replaced the old hard-coded placeholder magnitudes with a real economy:
/// the card now reports the character's ACTUAL post-match trophies, streak, chest
/// meter, match count and ladder rung, and `arena_economy` persists exactly the
/// same numbers. Everything defaults to zero for a bot / starter loadout that has
/// no character row behind it.
#[derive(Debug, Clone, Copy, Default)]
struct PrePvpState {
    trophies: i64,
    high_water: i64,
    /// Raw `matchmakingPvpTrophies` (0 when absent). Only read to price a BOT
    /// opponent's Elo swing — see [`elo_opponent_trophies`].
    matchmaking: i64,
    chest_meter: i64,
    winning_streak: i64,
    matches_played: i64,
    challenge_rank: i64,
    level: u16,
}

/// Both slots' `pvpTrophies`, `(slot0, slot1)`, read off the loaded profiles (0 for
/// a bot or starter loadout): the second key of [`MatchCombat::draw_tiebreak_winner`].
pub(super) fn pvp_trophies(combat: &MatchCombat) -> (i64, i64) {
    let trophy = |slot: usize| {
        combat
            .fighters
            .get(slot)
            .map(|f| {
                PrePvpState::from_profile(&f.loadout.profile_character_json, f.loadout.level)
                    .trophies
            })
            .unwrap_or(0)
    };
    (trophy(0), trophy(1))
}

impl PrePvpState {
    /// Parse the PvP block out of a character profile blob. An empty/unparseable
    /// blob (bot, starter loadout) yields all-zero, which the reward path handles.
    fn from_profile(character_json: &str, fallback_level: u16) -> Self {
        let v: serde_json::Value =
            serde_json::from_str(character_json).unwrap_or(serde_json::Value::Null);
        let i = |k: &str| v.get(k).and_then(|x| x.as_i64()).unwrap_or(0);
        PrePvpState {
            trophies: i("pvpTrophies"),
            // `matchmakingPvpTrophies` is the season high-water mark; never let it
            // start below the live count or the ladder would demote on load.
            high_water: i("matchmakingPvpTrophies").max(i("pvpTrophies")),
            matchmaking: i("matchmakingPvpTrophies"),
            chest_meter: i("pvpChestMeter"),
            winning_streak: i("pvpWinningStreak"),
            matches_played: i("numberPvpMatchPlayed"),
            challenge_rank: v
                .get("challengeSeason")
                .and_then(|s| s.get("rank"))
                .and_then(|r| r.as_i64())
                .unwrap_or(1),
            level: v
                .get("level")
                .and_then(|x| x.as_u64())
                .map(|l| l as u16)
                .unwrap_or(fallback_level),
        }
    }
}

/// The opponent trophy count a slot's Elo swing is priced against.
///
/// Human opponent: their live `pvpTrophies`, unchanged from retail. Bot opponent:
/// [`crate::arena::arena_ladder::bot_opponent_trophies`] (report #224 — an authored rule; retail had
/// no bots). No opponent: the slot's own trophies, an even match.
fn elo_opponent_trophies(own: &PrePvpState, opponent: Option<(&PrePvpState, bool)>) -> i64 {
    match opponent {
        None => own.trophies,
        Some((opp, true)) => {
            crate::arena::arena_ladder::bot_opponent_trophies(own.trophies, opp.matchmaking)
        }
        Some((opp, false)) => opp.trophies,
    }
}

/// Build the capture-derived `rewardNewLevelArena` object independently of the
/// match state machine so its exact wire shape can be regression-tested.
///
/// `items` are the promotion items this card grants (the Blades piece of a new
/// arena, #319) — exactly the list the card also puts in
/// `inventory.backpack.items`, so empty when the card hides them.
fn promotion_reward_json(
    promo: &crate::arena::arena_ladder::PromotionRewards,
    chests: &[messages::MatchEndChest],
    items: &[blades_lib::economy::RewardItem],
) -> serde_json::Value {
    if promo.is_empty() {
        return serde_json::json!({});
    }

    let mut value = serde_json::Map::new();
    if !chests.is_empty() {
        value.insert("chests".into(), serde_json::json!(chests));
    }
    // The new-arena reward screen lists what this block holds. With the Blades
    // piece only in `inventory.backpack.items` it showed the Gems and chests and
    // no piece, and could hang (#762/#763). Same `items` shape as the match
    // `reward` block's #401 weapon, which the client renders.
    if !items.is_empty() {
        value.insert("items".into(), serde_json::json!(items));
    }
    if !promo.stackable_items.is_empty() {
        value.insert(
            "stackableItems".into(),
            serde_json::json!(
                promo
                    .stackable_items
                    .iter()
                    .copied()
                    .collect::<std::collections::BTreeMap<_, _>>()
            ),
        );
    }
    // The rung's fixed currencies (e.g. 50 / 100 Gems for a new arena). They were
    // credited to the wallet but left off the card, so the victory screen showed no
    // Gems for a promotion (#297). Same `currencies` map as every other reward block.
    if !promo.currencies.is_empty() {
        value.insert(
            "currencies".into(),
            serde_json::json!(
                promo
                    .currencies
                    .iter()
                    .copied()
                    .collect::<std::collections::BTreeMap<_, _>>()
            ),
        );
    }
    value.insert("characterXp".into(), serde_json::json!(0));
    serde_json::Value::Object(value)
}

/// How long the between-rounds loadout screen (`ChooseLoadout`(8)) stays up, in
/// seconds. It is both the `CurrentMatchStateTimeout` the client counts down from and
/// the real dwell (the hold before `AwaitingClientBackendSynchronization`(9)), so the
/// screen never closes before the countdown the player is looking at.
///
/// NOT RETAIL (retail 20 s, s506: → 8 at 05:06:16, → 9 at 05:06:36). HauDrauf's rule,
/// moderator board item 31 / tracker #885 (HEXE, 2026-12-19): players who change gear
/// between rounds need a little longer to pick a potion as well. Shipped under the
/// owner's standing rule for HauDrauf's reversible common-good requests.
///
/// A Ready press (`SkipCurrentState`(57)) from every player still ends the phase early,
/// so the extra two seconds only cost anyone who is still choosing.
///
/// REVERT SWITCH: set this to [`RETAIL_LOADOUT_PHASE_SECS`] (20).
const LOADOUT_PHASE_SECS_885: u64 = 22;
/// Retail's between-rounds loadout window (s506, decoded in report #24).
#[allow(dead_code)]
const RETAIL_LOADOUT_PHASE_SECS: u64 = 20;

/// The retail BETWEEN-ROUNDS `MatchState` walk — the path from a NON-final round end
/// back into the next live round (best-of-3). Same `(state, hold_before, timeout)`
/// shape as the round-0 / match-end tables. `PostRound`(14) is emitted by `resolve`
/// at the death (with op29 + op79 RoundEnd + op48 result); THIS table is the walk the
/// FSM does AFTER PostRound for an intermediate round.
///
/// **Capture-derived from s506's round-0→round-1 transition** (decoded by the
/// post-match agent from prod `arena_udp_frames`):
/// ```text
/// 13 InRound          (round 0 live)
///    op79 RoundEnd    (emitted at the death, resolve.rs)
/// 14 PostRound        (emitted at the death, resolve.rs)
///  8 ChooseLoadout            (round bumped to 1)   ← the between-rounds loadout re-choice…
///  9 AwaitingClientBackendSynchronization
/// 10 SynchronizingLoadout
/// 11 OpponentShowcase
/// 12 PreRound
/// 13 InRound          (round 1 live)                ← re-enter the fight
/// ```
/// Round 0 SKIPS 8/9/10 (it goes 5→6→7→11→12→13, see [`MATCH_STATE_ROUND0_PROGRESSION`]);
/// the between-rounds walk ADDS the loadout re-choice 8→9→10 in front of the shared
/// 11→12→13 tail.
///
/// ## The durations below are DECODED, not mirrored (fixed 2026-08-17, report #24)
///
/// Every hold and every timeout in this table used to be a guess: the shared-tail holds
/// were copied from the round-0 cadence and the timeouts were "reuse the round-0 propId6
/// values". Byte-decoding s506's own between-rounds op55 stream (obj 123, propId5 state +
/// propId6 stateTimeoutSeconds, with the inter-frame gaps as the holds) shows that almost
/// none of them matched retail. The worst by far:
///
/// ```text
///                    hold_before        propId6 timeout
///                    ours    retail     ours    retail
///   ChooseLoadout      3s      3s       30.0    20.0
///   Awaiting           1s     20s       10.0    10.0     ← ChooseLoadout was held 1s, not 20s
///   Synchronizing      1s      1s       10.0    15.0
///   OpponentShowcase   1s      3s       12.0     5.0
///   PreRound          12s      5s        4.0     4.0
///   InRound            5s      4s      120.0   120.0
/// ```
///
/// Because `hold_before` is the wait BEFORE emitting a state, the *dwell* in
/// `ChooseLoadout` is the NEXT row's hold — so a 1 s `Awaiting` hold meant the
/// between-rounds loadout screen existed for exactly one second while we simultaneously
/// told the client it had 30 s to use it. Report #24 described the same event from both
/// ends: "my character replayed the loadout selection just before the fight" (the screen
/// did appear) and "there was no chance for anything between rounds" (it was gone before
/// he could touch it). Prod log from that match, three consecutive seconds:
///
/// ```text
///   17:19:47  round-ending death → LOOPING
///   17:19:50  → ChooseLoadout(8)
///   17:19:51  → AwaitingClientBackendSynchronization(9)
/// ```
///
/// A 20 s dwell (22 s since #885) is a long gap to sit through when a player is
/// ready early, which is exactly what retail's c2s `SkipCurrentState`(57) is for — see
/// [`MatchInstance::on_c2s_resolved`].
///
/// At the final `InRound`(13) the engine resets both fighters to full HP, re-broadcasts
/// their op65 stat words (so the HUD bars open the round full rather than showing the
/// dead fighter's last frame) and re-enters `StateTimeout` (the live round), bumping
/// `combat.round`.
///
/// The `ChooseLoadout` row is the one deliberate departure: its announced timeout and
/// its dwell (the `Awaiting` row's hold) both come from [`LOADOUT_PHASE_SECS_885`],
/// 22 s instead of retail's 20 s.
const MATCH_STATE_INTERROUND_PROGRESSION: &[(MatchState, Duration, f32)] = &[
    (
        MatchState::ChooseLoadout,
        Duration::from_secs(3),
        LOADOUT_PHASE_SECS_885 as f32,
    ),
    (
        MatchState::AwaitingClientBackendSynchronization,
        Duration::from_secs(LOADOUT_PHASE_SECS_885),
        10.0,
    ),
    (
        MatchState::SynchronizingLoadout,
        Duration::from_secs(1),
        15.0,
    ),
    (MatchState::OpponentShowcase, Duration::from_secs(3), 5.0),
    (MatchState::PreRound, Duration::from_secs(5), 4.0),
    (
        MatchState::InRound,
        Duration::from_secs(4),
        ROUND_TIMEOUT_WIRE,
    ),
];

/// The cups a fight moves: none at all when a developer's device-locked alt
/// (" (TST)") is in it, for EITHER side (owner, 2026-11-24). The single gate
/// both the card preview and the persisted payout go through.
pub(crate) fn no_cups_in_test_fight(test_fight: bool, delta: i64) -> i64 {
    if test_fight { 0 } else { delta }
}

/// Whether a finished match's cups and W/L must be thrown away.
///
/// Owner policy, 2026-09-20: a bug in a human-vs-AI match nulls the result. We
/// cannot enumerate "bugs", so this keys on the one thing no functioning match
/// can look like — the player sent us NOTHING for the entire match, so they
/// never saw it. The opponent being ours is what makes voiding free: there is
/// no second player to treat unfairly.
///
/// Deliberately not applied to human-vs-human. There, voiding one side's loss
/// would have to void the other side's win, and a silent client would become a
/// way to refuse a defeat.
fn void_ai_match_result(player_sent_anything: bool, opponent_is_bot: bool) -> bool {
    opponent_is_bot && !player_sent_anything
}

pub struct MatchInstance {
    combat: MatchCombat,
    ranking: MatchRankingContext,
    /// Whether each slot has EVER sent us a c2s message in this match.
    ///
    /// Recorded at the one inbound seam, for the same reason the trace is:
    /// `on_c2s` is the only way client bytes enter the engine, so a flag set
    /// there cannot be missed by a path that forgets to update it.
    ///
    /// A player who never sent a single byte during a LIVE round did not play
    /// the match. See `void_for_a_player_who_never_arrived`.
    ///
    /// Live rounds only (#303): every client sends a few frames on its own while
    /// it connects and sets up (op55 spawning, ready), so "any byte all match"
    /// was true of everyone and the void had not fired once since it shipped.
    /// Ivan's client froze on the setup screen twice on 2026-10-01; the bot
    /// beat a player who never saw the round and he kept both losses.
    saw_in_round_c2s: [bool; 2],
    /// Whether each slot's client reported its own HideHelmet (op20/op61) this match.
    /// Only a reported value is remembered on the character for the next match's
    /// round-1 profile (tracker #568); a seeded one is not echoed back.
    hide_helmet_reported: [bool; 2],
    /// Whether the round-start Avatar + op54 PROFILE burst has gone out. A HideHelmet
    /// learned before it (op20 on connect) just rides that burst; one learned after it
    /// needs a profile re-broadcast.
    round_start_actors_sent: bool,
    /// s2c ENet reliable sequence (used by the raw-socket dev path framing).
    s2c_seq: u16,
    last_heartbeat: Instant,
    /// **DEBUG (`ARENA_DEBUG_HOLD`).** When set, the FSM still drives the FULL
    /// round-start burst (Connecting→Spawning→BackendMatchCreated, byte-identical
    /// to normal) but then HOLDS at `BackendMatchCreated` during the bounded debug
    /// window — it does not transition to `StateTimeout`, so no combat phase is
    /// entered and no bot swings. Lets us hand-inject s2c frames into a
    /// solo-connected match and watch the client. OFF
    /// (false) in all normal operation + tests → existing behavior is unchanged.
    debug_hold: bool,
    /// Production holds expire even while a match is already parked. `None` is
    /// reserved for the test-only forced hold set by `set_debug_hold(true)`.
    debug_hold_expires_at: Option<Instant>,
    /// Cursor into [`MATCH_STATE_ROUND0_PROGRESSION`] while the FSM is in the
    /// `BackendMatchCreated` phase: the index of the NEXT round-0 MatchState to emit
    /// (`6→7→11→12→13`). Starts at 0 (OpponentFoundFeedback) when `BackendMatchCreated`
    /// is entered; once it reaches the end (InRound has been broadcast) the FSM enters
    /// `StateTimeout` (the live combat round). Reset implicitly per match (one
    /// `MatchInstance` per match).
    setup_step: usize,
    /// A c2s `SkipCurrentState`(57) — the client's **"Ready"** press — has been
    /// received and not yet consumed. Set by [`Self::on_c2s_resolved`], consumed by
    /// the next `on_tick` in whichever hold-driven MatchState walk is running: the
    /// pending state is emitted immediately instead of waiting out its `hold_before`.
    ///
    /// Only the two LOADOUT-CHOICE walks honour it — the round-0 setup walk
    /// ([`MATCH_STATE_ROUND0_PROGRESSION`]) and the between-rounds walk
    /// ([`MATCH_STATE_INTERROUND_PROGRESSION`]). The match-end walk deliberately does
    /// NOT: the victory card is on a timer and nothing in the captures shows a player
    /// skipping it.
    ///
    /// Before this existed, op57 was dropped on the floor — the only mention of
    /// `SkipCurrentState` anywhere in the tree was a doc-comment listing it as a
    /// non-combat GameMessageId. Report #24's author pressed Ready during the
    /// between-rounds window (session 835, gmid 57 at 17:19:32) and the server did
    /// nothing with it.
    /// The slots that have pressed it, NOT a single flag.
    ///
    /// It was a bool, so ONE player's Ready ended the break for both. Report
    /// #113: "For the break to end and the fight to continue, either the limit is
    /// reached or BOTH players have hit the button signifying they are ready to
    /// proceed." His match bears that out — slot 0 pressed Ready, slot 1 never
    /// did, and the walk advanced anyway, which is why the break "ended very
    /// quickly" for the player who was still choosing.
    ///
    /// A solo/bot match has one human peer, so one press still skips immediately
    /// and report #24's fix is untouched.
    skip_state_requested: std::collections::BTreeSet<usize>,
    /// Round whose between-round profile relays are recorded in
    /// `interround_profiles_sent`. The client normally sends op36 for both fighters,
    /// and the SynchronizingLoadout step also has to cover a missing op36. Without
    /// de-duplication those two paths sent the same large op54 twice while the client
    /// was rebuilding the opponent actor, which can leave that actor stale in round 2.
    interround_profile_round: Option<u8>,
    /// One bit per fighter: its current server-authoritative profile has already been
    /// relayed to the opponent during this between-round walk.
    interround_profiles_sent: Vec<bool>,
    /// A loadout a HUMAN fighter saved on the between-rounds `ChooseLoadout` screen,
    /// rebuilt from its character row by the `POST /loadouts/current` handler and
    /// waiting to be adopted at the next between-rounds beat (report #232). See
    /// [`Self::stage_between_rounds_loadout`].
    staged_loadouts: Vec<Option<Loadout>>,
    /// [`crate::arena::arena_fight_gift::weapon_on_result_card`], held per match so
    /// tests can exercise both delivery paths.
    weapon_on_result_card: bool,
    /// The clock the December Sigil-per-fight window is read against (tracker
    /// #499). `None` — production — is the match-end wall clock. Held per match
    /// so a test pins it; a test build starts outside the window, so no card
    /// assertion depends on the day the suite runs.
    fight_sigil_clock: Option<i64>,
    /// Wall clock (unix seconds) at which this match was PAIRED — what an arena
    /// event's window is read against (tracker #526: a fight counts when it
    /// begins inside the window). 0 in a test build, outside every window.
    paired_at_secs: i64,
    /// The slot that ended the match by conceding — the exit button or an ENet
    /// departure — if one did. That side abandoned the fight: it keeps the
    /// recorded loss but is paid no arena Gems and the fight does not count
    /// toward the per-account weapon gift (owner-approved #390/#391).
    conceded_slot: Option<usize>,
    /// The slot whose ENet departure ended the match, if one did. Retail treats a
    /// departure as its own ending, not a concession (C6-CONCEDE-CORPUS): no op48, no
    /// PostRound(14), a Match player count of one from BackendMatchEnd on, and an op49
    /// with `MatchConceded` false, an empty `LoserPlayerId` and `DisconnectReason`
    /// `OtherPlayerTimedOut` (24).
    departed_slot: Option<usize>,
    /// The match-end walk was entered without a PostRound(14) result (a departure, or
    /// a concession between rounds): retail then goes straight to BackendMatchEnd(17),
    /// with no 3 s PostRound hold and no op79 StateTimeout beside it (s127 964550,
    /// s517 3616825, s464 3216176, s605 4304061).
    matchend_without_post_round: bool,
    /// A player left before the backend match existed ([`Self::abort_setup`]): retail
    /// ends such a match with no card at all, and this engine sends nothing more.
    setup_aborted: bool,
    /// Per fighter slot: that player opted out of seeing Guffaw (tracker #678,
    /// [`crate::arena::hide_guffaw`]). Set by the registry right after allocation;
    /// a bot slot stays `false` and has no client to send to anyway.
    hides_guffaw: Vec<bool>,
    /// [`crate::global_shop::DISABLE_GUFFAW_EMOTE_638`], held per match so a test
    /// can throw the kill switch.
    guffaw_kill_switch: bool,
    /// Ping fairplay ([`super::input_delay`]): holds the faster human's inbound
    /// frames so both players get the same reaction window. Switched per match by
    /// the registry from the admin setting ([`crate::arena::ping_fairplay`]).
    fairplay: super::input_delay::InputDelay,
    /// This round's fairplay decision, kept for its telemetry row
    /// ([`crate::arena::fairplay_stats`]); taken when the round is decided.
    fairplay_round: Option<crate::arena::fairplay_stats::RoundStart>,
    /// Decided rounds (`combat.round_winners`) already turned into telemetry rows.
    fairplay_rows_sent: usize,
    /// Every telemetry row this match produced (tests read it; the live path only
    /// queues them).
    #[cfg(test)]
    fairplay_rows: Vec<crate::arena::fairplay_stats::FairplayRoundRow>,
    /// The latest instant the engine has been driven at (c2s or tick). A held frame
    /// is applied at `max(its due time, this)`, so engine time never runs backwards
    /// when the other player's frame was handled in between.
    engine_clock: Instant,
}

impl MatchInstance {
    /// Create a match instance with `capacity` fighters, each built from the
    /// matching entry of `loadouts` (missing entries default — bot / un-imported).
    /// `expected_peers` is how many real ENet peers must connect before the round
    /// starts (== capacity for PvP; 1 for a solo-vs-bot match, whose 2nd fighter is
    /// a server-driven bot with no peer).
    pub fn new(
        capacity: usize,
        expected_peers: usize,
        loadouts: Vec<Loadout>,
        now: Instant,
    ) -> Self {
        Self::new_with_ranking_context(
            capacity,
            expected_peers,
            loadouts,
            now,
            MatchRankingContext::default(),
        )
    }

    pub fn new_with_ranking_context(
        capacity: usize,
        expected_peers: usize,
        loadouts: Vec<Loadout>,
        now: Instant,
        ranking: MatchRankingContext,
    ) -> Self {
        let mut combat = MatchCombat::new(capacity, expected_peers, now);
        for slot in 0..capacity {
            let net_object_id = combat.alloc_net_object_id();
            let player_net_object_id = combat.alloc_net_object_id();
            let ability_net_object_id = combat.alloc_net_object_id();
            // Use the provided loadout if it carries a weapon; else a starter
            // loadout so the damage model produces a real, progressing fight.
            let loadout = loadouts
                .get(slot)
                .cloned()
                .filter(|l| !l.weapon.base_by_type.is_empty())
                .unwrap_or_else(super::loadout::starter);
            let mut fighter = Fighter::new(slot, net_object_id, loadout, now);
            fighter.player_net_object_id = player_net_object_id;
            fighter.ability_net_object_id = ability_net_object_id;
            combat.fighters.push(fighter);
        }
        // The single type-54 Match net-object id (its replicated propId5 = MatchState
        // drives player binding). Allocated after the fighters so the per-fighter id
        // range is unchanged.
        combat.match_net_object_id = combat.alloc_net_object_id();
        let debug_hold_window = super::debug_hold_window();
        MatchInstance {
            saw_in_round_c2s: [false; 2],
            hide_helmet_reported: [false; 2],
            round_start_actors_sent: false,
            combat,
            ranking,
            s2c_seq: 0,
            last_heartbeat: now,
            // Read the DEBUG-HOLD flag once at construction. Off (false) when the
            // env var is unset — i.e. in every test and all normal operation.
            debug_hold: debug_hold_window.is_some(),
            debug_hold_expires_at: debug_hold_window.map(|window| now + window),
            setup_step: 0,
            skip_state_requested: std::collections::BTreeSet::new(),
            interround_profile_round: None,
            interround_profiles_sent: vec![false; capacity],
            staged_loadouts: vec![None; capacity],
            weapon_on_result_card: crate::arena::arena_fight_gift::weapon_on_result_card(),
            fight_sigil_clock: cfg!(test).then_some(0),
            paired_at_secs: if cfg!(test) {
                0
            } else {
                crate::arena::arena_fight_gift::unix_now()
            },
            conceded_slot: None,
            departed_slot: None,
            matchend_without_post_round: false,
            setup_aborted: false,
            hides_guffaw: vec![false; capacity],
            guffaw_kill_switch: crate::global_shop::DISABLE_GUFFAW_EMOTE_638,
            fairplay: super::input_delay::InputDelay::new(capacity),
            fairplay_round: None,
            fairplay_rows_sent: 0,
            #[cfg(test)]
            fairplay_rows: Vec::new(),
            engine_clock: now,
        }
    }

    /// Switch ping fairplay for this match (the admin setting, read at allocation).
    /// Takes effect from the next round start.
    pub fn set_fairplay_enabled(&mut self, enabled: bool) {
        self.fairplay.set_enabled(enabled);
    }

    pub fn fairplay_enabled(&self) -> bool {
        self.fairplay.enabled()
    }

    /// Switch AI-follows-fairplay for this match (the admin setting, read at
    /// allocation). Does nothing while fairplay itself is off.
    pub fn set_fairplay_ai_enabled(&mut self, enabled: bool) {
        self.fairplay.set_ai_enabled(enabled);
    }

    /// This match's fairplay parameters (the setting, read at allocation).
    pub fn set_fairplay_tuning(&mut self, tuning: super::input_delay::FairplayTuning) {
        self.fairplay.set_tuning(tuning);
    }

    pub fn fairplay_tuning(&self) -> super::input_delay::FairplayTuning {
        self.fairplay.tuning()
    }

    pub fn fairplay_ai_enabled(&self) -> bool {
        self.fairplay.ai_enabled()
    }

    /// This round's AI perception lag under AI-follows-fairplay (`None` = legacy
    /// bot compensation).
    pub fn bot_fairplay_lag(&self) -> Option<Duration> {
        self.combat.bot_fairplay_lag
    }

    /// This round's fairplay hold for `slot` (zero unless it is the faster human).
    pub fn fairplay_delay(&self, slot: usize) -> Duration {
        self.fairplay.delay_for(slot)
    }

    /// Round start: recompute the fairplay delays from the smoothed RTTs, once, and
    /// log the decision. Never changes inside a round.
    fn start_fairplay_round(&mut self) {
        let human_vs_human = self.combat.expected_peers() >= 2
            && self.combat.expected_peers() == self.combat.fighters.len();
        let rtts: Vec<Duration> = (0..self.combat.fighters.len())
            .map(|slot| self.combat.slot_rtt(slot))
            .collect();
        let humans = self.combat.expected_peers().min(rtts.len());
        let is_bot_match = humans >= 1 && humans < rtts.len();
        let decision = if is_bot_match {
            let human_rtt = rtts[..humans].iter().copied().max().unwrap_or_default();
            self.fairplay.start_bot_round(human_rtt)
        } else {
            self.fairplay.start_round(&rtts, human_vs_human)
        };
        self.combat.bot_fairplay_lag = match decision {
            super::input_delay::RoundDecision::AiFollows(lag) => Some(lag),
            _ => None,
        };
        // Telemetry: remember the decision; the row is written once the round is
        // decided ([`Self::emit_fairplay_rows`]).
        {
            use crate::arena::fairplay_stats::{RoundKind, RoundStart};
            let kind = if is_bot_match {
                Some(RoundKind::Ai)
            } else if human_vs_human {
                Some(RoundKind::H2h)
            } else {
                None
            };
            self.fairplay_round = kind.map(|kind| RoundStart {
                kind,
                fairplay_on: self.fairplay.enabled(),
                ai_fairplay_on: self.fairplay.ai_enabled(),
                cap: self.fairplay.cap(),
                rtts: rtts.clone(),
                humans,
                delays: match &decision {
                    super::input_delay::RoundDecision::Delays(d) => d.clone(),
                    _ => Vec::new(),
                },
                ai_lag: self.combat.bot_fairplay_lag,
            });
            self.combat.round_tally = [[0; 2]; 2];
        }
        for f in self.combat.fighters.iter_mut() {
            f.bot_ai.seen.clear();
        }
        let rtts = if is_bot_match {
            rtts[..humans].to_vec()
        } else {
            rtts
        };
        if let Some(line) = super::input_delay::round_log_line(
            &self.combat.game_session_id,
            self.combat.round.saturating_add(1),
            &rtts,
            &decision,
        ) {
            info!("{line}");
        }
    }

    /// Record whether the player in `slot` opted out of seeing Guffaw (#678).
    pub fn set_slot_hides_guffaw(&mut self, slot: usize, hide: bool) {
        if let Some(v) = self.hides_guffaw.get_mut(slot) {
            *v = hide;
        }
    }

    #[cfg(test)]
    pub fn slot_hides_guffaw(&self, slot: usize) -> bool {
        self.hides_guffaw.get(slot).copied().unwrap_or(false)
    }

    /// The HUMAN fighter slot playing `character_uuid`, if any. Bot slots are skipped:
    /// a bot is a copy of somebody's character, and that owner saving a loadout
    /// elsewhere must never rewrite a copy fighting in another match.
    pub fn human_slot_of(&self, character_uuid: &str) -> Option<usize> {
        self.combat
            .fighters
            .iter()
            .take(self.combat.expected_peers)
            .position(|f| {
                f.loadout
                    .character_uuid
                    .eq_ignore_ascii_case(character_uuid)
            })
    }

    /// Hold a loadout for the human playing `character_uuid` (report #232).
    ///
    /// Between rounds the client shows `ChooseLoadout`; picking another loadout there
    /// saves it with `POST /loadouts/current`, then the client sends op36
    /// PlayerLoadoutReady. The server used to keep fighting with the match-start
    /// loadout, so every ability the new loadout added was cast at rank 1 ("not in the
    /// equipped loadout" fallback in `resolve_ability_cast`): a rank-4 Ice Spike landed
    /// for 120 on a 3,000-HP opponent — "no damage".
    ///
    /// Nothing changes here. The loadout is adopted only at a between-rounds beat
    /// ([`Self::adopt_staged_loadouts`]), so gear can never be swapped mid-round.
    pub fn stage_between_rounds_loadout(&mut self, character_uuid: &str, lo: Loadout) -> bool {
        let Some(slot) = self.human_slot_of(character_uuid) else {
            return false;
        };
        self.staged_loadouts[slot] = Some(lo);
        true
    }

    /// Adopt every staged loadout, but only while the between-rounds walk runs.
    /// A fighter whose profile was already relayed during this walk has it relayed
    /// again, so the opponent's client rebuilds the new gear.
    fn adopt_staged_loadouts(&mut self, out: &mut Vec<(usize, Vec<u8>)>) {
        if !matches!(self.combat.phase, FlowState::NextState) {
            return;
        }
        for slot in 0..self.staged_loadouts.len() {
            let Some(lo) = self.staged_loadouts[slot].take() else {
                continue;
            };
            let Some(f) = self.combat.fighters.get_mut(slot) else {
                continue;
            };
            f.adopt_between_rounds_loadout(lo);
            info!(
                "combat: slot {slot} adopted its between-rounds loadout for round {} — abilities [{}]",
                self.combat.round.saturating_add(1),
                f.loadout
                    .abilities
                    .iter()
                    .map(|a| format!(
                        "{}@{}",
                        super::gamedata::ability(&a.instance_uuid)
                            .map(|x| x.editor_name)
                            .unwrap_or("?"),
                        a.level
                    ))
                    .collect::<Vec<_>>()
                    .join(", "),
            );
            self.prepare_interround_profile_relay();
            if self
                .interround_profiles_sent
                .get(slot)
                .copied()
                .unwrap_or(false)
            {
                self.broadcast_profile_of(out, slot);
            }
        }
    }

    /// Set the match's `gameSessionId` (the Match net-object propId9). Called by the
    /// registry right after allocation. Defaults to empty (the binding gate is the
    /// MatchState at propId5, not the session id).
    pub fn set_game_session_id(&mut self, game_session_id: impl Into<String>) {
        self.combat.game_session_id = game_session_id.into();
    }

    pub fn set_slot_rtt(&mut self, slot: usize, rtt: Duration) {
        self.combat.set_slot_rtt(slot, rtt);
    }

    pub fn next_seq(&mut self) -> u16 {
        let s = self.s2c_seq;
        self.s2c_seq = self.s2c_seq.wrapping_add(1);
        s
    }

    pub fn state_name(&self) -> &'static str {
        self.combat.phase_name()
    }

    pub fn match_state_code(&self) -> u8 {
        self.combat.match_state as u8
    }

    pub fn setup_step(&self) -> usize {
        self.setup_step
    }

    /// State repair for a replacement ENet peer generation. Reliable commands queued
    /// on the old generation cannot be retransmitted on the new PeerID, while the
    /// Unity-side replicated objects remain alive. Re-assert the current Match object
    /// property and current flow trigger so a client that missed InRound(13) cannot
    /// remain forever on the setup camera while the server is already live.
    pub fn replay_current_state(&self, viewer: usize) -> Vec<Vec<u8>> {
        if viewer >= self.combat.fighters.len() || self.combat.match_state == MatchState::Idle {
            return Vec::new();
        }
        let mut out = vec![messages::update_match(
            self.combat.match_net_object_id,
            self.combat.fighters.len() as u8,
            self.combat.match_state,
            self.combat.match_state_timeout_secs,
            self.combat.round,
            &self.combat.game_session_id,
        )];
        if let Some(flow) = messages::flow_state(self.combat.flow_controller_id, self.combat.phase)
        {
            out.push(flow);
        }
        out
    }

    /// True once the match has run its full course — the post-match MatchState walk
    /// reached the terminal `DisconnectingPlayersAfterMatch`(19) and the FSM finished.
    /// The registry uses this to actively ENet-disconnect the player(s) at match-end
    /// (the literal meaning of state 19), so the client leaves the result screen and
    /// returns to the arena lobby instead of holding the connection open.
    pub fn is_finished(&self) -> bool {
        matches!(self.combat.phase, FlowState::Finished)
    }

    /// True once the match has a winner. The deciding blow sets it, and from then on
    /// nothing in this match can need the player's matchmaking ticket again, even though
    /// the post-match MatchState walk keeps the match registered for ~12 s more.
    pub fn is_decided(&self) -> bool {
        self.combat.winner.is_some() || self.is_finished()
    }

    #[cfg(test)]
    pub(crate) fn decide_for_test(&mut self, winner: usize) {
        self.combat.winner = Some(winner);
    }

    /// Test seam: jump straight to `Finished`, as a completed post-match walk ends.
    #[cfg(test)]
    pub(crate) fn finish_for_test(&mut self) {
        self.combat.phase = FlowState::Finished;
    }

    /// True while the FSM is still waiting for its peers (`Connecting`) — i.e. the
    /// round-start identity burst has NOT been emitted yet.
    ///
    /// The registry uses this to hold the burst back until every peer's fighter slot
    /// is *authoritatively* known. The burst is per-viewer by construction
    /// (`broadcast_spawns` / `broadcast_round_start_actors` both branch on
    /// `actor.slot == viewer`), so its content is only ever as correct as the
    /// slot→peer addressing applied one layer up; emitting it while a peer is still
    /// bound by FIFO admission order is what swaps the two players' identities.
    /// See `MatchRegistry::tick_matches`.
    /// The character uuids of every fighter in this match, bots included.
    ///
    /// Used by bot selection to avoid handing out a character somebody is
    /// playing right now — see `MatchRegistry::characters_in_live_matches`.
    pub fn fighter_character_uuids(&self) -> Vec<String> {
        self.combat
            .fighters
            .iter()
            .map(|f| f.loadout.character_uuid.clone())
            .filter(|u| !u.is_empty())
            .collect()
    }

    pub fn is_connecting(&self) -> bool {
        matches!(self.combat.phase, FlowState::Connecting)
    }

    /// The character display name of the fighter in `slot`, if any (empty for a
    /// starter/bot loadout). Used by the DEBUG peer listing to label a target.
    pub fn fighter_display_name(&self, slot: usize) -> &str {
        self.combat
            .fighters
            .get(slot)
            .map(|f| f.loadout.display_name.as_str())
            .unwrap_or("")
    }

    /// The character uuid of the fighter in `slot` (empty for a starter loadout).
    /// Used to name the player in the post-match inbound diagnostics (#871).
    pub fn fighter_character_uuid(&self, slot: usize) -> &str {
        self.combat
            .fighters
            .get(slot)
            .map(|f| f.loadout.character_uuid.as_str())
            .unwrap_or("")
    }

    /// Drive the engine on a decrypted inbound c2s `user_data` (`marker ‖
    /// MessageType ‖ body`) from player `sender`.
    ///
    /// Appends the actor-state animation stream: any transition the resolution queued
    /// on a fighter is turned into its `PlayerStateChange`-family frame here, for both
    /// viewers. Draining at this ONE seam — rather than at each of the dozen sites that
    /// change an actor state — is what makes it impossible to add a state change that
    /// silently fails to animate. [`resolve::drain_state_changes`]
    pub fn on_c2s(
        &mut self,
        sender: usize,
        user_data: &[u8],
        now: Instant,
    ) -> Vec<(usize, Vec<u8>)> {
        // Both directions at the one seam — see `trace`. Off unless
        // ARENA_TRACE_DIR is set, and it can never fail a match.
        super::trace::record(&self.combat.game_session_id, "c2s", sender, user_data);
        if self.combat.phase == FlowState::StateTimeout {
            if let Some(seen) = self.saw_in_round_c2s.get_mut(sender) {
                *seen = true;
            }
        }
        // Ping fairplay: the faster human's frame waits `Δ` and is applied by a later
        // `on_tick` at its own arrival + Δ (`input_delay`). The clock-sync is exempt.
        if self.setup_aborted {
            return Vec::new();
        }
        if self.fairplay.should_hold(sender, user_data) {
            self.fairplay.hold(sender, now, user_data.to_vec());
            return Vec::new();
        }
        self.apply_c2s(sender, user_data, now)
    }

    /// Apply one inbound frame to the engine — directly from [`Self::on_c2s`], or
    /// when the fairplay hold releases it.
    fn apply_c2s(
        &mut self,
        sender: usize,
        user_data: &[u8],
        now: Instant,
    ) -> Vec<(usize, Vec<u8>)> {
        self.engine_clock = self.engine_clock.max(now);
        let mut out = self.on_c2s_resolved(sender, user_data, now);
        out.extend(resolve::drain_state_changes(&mut self.combat, now));
        super::trace::record_outbound(&self.combat.game_session_id, &out);
        out
    }

    /// The body of [`Self::on_c2s`], minus the actor-state drain. Split out only so the
    /// drain cannot be skipped by one of this function's several early returns.
    fn on_c2s_resolved(
        &mut self,
        sender: usize,
        user_data: &[u8],
        now: Instant,
    ) -> Vec<(usize, Vec<u8>)> {
        let mut out = Vec::new();
        debug!(
            "combat c2s: slot {sender} carrier 0x{:02x} ({} bytes) in phase {}",
            user_data.get(1).copied().unwrap_or(0),
            user_data.len(),
            self.combat.phase_name(),
        );

        // op58 CLOCK-SYNC — answered in ANY phase (the client sends this c2s on
        // connect and BLOCKS at MatchState `AwaitingClientBackendSynchronization`
        // until we reply, BEFORE it uploads its loadout — so it lands during
        // Connecting/Spawning/BackendMatchCreated, all phases `resolve` drops). Reply
        // to the SENDER ONLY: first Long = the server clock ticks (same .NET-ticks
        // source `broadcast_clock` uses), second Long = the client's token echoed
        // verbatim. The client's c2s op58 is two Longs `[clock0=0 @propId0, token
        // @propId1]`; echoing propId1 unblocks it. [capture-proven from s506:
        // client token EE3FEB9B2DCCDE08 → reply must echo EE3FEB9B2DCCDE08.]
        if user_data.get(1) == Some(&CARRIER_CLOCK) {
            // propId1 is the token (a `Long`); echo it verbatim. Fall back to 0 on a
            // malformed body so we still reply (never panic, never hang the client).
            let parsed = arena_proto::parse_netdata(&user_data[2..]);
            let token = match parsed.props.get(&1) {
                Some(NetDataValue::Long(v)) => *v,
                Some(other) => other.as_i64().unwrap_or(0),
                None => 0,
            };
            let server_clock = Self::clock_ticks();
            let reply = messages::clock(server_clock, token);
            // DIAGNOSTIC (op58 gate, candidate 1): the EXACT inbound op58 bytes, each
            // parsed NetData Long (propId→value), the reply we emit, and the channel
            // the enet host will route it on (small → 0). Diffed against retail s506
            // (server prop0 = own clock-ticks, prop1 = echoed token).
            info!(
                "ARENA-DIAG op58 c2s slot {sender}: raw={} | parsed props={} | reply={} | reply channel={}",
                hex_lower(user_data),
                fmt_netdata_longs(&parsed),
                hex_lower(&reply),
                if reply.len() > 1000 { 4 } else { 0 },
            );
            out.push((sender, reply));
            return out;
        }

        // op20 PlayerInfo (c2s) — the identity frame each client sends on connect.
        // Its propId 20 is the player's HideHelmet toggle, and it is the only copy of
        // that flag that arrives BEFORE the round-start op54 profile: op61 below is
        // sent only between rounds. Reading op61 alone is report #508 — helmet-hiders
        // wore their helmet in round 1 and lost it in round 2. Record it; if the
        // profile has already gone out (a reconnect re-sends op20), refresh it.
        // #568: the client sends op20 from `PvpControl`, i.e. only once the server
        // has spawned its Control net object — which this server does not (#35), so
        // in prod op20 never arrives; round 1 relies on the value remembered on the
        // character from the last match's op61 (`ServerState::arena_hide_helmet`).
        if let Some(hide) = messages::player_info_hide_helmet(user_data) {
            self.log_hide_helmet_report(sender, "op20", hide);
            if self.set_hide_helmet(sender, hide) && self.round_start_actors_sent {
                self.broadcast_profile_of(&mut out, sender);
            }
            // Fall through: op20 is otherwise a handshake frame (psid binding happens
            // in the registry before it reaches us).
        } else if messages::is_player_info(user_data) {
            // #568: an op20 we could not read a HideHelmet Bool from. Log its shape so
            // a layout we don't understand is visible instead of silently ignored.
            let parsed = user_data
                .get(2..)
                .map(arena_proto::parse_netdata)
                .map(|nd| {
                    nd.props
                        .iter()
                        .map(|(k, v)| format!("{k}:{}", netdata_kind(v)))
                        .collect::<Vec<_>>()
                        .join(",")
                })
                .unwrap_or_default();
            info!(
                "arena timing: gsid={} slot={sender} op20 PlayerInfo without a Bool p20 \
                 (carrier 0x{:02x}, {} B, props [{parsed}])",
                self.combat.game_session_id,
                user_data.get(1).copied().unwrap_or(0),
                user_data.len(),
            );
        }

        // op61 LoadoutClientBackendSynchronized (c2s) — the client reports its OWN
        // loadout-backend sync (+ a HideHelmet cosmetic flag) at a round transition.
        // Capture-proven CLIENT→SERVER only (s506 #3523229 + every retail match); the
        // server NEVER sends op61 and does NOT need to reply — the client self-advances
        // its PvpState/MatchState once it has the profile + spawns and emits op54
        // PlayerLoadoutReady. We simply ACK it into the void (no s2c) so it is never
        // mis-resolved as a combat swing. [docs/arena-journey-log.md §7]
        if messages::is_loadout_backend_synchronized(user_data) {
            // The flag it carries is NOT inert: it is the player's own hide-helmet
            // avatar toggle, and the opponent's client only learns it from the op54
            // profile we build. Record it, and if it changed after that profile was
            // already broadcast, re-broadcast so the opponent's avatar matches.
            let reported = messages::loadout_backend_hide_helmet(user_data);
            if let Some(hide) = reported {
                self.log_hide_helmet_report(sender, "op61", hide);
            }
            let profile_changed = reported.is_some_and(|hide| self.set_hide_helmet(sender, hide));
            if profile_changed {
                debug!(
                    "combat c2s: slot {sender} op61 HideHelmet changed — re-broadcasting profile"
                );
                self.broadcast_profile_of(&mut out, sender);
                if matches!(self.combat.phase, FlowState::NextState) {
                    self.mark_interround_profile_sent(sender);
                }
            }
            debug!(
                "combat c2s: slot {sender} op61 LoadoutClientBackendSynchronized — handshake, no reply"
            );
            return out;
        }

        // op57 SkipCurrentState (c2s) — the "READY" press. The client is done with the
        // state it is parked in (the loadout screen, the opponent showcase) and wants the
        // match to move on rather than sit out the remaining hold.
        //
        // This used to be dropped silently. Nothing in the tree handled GameMessageId 57;
        // it was only ever *listed* as non-combat, so it fell through to `resolve`, got
        // classified as handshake, and returned nothing. With the between-rounds
        // `ChooseLoadout` dwell now a real 22 s (retail 20 s, #885; see
        // [`MATCH_STATE_INTERROUND_PROGRESSION`]) that silence is the difference between a
        // responsive round transition and half a minute of staring at a screen you have
        // already finished with.
        //
        // `RoundEnd` is in that set because the MATCH-END walk runs under it
        // (`MATCH_STATE_MATCHEND_PROGRESSION`: BackendMatchEnd → Victory → PostMatch →
        // Disconnecting, each with its own hold). It is as hold-driven as the others,
        // so a Ready press on the victory screen has something to skip — and retail
        // accepted it there: prod session 504 carries EIGHT op57s after its op49
        // MatchEndMatchMsg, i.e. on the results screen itself. Until this, those were
        // logged as "ignored (no hold-driven walk running)" and tapping through the
        // ending did nothing but wait out sixteen seconds of timers.
        //
        // Latch it; the next `on_tick` emits the pending MatchState immediately. Latching
        // rather than acting here keeps ONE emit path per state (the walk branches in
        // `on_tick`), so a skipped state is byte-identical to a timed-out one — the client
        // cannot tell which fired it, and no state can be emitted twice.
        if messages::is_skip_current_state(user_data) {
            if matches!(
                self.combat.phase,
                FlowState::BackendMatchCreated | FlowState::NextState | FlowState::RoundEnd
            ) {
                info!(
                    "combat c2s: slot {sender} op57 SkipCurrentState (Ready) in {} — advancing the pending MatchState on the next tick",
                    self.combat.phase_name(),
                );
                self.skip_state_requested.insert(sender);
            } else {
                debug!(
                    "combat c2s: slot {sender} op57 SkipCurrentState ignored in {} (no hold-driven walk running)",
                    self.combat.phase_name(),
                );
            }
            return out;
        }

        // op36 PlayerLoadoutReady (c2s) — the client reports that its loadout selection is
        // committed. During the BETWEEN-ROUNDS walk this is the frame that follows a
        // loadout change on the `ChooseLoadout` screen, and it used to be dropped: the
        // opponent's client was never re-sent the op54 PROFILE, so it kept rendering (and
        // the local HUD kept describing) the gear from round 1. The round-start profile
        // relay ran from exactly one place — the `Spawning` branch — so nothing could
        // refresh it mid-match.
        //
        // Re-broadcast the sender's profile to its opponent so the opponent actor is
        // rebuilt for the new round. **This propagates whatever loadout the SERVER holds**;
        // it does not adopt gear the client declares. The server-authoritative re-read
        // of the character row happens in the `POST /loadouts/current` handler, which
        // stages the rebuilt loadout; it is adopted here first, so the relay carries
        // the new gear (report #232, [`Self::stage_between_rounds_loadout`]).
        if messages::is_player_loadout_ready(user_data)
            && matches!(self.combat.phase, FlowState::NextState)
        {
            self.adopt_staged_loadouts(&mut out);
            let sent = self.broadcast_interround_profile_once(&mut out, sender);
            info!(
                "combat c2s: slot {sender} op36 PlayerLoadoutReady between rounds → {sent} op54 PROFILE re-broadcast(s)",
            );
            return out;
        }

        // op72 PlayEmote (c2s) — the client played an emote. The server is AUTHORITATIVE
        // over actor state, so it broadcasts op73 PlayerEmoteStateChange on the emoting
        // actor's Avatar net-object to BOTH players: the OPPONENT (so it displays on the
        // other screen — a client can't fabricate an opponent's emote) AND the EMOTER
        // itself (the emoter's Emote actor-state is applied only when the server echoes
        // it, exactly like `PerformExecuteAbility` is echoed to the caster — without the
        // echo the emoter presses the wheel and NOTHING happens: bug 2). Intercepted HERE
        // (not in `resolve`) because op72/73 are classified non-combat — `resolve` would
        // drop them. No damage, no phase change. Works in any live-ish phase.
        if messages::is_play_emote(user_data) {
            let emote_id = messages::play_emote_id(user_data).unwrap_or_default();
            // Tracker #638 kill switch: with it thrown, Guffaw reaches nobody, the
            // emoter included. Off since #678, which hands the choice to each viewer.
            if crate::global_shop::emote_is_disabled_when(self.guffaw_kill_switch, &emote_id) {
                info!(
                    "combat c2s: slot {sender} op72 PlayEmote (\"{emote_id}\") dropped: Guffaw is disabled (#638)"
                );
                return out;
            }
            // HauDrauf, #678 (2026-12-05): "aus ist dann ganz aus". A player with
            // Guffaw off does not see even their own: the client plays the
            // emoter's animation only from this echo, so withholding it is enough.
            if self.hides_guffaw.get(sender).copied().unwrap_or(false)
                && crate::global_shop::is_guffaw_emote(&emote_id)
            {
                info!(
                    "combat c2s: slot {sender} op72 PlayEmote (\"{emote_id}\") dropped: the emoter has Guffaw off (#678)"
                );
                return out;
            }
            if let Some(emoter) = self.combat.fighters.get(sender) {
                let relay = messages::play_emote_relay(emoter.net_object_id, &emote_id);
                // Echo to the emoter first (its own animation), then relay to the opponent.
                out.push((sender, relay.clone()));
                if let Some(opp) = self.combat.opponent_of(sender) {
                    // Tracker #678: a viewer who opted out of Guffaw is not sent the
                    // opponent's. #701 (HauDrauf approved): it works both ways, so a
                    // player who hides Guffaw cannot send it either. Together (#773):
                    // Guffaw reaches the opponent only when BOTH have it on. (An
                    // emoter with it off never gets here: dropped above, no echo.)
                    let sender_hides = self.hides_guffaw.get(sender).copied().unwrap_or(false);
                    let opp_hides = self.hides_guffaw.get(opp).copied().unwrap_or(false);
                    if (sender_hides || opp_hides) && crate::global_shop::is_guffaw_emote(&emote_id)
                    {
                        let who = if opp_hides { "opponent" } else { "emoter" };
                        info!(
                            "combat c2s: slot {sender} op72 PlayEmote (\"{emote_id}\") → echoed to emoter only: {who} hides Guffaw (#678/#701)"
                        );
                    } else {
                        info!(
                            "combat c2s: slot {sender} op72 PlayEmote (\"{emote_id}\") → op73 PlayerEmoteStateChange to emoter + opponent slot {opp}"
                        );
                        out.push((opp, relay));
                    }
                } else {
                    debug!(
                        "combat c2s: slot {sender} op72 PlayEmote (\"{emote_id}\") → echoed to emoter (no opponent — solo/bot)"
                    );
                }
            }
            return out;
        }

        // ConcedeMatch — see [`messages::is_concede_match`] for the wire forms and
        // why testing `user_data[1] == 28` alone never fired (report #153: the exit
        // button did nothing, in any phase, because a real client frame carries the
        // id inside carrier 0x36 rather than as a bare carrier byte).
        //
        // A voluntary exit must enter the SAME terminal walk as a death/disconnect.
        // Marking the match Finished here used to make the registry disconnect both
        // peers before the client received BackendMatchEnd → Victory → PostMatch →
        // DisconnectingPlayers; the exit dialog disappeared, but the player remained
        // stranded in the arena.
        if messages::is_concede_match(user_data)
            && !matches!(self.combat.phase, FlowState::RoundEnd | FlowState::Finished)
        {
            return self.finish_by_concession(sender, now, Ending::Concession);
        }

        // Everything else (swipe / ability / block / position) → resolution.
        let phase_before = self.combat.phase;
        out.extend(resolve::on_c2s_input(
            &mut self.combat,
            sender,
            user_data,
            now,
        ));
        // A killing blow flips StateTimeout→RoundEnd (final round → match-end walk) or
        // StateTimeout→NextState (non-final round → between-rounds walk) inside
        // `resolve::on_round_ending_death`. Either way, anchor the new walk's s506 timers
        // to NOW (the death) rather than to whenever StateTimeout was entered.
        if phase_before == FlowState::StateTimeout
            && matches!(
                self.combat.phase,
                FlowState::RoundEnd | FlowState::NextState
            )
        {
            self.combat.phase_entered = now;
        }
        out
    }

    /// A peer left mid-match (ENet disconnect, after the registry's grace). If a live
    /// match still has an opponent, award the match to them and drive the terminal
    /// victory walk — so the survivor gets the result card and a clean return to lobby
    /// instead of waiting out `MATCH_MAX_AGE` (10 min) in a frozen arena.
    ///
    /// Retail does not treat a departure as a concession (C6-CONCEDE-CORPUS, five
    /// captured matches: s127 964550, s394 2792679, s517 3616825 between rounds; s464
    /// 3216176, s605 4304061 in a round): **no op48 and no PostRound(14)**. In a round
    /// the round stops (op79 `RoundEnd` + the Match at InRound with timeout 0, s464
    /// 3216112); between rounds nothing is sent. Then BackendMatchEnd(17) → Victory(15)
    /// → PostMatch(16) → Disconnecting(19), and the op49 names the survivor as winner
    /// with `DisconnectReason` `OtherPlayerTimedOut` (24), which plays retail's
    /// `Pvp_VictoryScreen_Disconnected` card.
    ///
    /// Empty (no-op) when the match is already ending/finished — where a disconnect is
    /// the NORMAL teardown, not a rage-quit — or when the leaver had no opponent.
    pub fn concede_by_departure(
        &mut self,
        departed_slot: usize,
        now: Instant,
    ) -> Vec<(usize, Vec<u8>)> {
        self.finish_by_concession(departed_slot, now, Ending::Departure)
    }

    /// Has the backend match been created? Until then (`Connecting`, and the
    /// `Spawning` hold that shows the Match at WaitingForPlayers(3) /
    /// InitialPlayerSetup(4)) there is no match to win or lose: a player who leaves
    /// aborts the setup ([`Self::abort_setup`]) instead of conceding.
    pub fn backend_match_created(&self) -> bool {
        !matches!(self.combat.phase, FlowState::Connecting | FlowState::Spawning)
    }

    /// True once [`Self::abort_setup`] ended this match. The registry then reclaims it
    /// and disconnects the survivor with `DisconnectReason.NotEnoughPlayers`.
    pub fn is_setup_aborted(&self) -> bool {
        self.setup_aborted
    }

    /// A player left before the backend match was created. Retail sends no card,
    /// no op79 and no BackendMatchEnd/Victory/PostMatch: the Match goes straight to
    /// DisconnectingPlayersAfterMatch(19) with a player count of one, keeping what was
    /// left of the current state's timeout, and the ENet disconnect that follows
    /// carries `NotEnoughPlayers` (6). s385 2686091 → 2686140 → 2686177: InitialPlayerSetup
    /// (4, 30 s, count 2) → 19 five seconds later with timeout 24.63 and count 1 →
    /// DISCONNECT data 6. Nobody wins or is paid. A leave after BackendMatchCreation is
    /// a departure ([`Self::concede_by_departure`]): s593 4241309 left at
    /// OpponentFoundFeedback (6) and got the 17 → 15 → op49(24) walk.
    ///
    /// Returns `None` when the backend match already exists (the caller concedes
    /// instead). In `Connecting` no Match object has been spawned yet, so there is
    /// nothing to send; the abort still marks the match for the registry.
    pub fn abort_setup(&mut self, now: Instant) -> Option<Vec<(usize, Vec<u8>)>> {
        if self.backend_match_created() {
            return None;
        }
        let mut out = Vec::new();
        if self.setup_aborted {
            return Some(out);
        }
        self.setup_aborted = true;
        if self.combat.phase == FlowState::Spawning {
            // When the current Match state was entered: the Spawning hold opens on
            // WaitingForPlayers(3) and moves to InitialPlayerSetup(4) one stagger later.
            let state_entered = match self.combat.match_state {
                MatchState::InitialPlayerSetup => self.combat.phase_entered + MATCH_SETUP_STAGGER,
                _ => self.combat.phase_entered,
            };
            let left = (self.combat.match_state_timeout_secs
                - now.saturating_duration_since(state_entered).as_secs_f32())
            .max(0.0);
            let survivors = (self.combat.fighters.len() as u8).saturating_sub(1).max(1);
            let disconnecting = messages::update_match(
                self.combat.match_net_object_id,
                survivors,
                MatchState::DisconnectingPlayersAfterMatch,
                left,
                self.combat.round,
                &self.combat.game_session_id,
            );
            for viewer in 0..self.combat.fighters.len() {
                out.push((viewer, disconnecting.clone()));
            }
            self.combat.match_state = MatchState::DisconnectingPlayersAfterMatch;
            self.combat.match_state_timeout_secs = left;
        }
        info!(
            "combat: a player left before the backend match existed ({:?}) → setup aborted, \
             no card (retail: Match → DisconnectingPlayersAfterMatch, then NotEnoughPlayers)",
            self.combat.phase,
        );
        Some(out)
    }

    /// Fairplay telemetry: one row per newly decided round, queued for the
    /// database ([`crate::arena::fairplay_stats::record`] — non-blocking; a failed
    /// write only logs). `conceded` marks rounds awarded by a concession.
    fn emit_fairplay_rows(&mut self, conceded: bool) {
        while self.fairplay_rows_sent < self.combat.round_winners.len() {
            let idx = self.fairplay_rows_sent;
            self.fairplay_rows_sent += 1;
            let Some(start) = self.fairplay_round.take() else {
                continue;
            };
            let Some(row) = crate::arena::fairplay_stats::build_row(
                &self.combat.game_session_id,
                i16::try_from(idx + 1).unwrap_or(i16::MAX),
                &start,
                self.combat.round_winners[idx],
                conceded,
                self.combat.round_tally,
            ) else {
                continue;
            };
            #[cfg(test)]
            self.fairplay_rows.push(row.clone());
            crate::arena::fairplay_stats::record(row);
        }
    }

    /// The telemetry rows this match produced so far.
    #[cfg(test)]
    pub(crate) fn fairplay_rows(&self) -> &[crate::arena::fairplay_stats::FairplayRoundRow] {
        &self.fairplay_rows
    }

    /// Finish a match because `loser_slot` conceded or left, while keeping the match
    /// alive long enough to deliver the complete terminal state walk to every peer that
    /// is still connected. Used both by the explicit op28 exit button and by an ENet
    /// departure; see [`Ending`] for how retail tells the two apart on the wire.
    fn finish_by_concession(
        &mut self,
        loser_slot: usize,
        now: Instant,
        ending: Ending,
    ) -> Vec<(usize, Vec<u8>)> {
        // Already ending or over → this disconnect is the DisconnectingPlayers
        // teardown, not a forfeit. Never fire twice.
        if matches!(self.combat.phase, FlowState::RoundEnd | FlowState::Finished) {
            return Vec::new();
        }
        let Some(winner) = self.combat.opponent_of(loser_slot) else {
            return Vec::new(); // solo / bot — nobody to award the match to
        };
        // Either way the leaving side abandoned the fight: it keeps the loss and is
        // paid nothing (owner-approved #390/#391).
        self.conceded_slot = Some(loser_slot);

        // A concession inside a round-ending death's ~216 ms window: that round was
        // decided first, so its burst (op29, RoundEnd, Idle, PostRound, its op48) goes
        // out in full, ahead of the concession's own result.
        let pending_death_burst = if self.combat.round_end_pending.is_some() {
            resolve::flush_round_end_now(&mut self.combat, now)
        } else {
            Vec::new()
        };

        // Where the match stood when it ended. Read after the flush: a death that
        // ended its round has already moved the match out of the round.
        let in_round = self.combat.match_state == MatchState::InRound;
        let between_rounds = self.combat.phase == FlowState::NextState;

        // The ending counts as the final round, won by the survivor. op48 and op49 are
        // cumulative, so they carry every completed round plus this one — retail's op49
        // does the same for a departure (s394 2792696, s464 3216183: the round the
        // opponent left in is the survivor's) and for a concession between rounds
        // (s127 964555, s517 3616829).
        self.emit_fairplay_rows(false);
        self.combat.round_winners.push(Some(winner));
        if winner < self.combat.rounds_won.len() {
            self.combat.rounds_won[winner] += 1;
        }
        self.emit_fairplay_rows(true);

        // How the round ends on the wire:
        //   - a concession in a round (or before round 1): retail's round end, op79
        //     RoundEnd → the Match's current state with timeout 0 → PostRound(14) → a
        //     per-recipient op48 (s394 2787931 → 2787931 → 2787936 → 2787937; s168
        //     1039930 → 1039936 → 1039937);
        //   - a concession between rounds: op79 RoundEnd + the current Match state
        //     with timeout 0, and NO PostRound or op48 (s127 964544 → 964550, s517
        //     3616820 → 3616825);
        //   - a departure in a round: the same stop (s464 3216112), no op48;
        //   - a departure between rounds: nothing at all (s394 2792679).
        let with_post_round = ending == Ending::Concession && !between_rounds;
        let stop_the_state = !with_post_round
            && match ending {
                Ending::Concession => true,
                Ending::Departure => in_round,
            };

        let mut out = pending_death_burst;
        if with_post_round {
            let round_results = self.combat.decided_round_results();
            // op48 per recipient (C6-CONCEDE-CORPUS): the survivor's copy is the
            // captured frame; the conceder's has an empty WinnerPlayerId, so retail's
            // client shows "Conceded!" instead of a lost round.
            let result_for = |slot: usize| {
                messages::match_post_conceded_info(
                    self.combat.match_net_object_id,
                    &round_results,
                    &self.combat.game_session_id,
                    slot == loser_slot,
                )
            };
            // Match net-object → PostRound(14); same 3.0 s timeout as a round-ending
            // death (resolve.rs MATCH_STATE_POST_ROUND_TIMEOUT).
            let post_round = messages::update_match(
                self.combat.match_net_object_id,
                self.combat.fighters.len() as u8,
                MatchState::PostRound,
                3.0,
                self.combat.round,
                &self.combat.game_session_id,
            );
            // The round's timer stops first: retail re-sends the Match in its current
            // state (InRound 13 in both captures) with timeout 0 in the same packet as
            // the RoundEnd (s394 2787931), then PostRound(14).
            let stopped = messages::update_match(
                self.combat.match_net_object_id,
                self.combat.fighters.len() as u8,
                self.combat.match_state,
                0.0,
                self.combat.round,
                &self.combat.game_session_id,
            );
            for slot in 0..self.combat.fighters.len() {
                if let Some(m) =
                    messages::flow_state(self.combat.flow_controller_id, FlowState::RoundEnd)
                {
                    out.push((slot, m));
                }
                out.push((slot, stopped.clone()));
                out.push((slot, post_round.clone()));
                out.push((slot, result_for(slot)));
            }
            self.combat.match_state = MatchState::PostRound;
            self.combat.match_state_timeout_secs = 3.0;
        } else if stop_the_state {
            // The Match keeps its state; only its timer stops (retail: state 13 or 8
            // re-sent with timeout 0 right after the RoundEnd). The player count is
            // still two here; it drops at BackendMatchEnd (s464 3216112 vs 3216176).
            let stopped = messages::update_match(
                self.combat.match_net_object_id,
                self.combat.fighters.len() as u8,
                self.combat.match_state,
                0.0,
                self.combat.round,
                &self.combat.game_session_id,
            );
            for slot in 0..self.combat.fighters.len() {
                if let Some(m) =
                    messages::flow_state(self.combat.flow_controller_id, FlowState::RoundEnd)
                {
                    out.push((slot, m));
                }
                out.push((slot, stopped.clone()));
            }
            self.combat.match_state_timeout_secs = 0.0;
        }

        if ending == Ending::Departure {
            self.departed_slot = Some(loser_slot);
        }
        self.matchend_without_post_round = !with_post_round;

        // Enter the terminal match-end walk, anchored at NOW — on_tick's RoundEnd
        // branch emits BackendMatchEnd, the op49 victory card with Victory, then
        // PostMatch and DisconnectingPlayers, and take_finished_peers disconnects the
        // survivor cleanly.
        self.combat.winner = Some(winner);
        self.combat.matchend_step = 0;
        self.combat.phase = FlowState::RoundEnd;
        self.combat.phase_entered = now;

        info!(
            "combat: slot {loser_slot} {} → match to slot {winner} (score {:?}); {}, then \
             the engine walks BackendMatchEnd → Victory → PostMatch → DisconnectingPlayers",
            match ending {
                Ending::Concession => "conceded",
                Ending::Departure => "departed",
            },
            self.combat.rounds_won,
            if with_post_round {
                "op79 RoundEnd + PostRound(14) + op48(conceded)"
            } else if stop_the_state {
                "op79 RoundEnd + the Match state stopped, no op48 (retail)"
            } else {
                "no round result (retail)"
            },
        );
        out
    }

    /// The Match net-object's player count: the fighters still in the match. Retail
    /// drops it to one once a departure has ended the match (s394 2792679, s464
    /// 3216176, s605 4304061 send BackendMatchEnd with 1); a concession keeps two
    /// (s127 964550, s517 3616825).
    fn match_player_count(&self) -> u8 {
        let n = self.combat.fighters.len() - usize::from(self.departed_slot.is_some());
        n as u8
    }

    /// Server-initiated messages for this tick. `connected` is the number of
    /// peers that have completed the handshake (from the match's player list).
    ///
    /// Also flushes the actor-state animation stream. The tick is the only thing that
    /// advances a swing's scheduled `FollowThrough`/`Recovery`/`Idle` beats and expires
    /// a lapsed block, so for a player who stops sending input mid-swing this is the
    /// path that finishes the animation.
    pub fn on_tick(&mut self, connected: usize, now: Instant) -> Vec<(usize, Vec<u8>)> {
        if self.setup_aborted {
            return Vec::new();
        }
        // Fairplay telemetry for any round decided since the last tick (a round can
        // end inside `on_c2s` too); queued, never awaited.
        self.emit_fairplay_rows(false);
        // Ping fairplay: apply every held frame that is due, each at its own due time
        // (clamped so engine time never runs backwards), before the tick resolves
        // hits — a guard due before a hit is read by that hit.
        // (`apply_c2s` traces its own output.)
        let mut released = Vec::new();
        for (slot, due, frame) in self.fairplay.release_due(now) {
            let at = due.max(self.engine_clock);
            released.extend(self.apply_c2s(slot, &frame, at));
        }
        self.engine_clock = self.engine_clock.max(now);
        // A round-ending death's burst is spread over the next ~216 ms (tracker #305,
        // `state::PendingRoundEnd`); release whatever part of it is due first.
        let mut out = resolve::flush_round_end(&mut self.combat, now);
        out.extend(self.on_tick_resolved(connected, now));
        out.extend(resolve::drain_state_changes(&mut self.combat, now));
        super::trace::record_outbound(&self.combat.game_session_id, &out);
        released.extend(out);
        released
    }

    /// The body of [`Self::on_tick`], minus the actor-state drain. Split for the same
    /// reason as [`Self::on_c2s_resolved`].
    fn on_tick_resolved(&mut self, connected: usize, now: Instant) -> Vec<(usize, Vec<u8>)> {
        let mut out = Vec::new();
        match self.combat.phase {
            // Wait for everyone to connect, then create the match: announce
            // BackendMatchCreated + the combat screen for every avatar to everyone.
            FlowState::Connecting => {
                if self.combat.expected_peers() > 0 && connected >= self.combat.expected_peers() {
                    info!(
                        "combat FSM: Connecting → Spawning ({connected}/{} peer(s), {} fighter(s))",
                        self.combat.expected_peers(),
                        self.combat.capacity(),
                    );
                    self.combat.phase = FlowState::Spawning;
                    self.combat.phase_entered = now;
                    self.last_heartbeat = now;
                    // Spawn/profile burst — NO BackendMatchCreated yet, and NO op58
                    // clock: the s2c op58 is the REPLY to the client's c2s op58
                    // clock-sync (handled in `on_c2s`), NOT an unsolicited broadcast.
                    // Retail sends the spawns + profile first; the client uploads its
                    // loadout during the Spawning hold; BackendMatchCreated follows ~4s
                    // later (s506 stagger).
                    // Round-start, retail-faithful order (s506 obj-123 match): the two
                    // Player spawns + the Match net-object (st 3, pc 1) + the local
                    // PlayerWelcome go FIRST. The Avatars + the opponent PROFILE + stat
                    // words come LATER, right after the Match flips to InitialPlayerSetup(4)
                    // (see the Spawning branch's 3→4 block) — NOT in this burst. This
                    // ordering is what binds the players: both Player net-objects must be
                    // registered in PvpClientManager._pvpPlayers before the avatars'
                    // discovery callbacks look them up (GetPvpPlayer by char-UUID).
                    self.broadcast_spawns(&mut out);
                    // The Match net-object was spawned (in broadcast_spawns) carrying
                    // MatchState=WaitingForPlayers(3); record it so the FSM advances it
                    // 3→4→5 from here (the player-binding gate).
                    self.combat.match_state = MatchState::WaitingForPlayers;
                    self.combat.match_state_timeout_secs = MATCH_STATE_WAIT_TIMEOUT;
                    self.broadcast_welcome(&mut out);
                    // Round-start emission audit — confirm what actually goes on the wire:
                    // carrier→count (58=clock, 50=spawn, 54=profile/flow) + each fighter's
                    // profile-JSON size (0 ⇒ empty ⇒ the profile relay skipped it ⇒ the
                    // client can't build its opponent ⇒ "Connecting…" stall).
                    let mut carriers = std::collections::BTreeMap::new();
                    for (_, b) in &out {
                        if b.len() >= 2 {
                            *carriers.entry(b[1]).or_insert(0u32) += 1;
                        }
                    }
                    let profile_bytes: Vec<usize> = self
                        .combat
                        .fighters
                        .iter()
                        .map(|f| f.loadout.profile_character_json.len())
                        .collect();
                    info!(
                        "combat round-start emit: {} frames, carriers(dec) {:?}, profile_json_bytes {:?}",
                        out.len(),
                        carriers,
                        profile_bytes
                    );
                    // DIAGNOSTIC (op54 gate, candidate 2): for EVERY emitted frame, log
                    // (viewer, carrier, plaintext len, the enet channel it routes to:
                    // >1000 → ch4 else ch0). For the big op54 PROFILE (carrier 0x36,
                    // >1000 B) also estimate the rusty_enet fragment count at MTU 1392
                    // (frag_len ≈ 1372, matching retail's 1372 B/frag). Diff vs retail
                    // s506: profile = 16 frags on ch4; small frames on ch0/ch1.
                    const FRAG_LEN: usize = 1372; // rusty_enet HOST_DEFAULT_MTU 1392 − ENet header
                    for (viewer, b) in &out {
                        let carrier = b.get(1).copied().unwrap_or(0);
                        let channel = messages::retail_channel(b);
                        if b.len() > 1000 {
                            let frags = b.len().div_ceil(FRAG_LEN);
                            info!(
                                "ARENA-DIAG op54 PROFILE → viewer {viewer}: carrier 0x{carrier:02x}, \
                                 plaintext {} B → channel {channel}, ~{frags} fragments @ {FRAG_LEN} B/frag",
                                b.len()
                            );
                        } else {
                            debug!(
                                "ARENA-DIAG frame → viewer {viewer}: carrier 0x{carrier:02x}, {} B → channel {channel}",
                                b.len()
                            );
                        }
                    }
                }
            }
            // Hold (retail ~4s) so the client drives its loadout-upload handshake,
            // THEN announce BackendMatchCreated — never in the same tick as the spawns.
            FlowState::Spawning => {
                let elapsed = now.duration_since(self.combat.phase_entered);
                // ~1s after the spawn (which carried MatchState=WaitingForPlayers=3),
                // advance the Match net-object to InitialPlayerSetup(4). The client binds
                // its local/opponent PvpPlayer across states 3→4 (the HasLocalPlayer gate);
                // retail s506 obj 123: 3 @05:05:36 → 4 @05:05:37.
                if self.combat.match_state == MatchState::WaitingForPlayers
                    && elapsed >= MATCH_SETUP_STAGGER
                {
                    info!("combat FSM: Match state WaitingForPlayers(3) → InitialPlayerSetup(4)");
                    // Match → InitialPlayerSetup(4), PlayerCount→2 (broadcast_match_state
                    // passes fighters.len()). s506 obj 123: 3 @05:05:36 → 4 @05:05:37, pc 1→2.
                    self.broadcast_match_state(
                        &mut out,
                        MatchState::InitialPlayerSetup,
                        MATCH_STATE_SETUP_TIMEOUT,
                    );
                    // NOW (after state-4, retail order) the Avatars + the opponent PROFILE +
                    // stat words. Retail s506 sends, PER VIEWER, own Avatar(#3522349) →
                    // opponent PROFILE(#3522353) → opponent Avatar(#3522368) → avatar stat
                    // words. Keep that interleaving exact: spawning the Simulated opponent
                    // before its profile starts `PvpEncounter.SpawnOpponent` without the
                    // `LoadoutJSON` it needs, which races into the zoomed-out / immobile-
                    // opponent "Setting up…" stall seen on Pixel.
                    self.broadcast_round_start_actors(&mut out);
                    self.round_start_actors_sent = true;
                    self.broadcast_stat_updates(&mut out);
                }
                if elapsed >= SPAWN_HANDSHAKE_HOLD {
                    info!(
                        "combat FSM: Spawning → BackendMatchCreated (round-start handshake settled)"
                    );
                    self.combat.phase = FlowState::BackendMatchCreated;
                    self.combat.phase_entered = now;
                    self.last_heartbeat = now;
                    // MatchState → BackendMatchCreation(5) (the Match net-object update),
                    // alongside the op79 stateName "BackendMatchCreated" on the flow
                    // controller. s506 obj 123: state 5 @05:05:40, same tick as the op79.
                    self.broadcast_match_state(
                        &mut out,
                        MatchState::BackendMatchCreation,
                        MATCH_STATE_BACKEND_TIMEOUT,
                    );
                    self.broadcast_flow(&mut out, FlowState::BackendMatchCreated);
                }
            }
            // Walk the Match net-object's MatchState through the retail round-0
            // progression — `BackendMatchCreation`(5) → `OpponentFoundFeedback`(6) →
            // `PreMatch`(7) → `OpponentShowcase`(11) → `PreRound`(12) → `InRound`(13) —
            // on per-state timers (s506 obj-123, capture-proven), then enter the live
            // combat round (`StateTimeout`). This is the LAST gate to the fight: the
            // client parks at "Setting up…" until the Match net-object's MatchState
            // moves past 5, and enters the combat scene when it reaches InRound(13).
            // Each step reuses the SAME `broadcast_match_state` mechanism that drove
            // 3→4→5 (op55 property update on obj 123). [MATCH_STATE_ROUND0_PROGRESSION]
            //
            // DEBUG-HOLD: stay at BackendMatchCreation(5) during the bounded injection
            // window. The FULL round-start burst has already gone out (Spawning
            // transition), but MatchState does not advance past 5 until expiry.
            FlowState::BackendMatchCreated if self.debug_hold_active(now) => {}
            FlowState::BackendMatchCreated => {
                // Emit the next round-0 MatchState once its `hold_before` has elapsed
                // since the previous state was entered (`phase_entered` tracks that).
                if let Some(&(state, hold_before, timeout)) =
                    MATCH_STATE_ROUND0_PROGRESSION.get(self.setup_step)
                {
                    if self.take_skip_request(
                        now.duration_since(self.combat.phase_entered) >= hold_before,
                    ) {
                        info!(
                            "combat FSM: MatchState → {:?}({}) [round-0 setup step {}/{}]",
                            state,
                            state as u8,
                            self.setup_step + 1,
                            MATCH_STATE_ROUND0_PROGRESSION.len(),
                        );
                        self.broadcast_match_state(&mut out, state, timeout);
                        self.setup_step += 1;
                        self.combat.phase_entered = now;
                    }
                } else {
                    // The whole progression has been emitted (last state = InRound(13));
                    // the client is now in the combat scene. Enter the live round.
                    info!(
                        "combat FSM: BackendMatchCreated → StateTimeout (InRound reached — round 1 live)"
                    );
                    // Round 1 is a round start too: charge the first-use delays before
                    // anyone can act, or the opener is ungated exactly as round 2 was.
                    self.combat.charge_initial_cooldowns(now);
                    self.start_fairplay_round();
                    self.combat.log_bot_latency_compensation();
                    self.combat.phase = FlowState::StateTimeout;
                    self.combat.phase_entered = now;
                    self.last_heartbeat = now;
                    self.combat.round = 1;
                    self.broadcast_flow(&mut out, FlowState::StateTimeout);
                }
            }
            // Round running: periodic StateTimeout heartbeat + combat resolution.
            FlowState::StateTimeout => {
                if now.duration_since(self.last_heartbeat) >= HEARTBEAT {
                    self.last_heartbeat = now;
                    self.broadcast_flow(&mut out, FlowState::StateTimeout);
                }
                let debug_hold = self.debug_hold_active(now);
                out.extend(resolve::on_tick(&mut self.combat, now, debug_hold));
                // A bot's killing blow on the tick flips StateTimeout→RoundEnd (match-end)
                // or →NextState (between-rounds); anchor the new walk to NOW (same as the
                // on_c2s player-kill path).
                if matches!(
                    self.combat.phase,
                    FlowState::RoundEnd | FlowState::NextState
                ) {
                    self.combat.phase_entered = now;
                }
                // The 120-second InRound timeout is authoritative. Bots normally
                // force a death long before this, which masked the missing branch;
                // two human clients can both remain alive (or desynchronise) and
                // otherwise sit here forever. Let any impact due on this exact tick
                // resolve first, then award the round by remaining HP fraction. The
                // existing authored tiebreak favours the lower-trophy player and is
                // deterministic for a complete tie.
                if matches!(self.combat.phase, FlowState::StateTimeout)
                    && now.duration_since(self.combat.phase_entered) >= ROUND_TIMEOUT
                {
                    let winner = self.combat.draw_tiebreak_winner(pvp_trophies(&self.combat));
                    out.extend(resolve::on_round_timeout(&mut self.combat, winner, now));
                    self.combat.phase_entered = now;
                }
            }
            // Post-match: a round-ending death just put the Match net-object at
            // PostRound(14) (resolve.rs emitted op29 + op79 RoundEnd + op48 result +
            // the PostRound update). Walk the terminal MatchState sequence
            // BackendMatchEnd(17)→PostMatch(16)→DisconnectingPlayers(19) on the s506
            // final-round timers, then finish the match — so the client shows a clean
            // result and returns to the lobby instead of timing out ("error 3").
            // [MATCH_STATE_MATCHEND_PROGRESSION]
            // The post-round walks wait for the death burst's result (PostRound + op48)
            // to be on the wire: a Ready press must not skip ahead of it.
            FlowState::RoundEnd | FlowState::NextState
                if self.combat.round_end_pending.is_some() => {}
            FlowState::RoundEnd => {
                if let Some(&(state, hold_before, timeout)) =
                    MATCH_STATE_MATCHEND_PROGRESSION.get(self.combat.matchend_step)
                {
                    // A Ready press skips the remaining hold here exactly as it does
                    // between rounds — see the op57 handling in `on_c2s`. Without this
                    // the press was latched and then never consumed, so the victory
                    // screen always cost the full sixteen seconds of timers.
                    //
                    // Leaving the VICTORY screen (the pending state is PostMatch) takes
                    // ONE player's Continue, not every player's — see
                    // `take_victory_continue`. Report #691.
                    // Without a PostRound(14) result there is nothing to hold for:
                    // retail sends BackendMatchEnd at once (s127, s517: 0-1 s after the
                    // RoundEnd).
                    let hold_elapsed = (self.matchend_without_post_round
                        && self.combat.matchend_step == 0)
                        || now.duration_since(self.combat.phase_entered) >= hold_before;
                    let advance = if matches!(state, MatchState::PostMatch) {
                        self.take_victory_continue(hold_elapsed)
                    } else {
                        self.take_skip_request(hold_elapsed)
                    };
                    if advance {
                        // Mirror the s506 +3s op79 "StateTimeout" flow heartbeat that
                        // rides between PostRound and BackendMatchEnd (only once, at the
                        // first terminal step).
                        // Mirror the s506 +3s op79 "StateTimeout" flow heartbeat that
                        // rides between PostRound and BackendMatchEnd. Capture-proven
                        // to belong to THIS step and no other: across 88 match-end
                        // walks, entering BackendMatchEnd(17) is paired with an op79
                        // 88/88 times, and entering Victory(15), PostMatch(16) and
                        // Disconnecting(19) is paired 0/88. Retail's terminal walk is
                        // deliberately unpaired after 17.
                        //
                        // Not when the walk began without a PostRound: the four captured
                        // departures and concessions between rounds that stopped the
                        // state send 17 unpaired (s127 964550, s517 3616825, s464
                        // 3216176, s605 4304061).
                        if self.combat.matchend_step == 0 && !self.matchend_without_post_round {
                            self.broadcast_flow(&mut out, FlowState::StateTimeout);
                        }
                        info!(
                            "combat FSM: post-match MatchState → {:?}({}) [matchend step {}/{}]",
                            state,
                            state as u8,
                            self.combat.matchend_step + 1,
                            MATCH_STATE_MATCHEND_PROGRESSION.len(),
                        );
                        // The winner takes the Emote pose once the match is decided on
                        // the wire. Retail: winner only, never the loser, 191-1439 ms
                        // (p50 559) after → BackendMatchEnd(17), n = 94; sent with the
                        // 17 step, the nearest beat this walk has (tracker #305).
                        if matches!(state, MatchState::BackendMatchEnd) {
                            if let Some(f) = self
                                .combat
                                .winner
                                .and_then(|w| self.combat.fighters.get_mut(w))
                            {
                                f.force_actor_state(super::state::ActorStateType::Emote, now);
                            }
                            out.extend(resolve::drain_state_changes(&mut self.combat, now));
                        }
                        self.broadcast_match_state(&mut out, state, timeout);
                        // THE VICTORY CARD BELONGS TO THE VICTORY SCREEN.
                        //
                        // op49 used to go out at step 0, before BackendMatchEnd(17) was
                        // even broadcast — so it reached the client while the Match
                        // object still said PostRound(14), two states before the screen
                        // that renders it.
                        //
                        // Retail sends it while Victory(15) is CURRENT: of 99 captured
                        // op49 frames across 11 sessions, 95 (96%) arrive with the Match
                        // state at 15 and the other 4 at Disconnecting(19). Not one is
                        // sent at 14 or 17.
                        //
                        // It has to follow `broadcast_match_state` rather than precede
                        // it, because "while Victory is current" is the whole point: the
                        // op55 that enters Victory must be on the wire first.
                        //
                        // Reported as a match-end freeze with no winner name on the
                        // victory screen (report #163) — the card carries the winner and
                        // loser ids and the ResultsJSON the screen draws from, so a card
                        // delivered before that screen exists leaves it with nothing.
                        if matches!(state, MatchState::Victory) {
                            self.broadcast_match_end_results(&mut out);
                        }
                        self.combat.matchend_step += 1;
                        self.combat.phase_entered = now;
                    }
                } else {
                    // The terminal state (DisconnectingPlayersAfterMatch=19) has been
                    // broadcast; the match is over.
                    info!(
                        "combat FSM: RoundEnd → Finished (post-match walk complete; client returns to lobby)"
                    );
                    self.combat.phase = FlowState::Finished;
                }
            }
            // Between rounds (best-of-3): a NON-final round-ending death put the Match
            // net-object at PostRound(14) (resolve.rs emitted op29 + op79 RoundEnd + op48
            // + the PostRound update) and the match into NextState. Walk the
            // between-rounds MatchState sequence ChooseLoadout(8)→…→InRound(13) on the
            // s506 round-0→round-1 timers; at InRound, reset both fighters to full HP and
            // re-enter the live round (StateTimeout) for the next round.
            // [MATCH_STATE_INTERROUND_PROGRESSION]
            FlowState::NextState => {
                if let Some(&(state, hold_before, timeout)) =
                    MATCH_STATE_INTERROUND_PROGRESSION.get(self.combat.interround_step)
                {
                    if self.take_skip_request(
                        now.duration_since(self.combat.phase_entered) >= hold_before,
                    ) {
                        // Bump the round when the LIVE round actually starts — i.e. at
                        // InRound(13), the LAST between-rounds step — not at the first.
                        //
                        // The old code bumped at step 0 while its own comment recorded the
                        // retail behaviour it was contradicting: "s506: ChooseLoadout(8) is
                        // sent with round=1". Retail carries the OLD round number through the
                        // whole between-rounds walk and only the live round carries the new
                        // one; we were announcing round 2 from ChooseLoadout onwards.
                        //
                        // Reported from a real match (report #5, session 772): round 1 was
                        // labelled correctly, round 2 was labelled "round 3". The server's own
                        // counter was right the whole time — the log shows `round 1 live` then
                        // `round 2 live` — so the client was adding its own increment on top of
                        // the one we had already applied.
                        if matches!(state, MatchState::InRound) {
                            self.combat.round = self.combat.round.saturating_add(1);
                        }
                        let is_inround = matches!(state, MatchState::InRound);
                        info!(
                            "combat FSM: between-rounds MatchState → {:?}({}) [interround step {}/{}, round {}]",
                            state,
                            state as u8,
                            self.combat.interround_step + 1,
                            MATCH_STATE_INTERROUND_PROGRESSION.len(),
                            self.combat.round,
                        );
                        // Both actors take the round-end Emote pose in the tick that
                        // enters ChooseLoadout(8), Emote first: retail 194/194
                        // non-final kills, victim and killer alike, 0 to −5 ms before
                        // the → 8 (tracker #305). Never earlier — the killer's swing
                        // and the result own the first ~216 ms.
                        if matches!(state, MatchState::ChooseLoadout) {
                            for f in self.combat.fighters.iter_mut() {
                                // The client cleared its state history on PostRound, so
                                // this Emote is index 0 of the next round (report #738).
                                f.restart_state_history();
                                f.force_actor_state(super::state::ActorStateType::Emote, now);
                            }
                            out.extend(resolve::drain_state_changes(&mut self.combat, now));
                            // Refill the pools now, as retail did (~4 s after the death),
                            // so the pre-round card is drawn at full health (#702).
                            self.combat.refill_pools_for_interround();
                            self.broadcast_current_stats(&mut out);
                        }
                        self.broadcast_match_state(&mut out, state, timeout);
                        // Every inter-round op55 is PAIRED with an op79
                        // `MatchStateChangeRequest` in retail — 866 frames across 44
                        // captured sessions, 1:1, never one without the other. We sent only
                        // the 0x35 half: `broadcast_flow` was reachable with exactly two
                        // triggers, `BackendMatchCreated` and `StateTimeout`, so
                        // `FlowState::NextState` had a `wire_name()` ("NextState") that no
                        // code path could ever put on the wire.
                        //
                        // The op79 trigger STRING is what drives the client's own PvpState
                        // machine (the 9→10 promotion is documented as trigger-driven, see
                        // `messages::match_state_change_request`); the op55 only updates the
                        // replicated Match object. Sending one without the other leaves the
                        // client's state machine to infer the transition.
                        //
                        // At the InRound step the pairing is satisfied by the op79
                        // "StateTimeout" emitted below (the live round it hands over to), so
                        // it is skipped here rather than doubled.
                        if !is_inround {
                            self.broadcast_flow(&mut out, FlowState::NextState);
                        }
                        // Entering SynchronizingLoadout(10) is retail's loadout-sync beat —
                        // the between-rounds analogue of the round-start profile burst that
                        // follows InitialPlayerSetup(4). Re-send the op54 PROFILEs here so
                        // each client rebuilds its opponent actor for the new round instead
                        // of carrying round 1's body forward. Before this,
                        // the profile relay had exactly one caller (the `Spawning`
                        // branch), so no profile could ever be refreshed mid-match.
                        if matches!(state, MatchState::SynchronizingLoadout) {
                            self.adopt_staged_loadouts(&mut out);
                            self.broadcast_missing_interround_profiles(&mut out);
                        }
                        self.combat.interround_step += 1;
                        self.combat.phase_entered = now;
                        // Reaching InRound(13) re-enters the live combat round: reset both
                        // fighters to full HP and flip to StateTimeout so combat resolves
                        // again (and bot swings resume). The op55 InRound update already
                        // went out (broadcast_match_state above).
                        if is_inround {
                            // A loadout saved after SynchronizingLoadout still makes the
                            // round (phase is still NextState here).
                            self.adopt_staged_loadouts(&mut out);
                            self.combat.reset_fighters_for_next_round(now);
                            // That reset CLEARS the cooldown map, so the initial
                            // cooldowns have to be charged again for the new round.
                            self.combat.charge_initial_cooldowns(now);
                            self.start_fairplay_round();
                            self.combat.log_bot_latency_compensation();
                            self.combat.phase = FlowState::StateTimeout;
                            self.combat.phase_entered = now;
                            self.last_heartbeat = now;
                            info!(
                                "combat FSM: NextState → StateTimeout (round {} live — both fighters reset to full HP, score {:?})",
                                self.combat.round, self.combat.rounds_won,
                            );
                            // …and TELL the clients about the reset. `reset_fighters_for_next_round`
                            // restored both pools and bumped each fighter's stats_seq, but emitted
                            // nothing, so the HUD bars still showed the end of round 1 — including
                            // the dead fighter at zero — until the first hit of round 2 happened to
                            // move them. op65 is the frame that carries the pools.
                            self.broadcast_current_stats(&mut out);
                            self.broadcast_flow(&mut out, FlowState::StateTimeout);
                        }
                    }
                }
            }
            FlowState::Finished => {}
        }
        out
    }

    /// The server match-clock value: `.NET DateTime.Ticks` (100 ns since year 1).
    /// The single tick source for op58 — used by the c2s clock-sync REPLY (the
    /// first Long) and by `broadcast_clock`, so both emit the same wall-clock ticks.
    fn clock_ticks() -> i64 {
        let unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        // .NET DateTime.Ticks = 100 ns since year 1; Unix epoch = 621355968000000000 ticks.
        621_355_968_000_000_000i64
            + (unix.as_secs() as i64) * 10_000_000
            + (unix.subsec_nanos() as i64) / 100
    }

    /// Broadcast the match CLOCK (op58) to every viewer. **No longer used in the
    /// round-start burst** — retail's s2c op58 is the REPLY to the client's c2s
    /// op58 clock-sync (see `on_c2s`), not an unsolicited broadcast. Retained for
    /// the builder/tests and any future server-pushed time sync. Two .NET-ticks
    /// Longs (server clock + match-start ref), both ≈ now. [docs §6.2, RE'd from s486.]
    fn broadcast_clock(&self, out: &mut Vec<(usize, Vec<u8>)>) {
        let ticks = Self::clock_ticks();
        for slot in 0..self.combat.fighters.len() {
            out.push((slot, messages::clock(ticks, ticks)));
        }
    }

    /// Like [`take_skip_request`], but for the one step where a single press is enough: leaving
    /// the Victory(15) screen for PostMatch(16).
    ///
    /// The match is decided and the card is on screen, so nobody is still choosing
    /// anything — the reason the pre-match and between-rounds holds wait for EVERY
    /// player (reports #113, #506) does not apply. Requiring both meant the winner's
    /// Continue did nothing until the loser also pressed or the 6 s hold ran out,
    /// and when the opponent had already left it could never count (report #691:
    /// three presses, then the timer).
    ///
    /// Retail, measured in the capture corpus (15 sessions, 58 Victory→PostMatch
    /// transitions): with nobody pressing the step takes its full 6 s (s1005, 12/12),
    /// yet 25 transitions came in 1-4 s with no press from the captured client at all
    /// — only the opponent's Continue can have moved those. The next step is never
    /// skipped (PostMatch→Disconnecting is 5.0 s in 78/78), and that stays on
    /// [`take_skip_request`].
    fn take_victory_continue(&mut self, hold_elapsed: bool) -> bool {
        if hold_elapsed {
            self.skip_state_requested.clear();
            return true;
        }
        if self.skip_state_requested.is_empty() {
            return false;
        }
        let who: Vec<usize> = self.skip_state_requested.iter().copied().collect();
        self.skip_state_requested.clear();
        info!(
            "combat FSM: Continue on the victory screen (op57) from slot(s) {who:?} — leaving Victory"
        );
        true
    }

    /// Should the pending MatchState be emitted NOW? `hold_elapsed` is the walk's own
    /// timer verdict; a latched c2s `SkipCurrentState`(57) forces a yes and is consumed.
    ///
    /// Consuming the latch here — at the one place a walk decides to emit — is what keeps
    /// a Ready press from banking: one op57 advances exactly one state. Votes are scoped
    /// to the state they were cast in, so the set is cleared whenever a state is
    /// emitted — by a unanimous skip OR by its timer. (It used to survive a timed-out
    /// state, which let a stale press complete the NEXT state's vote: report #506.)
    fn take_skip_request(&mut self, hold_elapsed: bool) -> bool {
        if hold_elapsed {
            // The state advances on its timer: every Ready vote cast for it is spent.
            // Keeping a PARTIAL vote set here carried one player's press through the
            // live round into the next ChooseLoadout, where the opponent's single
            // press then "completed" it and closed the loadout screen early for the
            // player who had not readied there (report #506).
            self.skip_state_requested.clear();
            return true;
        }
        // EVERY human peer must have pressed Ready. Bots never press it, so the
        // bar is the number of real peers rather than the number of fighters.
        let needed = self.combat.expected_peers().max(1);
        if self.skip_state_requested.len() >= needed {
            let who: Vec<usize> = self.skip_state_requested.iter().copied().collect();
            self.skip_state_requested.clear();
            info!(
                "combat FSM: skipping the remaining hold — all {needed} player(s) pressed Ready (op57), slots {who:?}"
            );
            return true;
        }
        false
    }

    fn broadcast_flow(&self, out: &mut Vec<(usize, Vec<u8>)>, state: FlowState) {
        if let Some(msg) = messages::flow_state(self.combat.flow_controller_id, state) {
            for slot in 0..self.combat.fighters.len() {
                out.push((slot, msg.clone()));
            }
        }
    }

    /// Broadcast the round-start net-object SPAWNS (op50) to every viewer.
    ///
    /// **Object set is retail-faithful to s506 (proven by a field-by-field byte-diff,
    /// 2026-06-19):** the local client receives an op50 **Player** for BOTH fighters
    /// (role Autonomous for its OWN, Simulated for the opponent) but an op50 **Avatar**
    /// for the viewer's OWN (Autonomous) fighter ONLY. Retail NEVER sends an op50 Avatar
    /// for the Simulated opponent, and NEVER sends a type-54 ability/Match op50 at
    /// round-start (s506 emits exactly three op50: self-Player, opp-Player, self-Avatar).
    ///
    /// The opponent's avatar is a **client-local actor** the encounter builds from the
    /// op54 PROFILE (`PvpEncounter.SetupOpponentActor`/`OnOpponentLoadoutReceived`),
    /// NOT a network object. Spawning a *Simulated Avatar net-object* for the opponent
    /// made the client route that proxy into `PvpEncounter.SpawnOpponent(proxy)` (frida
    /// v1 confirmed it fired) but its addressables load never completed →
    /// `PvpEncounter.OnOpponentLoaded` NEVER fired, `OpponentPlayer`/`OpponentAvatar`
    /// stayed null, `ClientChecklist` never flipped → "Connecting…" forever (frida-proven:
    /// `OnPlayerResourceLoaded` fired ×2 but the opponent actor was never built).
    /// [docs/arena-journey-log.md §8; il2cpp PvpClientManager.OnObjectDiscover →
    /// PvpEncounter.SpawnOpponent → OnOpponentLoaded]
    ///
    /// The op54 PROFILE (gear/customization/stats JSON), delivered before the opponent
    /// Avatar at round start, supplies the loadout used to construct the opponent — see
    /// `broadcast_round_start_actors`.
    fn broadcast_spawns(&self, out: &mut Vec<(usize, Vec<u8>)>) {
        for viewer in 0..self.combat.fighters.len() {
            for actor in &self.combat.fighters {
                let is_own = actor.slot == viewer;
                let role = if is_own {
                    NetRole::Autonomous
                } else {
                    NetRole::Simulated
                };
                let name = if actor.loadout.display_name.is_empty() {
                    "Fighter"
                } else {
                    actor.loadout.display_name.as_str()
                };
                // Player op50 — for BOTH fighters (self Autonomous, opponent Simulated).
                // Retail s506 sends the two Player spawns FIRST (obj 120 role3, obj 122
                // role2), BEFORE either Avatar — the Avatars come later (see
                // `broadcast_round_start_actors`, after the
                // Match→InitialPlayerSetup transition).
                // Both Player net-objects must be registered in `PvpClientManager._pvpPlayers`
                // before the avatars' resource-load callbacks run, because the avatar
                // discovery is what BINDS the player to the encounter:
                // `PvpEncounter.FinishSpawnLocalAvatar`/`SpawnOpponent` →
                // `PvpClientManager.GetPvpPlayer(<avatar charUUID>)` → set
                // `_{local,opponent}Info.Player` (the `HasLocalPlayer`/`HasOpponentPlayer`
                // gate). [il2cpp RE 2026-06-19: GetPvpPlayer @0x1ADF51C matches a
                // registered PvpPlayer by the avatar's propId4 character UUID.]
                out.push((
                    viewer,
                    messages::spawn_player(
                        actor.player_net_object_id,
                        role,
                        name,
                        &actor.loadout.character_uuid,
                        actor.loadout.level as i32,
                        actor.loadout.level as i32,
                    ),
                ));
            }
            // op50 SPAWN of the single type-54 **Match** net object — the object whose
            // replicated propId5 = `MatchState` the client reads to advance the match.
            // Spawned with `WaitingForPlayers`(3) + **PlayerCount 1** (retail s506 obj 123
            // spawn: role 2 Simulated, st 3, pc 1, timeout 20s) — the FSM then flips it to
            // `InitialPlayerSetup`(4) with **PlayerCount 2** once both players are present
            // (`broadcast_match_state`), exactly as s506 obj 123 does at its 3→4 update.
            out.push((
                viewer,
                messages::spawn_match(
                    self.combat.match_net_object_id,
                    1, // retail s506: Match spawns at PlayerCount=1, flips to 2 at state 3→4
                    MatchState::WaitingForPlayers,
                    MATCH_STATE_WAIT_TIMEOUT,
                    self.combat.round,
                    &self.combat.game_session_id,
                ),
            ));
        }
    }

    /// Broadcast the round-start identity tail in retail's exact PER-VIEWER order:
    /// OWN Avatar (Autonomous) → OPPONENT PROFILE → OPPONENT Avatar (Simulated).
    /// Retail s506 sends both avatars (obj 124 role3 + obj 125 role2), AFTER the two
    /// Player spawns and AFTER the Match net-object reaches `InitialPlayerSetup`(4),
    /// with the opponent profile interleaved between them. **Each avatar's
    /// discovery is the player-binding trigger** (`HasLocalPlayer`/`HasOpponentPlayer`):
    /// the client's `PvpEncounter.FinishSpawnLocalAvatar`/`SpawnOpponent` looks the
    /// avatar's character UUID (NetData propId4) up in `_pvpPlayers` via
    /// `PvpClientManager.GetPvpPlayer` and sets `_{local,opponent}Info.Player`. Without
    /// the OPPONENT (Simulated) avatar, `HasOpponentPlayer` never flips — proven
    /// on-device 2026-06-19: injecting the missing Simulated avatar flipped it 0→1.
    /// [il2cpp RE: Match.get_HasLocalPlayer @0x178AAF4 → _pvpEncounter._localInfo.Player.]
    fn broadcast_round_start_actors(&self, out: &mut Vec<(usize, Vec<u8>)>) {
        for viewer in 0..self.combat.fighters.len() {
            let Some(own) = self.combat.fighters.get(viewer) else {
                continue;
            };
            out.push((
                viewer,
                messages::spawn_avatar(
                    own.net_object_id,
                    NetRole::Autonomous,
                    &own.loadout.character_uuid,
                ),
            ));

            for opponent in self
                .combat
                .fighters
                .iter()
                .filter(|actor| actor.slot != viewer)
            {
                if !opponent.loadout.profile_character_json.is_empty() {
                    out.push((
                        viewer,
                        messages::player_profile(
                            opponent.player_net_object_id,
                            &opponent.loadout.profile_equipped_json,
                            &opponent.loadout.profile_character_json,
                            opponent.loadout.hide_helmet,
                        ),
                    ));
                }
                out.push((
                    viewer,
                    messages::spawn_avatar(
                        opponent.net_object_id,
                        NetRole::Simulated,
                        &opponent.loadout.character_uuid,
                    ),
                ));
            }
        }
    }

    /// Broadcast a type-54 Match net-object **property update** (op55) that advances
    /// the replicated `MatchState` (propId5) to `state`. The client's
    /// `Match.OnObjectPropertiesChanged` applies it and fires `OnMatchStateChanged`,
    /// binding the local/opponent `PvpPlayer` during `WaitingForPlayers`(3) /
    /// `InitialPlayerSetup`(4). Also records the state on `MatchCombat`. [s506 obj 123]
    fn broadcast_match_state(
        &mut self,
        out: &mut Vec<(usize, Vec<u8>)>,
        state: MatchState,
        timeout_secs: f32,
    ) {
        self.combat.match_state = state;
        self.combat.match_state_timeout_secs = timeout_secs;
        for viewer in 0..self.combat.fighters.len() {
            out.push((
                viewer,
                messages::update_match(
                    self.combat.match_net_object_id,
                    self.match_player_count(),
                    state,
                    timeout_secs,
                    self.combat.round,
                    &self.combat.game_session_id,
                ),
            ));
        }
    }

    /// Broadcast the per-recipient op49 `MatchEndMatchMsg` (the victory/results CARD) —
    /// ONE PER PLAYER at match-end (`docs/arena-match-end-spec.md` §5 step 3). Each
    /// player gets their OWN ResultsJSON (their character snapshot + reward + wallet);
    /// the winner/loser identity for the card comes from the op49 HEADER (p5/p6), not the
    /// JSON. ENet auto-fragments the ~4 KB frame on ch4. Sent exactly once, as the
    /// walk enters `Victory`(15) and right after that state is broadcast, which is
    /// where retail puts it (95 of 99 captured cards; none at 14 or 17).
    ///
    /// **Phase 5 — the economy is real now.** The magnitudes used to be hard-coded
    /// placeholders (`4047` gold win / `302` loss, a flat `30` trophies) and, worse,
    /// nothing was ever written down: the card animated numbers that evaporated on the
    /// next REST sync. Now gold and XP come from
    /// [`arena_ladder::match_reward`](crate::arena::arena_ladder::match_reward) —
    /// calibrated against 108 retail op49 cards, including the two-sided s615/s616 pair
    /// that finally pinned the WINNER side — trophies move by an Elo swing, the chest
    /// meter advances by rounds won, the ladder rung is recomputed from the trophy
    /// high-water mark, and crossing a rung pays out its `rewards_once_reached` chests.
    /// Every one of those numbers is queued to
    /// [`arena_economy`](crate::arena::arena_economy) so it survives the walk back to
    /// the menu.
    fn broadcast_match_end_results(&self, out: &mut Vec<(usize, Vec<u8>)>) {
        use crate::arena::arena_bonus_rewards;
        use crate::arena::arena_economy::{self, MatchEconomyOutcome};
        use crate::arena::arena_ladder::{self, MatchOutcome};

        let (winner_uuid, loser_uuid) = self.combat.winner_loser_uuids();
        // The card's ending trailer (props 14, 15) and its LoserPlayerId (12): a
        // departure names no loser, is not a concession and carries
        // OtherPlayerTimedOut (all five captured departure cards); a concession is
        // flagged with the loser named (s168 1039980, s394 2787971, s127 964555,
        // s517 3616829). Every other card: 121 of 121 captured send false / 0.
        let (card_loser_uuid, card_ending) = if self.departed_slot.is_some() {
            ("", messages::CardEnding::OPPONENT_DEPARTED)
        } else if self.conceded_slot.is_some() {
            (loser_uuid.as_str(), messages::CardEnding::CONCEDED)
        } else {
            (loser_uuid.as_str(), messages::CardEnding::PLAYED_OUT)
        };
        let game_session_id = uuid::Uuid::parse_str(&self.combat.game_session_id).ok();
        let n = self.combat.fighters.len();
        let completed_at_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs().min(i64::MAX as u64) as i64)
            .unwrap_or(0);

        // The per-round (winner, loser) pairs the card's RoundInfos carries — the same
        // cumulative array op48 sends, built the same way. `round_winners` records the
        // winning SLOT of each round in order; `rounds_won` is only a tally and cannot
        // say WHICH round each side took.
        let round_results = self.combat.decided_round_results();

        // Pre-match PvP state per slot, read off the loaded character profiles. The
        // opponent's trophies feed the Elo swing, so both sides are resolved up front.
        let pre: Vec<PrePvpState> = (0..n)
            .map(|s| {
                let f = &self.combat.fighters[s];
                PrePvpState::from_profile(&f.loadout.profile_character_json, f.loadout.level)
            })
            .collect();
        let is_bot_slot: Vec<bool> = (0..n)
            .map(|slot| {
                crate::arena::matchmaker::is_bot_loadout(&self.combat.fighters[slot].loadout)
            })
            .collect();
        // A developer's device-locked alt (" (TST)", owner 2026-11-24) meets real
        // players, but the fight moves NO cups for anyone in it and is never
        // head-to-head — so the feature cannot be used to raise another alt on
        // any ladder. Otherwise the human is treated as against an AI copy.
        let is_test_slot: Vec<bool> = (0..n)
            .map(|slot| {
                crate::arena::matchmaker::is_test_loadout(&self.combat.fighters[slot].loadout)
            })
            .collect();
        let test_fight = is_test_slot.iter().any(|x| *x);
        let h2h_match = ranking::is_h2h_match(
            n,
            self.combat.expected_peers(),
            is_bot_slot.iter().any(|x| *x) || test_fight,
        );

        // What each slot's trophy swing is priced against. Computed once so the card
        // preview below and the persisted payout in the main loop cannot disagree.
        let priced_opponent: Vec<i64> = (0..n)
            .map(|slot| {
                let Some(o) = (0..n).find(|&o| o != slot) else {
                    return pre[slot].trophies;
                };
                if is_bot_slot[o] {
                    ranking::bot_pricing_trophies(
                        &self.ranking.config,
                        pre[slot].trophies,
                        pre[o].matchmaking,
                        game_session_id.unwrap_or_else(uuid::Uuid::nil),
                        slot,
                    )
                } else {
                    pre[o].trophies
                }
            })
            .collect();

        // op49 propId 16 (`OpponentTrophyCount`) needs the OPPONENT's post-match
        // trophies, but the per-slot loop below only derives its OWN post-match
        // trophies as it walks — and for a 2-player match slot 0 is processed before
        // slot 1 has one. Resolve every slot's post-match trophies up front instead,
        // with exactly the same Elo-swing formula the main loop uses for itself, so
        // the two never disagree. This does not touch persistence or the reward
        // payout — only what the OTHER recipient's card shows for this slot's cups.
        let post_trophies_by_slot: Vec<i64> = (0..n)
            .map(|slot| {
                let p = pre[slot];
                let is_winner = self.combat.winner == Some(slot);
                let opponent = (0..n).find(|&o| o != slot);
                let opponent_trophies = priced_opponent[slot];
                let rounds_won = self.combat.rounds_won.get(slot).copied().unwrap_or(0);
                let rounds_lost = opponent
                    .and_then(|o| self.combat.rounds_won.get(o).copied())
                    .unwrap_or(0);
                let outcome = MatchOutcome {
                    rounds_won,
                    rounds_lost,
                    win: is_winner,
                };
                let trophy_delta = no_cups_in_test_fight(
                    test_fight,
                    ranking::trophy_delta(
                        &self.ranking.config,
                        ranking::TrophyDeltaInput {
                            outcome,
                            own_trophies: p.trophies,
                            opponent_trophies_for_pricing: opponent_trophies,
                            h2h: h2h_match,
                            h2h_pair_matches_today: self.ranking.h2h_pair_matches_today,
                            own_h2h_bonus_fights_today: self.ranking.bonus_fights_today(slot),
                        },
                    ),
                );
                (p.trophies + trophy_delta).max(0)
            })
            .collect();

        for slot in 0..n {
            let f = &self.combat.fighters[slot];
            let is_winner = self.combat.winner == Some(slot);
            let p = pre[slot];
            let opponent = (0..n).find(|&o| o != slot);
            let opponent_trophies = priced_opponent[slot];

            // Round score from the authoritative match state (best-of-3). It is the
            // sole driver of the reward multiplier, and that is capture-proven: the
            // retail loss payout is byte-identical across dozens of matches for the
            // same character EXCEPT when a round was won, and the chest-meter delta
            // (which counts rounds won) corroborates every case.
            let rounds_won = self.combat.rounds_won.get(slot).copied().unwrap_or(0);
            let rounds_lost = opponent
                .and_then(|o| self.combat.rounds_won.get(o).copied())
                .unwrap_or(0);
            let outcome = MatchOutcome {
                rounds_won,
                rounds_lost,
                win: is_winner,
            };

            let level = if p.level > 0 {
                p.level
            } else {
                f.loadout.level
            };
            // The arena the match is fought in — the third input to the shipped
            // reward tables. Read off the PRE-match trophy high-water mark, which
            // is what the ladder promotes on, so a promotion earned by this very
            // match does not retroactively raise its own payout.
            let arena = arena_ladder::tier_for_trophies(p.high_water).arena;
            // The (TST) side of a fight earns nothing unless the owner flips
            // `TEST_SIDE_EARNS_ARENA_REWARDS`: its alt carries everything back to
            // the parent on unlock, so paying it would make a lock a farm.
            let unpaid_test_side =
                is_test_slot[slot] && !crate::dev_alt_lock::TEST_SIDE_EARNS_ARENA_REWARDS;
            let payout = if unpaid_test_side {
                arena_ladder::MatchReward {
                    gold: 0,
                    character_xp: 0,
                }
            } else {
                arena_ladder::match_reward(level, outcome, arena)
            };
            let delta_input = ranking::TrophyDeltaInput {
                outcome,
                own_trophies: p.trophies,
                opponent_trophies_for_pricing: opponent_trophies,
                h2h: h2h_match,
                h2h_pair_matches_today: self.ranking.h2h_pair_matches_today,
                own_h2h_bonus_fights_today: self.ranking.bonus_fights_today(slot),
            };
            let trophy_delta = no_cups_in_test_fight(
                test_fight,
                ranking::trophy_delta(&self.ranking.config, delta_input),
            );
            // d54: what the classic rule pays, stored beside the payout so a
            // switch of rule can be recalculated back losslessly.
            let classic_trophy_delta = no_cups_in_test_fight(
                test_fight,
                ranking::classic_trophy_delta(&self.ranking.config, delta_input),
            );

            // Post-match counters, computed once so the card and the durable write are
            // literally the same numbers.
            let post_trophies = (p.trophies + trophy_delta).max(0);
            let post_high_water = p.high_water.max(post_trophies);
            let (post_meter, filled) = if unpaid_test_side {
                (p.chest_meter, 0)
            } else {
                arena_ladder::advance_chest_meter(p.chest_meter, rounds_won)
            };
            let post_streak = if unpaid_test_side {
                p.winning_streak
            } else if is_winner {
                if p.winning_streak > 0 {
                    p.winning_streak + 1
                } else {
                    1
                }
            } else if p.winning_streak < 0 {
                p.winning_streak - 1
            } else {
                -1
            };
            let tier = arena_ladder::tier_for_trophies(post_high_water);
            let promo = arena_ladder::promotion_rewards_in_season(
                p.high_water,
                post_high_water,
                level,
                f.loadout.pvp_season_id,
            );

            // Promotion chests are assigned first, then the meter chest. Retail
            // s460 carries exactly that order (promotion ids 2/3, meter id 4) in
            // `inventory.treasury.chests`; the same ids also appear in
            // `rewardNewLevelArena` for the promotion subset.
            let mut next_chest_id = f.loadout.next_treasury_chest_id.max(1);
            //
            // Trophy-track chests above 2500 (#625) take their ids in the same
            // order the durable write grants them, but the card lists at most
            // `CARD_TRACK_CHESTS` of them and never in `rewardNewLevelArena`.
            let (ladder_chest_count, card_track_chests) =
                crate::arena::trophy_track::card_chest_counts(&promo);
            let mut promotion_chests = Vec::new();
            let mut inventory_chests = Vec::new();
            for (i, &(rarity, chest_level)) in promo.chests.iter().enumerate() {
                let chest = messages::MatchEndChest {
                    id: next_chest_id.to_string(),
                    tier: rarity,
                    level: chest_level,
                };
                if i < ladder_chest_count {
                    promotion_chests.push(chest.clone());
                    inventory_chests.push(chest);
                } else if i < ladder_chest_count + card_track_chests {
                    inventory_chests.push(chest);
                }
                next_chest_id = next_chest_id.saturating_add(1);
            }
            // The meter chest(s) alone — retail's `reward.chests` (#401).
            let mut meter_chests = Vec::new();
            let character_id = uuid::Uuid::parse_str(&f.loadout.character_uuid)
                .unwrap_or_else(|_| uuid::Uuid::nil());
            let mut cycle_count = f.loadout.arena_chests_earned;
            let mut last_elder_one = f.loadout.arena_last_elder_one_chest_at_secs;
            let mut last_elder_two = f.loadout.arena_last_elder_two_chest_at_secs;
            let mut last_legendary = f.loadout.arena_last_legendary_chest_at_secs;
            for _ in 0..filled {
                let award = arena_ladder::next_pvp_chest(
                    character_id,
                    cycle_count,
                    last_elder_one,
                    last_elder_two,
                    last_legendary,
                    completed_at_secs,
                );
                match award.rule {
                    Some(arena_ladder::PvpChestRule::ElderOne) => {
                        last_elder_one = completed_at_secs
                    }
                    Some(arena_ladder::PvpChestRule::ElderTwo) => {
                        last_elder_two = completed_at_secs
                    }
                    Some(arena_ladder::PvpChestRule::Legendary) => {
                        last_legendary = completed_at_secs
                    }
                    _ => {}
                }
                cycle_count = cycle_count.saturating_add(1);
                let chest = messages::MatchEndChest {
                    id: next_chest_id.to_string(),
                    tier: award.kind.tier(),
                    level,
                };
                meter_chests.push(chest.clone());
                inventory_chests.push(chest);
                next_chest_id = next_chest_id.saturating_add(1);
            }
            let inventory_stackable_items = promo
                .stackable_items
                .iter()
                .filter_map(|(template, quantity)| {
                    let id = uuid::Uuid::parse_str(template).ok()?;
                    Some(messages::MatchEndStackableItem {
                        item_template_id: (*template).to_string(),
                        count: f
                            .loadout
                            .stackable_counts
                            .get(&id)
                            .copied()
                            .unwrap_or(0)
                            .saturating_add(*quantity),
                    })
                })
                .collect::<Vec<_>>();

            // A new arena's Blades piece(s) (#319), on the card only behind
            // `ARENA_PROMOTION_ITEMS_ON_CARD` (default off). The durable grant in
            // `arena_economy` always happens; when shown, the ids match it.
            let items_on_card = arena_ladder::promotion_items_on_card();
            let inventory_items = arena_ladder::card_promotion_items(
                &promo,
                character_id,
                f.loadout.pvp_season_id,
                &f.loadout.owned_promotion_item_ids,
                items_on_card,
            );
            // Promotion items the durable write grants but this card hides.
            let hidden_promotion_items = !items_on_card
                && !arena_ladder::promotion_items_to_grant(
                    &promo,
                    character_id,
                    f.loadout.pvp_season_id,
                    |id| f.loadout.owned_promotion_item_ids.contains(id),
                )
                .is_empty();

            // `rewardNewLevelArena` stays `{}` unless a rung paid a reward. The
            // populated shape is capture-derived (prod s168 / s460 / s607), not
            // authored: each chest carries the rung's `chest_rarity` as `tier` and the
            // CHARACTER level as `level`, and `characterXp` is always 0 there (the
            // match XP rides the separate `reward` block). s460 proves fixed loot-
            // table items ride as `stackableItems` in this same object.
            //
            // Only the LADDER's rungs: a match whose only crossing is a trophy-track
            // step (#625) leaves the tier at arena 6 level 1 and sends `{}`, as
            // retail does when no tier changes.
            let ladder_promo =
                arena_ladder::promotion_rewards(p.high_water, post_high_water, level);
            let reward_new_level_arena =
                promotion_reward_json(&ladder_promo, &promotion_chests, &inventory_items);

            let wallet_gold = f
                .loadout
                .wallet_gold
                .saturating_add(payout.gold.max(0) as u64)
                .min(i64::MAX as u64) as i64;
            let character_experience = f
                .loadout
                .character_experience
                .saturating_add(payout.character_xp.max(0) as u64);
            let treasury_version = f
                .loadout
                .treasury_version
                .saturating_add(u64::from(!inventory_chests.is_empty()));

            // A match against one of our own bots that this player never played
            // costs them nothing.
            //
            // Policy, set by the owner 2026-09-20: a bug in a human-vs-AI match
            // nulls the result. Cups lost to a fight the player never saw
            // generate a support complaint we do not want and cannot answer,
            // and the opponent is ours, so there is no one to be unfair to.
            //
            // The test is "sent us not one byte during a live round" (#303). `on_c2s` is the only
            // way client bytes reach the engine, so this cannot be true of a
            // player who actually fought — any tap, block or move sets it. It is
            // deliberately NOT a heuristic about damage or rounds: a player can
            // legitimately lose without landing a hit, but cannot legitimately
            // play a whole match in total silence.
            //
            // Only the cups and the win/loss record are voided. Gold and XP are
            // left alone: taking those back turns one complaint into a different
            // one, and they are not what the policy is about.
            let never_arrived = !self.saw_in_round_c2s.get(slot).copied().unwrap_or(true);
            // A test character is treated like an AI copy here too (owner, 2026-11-24).
            let versus_bot = opponent
                .map(|o| {
                    crate::arena::matchmaker::is_bot_loadout(&self.combat.fighters[o].loadout)
                        || is_test_slot[o]
                })
                .unwrap_or(false);
            let void_result = void_ai_match_result(!never_arrived, versus_bot);

            // Arena Gems — owner-approved deviation (#390/#391, 2026-10-16), see
            // `arena_bonus_rewards`. A win or a loss pays; the side that conceded
            // and a voided no-show abandoned the fight and are paid nothing. There
            // is no drawn match: a tiebreak loser is paid as a loss.
            let finish = arena_bonus_rewards::MatchFinish::of(
                is_winner,
                void_result || self.conceded_slot == Some(slot),
            );
            let gems = if unpaid_test_side {
                0
            } else {
                arena_bonus_rewards::match_gems(finish)
            };

            // The every-25th-fight weapon (owner-approved #390/#391), shown on THIS
            // card and granted straight into the backpack (#401) rather than as a
            // claimable gift — only while `ARENA_WEAPON_ON_RESULT_CARD` is on. Only for a
            // finished fight by a real player whose account count is known; the
            // writer re-checks the count and grants exactly this instance. With no
            // card weapon the writer mints the claimable gift (#539).
            let card_weapon = (self.weapon_on_result_card
                && finish.is_finished()
                && !is_bot_slot[slot]
                && !unpaid_test_side
                && crate::arena::arena_fight_gift::weapon_due_on_card(
                    f.loadout.account_arena_fights,
                ))
            .then(|| {
                crate::arena::arena_fight_gift::weapon_instance(
                    uuid::Uuid::new_v4(),
                    crate::arena::arena_fight_gift::unix_now(),
                    // #660: the classes the player ticked, read at queue time.
                    f.loadout.weapon_gift_classes,
                )
            });
            // One backpack mutation, one version bump — whether it carried promotion
            // stackables, the weapon, promotion items (when shown), or several.
            // Promotion items the card hides move only the DATABASE version
            // (`arena_ladder::backpack_bumps`), so this card never claims a
            // version holding items it did not carry (#319).
            let (card_bump, _) = arena_ladder::backpack_bumps(
                !inventory_stackable_items.is_empty()
                    || card_weapon.is_some()
                    || !inventory_items.is_empty(),
                hidden_promotion_items,
            );
            let backpack_version = f.loadout.backpack_version.saturating_add(card_bump);
            let promotion_gems: u64 = promo
                .currencies
                .iter()
                .filter(|(currency, _)| *currency == blades_lib::economy::GEMS.to_string())
                .map(|(_, n)| *n)
                .sum();
            let wallet_gems = (gems + promotion_gems > 0).then(|| {
                f.loadout
                    .wallet_gems
                    .saturating_add(gems)
                    .saturating_add(promotion_gems)
                    .min(i64::MAX as u64) as i64
            });

            // The December Sigil-per-fight (tracker #499): the rule of the Gems
            // above — a finished fight, won or lost — inside the window, or for a
            // rehearsing test character. Priced here once, so the card and the
            // durable credit are one number.
            let sigil = if f.loadout.fight_sigil_rehearsal {
                arena_bonus_rewards::rehearsal_sigil(finish)
            } else {
                arena_bonus_rewards::match_sigil(
                    finish,
                    self.fight_sigil_clock.unwrap_or(completed_at_secs),
                )
            };
            // An arena event (tracker #526): a finished fight against a human,
            // paired inside the window, counts toward the account's event tally.
            // Its Sigil is shown here from the count read at queue time; the
            // writer recounts in the database and credits what that says.
            let versus_human = opponent.is_some() && !versus_bot && !is_bot_slot[slot];
            // Anti-farming (#526 review): an idle or instant-quit fight does not
            // count — BOTH sides must have sent input in a live round, the same
            // "sent input" notion the bot-void rule uses.
            let both_played = !never_arrived
                && opponent.is_some_and(|o| self.saw_in_round_c2s.get(o).copied().unwrap_or(false));
            let event = crate::arena::arena_event::counted_event(
                self.paired_at_secs,
                finish.is_finished() && both_played,
                versus_human,
            );
            let event_sigil = match (event, f.loadout.arena_event_fights) {
                (Some(e), Some(before)) => e.sigils_for_fight(before + 1),
                _ => 0,
            };
            let card_sigil = sigil.saturating_add(event_sigil);
            let wallet_sigil = (card_sigil > 0).then(|| {
                f.loadout
                    .wallet_sigil
                    .saturating_add(card_sigil)
                    .min(i64::MAX as u64) as i64
            });

            let reward = messages::MatchEndReward {
                gold: payout.gold,
                character_xp: payout.character_xp,
                wallet_gold,
                gems: gems as i64,
                wallet_gems,
                sigil: card_sigil as i64,
                wallet_sigil,
                character_experience,
                backpack_version,
                treasury_version,
                inventory_stackable_items,
                inventory_items,
                inventory_chests,
                reward_chests: meter_chests,
                reward_items: card_weapon.iter().cloned().collect(),
                pvp_trophies: post_trophies,
                matchmaking_pvp_trophies: post_high_water,
                challenge_rank: p.challenge_rank.max(1),
                pvp_chest_meter: post_meter,
                pvp_winning_streak: post_streak,
                number_pvp_match_played: p.matches_played + i64::from(!unpaid_test_side),
                highest_arena_reached: tier.arena as u64,
                highest_level_arena_reached: tier.level as u64,
                reward_new_level_arena,
            };

            let rj = messages::results_json(
                &f.loadout.character_uuid,
                &f.loadout.profile_character_json,
                &f.loadout.profile_equipped_json,
                &reward,
                f.loadout.current_request_index,
            );
            // The victory card's OPPONENT-row cup count (op49 propId 16) — this
            // recipient's opponent's own post-match trophies, from the pre-pass
            // above. Falls back to this slot's own post_trophies only in the
            // degenerate no-opponent case (matches `opponent_trophies` above).
            let opponent_post_trophies = opponent
                .map(|o| post_trophies_by_slot[o])
                .unwrap_or(post_trophies);
            let frame = messages::match_end_match(
                self.combat.match_net_object_id,
                &round_results,
                &winner_uuid,
                card_loser_uuid,
                MATCH_END_RESULT_CODE,
                &rj,
                opponent_post_trophies,
                card_ending,
            );
            info!(
                "combat: op49 MatchEndMatchMsg → slot {slot} ({}, L{level} {rounds_won}-{rounds_lost}), \
                 ResultsJSON {} B (gold {}, xp {}, trophies {} → {} [{:+}], opponent cups {}, meter {}, arena {}/{}{})",
                if is_winner { "winner" } else { "loser" },
                rj.len(),
                reward.gold,
                reward.character_xp,
                p.trophies,
                post_trophies,
                trophy_delta,
                opponent_post_trophies,
                post_meter,
                tier.arena,
                tier.level,
                if promo.is_empty() {
                    String::new()
                } else {
                    format!(
                        ", PROMOTED +{} chest(s), {} stackable(s)",
                        promo.chests.len(),
                        promo.stackable_items.iter().map(|(_, n)| n).sum::<u64>()
                    )
                },
            );
            if !reward.inventory_items.is_empty() {
                info!(
                    "combat: op49 slot {slot} card promotion item(s) in inventory.backpack.items {:?} \
                     (ARENA_PROMOTION_ITEMS_ON_CARD)",
                    reward
                        .inventory_items
                        .iter()
                        .map(|i| (i.id, i.item.item_template_id))
                        .collect::<Vec<_>>()
                );
            }
            if !reward.reward_chests.is_empty() || card_weapon.is_some() {
                info!(
                    "combat: op49 slot {slot} card rewards — meter chest(s) {:?}{}",
                    reward
                        .reward_chests
                        .iter()
                        .map(|c| (&c.id, c.tier))
                        .collect::<Vec<_>>(),
                    card_weapon
                        .as_ref()
                        .map(|w| format!(
                            ", fight-gift weapon {} ({}) at account fight #{}",
                            w.id,
                            w.item.item_template_id,
                            f.loadout.account_arena_fights.unwrap_or(0) + 1
                        ))
                        .unwrap_or_default(),
                );
            }
            out.push((slot, frame));

            if void_result {
                log::warn!(
                    "arena: voiding result for slot {slot} in {:?} — no c2s in any live round against a bot; \
                     cups and W/L not recorded (trophy_delta would have been {trophy_delta})",
                    game_session_id
                );
            }

            // Persist — but NEVER for the bot's own side.
            //
            // The old comment here said "a bot / starter loadout has no character
            // uuid to write to". That is true only of the `starter()` fallback. A
            // real bot is deliberately built FROM a player's character, because
            // without a complete loadout the client hangs at "Connecting" (see
            // `pick_bot_loadout`) — so it does have a uuid, and every solo match
            // was paying that player gold, XP, a chest meter and CUPS for a fight
            // their owner never played.
            //
            // Measured on production 2026-09-22: LagorPing had climbed to 160
            // trophies on three "wins", having never once launched the game. The
            // human lost those same three matches. Trophies drive the matchmaking
            // bracket, so this also quietly moved people up the ladder.
            //
            // `is_bot_loadout` is the same predicate the void-result rule above
            // already trusts for the opponent, and `mark_loadout_as_bot` is applied
            // on every bot path through a wrapper precisely so it cannot be missed.
            // Nor the (TST) side while `TEST_SIDE_EARNS_ARENA_REWARDS` is off.
            let character_id = match uuid::Uuid::parse_str(&f.loadout.character_uuid) {
                Ok(id)
                    if !crate::arena::matchmaker::is_bot_loadout(&f.loadout)
                        && !unpaid_test_side =>
                {
                    Some(id)
                }
                Ok(_) => {
                    log::debug!(
                        "arena economy: slot {slot} ({}) unpaid (bot or TST)",
                        f.loadout.display_name,
                    );
                    None
                }
                // `starter()` and the offline harness carry no uuid at all.
                Err(_) => None,
            };
            if let Some(character_id) = character_id {
                arena_economy::record(MatchEconomyOutcome {
                    character_id,
                    game_session_id,
                    level,
                    gold: payout.gold,
                    character_xp: payout.character_xp,
                    gems: gems as i64,
                    sigil: sigil as i64,
                    event_paired_at_secs: event.map(|_| self.paired_at_secs),
                    weapon_class: f.loadout.weapon_template.map(|w| w.weapon_class as u8),
                    finished_fight: finish.is_finished(),
                    card_weapon: card_weapon.clone(),
                    trophy_delta: if void_result { 0 } else { trophy_delta },
                    classic_trophy_delta: if void_result { 0 } else { classic_trophy_delta },
                    rounds_won,
                    rounds_lost,
                    win: is_winner && !void_result,
                    completed_at_secs,
                    opponent_character_id: opponent.and_then(|o| {
                        uuid::Uuid::parse_str(&self.combat.fighters[o].loadout.character_uuid).ok()
                    }),
                    h2h: h2h_match,
                    hide_helmet: self.reported_hide_helmet(slot),
                    consumables_used: f
                        .consumed_this_match
                        .iter()
                        .filter_map(|(item, n)| {
                            uuid::Uuid::parse_str(item)
                                .ok()
                                .map(|id| (id, u64::from(*n)))
                        })
                        .collect(),
                    realm: self.ranking.realm,
                });
            }
        }
    }

    /// op21 `PlayerWelcome` to each viewer's OWN Player object — the FIRST
    /// carrier-0x36 user-message of the round-start (retail s506). The client's
    /// `PvpPlayer` needs this to enter the user-message / loadout-upload phase;
    /// without it `NetObjectModule.OnUserMessage` never fires and the client hangs
    /// at "Connecting…" after ACKing the spawns. Sent ONLY to the viewer about its
    /// own (Authority) player object. [diffed live 2026-06-19 vs s506: the missing message.]
    fn broadcast_welcome(&self, out: &mut Vec<(usize, Vec<u8>)>) {
        for viewer in 0..self.combat.fighters.len() {
            let player_obj = self.combat.fighters[viewer].player_net_object_id;
            // p4: a small per-player arena-state byte (s506 observed 20/21, semantics
            // unconfirmed and not the gate). Use the documented default constant.
            out.push((viewer, messages::player_welcome(player_obj, 20)));
        }
    }

    /// op54-small per-avatar stat/HP word (full at round-start) — finalizes each
    /// actor's health on the client. [s486 round-start]
    fn broadcast_stat_updates(&self, out: &mut Vec<(usize, Vec<u8>)>) {
        for viewer in 0..self.combat.fighters.len() {
            for actor in &self.combat.fighters {
                out.push((viewer, messages::stat_update(actor.net_object_id)));
            }
        }
    }

    /// Start a fresh exactly-once profile-relay ledger for this between-round walk.
    /// `combat.round` still names the round that just ended until InRound is emitted,
    /// so it is a stable and unique epoch for the whole walk.
    fn prepare_interround_profile_relay(&mut self) {
        if self.interround_profile_round == Some(self.combat.round) {
            return;
        }
        self.interround_profile_round = Some(self.combat.round);
        self.interround_profiles_sent.fill(false);
    }

    fn mark_interround_profile_sent(&mut self, actor_slot: usize) {
        self.prepare_interround_profile_relay();
        if let Some(sent) = self.interround_profiles_sent.get_mut(actor_slot) {
            *sent = true;
        }
    }

    /// Relay one fighter's profile at most once during a between-round walk. The
    /// automatic SynchronizingLoadout fallback and the client's op36 use this same
    /// ledger, so a normal two-player transition cannot rebuild each opponent twice.
    fn broadcast_interround_profile_once(
        &mut self,
        out: &mut Vec<(usize, Vec<u8>)>,
        actor_slot: usize,
    ) -> usize {
        self.prepare_interround_profile_relay();
        if self
            .interround_profiles_sent
            .get(actor_slot)
            .copied()
            .unwrap_or(true)
        {
            return 0;
        }
        self.interround_profiles_sent[actor_slot] = true;
        let before = out.len();
        self.broadcast_profile_of(out, actor_slot);
        out.len() - before
    }

    fn broadcast_missing_interround_profiles(&mut self, out: &mut Vec<(usize, Vec<u8>)>) {
        for actor_slot in 0..self.combat.fighters.len() {
            self.broadcast_interround_profile_once(out, actor_slot);
        }
    }

    /// Tracker #568 diagnostic: log a client's own HideHelmet report (op20 on connect,
    /// op61 between rounds) with the value already held and whether the round-start
    /// profile has gone out, so a round-1-only helmet can be traced. No behaviour change.
    fn log_hide_helmet_report(&self, slot: usize, op: &str, hide: bool) {
        let (actor, held) = self
            .combat
            .fighters
            .get(slot)
            .map(|f| (f.loadout.display_name.as_str(), f.loadout.hide_helmet))
            .unwrap_or(("?", false));
        info!(
            "arena timing: gsid={} slot={slot} actor={actor} hide_helmet_report={op} value={hide} \
             held={held} round_start_profile_sent={}",
            self.combat.game_session_id, self.round_start_actors_sent
        );
    }

    /// `slot`'s HideHelmet as its client reported it this match, or `None` if it sent
    /// no op20/op61. What the economy writer remembers on the character (#568).
    fn reported_hide_helmet(&self, slot: usize) -> Option<bool> {
        let reported = self
            .hide_helmet_reported
            .get(slot)
            .copied()
            .unwrap_or(false);
        let f = self.combat.fighters.get(slot)?;
        reported.then_some(f.loadout.hide_helmet)
    }

    /// Record `slot`'s own HideHelmet toggle (op20 or op61). Returns whether it
    /// changed, i.e. whether a profile already sent to the opponent is now stale.
    fn set_hide_helmet(&mut self, slot: usize, hide: bool) -> bool {
        if let Some(reported) = self.hide_helmet_reported.get_mut(slot) {
            *reported = true;
        }
        match self.combat.fighters.get_mut(slot) {
            Some(f) if f.loadout.hide_helmet != hide => {
                f.loadout.hide_helmet = hide;
                true
            }
            _ => false,
        }
    }

    /// Send ONE fighter's op54 PROFILE to every OTHER fighter — the per-actor half of
    /// [`Self::broadcast_round_start_actors`], split out so the between-rounds
    /// `PlayerLoadoutReady`(op36) path can refresh a single player's profile without
    /// re-sending both. Same opponent-only rule and same empty-profile skip: a client is
    /// never sent its own profile, and a fighter with no profile JSON (bot / starter
    /// loadout) is skipped.
    fn broadcast_profile_of(&self, out: &mut Vec<(usize, Vec<u8>)>, actor_slot: usize) {
        let Some(actor) = self.combat.fighters.get(actor_slot) else {
            return;
        };
        if actor.loadout.profile_character_json.is_empty() {
            return;
        }
        let frame = messages::player_profile(
            actor.player_net_object_id,
            &actor.loadout.profile_equipped_json,
            &actor.loadout.profile_character_json,
            actor.loadout.hide_helmet,
        );
        for viewer in 0..self.combat.fighters.len() {
            if viewer == actor_slot {
                continue; // never send a client its OWN profile (retail: opponent-only)
            }
            out.push((viewer, frame.clone()));
        }
    }

    /// Broadcast each fighter's CURRENT op65 `PlayerStatsUpdate` (packed
    /// Health/Stamina/Magicka + seq) to every viewer.
    ///
    /// Unlike [`Self::broadcast_stat_updates`] — which sends the hard-coded full-pool
    /// round-start word — this reads the live `Fighter` pools, so it is safe to call at
    /// any point in a match. It exists for the between-rounds HP reset: the reset
    /// restored both fighters to full server-side but told the client nothing, so round 2
    /// opened with the health bars still showing the last frame of round 1 (one fighter
    /// at zero). The op65 pair is the only frame that moves those bars.
    fn broadcast_current_stats(&self, out: &mut Vec<(usize, Vec<u8>)>) {
        for actor in &self.combat.fighters {
            // propId 5 is `_pvpOtherActorStats` — the OPPONENT of the avatar named at
            // propId 0, the same pairing `receive_damage` and the regen tick use. It
            // must NOT be the placeholder `1`: that decodes to health 0 / stamina 0 /
            // magicka 0, which would make this between-rounds reset announce the
            // opponent's bars as EMPTY at the top of round 2 — the very symptom this
            // broadcast exists to clear. `packed_stats()` is a pure read and does not
            // bump the opponent's own `stats_seq`.
            let other_packed = self
                .combat
                .fighters
                .get(actor.arena_target)
                .map(|o| o.packed_stats())
                .unwrap_or_else(|| actor.packed_stats());
            let frame = messages::player_stats_update(
                actor.net_object_id,
                actor.packed_stats(),
                other_packed,
            );
            for viewer in 0..self.combat.fighters.len() {
                out.push((viewer, frame.clone()));
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn phase(&self) -> FlowState {
        self.combat.phase
    }

    /// Test-only: the current replicated `MatchState` on the Match net object.
    #[cfg(test)]
    pub(crate) fn match_state_for_test(&self) -> MatchState {
        self.combat.match_state
    }

    /// Test-only: force the DEBUG-HOLD flag without touching the process env (which
    /// no test mutates). Mirrors `ARENA_DEBUG_HOLD` being set at construction.
    #[cfg(test)]
    pub(crate) fn set_debug_hold(&mut self, hold: bool) {
        self.debug_hold = hold;
        self.debug_hold_expires_at = None;
    }

    fn debug_hold_active(&self, now: Instant) -> bool {
        self.debug_hold
            && self
                .debug_hold_expires_at
                .map(|expires_at| now < expires_at)
                .unwrap_or(true)
    }

    #[cfg(test)]
    pub(crate) fn fighter_health(&self, slot: usize) -> u32 {
        self.combat.fighters[slot].health
    }

    #[cfg(test)]
    pub(crate) fn fighter_max_health(&self, slot: usize) -> u32 {
        self.combat.fighters[slot].max_health
    }

    /// The Avatar net-object id a slot's state-change frames are addressed to — the
    /// value at propId 0. Tests use it to tell "my own avatar's frames" apart from
    /// "the opponent's", which is the whole distinction the enemy-swing animation
    /// depends on.
    #[cfg(test)]
    pub(crate) fn fighter_avatar_id(&self, slot: usize) -> i32 {
        self.combat.fighters[slot].net_object_id
    }
}

#[cfg(test)]
pub(in crate::arena::combat) mod tests {

    /// Report #113: one player's Ready ended the between-rounds break for BOTH.
    ///
    /// The reporter, describing how retail behaves: "For the break to end and the
    /// fight to continue, either the limit is reached or BOTH players have hit the
    /// button signifying they are ready to proceed." His match log bears it out —
    /// slot 0 pressed Ready, slot 1 never did, and the walk advanced anyway, which
    /// is why the break "ended very quickly" while he was still choosing.
    ///
    /// `skip_state_requested` was a single bool, so the first press won.
    #[test]
    fn one_player_ready_does_not_end_a_two_player_break() {
        let now = std::time::Instant::now();
        let mut m = super::MatchInstance::new(2, 2, vec![], now);
        m.skip_state_requested.insert(0);
        assert!(
            !m.take_skip_request(false),
            "one of two players ready must NOT skip the hold"
        );
        m.skip_state_requested.insert(1);
        assert!(
            m.take_skip_request(false),
            "both players ready must skip the hold"
        );
    }

    /// The control that keeps report #24 fixed: a solo/bot match has ONE human
    /// peer, so a single Ready must still skip immediately. A fix that simply
    /// demanded two presses would strand every bot match on the loadout screen
    /// for the full hold.
    #[test]
    fn one_ready_still_skips_in_a_solo_bot_match() {
        let now = std::time::Instant::now();
        // capacity 2 (player + bot) but only 1 real peer — the solo/bot shape.
        let mut m = super::MatchInstance::new(2, 1, vec![], now);
        m.skip_state_requested.insert(0);
        assert!(
            m.take_skip_request(false),
            "the only human peer's Ready must still skip"
        );
    }

    /// The timer still ends the break regardless of who pressed what — the other
    /// half of the reporter's rule, and what stops an idle opponent freezing a
    /// match forever.
    #[test]
    fn the_hold_expiring_ends_the_break_with_nobody_ready() {
        let now = std::time::Instant::now();
        let mut m = super::MatchInstance::new(2, 2, vec![], now);
        assert!(
            m.take_skip_request(true),
            "an elapsed hold advances with no Ready presses at all"
        );
    }

    /// Report #506: a Ready press is a vote for the state it was pressed in. When
    /// that state ended on its TIMER, the partial vote set survived — only a
    /// unanimous skip cleared it — so it carried through the live round into the
    /// next `ChooseLoadout`. Prod (gsid e9514ee0, 2026-11-13): HauDrauf pressed
    /// Ready on the opponent showcase at 10:24:54, his opponent never did, the
    /// showcase timed out; after round 1 the opponent pressed Ready 3 s into the
    /// 20 s loadout screen and the server counted HauDrauf's stale press as the
    /// second vote — "all 2 player(s) pressed Ready, slots [0, 1]" — closing the
    /// screen while he was still choosing.
    #[test]
    fn a_ready_vote_does_not_survive_a_state_that_timed_out() {
        let now = std::time::Instant::now();
        let mut m = super::MatchInstance::new(2, 2, vec![], now);
        m.skip_state_requested.insert(0);
        assert!(
            m.take_skip_request(true),
            "the hold elapsed — the state advances on its timer"
        );
        m.skip_state_requested.insert(1);
        assert!(
            !m.take_skip_request(false),
            "slot 0 pressed Ready in the PREVIOUS state; only slot 1 has readied in this one"
        );
    }

    /// A press must not bank: pressing Ready twice in one state cannot pay for the
    /// next state too. The original code was careful about this and the change
    /// must keep it.
    #[test]
    fn a_ready_press_does_not_bank_for_the_next_state() {
        let now = std::time::Instant::now();
        let mut m = super::MatchInstance::new(2, 2, vec![], now);
        m.skip_state_requested.insert(0);
        m.skip_state_requested.insert(1);
        assert!(
            m.take_skip_request(false),
            "both ready — this state advances"
        );
        assert!(
            !m.take_skip_request(false),
            "the latch is consumed; the NEXT state waits for fresh presses"
        );
    }

    #[test]
    fn crossing_200_puts_transcendent_soul_gems_on_the_match_end_card() {
        let promo = crate::arena::arena_ladder::promotion_rewards(180, 206, 86);
        let chests = vec![super::messages::MatchEndChest {
            id: "14".into(),
            tier: 2,
            level: 86,
        }];
        let value = super::promotion_reward_json(&promo, &chests, &[]);
        assert_eq!(
            value["stackableItems"]["d94bab85-53d5-4c9c-a637-acd94fc66c98"],
            serde_json::json!(3)
        );
        assert_eq!(value["chests"][0]["tier"], serde_json::json!(2));
        assert_eq!(value["chests"][0]["level"], serde_json::json!(86));
        assert_eq!(value["chests"][0]["id"], serde_json::json!("14"));
        assert_eq!(value["characterXp"], serde_json::json!(0));
    }

    /// #297: reaching a new arena pays Gems (500 cups → 50 at level 86). The wallet got
    /// them, but the card's `rewardNewLevelArena` had no `currencies`, so the victory
    /// screen never showed them.
    #[test]
    fn a_new_arena_puts_its_gems_on_the_match_end_card() {
        let promo = crate::arena::arena_ladder::promotion_rewards(499, 500, 86);
        let value = super::promotion_reward_json(&promo, &[], &[]);
        // Retail's 50, doubled by the owner-approved #390/#391 policy.
        assert_eq!(
            value["currencies"]["470c8f58-a8dd-4c07-8c92-843b785e1139"],
            serde_json::json!(100)
        );
    }

    /// CONTROL: a rung without fixed currencies carries no `currencies` key.
    #[test]
    fn a_rung_without_currencies_adds_no_currencies_key() {
        let promo = crate::arena::arena_ladder::promotion_rewards(180, 206, 86);
        assert!(promo.currencies.is_empty(), "precondition");
        let value = super::promotion_reward_json(&promo, &[], &[]);
        assert!(value.get("currencies").is_none());
    }

    /// Tracker #762 / #763: the new-arena reward screen is built from
    /// `rewardNewLevelArena`. It showed the Gems and the Elder chest(s) but never
    /// the Blades piece, because that piece rode only in `inventory.backpack.items`.
    /// The piece the card grants must be listed in the promotion block too, in the
    /// `items` shape the match `reward` block already uses for the #401 weapon.
    #[test]
    fn a_new_arena_puts_its_blades_piece_on_the_reward_screen() {
        let character = uuid::Uuid::from_u128(0x762);
        let season = uuid::Uuid::from_u128(0x3ee6);
        let promo = crate::arena::arena_ladder::promotion_rewards(970, 1025, 73);
        let items = crate::arena::arena_ladder::card_promotion_items(
            &promo,
            character,
            season,
            &Default::default(),
            true,
        );
        assert_eq!(items.len(), 1, "precondition: 1000 grants the Gauntlets");
        let chests = vec![super::messages::MatchEndChest {
            id: "113".into(),
            tier: 4,
            level: 73,
        }];
        let value = super::promotion_reward_json(&promo, &chests, &items);
        let listed = value["items"]
            .as_array()
            .expect("rewardNewLevelArena.items");
        assert_eq!(listed.len(), 1);
        assert_eq!(
            listed[0]["itemTemplateId"],
            serde_json::json!("2e1fd199-7d1e-4ac1-b6a1-c51d3a92389b"),
            "Blades Gauntlets"
        );
        assert_eq!(listed[0]["id"], serde_json::json!(items[0].id.to_string()));
        // The rest of the block is unchanged.
        assert_eq!(value["chests"][0]["tier"], serde_json::json!(4));
        assert!(value["currencies"].is_object());
        assert_eq!(value["characterXp"], serde_json::json!(0));
    }

    /// CONTROL: when the card carries no promotion item (a rung without one, the
    /// switch off, or the piece already owned) there is no `items` key — the
    /// retail shape of every captured promotion.
    #[test]
    fn a_promotion_without_a_card_item_adds_no_items_key() {
        let promo = crate::arena::arena_ladder::promotion_rewards(970, 1025, 73);
        let value = super::promotion_reward_json(&promo, &[], &[]);
        assert!(value.get("items").is_none());
    }

    /// The op51 REMOVE must reach the wire, not just the state layer.
    ///
    /// THE REPORTED BUG (2026-08-22). A player high-blocked a bot, saw it
    /// stunned, and then watched it swing and land hits while still rendered
    /// mid-stun. The actor state returned to Idle over op39; the status layer
    /// was never told the stun ended, because the engine had never sent an op51
    /// with `apply = false` — all 15 emission sites passed `true`.
    ///
    /// This drives a real tick, so it fails if `emit_status_removals` is
    /// computed but not wired into it — which is a distinct bug from the state
    /// diff being wrong, and the state-level tests cannot see it.
    #[test]
    fn a_lapsed_stagger_puts_an_op51_remove_on_the_wire() {
        use crate::arena::combat::state::StatusEffectType;

        let t0 = Instant::now();
        let mut m = MatchInstance::new(2, 2, vec![], t0);
        // `on_tick` is a no-op outside the in-round phase, which is where a
        // stagger can actually happen.
        m.combat.phase = crate::arena::combat::state::FlowState::StateTimeout;

        m.combat.fighters[1].apply_stagger_for(t0, 1.0);

        // Mid-stagger: nothing removed yet.
        let mid = collect_op51(m.on_tick(2, t0 + Duration::from_millis(400)));
        assert!(
            !mid.iter()
                .any(|(apply, eff)| !*apply && *eff == StatusEffectType::Staggered as u8),
            "no remove while the stagger is still running",
        );

        // Past the duration: the remove goes out.
        let after = collect_op51(m.on_tick(2, t0 + Duration::from_millis(1200)));
        assert!(
            after
                .iter()
                .any(|(apply, eff)| !*apply && *eff == StatusEffectType::Staggered as u8),
            "a lapsed stagger must emit op51 Staggered with apply=false; saw {after:?}",
        );
    }

    /// `(apply, effectType)` for every op51 in a tick's output.
    fn collect_op51(out: Vec<(usize, Vec<u8>)>) -> Vec<(bool, u8)> {
        let mut v = Vec::new();
        for (_viewer, frame) in out {
            // marker 0xBE, carrier, then NetData
            let Some(i) = frame.iter().position(|b| *b == 0xBE) else {
                continue;
            };
            if i + 2 >= frame.len() {
                continue;
            }
            let nd = arena_proto::parse_netdata(&frame[i + 2..]);
            if nd.int(3) != Some(51) {
                continue;
            }
            let apply = matches!(
                nd.props.get(&4),
                Some(arena_proto::NetDataValue::Bool(true))
            );
            if let Some(eff) = nd.int(5) {
                v.push((apply, eff as u8));
            }
        }
        v
    }
    use super::super::state::ActorStateType;
    use super::*;

    fn inst(capacity: usize) -> (MatchInstance, Instant) {
        let now = Instant::now();
        // PvP-style: every fighter has a real peer (expected_peers == capacity).
        (MatchInstance::new(capacity, capacity, vec![], now), now)
    }

    /// Total wall-clock the round-start FSM needs to reach the LIVE round from t0:
    /// the spawn-handshake hold + the full round-0 MatchState walk (5→6→7→11→12→13)
    /// + one tick to enter StateTimeout. Computed from the constants so it tracks any
    /// retuning of the progression. (s506: 4s + (0+2+3+12+5)s ≈ 26s.)
    fn setup_to_live() -> Duration {
        let walk: Duration = MATCH_STATE_ROUND0_PROGRESSION
            .iter()
            .map(|(_, hold, _)| *hold)
            .sum();
        SPAWN_HANDSHAKE_HOLD + walk
    }

    /// Drive an existing match `m` from t0 to the LIVE round (StateTimeout) by ticking
    /// at 100 ms across the whole setup window (spawn-handshake hold + the MatchState
    /// walk). `connected` is the peer count to report each tick. Stops on the tick that
    /// first enters StateTimeout and returns THAT instant (`last_heartbeat` is set then)
    /// so callers can continue from the live moment without ticking into the past. One
    /// tick per 100 ms is ≫ enough for the FSM (smallest hold 0s, largest 12s).
    fn drive_to_live(m: &mut MatchInstance, connected: usize, t0: Instant) -> Instant {
        let step = Duration::from_millis(100);
        let total = setup_to_live() + Duration::from_secs(2);
        let n = (total.as_millis() / step.as_millis()) as u32;
        for i in 0..=n {
            let now = t0 + step * i;
            m.on_tick(connected, now);
            if m.phase() == FlowState::StateTimeout {
                return now;
            }
        }
        panic!("drive_to_live did not reach the live round within {total:?}");
    }

    /// A match driven to the LIVE round (StateTimeout): connect → Spawning (spawn
    /// burst) → BackendMatchCreation(5) (after the stagger hold) → the round-0
    /// MatchState walk 6→7→11→12→13 → StateTimeout. Returns the engine, t0, and the
    /// instant the round went live (so heartbeat/combat ticks advance from there).

    /// Swing and advance past the FollowThrough beat so the hit lands.
    ///
    /// Tracker #21: `on_c2s` now commits the swing and the damage arrives on a later
    /// tick, matching the animation the wire already described. These tests advance a
    /// clock rather than relaxing what they assert.
    fn swing(m: &mut MatchInstance, slot: usize, t: Instant) -> Vec<(usize, Vec<u8>)> {
        // BOTH halves: the commit emits the swing's animation frames, the tick emits
        // the damage. Returning only one of them would hide whichever the test is
        // actually about.
        let mut out = m.on_c2s(slot, &[0x84, 0x36], t);
        out.extend(m.on_tick(
            2,
            t + super::super::resolve::FOLLOW_THROUGH_DELAY + Duration::from_millis(1),
        ));
        out
    }

    fn live_inst(capacity: usize) -> (MatchInstance, Instant) {
        let (m, t0, _live) = live_inst_at(capacity);
        (m, t0)
    }

    /// Like [`live_inst`] but also returns the instant the round went live.
    /// `pub(in crate::arena::combat)` so the s506 differential harness can drive a LIVE
    /// round without duplicating the round-start walk.
    pub(in crate::arena::combat) fn live_inst_at(
        capacity: usize,
    ) -> (MatchInstance, Instant, Instant) {
        let now = Instant::now();
        let mut m = MatchInstance::new(capacity, capacity, vec![], now);
        let live = drive_to_live(&mut m, capacity, now);
        (m, now, live)
    }

    #[test]
    fn match_starts_when_all_connected() {
        let (mut m, t0) = inst(2);
        // Only one connected → still Connecting, no output.
        assert!(m.on_tick(1, t0).is_empty());
        assert_eq!(m.phase(), FlowState::Connecting);

        // Both connected → BackendMatchCreated + combat-screen for both avatars,
        // delivered to both players (slots 0 and 1).
        // Both connected → the spawn burst goes out and we enter Spawning; the
        // BackendMatchCreated flow is STAGGERED ~4s later (retail), NOT in this burst.
        let out = m.on_tick(2, t0);
        assert_eq!(m.phase(), FlowState::Spawning);
        assert_eq!(
            out.iter()
                .filter(|(_, b)| b.ends_with(b"BackendMatchCreated"))
                .count(),
            0,
            "BackendMatchCreated must NOT ride the spawn burst (retail staggers it)"
        );
        // Retail-faithful round-start order (s506 obj-123 match): the FIRST burst
        // (Connecting→Spawning) sends per viewer = a Player op50 for BOTH fighters + the
        // single type-54 **Match** net-object op50 (propId5 = WaitingForPlayers, pc 1).
        // The Avatars come LATER (after the Match→InitialPlayerSetup transition, see
        // `match_state_progresses_3_4_5`). So this burst = 2 viewers × (2 Player + 1
        // Match) = 6 op50 (0x32) spawn messages — NO Avatars yet.
        let spawns = out
            .iter()
            .filter(|(_, b)| b.len() >= 2 && b[1] == 0x32)
            .count();
        assert_eq!(
            spawns, 6,
            "op50 = Player(both) + Match per viewer; avatars come after state 3→4"
        );
        // No Avatar (type 56) op50 in the first burst (they ride the 3→4 tick).
        let avatars = out
            .iter()
            .filter(|(_, b)| {
                b.len() >= 3
                    && b[1] == 0x32
                    && arena_proto::parse_netdata(&b[2..]).int(1) == Some(56)
            })
            .count();
        assert_eq!(
            avatars, 0,
            "Avatars are NOT in the WaitingForPlayers spawn burst"
        );
        // The Match spawn carries MatchState=WaitingForPlayers(3) — NOT 5 — so the
        // client enters player binding instead of jumping straight to BackendMatchCreation.
        assert_eq!(
            m.match_state_for_test(),
            crate::arena::combat::state::MatchState::WaitingForPlayers,
            "Match net-object spawns at WaitingForPlayers(3), the binding-gate state"
        );
    }

    /// Reproduction guard (s506 decode): the round-start is STAGGERED — the spawn /
    /// profile burst goes out first, and BackendMatchCreated is announced only ~4s
    /// LATER, never in the same tick as the spawns. Batching them preempts the client's
    /// loadout-upload (PlayerLoadoutReady) handshake → hang at "Connecting".
    #[test]
    fn backend_match_created_is_staggered_after_spawns() {
        let (mut m, t0) = inst(2);
        let burst = m.on_tick(2, t0); // → Spawning
        assert_eq!(m.phase(), FlowState::Spawning);
        assert!(
            burst.iter().any(|(_, b)| b.len() >= 2 && b[1] == 0x32),
            "spawns in the first burst"
        );
        assert!(
            !burst
                .iter()
                .any(|(_, b)| b.ends_with(b"BackendMatchCreated")),
            "BackendMatchCreated must NOT ride the spawn burst"
        );
        // Held right up to the stagger deadline.
        let held = m.on_tick(2, t0 + SPAWN_HANDSHAKE_HOLD - Duration::from_millis(1));
        assert!(
            held.iter()
                .all(|(_, b)| !b.ends_with(b"BackendMatchCreated"))
        );
        assert_eq!(m.phase(), FlowState::Spawning);
        // After the hold: BackendMatchCreated to both players.
        let created = m.on_tick(2, t0 + SPAWN_HANDSHAKE_HOLD);
        assert_eq!(m.phase(), FlowState::BackendMatchCreated);
        assert_eq!(
            created
                .iter()
                .filter(|(_, b)| b.ends_with(b"BackendMatchCreated"))
                .count(),
            2,
            "BackendMatchCreated announced ~4s after the spawns, to both players"
        );
    }

    /// The Match net-object's replicated `MatchState` (propId5) progresses
    /// WaitingForPlayers(3) → InitialPlayerSetup(4) → BackendMatchCreation(5),
    /// mirroring retail s506 obj 123 — instead of the old jump straight to 5. This is
    /// the player-binding gate: the client binds its local/opponent `PvpPlayer` across
    /// states 3/4, so `HasLocalPlayer` only flips when 3 and 4 are seen.
    #[test]
    fn match_state_progresses_3_4_5() {
        use crate::arena::combat::state::MatchState;
        let (mut m, t0) = inst(2);
        // Spawn burst → MatchState spawned at WaitingForPlayers(3).
        m.on_tick(2, t0);
        assert_eq!(m.match_state_for_test(), MatchState::WaitingForPlayers);
        // ~1s later → InitialPlayerSetup(4), delivered as an op55 (0x35) update to both.
        let setup = m.on_tick(2, t0 + MATCH_SETUP_STAGGER);
        assert_eq!(m.match_state_for_test(), MatchState::InitialPlayerSetup);
        let setup_updates = setup
            .iter()
            .filter(|(_, b)| b.len() >= 2 && b[1] == 0x35)
            .count();
        assert_eq!(
            setup_updates, 2,
            "InitialPlayerSetup(4) → op55 update to both viewers"
        );
        // After the stagger hold → BackendMatchCreation(5), again an op55 update.
        let created = m.on_tick(2, t0 + SPAWN_HANDSHAKE_HOLD);
        assert_eq!(m.match_state_for_test(), MatchState::BackendMatchCreation);
        assert!(
            created.iter().any(|(_, b)| b.len() >= 2 && b[1] == 0x35),
            "BackendMatchCreation(5) → op55 Match-object update"
        );
        // …and the op79 stateName "BackendMatchCreated" rides the SAME tick (flow controller).
        assert_eq!(
            created
                .iter()
                .filter(|(_, b)| b.ends_with(b"BackendMatchCreated"))
                .count(),
            2,
        );
    }

    /// Round-start sends each viewer ONLY the opponent's op54 profile, never its own —
    /// retail-faithful (s506). Echoing a client its own profile stalled "Setting up…".
    #[test]
    fn round_start_profile_is_opponent_only() {
        let now = Instant::now();
        // Two fighters that each carry a non-empty profile.
        let mk = |name: &str| {
            let mut l = crate::arena::combat::loadout::starter();
            l.display_name = name.to_string();
            l.profile_equipped_json = r#"{"equippedItems":{}}"#.to_string();
            l.profile_character_json = format!(r#"{{"name":"{name}"}}"#);
            l
        };
        let mut m = MatchInstance::new(2, 2, vec![mk("Alice"), mk("Bob")], now);
        m.on_tick(2, now); // Connecting → Spawning (players + Match spawn; NO profile yet)
        // The profiles ride the Match WaitingForPlayers(3)→InitialPlayerSetup(4) tick
        // (retail order: opponent PROFILE + avatars after state-4), not the first burst.
        let out = m.on_tick(2, now + MATCH_SETUP_STAGGER);
        // op54 PROFILE = carrier 0x36 with NetData propId3 == 35 (the profile gameMessageId);
        // distinct from op54-small stat word (p3=65) and flow states (p3=0x4F).
        let profiles: Vec<&(usize, Vec<u8>)> = out
            .iter()
            .filter(|(_, b)| {
                b.len() > 2
                    && b[1] == 0x36
                    && arena_proto::parse_netdata(&b[2..]).int(3) == Some(35)
            })
            .collect();
        assert_eq!(
            profiles.len(),
            2,
            "exactly one op54 profile per viewer (opponent-only, not self)"
        );
        // viewer 0 must receive slot 1's (Bob's) profile object id, NOT its own (slot 0).
        let p0 = profiles
            .iter()
            .find(|(v, _)| *v == 0)
            .expect("viewer 0 profile");
        assert_eq!(
            arena_proto::parse_netdata(&p0.1[2..]).int(0),
            Some(m.combat.fighters[1].player_net_object_id as i64),
            "viewer 0 receives the OPPONENT's (slot 1) profile, not its own"
        );
    }

    /// Regression for the intermittent Pixel "Setting up…" stall. The June binding
    /// fix documented retail's per-viewer order but its three separate broadcasters
    /// actually grouped both Avatar spawns before the profile. That let the Simulated
    /// Avatar start `SpawnOpponent` before its LoadoutJSON existed. Depending on asset
    /// timing Unity either recovered or parked with a zoomed-out camera and a frozen
    /// opponent. Pin the capture order, including the profile BETWEEN the two avatars.
    #[test]
    fn round_start_interleaves_opponent_profile_before_simulated_avatar() {
        let now = Instant::now();
        let mk = |name: &str, uuid: &str| {
            let mut l = crate::arena::combat::loadout::starter();
            l.display_name = name.to_string();
            l.character_uuid = uuid.to_string();
            l.profile_equipped_json = r#"{"equippedItems":{}}"#.to_string();
            l.profile_character_json = format!(r#"{{"name":"{name}","id":"{uuid}"}}"#);
            l
        };
        let mut m = MatchInstance::new(
            2,
            2,
            vec![
                mk("Alice", "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"),
                mk("Bob", "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb"),
            ],
            now,
        );
        m.on_tick(2, now); // Players + Match at WaitingForPlayers(3).
        let setup = m.on_tick(2, now + MATCH_SETUP_STAGGER);

        for viewer in 0..2 {
            let kinds: Vec<&str> = setup
                .iter()
                .filter(|(target, _)| *target == viewer)
                .filter_map(|(_, frame)| {
                    let nd = arena_proto::parse_netdata(&frame[2..]);
                    match (frame.get(1).copied(), nd.int(1), nd.int(2), nd.int(3)) {
                        (Some(0x35), Some(54), _, _) => Some("match-state"),
                        (Some(0x32), Some(56), Some(3), _) => Some("own-avatar"),
                        (Some(0x36), _, _, Some(35)) => Some("opponent-profile"),
                        (Some(0x32), Some(56), Some(2), _) => Some("opponent-avatar"),
                        (Some(0x36), _, _, Some(65)) => Some("stats"),
                        _ => None,
                    }
                })
                .collect();
            assert_eq!(
                kinds,
                [
                    "match-state",
                    "own-avatar",
                    "opponent-profile",
                    "opponent-avatar",
                    "stats",
                    "stats",
                ],
                "viewer {viewer}: retail s506 requires profile delivery before the Simulated Avatar spawn",
            );
        }
    }

    /// A player's hide-helmet toggle must reach the OPPONENT's client.
    ///
    /// The flag is a client-side avatar setting (`CharacterSetting.HideHelmet`); the
    /// only way the opponent learns it is `OpponentLoadoutMessage.HideHelmet`, which
    /// rides the op54 profile at propId 6. The client reports its own value in a c2s
    /// op61 (capture-proven non-constant: true in retail s506/s615/s616, and true in
    /// our own session 994 — the match where the owner saw simi still wearing a helmet
    /// that simi had hidden).
    ///
    /// Before the fix `player_profile` hardcoded `.bool(6, false)`, so every opponent
    /// rendered with their helmet on. Reverting that hardcode turns this test RED.
    /// A c2s op20 `PlayerInfo` in the retail shape (s506/s615/s616): Player obj,
    /// role Autonomous, gmid 20, identity strings, p20 Bool HideHelmet.
    fn op20_player_info(player_obj: i32, name: &str, hide_helmet: bool) -> Vec<u8> {
        let mut w = arena_proto::NetDataWriter::new();
        w.int(0, player_obj)
            .byte(1, 57)
            .byte(2, 3)
            .byte(3, 20)
            .string(4, name)
            .string(5, "38c987fd-c42b-4ea6-b869-c8d4c03055f9")
            .string(6, "psess-a02cc6d2-4f68-6cb6-6599-05c28c5ed98e")
            .string(7, "token")
            .string(10, "1.31.0.3481802.17285707")
            .byte(12, 11)
            .int(13, 1008)
            .int(14, 2131)
            .byte(15, 1)
            .int(16, 86)
            .int(17, 78)
            .bool(20, hide_helmet)
            .string(21, "9e33d31d-8fa6-4809-8f88-9c8dc5d65f3f");
        messages::frame_for_test(w.finish())
    }

    /// Report #508: "many players wear their helmet in round 1 but not in round 2".
    ///
    /// The client reports HideHelmet twice: in its op20 `PlayerInfo` on connect
    /// (propId 20), and in op61 — which it sends only at the between-rounds
    /// `AwaitingClientBackendSynchronization` state. We read only op61, so the
    /// round-START profile always said "helmet on", and the op61 at the first round
    /// transition flipped it off for round 2. The op20 value must reach the round-1
    /// profile. Removing the op20 read turns this RED.
    /// The same op20 in the FLAT shape the live client sends (byte 1 = 20, the GMID
    /// as the carrier byte) — the shape `match_registry::carries_player_session_id`
    /// binds slots from. Tracker #568: only the carrier-0x36 shape was read.
    fn op20_player_info_flat(player_obj: i32, name: &str, hide_helmet: bool) -> Vec<u8> {
        let mut f = op20_player_info(player_obj, name, hide_helmet);
        f[1] = 20;
        f
    }

    /// #568: prod logged 0 op20 HideHelmet reports and 619 op61 ones; a flat op20 must
    /// put the flag into the ROUND-1 profile, so a helmet-hider is bare in round 1.
    #[test]
    fn flat_op20_puts_hide_helmet_into_the_round_one_profile() {
        let now = Instant::now();
        let mk = |name: &str| {
            let mut l = crate::arena::combat::loadout::starter();
            l.display_name = name.to_string();
            l.profile_equipped_json = r#"{"equippedItems":{}}"#.to_string();
            l.profile_character_json = format!(r#"{{"name":"{name}"}}"#);
            l
        };
        let is_profile = |b: &[u8]| {
            b.len() > 2 && b[1] == 0x36 && arena_proto::parse_netdata(&b[2..]).int(3) == Some(35)
        };
        let mut m = MatchInstance::new(2, 2, vec![mk("Alice"), mk("Bob")], now);
        let bob_obj = m.combat.fighters[1].player_net_object_id;
        let alice_obj = m.combat.fighters[0].player_net_object_id;
        m.on_c2s(1, &op20_player_info_flat(bob_obj, "Bob", true), now);
        m.on_c2s(0, &op20_player_info_flat(alice_obj, "Alice", false), now);
        m.on_tick(2, now);
        let setup = m.on_tick(2, now + MATCH_SETUP_STAGGER);
        let to_alice = setup
            .iter()
            .find(|(v, b)| *v == 0 && is_profile(b))
            .expect("round-start profile of Bob to Alice");
        assert_eq!(
            arena_proto::parse_netdata(&to_alice.1[2..]).int(6),
            Some(1),
            "round 1: Alice must see Bob WITHOUT a helmet (flat op20)"
        );
    }

    /// #568: the live client never sends op20 (it rides the Control object we do not
    /// spawn, tracker #35), so the op61 value is what gets remembered for the next
    /// match. A slot that reported nothing must stay `None`: echoing the seeded value
    /// back would be harmless, but echoing a default `false` would erase a real one.
    #[test]
    fn only_a_reported_hide_helmet_is_remembered_for_the_next_match() {
        let (mut m, t) = profiled_live_inst();
        m.combat.fighters[1].loadout.hide_helmet = true; // seeded from the character row
        assert_eq!(m.reported_hide_helmet(0), None);
        assert_eq!(
            m.reported_hide_helmet(1),
            None,
            "a seeded value is not a report"
        );
        let obj = m.combat.fighters[0].player_net_object_id;
        m.on_c2s(
            0,
            &messages::loadout_client_backend_synchronized(obj, NetRole::Autonomous, true),
            t,
        );
        assert_eq!(m.reported_hide_helmet(0), Some(true));
        m.on_c2s(
            0,
            &messages::loadout_client_backend_synchronized(obj, NetRole::Autonomous, false),
            t,
        );
        assert_eq!(
            m.reported_hide_helmet(0),
            Some(false),
            "the latest report wins"
        );
        assert_eq!(m.reported_hide_helmet(1), None);
    }

    #[test]
    fn round_one_profile_carries_hide_helmet_from_player_info() {
        let now = Instant::now();
        let mk = |name: &str| {
            let mut l = crate::arena::combat::loadout::starter();
            l.display_name = name.to_string();
            l.profile_equipped_json = r#"{"equippedItems":{}}"#.to_string();
            l.profile_character_json = format!(r#"{{"name":"{name}"}}"#);
            l
        };
        let is_profile = |b: &[u8]| {
            b.len() > 2 && b[1] == 0x36 && arena_proto::parse_netdata(&b[2..]).int(3) == Some(35)
        };
        let mut m = MatchInstance::new(2, 2, vec![mk("Alice"), mk("Bob")], now);
        // Both clients connect and send PlayerInfo; Bob hides his helmet.
        let bob_obj = m.combat.fighters[1].player_net_object_id;
        let alice_obj = m.combat.fighters[0].player_net_object_id;
        let early = m.on_c2s(1, &op20_player_info(bob_obj, "Bob", true), now);
        m.on_c2s(0, &op20_player_info(alice_obj, "Alice", false), now);
        assert!(
            !early.iter().any(|(_, b)| is_profile(b)),
            "op20 before the round-start burst must not send a profile early"
        );

        m.on_tick(2, now);
        let setup = m.on_tick(2, now + MATCH_SETUP_STAGGER);
        let to_alice = setup
            .iter()
            .find(|(v, b)| *v == 0 && is_profile(b))
            .expect("round-start profile of Bob to Alice");
        assert_eq!(
            arena_proto::parse_netdata(&to_alice.1[2..]).int(6),
            Some(1),
            "round 1: Alice must see Bob WITHOUT a helmet"
        );
        let to_bob = setup
            .iter()
            .find(|(v, b)| *v == 1 && is_profile(b))
            .expect("round-start profile of Alice to Bob");
        assert_eq!(
            arena_proto::parse_netdata(&to_bob.1[2..]).int(6),
            Some(0),
            "Alice keeps her helmet"
        );

        // Round transition: Bob's op61 repeats the same value — no flip, no resend.
        let op61 = messages::loadout_client_backend_synchronized(
            bob_obj,
            crate::arena::combat::state::NetRole::Autonomous,
            true,
        );
        let out = m.on_c2s(1, &op61, now + MATCH_SETUP_STAGGER);
        assert!(
            !out.iter().any(|(_, b)| is_profile(b)),
            "an unchanged op61 is not a change"
        );
    }

    #[test]
    fn player_info_hide_helmet_reads_prop_20() {
        assert_eq!(
            messages::player_info_hide_helmet(&op20_player_info(115, "Flappety", true)),
            Some(true)
        );
        assert_eq!(
            messages::player_info_hide_helmet(&op20_player_info(115, "Taheen", false)),
            Some(false)
        );
        let op61 = messages::loadout_client_backend_synchronized(
            115,
            crate::arena::combat::state::NetRole::Autonomous,
            true,
        );
        assert_eq!(messages::player_info_hide_helmet(&op61), None);
    }

    #[test]
    fn profile_relays_the_senders_hide_helmet() {
        let now = Instant::now();
        let mk = |name: &str| {
            let mut l = crate::arena::combat::loadout::starter();
            l.display_name = name.to_string();
            l.profile_equipped_json = r#"{"equippedItems":{}}"#.to_string();
            l.profile_character_json = format!(r#"{{"name":"{name}"}}"#);
            l
        };
        let is_profile = |b: &[u8]| {
            b.len() > 2 && b[1] == 0x36 && arena_proto::parse_netdata(&b[2..]).int(3) == Some(35)
        };
        let mut m = MatchInstance::new(2, 2, vec![mk("Alice"), mk("Bob")], now);
        m.on_tick(2, now);
        let setup = m.on_tick(2, now + MATCH_SETUP_STAGGER);

        // Baseline: nobody has toggled, so Alice sees Bob WITH a helmet.
        let base = setup
            .iter()
            .find(|(v, b)| *v == 0 && is_profile(b))
            .expect("viewer 0 profile");
        assert_eq!(
            arena_proto::parse_netdata(&base.1[2..]).int(6),
            Some(0),
            "baseline: no toggle reported → p6 false"
        );

        // Bob (slot 1) reports HideHelmet=true, exactly as a retail client does.
        let op61 = messages::loadout_client_backend_synchronized(
            m.combat.fighters[1].player_net_object_id,
            crate::arena::combat::state::NetRole::Autonomous,
            true,
        );
        let out = m.on_c2s(1, &op61, now + MATCH_SETUP_STAGGER);

        let relayed: Vec<&(usize, Vec<u8>)> = out
            .iter()
            .filter(|(v, b)| *v == 0 && is_profile(b))
            .collect();
        assert_eq!(
            relayed.len(),
            1,
            "Bob's toggle re-broadcasts his profile to Alice"
        );
        let nd = arena_proto::parse_netdata(&relayed[0].1[2..]);
        assert_eq!(
            nd.int(0),
            Some(m.combat.fighters[1].player_net_object_id as i64),
            "the re-broadcast profile describes BOB"
        );
        assert_eq!(
            nd.int(6),
            Some(1),
            "p6 HideHelmet=true reaches Alice's client"
        );
        assert!(
            !out.iter().any(|(v, b)| *v == 1 && is_profile(b)),
            "never echo a client its own profile"
        );
    }

    /// DEBUG-GHOST contract (docs/arena-ghost-gap-analysis.md). A **solo-vs-bot**
    /// match (capacity 2, expected_peers 1 — exactly the matchmaker's solo-fallback
    /// shape) emits the OPPONENT's op54 PROFILE (GameMessageId 35) to the lone human
    /// viewer (slot 0) IF AND ONLY IF the 2nd fighter (the bot, slot 1) has a
    /// NON-EMPTY `profile_character_json`:
    ///   - empty slot-1 loadout (today's `starter()` bot)  → ZERO opponent profiles
    ///     (the bug: the profile relay's `is_empty()` guard skips it → the client's
    ///     `OpponentLoadoutReady` never flips → "Connecting…" forever);
    ///   - ghost slot-1 loadout (a real character's profile) → exactly ONE opponent
    ///     profile, addressed to slot 1's player object (the fix: `ARENA_DEBUG_GHOST`
    ///     loads a real char into `loadouts[1]` so this fires).
    /// The op54 PROFILE = carrier 0x36 with NetData propId3 == 35 (vs the op54-small
    /// stat word propId3==65 / the flow-state propId3==0x4F).
    #[test]
    fn solo_fallback_ghost_yields_broadcastable_opponent_profile() {
        let now = Instant::now();
        let is_profile = |b: &[u8]| {
            b.len() > 2 && b[1] == 0x36 && arena_proto::parse_netdata(&b[2..]).int(3) == Some(35)
        };

        // The opponent PROFILE rides the Match WaitingForPlayers(3)→InitialPlayerSetup(4)
        // tick (retail order), not the first Connecting→Spawning burst. So we tick once to
        // enter Spawning, then again at `+MATCH_SETUP_STAGGER` to drive the 3→4 emit.
        // (a) the BUG: solo-fallback with an EMPTY slot-1 (starter) bot. capacity 2 /
        // expected_peers 1 → one human peer is enough to start. No profile goes out.
        let mut buggy = MatchInstance::new(2, 1, vec![], now);
        buggy.on_tick(1, now); // Connecting → Spawning
        let setup = buggy.on_tick(1, now + MATCH_SETUP_STAGGER); // 3→4 (avatars + profiles)
        assert_eq!(
            setup.iter().filter(|(_, b)| is_profile(b)).count(),
            0,
            "empty starter bot → NO opponent profile (reproduces the 'Connecting…' stall)"
        );

        // (b) the FIX: feed slot 1 a real (non-empty-profile) ghost loadout — what
        // `ARENA_DEBUG_GHOST` makes `load_loadout(ghost)` produce. Slot 0 (the human)
        // stays an empty starter; the opponent profile must still broadcast.
        let mut ghost = crate::arena::combat::loadout::starter();
        ghost.display_name = "WolfWalker".into();
        ghost.profile_equipped_json = r#"{"equippedItems":{}}"#.into();
        ghost.profile_character_json = r#"{"name":"WolfWalker","level":89}"#.into();
        let mut fixed = MatchInstance::new(
            2,
            1,
            vec![crate::arena::combat::loadout::starter(), ghost],
            now,
        );
        fixed.on_tick(1, now); // → Spawning
        assert_eq!(fixed.phase(), FlowState::Spawning);
        let setup = fixed.on_tick(1, now + MATCH_SETUP_STAGGER); // 3→4 emit
        let profiles: Vec<&(usize, Vec<u8>)> =
            setup.iter().filter(|(_, b)| is_profile(b)).collect();
        assert_eq!(
            profiles.len(),
            1,
            "ghost slot-1 loadout → exactly ONE op54 opponent profile to the lone viewer"
        );
        // It is addressed to the lone human viewer (slot 0) and carries the OPPONENT's
        // (slot 1) player object id — never the viewer's own object.
        let (viewer, body) = profiles[0];
        assert_eq!(
            *viewer, 0,
            "the profile is delivered to the human viewer (slot 0)"
        );
        assert_eq!(
            arena_proto::parse_netdata(&body[2..]).int(0),
            Some(fixed.combat.fighters[1].player_net_object_id as i64),
            "the profile addresses the OPPONENT (slot 1) player object"
        );
    }

    #[test]
    fn solo_bot_match_starts_on_one_peer_and_bot_attacks() {
        // capacity 2 (player + bot), but only 1 real peer expected → the match must
        // start when that lone peer connects (the bot has no peer), and the bot must
        // auto-swing at the player on the tick (a fight, not a static dummy).
        let now = Instant::now();
        let mut m = MatchInstance::new(2, 1, vec![], now);
        m.on_tick(1, now); // one real peer is enough → Spawning
        assert_eq!(m.phase(), FlowState::Spawning);
        drive_to_live(&mut m, 1, now); // walk the MatchState progression → live round
        assert_eq!(m.phase(), FlowState::StateTimeout);
        let before = m.fighter_health(0);
        // Past the bot's swing cadence, the bot WINDS UP first: it enters Charging and
        // broadcasts gmid 45, and lands the hit ~350 ms later. Retail never charges and
        // swings in the same instant — all 593 decoded swings have a 300-400 ms gap,
        // and collapsing it is what left the opponent's swing with no animation to
        // play. So the swing takes two ticks now, and this test walks both.
        let t = now + setup_to_live() + Duration::from_secs(3);
        let windup = m.on_tick(1, t);
        assert!(
            m.fighter_health(0) == before,
            "the wind-up tick must not deal damage yet"
        );
        assert!(
            windup.iter().any(|(_, b)| {
                b.len() > 2 && arena_proto::parse_netdata(&b[2..]).int(3) == Some(45)
            }),
            "the wind-up tick must broadcast gmid 45 PlayerChargingStateChange"
        );
        // A tick after the wind-up completes → the bot COMMITS its swing; the hit
        // lands on the FollowThrough beat, so a further tick is needed.
        m.on_tick(1, t + Duration::from_millis(400));
        m.on_tick(
            1,
            t + Duration::from_millis(400)
                + super::super::resolve::FOLLOW_THROUGH_DELAY
                + Duration::from_millis(1),
        );
        assert!(
            m.fighter_health(0) < before,
            "bot should damage the player on tick"
        );
    }

    /// THE point of tracker #21: a guard raised AFTER the attacker committed, but
    /// BEFORE the hit lands, still blocks.
    ///
    /// The animation already told the client the hit arrives 50 ms after the swing;
    /// the server applied it at 0 ms. This closes that gap, and it is impossible on
    /// the old code by construction — reverting the deferral fails this on the first
    /// assertion.
    #[test]
    fn a_guard_raised_during_the_swing_still_blocks() {
        let (mut m, t0) = live_inst(2);
        let full = m.fighter_health(1);

        // Reference: the same swing with no guard.
        let (mut open, t_open) = live_inst(2);
        let open_full = open.fighter_health(1);
        swing(&mut open, 0, t_open);
        let open_dealt = open_full - open.fighter_health(1);
        assert!(open_dealt > 0, "the reference hit must land");

        // A commits. Nothing has happened to B yet.
        m.on_c2s(0, &[0x84, 0x36], t0);
        assert_eq!(
            m.fighter_health(1),
            full,
            "damage must NOT be applied at commit — that is the bug being fixed"
        );

        // B raises a Right guard 20 ms later: after the commit, inside the 50 ms.
        let mut block = {
            let mut w = arena_proto::NetDataWriter::new();
            w.int(0, m.combat.fighters[1].player_net_object_id)
                .byte(1, 55)
                .byte(2, 3)
                .byte(3, 41)
                .byte(4, 3); // ActiveSide::Right — the first auto-swing's side
            messages::frame_for_test(w.finish())
        };
        block[0] = 0x84;
        m.on_c2s(1, &block, t0 + Duration::from_millis(20));

        // Let the hit land.
        m.on_tick(
            2,
            t0 + super::super::resolve::FOLLOW_THROUGH_DELAY + Duration::from_millis(1),
        );
        let guarded_dealt = full - m.fighter_health(1);

        assert!(
            guarded_dealt > 0,
            "an optimal block still lets the halved elemental through"
        );
        assert!(
            guarded_dealt < open_dealt / 2,
            "the late-but-in-time guard must have blocked: took {guarded_dealt} vs {open_dealt} unguarded"
        );
    }

    #[test]
    fn advances_to_round_after_hold() {
        // (a) Mid-progression: at +6s into BackendMatchCreation (the MatchState walk
        // takes ~22s) the match is still NOT live — it's walking 6→7→11→12→13.
        let (mut mid, t0) = inst(2);
        mid.on_tick(2, t0); // → Spawning (spawn burst)
        assert_eq!(mid.phase(), FlowState::Spawning);
        let step = Duration::from_millis(100);
        for i in 0..=((SPAWN_HANDSHAKE_HOLD + Duration::from_secs(6)).as_millis() / 100) as u32 {
            mid.on_tick(2, t0 + step * i);
        }
        assert_eq!(
            mid.phase(),
            FlowState::BackendMatchCreated,
            "still walking MatchState, not live yet"
        );

        // (b) The full drive reaches the live round (StateTimeout), round 1, and emits
        // a StateTimeout heartbeat once live.
        let (mut m, _t0b, live) = live_inst_at(2);
        assert_eq!(m.phase(), FlowState::StateTimeout);
        assert_eq!(m.combat.round, 1);
        let out = m.on_tick(2, live + HEARTBEAT);
        assert!(out.iter().any(|(_, b)| b.ends_with(b"StateTimeout")));
    }

    #[test]
    fn heartbeats_on_cadence() {
        let (mut m, _t0, live) = live_inst_at(2); // → StateTimeout (live round)
        // After the cadence elapses (measured from when it actually went live): a
        // StateTimeout heartbeat to both players.
        let out = m.on_tick(2, live + HEARTBEAT);
        assert_eq!(
            out.iter()
                .filter(|(_, b)| b.ends_with(b"StateTimeout"))
                .count(),
            2
        );
    }

    /// Capture-proven (s506): the round-start op58 clock-sync is a CLIENT-INITIATED
    /// request/reply. The client sends c2s op58 `[clock0=0, token]` and BLOCKS at
    /// `AwaitingClientBackendSynchronization` until the server replies op58
    /// `[server_clock_ticks, token]` — echoing the SAME token back to that one
    /// client. `on_c2s` must answer it in the round-start phase (Spawning here), to
    /// the SENDER ONLY, echoing the token verbatim — NOT route it to `resolve`
    /// (which drops everything off StateTimeout) and NOT broadcast.
    #[test]
    fn op58_clock_sync_echoes_client_token() {
        const TOKEN: i64 = 0x08DECC2E11DD1E98u64 as i64; // s506's 2nd player token (981EDD11…)
        let now = Instant::now();
        let mut m = MatchInstance::new(2, 2, vec![], now);
        m.on_tick(2, now); // Connecting → Spawning (round-start burst)
        assert_eq!(
            m.phase(),
            FlowState::Spawning,
            "test drives to the round-start phase"
        );

        // Build the client's c2s op58: two Longs [clock0=0 @propId0, token @propId1].
        // `messages::clock` writes exactly that NetData; patch the marker to the c2s
        // marker 0x84 so the frame mirrors a real client send (byte 0 is not parsed).
        let mut c2s = messages::clock(0, TOKEN);
        c2s[0] = 0x84;
        assert_eq!(c2s[1], 0x3a, "carrier is op58 (0x3a)");

        let out = m.on_c2s(0, &c2s, now);

        // Exactly one reply, to the SENDER (slot 0), carrier op58.
        assert_eq!(
            out.len(),
            1,
            "op58 clock-sync replies to the sender ONLY (not a broadcast)"
        );
        let (target, reply) = &out[0];
        assert_eq!(*target, 0, "reply goes back to the sender");
        assert_eq!(reply[0], messages::MARKER_S2C, "s2c marker 0xBE");
        assert_eq!(reply[1], 0x3a, "reply carrier is op58 (0x3a)");

        // The reply echoes the client's token verbatim at propId 1, and carries a
        // real server clock at propId 0 (a plausible .NET DateTime.Ticks, not 0).
        let nd = arena_proto::parse_netdata(&reply[2..]);
        assert_eq!(
            nd.props.get(&1),
            Some(&arena_proto::NetDataValue::Long(TOKEN)),
            "propId 1 Long == the client's token, echoed verbatim",
        );
        match nd.props.get(&0) {
            Some(&arena_proto::NetDataValue::Long(ticks)) => {
                assert!(
                    ticks > 621_355_968_000_000_000,
                    "propId 0 is a real .NET-ticks server clock"
                );
            }
            other => panic!("propId 0 must be a Long server clock, got {other:?}"),
        }

        // Combat resolution did NOT run (no phantom damage from the handshake frame).
        assert_eq!(
            m.fighter_health(1),
            m.fighter_max_health(1),
            "no damage from a clock-sync"
        );
    }

    /// A malformed c2s op58 (no parseable token) still gets a reply (token 0) — the
    /// server must never panic or silently drop it (that would re-hang the client).
    #[test]
    fn op58_clock_sync_malformed_replies_token_zero() {
        let now = Instant::now();
        let mut m = MatchInstance::new(2, 2, vec![], now);
        m.on_tick(2, now); // → Spawning
        // Carrier 0x3a but a truncated/empty NetData body → no propId 1.
        let out = m.on_c2s(0, &[0x84, 0x3a], now);
        assert_eq!(out.len(), 1, "still exactly one reply to the sender");
        let nd = arena_proto::parse_netdata(&out[0].1[2..]);
        assert_eq!(
            nd.props.get(&1),
            Some(&arena_proto::NetDataValue::Long(0)),
            "malformed token → echo 0 (graceful, never panic)",
        );
    }

    /// Capture-proven (s506 #3523229): the client sends op61
    /// `LoadoutClientBackendSynchronized` c2s at a round transition — even while the
    /// match is LIVE (StateTimeout). The server must treat it as a handshake signal:
    /// NO s2c reply and NO phantom damage (it rides carrier 0x36, the combat-input
    /// carrier, so the pre-fix catch-all `resolve_swing` would have hit the opponent).
    #[test]
    fn op61_loadout_backend_sync_is_handshake_not_a_swing() {
        let (mut m, t0) = live_inst(2); // LIVE round (StateTimeout) — combat resolves here
        let full = m.fighter_health(1);

        // Build the real s506 op61 (Player obj, role Autonomous, HideHelmet), c2s marker.
        let mut op61 = messages::loadout_client_backend_synchronized(
            m.combat.fighters[0].player_net_object_id,
            NetRole::Autonomous,
            true,
        );
        op61[0] = 0x84; // c2s marker (byte 0 is not parsed)

        let out = m.on_c2s(0, &op61, t0);
        assert!(
            out.is_empty(),
            "op61 produces NO s2c (the server never replies to it)"
        );
        assert_eq!(
            m.fighter_health(1),
            full,
            "op61 must NOT damage the opponent (it's not a swing)"
        );
        assert_eq!(
            m.phase(),
            FlowState::StateTimeout,
            "op61 does not change the match phase"
        );
    }

    /// The other carrier-0x36 round-transition handshake frames (op36 PlayerLoadoutReady,
    /// op80 MatchStateChangeAck) likewise never resolve as combat in the live round.
    #[test]
    fn round_transition_handshake_frames_do_no_damage() {
        let (mut m, t0) = live_inst(2);
        let full = m.fighter_health(1);

        // op36 PlayerLoadoutReady (c2s).
        let mut op36 = {
            let mut w = arena_proto::NetDataWriter::new();
            w.int(0, m.combat.fighters[0].player_net_object_id)
                .byte(1, 55)
                .byte(2, 3)
                .byte(3, 36);
            messages::frame_for_test(w.finish())
        };
        op36[0] = 0x84;
        assert!(
            m.on_c2s(0, &op36, t0).is_empty(),
            "op36 PlayerLoadoutReady → no s2c"
        );

        // op80 MatchStateChangeAck (c2s echo).
        let mut op80 =
            messages::match_state_change_ack(m.combat.flow_controller_id, "StateTimeout");
        op80[0] = 0x84;
        assert!(
            m.on_c2s(0, &op80, t0).is_empty(),
            "op80 MatchStateChangeAck → no s2c"
        );

        assert_eq!(
            m.fighter_health(1),
            full,
            "no handshake frame damages the opponent"
        );
    }

    #[test]
    fn combat_input_damages_opponent() {
        let (mut m, t0) = live_inst(2); // → live round (StateTimeout); combat resolves

        // A (slot 0) sends a combat-input (carrier 54) → B (slot 1) takes damage;
        // a ReceiveDamage goes to both target and attacker, AND the swing announces
        // itself as an actor-state change so both clients animate it.
        let out = swing(&mut m, 0, t0);
        let gmids: Vec<i64> = out
            .iter()
            .map(|(_, ud)| {
                assert_eq!(ud[1], 0x36, "carrier 54");
                arena_proto::parse_netdata(&ud[2..])
                    .int(3)
                    .expect("propId 3 GameMessageId")
            })
            .collect();
        let damage: Vec<&(usize, Vec<u8>)> = out
            .iter()
            .filter(|(_, ud)| arena_proto::parse_netdata(&ud[2..]).int(3) == Some(50))
            .collect();
        assert_eq!(
            damage.len(),
            2,
            "ReceiveDamage to both target and attacker: {gmids:?}"
        );
        assert_eq!(
            gmids.iter().filter(|g| **g == 52).count(),
            2,
            "gmid 52 PlayerAutoAttackStateChange to BOTH viewers — the swing animation \
             the client never used to be told about: {gmids:?}"
        );
        // Every viewer sees both frames; nothing is addressed to only the attacker.
        for viewer in 0..2 {
            assert!(
                out.iter().any(|(v, ud)| *v == viewer
                    && arena_proto::parse_netdata(&ud[2..]).int(3) == Some(52)),
                "viewer {viewer} must receive the auto-attack state change"
            );
        }
        // B's RAW HP dropped by the model swing. Starter = L30 **Light** weapon (the new
        // default, not Heavy): base = (heavy_base(7)=120 + QUALITY_BONUS[3]=9) × 0.60 =
        // 77.4 Slashing at combo-0 (the FIRST swing is Right, ×1.0). + a Shock enchant
        // (tier 2 now reads the light weapon-enchant table). The shipped starter
        // components resolve to just over 105 health damage, so the integer pool
        // loses floor(total) = 105 and carries the fractional remainder. The equal
        // Magicka drain is excluded. NO 25% clamp anymore (§4.5):
        // the hit is the honest model value. HP is raw (×3 arena pool); wire is a fraction.
        assert_eq!(
            m.fighter_max_health(1) - m.fighter_health(1),
            105,
            "B raw HP -105 (combo-0 Light swing, un-clamped)"
        );
        if let Some(arena_proto::NetDataValue::ULong(v)) =
            arena_proto::parse_netdata(&damage[0].1[2..]).props.get(&4)
        {
            // Health is bits 20-29 of the stat word = bits 52-61 of the ULong. Reading
            // the low 10 bits of the high half gives MAGICKA, which is the bug this
            // shift replaces. [PackedStats]
            let hp = (v >> super::super::state::PackedStats::HEALTH_SHIFT) & 0x3ff;
            assert!(hp < 1023, "wire health is a fraction below full (got {hp})");
        }

        // A second swing within the cooldown is throttled (no double-hit). It may still
        // carry queued actor-state beats, so assert on DAMAGE, not on emptiness.
        let again = m.on_c2s(0, &[0x84, 0x36], t0);
        assert!(
            !again
                .iter()
                .any(|(_, ud)| arena_proto::parse_netdata(&ud[2..]).int(3) == Some(50)),
            "throttled within cooldown — no second ReceiveDamage"
        );
    }

    /// Swing `attacker` into its opponent (past the swing cooldown each time, from
    /// `start`) until a death fires. Returns `(death_burst, time_of_death)`. Panics if
    /// no death within 40 swings (the cap is generous: clamped hits kill in ≥4).
    fn swing_until_death(
        m: &mut MatchInstance,
        attacker: usize,
        start: Instant,
    ) -> (Vec<(usize, Vec<u8>)>, Instant) {
        let mut t = start;
        for _ in 0..40 {
            t += Duration::from_millis(500);
            let mut out = swing(m, attacker, t);
            // A killing blow's burst is spread over the next ~216 ms (tracker #305):
            // tick once more when it is all due, and hand the test the whole of it.
            if m.phase() != FlowState::StateTimeout {
                t += super::super::resolve::FOLLOW_THROUGH_DELAY
                    + super::super::resolve::ROUND_RESULT_DELAY
                    + Duration::from_millis(2);
                out.extend(m.on_tick(2, t));
            }
            let is_op29 = |b: &[u8]| {
                b.len() > 3
                    && b[1] == 0x36
                    && arena_proto::parse_netdata(&b[2..]).int(3) == Some(29)
            };
            if out.iter().any(|(_, b)| is_op29(b)) {
                return (out, t);
            }
        }
        panic!("attacker {attacker} never killed the opponent within 40 swings");
    }

    // -----------------------------------------------------------------------
    // Report #24 — the inter-round phase. Helpers shared by the tests below.
    // -----------------------------------------------------------------------

    /// One recorded s2c frame from a between-rounds walk, with the time it went out.
    #[derive(Debug, Clone)]
    enum InterRoundFrame {
        /// op55 Match net-object update: `(MatchState propId5, stateTimeoutSeconds propId6)`.
        MatchState(u8, f32),
        /// op79 `MatchStateChangeRequest`: the trigger STRING.
        Flow(String),
        /// op65 `PlayerStatsUpdate`: `(avatar net-object id, health fraction bits)`.
        Stats(i64, u64),
        /// op54 PROFILE (GameMessageId 35): the Player net-object id it describes.
        Profile(i64),
    }

    /// Classify one s2c frame, if it is one of the four the inter-round tests care about.
    fn classify_interround(b: &[u8]) -> Option<InterRoundFrame> {
        if b.len() <= 2 {
            return None;
        }
        let nd = arena_proto::parse_netdata(&b[2..]);
        match b[1] {
            0x35 => {
                let state = nd.int(5)? as u8;
                let timeout = match nd.props.get(&6) {
                    Some(NetDataValue::Float(v)) => *v,
                    _ => return None,
                };
                Some(InterRoundFrame::MatchState(state, timeout))
            }
            0x36 => match nd.int(3) {
                Some(79) => Some(InterRoundFrame::Flow(nd.string(4)?.to_string())),
                Some(65) => {
                    let packed = match nd.props.get(&4) {
                        Some(NetDataValue::ULong(v)) => *v,
                        _ => return None,
                    };
                    let hp = (packed >> super::super::state::PackedStats::HEALTH_SHIFT) & 0x3ff;
                    Some(InterRoundFrame::Stats(nd.int(0)?, hp))
                }
                Some(35) => Some(InterRoundFrame::Profile(nd.int(0)?)),
                _ => None,
            },
            _ => None,
        }
    }

    /// Tick the between-rounds walk at 100 ms until the live round re-opens, recording
    /// every classified frame as `(viewer, frame, elapsed since the walk started)`.
    /// A 100 ms step keeps the dwell measurements tight enough to distinguish a 1 s
    /// window from a 20 s one without argument.
    fn record_interround(
        m: &mut MatchInstance,
        t: Instant,
    ) -> Vec<(usize, InterRoundFrame, Duration)> {
        let budget: Duration = MATCH_STATE_INTERROUND_PROGRESSION
            .iter()
            .map(|(_, h, _)| *h)
            .sum::<Duration>()
            + Duration::from_secs(5);
        let step = Duration::from_millis(100);
        let mut log = Vec::new();
        for i in 1..=(budget.as_millis() / step.as_millis()) as u32 {
            let elapsed = step * i;
            for (viewer, b) in m.on_tick(2, t + elapsed) {
                if let Some(f) = classify_interround(&b) {
                    log.push((viewer, f, elapsed));
                }
            }
            if m.phase() == FlowState::StateTimeout {
                return log;
            }
        }
        panic!("between-rounds walk did not re-enter the live round within {budget:?}");
    }

    /// First time a given `MatchState` was announced (to any viewer), and the
    /// `stateTimeoutSeconds` it announced.
    fn first_state(
        log: &[(usize, InterRoundFrame, Duration)],
        state: MatchState,
    ) -> (Duration, f32) {
        log.iter()
            .find_map(|(_, f, at)| match f {
                InterRoundFrame::MatchState(s, to) if *s == state as u8 => Some((*at, *to)),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{state:?} was never announced in the between-rounds walk"))
    }

    /// A two-fighter match, driven to the live round, whose fighters each carry a
    /// NON-EMPTY op54 PROFILE — required by anything asserting on profile re-broadcast
    /// (`broadcast_profile_of` skips fighters with no profile JSON, so the default
    /// starter-loadout instance would emit nothing and the assertion would be vacuous).
    fn profiled_live_inst() -> (MatchInstance, Instant) {
        let now = Instant::now();
        let mk = |name: &str, uuid: &str| {
            let mut l = crate::arena::combat::loadout::starter();
            l.display_name = name.into();
            l.character_uuid = uuid.into();
            l.profile_equipped_json = r#"{"equippedItems":{}}"#.to_string();
            l.profile_character_json = format!(r#"{{"id":"{uuid}","name":"{name}"}}"#);
            l
        };
        let mut m = MatchInstance::new(
            2,
            2,
            vec![
                mk("Flappety", "38c987fd-c42b-4ea6-b869-c8d4c03055f9"),
                mk("Blank", "1131a037-716c-49cc-b165-32d8ddc14f49"),
            ],
            now,
        );
        let live = drive_to_live(&mut m, 2, now);
        (m, live)
    }

    /// #303: Ivan's client froze after setup. It sent its op55 spawning frames
    /// (every client does, unprompted) and then nothing in any live round, and
    /// the bot won. Those setup frames used to count as "the player spoke", so
    /// the void-an-unplayed-bot-loss rule never fired. Only live-round frames
    /// count now.
    #[test]
    fn setup_frames_alone_do_not_count_as_playing() {
        let now = Instant::now();
        let mut m = MatchInstance::new(2, 1, vec![], now);
        let obj = m.combat.fighters[0].net_object_id;
        m.on_c2s(0, &c2s_handshake(obj, 55), now);
        let live = drive_to_live(&mut m, 1, now);
        assert!(
            !m.saw_in_round_c2s[0],
            "a setup-only client has not played a live round"
        );
        assert!(void_ai_match_result(m.saw_in_round_c2s[0], true));

        // CONTROL: one frame inside the live round and the result stands.
        m.on_c2s(0, &c2s_handshake(obj, 55), live);
        assert!(
            m.saw_in_round_c2s[0],
            "a live-round frame counts as playing"
        );
        assert!(!void_ai_match_result(m.saw_in_round_c2s[0], true));
    }

    /// Build a c2s carrier-0x36 handshake frame with `gmid` at propId 3 on `player_obj`.
    fn c2s_handshake(player_obj: i32, gmid: u8) -> Vec<u8> {
        let mut w = arena_proto::NetDataWriter::new();
        w.int(0, player_obj).byte(1, 55).byte(2, 3).byte(3, gmid);
        let mut f = messages::frame_for_test(w.finish());
        f[0] = 0x84; // c2s marker
        f
    }

    /// **Report #24, part 1 — the decoded retail between-rounds table.**
    ///
    /// Pinned as literals, because the failure mode this guards is not "the walk is
    /// broken" (it ran fine) but "the numbers are invented". Every one of these twelve
    /// values used to be a guess mirrored off the round-0 cadence, and ten of them were
    /// wrong. A test that only drove the state machine passed the whole time.
    #[test]
    fn interround_table_is_the_decoded_retail_table() {
        let want: &[(MatchState, u64, f32)] = &[
            // ChooseLoadout's timeout and dwell (Awaiting's hold) are 22 s, not
            // retail's 20 s: HauDrauf's rule #885, LOADOUT_PHASE_SECS_885.
            (MatchState::ChooseLoadout, 3, 22.0),
            (MatchState::AwaitingClientBackendSynchronization, 22, 10.0),
            (MatchState::SynchronizingLoadout, 1, 15.0),
            (MatchState::OpponentShowcase, 3, 5.0),
            (MatchState::PreRound, 5, 4.0),
            (MatchState::InRound, 4, 120.0),
        ];
        let got: Vec<(MatchState, u64, f32)> = MATCH_STATE_INTERROUND_PROGRESSION
            .iter()
            .map(|&(s, h, t)| (s, h.as_secs(), t))
            .collect();
        assert_eq!(
            got.as_slice(),
            want,
            "s506-decoded between-rounds (state, hold_secs, timeout), + #885"
        );
    }

    /// **Report #24, part 1 (behaviour) — the loadout window is really as wide as the
    /// timeout we announce: 22 s since HauDrauf's rule #885 (retail 20 s).**
    ///
    /// The tester's complaint had two halves that were the same event: "my character
    /// replayed the loadout selection just before the fight" and "there was no chance for
    /// anything between rounds". We announced a 30 s `ChooseLoadout` timeout and then
    /// moved on after 1 s — prod log, his match: `→ ChooseLoadout(8)` at 17:19:50,
    /// `→ AwaitingClientBackendSynchronization(9)` at 17:19:51.
    ///
    /// So this asserts the DWELL (state 8 → state 9), not just that state 8 appeared, and
    /// asserts that the announced timeout is not longer than the dwell — the specific
    /// incoherence of the old table, which promised the client thirty seconds of a screen
    /// it was about to take away.
    #[test]
    fn between_rounds_loadout_window_is_twenty_two_seconds_wide() {
        let (mut m, t0) = live_inst(2);
        let (_death, t) = swing_until_death(&mut m, 0, t0);
        assert_eq!(m.phase(), FlowState::NextState);

        let log = record_interround(&mut m, t);
        let (chose_at, chose_timeout) = first_state(&log, MatchState::ChooseLoadout);
        let (awaiting_at, _) = first_state(&log, MatchState::AwaitingClientBackendSynchronization);
        let dwell = awaiting_at - chose_at;

        assert_eq!(
            chose_timeout, 22.0,
            "ChooseLoadout announces #885's 22.0 s timeout (retail 20.0, was 30.0)"
        );
        assert!(
            dwell >= Duration::from_millis(21_500),
            "the between-rounds loadout screen must stay up ~22s, not flash past: dwell was {dwell:?}"
        );
        assert!(
            dwell <= Duration::from_secs(23),
            "…and must not overshoot #885's 22s either: dwell was {dwell:?}"
        );
        assert!(
            dwell.as_secs_f32() >= chose_timeout - 1.0,
            "we must not announce a {chose_timeout}s timeout and then take the screen away \
             after {dwell:?} — that mismatch IS the reported bug"
        );
    }

    /// **Report #24, part 3 — every inter-round op55 is paired 1:1 with an op79.**
    ///
    /// Retail pairs them in all 866 captured inter-round frames across 44 sessions. We
    /// sent only the 0x35 half: `broadcast_flow` had exactly two reachable triggers
    /// (`BackendMatchCreated`, `StateTimeout`), so `FlowState::NextState` had a wire name
    /// no code path could emit.
    #[test]
    fn every_interround_op55_is_paired_with_an_op79() {
        let (mut m, t0) = live_inst(2);
        let (_death, t) = swing_until_death(&mut m, 0, t0);
        let log = record_interround(&mut m, t);

        for viewer in 0..2 {
            let op55 = log
                .iter()
                .filter(|(v, f, _)| *v == viewer && matches!(f, InterRoundFrame::MatchState(..)))
                .count();
            let op79 = log
                .iter()
                .filter(|(v, f, _)| *v == viewer && matches!(f, InterRoundFrame::Flow(_)))
                .count();
            assert_eq!(
                op55,
                MATCH_STATE_INTERROUND_PROGRESSION.len(),
                "viewer {viewer} gets one op55 per between-rounds state"
            );
            assert_eq!(
                op79, op55,
                "viewer {viewer}: retail pairs EVERY inter-round op55 with an op79 (got {op55} op55, {op79} op79)"
            );
        }
        // …and the trigger is the "NextState" one that was previously unreachable. The
        // last pair hands over to the live round, so that one reads "StateTimeout".
        let triggers: Vec<&str> = log
            .iter()
            .filter(|(v, _, _)| *v == 0)
            .filter_map(|(_, f, _)| match f {
                InterRoundFrame::Flow(s) => Some(s.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            triggers,
            vec![
                "NextState",
                "NextState",
                "NextState",
                "NextState",
                "NextState",
                "StateTimeout"
            ],
            "five op79 \"NextState\" triggers then the live-round handover"
        );
    }

    /// **Report #24, part 2 — c2s op57 `SkipCurrentState` (the "Ready" press) advances
    /// the state instead of vanishing.**
    ///
    /// The tester pressed Ready during the between-rounds window (session 835, gmid 57 at
    /// 17:19:32). Nothing in the tree read GameMessageId 57 — its single occurrence was a
    /// doc-comment listing it as non-combat — so the press did nothing at all.
    ///
    /// The control half matters as much as the test half: the same tick, at the same
    /// instant, WITHOUT the op57 must emit nothing. Otherwise this would pass on a server
    /// that ignored op57 and simply had a short hold.
    /// A Ready press on the VICTORY screen must advance the match-end walk, not be
    /// ignored.
    ///
    /// The match-end walk runs under `FlowState::RoundEnd`, and op57 used to be
    /// honoured only in `BackendMatchCreated | NextState` — so every press between
    /// the result card and the lobby was logged "ignored (no hold-driven walk
    /// running)" and the player waited out all sixteen seconds of timers. Retail took
    /// it: prod session 504 carries eight op57s after its op49 MatchEndMatchMsg.
    #[test]
    fn op57_skips_the_match_end_walk_too() {
        let (mut m, t0) = live_inst(2);

        // Round 1 to slot 0, then round 2 to slot 0 → 2 wins → the terminal walk.
        let (_d1, t1) = swing_until_death(&mut m, 0, t0);
        let (_s1, live2) = drive_interround_to_live(&mut m, t1);
        let (_d2, t2) = swing_until_death(&mut m, 0, live2);
        assert_eq!(m.combat.rounds_won, [2, 0], "slot 0 took the match");
        assert_eq!(
            m.phase(),
            FlowState::RoundEnd,
            "the match-end walk is running"
        );
        assert_eq!(m.match_state_for_test(), MatchState::PostRound);

        // Advance into the walk and stop partway through a dwell.
        let mut now = t2;
        for _ in 0..80 {
            now += Duration::from_millis(100);
            m.on_tick(2, now);
            if m.match_state_for_test() == MatchState::BackendMatchEnd {
                break;
            }
        }
        assert_eq!(
            m.match_state_for_test(),
            MatchState::BackendMatchEnd,
            "the walk reached BackendMatchEnd(17)"
        );

        // CONTROL: mid-dwell nothing advances on its own, so this test can fail.
        now += Duration::from_millis(200);
        let idle = m.on_tick(2, now);
        assert!(
            !idle.iter().any(|(_, b)| matches!(
                classify_interround(b),
                Some(InterRoundFrame::MatchState(..))
            )),
            "control: mid-dwell the walk is quiet"
        );
        assert_eq!(m.match_state_for_test(), MatchState::BackendMatchEnd);

        // The Ready press. BOTH slots, because this fixture is a two-HUMAN match and a
        // hold ends on the timer or when EVERY player has readied (report #113); a
        // solo/bot match has one human peer, so one press is enough there.
        let op57_a = c2s_handshake(m.combat.fighters[0].player_net_object_id, 57);
        let op57_b = c2s_handshake(m.combat.fighters[1].player_net_object_id, 57);
        assert!(
            m.on_c2s(0, &op57_a, now).is_empty(),
            "op57 is a handshake frame — it emits nothing by itself"
        );
        assert!(m.on_c2s(1, &op57_b, now).is_empty());

        // The next tick must now advance instead of waiting out the hold.
        now += Duration::from_millis(100);
        let out = m.on_tick(2, now);
        assert!(
            !out.is_empty(),
            "a Ready press on the victory screen must make the walk emit"
        );
        assert_eq!(
            m.match_state_for_test(),
            MatchState::Victory,
            "BackendMatchEnd(17) → Victory(15): the Ready press skipped the remaining hold"
        );
    }

    /// Report #691: "The Continue button is not pressed after the battle ends."
    ///
    /// Prod (Pogagoga, gsid 6c953666, 2026-11-30): Victory at 00:56:19, his op57 at
    /// :21, :22, :22 — and PostMatch only at :25, on the 6 s timer, because the
    /// walk waited for BOTH players and his opponent never pressed. Retail leaves the
    /// victory screen on one player's Continue (see `take_victory_continue`).
    ///
    /// Two-human fixture, ONE press, from either side. Controls: without the press the
    /// screen holds, and a press on PostMatch still does not cut its 5 s short.
    #[test]
    fn one_players_continue_leaves_the_victory_screen() {
        for presser in [0usize, 1] {
            let (mut m, t0) = live_inst(2);
            let (_d1, t1) = swing_until_death(&mut m, 0, t0);
            let (_s1, live2) = drive_interround_to_live(&mut m, t1);
            let (_d2, t2) = swing_until_death(&mut m, 0, live2);
            assert_eq!(m.combat.rounds_won, [2, 0], "slot 0 took the match");

            let mut now = t2;
            for _ in 0..120 {
                now += Duration::from_millis(100);
                m.on_tick(2, now);
                if m.match_state_for_test() == MatchState::Victory {
                    break;
                }
            }
            assert_eq!(m.match_state_for_test(), MatchState::Victory);

            // CONTROL: 2 s into the 6 s dwell, nothing moves by itself.
            now += Duration::from_secs(2);
            m.on_tick(2, now);
            assert_eq!(
                m.match_state_for_test(),
                MatchState::Victory,
                "control: the victory screen holds without a press"
            );

            let op57 = c2s_handshake(m.combat.fighters[presser].player_net_object_id, 57);
            assert!(m.on_c2s(presser, &op57, now).is_empty());
            now += Duration::from_millis(100);
            m.on_tick(2, now);
            assert_eq!(
                m.match_state_for_test(),
                MatchState::PostMatch,
                "slot {presser}'s Continue alone must leave Victory(15)"
            );

            // PostMatch → Disconnecting is a fixed 5 s in retail (78/78): one press
            // there does not skip it.
            assert!(m.on_c2s(presser, &op57, now).is_empty());
            now += Duration::from_millis(100);
            m.on_tick(2, now);
            assert_eq!(
                m.match_state_for_test(),
                MatchState::PostMatch,
                "one press on PostMatch must not cut its hold short"
            );
        }
    }

    #[test]
    fn op57_skip_current_state_advances_the_pending_state() {
        let (mut m, t0) = live_inst(2);
        let (_death, t) = swing_until_death(&mut m, 0, t0);
        assert_eq!(m.phase(), FlowState::NextState);

        // Walk to ChooseLoadout(8) — 3 s in — then park mid-way through its 22 s dwell.
        let mut now = t;
        for _ in 0..40 {
            now += Duration::from_millis(100);
            m.on_tick(2, now);
            if m.match_state_for_test() == MatchState::ChooseLoadout {
                break;
            }
        }
        assert_eq!(
            m.match_state_for_test(),
            MatchState::ChooseLoadout,
            "the walk reached the loadout screen"
        );
        now += Duration::from_secs(5); // 5 s into a 22 s dwell — nowhere near the hold

        // CONTROL: without a Ready press this tick is silent (the hold has 17 s to run).
        let idle = m.on_tick(2, now);
        assert!(
            !idle.iter().any(|(_, b)| matches!(
                classify_interround(b),
                Some(InterRoundFrame::MatchState(..))
            )),
            "control: mid-dwell, nothing advances on its own — so this test can fail"
        );
        assert_eq!(m.match_state_for_test(), MatchState::ChooseLoadout);

        // The Ready press. It is a handshake frame: no s2c of its own, no damage.
        // (Slot 1 is still at 0 HP here — it lost round 1; the reset lands at InRound —
        //  so the assertion is that op57 changed nothing, not that anyone is healthy.)
        let hp_before = (m.fighter_health(0), m.fighter_health(1));
        // BOTH slots press. This fixture is a two-HUMAN match (capacity 2,
        // expected_peers 2), and a break ends on the timer or when every player has
        // readied — report #113. It used to press only slot 0 and assert the walk
        // advanced, which encoded the bug: one player's Ready cut the break short
        // for an opponent still choosing their loadout. What this test is actually
        // for — that op57 is read at all, rather than dropped as it was in report
        // #24 — is unchanged, and the control below still proves the walk does not
        // advance on its own.
        let op57 = c2s_handshake(m.combat.fighters[0].player_net_object_id, 57);
        assert!(
            m.on_c2s(0, &op57, now).is_empty(),
            "op57 itself emits nothing"
        );
        let op57_b = c2s_handshake(m.combat.fighters[1].player_net_object_id, 57);
        assert!(
            m.on_c2s(1, &op57_b, now).is_empty(),
            "op57 itself emits nothing"
        );
        assert_eq!(
            (m.fighter_health(0), m.fighter_health(1)),
            hp_before,
            "op57 is a handshake frame, not a swing — it must not touch either fighter's HP"
        );

        // …and the very next tick advances the state, mid-hold.
        now += Duration::from_millis(100);
        let out = m.on_tick(2, now);
        let advanced: Vec<u8> = out
            .iter()
            .filter_map(|(_, b)| match classify_interround(b) {
                Some(InterRoundFrame::MatchState(s, _)) => Some(s),
                _ => None,
            })
            .collect();
        assert_eq!(
            m.match_state_for_test(),
            MatchState::AwaitingClientBackendSynchronization,
            "the Ready press skipped the remaining hold: {advanced:?}"
        );
        // One press advances exactly ONE state — it does not bank and unwind the walk.
        now += Duration::from_millis(100);
        m.on_tick(2, now);
        assert_eq!(
            m.match_state_for_test(),
            MatchState::AwaitingClientBackendSynchronization,
            "one op57 = one state; the latch is consumed, not banked"
        );
    }

    /// Report #506, end to end: a Ready press cast before the loadout screen must not
    /// count on it. Slot 0 presses Ready in the pre-ChooseLoadout dwell, slot 1 does not,
    /// and ChooseLoadout(8) arrives on its timer. Slot 1 then presses Ready 5 s into the
    /// 22 s dwell — the loadout screen must stay open for slot 0, who has not readied
    /// THERE. Before the fix the stale press made it "all 2 player(s) pressed Ready" and
    /// the walk jumped to AwaitingClientBackendSynchronization (prod gsid e9514ee0).
    #[test]
    fn a_stale_ready_press_does_not_close_the_next_loadout_screen() {
        let (mut m, t0) = live_inst(2);
        let (_death, t) = swing_until_death(&mut m, 0, t0);
        assert_eq!(m.phase(), FlowState::NextState);

        // Slot 0 readies before the loadout screen appears; slot 1 does not.
        let mut now = t + Duration::from_millis(100);
        m.on_tick(2, now);
        assert_ne!(m.match_state_for_test(), MatchState::ChooseLoadout);
        let op57_a = c2s_handshake(m.combat.fighters[0].player_net_object_id, 57);
        assert!(m.on_c2s(0, &op57_a, now).is_empty());

        // The walk reaches ChooseLoadout on its timer.
        for _ in 0..60 {
            now += Duration::from_millis(100);
            m.on_tick(2, now);
            if m.match_state_for_test() == MatchState::ChooseLoadout {
                break;
            }
        }
        assert_eq!(
            m.match_state_for_test(),
            MatchState::ChooseLoadout,
            "the walk reached the loadout screen"
        );

        // 5 s into the 22 s dwell, ONLY slot 1 presses Ready.
        now += Duration::from_secs(5);
        let op57_b = c2s_handshake(m.combat.fighters[1].player_net_object_id, 57);
        assert!(m.on_c2s(1, &op57_b, now).is_empty());
        now += Duration::from_millis(100);
        m.on_tick(2, now);
        assert_eq!(
            m.match_state_for_test(),
            MatchState::ChooseLoadout,
            "slot 0's press belonged to the previous state — the loadout screen stays open"
        );

        // CONTROL: slot 0 now readies on the loadout screen itself — both have voted
        // in THIS state, so it advances. Proves the test can see a skip at all.
        let op57_a2 = c2s_handshake(m.combat.fighters[0].player_net_object_id, 57);
        assert!(m.on_c2s(0, &op57_a2, now).is_empty());
        now += Duration::from_millis(100);
        m.on_tick(2, now);
        assert_eq!(
            m.match_state_for_test(),
            MatchState::AwaitingClientBackendSynchronization,
            "both players readied on the loadout screen — the walk advances"
        );
    }

    /// **Report #24, part 4 — round 2 opens with a fresh op65, not round 1's last frame.**
    ///
    /// `reset_fighters_for_next_round` restored both pools server-side and bumped each
    /// `stats_seq`, but emitted nothing. The client's health bars therefore still showed
    /// the end of round 1 — one fighter flat at zero — until some later hit happened to
    /// move them.
    #[test]
    fn next_round_opens_with_a_full_health_op65_rebroadcast() {
        let (mut m, t0) = live_inst(2);
        let (_death, t) = swing_until_death(&mut m, 0, t0);
        let log = record_interround(&mut m, t);

        let (inround_at, _) = first_state(&log, MatchState::InRound);
        let full = crate::arena::combat::state::STAT_MAX as u64;
        for viewer in 0..2 {
            for slot in 0..2 {
                let obj = m.combat.fighters[slot].net_object_id as i64;
                assert!(
                    log.iter().any(|(v, f, at)| *v == viewer
                        && *at >= inround_at
                        && matches!(f, InterRoundFrame::Stats(o, hp) if *o == obj && *hp == full)),
                    "viewer {viewer} must be told slot {slot} (obj {obj}) is back to FULL health \
                     when round 2 opens — the HP reset used to be silent"
                );
            }
        }
    }

    /// **Report #113 — a client-side cast pose must not survive the round boundary.**
    ///
    /// The server reset `actor_state` to Idle but cleared its pending-state outbox,
    /// assuming the client rebuilt both actors between rounds. A real match disproved
    /// that assumption: the opponent's final casting pose remained through the break
    /// and into round 2. The reset must send the ordinary gmid39 Idle transition to
    /// both viewers, just like any other authoritative actor-state change.
    #[test]
    fn next_round_reasserts_idle_even_when_logical_state_was_already_idle() {
        let (mut m, t0) = live_inst(2);
        let (_death, t) = swing_until_death(&mut m, 0, t0);
        let caster = 0;
        let caster_obj = m.combat.fighters[caster].net_object_id as i64;

        // op53 can put both clients in Channeling without changing the server's
        // logical actor state. Model that divergence by leaving the logical state Idle.
        m.combat.fighters[caster].set_actor_state(ActorStateType::Idle, t);
        let _ = m.combat.fighters[caster].take_state_changes();
        assert_eq!(
            m.combat.fighters[caster].actor_state(),
            ActorStateType::Idle
        );

        let mut idle_viewers = std::collections::HashSet::new();
        let step = Duration::from_millis(100);
        for i in 1..=600u32 {
            for (viewer, b) in m.on_tick(2, t + step * i) {
                if b.len() <= 2 || b[1] != 0x36 {
                    continue;
                }
                let nd = arena_proto::parse_netdata(&b[2..]);
                if nd.int(3) == Some(39)
                    && nd.int(0) == Some(caster_obj)
                    && nd.int(6) == Some(ActorStateType::Idle as i64)
                {
                    idle_viewers.insert(viewer);
                }
            }
            if m.phase() == FlowState::StateTimeout {
                break;
            }
        }

        assert_eq!(m.phase(), FlowState::StateTimeout, "round 2 must re-open");
        assert_eq!(
            idle_viewers,
            std::collections::HashSet::from([0, 1]),
            "both clients must be told that the stale cast ended"
        );
        assert_eq!(
            m.combat.fighters[caster].actor_state(),
            ActorStateType::Idle
        );
    }

    /// **Tracker #305 — the round-end Emote waits for ChooseLoadout.** Retail sends 39
    /// Emote for BOTH actors in the tick that enters ChooseLoadout(8), ahead of the
    /// MatchState frame (194/194 non-final kills, ~3.4 s after the kill), and never in
    /// the ~216 ms after the kill, where the killer's swing and the result go out.
    /// Sending it with the kill cut the killing swing off on the client.
    #[test]
    fn the_round_end_emote_rides_choose_loadout_for_both_actors() {
        let (mut m, t0) = live_inst(2);
        let (death, t) = swing_until_death(&mut m, 0, t0);
        let objs = [
            m.combat.fighters[0].net_object_id as i64,
            m.combat.fighters[1].net_object_id as i64,
        ];
        let is_emote = |b: &[u8]| {
            b.len() > 2
                && b[1] == 0x36
                && arena_proto::parse_netdata(&b[2..]).int(3) == Some(39)
                && arena_proto::parse_netdata(&b[2..]).int(6) == Some(ActorStateType::Emote as i64)
        };
        let match_state = |b: &[u8]| {
            (b.len() > 2 && b[1] == 0x35)
                .then(|| match arena_proto::parse_netdata(&b[2..]).get(5) {
                    Some(arena_proto::NetDataValue::Byte(v)) => Some(*v),
                    _ => None,
                })
                .flatten()
        };
        assert!(
            !death.iter().any(|(_, b)| is_emote(b)),
            "no Emote with the kill or its result"
        );
        let step = Duration::from_millis(50);
        for i in 1..=200u32 {
            let out: Vec<_> = m
                .on_tick(2, t + step * i)
                .into_iter()
                .filter(|(v, _)| *v == 0)
                .collect();
            let choose = out
                .iter()
                .position(|(_, b)| match_state(b) == Some(MatchState::ChooseLoadout as u8));
            let emotes: Vec<i64> = out
                .iter()
                .enumerate()
                .filter(|(_, (_, b))| is_emote(b))
                .map(|(n, (_, b))| {
                    assert!(
                        choose.is_some_and(|c| n < c),
                        "Emote outside / after the ChooseLoadout tick"
                    );
                    arena_proto::parse_netdata(&b[2..]).int(0).unwrap()
                })
                .collect();
            if choose.is_some() {
                assert_eq!(
                    emotes,
                    objs.to_vec(),
                    "both actors Emote, ahead of → ChooseLoadout(8)"
                );
                return;
            }
        }
        panic!("the walk never reached ChooseLoadout");
    }

    /// **Report #738 — round 2 opens the owner's state history at the Emote.** The
    /// client clears its histories on PostRound (`PvpEncounter$$OnEnterPostRound
    /// @0x17845c0` -> `PvpAvatar$$ResetStateHistory@0x1784770`), so the round-end
    /// Emote is its index 0 and the InRound Idle index 1; retail's owner frames carry
    /// exactly that (186/186 round-start Idles: `[Emote, Idle]` from index 0). We
    /// cleared at InRound instead, so round 2 started `[Idle]@0`, one entry short of
    /// the client for the whole round, and `CheckShouldForceServerState@0x1792864`
    /// compared every state at the wrong index (combos failing from round 2 on).
    #[test]
    fn round_two_history_starts_with_the_emote_then_idle_for_both_owners() {
        let (mut m, t0) = live_inst(2);
        let (_death, t) = swing_until_death(&mut m, 0, t0);
        let objs = [
            m.combat.fighters[0].net_object_id as i64,
            m.combat.fighters[1].net_object_id as i64,
        ];
        // Every generic state frame each OWNER receives about itself, as
        // (state, packed history), in order.
        let mut own: [Vec<(i64, Vec<u8>)>; 2] = [Vec::new(), Vec::new()];
        let step = Duration::from_millis(100);
        for i in 1..=600u32 {
            for (viewer, b) in m.on_tick(2, t + step * i) {
                if b.len() <= 2 || b[1] != 0x36 || viewer > 1 {
                    continue;
                }
                let nd = arena_proto::parse_netdata(&b[2..]);
                if nd.int(3) != Some(39) || nd.int(0) != Some(objs[viewer]) {
                    continue;
                }
                let hist = match nd.get(7) {
                    Some(arena_proto::NetDataValue::ByteArray(h)) => h.clone(),
                    other => panic!("39 without a ByteArray history: {other:?}"),
                };
                own[viewer].push((nd.int(6).unwrap(), hist));
            }
            if m.phase() == FlowState::StateTimeout {
                break;
            }
        }
        assert_eq!(m.phase(), FlowState::StateTimeout, "round 2 must re-open");
        let emote = ActorStateType::Emote as u8;
        let idle = ActorStateType::Idle as u8;
        for (slot, frames) in own.iter().enumerate() {
            let e = frames
                .iter()
                .find(|(st, _)| *st == emote as i64)
                .unwrap_or_else(|| panic!("slot {slot}: no round-end Emote: {frames:?}"));
            assert_eq!(
                e.1,
                vec![1, 0, 0, emote],
                "slot {slot}: the round-end Emote opens the new round's history"
            );
            let last = frames.last().unwrap();
            assert_eq!(last.0, idle as i64, "slot {slot}: round 2 opens in Idle");
            assert_eq!(
                last.1,
                vec![2, 0, 0, emote, idle],
                "slot {slot}: round 2's Idle is index 1, after the Emote"
            );
        }
        // The resolver's own ring agrees with what went on the wire.
        assert_eq!(
            m.combat.fighters[0].packed_state_history(),
            vec![2, 0, 0, emote, idle]
        );
    }

    /// **12-D5 / #227 — a round-1 death must be SHOWN.** The client displays a death
    /// only from op29, and `PvpAvatar$$CheckShouldForceServerState@0x1792864` skips a
    /// state message whose history indices it already holds. The fork used to drain a
    /// 39 Idle (history `…, Dead, Idle`) for the loser AHEAD of op29, so op29 was a
    /// no-op and the defeated opponent never fell in rounds 1 and 2 (combat-spec 12
    /// §7.2). Expected, from the spec: op29 precedes any 39 for the loser, and the
    /// loser gets no 39 Idle until the round reset (no client code revives it:
    /// `PvpAvatar$$EndRound@0x17848c0`).
    #[test]
    fn a_non_final_round_death_sends_op29_first_and_no_idle_until_the_reset() {
        let (mut m, t0) = live_inst(2);
        let (death, t) = swing_until_death(&mut m, 0, t0);
        assert_ne!(
            m.phase(),
            FlowState::RoundEnd,
            "fixture: round 1 is not the final round"
        );
        let loser_obj = m.combat.fighters[1].net_object_id as i64;
        let winner_obj = m.combat.fighters[0].net_object_id as i64;
        const STATE_FAMILY: [i64; 12] = [29, 39, 40, 41, 42, 43, 44, 45, 52, 53, 58, 73];
        let state_frame = |b: &[u8]| -> Option<(i64, i64, Option<i64>)> {
            if b.len() <= 2 || b[1] != 0x36 {
                return None;
            }
            let nd = arena_proto::parse_netdata(&b[2..]);
            let g = nd.int(3)?;
            STATE_FAMILY
                .contains(&g)
                .then(|| (nd.int(0).unwrap_or(-1), g, nd.int(6)))
        };

        for viewer in 0..2 {
            let loser: Vec<i64> = death
                .iter()
                .filter(|(v, _)| *v == viewer)
                .filter_map(|(_, b)| state_frame(b))
                .filter(|(obj, _, _)| *obj == loser_obj)
                .map(|(_, g, _)| g)
                .collect();
            assert_eq!(
                loser.first(),
                Some(&29),
                "viewer {viewer}: op29 must be the loser's first state frame, got {loser:?}"
            );
            assert!(
                !loser.contains(&39),
                "viewer {viewer}: no 39 for the loser in the death burst, got {loser:?}"
            );
            // Control: the WINNER leaves its killing swing for Idle with the result
            // (retail 212/214; the Emote waits for ChooseLoadout — tracker #305).
            assert!(
                death
                    .iter()
                    .filter(|(v, _)| *v == viewer)
                    .filter_map(|(_, b)| state_frame(b))
                    .any(|(obj, g, s)| obj == winner_obj
                        && g == 39
                        && s == Some(ActorStateType::Idle as i64)),
                "viewer {viewer}: the winner's post-kill 39 Idle must go out"
            );
        }

        // The break: the loser stays Dead until the round reset re-opens round 2.
        let mut loser_idle_before_reset = 0;
        let mut loser_idle_at_reset = 0;
        let step = Duration::from_millis(100);
        for i in 1..=600u32 {
            let out = m.on_tick(2, t + step * i);
            let live_now = m.phase() == FlowState::StateTimeout;
            for (_, b) in &out {
                if let Some((obj, 39, Some(s))) = state_frame(b) {
                    if obj == loser_obj && s == ActorStateType::Idle as i64 {
                        if live_now {
                            loser_idle_at_reset += 1;
                        } else {
                            loser_idle_before_reset += 1;
                        }
                    }
                }
            }
            if live_now {
                break;
            }
        }
        assert_eq!(m.phase(), FlowState::StateTimeout, "round 2 must re-open");
        assert_eq!(
            loser_idle_before_reset, 0,
            "the loser must not be revived during the break"
        );
        assert_eq!(
            loser_idle_at_reset, 2,
            "the round reset revives the loser for both viewers"
        );
    }

    /// **Report #24, cross-PR guard — the inter-round op65 names the opponent's REAL
    /// stats at propId 5, not the placeholder.**
    ///
    /// `broadcast_current_stats` was written against the two-argument
    /// `player_stats_update`, which hardcoded propId 5 (`_pvpOtherActorStats`) to the
    /// literal `1`. `PackedStats` puts the stat word in the HIGH 32 bits and the
    /// sequence id in the LOW 32, so `1` decodes to `health 0 / stamina 0 /
    /// magicka 0` — meaning this broadcast would have re-opened round 2 announcing the
    /// OPPONENT's three bars as empty, which is the same stale-bar symptom the
    /// broadcast exists to clear. Fixing only the caller's arity would have compiled
    /// and shipped that. This asserts the value, so it cannot regress silently.
    #[test]
    fn interround_op65_carries_the_opponents_real_stats_not_a_placeholder() {
        use super::super::state::PackedStats;
        let (mut m, t0) = live_inst(2);
        let (_death, t) = swing_until_death(&mut m, 0, t0);

        // Walk the between-rounds progression, keeping the RAW op65 bytes so propId 5
        // can be read (the shared `classify_interround` decodes only propId 4).
        let mut seen: Vec<(i64, u64)> = Vec::new();
        let step = Duration::from_millis(100);
        for i in 1..=600u32 {
            for (_viewer, b) in m.on_tick(2, t + step * i) {
                if b.len() > 2 && b[1] == 0x36 {
                    let nd = arena_proto::parse_netdata(&b[2..]);
                    if nd.int(3) == Some(65) {
                        if let (Some(obj), Some(NetDataValue::ULong(other))) =
                            (nd.int(0), nd.props.get(&5))
                        {
                            seen.push((obj, *other));
                        }
                    }
                }
            }
            if m.phase() == FlowState::StateTimeout {
                break;
            }
        }
        assert_eq!(m.phase(), FlowState::StateTimeout, "round 2 must re-open");
        assert!(
            !seen.is_empty(),
            "the between-rounds walk must emit op65 frames"
        );

        for slot in 0..2 {
            let obj = m.combat.fighters[slot].net_object_id as i64;
            let opp = m.combat.fighters[slot].arena_target;
            let expected = m.combat.fighters[opp].packed_stats();
            // The LAST op65 for this avatar: the pools are now announced twice between
            // rounds (refilled at ChooseLoadout, #702, and again at the InRound reset,
            // which bumps the sequence id), and `expected` is read after the reset.
            let (_, other) = seen
                .iter()
                .rev()
                .find(|(o, _)| *o == obj)
                .unwrap_or_else(|| panic!("no op65 named slot {slot} (obj {obj})"));
            let (h, s, mg, _) = PackedStats::unpack(*other);
            assert!(
                h > 0 && s > 0 && mg > 0,
                "slot {slot}'s op65 must describe its opponent (slot {opp}) as ALIVE at \
                 the top of round 2, not empty — got h={h} s={s} m={mg}. The old \
                 hardcoded `1` decoded to 0/0/0.",
            );
            assert_eq!(
                *other, expected,
                "propId 5 must be slot {opp}'s packed_stats(), the opponent of the \
                 avatar named at propId 0",
            );
        }
    }

    /// **Report #24/#113 — between-round profile relays are complete but not duplicated.**
    ///
    /// The profile relay had exactly ONE caller — the round-start `Spawning` branch —
    /// so no op54 PROFILE could ever be refreshed mid-match: whatever the opponent's body
    /// looked like in round 1, it looked like in round 3. op36 was dropped on the floor
    /// alongside op57.
    ///
    /// The ordinary client path sends op36 for both fighters before the automatic
    /// SynchronizingLoadout fallback. Relaying in both places rebuilt each opponent twice
    /// while round 2 was opening. Keep the fallback for a missing op36, but share an
    /// exactly-once ledger between both paths.
    /// Report #702: the round-2 pre-round card showed the loser's critical-health
    /// resistances (Physical Mercy) as RESIST, because we refilled the pools only at
    /// `InRound` — after the card. Retail refilled them ~4 s after the death, at the
    /// `ChooseLoadout` beat (s615: op29 21:01:44, full-pool op65 21:01:48). The loser's
    /// full-health op65 must go out before `OpponentShowcase`, and the server must hold
    /// the loser at full health while the card is up.
    #[test]
    fn report_702_pools_refill_before_the_pre_round_card() {
        let (mut m, t) = profiled_live_inst();
        let (_death, t) = swing_until_death(&mut m, 0, t);
        assert_eq!(m.phase(), FlowState::NextState);
        assert!(
            m.combat.fighters[1].is_dead(),
            "precondition: slot 1 lost round 1"
        );
        let loser_obj = m.combat.fighters[1].net_object_id as i64;

        // Walk to just past OpponentShowcase and check the server state there.
        let mut log = Vec::new();
        let mut showcase_at = None;
        for i in 1..=600u32 {
            let elapsed = Duration::from_millis(100) * i;
            for (viewer, b) in m.on_tick(2, t + elapsed) {
                if let Some(f) = classify_interround(&b) {
                    let is_showcase = matches!(
                        f,
                        InterRoundFrame::MatchState(s, _) if s == MatchState::OpponentShowcase as u8
                    );
                    if is_showcase && showcase_at.is_none() {
                        showcase_at = Some(elapsed);
                        let (hp, max) =
                            (m.combat.fighters[1].health, m.combat.fighters[1].max_health);
                        assert_eq!(hp, max, "the loser is at full health while the card is up");
                    }
                    log.push((viewer, f, elapsed));
                }
            }
            if showcase_at.is_some() {
                break;
            }
        }
        let showcase_at = showcase_at.expect("OpponentShowcase was announced");
        let full_hp_announced = log.iter().any(|(_, f, at)| {
            *at < showcase_at
                && matches!(f, InterRoundFrame::Stats(obj, hp) if *obj == loser_obj && *hp > 0)
        });
        assert!(
            full_hp_announced,
            "a full-pool op65 for the loser must precede OpponentShowcase: {log:?}"
        );
    }

    #[test]
    fn between_rounds_rebroadcasts_each_opponent_profile_exactly_once() {
        let (mut m, t) = profiled_live_inst();
        let (_death, t) = swing_until_death(&mut m, 0, t);
        assert_eq!(m.phase(), FlowState::NextState);

        // op36 from slot 0 → slot 1 is re-sent slot 0's profile, and slot 0 is NOT sent
        // its own (retail's opponent-only rule, the one that used to stall "Setting up…").
        let own_obj = m.combat.fighters[0].player_net_object_id as i64;
        let op36 = c2s_handshake(m.combat.fighters[0].player_net_object_id, 36);
        let first = m.on_c2s(0, &op36, t);
        let profiles: Vec<(usize, i64)> = first
            .iter()
            .filter_map(|(v, b)| match classify_interround(b) {
                Some(InterRoundFrame::Profile(o)) => Some((*v, o)),
                _ => None,
            })
            .collect();
        assert_eq!(
            profiles,
            vec![(1, own_obj)],
            "op36 between rounds → exactly one op54 PROFILE, slot 0's, to slot 1 only"
        );
        assert!(
            m.on_c2s(0, &op36, t + Duration::from_millis(1)).is_empty(),
            "a repeated op36 must not rebuild the same opponent actor again"
        );

        // SynchronizingLoadout fills only the missing half: slot 1's profile goes to
        // viewer 0, while viewer 1 does not receive slot 0's profile a second time.
        let log = record_interround(&mut m, t);
        let (sync_at, _) = first_state(&log, MatchState::SynchronizingLoadout);
        let sync_profiles: Vec<(usize, i64)> = log
            .iter()
            .filter_map(|(viewer, frame, at)| {
                if *at < sync_at {
                    return None;
                }
                match frame {
                    InterRoundFrame::Profile(object) => Some((*viewer, *object)),
                    _ => None,
                }
            })
            .collect();
        assert_eq!(
            sync_profiles,
            vec![(0, m.combat.fighters[1].player_net_object_id as i64)],
            "the sync fallback sends only the profile not already relayed by op36"
        );
    }

    /// Cast `uuid` from slot 0 at slot 1 through the real op37 path, land it, and
    /// return the health it took off slot 1.
    fn cast_and_land(m: &mut MatchInstance, uuid: &str, at: Instant) -> u32 {
        let before = m.combat.fighters[1].health;
        let frame = messages::request_execute_ability(m.combat.fighters[0].net_object_id, uuid);
        let ea = super::super::input::parse_execute_ability(&frame).expect("op37 parses");
        resolve::resolve_ability_cast(&mut m.combat, 0, 1, &frame, &ea, at);
        resolve::land_due_impacts(&mut m.combat, at + Duration::from_secs(3));
        before - m.combat.fighters[1].health
    }

    /// **Report #232 — a loadout switched between rounds is the loadout round 2 is
    /// fought with.**
    ///
    /// Prod, gsid 354f5b57: LagorPing switched to a frost loadout on the ChooseLoadout
    /// screen (the client saved it with `POST /loadouts/current` at 08:40:28), then cast
    /// Ice Spike and Frostbite in round 2 — at `effective_rank=1`, because the server was
    /// still fighting with the match-start loadout. His Ice Spike is rank 4.
    #[test]
    fn a_loadout_switched_between_rounds_is_adopted_for_the_next_round() {
        use super::super::state::EquippedAbility;
        const ICE_SPIKE: &str = "cfee0b02-6d91-4d34-869c-a7e54329060d";
        const FLAPPETY: &str = "38c987fd-c42b-4ea6-b869-c8d4c03055f9";
        let (mut m, t) = profiled_live_inst();
        m.combat.fighters[0].loadout.current_request_index = 77;
        m.combat.fighters[0].loadout.hide_helmet = true;

        // Round 1, the bug's shape: an ability outside the match-start loadout casts at
        // rank 1.
        let rank1 = cast_and_land(&mut m, ICE_SPIKE, t);
        assert!(rank1 > 0, "the rank-1 Ice Spike lands");

        let mut next = m.combat.fighters[0].loadout.clone();
        next.abilities = vec![EquippedAbility {
            instance_uuid: ICE_SPIKE.into(),
            level: 4,
            tag: super::super::loadout::ability_tag_for_template(ICE_SPIKE),
        }];
        next.current_request_index = 0;
        next.hide_helmet = false;
        next.profile_character_json =
            format!(r#"{{"id":"{FLAPPETY}","name":"Flappety","switched":true}}"#);

        // Staged while the round is live: nothing changes mid-round.
        assert!(m.stage_between_rounds_loadout(&FLAPPETY.to_uppercase(), next));
        m.on_tick(2, t + Duration::from_millis(1));
        assert!(
            m.combat.fighters[0]
                .loadout
                .abilities
                .iter()
                .all(|a| a.instance_uuid != ICE_SPIKE),
            "a staged loadout must never be adopted during a live round"
        );

        let (_death, t) = swing_until_death(&mut m, 0, t + Duration::from_secs(4));
        assert_eq!(m.phase(), FlowState::NextState);

        // Walk the break; the opponent's client must be sent the NEW profile.
        let step = Duration::from_millis(250);
        let mut now = t;
        let mut opponent_saw_switched_profile = false;
        while m.phase() != FlowState::StateTimeout {
            now += step;
            assert!(now < t + Duration::from_secs(60), "walk never went live");
            for (viewer, frame) in m.on_tick(2, now) {
                if viewer == 1 && frame.windows(8).any(|w| w == b"switched") {
                    opponent_saw_switched_profile = true;
                }
            }
        }
        assert!(
            opponent_saw_switched_profile,
            "op54 relays the switched loadout"
        );

        let f = &m.combat.fighters[0];
        assert_eq!(f.loadout.abilities.len(), 1);
        assert_eq!(
            (
                f.loadout.abilities[0].instance_uuid.as_str(),
                f.loadout.abilities[0].level
            ),
            (ICE_SPIKE, 4)
        );
        assert_eq!(
            f.loadout.current_request_index, 77,
            "match state is carried over"
        );
        assert!(
            f.loadout.hide_helmet,
            "the in-match hide-helmet toggle is carried over"
        );
        assert_eq!(f.health, f.max_health, "round 2 opens on full pools");

        // Round 2: the same cast now resolves at rank 4 (196.76 vs 108.83 base damage).
        let rank4 = cast_and_land(&mut m, ICE_SPIKE, now + Duration::from_secs(10));
        assert!(
            rank4 as f32 > rank1 as f32 * 1.6,
            "rank-4 Ice Spike must hit far harder than rank 1 ({rank4} vs {rank1})"
        );
    }

    /// Report #712 (Enchantment Synergy audit, part 08): defensive stats across a
    /// between-rounds gear switch.
    ///
    /// The defender's loadout for each round is built by the same `from_character`
    /// a match start uses, from real item and enchantment ids, and adopted through
    /// the real between-rounds walk. Every round's mitigation must equal a FRESH
    /// fighter built from that round's gear: no Armor Rating, Matching Set, Synergy,
    /// innate or enchanted resistance left over from earlier gear, none counted twice
    /// when the same gear is kept, and no Ward / Resist Elements carried over.
    mod defence_across_rounds_712 {
        use super::super::super::damage::mitigate_components;
        use super::super::super::state::{ActiveSide, DamageSource, DamageType, Fighter};
        use super::*;
        use blades_lib::user_data::{
            Backpack, CompleteCharacter, CompleteInventory, Item, ItemPropertiesAll,
            ItemSingleProperty, SingleEquippedItem, Treasury,
        };
        use serde_json::{Value, json};
        use uuid::Uuid;

        const ENCHANTMENT_SYNERGY: &str = "780b82d1-a371-4454-baea-e18389f315e5";
        const MATCHING_SET: &str = "3dcb91c5-2279-4003-b6a6-53eac6fb86c8";
        const RESIST_SLASHING: &str = "d12b80eb-1c2e-42a3-b939-b92e308f1b22";
        const FORTIFY_HEALTH: &str = "b4de8d1b-d8a1-4575-8517-c1e5800a7525";
        const HELMET: &str = "a0c419d0-613c-44fe-91a3-6e48f88e01cc"; // Daedric Mail, 118.8
        const CUIRASS: &str = "769fdae8-2341-494f-931e-40d8a4468286"; // 207.9
        const GAUNTLETS: &str = "9586ac2b-5ee1-4377-ae08-04bb61edfba7"; // 84.15
        const BOOTS: &str = "919009b4-e38c-408b-a972-b873831204bf"; // 84.15
        const DEFENDER: &str = "1131a037-716c-49cc-b165-32d8ddc14f49"; // slot 1, "Blank"
        const HIT: [(DamageType, f32); 2] =
            [(DamageType::Slashing, 300.0), (DamageType::Fire, 100.0)];

        fn item(template: &str, enchants: &[(&str, u64)]) -> Item {
            Item {
                item_template_id: Uuid::parse_str(template).unwrap(),
                tempering_level: 0,
                durability: 75.0,
                grade: None,
                arcane_tier: None,
                properties: ItemPropertiesAll {
                    enchanting: enchants
                        .iter()
                        .map(|(id, tier)| ItemSingleProperty {
                            id: Uuid::parse_str(id).unwrap(),
                            tier: *tier,
                        })
                        .collect(),
                    grading: vec![],
                },
            }
        }

        /// A level-50 character wearing `items`, with Matching Set rank 9 and
        /// Enchantment Synergy rank 7, built by the production loadout builder.
        fn wear(items: Vec<Item>) -> Loadout {
            let mut lo = blades_lib::user_data::Loadout::default();
            for (i, item) in items.into_iter().enumerate() {
                let slot = Uuid::from_u128(1000 + i as u128);
                lo.equipped_items.0.insert(
                    slot,
                    SingleEquippedItem {
                        id: Uuid::from_u128(2000 + i as u128),
                        slot,
                        item,
                    },
                );
            }
            let inventory = CompleteInventory {
                backpack: Backpack::default(),
                loadout: lo,
                treasury: Treasury::default(),
                overflow_treasury: Treasury::default(),
                backpack_version: 1,
                treasury_version: 0,
            };
            let character = CompleteCharacter {
                level: 50,
                equipped_abilities: Value::Null,
                abilities: json!({ MATCHING_SET: 9, ENCHANTMENT_SYNERGY: 7 }),
                ..Default::default()
            };
            let mut out = crate::arena::combat::loadout::from_character(&character, &inventory);
            out.character_uuid = DEFENDER.into();
            out.profile_equipped_json = r#"{"equippedItems":{}}"#.to_string();
            out.profile_character_json = format!(r#"{{"id":"{DEFENDER}","name":"Blank"}}"#);
            out
        }

        /// Gear E of part 07: full Divine Daedric Mail (Matching Set applies),
        /// Resist Slashing T10 on helmet and boots, plus Fortify Health T10 on the
        /// cuirass.
        fn full_set() -> Loadout {
            let rs: &[(&str, u64)] = &[(RESIST_SLASHING, 10)];
            wear(vec![
                item(HELMET, rs),
                item(CUIRASS, &[(FORTIFY_HEALTH, 10)]),
                item(GAUNTLETS, &[]),
                item(BOOTS, rs),
            ])
        }

        /// The same set with the helmet taken off: no Matching Set (one slot is
        /// empty), one Resist Slashing fewer, and a cuirass without Fortify Health.
        fn helmet_off() -> Loadout {
            wear(vec![
                item(CUIRASS, &[]),
                item(GAUNTLETS, &[]),
                item(BOOTS, &[(RESIST_SLASHING, 10)]),
            ])
        }

        /// No armour at all.
        fn bare() -> Loadout {
            wear(vec![])
        }

        /// A live match whose slot 1 fights round 1 in `gear`.
        fn match_in(gear: Loadout) -> (MatchInstance, Instant) {
            let (mut m, t) = profiled_live_inst();
            let f = &mut m.combat.fighters[1];
            f.adopt_between_rounds_loadout(gear);
            f.health = f.max_health;
            (m, t)
        }

        /// The hit slot 0 lands on `target`, through the production mitigation.
        fn taken(m: &MatchInstance, target: &Fighter, at: Instant) -> f32 {
            let mut comps = HIT.to_vec();
            mitigate_components(
                &m.combat.fighters[0].loadout,
                target,
                DamageSource::Attack,
                ActiveSide::Right,
                ActiveSide::Right,
                &mut comps,
                at,
                1.0,
            )
            .total
        }

        /// End the round (`killer` kills the other slot), stage each of `saves` for
        /// slot 1 in order, and walk the break until the next round is live. Best of
        /// three: alternate the killer so a third round exists.
        fn next_round(
            m: &mut MatchInstance,
            killer: usize,
            saves: Vec<Loadout>,
            t: Instant,
        ) -> Instant {
            // Armour this heavy floors a Glass Dagger at 5%: end the round in one hit.
            m.combat.fighters[1 - killer].health = 1;
            let (_death, t) = swing_until_death(m, killer, t + Duration::from_secs(4));
            assert_eq!(m.phase(), FlowState::NextState);
            for lo in saves {
                assert!(m.stage_between_rounds_loadout(DEFENDER, lo));
            }
            let mut now = t;
            while m.phase() != FlowState::StateTimeout {
                now += Duration::from_millis(250);
                assert!(now < t + Duration::from_secs(60), "walk never went live");
                m.on_tick(2, now);
            }
            now
        }

        /// Slot 1's mitigation, Armor Rating, Slashing resistance and max Health equal
        /// a fighter built fresh from `expected`; returns the damage taken.
        fn assert_fresh(m: &MatchInstance, expected: &Loadout, at: Instant, what: &str) -> f32 {
            let live = &m.combat.fighters[1];
            let fresh = Fighter::new(1, live.net_object_id, expected.clone(), at);
            let (got, want) = (taken(m, live, at), taken(m, &fresh, at));
            assert!(
                (got - want).abs() < 1e-3,
                "{what}: took {got}, a fresh fighter takes {want}"
            );
            assert!(
                (live.armor_rating_at(at) - fresh.armor_rating_at(at)).abs() < 1e-3,
                "{what}: Armor Rating {} vs {}",
                live.armor_rating_at(at),
                fresh.armor_rating_at(at)
            );
            let slash = |f: &Fighter| {
                f.resistance_rating_against_source(
                    DamageType::Slashing,
                    DamageSource::Attack,
                    0.0,
                    0.0,
                ) + f.transient_resistance_against(DamageType::Slashing, at)
            };
            // Within float noise: the builder sums perk maps in hash order.
            assert!(
                (slash(live) - slash(&fresh)).abs() < 1e-3,
                "{what}: Slashing resistance {} vs {}",
                slash(live),
                slash(&fresh)
            );
            assert_eq!(live.max_health, fresh.max_health, "{what}: max Health");
            assert_eq!(
                live.health, live.max_health,
                "{what}: the round opens on full Health"
            );
            eprintln!(
                "#712 {what}: A={:.2} R_slash={:.2} maxHP={} took {got:.2} of 300 Slashing + 100 Fire",
                live.armor_rating_at(at),
                slash(live),
                live.max_health
            );
            got
        }

        #[test]
        fn defensive_stats_follow_a_between_rounds_gear_switch() {
            let (mut m, t) = match_in(full_set());
            let r1 = assert_fresh(&m, &full_set(), t, "round 1, full set");
            // Part 07's setup L: 300 − 63.8 − 75.02 Slashing, 100 − 33.02 Fire.
            assert!((r1 - 228.16).abs() < 0.02, "round 1: {r1}");

            // A cast Ward and a Resist Elements are still up when round 1 ends.
            let far = t + Duration::from_secs(600);
            m.combat.fighters[1].ward_armor.push((500.0, far));
            m.combat.fighters[1]
                .transient_resistances
                .push((DamageType::Slashing, 80.0, far));

            // Round 2: the helmet comes off between rounds.
            let t2 = next_round(&mut m, 0, vec![helmet_off()], t);
            let r2 = assert_fresh(&m, &helmet_off(), t2, "round 2, helmet off");
            assert!(
                r2 > r1,
                "less gear must mean more damage taken ({r2} vs {r1})"
            );

            // Round 3: back into the full set, saved twice.
            let t3 = next_round(&mut m, 1, vec![full_set(), full_set()], t2);
            let r3 = assert_fresh(&m, &full_set(), t3, "round 3, full set again");
            assert!(
                (r3 - r1).abs() < 1e-3,
                "nothing counted twice: {r3} vs {r1}"
            );
        }

        #[test]
        fn defensive_stats_hold_steady_when_the_gear_is_kept() {
            let (mut m, t) = match_in(full_set());
            let r1 = assert_fresh(&m, &full_set(), t, "kept, round 1");
            let t2 = next_round(&mut m, 0, vec![], t);
            let r2 = assert_fresh(&m, &full_set(), t2, "kept, round 2 (no save)");
            let t3 = next_round(&mut m, 1, vec![full_set()], t2);
            let r3 = assert_fresh(&m, &full_set(), t3, "kept, round 3 (same gear saved)");
            assert!(
                (r1 - r2).abs() < 1e-3 && (r1 - r3).abs() < 1e-3,
                "{r1} {r2} {r3}"
            );
        }

        #[test]
        fn taking_all_armour_off_between_rounds_leaves_nothing_behind() {
            let (mut m, t) = match_in(full_set());
            let t2 = next_round(&mut m, 0, vec![bare()], t);
            let r2 = assert_fresh(&m, &bare(), t2, "round 2, no armour");
            assert_eq!(m.combat.fighters[1].armor_rating_at(t2), 0.0);
            assert!(
                (r2 - 400.0).abs() < 1e-3,
                "bare: the whole 400 lands, got {r2}"
            );
        }
    }

    /// A bot is a COPY of somebody's character. The owner saving a loadout must never
    /// rewrite a copy of their character fighting in another match.
    #[test]
    fn a_between_rounds_loadout_is_never_staged_onto_a_bot() {
        let now = Instant::now();
        let mk = |uuid: &str| {
            let mut l = crate::arena::combat::loadout::starter();
            l.character_uuid = uuid.into();
            l
        };
        let human = "38c987fd-c42b-4ea6-b869-c8d4c03055f9";
        let copied = "7bb9fd20-8524-4fb0-b4e7-881f830b00ec";
        let mut m = MatchInstance::new(2, 1, vec![mk(human), mk(copied)], now);
        assert_eq!(m.human_slot_of(human), Some(0));
        assert_eq!(m.human_slot_of(copied), None, "slot 1 is the bot");
        assert!(!m.stage_between_rounds_loadout(copied, mk(copied)));
        assert!(m.staged_loadouts.iter().all(Option::is_none));
    }

    /// Drive a between-rounds (NextState) walk to completion: tick at 250 ms until the
    /// match re-enters the live round (StateTimeout). Returns the MatchState sequence
    /// the FSM emitted (op55 propId5) + the instant it went live. Panics if it doesn't
    /// re-enter the round within the expected window.
    fn drive_interround_to_live(m: &mut MatchInstance, t: Instant) -> (Vec<u8>, Instant) {
        let total: Duration = MATCH_STATE_INTERROUND_PROGRESSION
            .iter()
            .map(|(_, h, _)| *h)
            .sum::<Duration>()
            + Duration::from_secs(2);
        let step = Duration::from_millis(250);
        let n = (total.as_millis() / step.as_millis()) as u32;
        let mut states_seen: Vec<u8> = Vec::new();
        for i in 1..=n {
            let now = t + step * i;
            let out = m.on_tick(2, now);
            for (_, b) in &out {
                if b.len() > 2 && b[1] == 0x35 {
                    if let Some(s) = arena_proto::parse_netdata(&b[2..]).int(5) {
                        if states_seen.last() != Some(&(s as u8)) {
                            states_seen.push(s as u8);
                        }
                    }
                }
            }
            if m.phase() == FlowState::StateTimeout {
                return (states_seen, now);
            }
        }
        panic!("between-rounds walk did not re-enter the live round within {total:?}");
    }

    /// A round-ending death emits the capture-faithful round-end burst — op29
    /// PlayerDead (GMID 29), op79 "RoundEnd", op48 MatchPostRoundInfoMsg (GMID 48), and
    /// the Match net-object → PostRound(14) — regardless of whether it ends the match
    /// or loops. (Retail s506 sends op48, NOT op49.)
    #[test]
    fn round_ending_death_emits_burst() {
        let (mut m, t0) = live_inst(2); // → live round
        let (death_out, _t) = swing_until_death(&mut m, 0, t0);
        assert!(
            death_out.iter().any(|(_, b)| b.ends_with(b"RoundEnd")),
            "op79 RoundEnd flow on the killing blow"
        );
        assert!(
            death_out.iter().any(|(_, b)| b.len() > 3
                && b[1] == 0x36
                && arena_proto::parse_netdata(&b[2..]).int(3) == Some(48)),
            "op48 MatchPostRoundInfoMsg (the result) on the killing blow"
        );
        assert!(
            death_out.iter().any(|(_, b)| b.len() > 2
                && b[1] == 0x35
                && arena_proto::parse_netdata(&b[2..]).int(5) == Some(14)),
            "Match net-object → PostRound(14)"
        );
        assert_eq!(m.match_state_for_test(), MatchState::PostRound);
    }

    /// BEST-OF-3, round 1 (score 0-0): the first round-ending death does NOT end the
    /// match — it LOOPS to round 2. The match enters `NextState` (the between-rounds
    /// walk), the winner has 1 round-win, and combat input is ignored during the walk.
    /// Then the FSM walks ChooseLoadout(8)→…→InRound(13) and re-enters the live round
    /// with both fighters at FULL HP (round bumped to 2), peers NOT disconnected.
    #[test]
    fn round1_death_loops_to_round2() {
        let (mut m, t0) = live_inst(2);
        assert_eq!(m.combat.round, 1, "starts in round 1");

        let (_death, t) = swing_until_death(&mut m, 0, t0);
        // Slot 0 won round 1; score 1-0; the match is LOOPING (NextState), not ending.
        assert_eq!(
            m.combat.rounds_won,
            [1, 0],
            "winner (slot 0) has 1 round-win"
        );
        assert_eq!(
            m.phase(),
            FlowState::NextState,
            "non-final death → between-rounds walk, NOT RoundEnd/Finished"
        );
        assert_eq!(
            m.match_state_for_test(),
            MatchState::PostRound,
            "PostRound(14) emitted at the death"
        );
        assert!(!m.is_finished(), "the match is NOT finished after round 1");
        // Combat input is ignored during the between-rounds walk (not StateTimeout).
        assert!(
            m.on_c2s(0, &[0x84, 0x36], t + Duration::from_millis(1))
                .is_empty()
        );

        // Walk the between-rounds MatchState sequence → re-enter the live round.
        let (states_seen, _live) = drive_interround_to_live(&mut m, t);
        // s506 round-0→round-1 sequence: ChooseLoadout(8)→Awaiting(9)→Sync(10)→
        // OpponentShowcase(11)→PreRound(12)→InRound(13).
        assert_eq!(
            states_seen,
            vec![
                MatchState::ChooseLoadout as u8,                        // 8
                MatchState::AwaitingClientBackendSynchronization as u8, // 9
                MatchState::SynchronizingLoadout as u8,                 // 10
                MatchState::OpponentShowcase as u8,                     // 11
                MatchState::PreRound as u8,                             // 12
                MatchState::InRound as u8,                              // 13
            ],
            "between-rounds MatchState walk must be 8→9→10→11→12→13 (s506 round-0→round-1)"
        );
        assert_eq!(
            m.phase(),
            FlowState::StateTimeout,
            "re-entered the live round for round 2"
        );
        assert_eq!(m.combat.round, 2, "round bumped to 2");
        // Both fighters reset to FULL HP for the new round.
        assert_eq!(
            m.fighter_health(0),
            m.fighter_max_health(0),
            "winner reset to full HP"
        );
        assert_eq!(
            m.fighter_health(1),
            m.fighter_max_health(1),
            "loser reset to full HP"
        );
        assert!(
            !m.is_finished(),
            "peers NOT disconnected — the match continues"
        );
    }

    /// A paired human-vs-human match must remain interactive after the first round. This
    /// is the exact live regression reported first with Mrsiri and then Adventurer vs
    /// Flappety: round 1 worked, then the opponent froze, ignored damage, and the exit
    /// button did nothing. Drive damage and concede after the real inter-round walk.
    #[test]
    fn paired_round2_accepts_damage_and_concede() {
        let (mut m, _now, live1) = live_inst_at(2);
        let (_death, round1_end) = swing_until_death(&mut m, 0, live1);
        assert_eq!(m.phase(), FlowState::NextState);
        let (_states, live2) = drive_interround_to_live(&mut m, round1_end);
        assert_eq!(m.phase(), FlowState::StateTimeout);
        assert_eq!(m.combat.round, 2);

        // Human damage still resolves in the re-opened round.
        let bot_health = m.fighter_health(1);
        let hit_at = live2 + Duration::from_millis(500);
        let _ = swing(&mut m, 0, hit_at);
        assert!(
            m.fighter_health(1) < bot_health,
            "round-2 human input must damage the human opponent"
        );

        // The client's in-round exit carrier must work after the round boundary too.
        let conceded = m.on_c2s(
            0,
            &[0xBE, GameMessageId::ConcedeMatch as u8],
            hit_at + Duration::from_millis(100),
        );
        assert_eq!(m.combat.winner, Some(1));
        assert_eq!(m.phase(), FlowState::RoundEnd);
        assert!(conceded.iter().any(|(_, b)| {
            b.len() > 2 && b[1] == 0x36 && arena_proto::parse_netdata(&b[2..]).int(3) == Some(48)
        }));
    }

    /// Round scoring, end to end. The op48 the CLIENT receives must be CUMULATIVE —
    /// the round-1 result stays in slots (5,6) while round 2 fills (7,8), and propId 11
    /// counts completed rounds minus one — with propId 4 pinned at the constant 3 that
    /// all 375 captured frames carry, and IsMatchEnded true only on the closing round.
    ///
    /// Regression for the reported "0-0 after round 1, then 3-0, third round labelled
    /// the 4th": we previously sent the live round number at p4 and a single result
    /// duplicated into the round-2 slot with p11 hardcoded to 1, so the client could
    /// not tally.
    #[test]
    fn op48_is_cumulative_with_constant_round_number() {
        // Parse the op48 (carrier 0x36, gmid 48) out of a death-burst: RoundNumber(p4),
        // IsMatchEnded(p15), MatchWinnerPlayerId(p16).
        // (p4, IsMatchEnded, MatchWinnerPlayerId, [p5..p10 slots], p11)
        type Op48 = (i64, bool, String, Vec<String>, i64);
        let parse_op48 = |out: &[(usize, Vec<u8>)]| -> Option<Op48> {
            out.iter().find_map(|(_, b)| {
                if b.len() > 3 && b[1] == 0x36 {
                    let nd = arena_proto::parse_netdata(&b[2..]);
                    if nd.int(3) == Some(48) {
                        let round = nd.int(4)?;
                        let ended = matches!(nd.props.get(&15), Some(NetDataValue::Bool(true)));
                        let mwid = nd.string(16).unwrap_or("").to_string();
                        let slots: Vec<String> = (5..=10)
                            .map(|p| nd.string(p).unwrap_or("").to_string())
                            .collect();
                        let p11 = nd.int(11)?;
                        return Some((round, ended, mwid, slots, p11));
                    }
                }
                None
            })
        };

        // Named fighters (distinct UUIDs) so the match-ending op48 carries a real
        // MatchWinnerPlayerId (the starter loadout has an empty character_uuid).
        let now = Instant::now();
        let mk = |name: &str, uuid: &str| {
            let mut l = crate::arena::combat::loadout::starter();
            l.display_name = name.into();
            l.character_uuid = uuid.into();
            l
        };
        let mut m = MatchInstance::new(
            2,
            2,
            vec![
                mk("Flappety", "38c987fd-c42b-4ea6-b869-c8d4c03055f9"),
                mk("Blank", "1131a037-716c-49cc-b165-32d8ddc14f49"),
            ],
            now,
        );
        let t0 = drive_to_live(&mut m, 2, now);

        // Round 1: slot 0 wins → op48 must say RoundNumber=1, IsMatchEnded=false,
        // MatchWinnerPlayerId empty (the match is NOT over — best-of-3, score 1-0).
        let (d1, t1) = swing_until_death(&mut m, 0, t0);
        let (r1, ended1, mw1, slots1, p11_1) =
            parse_op48(&d1).expect("op48 emitted on the round-1 death");
        assert_eq!(
            r1, 3,
            "p4 is the CONSTANT 3 retail always sends, not the live round"
        );
        assert!(!ended1, "round 1 is NOT the match end → IsMatchEnded=false");
        assert_eq!(
            mw1, "",
            "no overall MatchWinnerPlayerId on an intermediate round"
        );
        assert_eq!(
            slots1[0], "38c987fd-c42b-4ea6-b869-c8d4c03055f9",
            "round-1 winner in slot 1"
        );
        assert_eq!(
            slots1[1], "1131a037-716c-49cc-b165-32d8ddc14f49",
            "round-1 loser in slot 1"
        );
        assert_eq!(
            slots1[2], "",
            "round-2 slot must still be EMPTY after round 1"
        );
        assert_eq!(
            slots1[3], "",
            "round-2 slot must still be EMPTY after round 1"
        );
        assert_eq!(p11_1, 0, "p11 = completedRounds-1 = 0 after round 1");
        assert_eq!(
            m.combat.rounds_won,
            [1, 0],
            "server score 1-0 after round 1"
        );
        let (_s1, live2) = drive_interround_to_live(&mut m, t1);

        // Round 2: slot 0 wins again → 2-0 → the MATCH ends. op48 RoundNumber=2,
        // IsMatchEnded=true, MatchWinnerPlayerId = the winner.
        let (d2, _t2) = swing_until_death(&mut m, 0, live2);
        let (r2, ended2, mw2, slots2, p11_2) =
            parse_op48(&d2).expect("op48 emitted on the round-2 death");
        assert_eq!(r2, 3, "p4 still the constant 3");
        assert!(ended2, "2-0 ends the match → IsMatchEnded=true");
        assert_eq!(
            slots2[0], "38c987fd-c42b-4ea6-b869-c8d4c03055f9",
            "round 1 is PRESERVED (cumulative)"
        );
        assert_eq!(
            slots2[2], "38c987fd-c42b-4ea6-b869-c8d4c03055f9",
            "round 2 winner fills the second slot"
        );
        assert_eq!(
            slots2[3], "1131a037-716c-49cc-b165-32d8ddc14f49",
            "round 2 loser fills the second slot"
        );
        assert_eq!(p11_2, 1, "p11 = 1 after two rounds");
        assert_eq!(
            mw2, "38c987fd-c42b-4ea6-b869-c8d4c03055f9",
            "the match-ending op48 names the overall winner (slot 0) as MatchWinnerPlayerId"
        );
        assert_eq!(m.combat.rounds_won, [2, 0], "server score 2-0 → match won");
    }

    /// BEST-OF-3 end: when a fighter reaches 2 round-wins, the NEXT round-ending death
    /// ENDS the match (terminal walk → Finished), instead of looping. Drive to a 1-1
    /// score, then a third death must take the winner to 2 and end the match.
    #[test]
    fn score_1_1_next_death_ends_match() {
        let (mut m, t0) = live_inst(2);

        // Round 1: slot 0 kills slot 1 → 1-0, loops to round 2.
        let (_d1, t1) = swing_until_death(&mut m, 0, t0);
        assert_eq!(m.combat.rounds_won, [1, 0]);
        assert_eq!(m.phase(), FlowState::NextState);
        let (_s1, live2) = drive_interround_to_live(&mut m, t1);
        assert_eq!(m.combat.round, 2);

        // Round 2: slot 1 kills slot 0 → 1-1, loops to round 3.
        let (_d2, t2) = swing_until_death(&mut m, 1, live2);
        assert_eq!(m.combat.rounds_won, [1, 1], "score is now 1-1");
        assert_eq!(
            m.phase(),
            FlowState::NextState,
            "1-1 still loops (no fighter at 2 wins)"
        );
        assert!(!m.is_finished());
        let (_s2, live3) = drive_interround_to_live(&mut m, t2);
        assert_eq!(m.combat.round, 3);

        // Round 3: slot 0 kills slot 1 → 2-1, the match ENDS (terminal walk).
        let (_d3, _t3) = swing_until_death(&mut m, 0, live3);
        assert_eq!(m.combat.rounds_won, [2, 1], "winner reached 2 round-wins");
        assert_eq!(
            m.phase(),
            FlowState::RoundEnd,
            "2 wins → match-end walk (RoundEnd), NOT another loop"
        );
        assert_eq!(m.match_state_for_test(), MatchState::PostRound);
    }

    /// A live round's advertised 120-second countdown is authoritative, not just
    /// decorative client UI. At expiry the fighter with the larger remaining HP
    /// fraction wins the round and the ordinary best-of-three flow continues.
    #[test]
    fn live_round_timeout_awards_health_leader_and_advances() {
        let (mut m, _t0, live) = live_inst_at(2);
        m.combat.fighters[0].health = m.combat.fighters[0].max_health / 2;
        m.combat.fighters[1].health = m.combat.fighters[1].max_health / 4;

        let before = m.on_tick(2, live + ROUND_TIMEOUT - Duration::from_millis(1));
        assert_eq!(
            m.phase(),
            FlowState::StateTimeout,
            "the round remains live before 120s"
        );
        assert_eq!(m.combat.rounds_won, [0, 0]);
        assert!(
            !before.iter().any(|(_, b)| {
                b.len() > 2
                    && b[1] == 0x36
                    && arena_proto::parse_netdata(&b[2..]).int(3) == Some(48)
            }),
            "no result is emitted before the deadline"
        );

        let expired = m.on_tick(2, live + ROUND_TIMEOUT);
        assert_eq!(
            m.combat.rounds_won,
            [1, 0],
            "higher HP fraction wins the timed round"
        );
        assert_eq!(
            m.phase(),
            FlowState::NextState,
            "round 1 timeout enters the inter-round walk"
        );
        assert_eq!(m.match_state_for_test(), MatchState::PostRound);
        assert!(
            expired.iter().any(|(_, b)| {
                b.len() > 2
                    && b[1] == 0x36
                    && arena_proto::parse_netdata(&b[2..]).int(3) == Some(48)
            }),
            "both clients receive the ordinary op48 round result"
        );
        assert!(
            !expired.iter().any(|(_, b)| {
                b.len() > 2
                    && b[1] == 0x36
                    && arena_proto::parse_netdata(&b[2..]).int(3) == Some(29)
            }),
            "a timeout does not fabricate a death frame for a living fighter"
        );

        let (_states, live2) = drive_interround_to_live(&mut m, live + ROUND_TIMEOUT);
        m.combat.fighters[0].health = m.combat.fighters[0].max_health / 2;
        m.combat.fighters[1].health = m.combat.fighters[1].max_health / 4;
        m.on_tick(2, live2 + ROUND_TIMEOUT);
        assert_eq!(m.combat.rounds_won, [2, 0]);
        assert_eq!(
            m.phase(),
            FlowState::RoundEnd,
            "the second timed-round win enters the terminal match walk"
        );
    }

    /// Regression for vid1.mp4: pressing YES in the in-round exit dialog emits the
    /// capture-proven own-carrier op28. It must award the opponent, send an ended
    /// conceded result, and stay alive for the complete terminal walk instead of
    /// being reaped immediately in `Finished`.
    #[test]
    fn explicit_concede_runs_complete_terminal_walk() {
        let (mut m, _t0, live) = live_inst_at(2);
        let concede_at = live + Duration::from_secs(3);
        let immediate = m.on_c2s(0, &[0xBE, GameMessageId::ConcedeMatch as u8], concede_at);

        assert_eq!(
            m.combat.winner,
            Some(1),
            "the opponent wins a voluntary concede"
        );
        assert_eq!(m.combat.rounds_won, [0, 1]);
        assert_eq!(
            m.phase(),
            FlowState::RoundEnd,
            "do not disconnect before the terminal walk"
        );
        assert!(!m.is_finished());
        let duplicate = m.on_c2s(
            0,
            &[0xBE, GameMessageId::ConcedeMatch as u8],
            concede_at + Duration::from_millis(100),
        );
        assert!(
            duplicate.is_empty(),
            "a repeated exit cannot award the match twice"
        );
        assert_eq!(m.combat.rounds_won, [0, 1]);

        let op48 = immediate
            .iter()
            .find_map(|(_, b)| {
                (b.len() > 2
                    && b[1] == 0x36
                    && arena_proto::parse_netdata(&b[2..]).int(3) == Some(48))
                .then(|| arena_proto::parse_netdata(&b[2..]))
            })
            .expect("conceder and opponent receive op48 immediately");
        assert_eq!(op48.int(14), Some(1), "MatchConceded=true");
        assert_eq!(op48.int(15), Some(1), "IsMatchEnded=true");

        let span = Duration::from_secs(4 + 1 + 6 + 5 + 3);
        let step = Duration::from_millis(250);
        let n = (span.as_millis() / step.as_millis()) as u32;
        for i in 1..=n {
            m.on_tick(2, concede_at + step * i);
            if m.is_finished() {
                break;
            }
        }
        assert!(
            m.is_finished(),
            "the full walk eventually returns both clients to the lobby"
        );
    }

    /// C6-CONCEDE-CORPUS (newblades-project docs/client6-arena-review.md): a
    /// concession reaches each client as retail's round end does — op79 RoundEnd →
    /// PostRound(14) → op48 — and the op48 is per recipient: the survivor's names the
    /// survivor at WinnerPlayerId (12), as both captured concessions do; the
    /// conceder's leaves 12 empty, the only frame retail's `OnMatchPostRound` turns
    /// into "Conceded!" (with the survivor's frame it shows a lost round).
    fn concession_frames_per_recipient(
        out: &[(usize, Vec<u8>)],
        slot: usize,
    ) -> (Vec<&'static str>, arena_proto::NetDataParse) {
        let mut kinds = Vec::new();
        let mut op48 = None;
        for (_, b) in out.iter().filter(|(t, _)| *t == slot) {
            if b.ends_with(b"RoundEnd") {
                kinds.push("RoundEnd");
            } else if b.len() > 2 && b[1] == 0x35 {
                let nd = arena_proto::parse_netdata(&b[2..]);
                let timeout = match nd.props.get(&6) {
                    Some(arena_proto::NetDataValue::Float(f)) => Some(*f),
                    _ => None,
                };
                if nd.int(1) == Some(54) && nd.int(5) == Some(14) {
                    kinds.push("PostRound");
                } else if nd.int(1) == Some(54) && nd.int(5) == Some(13) && timeout == Some(0.0) {
                    kinds.push("Stop13");
                }
            } else if b.len() > 2
                && b[1] == 0x36
                && arena_proto::parse_netdata(&b[2..]).int(3) == Some(48)
            {
                kinds.push("op48");
                op48 = Some(arena_proto::parse_netdata(&b[2..]));
            }
        }
        (kinds, op48.expect("every slot receives an op48"))
    }

    #[test]
    fn a_concession_sends_round_end_then_post_round_then_a_per_recipient_op48() {
        let (mut m, live) = profiled_live_inst();
        let conceder_uuid = m.combat.fighters[0].loadout.character_uuid.clone();
        let survivor_uuid = m.combat.fighters[1].loadout.character_uuid.clone();
        assert_ne!(conceder_uuid, survivor_uuid);
        assert!(!conceder_uuid.is_empty() && !survivor_uuid.is_empty());

        let out = m.on_c2s(
            0,
            &[0xBE, GameMessageId::ConcedeMatch as u8],
            live + Duration::from_secs(3),
        );

        let (survivor_kinds, s48) = concession_frames_per_recipient(&out, 1);
        let (conceder_kinds, c48) = concession_frames_per_recipient(&out, 0);
        for kinds in [&survivor_kinds, &conceder_kinds] {
            assert_eq!(
                kinds,
                &vec!["RoundEnd", "Stop13", "PostRound", "op48"],
                "retail order (s394 2787931-2787937): RoundEnd → InRound(13) timeout 0 → PostRound(14) → op48"
            );
        }

        // Survivor: the captured frame.
        assert_eq!(s48.string(12), Some(survivor_uuid.as_str()), "survivor p12");
        assert_eq!(s48.string(13), Some(conceder_uuid.as_str()), "survivor p13");
        assert_eq!(s48.int(14), Some(1));
        assert_eq!(s48.int(15), Some(1));
        assert_eq!(s48.string(16), Some(survivor_uuid.as_str()));
        assert_eq!(s48.string(5), Some(survivor_uuid.as_str()), "round 1 slot");

        // Conceder: same frame, WinnerPlayerId empty.
        assert_eq!(c48.string(12), Some(""), "conceder p12 must be empty");
        assert_eq!(c48.string(13), Some(conceder_uuid.as_str()), "conceder p13");
        assert_eq!(c48.int(14), Some(1));
        assert_eq!(c48.int(15), Some(1));
        assert_eq!(c48.string(16), Some(survivor_uuid.as_str()));
        assert_eq!(c48.string(5), Some(survivor_uuid.as_str()), "round 1 slot");
    }

    /// What one recipient was sent, in order, reduced to the frames a round or match
    /// ending is made of: op79 flow names, Match updates as `M<state>/<timeout>/<count>`,
    /// and op48 / op49.
    fn ending_frames(out: &[(usize, Vec<u8>)], slot: usize) -> Vec<String> {
        let mut kinds = Vec::new();
        for (_, b) in out.iter().filter(|(t, _)| *t == slot) {
            if b.ends_with(b"RoundEnd") {
                kinds.push("RoundEnd".to_string());
            } else if b.ends_with(b"StateTimeout") {
                kinds.push("StateTimeout".to_string());
            } else if b.len() > 2 && b[1] == 0x35 {
                let nd = arena_proto::parse_netdata(&b[2..]);
                if nd.int(1) == Some(54) {
                    let t = match nd.props.get(&6) {
                        Some(arena_proto::NetDataValue::Float(f)) => *f,
                        _ => -1.0,
                    };
                    kinds.push(format!(
                        "M{}/{}/{}",
                        nd.int(5).unwrap_or(-1),
                        t,
                        nd.int(4).unwrap_or(-1)
                    ));
                }
            } else if b.len() > 2 && b[1] == 0x36 {
                match arena_proto::parse_netdata(&b[2..]).int(3) {
                    Some(48) => kinds.push("op48".to_string()),
                    Some(49) => kinds.push("op49".to_string()),
                    _ => {}
                }
            }
        }
        kinds
    }

    /// Tick a match that has entered its match-end walk to the end, returning per tick
    /// what `slot` was sent (ticks that sent nothing ending-related are dropped) and
    /// the op49 card `slot` received.
    fn walk_ending(
        m: &mut MatchInstance,
        from: Instant,
        slot: usize,
    ) -> (Vec<Vec<String>>, Option<arena_proto::NetDataParse>) {
        let mut ticks = Vec::new();
        let mut card = None;
        let step = Duration::from_millis(250);
        for i in 1..=200u32 {
            let out = m.on_tick(2, from + step * i);
            for (t, b) in &out {
                if *t == slot
                    && b.len() > 2
                    && b[1] == 0x36
                    && arena_proto::parse_netdata(&b[2..]).int(3) == Some(49)
                {
                    card = Some(arena_proto::parse_netdata(&b[2..]));
                }
            }
            let kinds = ending_frames(&out, slot);
            if !kinds.is_empty() {
                ticks.push(kinds);
            }
            if m.is_finished() {
                break;
            }
        }
        assert!(m.is_finished(), "the walk reaches its end");
        (ticks, card)
    }

    /// Tick a match that a non-final death sent between rounds until the Match is
    /// in ChooseLoadout(8), the state all three captured between-round endings left
    /// from.
    fn tick_to_choose_loadout(m: &mut MatchInstance, from: Instant) -> Instant {
        let step = Duration::from_millis(250);
        for i in 1..=200u32 {
            let now = from + step * i;
            m.on_tick(2, now);
            if m.match_state_for_test() == MatchState::ChooseLoadout {
                return now;
            }
        }
        panic!("never reached ChooseLoadout");
    }

    /// C6-CONCEDE-CORPUS: a departure in a round is not a concession. Retail stops the
    /// round — op79 RoundEnd and the Match at InRound with timeout 0 (s464 3216112) —
    /// and sends NO PostRound(14) and NO op48; the next thing is BackendMatchEnd(17),
    /// with the player count down to one and no op79 StateTimeout beside it (s464
    /// 3216176, s605 4304061), then Victory(15) with the op49 card.
    #[test]
    fn a_departure_in_a_round_stops_it_without_a_round_result() {
        let (mut m, live) = profiled_live_inst();
        let leave = live + Duration::from_secs(3);
        let out = m.concede_by_departure(1, leave);
        assert_eq!(
            ending_frames(&out, 0),
            vec!["RoundEnd", "M13/0/2"],
            "the survivor sees the round stop, and no PostRound or op48"
        );
        assert_eq!(m.combat.rounds_won, [1, 0], "the round is the survivor's");

        let (ticks, _) = walk_ending(&mut m, leave, 0);
        assert_eq!(
            ticks[0],
            vec!["M17/20/1"],
            "BackendMatchEnd on the next tick, unpaired, the player count one"
        );
        assert_eq!(ticks[1], vec!["M15/5/1", "op49"]);
        assert_eq!(ticks[2], vec!["M16/5/1"]);
        assert_eq!(ticks[3][0], "M19/0/1");
        assert_eq!(ticks.len(), 4);
    }

    /// C6-CONCEDE-CORPUS: a departure between rounds sends nothing for the round at
    /// all; the Match goes from ChooseLoadout straight to BackendMatchEnd (s394
    /// 2792679, 8 → 17).
    #[test]
    fn a_departure_between_rounds_goes_straight_to_backend_match_end() {
        let (mut m, live) = profiled_live_inst();
        let (_, t1) = swing_until_death(&mut m, 0, live);
        assert_eq!(m.combat.rounds_won, [1, 0]);
        let t = tick_to_choose_loadout(&mut m, t1);

        let out = m.concede_by_departure(1, t + Duration::from_secs(2));
        assert!(
            ending_frames(&out, 0).is_empty(),
            "no RoundEnd, PostRound or op48 between rounds: {:?}",
            ending_frames(&out, 0)
        );
        assert_eq!(m.combat.rounds_won, [2, 0]);
        let (ticks, card) = walk_ending(&mut m, t + Duration::from_secs(2), 0);
        assert_eq!(ticks[0], vec!["M17/20/1"]);
        let card = card.expect("the survivor gets the card");
        // s394 2792696: both rounds are the survivor's.
        let survivor = m.combat.fighters[0].loadout.character_uuid.clone();
        let leaver = m.combat.fighters[1].loadout.character_uuid.clone();
        for (w, l) in [(5, 6), (7, 8)] {
            assert_eq!(card.string(w), Some(survivor.as_str()));
            assert_eq!(card.string(l), Some(leaver.as_str()));
        }
        assert_eq!(card.string(9), Some(""));
    }

    /// C6-CONCEDE-CORPUS, op49 prop 15: every captured departure card (s394 2792696,
    /// s464 3216183, s593 4241317, s605 4304072) names the survivor as winner, leaves
    /// LoserPlayerId (12) empty, has MatchConceded (14) false and DisconnectReason (15)
    /// 24 `OtherPlayerTimedOut` — the value retail's SetupWinner turns into the
    /// `_Disconnected` victory card. The fork used to send 0, a plain local win.
    #[test]
    fn a_departure_card_carries_other_player_timed_out() {
        let (mut m, live) = profiled_live_inst();
        let survivor = m.combat.fighters[0].loadout.character_uuid.clone();
        let leave = live + Duration::from_secs(3);
        m.concede_by_departure(1, leave);
        let (_, card) = walk_ending(&mut m, leave, 0);
        let card = card.expect("the survivor gets the card");
        assert_eq!(card.string(11), Some(survivor.as_str()), "WinnerPlayerId");
        assert_eq!(card.string(12), Some(""), "LoserPlayerId is empty");
        assert_eq!(card.int(14), Some(0), "MatchConceded");
        assert_eq!(
            card.int(15),
            Some(24),
            "DisconnectReason.OtherPlayerTimedOut"
        );
    }

    /// The control: a concession's card is flagged conceded, names the loser and has
    /// no disconnect reason (s168 1039980, s394 2787971), and a match fought out has
    /// neither flag (121 of 121 captured cards).
    #[test]
    fn a_concession_card_is_flagged_conceded_and_a_fought_card_is_not() {
        let (mut m, live) = profiled_live_inst();
        let conceder = m.combat.fighters[0].loadout.character_uuid.clone();
        let at = live + Duration::from_secs(3);
        m.on_c2s(0, &[0xBE, GameMessageId::ConcedeMatch as u8], at);
        let (_, card) = walk_ending(&mut m, at, 1);
        let card = card.expect("the survivor gets the card");
        assert_eq!(card.string(12), Some(conceder.as_str()));
        assert_eq!(card.int(14), Some(1), "MatchConceded");
        assert_eq!(card.int(15), Some(0), "no DisconnectReason");

        let (mut m, live) = profiled_live_inst();
        let (_, t1) = swing_until_death(&mut m, 0, live);
        let (_, live2) = drive_interround_to_live(&mut m, t1);
        let (_, t2) = swing_until_death(&mut m, 0, live2);
        let (_, card) = walk_ending(&mut m, t2, 0);
        let card = card.expect("the winner gets the card");
        assert_eq!(card.int(14), Some(0));
        assert_eq!(card.int(15), Some(0));
        assert_ne!(card.string(12), Some(""));
    }

    /// C6-CONCEDE-CORPUS: the two captured concessions between rounds (s127 964544 →
    /// 964550, s517 3616820 → 3616825) stop the state — op79 RoundEnd and the Match at
    /// ChooseLoadout with timeout 0 — and send no PostRound(14) and no op48; then
    /// BackendMatchEnd with both players still counted, and a conceded card in which
    /// the round conceded is the survivor's (s517 3616829: 2 rounds, both the
    /// survivor's).
    #[test]
    fn a_concession_between_rounds_stops_the_state_without_a_round_result() {
        let (mut m, live) = profiled_live_inst();
        let (_, t1) = swing_until_death(&mut m, 1, live);
        assert_eq!(m.combat.rounds_won, [0, 1]);
        let t = tick_to_choose_loadout(&mut m, t1);

        let at = t + Duration::from_secs(2);
        let out = m.on_c2s(0, &[0xBE, GameMessageId::ConcedeMatch as u8], at);
        for slot in [0, 1] {
            assert_eq!(
                ending_frames(&out, slot),
                vec!["RoundEnd", "M8/0/2"],
                "slot {slot}"
            );
        }
        assert_eq!(m.combat.rounds_won, [0, 2]);
        let (ticks, card) = walk_ending(&mut m, at, 1);
        assert_eq!(ticks[0], vec!["M17/20/2"]);
        let card = card.expect("the survivor gets the card");
        assert_eq!(card.int(14), Some(1));
        assert_eq!(card.int(15), Some(0));
        let survivor = m.combat.fighters[1].loadout.character_uuid.clone();
        assert_eq!(card.string(5), Some(survivor.as_str()));
        assert_eq!(card.string(7), Some(survivor.as_str()));
    }

    /// The post-InRound terminal walk (the "error 3" fix): after a round-ending death
    /// the FSM advances the Match net-object's `MatchState` PostRound(14) →
    /// BackendMatchEnd(17) → PostMatch(16) → DisconnectingPlayers(19) on the s506
    /// final-round timers, then finishes — so the client shows a clean result and
    /// returns to the lobby instead of timing out at InRound. [MATCH_STATE_MATCHEND_PROGRESSION]
    /// THE VICTORY CARD MUST ARRIVE WHILE THE VICTORY SCREEN IS UP.
    ///
    /// op49 `MatchEndMatchMsg` used to go out at matchend step 0, before
    /// `BackendMatchEnd`(17) was broadcast — reaching the client while the Match
    /// object still said `PostRound`(14), two states before the screen that draws
    /// it. Retail sends it while `Victory`(15) is CURRENT: of 99 captured op49
    /// frames across 11 sessions, 95 arrive with the Match state at 15 and the
    /// remaining 4 at `Disconnecting`(19). None at 14, none at 17.
    ///
    /// Report #163: the victory screen freezes with no winner name on it. The card
    /// carries the winner/loser ids and the ResultsJSON that screen renders.
    #[test]
    fn the_victory_card_is_sent_while_victory_is_the_current_state() {
        use crate::arena::combat::state::MatchState;
        let (mut m, t0) = live_inst(2);
        let leave = t0 + Duration::from_secs(3);
        m.concede_by_departure(1, leave);
        assert_eq!(
            m.phase(),
            FlowState::RoundEnd,
            "the terminal walk has begun"
        );

        // Walk the terminal progression, recording for every tick the Match states
        // broadcast in it and whether the op49 card rode along.
        let mut card_seen_at: Option<MatchState> = None;
        let mut cards = 0usize;
        let step = Duration::from_millis(250);
        for i in 1..=200u32 {
            let out = m.on_tick(2, leave + step * i);
            let mut state_this_tick: Option<MatchState> = None;
            for (_, b) in &out {
                if b.len() > 2 && b[1] == 0x35 {
                    let nd = arena_proto::parse_netdata(&b[2..]);
                    if nd.int(1) == Some(54) {
                        state_this_tick = match nd.int(5) {
                            Some(15) => Some(MatchState::Victory),
                            Some(16) => Some(MatchState::PostMatch),
                            Some(17) => Some(MatchState::BackendMatchEnd),
                            Some(19) => Some(MatchState::DisconnectingPlayersAfterMatch),
                            _ => None,
                        };
                    }
                }
            }
            for (_, b) in &out {
                if b.len() > 2
                    && b[1] == 0x36
                    && arena_proto::parse_netdata(&b[2..]).int(3) == Some(49)
                {
                    cards += 1;
                    if card_seen_at.is_none() {
                        card_seen_at = state_this_tick;
                    }
                }
            }
            if m.is_finished() {
                break;
            }
        }

        assert!(cards > 0, "the match-end card must be sent at all");
        assert_eq!(
            card_seen_at,
            Some(MatchState::Victory),
            "retail sends op49 while Victory(15) is current (95 of 99 captured cards), \
             not at PostRound(14) or BackendMatchEnd(17)"
        );
    }

    /// THE CONTROL for the test above. Ordering within the tick matters as much as
    /// the tick: "while Victory is current" means the op55 that ENTERS Victory has
    /// to be on the wire before the card. Emitting the card first would still land
    /// it in the right tick and pass a state-only assertion, while leaving the
    /// client exactly as badly off as before.
    #[test]
    fn the_victory_state_precedes_the_card_within_the_tick() {
        let (mut m, t0) = live_inst(2);
        let leave = t0 + Duration::from_secs(3);
        m.concede_by_departure(1, leave);

        let step = Duration::from_millis(250);
        for i in 1..=200u32 {
            let out = m.on_tick(2, leave + step * i);
            // Per recipient, the position of the Victory op55 and of the op49 card.
            let mut victory_at: Option<usize> = None;
            let mut card_at: Option<usize> = None;
            for (k, (_, b)) in out.iter().enumerate() {
                if b.len() > 2 && b[1] == 0x35 {
                    let nd = arena_proto::parse_netdata(&b[2..]);
                    if nd.int(1) == Some(54) && nd.int(5) == Some(15) && victory_at.is_none() {
                        victory_at = Some(k);
                    }
                }
                if b.len() > 2
                    && b[1] == 0x36
                    && arena_proto::parse_netdata(&b[2..]).int(3) == Some(49)
                    && card_at.is_none()
                {
                    card_at = Some(k);
                }
            }
            if let (Some(v), Some(c)) = (victory_at, card_at) {
                assert!(
                    v < c,
                    "the op55 entering Victory must precede the op49 card in the same batch \
                     (victory at {v}, card at {c})"
                );
                return;
            }
            assert!(
                card_at.is_none(),
                "the card was sent in a tick that did not enter Victory"
            );
            if m.is_finished() {
                break;
            }
        }
        panic!("the walk never emitted both the Victory state and the card");
    }

    /// WIN BY CONCESSION on a mid-match departure: if a peer leaves while the round
    /// is live, `concede_by_departure` awards the survivor the match and drives the
    /// SAME terminal victory walk a normal 2-0 does — so the survivor gets a result
    /// card and returns to the lobby, instead of waiting out MATCH_MAX_AGE (10 min).
    #[test]
    fn departure_concedes_the_match_to_the_survivor() {
        use crate::arena::combat::state::MatchState;
        let (mut m, t0) = live_inst(2);
        assert_eq!(m.phase(), FlowState::StateTimeout, "round is live");

        // Slot 1 (the opponent) disconnects mid-round.
        let leave = t0 + Duration::from_secs(3);
        let immediate = m.concede_by_departure(1, leave);

        // Slot 0 wins; the FSM enters the terminal match-end walk.
        assert_eq!(
            m.combat.winner,
            Some(0),
            "the survivor (slot 0) is the winner"
        );
        assert_eq!(m.phase(), FlowState::RoundEnd, "→ terminal match-end walk");
        // Retail (C6-CONCEDE-CORPUS): a departure is not a concession. The round
        // stops in InRound; there is no PostRound(14) and no op48.
        assert_eq!(m.match_state_for_test(), MatchState::InRound);
        let op48 = immediate.iter().any(|(_, b)| {
            b.len() > 2 && b[1] == 0x36 && arena_proto::parse_netdata(&b[2..]).int(3) == Some(48)
        });
        assert!(!op48, "retail sends no op48 for a departure");

        // Ticking through the walk reaches the exact retail terminal sequence and
        // Finished — identical to a normal win — so `take_finished_peers` will then
        // disconnect the survivor cleanly.
        let span = Duration::from_secs(4 + 1 + 6 + 5 + 3);
        let step = Duration::from_millis(250);
        let n = (span.as_millis() / step.as_millis()) as u32;
        let mut states_seen: Vec<u8> = Vec::new();
        for i in 1..=n {
            let out = m.on_tick(2, leave + step * i);
            for (_, b) in &out {
                if b.len() > 2 && b[1] == 0x35 {
                    if let Some(sv) = arena_proto::parse_netdata(&b[2..]).int(5) {
                        if states_seen.last() != Some(&(sv as u8)) {
                            states_seen.push(sv as u8);
                        }
                    }
                }
            }
            if m.phase() == FlowState::Finished {
                break;
            }
        }
        assert_eq!(
            states_seen,
            vec![
                MatchState::BackendMatchEnd as u8,
                MatchState::Victory as u8,
                MatchState::PostMatch as u8,
                MatchState::DisconnectingPlayersAfterMatch as u8,
            ],
            "a conceded match walks the same terminal MatchState sequence as a normal win"
        );
        assert!(
            m.is_finished(),
            "the conceded match finishes → survivor returns to lobby"
        );
    }

    /// Owner-approved arena Gems (#390/#391): the player who left abandoned the
    /// fight and is paid nothing; the survivor is paid the win.
    #[test]
    fn a_departure_pays_the_survivor_and_not_the_leaver() {
        let (mut m, t0) = live_inst(2);
        let leave = t0 + Duration::from_secs(3);
        m.concede_by_departure(1, leave);

        let gems = blades_lib::economy::GEMS.to_string();
        let mut cards = std::collections::BTreeMap::new();
        let step = Duration::from_millis(250);
        for i in 1..=120u32 {
            for (slot, b) in m.on_tick(2, leave + step * i) {
                if b.len() > 3 && b[1] == 0x36 {
                    let nd = arena_proto::parse_netdata(&b[2..]);
                    if nd.int(3) == Some(49) {
                        let v: serde_json::Value =
                            serde_json::from_str(nd.string(13).unwrap()).unwrap();
                        cards.insert(slot, v);
                    }
                }
            }
            if m.phase() == FlowState::Finished {
                break;
            }
        }
        assert_eq!(
            cards[&0]["reward"]["currencies"][gems.as_str()],
            6,
            "survivor paid the win"
        );
        assert!(
            cards[&1]["reward"]["currencies"]
                .get(gems.as_str())
                .is_none(),
            "the leaver abandoned the fight: no Gems"
        );
        assert_eq!(
            cards[&1]["wallet"].as_array().unwrap().len(),
            1,
            "leaver's wallet unchanged"
        );
    }

    /// Every op49 card of a match, by slot, once it has walked to its end.
    fn cards_to_the_end(
        m: &mut MatchInstance,
        from: Instant,
    ) -> std::collections::BTreeMap<usize, serde_json::Value> {
        let mut cards = std::collections::BTreeMap::new();
        let step = Duration::from_millis(250);
        for i in 1..=120u32 {
            for (slot, b) in m.on_tick(2, from + step * i) {
                if b.len() > 3 && b[1] == 0x36 {
                    let nd = arena_proto::parse_netdata(&b[2..]);
                    if nd.int(3) == Some(49) {
                        let v: serde_json::Value =
                            serde_json::from_str(nd.string(13).unwrap()).unwrap();
                        assert!(
                            cards.insert(slot, v).is_none(),
                            "slot {slot} was sent a second result card"
                        );
                    }
                }
            }
            if m.phase() == FlowState::Finished {
                break;
            }
        }
        cards
    }

    /// A 2-0 match (slot 0 wins) that ends at `sigil_clock`, each side holding
    /// 41 Sigil before it; the two result cards.
    fn fought_out_cards(
        sigil_clock: i64,
        rehearsing: [bool; 2],
    ) -> std::collections::BTreeMap<usize, serde_json::Value> {
        let (mut m, _t0, live) = live_inst_at(2);
        m.fight_sigil_clock = Some(sigil_clock);
        for (slot, rehearsal) in rehearsing.into_iter().enumerate() {
            m.combat.fighters[slot].loadout.wallet_sigil = 41;
            m.combat.fighters[slot].loadout.fight_sigil_rehearsal = rehearsal;
        }
        let (_d1, t1) = swing_until_death(&mut m, 0, live);
        let (_s1, live2) = drive_interround_to_live(&mut m, t1);
        let (_d2, t) = swing_until_death(&mut m, 0, live2);
        assert_eq!(m.combat.rounds_won, [2, 0], "slot 0 won the match 2-0");
        let cards = cards_to_the_end(&mut m, t);
        assert_eq!(cards.len(), 2, "one op49 per player");
        cards
    }

    fn card_sigil(card: &serde_json::Value) -> Option<i64> {
        let sigil = blades_lib::economy::SIGIL.to_string();
        card["reward"]["currencies"]
            .get(sigil.as_str())
            .and_then(|v| v.as_i64())
    }

    fn card_sigil_balance(card: &serde_json::Value) -> Option<i64> {
        let sigil = blades_lib::economy::SIGIL.to_string();
        card["wallet"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["currencyId"] == sigil.as_str())
            .and_then(|w| w["balance"].as_i64())
    }

    /// The December 2026 Sigil-per-fight (tracker #499): a fight that ends in
    /// December pays the winner AND the loser one Sigil each, on the card and
    /// in the card's wallet, exactly once per player.
    #[test]
    fn a_december_fight_pays_both_fighters_one_sigil() {
        use crate::arena::arena_bonus_rewards::FIGHT_SIGIL_FROM_SECS;
        let cards = fought_out_cards(FIGHT_SIGIL_FROM_SECS + 15 * 86_400, [false, false]);
        for slot in [0, 1] {
            assert_eq!(card_sigil(&cards[&slot]), Some(1), "slot {slot}");
            assert_eq!(card_sigil_balance(&cards[&slot]), Some(42), "slot {slot}");
        }
    }

    /// NOTHING BEFORE 1 DECEMBER 00:00 UTC, nothing from 1 January 00:00 UTC:
    /// a fight ending one second outside either edge carries no Sigil anywhere
    /// on its card, and one second inside does.
    #[test]
    fn the_fight_sigil_follows_the_window_to_the_second() {
        use crate::arena::arena_bonus_rewards::{FIGHT_SIGIL_FROM_SECS, FIGHT_SIGIL_UNTIL_SECS};
        let sigil = blades_lib::economy::SIGIL.to_string();
        for (clock, paid) in [
            (FIGHT_SIGIL_FROM_SECS - 1, false),
            (FIGHT_SIGIL_FROM_SECS, true),
            (FIGHT_SIGIL_UNTIL_SECS - 1, true),
            (FIGHT_SIGIL_UNTIL_SECS, false),
        ] {
            let cards = fought_out_cards(clock, [false, false]);
            for slot in [0, 1] {
                assert_eq!(
                    card_sigil(&cards[&slot]).is_some(),
                    paid,
                    "clock {clock} slot {slot}"
                );
                assert_eq!(
                    cards[&slot].to_string().contains(&sigil),
                    paid,
                    "clock {clock} slot {slot}: Sigil on the card"
                );
            }
        }
    }

    /// The side that leaves abandoned the fight and is paid no Sigil; the one
    /// who stayed is paid — the rule of the arena Gems.
    #[test]
    fn a_december_departure_pays_the_survivor_a_sigil_and_not_the_leaver() {
        use crate::arena::arena_bonus_rewards::FIGHT_SIGIL_FROM_SECS;
        let (mut m, t0) = live_inst(2);
        m.fight_sigil_clock = Some(FIGHT_SIGIL_FROM_SECS + 86_400);
        let leave = t0 + Duration::from_secs(3);
        m.concede_by_departure(1, leave);
        let cards = cards_to_the_end(&mut m, leave);
        assert_eq!(card_sigil(&cards[&0]), Some(1), "the survivor");
        assert_eq!(card_sigil(&cards[&1]), None, "the leaver");
        assert_eq!(card_sigil_balance(&cards[&1]), None);
    }

    /// A 2-0 human match paired at `paired_at`, each side holding 41 Sigil and
    /// `event_fights` counted event fights before it; the two result cards.
    fn event_cards(
        paired_at: i64,
        event_fights: [Option<i64>; 2],
    ) -> std::collections::BTreeMap<usize, serde_json::Value> {
        event_cards_with_input(paired_at, event_fights, [true, true])
    }

    /// As [`event_cards`], with `played[slot]` saying whether that side sent
    /// input in a live round.
    fn event_cards_with_input(
        paired_at: i64,
        event_fights: [Option<i64>; 2],
        played: [bool; 2],
    ) -> std::collections::BTreeMap<usize, serde_json::Value> {
        let (mut m, _t0, live) = live_inst_at(2);
        m.paired_at_secs = paired_at;
        m.saw_in_round_c2s = played;
        for (slot, before) in event_fights.into_iter().enumerate() {
            m.combat.fighters[slot].loadout.wallet_sigil = 41;
            m.combat.fighters[slot].loadout.arena_event_fights = before;
        }
        let (_d1, t1) = swing_until_death(&mut m, 0, live);
        let (_s1, live2) = drive_interround_to_live(&mut m, t1);
        let (_d2, t) = swing_until_death(&mut m, 0, live2);
        cards_to_the_end(&mut m, t)
    }

    /// ARENA EVENT (tracker #526): the result card shows the event Sigil from the
    /// queue-time count — nothing for fights 1–4, five on the 5th, one after —
    /// for the winner and the loser alike; and nothing for a fight paired one
    /// second outside the window.
    #[test]
    fn the_event_sigil_rides_the_card_from_the_fifth_fight() {
        use crate::arena::arena_event::HAPPY_HOUR_2026_11_28 as E;
        let inside = E.opens_at_secs + 900;
        let cards = event_cards(inside, [Some(4), Some(0)]);
        assert_eq!(card_sigil(&cards[&0]), Some(5), "winner's 5th fight");
        assert_eq!(card_sigil_balance(&cards[&0]), Some(46));
        assert_eq!(
            card_sigil(&cards[&1]),
            None,
            "loser's 1st fight: nothing yet"
        );
        let cards = event_cards(inside, [Some(7), Some(5)]);
        assert_eq!(card_sigil(&cards[&0]), Some(1));
        assert_eq!(card_sigil(&cards[&1]), Some(1), "the loser is paid too");
        for paired in [E.opens_at_secs - 1, E.closes_at_secs] {
            let cards = event_cards(paired, [Some(4), Some(9)]);
            assert_eq!(card_sigil(&cards[&0]), None, "paired at {paired}");
            assert_eq!(card_sigil(&cards[&1]), None, "paired at {paired}");
        }
        // An unknown count shows nothing (the writer still credits it).
        let cards = event_cards(inside, [None, None]);
        assert_eq!(card_sigil(&cards[&0]), None);
    }

    /// ANTI-FARMING (#526 review): a fight in which either side sent no input
    /// in a live round counts for NEITHER side — an idle partner cannot be
    /// farmed. CONTROL: both sides playing, the same counts pay.
    #[test]
    fn an_idle_side_makes_the_fight_count_for_nobody() {
        use crate::arena::arena_event::HAPPY_HOUR_2026_11_28 as E;
        let inside = E.opens_at_secs + 900;
        // Slot 0 swings (its input is seen); slot 1 never sends a byte.
        let cards = event_cards_with_input(inside, [Some(4), Some(4)], [true, false]);
        assert_eq!(
            card_sigil(&cards[&0]),
            None,
            "the player facing an idle side"
        );
        assert_eq!(card_sigil(&cards[&1]), None, "the idle side");
        let cards = event_cards_with_input(inside, [Some(4), Some(4)], [true, true]);
        assert_eq!(card_sigil(&cards[&0]), Some(5));
        assert_eq!(card_sigil(&cards[&1]), Some(5));
    }

    /// An instant quit — the leaver never sent input — pays the survivor no
    /// event Sigil either.
    #[test]
    fn an_instant_quit_counts_for_nobody() {
        use crate::arena::arena_event::HAPPY_HOUR_2026_11_28 as E;
        let (mut m, t0) = live_inst(2);
        m.paired_at_secs = E.opens_at_secs + 900;
        m.saw_in_round_c2s = [true, false];
        for slot in [0, 1] {
            m.combat.fighters[slot].loadout.arena_event_fights = Some(4);
        }
        let leave = t0 + Duration::from_secs(3);
        m.concede_by_departure(1, leave);
        let cards = cards_to_the_end(&mut m, leave);
        assert_eq!(card_sigil(&cards[&0]), None, "the survivor");
        assert_eq!(card_sigil(&cards[&1]), None, "the leaver");
    }

    /// The rehearsal pays a marked test character outside the window, and
    /// nobody else: their opponent's card is the ordinary one.
    #[test]
    fn a_rehearsal_pays_only_the_test_character() {
        let cards = fought_out_cards(0, [false, true]);
        assert_eq!(card_sigil(&cards[&0]), None, "the ordinary player");
        assert_eq!(card_sigil(&cards[&1]), Some(1), "the test character");
        assert_eq!(card_sigil_balance(&cards[&1]), Some(42));
    }

    /// A concession must NOT fire when the match is already ending — a disconnect there
    /// is the normal DisconnectingPlayers teardown, not a forfeit — and must be a no-op
    /// for a lone player with no opponent to award.
    #[test]
    fn departure_does_not_double_concede_or_award_a_solo() {
        let (mut m, t0) = live_inst(2);

        // First departure concedes; a SECOND (the survivor also dropping during the
        // walk) must not re-award or reset the walk.
        let _ = m.concede_by_departure(1, t0 + Duration::from_secs(1));
        assert_eq!(m.phase(), FlowState::RoundEnd);
        let again = m.concede_by_departure(0, t0 + Duration::from_secs(2));
        assert!(
            again.is_empty(),
            "no second concession once the match is already ending"
        );
        assert_eq!(m.combat.winner, Some(0), "the winner is unchanged");

        // A solo match (one fighter) has no opponent → nothing to award.
        let now = Instant::now();
        let mut solo =
            MatchInstance::new(1, 1, vec![crate::arena::combat::loadout::starter()], now);
        solo.on_tick(1, now);
        let out = solo.concede_by_departure(0, now + Duration::from_secs(1));
        assert!(out.is_empty(), "a solo departure awards nobody");
    }

    #[test]
    fn post_match_state_walk_reaches_terminal_then_finishes() {
        use crate::arena::combat::state::MatchState;
        let (mut m, t0) = live_inst(2);

        // Best-of-3: slot 0 must win TWO rounds to END the match. Round 1 kill → loops;
        // walk back into round 2; round 2 kill → 2-0 → the MATCH-ending death.
        let (_d1, t1) = swing_until_death(&mut m, 0, t0);
        assert_eq!(
            m.phase(),
            FlowState::NextState,
            "round-1 death loops, not ends"
        );
        let (_s1, live2) = drive_interround_to_live(&mut m, t1);
        let (_d2, t) = swing_until_death(&mut m, 0, live2);
        assert_eq!(m.combat.rounds_won, [2, 0], "slot 0 won the match 2-0");
        assert_eq!(
            m.phase(),
            FlowState::RoundEnd,
            "the match-ending death → terminal walk"
        );
        assert_eq!(m.match_state_for_test(), MatchState::PostRound);

        // Tick at 250 ms through the whole terminal walk (4 + 6 + 5 s of holds ≈ 15 s).
        // Record the MatchState updates the FSM emits, in order.
        let matchend_to_finish = Duration::from_secs(4 + 1 + 6 + 5 + 3);
        let step = Duration::from_millis(250);
        let n = (matchend_to_finish.as_millis() / step.as_millis()) as u32;
        let mut states_seen: Vec<u8> = Vec::new();
        let mut saw_terminal_heartbeat = false;
        for i in 1..=n {
            let now = t + step * i;
            let out = m.on_tick(2, now);
            for (_, b) in &out {
                // op55 Match-object update (carrier 0x35), propId5 = the new MatchState.
                if b.len() > 2 && b[1] == 0x35 {
                    if let Some(s) = arena_proto::parse_netdata(&b[2..]).int(5) {
                        if states_seen.last() != Some(&(s as u8)) {
                            states_seen.push(s as u8);
                        }
                    }
                }
                if b.ends_with(b"StateTimeout") {
                    saw_terminal_heartbeat = true;
                }
            }
            if m.phase() == FlowState::Finished {
                break;
            }
        }
        assert!(
            saw_terminal_heartbeat,
            "an op79 StateTimeout heartbeat rides the post-match walk (s506)"
        );
        // The exact retail terminal sequence (s506 obj 123 final round): 17 → 16 → 19.
        assert_eq!(
            states_seen,
            vec![
                MatchState::BackendMatchEnd as u8,                // 17
                MatchState::Victory as u8,                        // 15
                MatchState::PostMatch as u8,                      // 16
                MatchState::DisconnectingPlayersAfterMatch as u8, // 19
            ],
            "post-match MatchState walk must be BackendMatchEnd(17)→Victory(15)→PostMatch(16)→\
             Disconnecting(19) — the order measured in retail s615/s616/s506/s293"
        );
        assert_eq!(
            m.phase(),
            FlowState::Finished,
            "match Finished after the terminal state"
        );
        assert_eq!(
            m.match_state_for_test(),
            MatchState::DisconnectingPlayersAfterMatch
        );
    }

    /// Play a full 2-0 match (slot 0 wins both rounds) between two named fighters
    /// and return each slot's op49 ResultsJSON. `meter` is each side's pre-match
    /// `pvpChestMeter`, `fights` each account's finished arena fights before it.
    fn two_nil_cards(
        meter: [i64; 2],
        fights: [Option<i64>; 2],
        weapon_on_result_card: bool,
    ) -> std::collections::BTreeMap<usize, serde_json::Value> {
        two_nil_cards_at(
            meter,
            fights,
            weapon_on_result_card,
            700,
            2600,
            uuid::Uuid::nil(),
        )
    }

    /// [`two_nil_cards`] with both sides at `trophies` / high-water `high_water`
    /// and stamped with `season`.
    fn two_nil_cards_at(
        meter: [i64; 2],
        fights: [Option<i64>; 2],
        weapon_on_result_card: bool,
        trophies: i64,
        high_water: i64,
        season: uuid::Uuid,
    ) -> std::collections::BTreeMap<usize, serde_json::Value> {
        let now = Instant::now();
        let mk = |name: &str, uuid: &str, meter: i64, fights: Option<i64>| {
            let mut l = crate::arena::combat::loadout::starter();
            l.display_name = name.into();
            l.character_uuid = uuid.into();
            l.pvp_season_id = season;
            l.profile_character_json = format!(
                r#"{{"id":"{uuid}","name":"{name}","level":86,"pvpTrophies":{trophies},"matchmakingPvpTrophies":{high_water},"pvpChestMeter":{meter}}}"#
            );
            l.profile_equipped_json = r#"{"equippedItems":{}}"#.into();
            l.backpack_version = 385_263;
            l.treasury_version = 24_500;
            l.next_treasury_chest_id = 47;
            l.account_arena_fights = fights;
            l
        };
        let mut m = MatchInstance::new(
            2,
            2,
            vec![
                mk(
                    "Flappety",
                    "38c987fd-c42b-4ea6-b869-c8d4c03055f9",
                    meter[0],
                    fights[0],
                ),
                mk(
                    "Blank",
                    "1131a037-716c-49cc-b165-32d8ddc14f49",
                    meter[1],
                    fights[1],
                ),
            ],
            now,
        );
        m.weapon_on_result_card = weapon_on_result_card;
        let live = drive_to_live(&mut m, 2, now);
        let (_d1, t1) = swing_until_death(&mut m, 0, live);
        let (_s1, live2) = drive_interround_to_live(&mut m, t1);
        let (_d2, t) = swing_until_death(&mut m, 0, live2);
        assert_eq!(m.combat.rounds_won, [2, 0], "slot 0 won the match 2-0");

        let mut cards = std::collections::BTreeMap::new();
        let step = Duration::from_millis(250);
        for i in 1..=80u32 {
            for (slot, b) in m.on_tick(2, t + step * i) {
                if b.len() > 3 && b[1] == 0x36 {
                    let nd = arena_proto::parse_netdata(&b[2..]);
                    if nd.int(3) == Some(49) {
                        let v: serde_json::Value =
                            serde_json::from_str(nd.string(13).unwrap()).unwrap();
                        cards.insert(slot, v);
                    }
                }
            }
            if m.phase() == FlowState::Finished {
                break;
            }
        }
        assert_eq!(cards.len(), 2, "one op49 per player");
        cards
    }

    /// #625: a match whose only crossing is a trophy-track step (2990 -> past
    /// 3000) leaves the tier at arena 6 level 1, so `rewardNewLevelArena` is `{}`
    /// as retail sends with no tier change; the step's Legendary chest rides only
    /// the treasury change set, before the meter chest.
    #[test]
    fn a_trophy_track_step_sends_no_new_level_arena() {
        let season4 = uuid::uuid!("3ee6c4e6-8f46-4a17-bba6-9c30b36bd179");
        let cards = two_nil_cards_at([6, 6], [None, None], false, 2_990, 2_990, season4);
        let win = &cards[&0];
        let post = win["character"]["matchmakingPvpTrophies"].as_i64().unwrap();
        assert!((3_000..3_500).contains(&post), "crossed 3000: {post}");
        let promo =
            crate::arena::arena_ladder::promotion_rewards_in_season(2_990, post, 86, season4);
        assert!(promo.new_tier.is_none() && promo.track_chests >= 1);
        assert_eq!(win["rewardNewLevelArena"], serde_json::json!({}));
        let treasury = win["inventory"]["treasury"]["chests"].as_array().unwrap();
        assert_eq!(
            treasury.len(),
            promo.track_chests + 1,
            "step chests + the meter chest"
        );
        assert_eq!(treasury[0]["tier"], 5, "3000's Legendary chest");
        assert_eq!(treasury[0]["id"], "47");
        let meter_id = 47 + promo.chests.len() as u64;
        assert_eq!(win["reward"]["chests"][0]["id"], meter_id.to_string());
        assert_eq!(win["inventory"]["treasuryVersion"], 24_501);

        // Control: the same match in season 3 pays no track chest.
        let season3 = uuid::uuid!("f1f9ee77-023d-4abf-ba1a-8873980e9900");
        let cards = two_nil_cards_at([6, 6], [None, None], false, 2_990, 2_990, season3);
        let chests = cards[&0]["inventory"]["treasury"]["chests"]
            .as_array()
            .unwrap();
        assert_eq!(chests.len(), 1, "the meter chest only");
        assert_eq!(cards[&0]["rewardNewLevelArena"], serde_json::json!({}));
    }

    /// Report #401 (2): the chest the eight-round meter pays must be ON THE CARD, as
    /// retail's `reward.chests` — not only in the inventory change set. Retail s615
    /// (Flappety, meter 6 → won 2 rounds → wrapped to 0) carried
    /// `"reward":{"currencies":{…},"chests":[{"id":"47","tier":2,"level":86}],
    /// "characterXp":499}`, the same chest in `inventory.treasury.chests`, an empty
    /// `rewardNewLevelArena`, and `treasuryVersion` +1.
    ///
    /// Control: the loser, whose meter does not fill, gets no `reward.chests`.
    #[test]
    fn the_meter_chest_rides_reward_chests_on_the_card_like_retail() {
        // Unconditional: the same under either weapon-delivery setting.
        for flag in [false, true] {
            let cards = two_nil_cards([6, 6], [Some(24), None], flag);
            let win = &cards[&0];
            let chests = win["reward"]["chests"]
                .as_array()
                .expect("reward.chests on the card");
            assert_eq!(chests.len(), 1, "one meter chest (weapon flag {flag})");
        }
        let cards = two_nil_cards(
            [6, 6],
            [None, None],
            crate::arena::arena_fight_gift::weapon_on_result_card(),
        );
        let win = &cards[&0];
        assert_eq!(
            win["character"]["pvpChestMeter"], 0,
            "6 + 2 rounds wraps at 8"
        );
        let chests = win["reward"]["chests"]
            .as_array()
            .expect("reward.chests on the card");
        assert_eq!(chests.len(), 1, "one meter chest");
        assert_eq!(chests[0]["id"], "47", "the next free treasury id");
        assert_eq!(chests[0]["level"], 86, "the character's level");
        assert!(chests[0]["tier"].is_number());
        assert_eq!(
            win["inventory"]["treasury"]["chests"], win["reward"]["chests"],
            "the same chest, same id, in the treasury change set"
        );
        assert_eq!(win["inventory"]["treasuryVersion"], 24_501);
        assert_eq!(
            win["rewardNewLevelArena"],
            serde_json::json!({}),
            "not a promotion"
        );
        // Retail's key set for a match reward.
        let mut keys: Vec<&str> = win["reward"]
            .as_object()
            .unwrap()
            .keys()
            .map(|k| k.as_str())
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, vec!["characterXp", "chests", "currencies"]);

        let lose = &cards[&1];
        assert_eq!(
            lose["character"]["pvpChestMeter"], 6,
            "no round won, no fill"
        );
        assert!(
            lose["reward"].get("chests").is_none(),
            "no meter chest for the loser"
        );
        assert!(lose["inventory"].get("treasury").is_none());
        assert_eq!(lose["inventory"]["treasuryVersion"], 24_500);
    }

    /// Report #401 (1), with `ARENA_WEAPON_ON_RESULT_CARD` ON: the every-25th-fight weapon
    /// is shown on the 25th fight's own card — `reward.items` plus the same instance
    /// in `inventory.backpack.items`, with `backpackVersion` +1 — won or lost.
    /// Fights 24 and 26 carry nothing, and an unknown count never promises a weapon.
    #[test]
    fn the_twenty_fifth_fight_carries_the_weapon_on_its_card() {
        let weapon_of = |card: &serde_json::Value| card["reward"].get("items").cloned();

        // Winner on fight 25, loser on fight 24.
        let cards = two_nil_cards([0, 0], [Some(24), Some(23)], true);
        let win = &cards[&0];
        let items = weapon_of(win).expect("the 25th fight's card carries the weapon");
        let items = items.as_array().unwrap();
        assert_eq!(items.len(), 1, "exactly one weapon");
        let w = &items[0];
        let template: uuid::Uuid = w["itemTemplateId"].as_str().unwrap().parse().unwrap();
        assert!(
            crate::arena::arena_fight_gift::is_gift_weapon(template),
            "one of the gift's weapons"
        );
        assert_eq!(w["arcaneTier"], 2, "Arcane II");
        assert_eq!(w["temperingLevel"], 0);
        assert!(
            w["id"]
                .as_str()
                .is_some_and(|id| id.parse::<uuid::Uuid>().is_ok())
        );
        assert!(
            w.get("properties")
                .and_then(|p| p.get("ENCHANTING"))
                .is_none_or(|e| e.as_array().is_some_and(|a| a.is_empty())),
            "blank: no enchantments"
        );
        assert_eq!(
            win["inventory"]["backpack"]["items"][0], *w,
            "the same instance in the backpack diff"
        );
        assert_eq!(
            win["inventory"]["backpackVersion"], 385_264,
            "backpack version bumped once"
        );

        let lose = &cards[&1];
        assert!(weapon_of(lose).is_none(), "fight 24 carries no weapon");
        assert!(lose["inventory"].get("backpack").is_none());
        assert_eq!(lose["inventory"]["backpackVersion"], 385_263);

        // The LOSER on its 25th fight is paid too; the winner's 26th is not.
        let cards = two_nil_cards([0, 0], [Some(25), Some(24)], true);
        assert!(
            weapon_of(&cards[&0]).is_none(),
            "fight 26 carries no weapon"
        );
        assert!(
            weapon_of(&cards[&1]).is_some(),
            "a lost 25th fight still pays"
        );

        // Unknown count: no promise on the card.
        let cards = two_nil_cards([0, 0], [None, None], true);
        assert!(weapon_of(&cards[&0]).is_none() && weapon_of(&cards[&1]).is_none());
    }

    /// `ARENA_WEAPON_ON_RESULT_CARD` OFF (the shipped default until a client check, #401):
    /// the 25th fight's card is exactly #539's — no `reward.items`, no backpack diff,
    /// no backpack bump — so the economy writer mints the claimable gift instead.
    #[test]
    fn with_the_flag_off_the_twenty_fifth_fight_card_carries_no_weapon() {
        assert!(
            !crate::arena::arena_fight_gift::weapon_on_result_card(),
            "ships OFF until the client has been checked"
        );
        let cards = two_nil_cards([0, 0], [Some(24), Some(24)], false);
        for slot in [0, 1] {
            let card = &cards[&slot];
            assert!(
                card["reward"].get("items").is_none(),
                "slot {slot}: no weapon on op49"
            );
            assert!(
                card["inventory"].get("backpack").is_none(),
                "slot {slot}: no backpack diff"
            );
            assert_eq!(
                card["inventory"]["backpackVersion"], 385_263,
                "slot {slot}: no bump"
            );
        }
    }

    /// MATCH-END op49 (the victory CARD, `docs/arena-match-end-spec.md`): on the FINAL
    /// round-ending death, the FSM emits ONE op49 `MatchEndMatchMsg` PER PLAYER (right
    /// after the post-PostRound StateTimeout heartbeat), each carrying a ResultsJSON with
    /// `reward.currencies` + `reward.characterXp`, addressed to that player's slot. NOT
    /// emitted on an intermediate (looping) round.
    ///
    /// **propId 16 (`OpponentTrophyCount`)** — the bug the owner saw: the victory card's
    /// opponent row always showed "<name> - 0" cups. Each recipient's op49 propId 16 must
    /// equal the OTHER recipient's own post-match `pvpTrophies` (their ResultsJSON propId
    /// 13 `character.pvpTrophies`), never a hardcoded 0. The two fighters start with
    /// different trophy counts specifically so the two recipients' propId-16 values are a
    /// CONTROL: a builder that echoed one fixed number (0 or otherwise) to both sides
    /// would pass an equality check against a single expected value but fail here.
    #[test]
    fn match_end_emits_op49_per_player_on_final_round() {
        let now = Instant::now();
        // Two named fighters (distinct UUIDs, distinct pre-match trophies) so the op49
        // header carries real winner/loser AND the two recipients' propId-16 opponent-cup
        // values are provably different (see the doc comment above).
        let mk = |name: &str, uuid: &str, pvp_trophies: i64| {
            let mut l = crate::arena::combat::loadout::starter();
            l.display_name = name.into();
            l.character_uuid = uuid.into();
            l.profile_character_json = format!(
                r#"{{"id":"{uuid}","name":"{name}","level":86,"pvpTrophies":{pvp_trophies}}}"#
            );
            l.profile_equipped_json = r#"{"equippedItems":{}}"#.into();
            l
        };
        let mut m = MatchInstance::new(
            2,
            2,
            vec![
                mk("Flappety", "38c987fd-c42b-4ea6-b869-c8d4c03055f9", 755),
                mk("Blank", "1131a037-716c-49cc-b165-32d8ddc14f49", 620),
            ],
            now,
        );
        let live = drive_to_live(&mut m, 2, now);

        let is_op49 = |b: &[u8]| {
            b.len() > 3 && b[1] == 0x36 && arena_proto::parse_netdata(&b[2..]).int(3) == Some(49)
        };

        // Round 1 death LOOPS (best-of-3) — NO op49 on an intermediate round.
        let (d1, t1) = swing_until_death(&mut m, 0, live);
        assert!(
            !d1.iter().any(|(_, b)| is_op49(b)),
            "no op49 on the looping round-1 death"
        );
        assert_eq!(m.phase(), FlowState::NextState);
        let (_s1, live2) = drive_interround_to_live(&mut m, t1);

        // Round 2 death → 2-0 → the MATCH ends. Tick the terminal walk; the op49 burst
        // rides the matchend_step==0 tick (with the StateTimeout heartbeat).
        let (_d2, t) = swing_until_death(&mut m, 0, live2);
        assert_eq!(m.combat.rounds_won, [2, 0], "slot 0 won the match 2-0");
        assert_eq!(m.phase(), FlowState::RoundEnd);

        let mut op49s: Vec<(usize, Vec<u8>)> = Vec::new();
        let step = Duration::from_millis(250);
        for i in 1..=80u32 {
            let out = m.on_tick(2, t + step * i);
            for (slot, b) in out {
                if is_op49(&b) {
                    op49s.push((slot, b));
                }
            }
            if m.phase() == FlowState::Finished {
                break;
            }
        }
        // Exactly ONE op49 per player (2), one to each slot.
        assert_eq!(
            op49s.len(),
            2,
            "one op49 MatchEndMatchMsg per player at match-end"
        );
        let slots: std::collections::BTreeSet<usize> = op49s.iter().map(|(s, _)| *s).collect();
        assert_eq!(
            slots.into_iter().collect::<Vec<_>>(),
            vec![0, 1],
            "one op49 to each slot"
        );

        // Each op49 header has the right winner/loser, and its ResultsJSON parses with
        // the reward fields the card animates.
        let mut own_post_trophies: std::collections::BTreeMap<usize, i64> = Default::default();
        for (slot, b) in &op49s {
            let nd = arena_proto::parse_netdata(&b[2..]);
            assert_eq!(nd.int(3), Some(49), "GMID 49");
            assert_eq!(
                nd.string(5),
                Some("38c987fd-c42b-4ea6-b869-c8d4c03055f9"),
                "winner = slot 0 (Flappety)"
            );
            assert_eq!(
                nd.string(6),
                Some("1131a037-716c-49cc-b165-32d8ddc14f49"),
                "loser = slot 1 (Blank)"
            );
            let rj = nd.string(13).expect("ResultsJSON at propId 13");
            let v: serde_json::Value = serde_json::from_str(rj).expect("ResultsJSON parses");
            assert!(
                v["reward"]["currencies"].is_object(),
                "ResultsJSON has reward.currencies"
            );
            assert!(
                v["reward"]["characterXp"].is_number(),
                "ResultsJSON has reward.characterXp"
            );
            // Owner-approved arena Gems (#390/#391): the 2-0 winner's card shows 6,
            // the loser's 3, and each wallet carries the credited Gems balance.
            let gems = blades_lib::economy::GEMS.to_string();
            let expected = if *slot == 0 { 6 } else { 3 };
            assert_eq!(
                v["reward"]["currencies"][gems.as_str()],
                expected,
                "slot {slot} card Gems"
            );
            assert_eq!(v["wallet"][1]["currencyId"], gems.as_str());
            assert_eq!(
                v["wallet"][1]["balance"], expected,
                "starter wallet held 0 Gems"
            );
            let own_trophies = v["character"]["pvpTrophies"]
                .as_i64()
                .expect("ResultsJSON character.pvpTrophies is a number");
            own_post_trophies.insert(*slot, own_trophies);
        }

        // propId 16 — THE FIX. Each recipient's card must show the OPPONENT's own
        // post-match trophies, never a hardcoded 0, and the two values must differ
        // (the control: Flappety and Blank started at different trophy counts).
        let nd0 = arena_proto::parse_netdata(&op49s.iter().find(|(s, _)| *s == 0).unwrap().1[2..]);
        let nd1 = arena_proto::parse_netdata(&op49s.iter().find(|(s, _)| *s == 1).unwrap().1[2..]);
        let p16_to_slot0 = nd0.int(16).expect("slot 0's op49 carries propId 16");
        let p16_to_slot1 = nd1.int(16).expect("slot 1's op49 carries propId 16");
        assert_eq!(
            p16_to_slot0, own_post_trophies[&1],
            "Flappety's card (slot 0) must show Blank's (slot 1) own post-match trophies"
        );
        assert_eq!(
            p16_to_slot1, own_post_trophies[&0],
            "Blank's card (slot 1) must show Flappety's (slot 0) own post-match trophies"
        );
        assert_ne!(
            p16_to_slot0, p16_to_slot1,
            "CONTROL: the two recipients started with different trophies, so their \
             opponent-cup values must differ — a builder that sent one fixed number \
             (0 or otherwise) to both sides would pass a single equality check but fail here"
        );
    }

    /// BOT MATCH — propId 16 must carry the bot's OWN (drawn) trophy count, not 0.
    ///
    /// The opponent in a solo/bot match is an AI copy built from a real drawn
    /// character's profile (`matchmaker::pick_bot_loadout` + `mark_loadout_as_bot`,
    /// which only appends the `" (AI)"` display-name suffix — it does not touch
    /// `profile_character_json`). So the bot's `pvpTrophies` really is the
    /// matchmaker's "drawn at level N / M trophies" pick, e.g. 140 here. The
    /// human's op49 propId 16 must be THAT character's own post-match trophies,
    /// never a hardcoded 0 — same rule as the PvP test above, just with the
    /// opponent slot marked as a bot.
    #[test]
    fn match_end_opponent_trophy_count_uses_the_bots_own_trophies_in_a_bot_match() {
        let now = Instant::now();
        let mut human = crate::arena::combat::loadout::starter();
        human.display_name = "Flappety".into();
        human.character_uuid = "38c987fd-c42b-4ea6-b869-c8d4c03055f9".into();
        human.profile_character_json =
            r#"{"id":"38c987fd-c42b-4ea6-b869-c8d4c03055f9","name":"Flappety","level":86,"pvpTrophies":600}"#
                .into();
        human.profile_equipped_json = r#"{"equippedItems":{}}"#.into();

        let mut bot = crate::arena::combat::loadout::starter();
        // The matchmaker's bot marker appends " (AI)" to whatever name the drawn
        // character had — the matchmaking log line this scenario echoes was "drawn
        // at level 89 / 140 trophies".
        bot.display_name = "Blank (AI)".into();
        bot.character_uuid = "1131a037-716c-49cc-b165-32d8ddc14f49".into();
        bot.profile_character_json =
            r#"{"id":"1131a037-716c-49cc-b165-32d8ddc14f49","name":"Blank (AI)","level":89,"pvpTrophies":140}"#
                .into();
        bot.profile_equipped_json = r#"{"equippedItems":{}}"#.into();

        // capacity 2, 1 real peer — the solo/bot shape (see
        // `one_ready_still_skips_in_a_solo_bot_match` above).
        let mut m = MatchInstance::new(2, 1, vec![human, bot], now);
        let live = drive_to_live(&mut m, 2, now);

        let is_op49 = |b: &[u8]| {
            b.len() > 3 && b[1] == 0x36 && arena_proto::parse_netdata(&b[2..]).int(3) == Some(49)
        };

        let (d1, t1) = swing_until_death(&mut m, 0, live);
        assert!(
            !d1.iter().any(|(_, b)| is_op49(b)),
            "no op49 on the looping round-1 death"
        );
        let (_s1, live2) = drive_interround_to_live(&mut m, t1);
        let (_d2, t) = swing_until_death(&mut m, 0, live2);
        assert_eq!(
            m.combat.rounds_won,
            [2, 0],
            "the human (slot 0) won the match 2-0"
        );

        let mut op49s: Vec<(usize, Vec<u8>)> = Vec::new();
        let step = Duration::from_millis(250);
        for i in 1..=80u32 {
            let out = m.on_tick(2, t + step * i);
            for (slot, b) in out {
                if is_op49(&b) {
                    op49s.push((slot, b));
                }
            }
            if m.phase() == FlowState::Finished {
                break;
            }
        }
        // The engine still builds (but the peer-address layer never delivers) an
        // op49 for the bot's own slot internally — that internal message is exactly
        // where its own post-match `pvpTrophies` is read from below.
        assert_eq!(
            op49s.len(),
            2,
            "one op49 per fighter slot, including the bot's own"
        );

        let bot_msg = &op49s.iter().find(|(s, _)| *s == 1).unwrap().1;
        let bot_nd = arena_proto::parse_netdata(&bot_msg[2..]);
        let bot_rj = bot_nd
            .string(13)
            .expect("bot's own ResultsJSON at propId 13");
        let bot_v: serde_json::Value = serde_json::from_str(bot_rj).expect("ResultsJSON parses");
        let bot_post_trophies = bot_v["character"]["pvpTrophies"]
            .as_i64()
            .expect("character.pvpTrophies is a number");
        assert!(
            bot_post_trophies > 0,
            "precondition: the bot's own post-match trophies must not already be zero \
             (that would make the assertion below pass vacuously)"
        );

        let human_msg = &op49s.iter().find(|(s, _)| *s == 0).unwrap().1;
        let human_nd = arena_proto::parse_netdata(&human_msg[2..]);
        assert_eq!(
            human_nd.int(16),
            Some(bot_post_trophies),
            "the human's card must show the BOT's own drawn trophy count, never 0"
        );
    }

    /// Drive a 2-0 match for or against the human (slot 0) and return the human's own
    /// post-match `pvpTrophies` from their ResultsJSON — the value `arena_economy`
    /// persists. `peers` is 1 for the solo/bot shape, 2 for PvP.
    fn human_post_trophies_after_match(
        opponent: Loadout,
        peers: usize,
        human_trophies: i64,
        human_wins: bool,
        ranking: crate::arena::ranking::MatchRankingContext,
    ) -> i64 {
        let now = Instant::now();
        let mut human = crate::arena::combat::loadout::starter();
        human.display_name = "LagorPing".into();
        human.character_uuid = "38c987fd-c42b-4ea6-b869-c8d4c03055f9".into();
        human.profile_character_json = format!(
            r#"{{"id":"38c987fd-c42b-4ea6-b869-c8d4c03055f9","name":"LagorPing","level":86,"pvpTrophies":{human_trophies},"matchmakingPvpTrophies":{human_trophies}}}"#
        );
        human.profile_equipped_json = r#"{"equippedItems":{}}"#.into();

        let mut m =
            MatchInstance::new_with_ranking_context(2, peers, vec![human, opponent], now, ranking);
        let live = drive_to_live(&mut m, 2, now);
        let attacker = usize::from(!human_wins);
        let (_d1, t1) = swing_until_death(&mut m, attacker, live);
        let (_s1, live2) = drive_interround_to_live(&mut m, t1);
        let (_d2, t) = swing_until_death(&mut m, attacker, live2);
        let expected_rounds = if human_wins { [2, 0] } else { [0, 2] };
        assert_eq!(
            m.combat.rounds_won, expected_rounds,
            "precondition: drove the requested 2-0 result"
        );

        let step = Duration::from_millis(250);
        for i in 1..=80u32 {
            for (slot, b) in m.on_tick(2, t + step * i) {
                let is_op49 = b.len() > 3
                    && b[1] == 0x36
                    && arena_proto::parse_netdata(&b[2..]).int(3) == Some(49);
                if is_op49 && slot == 0 {
                    let nd = arena_proto::parse_netdata(&b[2..]);
                    let v: serde_json::Value =
                        serde_json::from_str(nd.string(13).expect("ResultsJSON"))
                            .expect("ResultsJSON parses");
                    return v["character"]["pvpTrophies"]
                        .as_i64()
                        .expect("character.pvpTrophies");
                }
            }
        }
        panic!("no op49 reached the human");
    }

    fn human_post_trophies_after_2_0_win(opponent: Loadout, peers: usize) -> i64 {
        human_post_trophies_after_match(
            opponent,
            peers,
            588,
            true,
            crate::arena::ranking::MatchRankingContext::default(),
        )
    }

    /// An opponent at 0 live trophies but bracketed at `matchmaking` — the Meryl Andra
    /// shape from report #224 (bracketed at 455, paid out as if 0).
    fn opponent_loadout(name: &str, matchmaking: Option<i64>) -> Loadout {
        let mut l = crate::arena::combat::loadout::starter();
        l.display_name = name.into();
        l.character_uuid = "1131a037-716c-49cc-b165-32d8ddc14f49".into();
        let mm = matchmaking
            .map(|v| format!(r#","matchmakingPvpTrophies":{v}"#))
            .unwrap_or_default();
        l.profile_character_json = format!(
            r#"{{"id":"1131a037-716c-49cc-b165-32d8ddc14f49","name":"{name}","level":89,"pvpTrophies":0{mm}}}"#
        );
        l.profile_equipped_json = r#"{"equippedItems":{}}"#.into();
        l
    }

    /// Drive a 2-0 PvP match (slot 0 wins) and return BOTH sides' post-match
    /// `pvpTrophies` from their own ResultsJSON. `test_slot` marks that fighter as
    /// a developer's device-locked alt the way the matchmaker does.
    fn both_cards(test_slot: Option<usize>) -> [serde_json::Value; 2] {
        let now = Instant::now();
        let mut fighters = vec![
            opponent_loadout("Winner", None),
            opponent_loadout("Loser", None),
        ];
        fighters[0].character_uuid = "38c987fd-c42b-4ea6-b869-c8d4c03055f9".into();
        for (i, f) in fighters.iter_mut().enumerate() {
            f.profile_character_json = format!(
                r#"{{"id":"{}","name":"{}","level":86,"pvpTrophies":500,"matchmakingPvpTrophies":500}}"#,
                f.character_uuid, f.display_name
            );
            if test_slot == Some(i) {
                crate::arena::matchmaker::mark_loadout_as_test(f);
            }
        }
        let mut m = MatchInstance::new_with_ranking_context(
            2,
            2,
            fighters,
            now,
            crate::arena::ranking::MatchRankingContext::default(),
        );
        let live = drive_to_live(&mut m, 2, now);
        let (_d1, t1) = swing_until_death(&mut m, 0, live);
        let (_s1, live2) = drive_interround_to_live(&mut m, t1);
        let (_d2, t) = swing_until_death(&mut m, 0, live2);
        assert_eq!(m.combat.rounds_won, [2, 0], "precondition: slot 0 won 2-0");
        let mut got = [None, None];
        let step = Duration::from_millis(250);
        for i in 1..=80u32 {
            for (slot, b) in m.on_tick(2, t + step * i) {
                let is_op49 = b.len() > 3
                    && b[1] == 0x36
                    && arena_proto::parse_netdata(&b[2..]).int(3) == Some(49);
                if is_op49 {
                    let nd = arena_proto::parse_netdata(&b[2..]);
                    let v: serde_json::Value =
                        serde_json::from_str(nd.string(13).expect("ResultsJSON")).unwrap();
                    got[slot] = Some(v);
                }
            }
            if got.iter().all(Option::is_some) {
                break;
            }
        }
        let [a, b] = got;
        [a.expect("slot 0 card"), b.expect("slot 1 card")]
    }

    fn both_post_trophies(test_slot: Option<usize>) -> [i64; 2] {
        both_cards(test_slot).map(|v| v["character"]["pvpTrophies"].as_i64().expect("pvpTrophies"))
    }

    /// Owner default 2026-11-24 (`TEST_SIDE_EARNS_ARENA_REWARDS = false`): the
    /// (TST) side earns nothing — its alt would carry it back to the parent on
    /// unlock — while the normal player is still paid as against an AI copy.
    #[test]
    fn the_test_side_earns_no_arena_rewards() {
        assert!(!crate::dev_alt_lock::TEST_SIDE_EARNS_ARENA_REWARDS);
        let xp = |v: &serde_json::Value| v["reward"]["characterXp"].as_i64().unwrap_or(0);
        let played =
            |v: &serde_json::Value| v["character"]["numberPvpMatchPlayed"].as_i64().unwrap_or(0);
        // Control: two players are both paid.
        let control = both_cards(None);
        assert!(
            xp(&control[0]) > 0 && xp(&control[1]) > 0,
            "control pays both"
        );
        for test_slot in [0usize, 1] {
            let cards = both_cards(Some(test_slot));
            let normal = 1 - test_slot;
            assert_eq!(
                xp(&cards[test_slot]),
                0,
                "test side slot {test_slot} unpaid"
            );
            assert_eq!(played(&cards[test_slot]), 0, "test side match not counted");
            assert!(xp(&cards[normal]) > 0, "the normal player is still paid");
            assert_eq!(played(&cards[normal]), 1);
        }
    }

    /// Owner, 2026-11-24: NO ONE gains or loses cups in a fight with a (TST)
    /// character — not the test side, not the normal player — whichever side the
    /// test character is on and whichever side wins.
    #[test]
    fn a_test_character_fight_moves_no_cups_for_either_side() {
        // Control: the same fight between two players does move cups.
        let control = both_post_trophies(None);
        assert_ne!(
            control,
            [500, 500],
            "control: a fight between players moves cups"
        );
        assert_eq!(
            both_post_trophies(Some(0)),
            [500, 500],
            "test character won"
        );
        assert_eq!(
            both_post_trophies(Some(1)),
            [500, 500],
            "test character lost"
        );
    }

    /// A between-rounds loadout change keeps the (TST) mark: the reloaded
    /// loadout is built from the character row, which carries no account flag.
    #[test]
    fn a_between_rounds_reload_keeps_the_test_mark() {
        let mut fighters = vec![
            opponent_loadout("Normal", None),
            opponent_loadout("Pixelle", None),
        ];
        crate::arena::matchmaker::mark_loadout_as_test(&mut fighters[1]);
        let mut m = MatchInstance::new(2, 2, fighters, Instant::now());
        m.combat.fighters[1].adopt_between_rounds_loadout(opponent_loadout("Pixelle", None));
        m.combat.fighters[0].adopt_between_rounds_loadout(opponent_loadout("Normal", None));
        assert!(crate::arena::matchmaker::is_test_loadout(
            &m.combat.fighters[1].loadout
        ));
        assert_eq!(m.combat.fighters[1].loadout.display_name, "Pixelle (TST)");
        assert!(!crate::arena::matchmaker::is_test_loadout(
            &m.combat.fighters[0].loadout
        ));
    }

    #[test]
    fn the_test_marker_is_the_account_flag_and_labels_both_names() {
        let mut lo = opponent_loadout("Pixelle", None);
        assert!(!crate::arena::matchmaker::is_test_loadout(&lo));
        // The label alone is not the marker: a name cannot make a fight a test one.
        lo.display_name = "Pixelle (TST)".into();
        assert!(!crate::arena::matchmaker::is_test_loadout(&lo));
        crate::arena::matchmaker::mark_loadout_as_test(&mut lo);
        crate::arena::matchmaker::mark_loadout_as_test(&mut lo);
        assert!(crate::arena::matchmaker::is_test_loadout(&lo));
        assert_eq!(lo.display_name, "Pixelle (TST)", "op50 name, labelled once");
        let profile: serde_json::Value = serde_json::from_str(&lo.profile_character_json).unwrap();
        assert_eq!(profile["name"], "Pixelle (TST)", "op54 profile name");
    }

    /// Ranking v2 default: human-vs-human pays the normal fixed human delta plus
    /// the flat participation award while the pair is under the daily cap. A
    /// `matchmakingPvpTrophies` on the opponent no longer changes the trophy award
    /// in the default mode.
    #[test]
    fn h2h_default_pays_the_flat_award() {
        let got = human_post_trophies_after_2_0_win(opponent_loadout("Meryl Andra", Some(455)), 2);
        assert_eq!(got, 588 + 40 + 50);
    }

    /// #949: under the 8000 rule the card pays the human's own daily bonus count
    /// (slot 0), not the pair's: +32 for a 2-0 win, +15 while under 3 fights.
    #[test]
    fn h2h_8000_rule_pays_the_slots_own_daily_bonus() {
        let ctx = |own_today: usize| crate::arena::ranking::MatchRankingContext {
            config: crate::arena::ranking::RankingConfig {
                cups_rule: crate::arena::ranking::CupsRule::Haudrauf8000,
                ..Default::default()
            },
            h2h_pair_matches_today: 0,
            h2h_bonus_fights_today: vec![own_today, 0],
            ..Default::default()
        };
        let opp = || opponent_loadout("Meryl Andra", Some(455));
        assert_eq!(human_post_trophies_after_match(opp(), 2, 588, true, ctx(2)), 588 + 47);
        assert_eq!(human_post_trophies_after_match(opp(), 2, 588, true, ctx(3)), 588 + 32);
        assert_eq!(human_post_trophies_after_match(opp(), 2, 8000, false, ctx(0)), 8000 - 12);
        // An AI copy is an AI opponent: +24 for the 2-0, no bonus.
        let mut bot = opp();
        bot.display_name = "Meryl Andra (AI)".into();
        assert_eq!(human_post_trophies_after_match(bot, 1, 588, true, ctx(0)), 588 + 24);
    }

    #[test]
    fn h2h_flat_final_trophies_still_floor_at_zero() {
        let got = human_post_trophies_after_match(
            opponent_loadout("Meryl Andra", Some(455)),
            2,
            5,
            false,
            crate::arena::ranking::MatchRankingContext {
                config: crate::arena::ranking::RankingConfig::default(),
                h2h_pair_matches_today: 3,
                realm: crate::realm::Realm::Real,
                ..Default::default()
            },
        );
        assert_eq!(got, 0);
    }

    /// The new-app world: a match the matchmaker resolved in the new world hands
    /// the economy writer outcomes stamped with that world, so they are persisted
    /// onto the player's copy (`arena_economy::install` scopes the write). The
    /// control: the same match in the real world is stamped real.
    #[test]
    fn a_new_app_match_records_its_result_in_the_new_world() {
        const HUMAN: &str = "38c987fd-c42b-4ea6-b869-c8d4c03055f9";
        for realm in [crate::realm::Realm::NewApp, crate::realm::Realm::Real] {
            crate::arena::arena_economy::TEST_RECORDED.with(|r| r.borrow_mut().clear());
            human_post_trophies_after_match(
                opponent_loadout("Meryl Andra", Some(455)),
                2,
                588,
                true,
                crate::arena::ranking::MatchRankingContext {
                    realm,
                    ..Default::default()
                },
            );
            let recorded = crate::arena::arena_economy::TEST_RECORDED
                .with(|r| r.borrow().clone());
            let human: Vec<_> = recorded
                .iter()
                .filter(|o| o.character_id.to_string() == HUMAN)
                .collect();
            assert_eq!(human.len(), 1, "{realm:?}: one outcome for the human");
            assert_eq!(human[0].realm, realm);
            assert!(
                recorded.iter().all(|o| o.realm == realm),
                "{realm:?}: every side of the match is written to the same world"
            );
        }
    }

    /// Ranking v2 default: bot matches use the fixed AI award, so the copied
    /// character's old live/matchmaking trophy spread cannot recreate the +1 bug.
    #[test]
    fn bot_default_uses_fixed_ai_award() {
        let got =
            human_post_trophies_after_2_0_win(opponent_loadout("Meryl Andra (AI)", Some(455)), 1);
        assert_eq!(got, 588 + 32);
    }

    /// The fixed default also covers unrated copies; missing mimic trophies must
    /// not drop a win back to the old tiny Elo payout.
    #[test]
    fn unrated_bot_still_uses_fixed_ai_award() {
        for mm in [None, Some(0)] {
            let got =
                human_post_trophies_after_2_0_win(opponent_loadout("Meryl Andra (AI)", mm), 1);
            assert_eq!(
                got,
                588 + 32,
                "matchmakingPvpTrophies {mm:?} must not affect fixed mode"
            );
        }
    }

    /// THE REPORTED BUG: "first match I got paralysed from a block."
    ///
    /// The same poison-heavy attacker as the test below, but with NO Paralyze spell.
    /// `paralyze_rank` is 0, and `paralyze_damage_threshold` used to substitute rank 1
    /// via `rank.max(1)` — so a plain poison WEAPON ENCHANT paralysed people, and an
    /// optimal block was no defence (it zeroes physical damage but only rating-reduces
    /// elemental, so half the poison still reaches `damage_history`). With a 5 s poison
    /// window and a 2 s lock, the next tick re-paralysed: a stun-lock from behind a
    /// raised shield.
    #[test]
    fn a_poison_enchant_alone_does_not_paralyse() {
        use crate::arena::combat::state::{ActorStateType, DamageType, WeaponProfile};
        use crate::arena::combat::tables::Weight;
        let now = Instant::now();
        let poison = {
            let mut l = crate::arena::combat::loadout::starter();
            l.weapon = WeaponProfile {
                primary_type: Some(DamageType::Slashing),
                base_by_type: vec![(DamageType::Slashing, 60.0)],
                weight: Some(Weight::Light),
            };
            l.enchants = vec![(DamageType::Poison, 10)];
            assert_eq!(
                l.paralyze_rank, 0,
                "precondition: no Paralyze spell equipped"
            );
            l
        };
        let mut m = MatchInstance::new(
            2,
            2,
            vec![poison, crate::arena::combat::loadout::starter()],
            now,
        );
        let live = drive_to_live(&mut m, 2, now);
        let is_op51_paralyze = |b: &[u8]| {
            b.len() > 5
                && b[1] == 0x36
                && arena_proto::parse_netdata(&b[2..]).int(3) == Some(51)
                && arena_proto::parse_netdata(&b[2..]).int(5) == Some(9)
        };
        let mut t = live;
        let mut poisoned = false;
        for _ in 0..12 {
            t += Duration::from_millis(500);
            let out = swing(&mut m, 0, t);
            assert!(
                !out.iter().any(|(_, b)| is_op51_paralyze(b)),
                "a poison enchant with no Paralyze spell must never paralyse"
            );
            // Poisoned (status 4) SHOULD still land — otherwise this passes vacuously
            // because no poison accumulated at all.
            poisoned |= out.iter().any(|(_, b)| {
                b.len() > 5
                    && b[1] == 0x36
                    && arena_proto::parse_netdata(&b[2..]).int(3) == Some(51)
                    && arena_proto::parse_netdata(&b[2..]).int(5) == Some(7)
            });
            if m.combat.fighters[1].is_dead() {
                break;
            }
        }
        assert!(
            poisoned,
            "precondition: the Poisoned condition must still land"
        );
        assert_ne!(
            m.combat.fighters[1].actor_state(),
            ActorStateType::Paralyzed,
            "and the target is never locked"
        );
    }

    /// PARALYSE (§5.4): CASTING the Paralyze spell paralyses. Nothing else does.
    ///
    /// This used to swing a poison-ENCHANTED weapon and assert paralysis, which is the
    /// bug it now guards against — see `a_poison_enchant_alone_does_not_paralyse`.
    /// Paralysis comes from the cast, via `try_paralyze` on the Paralyze tag arm:
    /// the spell's own venom crossing the spell's own `_damageToCauseParalyze`. That
    /// is what s506 recorded — "every Paralyzed(3.1 s) apply is immediately preceded
    /// by a big Poisoned(4.89 s) apply" (arena-status-resistance-spec.md §5.4) — and
    /// the accumulated damage is the CASTER's, not any poison the target has taken.
    #[test]
    fn casting_paralyze_paralyses_and_locks_inputs() {
        use crate::arena::combat::state::ActorStateType;
        let now = Instant::now();
        let mut m = MatchInstance::new(
            2,
            2,
            vec![
                crate::arena::combat::loadout::starter(),
                crate::arena::combat::loadout::starter(),
            ],
            now,
        );
        let live = drive_to_live(&mut m, 2, now);
        m.combat.fighters[0].magicka = 100_000;

        // Paralyze deals its own poison on impact; a single cast may not cross the
        // threshold, so cast until it does (or give up and fail loudly).
        let paralyze = crate::arena::combat::gamedata::ids::PARALYZE;
        let mut frame = vec![
            0xBE, 0x36, 0x04, 0x1F, 0x70, 0x77, 0x0A, 0x35, 0x02, 0x00, 0x00, 0x38, 0x03, 0x25,
            0x24, 0x00,
        ];
        frame.extend_from_slice(paralyze.as_bytes());

        let is_op51_paralyze = |b: &[u8]| {
            b.len() > 5
                && b[1] == 0x36
                && arena_proto::parse_netdata(&b[2..]).int(3) == Some(51)
                && arena_proto::parse_netdata(&b[2..]).int(5) == Some(9)
        };

        let mut t = live;
        let mut saw = false;
        for _ in 0..10 {
            t += Duration::from_millis(600);
            m.combat.fighters[0].magicka = 100_000; // never let the cost gate the test
            let mut out = m.on_c2s(0, &frame, t);
            out.extend(m.on_tick(2, t + Duration::from_millis(1500)));
            if out.iter().any(|(_, b)| is_op51_paralyze(b)) {
                saw = true;
                break;
            }
            if m.combat.fighters[1].is_dead() {
                break;
            }
        }
        assert!(saw, "casting Paralyze must land Paralyzed (op51 status 9)");
        assert_eq!(
            m.combat.fighters[1].actor_state(),
            ActorStateType::Paralyzed,
            "the target is in the Paralyzed actor-state"
        );
        assert!(
            m.combat.fighters[1].is_paralyzed(),
            "and its combat inputs are LOCKED"
        );
    }

    /// Push a bare status onto a fighter, with no DoT and no transient resistance.
    /// Used by the regen-suppression scenarios below, which care only about the
    /// status being ACTIVE, not about anything it ticks.
    #[cfg(test)]
    fn push_status(
        f: &mut crate::arena::combat::state::Fighter,
        effect: crate::arena::combat::state::StatusEffectType,
        now: Instant,
        expires_at: Instant,
    ) {
        use crate::arena::combat::state::{ActiveEffect, DamageType};
        f.effects.push(ActiveEffect {
            effect,
            damage_type: DamageType::None,
            value: 0.0,
            per_tick_damage: 0.0,
            expires_at,
            last_tick: now,
            is_transient_resist: false,
        });
    }

    /// A gmid-46 `PlayerCombatInputActivate` carrying `_isWithinBlockZone` — the
    /// ONLY way a real client raises a guard. Mirrors `roundtrip_s506::act_frame_zone`,
    /// kept local because that module is private.
    #[cfg(test)]
    fn zone_frame(held: bool, block_zone: bool) -> Vec<u8> {
        let mut w = arena_proto::NetDataWriter::new();
        w.int(0, 565)
            .byte(1, 56)
            .byte(2, 3)
            .byte(3, 46)
            .bool(4, held)
            .float(5, 0.0)
            .bool(6, block_zone);
        let mut f = crate::arena::combat::messages::frame_for_test(w.finish());
        f[0] = 0x84;
        f
    }

    /// THE PRODUCTION PATH: a guard raised the way a real client raises one, held
    /// for a realistic time, then swung into.
    ///
    /// Every existing high-block test raises the guard by writing
    /// `actor_state`/`blocking_side`/`blocking_until`/`block_raised_at` directly
    /// (`resolve::report_31_high_block_stun::raise_guard`). That skips `on_c2s`, and
    /// with it the only question that matters in play: how long has the guard been up
    /// when the swing lands?
    ///
    /// `block_phase` returns Optimal only while `held < BLOCK_OPTIMAL_TIME_SECS`
    /// (2.0 s), and a block-zone press sets `blocking_until = now + BLOCK_LEAK_GUARD`
    /// (8 s). A player who presses block and waits — the normal way anyone plays —
    /// is therefore LATE from 2 s onward, and a late block does not stun.
    ///
    /// Retail disagrees sharply: across session 615, genuinely blocked hits split
    /// **292 optimal to 15 late**. Optimal is the ordinary case there, not a timing
    /// feat. This test pins the discrepancy so it is measured rather than argued.
    #[test]
    fn a_held_guard_raised_through_the_real_input_path() {
        use crate::arena::combat::state::{ActorStateType, BlockPhase};
        let (mut m, _t0, live) = live_inst_at(2);

        // Slot 0 presses block exactly as the client does.
        let press = live + Duration::from_millis(100);
        m.on_c2s(0, &zone_frame(true, true), press);
        assert_eq!(
            m.combat.fighters[0].actor_state(),
            ActorStateType::Blocking,
            "the block-zone press must raise the guard"
        );

        // Immediately: Optimal.
        assert_eq!(
            m.combat.fighters[0].block_phase(press + Duration::from_millis(300)),
            Some(BlockPhase::Optimal),
            "a freshly raised guard is Optimal"
        );

        // Still holding 2.5 s later — the guard is still UP (the 8 s leak guard has
        // not expired), but the phase has decayed to Late.
        let later = press + Duration::from_millis(2500);
        assert!(
            m.combat.fighters[0]
                .blocking_until
                .is_some_and(|u| later < u),
            "the guard is still up at +2.5 s"
        );
        assert_eq!(
            m.combat.fighters[0].block_phase(later),
            Some(BlockPhase::Late),
            "a guard HELD for 2.5 s decays to Late — this is why holding block never stuns"
        );
    }

    /// TWO GHOSTS: one times a high block, the other swings into it — and the
    /// attacker is stunned. End to end, through the real input path.
    ///
    /// This is the mechanic as retail intends it. Optimal is a TIMING FEAT: the
    /// defender raises the guard just as the swing is expected, and
    /// `BLOCK_OPTIMAL_TIME_SECS` (2.0 s) is the window that earns the stun. Held
    /// longer, the guard decays to Late and stuns nothing — see
    /// `a_held_guard_raised_through_the_real_input_path`.
    ///
    /// The block goes up via c2s gmid 46 with `_isWithinBlockZone`, which is the only
    /// way a real client raises a guard. Every other high-block test writes the
    /// fighter's fields directly and therefore cannot tell whether the production
    /// path works at all.
    #[test]
    fn a_timed_high_block_through_the_real_input_path_stuns_the_attacker() {
        use crate::arena::combat::state::{ActorStateType, BlockPhase, StatusEffectType};
        let (mut m, _t0, live) = live_inst_at(2);

        // Slot 1 is about to swing. Slot 0 times its guard to go up just before —
        // this is the press a skilled player makes when they read the wind-up.
        let raise = live + Duration::from_millis(500);
        m.on_c2s(0, &zone_frame(true, true), raise);
        assert_eq!(m.combat.fighters[0].actor_state(), ActorStateType::Blocking);

        // The swing lands 300 ms later — comfortably inside the 2 s optimal window,
        // and about the wind-up a real attacker telegraphs.
        let swing_at = raise + Duration::from_millis(300);
        assert_eq!(
            m.combat.fighters[0].block_phase(swing_at),
            Some(BlockPhase::Optimal),
            "the timed guard must still be OPTIMAL when the swing arrives"
        );

        let attacker_obj = m.fighter_avatar_id(1) as i64;
        let out = swing(&mut m, 1, swing_at);

        // The ATTACKER is staggered — op51 status 3 addressed to its own actor id.
        // Retail agrees on who: across 292 genuinely optimal-blocked hits in session
        // 615, 103 staggered the attacker against 13 the defender.
        let staggered_attacker = out.iter().any(|(_, f)| {
            f.len() > 5 && f[1] == 0x36 && {
                let nd = arena_proto::parse_netdata(&f[2..]);
                nd.int(3) == Some(51)
                    && nd.int(5) == Some(StatusEffectType::Staggered as u16 as i64)
                    && nd.int(0) == Some(attacker_obj)
            }
        });
        assert!(
            staggered_attacker,
            "a swing into a TIMED high block must stun the attacker (op51 status 3 on the attacker)"
        );

        // And the engine agrees internally, not just on the wire.
        assert!(
            m.combat.fighters[1].is_staggered(swing_at + Duration::from_millis(100)),
            "the attacker is in the staggered state after being blocked"
        );
    }

    /// Two ghosts, one frozen: STAMINA must stop regenerating for the duration.
    ///
    /// Measured in retail, session 615 actor 431, from the packed pools carried on
    /// the wire — a controlled experiment inside a single actor:
    ///
    /// ```text
    ///   frame     state      H     S     M
    ///   4394351   —         414    70   523
    ///   4394358   frozen    403    26   531
    ///   4394366   frozen    404    26   535
    ///   4394371   frozen    404    26   533
    ///   4394520   REMOVED   205    10   204
    ///   4394528   —         206    60   225
    /// ```
    ///
    /// Stamina pinned at exactly 26 across five consecutive samples while health AND
    /// magicka rise in the very same frames, then resumes the instant Frozen lapses.
    /// Being stamina-specific, it is not a global regen pause.
    ///
    /// Retail never announces this. Across 7,051 op51 messages in six fully-walked
    /// sessions `BlockStaminaRegen`(51) was sent ZERO times, so the suppression is an
    /// intrinsic property of `Frozen` itself rather than a companion status —
    /// emitting 51 would invent traffic retail never sent.
    #[test]
    fn a_frozen_fighter_does_not_regenerate_stamina() {
        use crate::arena::combat::state::StatusEffectType;
        let (mut m, _t0, live) = live_inst_at(2);

        // Spend both pools so there is headroom to regenerate into, then let one tick
        // pass to prove regen IS running before we freeze anything. Without this
        // control the test would also pass on a fighter that simply never regenerates.
        m.combat.last_regen_tick = live;
        m.combat.fighters[1].stamina = m.combat.fighters[1].max_stamina / 2;
        m.combat.fighters[1].magicka = m.combat.fighters[1].max_magicka / 2;
        let baseline = m.combat.fighters[1].stamina;
        let mut t = live + Duration::from_millis(1100);
        m.on_tick(2, t);
        assert!(
            m.combat.fighters[1].stamina > baseline,
            "control: an unfrozen fighter must regenerate stamina ({baseline} → {})",
            m.combat.fighters[1].stamina
        );

        // 3.125 s is a real observed duration (s615 #4394357). Retail scales the
        // shipped 5 s by resistance, so this is deliberately not the flat constant.
        let frozen_until = t + Duration::from_secs_f32(3.125);
        push_status(
            &mut m.combat.fighters[1],
            StatusEffectType::Frozen,
            t,
            frozen_until,
        );
        let stam_at = m.combat.fighters[1].stamina;
        let mag_at = m.combat.fighters[1].magicka;

        for _ in 0..3 {
            t += Duration::from_millis(1000);
            m.on_tick(2, t);
            if t < frozen_until {
                assert_eq!(
                    m.combat.fighters[1].stamina, stam_at,
                    "stamina must not regenerate while Frozen"
                );
            }
        }

        // MAGICKA is untouched — the suppression is per-channel, exactly as the
        // capture shows (magicka rose 531→535 while stamina was pinned).
        assert!(
            m.combat.fighters[1].magicka > mag_at,
            "Frozen must not suppress MAGICKA regen ({mag_at} → {})",
            m.combat.fighters[1].magicka
        );

        // …and stamina resumes once the status lapses.
        t += Duration::from_millis(2000);
        m.on_tick(2, t);
        assert!(
            m.combat.fighters[1].stamina > stam_at,
            "stamina must resume once Frozen lapses ({stam_at} → {})",
            m.combat.fighters[1].stamina
        );
    }

    /// The mirror for shock: `Enervated`(6) stops MAGICKA regeneration.
    ///
    /// Retail, s615 actor 806, `Enervated dur=2.515625`: magicka pinned at exactly 79
    /// for nine consecutive samples over ~3 s while stamina in the identical rows
    /// climbs 160→252, then resumes on removal. `BlockMagickaRegen`(52) was likewise
    /// never sent in any captured session.
    ///
    /// A pool can still be SPENT while suppressed — retail shows magicka dropping
    /// 577→134 on a cast mid-Enervated, then flat at 134. Only regeneration stops.
    #[test]
    fn an_enervated_fighter_does_not_regenerate_magicka() {
        use crate::arena::combat::state::StatusEffectType;
        let (mut m, _t0, live) = live_inst_at(2);

        m.combat.last_regen_tick = live;
        m.combat.fighters[1].magicka = m.combat.fighters[1].max_magicka / 2;
        m.combat.fighters[1].stamina = m.combat.fighters[1].max_stamina / 2;
        let baseline = m.combat.fighters[1].magicka;
        let mut t = live + Duration::from_millis(1100);
        m.on_tick(2, t);
        assert!(
            m.combat.fighters[1].magicka > baseline,
            "control: an un-enervated fighter must regenerate magicka ({baseline} → {})",
            m.combat.fighters[1].magicka
        );

        let until = t + Duration::from_secs_f32(2.515625);
        push_status(
            &mut m.combat.fighters[1],
            StatusEffectType::Enervated,
            t,
            until,
        );
        let mag_at = m.combat.fighters[1].magicka;
        let stam_at = m.combat.fighters[1].stamina;

        for _ in 0..2 {
            t += Duration::from_millis(1000);
            m.on_tick(2, t);
            if t < until {
                assert_eq!(
                    m.combat.fighters[1].magicka, mag_at,
                    "magicka must not regenerate while Enervated"
                );
            }
        }

        assert!(
            m.combat.fighters[1].stamina > stam_at,
            "Enervated must not suppress STAMINA regen ({stam_at} → {})",
            m.combat.fighters[1].stamina
        );
    }

    #[test]
    fn ability_cast_deals_spell_damage() {
        let (mut m, t0) = live_inst(2); // → live round

        // A casts an ability (op37 RequestExecuteAbility).
        let mut req = vec![
            0xBE, 0x36, 0x04, 0x1F, 0x70, 0x77, 0x0A, 0x35, 0x02, 0x00, 0x00, 0x38, 0x03, 0x25,
            0x24, 0x00,
        ];
        req.extend_from_slice(b"7fc15804-1637-40a9-8dcc-3ea1eb0f778d");
        let out = m.on_c2s(0, &req, t0);

        // PerformExecuteAbility (38) echoed (gmid byte at index 13).
        assert!(
            out.iter().any(|(_, b)| b.get(13) == Some(&38)),
            "PerformExecuteAbility echoed"
        );

        // The CAST echoes immediately; the IMPACT does not. Lightning Bolt ships
        // `channelDuration` 0.5 s, so its damage now lands after the wind-up rather
        // than at the moment the button is pressed. This test advances a CLOCK — it
        // does not relax an assertion; the damage source below is unchanged. Same
        // treatment the swing tests got when tracker #21 moved impact to match the
        // animation.
        assert!(
            !out.iter().any(
                |(_, b)| b[1] == 0x36 && arena_proto::parse_netdata(&b[2..]).int(3) == Some(50)
            ),
            "a spell with a 0.5 s wind-up must NOT have dealt damage at cast time",
        );
        let landed = m.on_tick(2, t0 + Duration::from_millis(600));

        // A ReceiveDamage with Spell source (propId 6 = 2).
        let rd = landed
            .iter()
            .find(|(_, b)| b[1] == 0x36 && arena_proto::parse_netdata(&b[2..]).int(3) == Some(50))
            .expect("ReceiveDamage present once the wind-up has elapsed");
        assert_eq!(
            arena_proto::parse_netdata(&rd.1[2..]).int(6),
            Some(2),
            "Spell damage source"
        );

        // The same ability is on cooldown immediately after.
        assert!(m.on_c2s(0, &req, t0).is_empty(), "ability on cooldown");
    }

    /// BLOCK as a c2s input, with the CORRECTED asymmetric model (§4.4): a
    /// `PlayerBlockingStateChange` (41) raises the sender's guard; a subsequent swing on
    /// the SAME side is an OPTIMAL block that NEGATES physical (×0) but only HALVES
    /// elemental (×0.5) — so a poison/shock weapon still lands its halved elemental.
    /// (The attacker's first auto-swing is Right, so B must guard Right for optimal.)
    #[test]
    fn block_input_reduces_incoming_damage() {
        let (mut m, t0) = live_inst(2);
        let full = m.fighter_health(1);

        // The starter weapon's per-swing physical vs elemental split (Light, combo-0):
        // Slashing = weapon_base_for_level(30, Light) ≈ 77.4; Shock = 13.73×2 = 27.46.
        // An UN-guarded reference hit (fresh match) → total ≈ 105.
        let (mut m_open, t_open) = live_inst(2);
        let open_before = m_open.fighter_health(1);
        swing(&mut m_open, 0, t_open);
        let open_dealt = open_before - m_open.fighter_health(1);
        assert!(
            open_dealt >= 100,
            "un-guarded reference hit is the full ~105, got {open_dealt}"
        );

        // Build B's (slot 1) PlayerBlockingStateChange (41), guarding RIGHT (the side the
        // attacker's first auto-swing uses). NetData {0:player obj · 1:55 · 2:role · 3:41
        // · 4:3 (ActiveSide::Right)}.
        let mut block = {
            let mut w = arena_proto::NetDataWriter::new();
            w.int(0, m.combat.fighters[1].player_net_object_id)
                .byte(1, 55)
                .byte(2, 3)
                .byte(3, 41) // PlayerBlockingStateChange
                .byte(4, 3); // ActiveSide::Right
            messages::frame_for_test(w.finish())
        };
        block[0] = 0x84; // c2s marker

        // The block frame itself: no DAMAGE, but it does relay the guard state so the
        // shield actually appears (report #5 — this used to assert no s2c at all).
        let out = m.on_c2s(1, &block, t0);
        assert!(
            !out.is_empty(),
            "a block input must relay the blocking state"
        );
        // …plus the Blocking (1) status op51 retail sends with it.
        let is_blocking_status = |f: &[u8]| {
            let nd = arena_proto::parse_netdata(&f[2..]);
            nd.int(3) == Some(51) && nd.int(5) == Some(1)
        };
        assert!(
            out.iter()
                .all(|(_, f)| messages::is_player_blocking_state_change(f) || is_blocking_status(f)),
            "a block emits only the gmid-41 relay and the Blocking status, never damage"
        );
        assert!(
            out.iter().any(|(_, f)| is_blocking_status(f)),
            "the guard coming up must announce the Blocking status"
        );
        assert_eq!(
            m.fighter_health(1),
            full,
            "the block itself deals no damage"
        );

        // A (slot 0) swings Right into B's guard → OPTIMAL block. B's blocking item is
        // the starter's Chaurus Shield alone (R0 240, boost 1.0 → R 480): the physical
        // budget is 480 · 1.6 · 0.1 = 76.8 and the elemental one 480 · 0.82 · 0.1 =
        // 39.36. A's starter hit is 81 Slashing + 23.84 Shock (the open ~105), so
        // 81 − 76.8 = 4.2 and the Shock sits at its 5 % floor, 1.19: 5.39 → 5 HP.
        let dmg = swing(&mut m, 0, t0 + Duration::from_millis(600));
        assert!(
            !dmg.is_empty(),
            "the swing still resolves (ReceiveDamage emitted)"
        );
        let opt_dealt = full - m.fighter_health(1);
        assert_eq!(
            opt_dealt, 4,
            "flat optimal budgets against the open {open_dealt}"
        );
        // The ReceiveDamage carries the WasOptimalBlocking flag (propId 7 bit3).
        let rd = dmg
            .iter()
            .find(|(_, b)| b[1] == 0x36 && arena_proto::parse_netdata(&b[2..]).int(3) == Some(50))
            .expect("ReceiveDamage");
        let flags = arena_proto::parse_netdata(&rd.1[2..]).int(7).unwrap_or(0);
        assert!(
            flags & 0b1000 != 0,
            "WasOptimalBlocking flag set on a same-side block"
        );

        // Sanity: an UN-guarded target still takes full damage — a fresh match.
        let (mut m2, t2) = live_inst(2);
        let before = m2.fighter_health(1);
        swing(&mut m2, 0, t2);
        assert!(
            m2.fighter_health(1) < before,
            "an un-guarded target takes damage (block didn't break attacks)"
        );
    }

    /// A block window auto-expires: after `BLOCK_WINDOW` a stale guard no longer
    /// reduces damage (so a one-time block can't make a fighter unkillable).
    #[test]
    fn block_window_expires() {
        let (mut m, t0) = live_inst(2);
        let mut block = {
            let mut w = arena_proto::NetDataWriter::new();
            w.int(0, m.combat.fighters[1].player_net_object_id)
                .byte(1, 55)
                .byte(2, 3)
                .byte(3, 41)
                .byte(4, 1);
            messages::frame_for_test(w.finish())
        };
        block[0] = 0x84;
        m.on_c2s(1, &block, t0); // B guards Middle
        let full = m.fighter_health(1);
        // Well past the 2s window → the guard has lapsed; a Middle swing now lands.
        let late = t0 + Duration::from_secs(3);
        swing(&mut m, 0, late);
        assert!(
            m.fighter_health(1) < full,
            "after the block window expires, the hit lands"
        );
    }

    /// BUG-2 (emotes): a `PlayEmote` (72) is echoed back as `PlayEmote` (72) — retail's own shape
    /// to BOTH the emoter (server-authoritative echo → the emoter's own animation plays)
    /// and the opponent (so it displays on the other screen). Both frames carry the
    /// EMOTER's avatar obj + the emote id. No damage; no phase change.
    #[test]
    fn emote_broadcasts_to_both_players() {
        let (mut m, t0) = live_inst(2);
        let full = m.fighter_health(1);
        let emoter_avatar = m.combat.fighters[0].net_object_id as i64;

        // Build A's (slot 0) PlayEmote (72): {0:obj · 1:55 · 2:role · 3:72 · 4:String id}.
        let mut emote = {
            let mut w = arena_proto::NetDataWriter::new();
            w.int(0, m.combat.fighters[0].player_net_object_id)
                .byte(1, 55)
                .byte(2, 3)
                .byte(3, 72) // PlayEmote
                .string(4, "emote_wave");
            messages::frame_for_test(w.finish())
        };
        emote[0] = 0x84; // c2s marker

        let out = m.on_c2s(0, &emote, t0);
        // Broadcast to BOTH: the emoter (slot 0, the echo — bug-2 fix) AND the opponent (slot 1).
        assert_eq!(
            out.len(),
            2,
            "emote is broadcast to both players (emoter echo + opponent relay)"
        );
        let viewers: Vec<usize> = out.iter().map(|(v, _)| *v).collect();
        assert!(
            viewers.contains(&0),
            "the EMOTER (slot 0) is echoed its own emote — without this the emote does nothing"
        );
        assert!(viewers.contains(&1), "the opponent (slot 1) sees the emote");
        // Every relayed frame echoes gmid 72 in retail's shape, carrying the emoter's
        // avatar + id. Retail never sends 73 (0 of 264,302 captured frames); sending it
        // was why an emote press animated nothing. See messages::play_emote_relay.
        for (_, body) in &out {
            assert_eq!(body[1], 0x36, "carrier 0x36");
            let nd = arena_proto::parse_netdata(&body[2..]);
            assert_eq!(nd.int(3), Some(72), "GMID must be PlayEmote(72), not 73");
            assert_eq!(
                nd.int(0),
                Some(emoter_avatar),
                "carries the EMOTER's avatar obj"
            );
            assert_eq!(
                nd.string(4),
                Some("emote_wave"),
                "the emote id is relayed at propId 4"
            );
        }
        // No damage from an emote.
        assert_eq!(m.fighter_health(1), full, "an emote deals no damage");
        assert_eq!(
            m.phase(),
            FlowState::StateTimeout,
            "emote doesn't change the match phase"
        );
    }

    /// A slot's `PlayEmote` (72) carrying `id`, as its client sends it.
    fn play_emote_frame(m: &MatchInstance, slot: usize, id: &str) -> Vec<u8> {
        let mut w = arena_proto::NetDataWriter::new();
        w.int(0, m.combat.fighters[slot].net_object_id)
            .byte(1, 55)
            .byte(2, 3)
            .byte(3, 72) // PlayEmote
            .string(4, id);
        let mut f = messages::frame_for_test(w.finish());
        f[0] = 0x84; // c2s marker
        f
    }

    fn emote_viewers(m: &mut MatchInstance, slot: usize, id: &str, t0: Instant) -> Vec<usize> {
        let frame = play_emote_frame(m, slot, id);
        m.on_c2s(slot, &frame, t0).iter().map(|(v, _)| *v).collect()
    }

    /// Tracker #678: Guffaw is released (the #638 ban lifted) and relays to both
    /// players by default, like any emote.
    #[test]
    fn guffaw_relays_to_both_players_by_default() {
        let (mut m, t0) = live_inst(2);
        let guffaw = crate::global_shop::GUFFAW_EMOTE_TEMPLATE.to_string();
        m.guffaw_kill_switch = false;
        assert_eq!(emote_viewers(&mut m, 0, &guffaw, t0), vec![0, 1]);
        assert_eq!(m.phase(), FlowState::StateTimeout);
    }

    /// Tracker #773 (HauDrauf's wording): "Guffaw reaches an opponent only if you
    /// have both switched it on." Every on/off pair, both directions: the opponent
    /// gets it only from on+on. HauDrauf, #678 2026-12-05: "aus ist dann ganz aus"
    /// — a player with it off does not see even their own Guffaw (no echo).
    #[test]
    fn guffaw_reaches_the_opponent_only_when_both_have_it_on() {
        let guffaw = crate::global_shop::GUFFAW_EMOTE_TEMPLATE.to_string();
        for (on0, on1) in [(true, true), (true, false), (false, true), (false, false)] {
            let (mut m, t0) = live_inst(2);
            m.guffaw_kill_switch = false;
            m.set_slot_hides_guffaw(0, !on0);
            m.set_slot_hides_guffaw(1, !on1);
            let both = on0 && on1;
            let expect = |me: usize, opp: usize, me_on: bool| match (both, me_on) {
                (true, _) => vec![me, opp],
                (false, true) => vec![me],
                (false, false) => vec![],
            };
            assert_eq!(
                emote_viewers(&mut m, 0, &guffaw, t0),
                expect(0, 1, on0),
                "on {on0}/{on1}, 0 emotes"
            );
            assert_eq!(
                emote_viewers(&mut m, 1, &guffaw, t0),
                expect(1, 0, on1),
                "on {on0}/{on1}, 1 emotes"
            );
        }
    }

    /// Tracker #678: a viewer who opted out is not sent the opponent's Guffaw; the
    /// emoter (who has it on) still gets its echo, the opted-out player's own Guffaw
    /// reaches nobody, and every
    /// other emote still reaches the opted-out viewer.
    #[test]
    fn an_opted_out_viewer_does_not_receive_the_opponents_guffaw() {
        let (mut m, t0) = live_inst(2);
        m.set_slot_hides_guffaw(1, true);
        let guffaw = crate::global_shop::GUFFAW_EMOTE_TEMPLATE.to_string();
        assert_eq!(
            emote_viewers(&mut m, 0, &guffaw, t0),
            vec![0],
            "slot 1 hides Guffaw: only the emoter's own echo goes out"
        );
        assert_eq!(
            emote_viewers(&mut m, 0, &guffaw.to_uppercase(), t0),
            vec![0],
            "the id is matched case-insensitively"
        );
        assert!(
            emote_viewers(&mut m, 1, &guffaw, t0).is_empty(),
            "#678 \"aus ist ganz aus\": the opted-out player's own Guffaw reaches nobody, not even them"
        );
        let heart = crate::global_shop::HEART_EMOTE_TEMPLATE.to_string();
        assert_eq!(
            emote_viewers(&mut m, 0, &heart, t0),
            vec![0, 1],
            "other emotes still reach the opted-out viewer"
        );
        assert_eq!(emote_viewers(&mut m, 0, "emote_wave", t0), vec![0, 1]);
    }

    /// Tracker #678: both opted out — nobody sees any Guffaw, their own included.
    #[test]
    fn two_opted_out_players_see_no_guffaw_at_all() {
        let (mut m, t0) = live_inst(2);
        m.set_slot_hides_guffaw(0, true);
        m.set_slot_hides_guffaw(1, true);
        let guffaw = crate::global_shop::GUFFAW_EMOTE_TEMPLATE.to_string();
        assert!(emote_viewers(&mut m, 0, &guffaw, t0).is_empty());
        assert!(emote_viewers(&mut m, 1, &guffaw, t0).is_empty());
        let heart = crate::global_shop::HEART_EMOTE_TEMPLATE.to_string();
        assert_eq!(
            emote_viewers(&mut m, 0, &heart, t0),
            vec![0, 1],
            "the Heart is untouched"
        );
    }

    /// The #638 kill switch still swallows every Guffaw, the emoter's echo
    /// included, whatever the viewers chose; other emotes are untouched.
    #[test]
    fn the_guffaw_kill_switch_still_drops_it_for_everyone() {
        let (mut m, t0) = live_inst(2);
        m.guffaw_kill_switch = true;
        let guffaw = crate::global_shop::GUFFAW_EMOTE_TEMPLATE.to_string();
        assert!(
            emote_viewers(&mut m, 0, &guffaw, t0).is_empty(),
            "Guffaw must be relayed to neither the emoter nor the opponent"
        );
        let heart = crate::global_shop::HEART_EMOTE_TEMPLATE.to_string();
        assert_eq!(
            emote_viewers(&mut m, 0, &heart, t0),
            vec![0, 1],
            "the Heart still reaches both players"
        );
        assert_eq!(m.phase(), FlowState::StateTimeout);
    }

    /// DEBUG-HOLD (`ARENA_DEBUG_HOLD`): the FULL round-start burst still goes out
    /// (Connecting→Spawning→BackendMatchCreated) but the match then FREEZES at
    /// BackendMatchCreated forever — it never advances to the live round
    /// (StateTimeout), no matter how much time elapses. (No bot can swing because
    /// StateTimeout is never entered; the resolve guard is the belt-and-suspenders.)
    #[test]
    fn debug_hold_freezes_at_backend_match_created() {
        let now = Instant::now();
        // Solo-vs-bot shape (the prod repro: capacity 2, one real peer expected).
        let mut m = MatchInstance::new(2, 1, vec![], now);
        m.set_debug_hold(true);

        m.on_tick(1, now); // Connecting → Spawning (full spawn/profile burst)
        assert_eq!(m.phase(), FlowState::Spawning);
        let created = m.on_tick(1, now + SPAWN_HANDSHAKE_HOLD); // Spawning → BackendMatchCreated
        assert_eq!(m.phase(), FlowState::BackendMatchCreated);
        assert_eq!(
            created
                .iter()
                .filter(|(_, b)| b.ends_with(b"BackendMatchCreated"))
                .count(),
            2,
            "the BackendMatchCreated round-start frame is still emitted under HOLD"
        );

        // Way past every normal hold/heartbeat (the full setup walk + a minute): still
        // BackendMatchCreation(5), never advances the MatchState past 5, never enters
        // StateTimeout, and the tick produces NOTHING (no MatchState update, no flow
        // heartbeat, no bot) — the freeze window for hand-injecting s2c frames.
        let later = now + setup_to_live() + Duration::from_secs(60);
        let out = m.on_tick(1, later);
        assert_eq!(
            m.phase(),
            FlowState::BackendMatchCreated,
            "HOLD never advances to the live round"
        );
        assert!(
            out.is_empty(),
            "no s2c is generated while held at BackendMatchCreated"
        );
        assert_eq!(m.combat.round, 0, "round never goes live under HOLD");
    }

    /// A production hold carries a monotonic deadline. Once it expires, an
    /// already-parked match must resume the ordinary setup walk without requiring
    /// a container restart (or a client disconnect, which the hold also suppresses).
    #[test]
    fn expiring_debug_hold_releases_an_existing_match() {
        let now = Instant::now();
        let mut m = MatchInstance::new(2, 1, vec![], now);
        m.debug_hold = true;
        m.debug_hold_expires_at = Some(now + SPAWN_HANDSHAKE_HOLD + Duration::from_secs(1));

        m.on_tick(1, now);
        m.on_tick(1, now + SPAWN_HANDSHAKE_HOLD);
        assert_eq!(m.phase(), FlowState::BackendMatchCreated);

        let held = m.on_tick(1, now + SPAWN_HANDSHAKE_HOLD + Duration::from_millis(500));
        assert!(
            held.is_empty(),
            "the match remains parked before the deadline"
        );

        let resumed = m.on_tick(1, now + SPAWN_HANDSHAKE_HOLD + Duration::from_secs(1));
        assert_eq!(m.phase(), FlowState::BackendMatchCreated);
        assert_eq!(m.setup_step, 1, "ordinary round-0 setup resumed at expiry");
        assert!(
            !resumed.is_empty(),
            "OpponentFoundFeedback is emitted immediately (its retail hold is 0s)"
        );
    }

    /// With HOLD on, the bot does NOT damage the player even if the match is somehow
    /// in the live round — `resolve::on_tick` short-circuits on the flag (the
    /// belt-and-suspenders guard from point 2 of the DEBUG-HOLD change).
    #[test]
    fn debug_hold_suppresses_bot_swings() {
        let now = Instant::now();
        let mut m = MatchInstance::new(2, 1, vec![], now);
        m.set_debug_hold(true);
        // Force the live round directly (bypassing the FSM hold) to prove the
        // resolve-side guard independently: drive the phase, then tick well past the
        // bot cadence. The player must take ZERO damage.
        m.combat.phase = FlowState::StateTimeout;
        m.combat.phase_entered = now;
        let full = m.fighter_health(0);
        let out = m.on_tick(1, now + Duration::from_secs(10));
        assert_eq!(
            m.fighter_health(0),
            full,
            "no bot swing damages the player under HOLD"
        );
        // The only s2c on a held StateTimeout tick is the flow heartbeat (carrier
        // 0x36, propId3 == 0x4F); there must be NO ReceiveDamage (carrier 0x36,
        // propId3 == 50) from a bot swing.
        assert!(
            !out.iter().any(|(_, b)| b.len() > 2
                && b[1] == 0x36
                && arena_proto::parse_netdata(&b[2..]).int(3) == Some(50)),
            "no ReceiveDamage (bot swing) emitted under HOLD"
        );
    }

    /// Round-start op50 spawn OBJECT SET is retail-faithful to s506: the local viewer
    /// receives a **Player** op50 for BOTH fighters (WaitingForPlayers burst) and, after
    /// the Match reaches InitialPlayerSetup(4), an **Avatar** op50 for BOTH fighters —
    /// its OWN (Autonomous) AND the OPPONENT's (Simulated). The Simulated opponent Avatar
    /// (s506 obj 125, role 2) is what flips `HasOpponentPlayer`: the client's
    /// `PvpEncounter.SpawnOpponent` looks the avatar's char-UUID up in `_pvpPlayers`
    /// (`GetPvpPlayer`) and sets `_opponentInfo.Player`. Proven on-device 2026-06-19:
    /// injecting the missing Simulated avatar flipped `HasOpponentPlayer` 0→1. Guards the
    /// fix that REVERSED the earlier (wrong) "own-Avatar-only" round-start.
    #[test]
    fn round_start_spawns_both_avatars() {
        let now = Instant::now();
        let mk = |name: &str, uuid: &str| {
            let mut l = crate::arena::combat::loadout::starter();
            l.display_name = name.to_string();
            l.character_uuid = uuid.to_string();
            l.profile_equipped_json = r#"{"equippedItems":{}}"#.to_string();
            l.profile_character_json = format!(r#"{{"name":"{name}"}}"#);
            l
        };
        // capacity 2, expected_peers 1 — the matchmaker's solo-vs-ghost shape.
        let mut m = MatchInstance::new(
            2,
            1,
            vec![
                mk("WolfWalker", "38c987fd-c42b-4ea6-b869-c8d4c03055f9"),
                mk("Blank", "1131a037-716c-49cc-b165-32d8ddc14f49"),
            ],
            now,
        );
        // First burst: Players + Match (no avatars yet).
        let burst = m.on_tick(1, now);
        let burst_player_roles: Vec<_> = burst
            .iter()
            .filter(|(v, b)| *v == 0 && b.len() >= 3 && b[1] == 0x32)
            .filter_map(|(_, b)| {
                let nd = arena_proto::parse_netdata(&b[2..]);
                (nd.int(1) == Some(55)).then(|| nd.int(2))
            })
            .collect();
        assert!(
            burst_player_roles.contains(&Some(3)) && burst_player_roles.contains(&Some(2)),
            "viewer 0 gets a Player op50 for both fighters (roles seen: {burst_player_roles:?})"
        );
        // The 3→4 tick: BOTH avatars (own Autonomous=3 AND opponent Simulated=2).
        let setup = m.on_tick(1, now + MATCH_SETUP_STAGGER);
        let mut avatar_roles: Vec<_> = setup
            .iter()
            .filter(|(v, b)| *v == 0 && b.len() >= 3 && b[1] == 0x32)
            .filter_map(|(_, b)| {
                let nd = arena_proto::parse_netdata(&b[2..]);
                (nd.int(1) == Some(56)).then(|| nd.int(2))
            })
            .collect();
        avatar_roles.sort();
        assert_eq!(
            avatar_roles,
            vec![Some(2), Some(3)],
            "viewer 0 gets BOTH Avatar op50: own (Autonomous=3) AND opponent (Simulated=2)"
        );
    }

    /// Ping fairplay ([`super::super::input_delay`]): the faster human's inputs wait
    /// the RTT difference so both players get the same reaction window.
    mod ping_fairplay {
        use super::*;

        fn ms(v: u64) -> Duration {
            Duration::from_millis(v)
        }

        /// A PvP match whose slots have these smoothed RTTs when round 1 starts.
        fn live_pvp(rtt0: u64, rtt1: u64, enabled: bool) -> (MatchInstance, Instant) {
            let now = Instant::now();
            let mut m = MatchInstance::new(2, 2, vec![], now);
            m.set_fairplay_enabled(enabled);
            m.set_slot_rtt(0, ms(rtt0));
            m.set_slot_rtt(1, ms(rtt1));
            let live = drive_to_live(&mut m, 2, now);
            (m, live)
        }

        fn block_frame(m: &MatchInstance, slot: usize) -> Vec<u8> {
            let mut w = arena_proto::NetDataWriter::new();
            w.int(0, m.combat.fighters[slot].player_net_object_id)
                .byte(1, 55)
                .byte(2, 3)
                .byte(3, 41) // PlayerBlockingStateChange
                .byte(4, 3); // ActiveSide::Right — the first auto-swing's side
            let mut f = messages::frame_for_test(w.finish());
            f[0] = 0x84;
            f
        }

        #[test]
        fn the_faster_slot_is_delayed_by_the_rtt_difference() {
            let (m, _) = live_pvp(20, 150, true);
            assert_eq!(m.fairplay_delay(0), ms(130));
            assert_eq!(m.fairplay_delay(1), ms(0));
            let (m, _) = live_pvp(150, 20, true);
            assert_eq!((m.fairplay_delay(0), m.fairplay_delay(1)), (ms(0), ms(130)));
        }

        #[test]
        fn the_delay_is_capped_at_150ms() {
            let (m, _) = live_pvp(20, 400, true);
            assert_eq!(m.fairplay_delay(0), ms(150));
            assert_eq!(m.fairplay_delay(1), ms(0));
        }

        #[test]
        fn disabled_delays_nothing() {
            let (m, _) = live_pvp(20, 150, false);
            assert_eq!((m.fairplay_delay(0), m.fairplay_delay(1)), (ms(0), ms(0)));
        }

        #[test]
        fn a_bot_match_delays_nothing() {
            let now = Instant::now();
            let mut m = MatchInstance::new(2, 1, vec![], now);
            m.set_slot_rtt(0, ms(20));
            m.set_slot_rtt(1, ms(150));
            drive_to_live(&mut m, 1, now);
            assert_eq!((m.fairplay_delay(0), m.fairplay_delay(1)), (ms(0), ms(0)));
        }

        fn live_bot(rtt: u64, main: bool, ai: bool) -> MatchInstance {
            let now = Instant::now();
            let mut m = MatchInstance::new(2, 1, vec![], now);
            m.set_fairplay_enabled(main);
            m.set_fairplay_ai_enabled(ai);
            m.set_slot_rtt(0, ms(rtt));
            drive_to_live(&mut m, 1, now);
            m
        }

        #[test]
        fn the_ai_follows_fairplay_with_the_human_rtt_capped() {
            let m = live_bot(80, true, true);
            assert_eq!(m.bot_fairplay_lag(), Some(ms(80)));
            assert_eq!(m.combat.bot_latency_compensation(1, 0), ms(0), "replaced");
            let m = live_bot(300, true, true);
            assert_eq!(
                m.bot_fairplay_lag(),
                Some(ms(150)),
                "capped like the human case"
            );
            let m = live_bot(0, true, true);
            assert_eq!(
                m.bot_fairplay_lag(),
                Some(ms(0)),
                "unknown RTT holds nothing"
            );
        }

        /// AI switch off, or fairplay off: exactly today's compensation.
        #[test]
        fn with_either_switch_off_the_legacy_bot_compensation_applies() {
            for (main, ai) in [(true, false), (false, true), (false, false)] {
                let m = live_bot(300, main, ai);
                assert_eq!(m.bot_fairplay_lag(), None, "main {main} ai {ai}");
                assert_eq!(m.combat.bot_latency_compensation(1, 0), ms(300));
                assert_eq!((m.fairplay_delay(0), m.fairplay_delay(1)), (ms(0), ms(0)));
            }
        }

        #[test]
        fn a_new_match_has_ai_fairplay_on() {
            let (m, _) = inst(2);
            assert!(m.fairplay_ai_enabled());
        }

        /// A match is on unless the registry switches it off (the DB default).
        #[test]
        fn a_new_match_has_fairplay_on() {
            let (m, _) = inst(2);
            assert!(m.fairplay_enabled());
        }

        #[test]
        fn a_held_swing_lands_on_a_later_tick_and_the_clock_sync_is_never_held() {
            let (mut m, t0) = live_pvp(20, 150, true);
            let full = m.fighter_health(1);
            // The fast slot's swing is held: nothing comes back on arrival.
            assert!(m.on_c2s(0, &[0x84, 0x36], t0).is_empty());
            // …but its clock-sync is answered at once, mid-hold.
            let clock = {
                let mut w = arena_proto::NetDataWriter::new();
                w.long(0, 0).long(1, 0x1234);
                let mut f = messages::frame_for_test(w.finish());
                f[0] = 0x84;
                f[1] = 0x3a;
                f
            };
            let reply = m.on_c2s(0, &clock, t0 + ms(1));
            assert_eq!(reply.len(), 1, "the clock-sync is answered immediately");
            assert_eq!(reply[0].0, 0);
            assert_eq!(reply[0].1[1], 0x3a);
            // Not released before arrival + 130 ms.
            m.on_tick(2, t0 + ms(129));
            assert_eq!(m.fighter_health(1), full, "still held");
            let commit = m.on_tick(2, t0 + ms(130));
            assert!(
                commit
                    .iter()
                    .any(|(_, ud)| arena_proto::parse_netdata(&ud[2..]).int(3) == Some(52)),
                "the swing commits when released"
            );
            m.on_tick(
                2,
                t0 + ms(130) + super::super::super::resolve::FOLLOW_THROUGH_DELAY + ms(1),
            );
            assert!(m.fighter_health(1) < full, "and lands like any swing");
        }

        // -- Telemetry (`fairplay_stats`): one row per decided round --------------

        #[test]
        fn a_conceded_h2h_round_records_the_hold_the_hit_and_the_winner() {
            use crate::arena::fairplay_stats::RoundKind;
            let (mut m, t0) = live_pvp(20, 150, true);
            // The slow slot's swing is applied on arrival and lands.
            m.on_c2s(1, &[0x84, 0x36], t0);
            m.on_tick(
                2,
                t0 + super::super::super::resolve::FOLLOW_THROUGH_DELAY + ms(1),
            );
            assert!(
                m.fairplay_rows().is_empty(),
                "nothing until the round is decided"
            );
            m.concede_by_departure(0, t0 + ms(900));
            let rows = m.fairplay_rows();
            assert_eq!(rows.len(), 1);
            let r = &rows[0];
            assert_eq!((r.kind, r.round, r.fairplay_on), (RoundKind::H2h, 1, true));
            assert_eq!(r.rtt_ms, [Some(20), Some(150)]);
            assert_eq!(
                (r.delayed_slot, r.delay_ms, r.capped),
                (Some(0), 130, false)
            );
            assert_eq!((r.winner_slot, r.conceded), (Some(1), true));
            assert_eq!(r.hits, [0, 1], "slot b landed its swing");
            assert_eq!(r.human, [true, true]);
            // The match goes on to its end walk without another row.
            m.on_tick(2, t0 + ms(2000));
            assert_eq!(m.fairplay_rows().len(), 1);
        }

        #[test]
        fn fairplay_off_and_capped_rounds_are_recorded_too() {
            let (mut m, t0) = live_pvp(20, 150, false);
            m.concede_by_departure(1, t0 + ms(10));
            let r = &m.fairplay_rows()[0];
            assert!(!r.fairplay_on);
            assert_eq!(
                (r.delayed_slot, r.delay_ms, r.winner_slot),
                (None, 0, Some(0))
            );
            let (mut m, t0) = live_pvp(20, 400, true);
            m.concede_by_departure(1, t0 + ms(10));
            let r = &m.fairplay_rows()[0];
            assert!(r.capped && r.fairplay_on);
            assert_eq!(r.delay_ms, 150);
        }

        #[test]
        fn a_timed_out_round_is_recorded_by_the_next_tick() {
            let (mut m, t0) = live_pvp(60, 60, true);
            m.on_tick(2, t0 + ROUND_TIMEOUT + ms(1));
            m.on_tick(2, t0 + ROUND_TIMEOUT + ms(20));
            let rows = m.fairplay_rows();
            assert_eq!(rows.len(), 1);
            let r = &rows[0];
            assert!(!r.conceded && r.winner_slot.is_some());
            assert_eq!(
                (r.delayed_slot, r.delay_ms),
                (None, 0),
                "equal RTT holds nothing"
            );
        }

        #[test]
        fn a_bot_round_records_the_ai_lag_and_legacy_rounds_too() {
            use crate::arena::fairplay_stats::RoundKind;
            let mut m = live_bot(80, true, true);
            let t = m.engine_clock;
            m.concede_by_departure(0, t + ms(10));
            let r = &m.fairplay_rows()[0];
            assert_eq!(r.kind, RoundKind::Ai);
            assert_eq!(r.human, [true, false]);
            assert_eq!(r.rtt_ms, [Some(80), None]);
            assert_eq!(
                (r.delayed_slot, r.delay_ms, r.winner_slot),
                (Some(1), 80, Some(1))
            );
            let mut m = live_bot(80, true, false);
            let t = m.engine_clock;
            m.concede_by_departure(0, t + ms(10));
            let r = &m.fairplay_rows()[0];
            assert!(r.fairplay_on && !r.ai_fairplay_on);
            assert_eq!((r.delayed_slot, r.delay_ms), (None, 0));
        }

        /// The slow slot is never held: its swing commits on arrival as before.
        #[test]
        fn the_slower_slot_is_applied_on_arrival() {
            let (mut m, t0) = live_pvp(20, 150, true);
            let out = m.on_c2s(1, &[0x84, 0x36], t0);
            assert!(
                out.iter()
                    .any(|(_, ud)| arena_proto::parse_netdata(&ud[2..]).int(3) == Some(52)),
                "an unheld swing commits on arrival"
            );
        }

        /// Network simulation over the real engine. Each player's frames take half
        /// its RTT each way. The attacker presses; the defender raises a guard
        /// `reaction` after the swing appears on their screen. Returns whether the
        /// guard blocked (the hit took less than half the open hit).
        fn defended(attacker_rtt: u64, defender_rtt: u64, reaction: u64, enabled: bool) -> bool {
            let (att, def) = (0usize, 1usize);
            let (rtt0, rtt1) = (attacker_rtt, defender_rtt);
            let (mut m, t0) = live_pvp(rtt0, rtt1, enabled);
            let (mut open, t_open) = live_pvp(rtt0, rtt1, false);
            let open_full = open.fighter_health(def);
            swing(&mut open, att, t_open);
            let open_dealt = open_full - open.fighter_health(def);
            assert!(open_dealt > 0);

            let full = m.fighter_health(def);
            let block = block_frame(&m, def);
            let swing_arrives = t0 + ms(10) + ms(attacker_rtt / 2);
            let mut block_arrives: Option<Instant> = None;
            let mut block_sent = false;
            for step in 0..600u64 {
                let t = t0 + ms(step);
                let mut out = Vec::new();
                if t == swing_arrives {
                    out.extend(m.on_c2s(att, &[0x84, 0x36], t));
                }
                if !block_sent && block_arrives == Some(t) {
                    out.extend(m.on_c2s(def, &block, t));
                    block_sent = true;
                }
                out.extend(m.on_tick(2, t));
                if block_arrives.is_none()
                    && out.iter().any(|(v, ud)| {
                        *v == def && arena_proto::parse_netdata(&ud[2..]).int(3) == Some(52)
                    })
                {
                    // On the defender's screen d/2 later; their guard needs d/2 back.
                    block_arrives = Some(t + ms(defender_rtt) + ms(reaction));
                }
            }
            assert!(block_sent, "the guard reached the server");
            let dealt = full - m.fighter_health(def);
            assert!(dealt > 0, "even a blocked hit lets something through");
            dealt < open_dealt / 2
        }

        /// The reaction window is `impact − own RTT` without fairplay, and the same
        /// for both players with it: a guard timed the same relative to what each
        /// player SAW succeeds (or fails) for both.
        #[test]
        fn the_same_reaction_time_succeeds_equally_for_both_players() {
            let (fast, slow) = (10, 40); // impact is 50 ms after the commit
            // With fairplay: a quick guard works for both, a slow one for neither.
            for reaction in [4u64, 25] {
                let fast_defends = defended(slow, fast, reaction, true);
                let slow_defends = defended(fast, slow, reaction, true);
                assert_eq!(
                    fast_defends, slow_defends,
                    "reaction {reaction} ms: fairplay must judge both players alike"
                );
            }
            assert!(defended(slow, fast, 4, true) && defended(fast, slow, 4, true));
            assert!(!defended(slow, fast, 25, true) && !defended(fast, slow, 25, true));
            // Control, without fairplay: the 25 ms guard works for the low-ping
            // player only — the advantage fairplay removes.
            assert!(defended(slow, fast, 25, false), "low ping blocks in time");
            assert!(!defended(fast, slow, 25, false), "high ping does not");
        }

        /// Holding both halves of a press by the same Δ leaves the server-measured
        /// gap between them unchanged (the `judged_hold_secs` input).
        #[test]
        fn held_frames_keep_their_spacing() {
            let (mut m, t0) = live_pvp(20, 150, true);
            m.on_c2s(0, &[0x84, 0x36], t0);
            m.on_c2s(0, &[0x84, 0x36], t0 + ms(40));
            let mut released_at = Vec::new();
            for step in 0..300u64 {
                let t = t0 + ms(step);
                let before = m.fairplay.pending(0);
                m.on_tick(2, t);
                if m.fairplay.pending(0) < before {
                    released_at.push(step);
                }
            }
            assert_eq!(released_at, vec![130, 170]);
        }
    }
}

/// Cups lost to a fight the player never saw.
///
/// Flappety, 2026-09-20 session `99ed040e`: the client showed a zoomed-out
/// scene, the match played itself, and the loss took **87 cups** to an AI. The
/// owner's rule is that this costs nothing — a bug between a human and one of
/// our own bots nulls the result, because the complaint is not worth the cups
/// and there is no opponent to be unfair to.
/// The bot side of a solo match must not be paid.
///
/// A real bot is built FROM a player's character on purpose — an incomplete
/// loadout hangs the client at "Connecting" — so it carries a character uuid
/// like any human, and the persist path used to treat it like one. Measured on
/// production 2026-09-22: LagorPing sat on 160 trophies from three "wins" while
/// its owner had never launched the game once; the humans lost those three
/// matches. Cups drive the matchmaking bracket, so the inflation also moved
/// people up the ladder.
#[cfg(test)]
mod the_bot_side_is_never_paid {
    use crate::arena::combat::Loadout;
    use crate::arena::matchmaker::is_bot_loadout;

    fn named(display_name: &str) -> Loadout {
        Loadout {
            display_name: display_name.to_string(),
            ..Loadout::default()
        }
    }

    /// The predicate itself, on the case that actually occurs: a bot wearing a
    /// real player's name. Before the marking existed, this was indistinguishable
    /// from the player.
    #[test]
    fn a_marked_loadout_is_a_bot_and_the_same_name_unmarked_is_not() {
        assert!(is_bot_loadout(&named("LagorPing (AI)")));
        assert!(
            !is_bot_loadout(&named("LagorPing")),
            "the human whose character the bot was built from must still be paid"
        );
    }

    /// The `starter()` fallback carries no name, so the marking spells out the
    /// same substitute rather than shipping a bare " (AI)".
    #[test]
    fn the_nameless_fallback_is_still_recognised_once_marked() {
        assert!(!is_bot_loadout(&named("")));
        assert!(is_bot_loadout(&named("Fighter (AI)")));
    }

    /// THE SEAM. The guard lives inside a 200-line result loop that needs a whole
    /// MatchInstance to drive, and deleting it compiles cleanly — the bot simply
    /// starts getting paid again, silently, exactly as before. The four tests
    /// above cannot see that, because they take the loadout as an argument. So
    /// the call site is pinned here, in source, the same way the `on_c2s` seam is
    /// pinned below.
    #[test]
    fn the_persist_path_still_checks_which_side_is_the_bot() {
        let src = include_str!("engine.rs");
        let start = src
            .find("let character_id = match uuid::Uuid::parse_str(&f.loadout.character_uuid)")
            .expect("the persist guard still exists");
        let body = &src[start..start + 1000];
        assert!(
            body.contains("is_bot_loadout(&f.loadout)"),
            "the persist path must skip the bot's own side"
        );
        // And the (TST) side, while its rewards are switched off (2026-11-24).
        assert!(
            body.contains("unpaid_test_side"),
            "the persist path must skip an unpaid test side"
        );
        // And it must gate the RECORD, not merely log: the arena_economy call has
        // to sit behind the Some(character_id) this produces.
        assert!(
            body.contains("if let Some(character_id) = character_id"),
            "the reward must be behind the same check"
        );
    }
}

#[cfg(test)]
mod void_for_a_player_who_never_arrived {
    use super::void_ai_match_result;

    #[test]
    fn a_silent_player_against_a_bot_is_voided() {
        assert!(void_ai_match_result(false, true));
    }

    #[test]
    fn a_player_who_fought_and_lost_to_a_bot_keeps_the_result() {
        // Losing fairly still costs cups; this is not an AI-loss amnesty.
        assert!(!void_ai_match_result(true, true));
    }

    #[test]
    fn a_silent_player_against_a_human_is_not_voided() {
        // Voiding here would let a muted client refuse a defeat, and would have
        // to steal the winner's cups to stay consistent.
        assert!(!void_ai_match_result(false, false));
    }

    /// The rule is only as good as the flag it reads, and the flag has exactly
    /// one writer: the `on_c2s` seam. Deleting that write compiles cleanly and
    /// makes EVERY match look silent, so every AI loss would be voided —
    /// a mutation the four tests above cannot see, because they take the flag
    /// as an argument. So the seam is pinned here, in source.
    #[test]
    fn the_inbound_seam_still_records_that_the_player_spoke() {
        let src = include_str!("engine.rs");
        let start = src.find("pub fn on_c2s(").expect("on_c2s still exists");
        let body = &src[start..start + 800];
        assert!(
            body.contains("saw_in_round_c2s") && body.contains("FlowState::StateTimeout"),
            "on_c2s no longer records that the player sent anything; every \
             match would look silent and every AI loss would be voided"
        );
        // Control: the needle is real, so a typo here is a red test, not a
        // silently-passing one.
        assert!(!body.contains("saw_in_round_c2s_that_does_not_exist"));
    }

    #[test]
    fn a_normal_human_match_is_untouched() {
        assert!(!void_ai_match_result(true, false));
    }
}

/// CRE-SOAK: whole-match soak against prod-derived characters. A child of this
/// module so it drives `MatchInstance` exactly as the registry does while still
/// reading its private state for the invariants.
#[cfg(test)]
#[path = "soak_tests.rs"]
pub(crate) mod soak_tests;

/// Short type tag of a NetData value, for the #568 op20 shape log.
fn netdata_kind(v: &NetDataValue) -> &'static str {
    match v {
        NetDataValue::Int(_) => "Int",
        NetDataValue::UInt(_) => "UInt",
        NetDataValue::ULong(_) => "ULong",
        NetDataValue::Long(_) => "Long",
        NetDataValue::Double(_) => "Double",
        NetDataValue::Float(_) => "Float",
        NetDataValue::Bool(_) => "Bool",
        NetDataValue::Byte(_) => "Byte",
        NetDataValue::Int16(_) => "Int16",
        NetDataValue::UInt16(_) => "UInt16",
        NetDataValue::String(_) => "String",
        _ => "Other",
    }
}
