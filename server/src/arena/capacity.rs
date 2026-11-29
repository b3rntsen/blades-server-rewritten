//! "The arena is full" — when every match slot (`ARENA_MAX_MATCHES`) is taken.
//!
//! Until 2026-11-29 a full arena was silent: the matchmaker logged
//! `at capacity — ticket left unresolved` and the player kept searching until they
//! gave up. The owner asked for a "server full" message in game. The client offers
//! two levers, both read from the unmodified APK (`reference/il2cpp/dump.cs` +
//! `libil2cpp.so`, and its bundled `HttpErrorsHandling` table):
//!
//! 1. An RMS `MatchmakingFailed` event. `PvpClient.ProcessMatchmakingEvent`
//!    (RVA 0x1AD891C) fires `PvpStateTrigger.FindMatchError` and arms a
//!    `Random.Range(2, 10)` s cooldown; `PvpMatchmakingMenu.RefreshStatus` then shows
//!    `UI.PVP.Matchmaking.TimeOut` ("Timed out, retrying in {0} s") and
//!    `PvpClient.Update` calls `StartMatchmaking` again when it runs out — i.e. the
//!    client posts a NEW `matches/create` on its own.
//! 2. A `matches/create` answered with HTTP 503, serviceId 402, errorCode 4
//!    (`402_4 INTERCEPTOR MATCHMAKING_OFFLINE`, ClientAction `ReturnToMainMenu`).
//!    `PvpClient.OnFindMatchResponseWebsocket` (RVA 0x1AD78E8) opens a choice menu
//!    titled `Http.Error.Window.Title` ("Communication error") with
//!    `Http.Error.MatchmakingOffline` ("Matchmaking servers are currently offline.")
//!    and an OK button that fires the flow trigger back to the main menu.
//!
//! So: a ticket that has waited [`ArenaConfig::full_grace_secs`] on a full arena is
//! answered with (1), and a `create` that arrives once the arena has been full for at
//! least that long — including that same client's automatic retry — gets (2). A
//! momentary fullness (a slot frees inside the grace) bounces nobody.
//!
//! [`CapacityWatch`] is the episode bookkeeping: when the current "full" stretch
//! started and how many players it has turned away. `/healthz` exposes it so the
//! host-side watcher can tell the owner (website repo,
//! `scripts/arena-capacity-watch.py`).
//!
//! [`ArenaConfig::full_grace_secs`]: crate::arena::config::ArenaConfig::full_grace_secs

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// `matches/create` refusal for a full arena: HTTP 503 + serviceId 402 + errorCode 4,
/// the client's `MATCHMAKING_OFFLINE` row (the only matchmaking row whose client
/// action returns the player to the main menu).
pub const FULL_SERVICE_ID: u64 = 402;
pub const FULL_ERROR_CODE: u64 = 4;

#[derive(Default)]
struct Episode {
    /// When the current full stretch was first observed; `None` while a slot is free.
    since: Option<Instant>,
    since_unix: Option<u64>,
}

/// Point-in-time view for `/healthz`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapacitySnapshot {
    /// Unix seconds the current full stretch began; `None` while a slot is free.
    pub full_since_unix: Option<u64>,
    /// Full stretches observed since the process started (monotonic).
    pub episodes: u64,
    /// Players turned away for capacity since the process started (monotonic): a
    /// `MatchmakingFailed` after the grace, or a `create` refused with 503-402-4.
    pub refusals: u64,
}

/// Observed-state tracker for "the arena is full". Nothing here decides fullness —
/// callers pass what the match registry says — so the rules are testable with a
/// hand-driven clock.
#[derive(Default)]
pub struct CapacityWatch {
    episode: Mutex<Episode>,
    episodes: AtomicU64,
    refusals: AtomicU64,
}

impl CapacityWatch {
    /// Record whether the arena is full right now. Returns the start of the current
    /// full stretch (`None` when not full). A stretch begins at the first `full`
    /// observation and ends at the first observation of a free slot.
    pub fn observe(&self, full: bool, now: Instant) -> Option<Instant> {
        let mut ep = self.episode.lock().unwrap();
        if !full {
            if ep.since.is_some() {
                log::info!("arena capacity: a match slot is free again — arena no longer full");
            }
            *ep = Episode::default();
            return None;
        }
        if ep.since.is_none() {
            ep.since = Some(now);
            ep.since_unix = Some(unix_now());
            self.episodes.fetch_add(1, Ordering::Relaxed);
            log::warn!("arena capacity: every match slot is in use — arena FULL");
        }
        ep.since
    }

    /// How long the arena has been full, given whether it is full right now.
    pub fn full_for(&self, full: bool, now: Instant) -> Option<Duration> {
        self.observe(full, now)
            .map(|since| now.saturating_duration_since(since))
    }

    pub fn note_refusal(&self) {
        self.refusals.fetch_add(1, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> CapacitySnapshot {
        CapacitySnapshot {
            full_since_unix: self.episode.lock().unwrap().since_unix,
            episodes: self.episodes.load(Ordering::Relaxed),
            refusals: self.refusals.load(Ordering::Relaxed),
        }
    }
}

/// The moment a ticket counts as "blocked by capacity": the later of when it started
/// waiting and when the arena filled up. A ticket that queued before the arena filled
/// has not been waiting on capacity all that time.
pub fn blocked_since(ticket_since: Instant, full_since: Instant) -> Instant {
    ticket_since.max(full_since)
}

/// Whether a ticket blocked since `blocked` has used up its grace at `now`.
pub fn grace_spent(blocked: Instant, grace: Duration, now: Instant) -> bool {
    now.saturating_duration_since(blocked) >= grace
}

/// Whether a fresh `matches/create` should be refused outright: the arena is full and
/// has been for at least the grace. Inside the grace the ticket is queued as usual and
/// a slot freeing up resolves it.
pub fn refuse_create(full_for: Option<Duration>, grace: Duration) -> bool {
    full_for.is_some_and(|d| d >= grace)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_episode_starts_at_the_first_full_observation_and_ends_at_a_free_slot() {
        let w = CapacityWatch::default();
        let t0 = Instant::now();
        assert_eq!(w.observe(false, t0), None);
        assert_eq!(w.snapshot().episodes, 0);

        assert_eq!(w.observe(true, t0), Some(t0));
        // Still the same stretch: the start does not move.
        assert_eq!(w.observe(true, t0 + Duration::from_secs(5)), Some(t0));
        assert_eq!(
            w.full_for(true, t0 + Duration::from_secs(7)),
            Some(Duration::from_secs(7))
        );
        assert_eq!(w.snapshot().episodes, 1);
        assert!(w.snapshot().full_since_unix.is_some());

        assert_eq!(w.observe(false, t0 + Duration::from_secs(8)), None);
        assert_eq!(w.snapshot().full_since_unix, None);

        // A new stretch is a new episode with a new start.
        let t1 = t0 + Duration::from_secs(20);
        assert_eq!(w.observe(true, t1), Some(t1));
        assert_eq!(w.snapshot().episodes, 2);
    }

    #[test]
    fn refusals_count_up_and_survive_the_episode_ending() {
        let w = CapacityWatch::default();
        let t0 = Instant::now();
        w.observe(true, t0);
        w.note_refusal();
        w.note_refusal();
        w.observe(false, t0 + Duration::from_secs(1));
        assert_eq!(w.snapshot().refusals, 2);
    }

    #[test]
    fn a_ticket_that_queued_before_the_arena_filled_is_blocked_only_from_the_fill() {
        let t0 = Instant::now();
        let queued = t0;
        let filled = t0 + Duration::from_secs(100);
        assert_eq!(blocked_since(queued, filled), filled);
        // ...and one that queued into a full arena is blocked from its own arrival.
        let late = t0 + Duration::from_secs(130);
        assert_eq!(blocked_since(late, filled), late);
    }

    #[test]
    fn the_grace_protects_a_momentary_fullness() {
        let grace = Duration::from_secs(15);
        let t0 = Instant::now();
        assert!(!grace_spent(t0, grace, t0 + Duration::from_secs(14)));
        assert!(grace_spent(t0, grace, t0 + Duration::from_secs(15)));
        // A future `blocked` (a cooldown-held ticket) has spent nothing.
        assert!(!grace_spent(t0 + Duration::from_secs(60), grace, t0));
    }

    #[test]
    fn create_is_refused_only_once_the_arena_has_been_full_for_the_grace() {
        let grace = Duration::from_secs(15);
        assert!(!refuse_create(None, grace));
        assert!(!refuse_create(Some(Duration::from_secs(3)), grace));
        assert!(refuse_create(Some(Duration::from_secs(15)), grace));
        assert!(refuse_create(Some(Duration::from_secs(600)), grace));
    }
}
