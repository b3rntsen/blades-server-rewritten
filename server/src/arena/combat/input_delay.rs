//! Ping fairplay: latency equalization for human-vs-human matches.
//!
//! The server judges every input by when it ARRIVES. A swing commits on arrival
//! and lands `impact_delay` later (`resolve::PendingHit`); a guard counts only if
//! it arrived before that hit is due. A defender who sees the swing half a
//! round-trip after the server committed it, and whose guard needs another half
//! round-trip to come back, has a real reaction window of
//! `impact_delay − own RTT`. The attacker's ping does not enter into it. So with
//! two humans on 20 ms and 150 ms, the 20 ms player gets 130 ms more to react.
//!
//! Fairplay holds the FASTER player's inbound messages for
//! `Δ = min(rtt_slow − rtt_fast, cap)` before the engine sees them. Their
//! window becomes `impact_delay − rtt_fast − Δ = impact_delay − rtt_slow`: the
//! same as the slower player's, up to the cap.
//!
//! RULES
//! - Human vs human only. A match with a bot slot has its own compensation
//!   (`MatchCombat::bot_latency_compensation`) and is never delayed here.
//! - Δ is computed once per ROUND, at round start, from the smoothed per-slot
//!   RTT the registry keeps (`MatchRegistry::observe_peer_rtt`). It never moves
//!   inside a round, so nothing rubber-bands.
//! - Per-slot FIFO. A message is never released before an earlier one from the
//!   same slot, and each is released at ITS OWN `arrival + Δ` (not batched), so
//!   the server-measured gap between a press and its release is unchanged —
//!   `judged_hold_secs` / `client_clock_passes_gate` / `SQUEEZED_GAP_MAX_SECS`
//!   in `resolve` see the same DOWN→UP gap as without fairplay (± one tick).
//! - Exempt: the op58 clock-sync request (it measures the round trip itself;
//!   holding it would skew the client's estimate of the server clock). The
//!   plaintext op-0x38 key exchange never reaches the engine at all. Everything
//!   else is held, flow-control echoes included (op80 `MatchStateChangeAck` is a
//!   no-op in the engine, and keeping it in order behind the combat inputs that
//!   preceded it matters more than its latency).
//! - An unknown RTT (no sample yet, `Duration::ZERO`) turns the round off rather
//!   than guessing.
//!
//! AI FOLLOWS FAIRPLAY (second switch, default on; nothing without the main one).
//! In a bot match the AI is a 0 ms player against the human's RTT, so it gets
//! `Δ = min(rtt_human, cap)`. The bot has no inbound frames to hold, so the hold
//! is a perception lag instead: the bot decides on what the human was doing `Δ`
//! ago (`resolve::bot_perceived_snapshot`). Reacting at `t` to the state at
//! `t − Δ` is the same, for every reaction window, as deciding at `t` and having
//! the guard, cast or swing applied at `t + Δ`. It REPLACES
//! `MatchCombat::bot_latency_compensation` (which then returns zero); with this
//! switch off, or the main switch off, that compensation runs exactly as before.

use std::collections::VecDeque;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// The most fairplay will ever hold one player's inputs. Beyond it the slower
/// player keeps the remaining disadvantage: making a 30 ms player play at
/// 400 ms costs more than it buys.
pub const FAIRPLAY_CAP_DEFAULT: Duration = Duration::from_millis(150);
/// Upper bound for the `ARENA_FAIRPLAY_CAP_MS` override.
pub const FAIRPLAY_CAP_MAX: Duration = Duration::from_millis(400);

/// Upper bound for the minimum gap below which nothing is held.
pub const FAIRPLAY_MIN_GAP_MAX: Duration = Duration::from_millis(200);

/// The tunable parameters (owner, 2026-12-20: adjustable by supporters on the
/// website, stored in `arena_server_settings`, read once per match).
///
/// - `cap`: the most one player's inputs are ever held.
/// - `strength_pct`: the share of the RTT gap that is equalised, 0-100. At 50 a
///   120 ms gap holds the faster player 60 ms.
/// - `min_gap`: a gap smaller than this holds nothing (normal jitter between two
///   similar connections is not worth a hold).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FairplayTuning {
    pub cap: Duration,
    pub strength_pct: u8,
    pub min_gap: Duration,
}

impl FairplayTuning {
    /// The behaviour before the parameters existed: full equalisation up to
    /// `cap`, no dead zone.
    pub fn with_cap(cap: Duration) -> Self {
        Self {
            cap: cap.min(FAIRPLAY_CAP_MAX),
            strength_pct: 100,
            min_gap: Duration::ZERO,
        }
    }

    /// Clamp stored or requested values into their legal ranges.
    pub fn clamped(cap_ms: u64, strength_pct: u64, min_gap_ms: u64) -> Self {
        Self {
            cap: Duration::from_millis(cap_ms).min(FAIRPLAY_CAP_MAX),
            strength_pct: strength_pct.min(100) as u8,
            min_gap: Duration::from_millis(min_gap_ms).min(FAIRPLAY_MIN_GAP_MAX),
        }
    }

    /// The hold for one gap: `min(gap x strength, cap)`, or zero inside the dead zone.
    pub fn hold_for_gap(&self, gap: Duration) -> Duration {
        if gap.is_zero() || gap < self.min_gap {
            return Duration::ZERO;
        }
        (gap * u32::from(self.strength_pct) / 100).min(self.cap)
    }
}

impl Default for FairplayTuning {
    fn default() -> Self {
        Self::with_cap(cap())
    }
}

/// Carrier MessageType of the op58 clock-sync (same as `engine::CARRIER_CLOCK`).
const CARRIER_CLOCK: u8 = 0x3a;

/// Parse an `ARENA_FAIRPLAY_CAP_MS` value: whole milliseconds, clamped to
/// [`FAIRPLAY_CAP_MAX`]; anything unparsable is the default.
pub fn parse_cap(raw: Option<&str>) -> Duration {
    raw.and_then(|s| s.trim().parse::<u64>().ok())
        .map(|ms| Duration::from_millis(ms).min(FAIRPLAY_CAP_MAX))
        .unwrap_or(FAIRPLAY_CAP_DEFAULT)
}

/// The cap in force on this process (read once).
pub fn cap() -> Duration {
    static CAP: OnceLock<Duration> = OnceLock::new();
    *CAP.get_or_init(|| parse_cap(std::env::var("ARENA_FAIRPLAY_CAP_MS").ok().as_deref()))
}

/// Per-slot delays that equalize `rtts`: the slowest slot gets zero, every other
/// slot `min(rtt_slowest − rtt_slot, cap)`. All zero when any RTT is unknown
/// (zero) or there are fewer than two slots.
pub fn equalizing_delays(rtts: &[Duration], cap: Duration) -> Vec<Duration> {
    equalizing_delays_tuned(rtts, &FairplayTuning::with_cap(cap))
}

/// [`equalizing_delays`] with the full set of parameters.
pub fn equalizing_delays_tuned(rtts: &[Duration], tuning: &FairplayTuning) -> Vec<Duration> {
    if rtts.len() < 2 || rtts.iter().any(|r| r.is_zero()) {
        return vec![Duration::ZERO; rtts.len()];
    }
    let slowest = rtts.iter().copied().max().unwrap_or_default();
    rtts.iter()
        .map(|r| tuning.hold_for_gap(slowest.saturating_sub(*r)))
        .collect()
}

/// Is this decrypted c2s frame exempt from the hold? Only the clock-sync.
pub fn is_exempt(user_data: &[u8]) -> bool {
    user_data.get(1) == Some(&CARRIER_CLOCK)
}

/// The per-match hold: a switch, this round's per-slot delays, and one FIFO
/// per slot of `(due, frame)`.
#[derive(Debug)]
pub struct InputDelay {
    enabled: bool,
    ai_enabled: bool,
    tuning: FairplayTuning,
    delays: Vec<Duration>,
    queues: Vec<VecDeque<(Instant, Vec<u8>)>>,
}

/// What [`InputDelay::start_round`] decided, for the one log line per round.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoundDecision {
    /// The admin switch is off.
    Off,
    /// Not human vs human: a bot's compensation applies instead.
    NotPvp,
    /// An RTT was not known yet; nothing held this round.
    UnknownRtt,
    /// Delays per slot (one of them, the slowest, zero).
    Delays(Vec<Duration>),
    /// A bot match with AI-follows-fairplay on: the AI's perception lag (zero when
    /// the human's RTT is not known yet). Replaces the legacy compensation.
    AiFollows(Duration),
    /// A bot match where the AI does not follow fairplay (either switch off): the
    /// legacy `bot_latency_compensation` applies.
    AiLegacy,
}

impl InputDelay {
    /// A hold for `capacity` slots, on, with the process cap, no delay yet.
    pub fn new(capacity: usize) -> Self {
        Self::with_cap(capacity, cap())
    }

    pub fn with_cap(capacity: usize, cap: Duration) -> Self {
        Self {
            enabled: true,
            ai_enabled: true,
            tuning: FairplayTuning::with_cap(cap),
            delays: vec![Duration::ZERO; capacity],
            queues: (0..capacity).map(|_| VecDeque::new()).collect(),
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn set_ai_enabled(&mut self, enabled: bool) {
        self.ai_enabled = enabled;
    }

    pub fn ai_enabled(&self) -> bool {
        self.ai_enabled
    }

    /// A bot match's round start: does the AI follow fairplay, and with what lag?
    /// Humans are never held in a bot match.
    pub fn start_bot_round(&mut self, human_rtt: Duration) -> RoundDecision {
        for v in self.delays.iter_mut() {
            *v = Duration::ZERO;
        }
        if self.enabled && self.ai_enabled {
            RoundDecision::AiFollows(self.tuning.hold_for_gap(human_rtt))
        } else {
            RoundDecision::AiLegacy
        }
    }

    pub fn cap(&self) -> Duration {
        self.tuning.cap
    }

    /// Set this match's parameters (the setting on the website, read at allocation).
    pub fn set_tuning(&mut self, tuning: FairplayTuning) {
        self.tuning = tuning;
    }

    pub fn tuning(&self) -> FairplayTuning {
        self.tuning
    }

    /// Recompute the delays for a new round. `human_vs_human` is false for any
    /// match with a bot slot.
    pub fn start_round(&mut self, rtts: &[Duration], human_vs_human: bool) -> RoundDecision {
        let decision = if !self.enabled {
            RoundDecision::Off
        } else if !human_vs_human {
            RoundDecision::NotPvp
        } else if rtts.len() < 2 || rtts.iter().any(|r| r.is_zero()) {
            RoundDecision::UnknownRtt
        } else {
            RoundDecision::Delays(equalizing_delays_tuned(rtts, &self.tuning))
        };
        let delays = match &decision {
            RoundDecision::Delays(d) => d.clone(),
            _ => Vec::new(),
        };
        for (slot, v) in self.delays.iter_mut().enumerate() {
            *v = delays.get(slot).copied().unwrap_or(Duration::ZERO);
        }
        decision
    }

    pub fn delay_for(&self, slot: usize) -> Duration {
        self.delays.get(slot).copied().unwrap_or(Duration::ZERO)
    }

    /// Hold this frame? Yes if it is not exempt and the slot either has a delay
    /// this round or still has older frames waiting (order is kept even after
    /// the delay dropped to zero).
    pub fn should_hold(&self, slot: usize, user_data: &[u8]) -> bool {
        if is_exempt(user_data) {
            return false;
        }
        !self.delay_for(slot).is_zero() || self.queues.get(slot).is_some_and(|q| !q.is_empty())
    }

    /// Queue a frame that arrived at `arrived`; it is due at `arrived + Δ`. A due
    /// time earlier than the frame ahead of it (Δ shrank between rounds) is
    /// raised to that frame's, so the FIFO stays sorted.
    pub fn hold(&mut self, slot: usize, arrived: Instant, user_data: Vec<u8>) {
        let mut due = arrived + self.delay_for(slot);
        let Some(q) = self.queues.get_mut(slot) else {
            return;
        };
        if let Some((last, _)) = q.back() {
            due = due.max(*last);
        }
        q.push_back((due, user_data));
    }

    /// Every held frame due by `now`, oldest due first: `(slot, due, frame)`.
    /// Per slot the FIFO order is kept; across slots frames are merged by due time
    /// (stable, so a tie keeps slot order).
    pub fn release_due(&mut self, now: Instant) -> Vec<(usize, Instant, Vec<u8>)> {
        let mut out = Vec::new();
        for (slot, q) in self.queues.iter_mut().enumerate() {
            while q.front().is_some_and(|(due, _)| *due <= now) {
                let (due, frame) = q.pop_front().expect("front checked");
                out.push((slot, due, frame));
            }
        }
        out.sort_by_key(|(_, due, _)| *due);
        out
    }

    /// Frames still waiting in `slot`'s queue.
    pub fn pending(&self, slot: usize) -> usize {
        self.queues.get(slot).map_or(0, VecDeque::len)
    }
}

/// The one log line per round.
pub fn round_log_line(
    game_session_id: &str,
    round: u8,
    rtts: &[Duration],
    decision: &RoundDecision,
) -> Option<String> {
    let rtt_part = || {
        rtts.iter()
            .enumerate()
            .map(|(slot, r)| format!("{}={}ms", slot_letter(slot), r.as_millis()))
            .collect::<Vec<_>>()
            .join(" ")
    };
    match decision {
        RoundDecision::NotPvp => None,
        RoundDecision::Off => Some(format!(
            "fairplay: match {game_session_id} round {round} off (disabled by admin)"
        )),
        RoundDecision::UnknownRtt => Some(format!(
            "fairplay: match {game_session_id} round {round} rtt {} → off (RTT not known yet)",
            rtt_part()
        )),
        RoundDecision::AiLegacy => Some(format!(
            "fairplay: match {game_session_id} round {round} vs AI rtt {} → AI fairplay off (legacy bot compensation)",
            rtt_part()
        )),
        RoundDecision::AiFollows(lag) if lag.is_zero() => Some(format!(
            "fairplay: match {game_session_id} round {round} vs AI rtt {} → AI waits 0ms (RTT not known yet)",
            rtt_part()
        )),
        RoundDecision::AiFollows(lag) => Some(format!(
            "fairplay: match {game_session_id} round {round} vs AI rtt {} → AI waits {}ms",
            rtt_part(),
            lag.as_millis()
        )),
        RoundDecision::Delays(d) => {
            let held: Vec<String> = d
                .iter()
                .enumerate()
                .filter(|(_, v)| !v.is_zero())
                .map(|(slot, v)| format!("delay slot {slot} {}ms", v.as_millis()))
                .collect();
            Some(format!(
                "fairplay: match {game_session_id} round {round} rtt {} → {}",
                rtt_part(),
                if held.is_empty() {
                    "no delay (equal RTT)".to_owned()
                } else {
                    held.join(", ")
                }
            ))
        }
    }
}

fn slot_letter(slot: usize) -> String {
    match slot {
        0 => "a".into(),
        1 => "b".into(),
        n => format!("s{n}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(v: u64) -> Duration {
        Duration::from_millis(v)
    }

    #[test]
    fn the_faster_slot_waits_the_rtt_difference() {
        assert_eq!(
            equalizing_delays(&[ms(20), ms(150)], ms(150)),
            vec![ms(130), ms(0)]
        );
        assert_eq!(
            equalizing_delays(&[ms(150), ms(20)], ms(150)),
            vec![ms(0), ms(130)]
        );
    }

    #[test]
    fn the_delay_is_capped() {
        assert_eq!(
            equalizing_delays(&[ms(20), ms(400)], ms(150)),
            vec![ms(150), ms(0)]
        );
    }

    #[test]
    fn equal_or_unknown_rtts_hold_nothing() {
        assert_eq!(
            equalizing_delays(&[ms(80), ms(80)], ms(150)),
            vec![ms(0), ms(0)]
        );
        assert_eq!(
            equalizing_delays(&[ms(0), ms(80)], ms(150)),
            vec![ms(0), ms(0)]
        );
        assert_eq!(equalizing_delays(&[ms(80)], ms(150)), vec![ms(0)]);
    }

    #[test]
    fn the_cap_override_parses_and_clamps() {
        assert_eq!(parse_cap(None), FAIRPLAY_CAP_DEFAULT);
        assert_eq!(parse_cap(Some("90")), ms(90));
        assert_eq!(parse_cap(Some(" 0 ")), ms(0));
        assert_eq!(parse_cap(Some("5000")), FAIRPLAY_CAP_MAX);
        assert_eq!(parse_cap(Some("fast")), FAIRPLAY_CAP_DEFAULT);
    }

    #[test]
    fn start_round_decides_off_not_pvp_unknown_or_delays() {
        let mut d = InputDelay::with_cap(2, ms(150));
        assert_eq!(
            d.start_round(&[ms(20), ms(150)], true),
            RoundDecision::Delays(vec![ms(130), ms(0)])
        );
        assert_eq!(d.delay_for(0), ms(130));
        assert_eq!(
            d.start_round(&[ms(20), ms(150)], false),
            RoundDecision::NotPvp
        );
        assert_eq!(d.delay_for(0), ms(0), "vs a bot nothing is held");
        assert_eq!(
            d.start_round(&[ms(0), ms(150)], true),
            RoundDecision::UnknownRtt
        );
        assert_eq!(d.delay_for(0), ms(0));
        d.set_enabled(false);
        assert_eq!(d.start_round(&[ms(20), ms(150)], true), RoundDecision::Off);
        assert_eq!(d.delay_for(0), ms(0), "disabled holds nothing");
    }

    #[test]
    fn the_ai_follows_with_the_human_rtt_capped_unless_a_switch_is_off() {
        let mut d = InputDelay::with_cap(2, ms(150));
        assert_eq!(d.start_bot_round(ms(80)), RoundDecision::AiFollows(ms(80)));
        assert_eq!(
            d.start_bot_round(ms(400)),
            RoundDecision::AiFollows(ms(150))
        );
        assert_eq!(d.start_bot_round(ms(0)), RoundDecision::AiFollows(ms(0)));
        assert_eq!(d.delay_for(0), ms(0), "the human is never held vs AI");
        d.set_ai_enabled(false);
        assert_eq!(d.start_bot_round(ms(80)), RoundDecision::AiLegacy);
        d.set_ai_enabled(true);
        d.set_enabled(false);
        assert_eq!(
            d.start_bot_round(ms(80)),
            RoundDecision::AiLegacy,
            "the AI switch does nothing with fairplay off"
        );
        let line = round_log_line("g", 1, &[ms(80)], &RoundDecision::AiFollows(ms(80))).unwrap();
        assert_eq!(
            line,
            "fairplay: match g round 1 vs AI rtt a=80ms → AI waits 80ms"
        );
    }

    #[test]
    fn the_clock_sync_is_never_held() {
        let mut d = InputDelay::with_cap(2, ms(150));
        d.start_round(&[ms(20), ms(150)], true);
        assert!(!d.should_hold(0, &[0x84, CARRIER_CLOCK, 1, 2]));
        assert!(d.should_hold(0, &[0x84, 0x36]));
        assert!(
            !d.should_hold(1, &[0x84, 0x36]),
            "the slow slot is not held"
        );
    }

    #[test]
    fn each_frame_is_released_at_its_own_arrival_plus_delay_in_order() {
        let t0 = Instant::now();
        let mut d = InputDelay::with_cap(2, ms(150));
        d.start_round(&[ms(20), ms(150)], true);
        // A press and its release 40 ms apart, then a third frame.
        d.hold(0, t0, vec![1]);
        d.hold(0, t0 + ms(40), vec![2]);
        d.hold(0, t0 + ms(41), vec![3]);
        assert!(d.release_due(t0 + ms(129)).is_empty());
        let first = d.release_due(t0 + ms(130));
        assert_eq!(first, vec![(0, t0 + ms(130), vec![1])]);
        // Not squeezed: the second is due exactly 40 ms after the first.
        assert!(d.release_due(t0 + ms(169)).is_empty());
        let rest = d.release_due(t0 + ms(400));
        assert_eq!(
            rest,
            vec![(0, t0 + ms(170), vec![2]), (0, t0 + ms(171), vec![3])],
            "released in arrival order, each at its own due time"
        );
        assert_eq!(d.pending(0), 0);
    }

    #[test]
    fn order_survives_a_smaller_delay_in_the_next_round() {
        let t0 = Instant::now();
        let mut d = InputDelay::with_cap(2, ms(150));
        d.start_round(&[ms(20), ms(150)], true);
        d.hold(0, t0, vec![1]); // due t0+130
        d.start_round(&[ms(150), ms(150)], true); // Δ now 0
        assert!(d.should_hold(0, &[0x84, 0x36]), "older frames still wait");
        d.hold(0, t0 + ms(10), vec![2]); // would be due t0+10, must not overtake
        let out = d.release_due(t0 + ms(200));
        assert_eq!(
            out.iter().map(|(_, _, f)| f[0]).collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert!(
            !d.should_hold(0, &[0x84, 0x36]),
            "empty queue + zero delay → direct"
        );
    }

    #[test]
    fn the_round_log_line_names_the_held_slot() {
        let line = round_log_line(
            "g1",
            2,
            &[ms(20), ms(150)],
            &RoundDecision::Delays(vec![ms(130), ms(0)]),
        )
        .unwrap();
        assert_eq!(
            line,
            "fairplay: match g1 round 2 rtt a=20ms b=150ms → delay slot 0 130ms"
        );
        assert!(
            round_log_line("g1", 1, &[], &RoundDecision::Off)
                .unwrap()
                .contains("off")
        );
        assert!(round_log_line("g1", 1, &[], &RoundDecision::NotPvp).is_none());
    }

    #[test]
    fn strength_and_dead_zone_shape_the_hold() {
        let t = FairplayTuning::clamped(150, 50, 0);
        assert_eq!(
            equalizing_delays_tuned(&[ms(30), ms(150)], &t),
            vec![ms(60), ms(0)]
        );
        // Half of a 400 ms gap is 200 ms: still capped.
        assert_eq!(
            equalizing_delays_tuned(&[ms(30), ms(430)], &t),
            vec![ms(150), ms(0)]
        );
        let t = FairplayTuning::clamped(150, 100, 25);
        assert_eq!(
            equalizing_delays_tuned(&[ms(80), ms(100)], &t),
            vec![ms(0), ms(0)],
            "a 20 ms gap is inside the dead zone"
        );
        assert_eq!(
            equalizing_delays_tuned(&[ms(70), ms(100)], &t),
            vec![ms(30), ms(0)]
        );
        let off = FairplayTuning::clamped(150, 0, 0);
        assert_eq!(
            equalizing_delays_tuned(&[ms(20), ms(200)], &off),
            vec![ms(0), ms(0)]
        );
    }

    #[test]
    fn the_old_behaviour_is_the_default_tuning() {
        let t = FairplayTuning::with_cap(ms(150));
        for rtts in [[ms(20), ms(150)], [ms(30), ms(400)], [ms(90), ms(92)]] {
            assert_eq!(
                equalizing_delays_tuned(&rtts, &t),
                equalizing_delays(&rtts, ms(150))
            );
        }
    }

    #[test]
    fn stored_values_are_clamped() {
        let t = FairplayTuning::clamped(9_999, 250, 9_999);
        assert_eq!(
            (t.cap, t.strength_pct, t.min_gap),
            (FAIRPLAY_CAP_MAX, 100, FAIRPLAY_MIN_GAP_MAX)
        );
    }

    #[test]
    fn the_ai_hold_follows_the_tuning() {
        let mut d = InputDelay::with_cap(2, ms(150));
        d.set_tuning(FairplayTuning::clamped(100, 50, 0));
        assert_eq!(d.start_bot_round(ms(120)), RoundDecision::AiFollows(ms(60)));
        assert_eq!(
            d.start_bot_round(ms(400)),
            RoundDecision::AiFollows(ms(100))
        );
    }
}
