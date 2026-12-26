//! Ping fairplay telemetry and its KPIs (owner, 2026-12-20).
//!
//! WRITE. The engine ([`crate::arena::combat::engine`]) snapshots each round's
//! fairplay decision at round start ([`RoundStart`]) and, once the round is
//! decided, turns it plus the round's hit tally into one [`FairplayRoundRow`]
//! ([`build_row`]) and hands it to [`record`]: a non-blocking send into a queue
//! whose drain task ([`install`]) inserts into `arena_fairplay_rounds`. The tick
//! never waits on the database; a failed insert only logs. EVERY round is
//! recorded — fairplay on or off, h2h or vs AI — so on can be compared with off.
//!
//! READ. `GET dev/v1/arena/fairplay/stats?window=24h|7d|30d|all` (import-token
//! gated, cached [`super::top100_boards`]-style for 30 s) answers coverage, delay,
//! ping, the fairness KPIs and the advisories, all computed from a handful of
//! aggregate queries over the `ended_at` index.
//!
//! KPIs
//! - PRIMARY: in h2h rounds whose RTT gap is ≥ [`MEANINGFUL_GAP_MS`], the
//!   higher-ping player's round win rate (fair = 50 %), with a 95 % Wilson
//!   interval, fairplay on vs off. Conceded rounds are excluded (not fought out).
//! - SECONDARY: block rate (blocked ÷ incoming direct hits) of the higher- vs the
//!   lower-ping player, on vs off, and per gap bucket ([`GAP_BUCKETS_MS`]).
//! - AI: the human's round win rate vs the AI, AI-follows-fairplay vs legacy,
//!   overall and per human-RTT bucket ([`AI_RTT_BUCKETS_MS`]).
//!
//! ADVISORIES are computed verdicts with their threshold, value, n and status
//! (ok / watch / act / not-enough-data). They never change a setting: nothing
//! auto-flips. Every threshold is a named constant in the block below — the one
//! place to tune them.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use actix_web::{
    HttpRequest, get,
    http::StatusCode,
    web::{self, Json},
};
use chrono::{DateTime, Utc};
use diesel::{
    QueryableByName,
    sql_types::{BigInt, Bool, Double, Integer, Nullable, SmallInt, Text, Timestamptz},
};
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use log::{debug, error, info, warn};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

use crate::{
    DbPool, ServerGlobal,
    admin::{IMPORT_SERVICE_ID, check_import_token},
    arena::top100_boards::{cached, store},
    error::BladeApiError,
};

// -- Thresholds (the one place to tune them) ---------------------------------

/// No verdict on fewer qualifying rounds than this.
pub const MIN_ROUNDS_FOR_VERDICT: i64 = 200;
/// An h2h RTT gap below this is "equal ping" and not counted in the primary KPI.
pub const MEANINGFUL_GAP_MS: i32 = 30;
/// Gap bucket lower bounds (ms): `<30`, `30–79`, `80–149`, `≥150`.
pub const GAP_BUCKETS_MS: [i32; 3] = [30, 80, 150];
/// Human-RTT bucket lower bounds (ms) for the AI table: `<60`, `60–149`, `≥150`.
pub const AI_RTT_BUCKETS_MS: [i32; 2] = [60, 150];
/// The fair band for the higher-ping win rate.
pub const FAIR_BAND: (f64, f64) = (0.45, 0.55);
/// Below the band with the cap binding on more than this share → suggest a higher cap.
pub const CAP_SUSPECT_SHARE: f64 = 0.20;
/// Capped share of fairplay-on h2h rounds above this → "cap binds often".
pub const CAP_BINDS_SHARE: f64 = 0.25;
/// AI: human win-rate shift (follows − legacy) beyond this, CI-supported → watch.
pub const AI_SHIFT_PP: f64 = 0.08;
/// Median hold (when one is applied) above this → matches may feel sluggish.
pub const SLUGGISH_MEDIAN_MS: f64 = 100.0;
/// Higher-ping block rate trailing the lower-ping one by more than this → watch.
pub const BLOCK_GAP_PP: f64 = 0.10;
/// No round recorded for this long → telemetry broken (or the arena idle).
pub const STALE_AFTER_HOURS: i64 = 24;
/// z for a 95 % interval.
const Z95: f64 = 1.959_964;

// -- The row -----------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoundKind {
    H2h,
    Ai,
}

impl RoundKind {
    pub fn as_str(self) -> &'static str {
        match self {
            RoundKind::H2h => "h2h",
            RoundKind::Ai => "ai",
        }
    }
}

/// A round's fairplay decision, taken at round start.
#[derive(Debug, Clone, PartialEq)]
pub struct RoundStart {
    pub kind: RoundKind,
    pub fairplay_on: bool,
    pub ai_fairplay_on: bool,
    pub cap: Duration,
    /// Smoothed RTT per slot at round start (zero = unknown or a bot).
    pub rtts: Vec<Duration>,
    /// Slots `0..humans` are human.
    pub humans: usize,
    /// h2h holds per slot (all zero unless fairplay held someone).
    pub delays: Vec<Duration>,
    /// AI-follows-fairplay lag; `None` = legacy bot compensation (or h2h).
    pub ai_lag: Option<Duration>,
}

/// One `arena_fairplay_rounds` row. Slots: 0 = a, 1 = b.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FairplayRoundRow {
    /// The data world the match was played in ([`crate::realm`]): the writer
    /// records the round there, so new-app fights never land in the real table.
    pub realm: crate::realm::Realm,
    pub game_session_id: String,
    pub round: i16,
    pub kind: RoundKind,
    pub fairplay_on: bool,
    pub ai_fairplay_on: bool,
    pub cap_ms: i32,
    pub rtt_ms: [Option<i32>; 2],
    pub human: [bool; 2],
    pub delayed_slot: Option<i16>,
    pub delay_ms: i32,
    pub capped: bool,
    pub winner_slot: Option<i16>,
    pub conceded: bool,
    /// Direct hits landed unblocked, per slot.
    pub hits: [i32; 2],
    /// Incoming direct hits blocked, per slot.
    pub blocks: [i32; 2],
}

fn ms_i32(d: Duration) -> i32 {
    d.as_millis().min(i32::MAX as u128) as i32
}

/// The row for a decided round, or `None` for anything but a two-slot match.
/// `tally[slot] = [landed, blocked]` ([`super::combat::state::MatchCombat::round_tally`]).
pub fn build_row(
    game_session_id: &str,
    round: i16,
    start: &RoundStart,
    winner: Option<usize>,
    conceded: bool,
    tally: [[u32; 2]; 2],
) -> Option<FairplayRoundRow> {
    if start.rtts.len() != 2 {
        return None;
    }
    let human = [start.humans > 0, start.humans > 1];
    let rtt_ms: [Option<i32>; 2] = std::array::from_fn(|s| {
        let r = start.rtts[s];
        (human[s] && !r.is_zero()).then(|| ms_i32(r))
    });
    let (delayed_slot, delay_ms, capped) = match start.kind {
        RoundKind::H2h => {
            let held = start
                .delays
                .iter()
                .enumerate()
                .find(|(_, d)| !d.is_zero())
                .map(|(s, d)| (s as i16, ms_i32(*d)));
            let capped = match rtt_ms {
                [Some(a), Some(b)] => (a - b).abs() > ms_i32(start.cap),
                _ => false,
            };
            (held.map(|h| h.0), held.map_or(0, |h| h.1), capped)
        }
        RoundKind::Ai => {
            let bot = human.iter().position(|h| !h).map(|s| s as i16);
            let lag = start.ai_lag.map_or(0, ms_i32);
            let human_rtt = rtt_ms.iter().flatten().copied().max();
            let capped = human_rtt.is_some_and(|r| r > ms_i32(start.cap));
            ((lag > 0).then_some(bot).flatten(), lag, capped)
        }
    };
    let c = |v: u32| v.min(i32::MAX as u32) as i32;
    Some(FairplayRoundRow {
        realm: crate::realm::Realm::Real,
        game_session_id: game_session_id.to_owned(),
        round,
        kind: start.kind,
        fairplay_on: start.fairplay_on,
        ai_fairplay_on: start.ai_fairplay_on,
        cap_ms: ms_i32(start.cap),
        rtt_ms,
        human,
        delayed_slot,
        delay_ms,
        capped,
        winner_slot: winner.filter(|w| *w < 2).map(|w| w as i16),
        conceded,
        hits: [c(tally[0][0]), c(tally[1][0])],
        blocks: [c(tally[0][1]), c(tally[1][1])],
    })
}

// -- The queue ---------------------------------------------------------------

static SINK: OnceLock<UnboundedSender<FairplayRoundRow>> = OnceLock::new();

/// Wire the queue to the database and start its drain task. Called once from
/// `main.rs`; a second call is ignored.
pub fn install(pool: DbPool) {
    let (tx, mut rx) = unbounded_channel::<FairplayRoundRow>();
    if SINK.set(tx).is_err() {
        warn!("fairplay stats: queue already installed; ignoring second install()");
        return;
    }
    actix_web::rt::spawn(async move {
        info!("fairplay stats: round telemetry writer started");
        while let Some(row) = rx.recv().await {
            let res = match pool.get_in(row.realm).await {
                Ok(mut conn) => insert(&mut conn, &row).await.map_err(|e| e.to_string()),
                Err(e) => Err(e.to_string()),
            };
            if let Err(e) = res {
                warn!(
                    "fairplay stats: could not record match {} round {}: {e}",
                    row.game_session_id, row.round
                );
            }
        }
        warn!("fairplay stats: queue closed; round telemetry is no longer recorded");
    });
}

/// Queue a decided round. Never blocks, never fails the caller; without an
/// installed queue (tests, offline harness) the row is dropped.
pub fn record(row: FairplayRoundRow) {
    match SINK.get() {
        Some(tx) => {
            if tx.send(row).is_err() {
                error!("fairplay stats: writer is gone; a round's telemetry was lost");
            }
        }
        None => debug!(
            "fairplay stats: no queue (test/offline); dropping match {} round {}",
            row.game_session_id, row.round
        ),
    }
}

const INSERT_SQL: &str = "\
    INSERT INTO arena_fairplay_rounds (game_session_id, round, kind, fairplay_on, \
        ai_fairplay_on, cap_ms, rtt_a_ms, rtt_b_ms, human_a, human_b, delayed_slot, \
        delay_ms, capped, winner_slot, conceded, hits_a, hits_b, blocks_a, blocks_b) \
    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19) \
    ON CONFLICT (game_session_id, round) DO NOTHING";

pub async fn insert(
    conn: &mut AsyncPgConnection,
    r: &FairplayRoundRow,
) -> Result<(), diesel::result::Error> {
    diesel::sql_query(INSERT_SQL)
        .bind::<Text, _>(&r.game_session_id)
        .bind::<SmallInt, _>(r.round)
        .bind::<Text, _>(r.kind.as_str())
        .bind::<Bool, _>(r.fairplay_on)
        .bind::<Bool, _>(r.ai_fairplay_on)
        .bind::<Integer, _>(r.cap_ms)
        .bind::<Nullable<Integer>, _>(r.rtt_ms[0])
        .bind::<Nullable<Integer>, _>(r.rtt_ms[1])
        .bind::<Bool, _>(r.human[0])
        .bind::<Bool, _>(r.human[1])
        .bind::<Nullable<SmallInt>, _>(r.delayed_slot)
        .bind::<Integer, _>(r.delay_ms)
        .bind::<Bool, _>(r.capped)
        .bind::<Nullable<SmallInt>, _>(r.winner_slot)
        .bind::<Bool, _>(r.conceded)
        .bind::<Integer, _>(r.hits[0])
        .bind::<Integer, _>(r.hits[1])
        .bind::<Integer, _>(r.blocks[0])
        .bind::<Integer, _>(r.blocks[1])
        .execute(conn)
        .await
        .map(|_| ())
}

// -- Statistics --------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StatsWindow {
    #[serde(rename = "24h")]
    H24,
    #[serde(rename = "7d")]
    D7,
    #[serde(rename = "30d")]
    D30,
    #[serde(rename = "all")]
    All,
}

impl StatsWindow {
    pub fn parse(s: Option<&str>) -> Option<Self> {
        match s.unwrap_or("7d") {
            "24h" => Some(Self::H24),
            "7d" => Some(Self::D7),
            "30d" => Some(Self::D30),
            "all" => Some(Self::All),
            _ => None,
        }
    }

    pub fn since(self, now: DateTime<Utc>) -> DateTime<Utc> {
        match self {
            Self::H24 => now - chrono::Duration::hours(24),
            Self::D7 => now - chrono::Duration::days(7),
            Self::D30 => now - chrono::Duration::days(30),
            Self::All => DateTime::<Utc>::UNIX_EPOCH,
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::H24 => "24h",
            Self::D7 => "7d",
            Self::D30 => "30d",
            Self::All => "all",
        }
    }
}

/// 95 % Wilson score interval for `wins` of `n`.
pub fn wilson(wins: i64, n: i64) -> Option<(f64, f64)> {
    if n <= 0 {
        return None;
    }
    let (n, p) = (n as f64, wins as f64 / n as f64);
    let z2 = Z95 * Z95;
    let denom = 1.0 + z2 / n;
    let centre = (p + z2 / (2.0 * n)) / denom;
    let half = Z95 * (p * (1.0 - p) / n + z2 / (4.0 * n * n)).sqrt() / denom;
    Some(((centre - half).max(0.0), (centre + half).min(1.0)))
}

/// 95 % interval for `p1 − p2` (Newcombe's hybrid score method, from the two
/// Wilson intervals).
pub fn diff_ci(w1: i64, n1: i64, w2: i64, n2: i64) -> Option<(f64, f64)> {
    let (l1, u1) = wilson(w1, n1)?;
    let (l2, u2) = wilson(w2, n2)?;
    let (p1, p2) = (w1 as f64 / n1 as f64, w2 as f64 / n2 as f64);
    let d = p1 - p2;
    Some((
        d - ((p1 - l1).powi(2) + (u2 - p2).powi(2)).sqrt(),
        d + ((u1 - p1).powi(2) + (p2 - l2).powi(2)).sqrt(),
    ))
}

/// A proportion with its 95 % Wilson interval.
#[derive(Serialize, Debug, Clone, Copy, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct Rate {
    pub n: i64,
    pub hits: i64,
    pub rate: Option<f64>,
    pub ci_low: Option<f64>,
    pub ci_high: Option<f64>,
}

impl Rate {
    pub fn of(hits: i64, n: i64) -> Self {
        let ci = wilson(hits, n);
        Self {
            n,
            hits,
            rate: (n > 0).then(|| hits as f64 / n as f64),
            ci_low: ci.map(|c| c.0),
            ci_high: ci.map(|c| c.1),
        }
    }

    fn add(self, o: Rate) -> Rate {
        Rate::of(self.hits + o.hits, self.n + o.n)
    }

    fn ci_excludes(&self, v: f64) -> bool {
        matches!((self.ci_low, self.ci_high), (Some(l), Some(h)) if v < l || v > h)
    }
}

// Raw aggregate rows.

#[derive(QueryableByName, Debug, Clone, Default, PartialEq)]
pub struct SummaryRow {
    #[diesel(sql_type = BigInt)]
    pub rows: i64,
    #[diesel(sql_type = Nullable<Timestamptz>)]
    pub newest: Option<DateTime<Utc>>,
    #[diesel(sql_type = BigInt)]
    pub h2h: i64,
    #[diesel(sql_type = BigInt)]
    pub ai: i64,
    #[diesel(sql_type = BigInt)]
    pub h2h_on: i64,
    #[diesel(sql_type = BigInt)]
    pub h2h_applied: i64,
    #[diesel(sql_type = BigInt)]
    pub h2h_capped: i64,
    #[diesel(sql_type = BigInt)]
    pub ai_follows: i64,
    #[diesel(sql_type = BigInt)]
    pub ai_applied: i64,
    #[diesel(sql_type = BigInt)]
    pub ai_capped: i64,
    #[diesel(sql_type = Nullable<Double>)]
    pub h2h_delay_p50: Option<f64>,
    #[diesel(sql_type = Nullable<Double>)]
    pub h2h_delay_p90: Option<f64>,
    #[diesel(sql_type = Nullable<Integer>)]
    pub h2h_delay_max: Option<i32>,
    #[diesel(sql_type = Nullable<Double>)]
    pub ai_lag_p50: Option<f64>,
    #[diesel(sql_type = Nullable<Double>)]
    pub ai_lag_p90: Option<f64>,
    #[diesel(sql_type = Nullable<Integer>)]
    pub ai_lag_max: Option<i32>,
    #[diesel(sql_type = Nullable<Double>)]
    pub gap_p50: Option<f64>,
    #[diesel(sql_type = Nullable<Double>)]
    pub gap_p90: Option<f64>,
}

const SUMMARY_SQL: &str = "\
    SELECT count(*)::bigint AS rows, max(ended_at) AS newest, \
      count(*) FILTER (WHERE kind = 'h2h')::bigint AS h2h, \
      count(*) FILTER (WHERE kind = 'ai')::bigint AS ai, \
      count(*) FILTER (WHERE kind = 'h2h' AND fairplay_on)::bigint AS h2h_on, \
      count(*) FILTER (WHERE kind = 'h2h' AND fairplay_on AND delay_ms > 0)::bigint AS h2h_applied, \
      count(*) FILTER (WHERE kind = 'h2h' AND fairplay_on AND capped)::bigint AS h2h_capped, \
      count(*) FILTER (WHERE kind = 'ai' AND fairplay_on AND ai_fairplay_on)::bigint AS ai_follows, \
      count(*) FILTER (WHERE kind = 'ai' AND fairplay_on AND ai_fairplay_on AND delay_ms > 0)::bigint AS ai_applied, \
      count(*) FILTER (WHERE kind = 'ai' AND fairplay_on AND ai_fairplay_on AND capped)::bigint AS ai_capped, \
      percentile_cont(0.5) WITHIN GROUP (ORDER BY delay_ms) \
        FILTER (WHERE kind = 'h2h' AND fairplay_on AND delay_ms > 0) AS h2h_delay_p50, \
      percentile_cont(0.9) WITHIN GROUP (ORDER BY delay_ms) \
        FILTER (WHERE kind = 'h2h' AND fairplay_on AND delay_ms > 0) AS h2h_delay_p90, \
      max(delay_ms) FILTER (WHERE kind = 'h2h' AND fairplay_on AND delay_ms > 0) AS h2h_delay_max, \
      percentile_cont(0.5) WITHIN GROUP (ORDER BY delay_ms) \
        FILTER (WHERE kind = 'ai' AND fairplay_on AND ai_fairplay_on AND delay_ms > 0) AS ai_lag_p50, \
      percentile_cont(0.9) WITHIN GROUP (ORDER BY delay_ms) \
        FILTER (WHERE kind = 'ai' AND fairplay_on AND ai_fairplay_on AND delay_ms > 0) AS ai_lag_p90, \
      max(delay_ms) FILTER (WHERE kind = 'ai' AND fairplay_on AND ai_fairplay_on AND delay_ms > 0) AS ai_lag_max, \
      percentile_cont(0.5) WITHIN GROUP (ORDER BY abs(rtt_a_ms - rtt_b_ms)) \
        FILTER (WHERE kind = 'h2h' AND rtt_a_ms IS NOT NULL AND rtt_b_ms IS NOT NULL) AS gap_p50, \
      percentile_cont(0.9) WITHIN GROUP (ORDER BY abs(rtt_a_ms - rtt_b_ms)) \
        FILTER (WHERE kind = 'h2h' AND rtt_a_ms IS NOT NULL AND rtt_b_ms IS NOT NULL) AS gap_p90 \
    FROM arena_fairplay_rounds WHERE ended_at >= $1";

#[derive(QueryableByName, Debug, Clone, Default, PartialEq)]
pub struct PingRow {
    #[diesel(sql_type = BigInt)]
    pub n: i64,
    #[diesel(sql_type = Nullable<Double>)]
    pub p50: Option<f64>,
    #[diesel(sql_type = Nullable<Double>)]
    pub p90: Option<f64>,
}

/// Every human slot's RTT, one sample per human per round.
const PING_SQL: &str = "\
    SELECT count(*)::bigint AS n, \
      percentile_cont(0.5) WITHIN GROUP (ORDER BY v.r) AS p50, \
      percentile_cont(0.9) WITHIN GROUP (ORDER BY v.r) AS p90 \
    FROM arena_fairplay_rounds f \
    CROSS JOIN LATERAL (VALUES (f.rtt_a_ms, f.human_a), (f.rtt_b_ms, f.human_b)) AS v(r, hu) \
    WHERE f.ended_at >= $1 AND v.hu AND v.r IS NOT NULL";

#[derive(QueryableByName, Debug, Clone, PartialEq)]
pub struct H2hRow {
    #[diesel(sql_type = Bool)]
    pub fairplay_on: bool,
    /// 0..=3 → [`GAP_BUCKETS_MS`].
    #[diesel(sql_type = Integer)]
    pub bucket: i32,
    #[diesel(sql_type = BigInt)]
    pub n: i64,
    #[diesel(sql_type = BigInt)]
    pub hi_wins: i64,
    #[diesel(sql_type = BigInt)]
    pub hi_blocks: i64,
    /// Hits that landed on the higher-ping player (= the lower-ping player's).
    #[diesel(sql_type = BigInt)]
    pub hi_hit_on: i64,
    #[diesel(sql_type = BigInt)]
    pub lo_blocks: i64,
    #[diesel(sql_type = BigInt)]
    pub lo_hit_on: i64,
}

/// Decided, fought-out h2h rounds with both RTTs, normalised to the higher-ping
/// side (`hi`; a tie counts slot a, harmless: ties sit in the `<30` bucket).
const H2H_SQL: &str = "\
    SELECT fairplay_on, \
      (CASE WHEN gap < $2 THEN 0 WHEN gap < $3 THEN 1 WHEN gap < $4 THEN 2 ELSE 3 END)::int AS bucket, \
      count(*)::bigint AS n, \
      count(*) FILTER (WHERE winner_slot = hi)::bigint AS hi_wins, \
      coalesce(sum(CASE WHEN hi = 0 THEN blocks_a ELSE blocks_b END), 0)::bigint AS hi_blocks, \
      coalesce(sum(CASE WHEN hi = 0 THEN hits_b ELSE hits_a END), 0)::bigint AS hi_hit_on, \
      coalesce(sum(CASE WHEN hi = 0 THEN blocks_b ELSE blocks_a END), 0)::bigint AS lo_blocks, \
      coalesce(sum(CASE WHEN hi = 0 THEN hits_a ELSE hits_b END), 0)::bigint AS lo_hit_on \
    FROM (SELECT *, abs(rtt_a_ms - rtt_b_ms) AS gap, \
                 (CASE WHEN rtt_a_ms >= rtt_b_ms THEN 0 ELSE 1 END)::smallint AS hi \
          FROM arena_fairplay_rounds \
          WHERE ended_at >= $1 AND kind = 'h2h' AND rtt_a_ms IS NOT NULL \
            AND rtt_b_ms IS NOT NULL AND winner_slot IS NOT NULL AND NOT conceded) r \
    GROUP BY 1, 2";

#[derive(QueryableByName, Debug, Clone, PartialEq)]
pub struct AiRow {
    #[diesel(sql_type = Bool)]
    pub follows: bool,
    /// -1 = RTT unknown, 0..=2 → [`AI_RTT_BUCKETS_MS`].
    #[diesel(sql_type = Integer)]
    pub bucket: i32,
    #[diesel(sql_type = BigInt)]
    pub n: i64,
    #[diesel(sql_type = BigInt)]
    pub human_wins: i64,
}

const AI_SQL: &str = "\
    SELECT follows, \
      (CASE WHEN hrtt IS NULL THEN -1 WHEN hrtt < $2 THEN 0 WHEN hrtt < $3 THEN 1 ELSE 2 END)::int AS bucket, \
      count(*)::bigint AS n, count(*) FILTER (WHERE human_won)::bigint AS human_wins \
    FROM (SELECT (fairplay_on AND ai_fairplay_on) AS follows, \
                 (CASE WHEN human_a THEN rtt_a_ms ELSE rtt_b_ms END) AS hrtt, \
                 (CASE WHEN winner_slot = 0 THEN human_a ELSE human_b END) AS human_won \
          FROM arena_fairplay_rounds \
          WHERE ended_at >= $1 AND kind = 'ai' AND winner_slot IS NOT NULL AND NOT conceded) r \
    GROUP BY 1, 2";

/// Everything the database answers for one window.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RawStats {
    pub summary: SummaryRow,
    pub ping: PingRow,
    pub h2h: Vec<H2hRow>,
    pub ai: Vec<AiRow>,
}

pub async fn load_raw(
    conn: &mut AsyncPgConnection,
    since: DateTime<Utc>,
) -> Result<RawStats, diesel::result::Error> {
    let summary = diesel::sql_query(SUMMARY_SQL)
        .bind::<Timestamptz, _>(since)
        .get_result::<SummaryRow>(conn)
        .await?;
    let ping = diesel::sql_query(PING_SQL)
        .bind::<Timestamptz, _>(since)
        .get_result::<PingRow>(conn)
        .await?;
    let h2h = diesel::sql_query(H2H_SQL)
        .bind::<Timestamptz, _>(since)
        .bind::<Integer, _>(GAP_BUCKETS_MS[0])
        .bind::<Integer, _>(GAP_BUCKETS_MS[1])
        .bind::<Integer, _>(GAP_BUCKETS_MS[2])
        .load::<H2hRow>(conn)
        .await?;
    let ai = diesel::sql_query(AI_SQL)
        .bind::<Timestamptz, _>(since)
        .bind::<Integer, _>(AI_RTT_BUCKETS_MS[0])
        .bind::<Integer, _>(AI_RTT_BUCKETS_MS[1])
        .load::<AiRow>(conn)
        .await?;
    Ok(RawStats {
        summary,
        ping,
        h2h,
        ai,
    })
}

// The answer.

#[derive(Serialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Freshness {
    pub newest_ended_at: Option<DateTime<Utc>>,
    pub rows: i64,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Coverage {
    pub h2h_rounds: i64,
    pub ai_rounds: i64,
    pub h2h_fairplay_on: i64,
    /// Share of fairplay-on h2h rounds where someone was actually held.
    pub h2h_applied: Rate,
    /// Share of fairplay-on h2h rounds where the gap exceeded the cap.
    pub h2h_capped: Rate,
    pub ai_follows: i64,
    /// Share of AI-follows rounds where the AI waited at all.
    pub ai_applied: Rate,
    pub ai_capped: Rate,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Spread {
    pub p50: Option<f64>,
    pub p90: Option<f64>,
    pub max: Option<f64>,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DelayStats {
    /// The hold on the faster human, rounds where one was applied.
    pub h2h_hold_ms: Spread,
    /// The AI's perception lag, AI-follows rounds where it was non-zero.
    pub ai_lag_ms: Spread,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PingStats {
    /// Human RTT, one sample per human per round.
    pub rtt_ms: Spread,
    pub rtt_samples: i64,
    /// |RTT a − RTT b| in h2h rounds.
    pub h2h_gap_ms: Spread,
}

#[derive(Serialize, Debug, Clone, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct SideBlocks {
    pub hi_blocked: i64,
    pub hi_incoming: i64,
    pub hi_rate: Option<f64>,
    pub lo_blocked: i64,
    pub lo_incoming: i64,
    pub lo_rate: Option<f64>,
}

impl SideBlocks {
    fn from_rows<'a>(rows: impl Iterator<Item = &'a H2hRow>) -> Self {
        let mut s = SideBlocks::default();
        for r in rows {
            s.hi_blocked += r.hi_blocks;
            s.hi_incoming += r.hi_blocks + r.hi_hit_on;
            s.lo_blocked += r.lo_blocks;
            s.lo_incoming += r.lo_blocks + r.lo_hit_on;
        }
        let rate = |b: i64, n: i64| (n > 0).then(|| b as f64 / n as f64);
        s.hi_rate = rate(s.hi_blocked, s.hi_incoming);
        s.lo_rate = rate(s.lo_blocked, s.lo_incoming);
        s
    }
}

#[derive(Serialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FairnessSide {
    /// Higher-ping player's round win rate, gap ≥ [`MEANINGFUL_GAP_MS`].
    pub hi_win: Rate,
    pub blocks: SideBlocks,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Fairness {
    pub min_gap_ms: i32,
    pub on: FairnessSide,
    pub off: FairnessSide,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GapBucket {
    pub label: String,
    pub fairplay_on: bool,
    pub hi_win: Rate,
    pub blocks: SideBlocks,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AiBucket {
    pub label: String,
    pub follows: Rate,
    pub legacy: Rate,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AiStats {
    /// Human round win rate vs the AI, AI-follows-fairplay.
    pub follows: Rate,
    /// … and with the legacy bot compensation.
    pub legacy: Rate,
    pub shift_ci_low: Option<f64>,
    pub shift_ci_high: Option<f64>,
    pub buckets: Vec<AiBucket>,
}

#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum AdvisoryStatus {
    Ok,
    Watch,
    Act,
    NotEnoughData,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Advisory {
    pub id: &'static str,
    pub title: &'static str,
    /// The rule in words, thresholds included.
    pub rule: String,
    pub value: Option<f64>,
    pub n: i64,
    pub status: AdvisoryStatus,
    /// What the status suggests (never applied automatically).
    pub note: String,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Thresholds {
    pub min_rounds_for_verdict: i64,
    pub meaningful_gap_ms: i32,
    pub gap_buckets_ms: [i32; 3],
    pub ai_rtt_buckets_ms: [i32; 2],
    pub fair_band: (f64, f64),
    pub cap_suspect_share: f64,
    pub cap_binds_share: f64,
    pub ai_shift_pp: f64,
    pub sluggish_median_ms: f64,
    pub block_gap_pp: f64,
    pub stale_after_hours: i64,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            min_rounds_for_verdict: MIN_ROUNDS_FOR_VERDICT,
            meaningful_gap_ms: MEANINGFUL_GAP_MS,
            gap_buckets_ms: GAP_BUCKETS_MS,
            ai_rtt_buckets_ms: AI_RTT_BUCKETS_MS,
            fair_band: FAIR_BAND,
            cap_suspect_share: CAP_SUSPECT_SHARE,
            cap_binds_share: CAP_BINDS_SHARE,
            ai_shift_pp: AI_SHIFT_PP,
            sluggish_median_ms: SLUGGISH_MEDIAN_MS,
            block_gap_pp: BLOCK_GAP_PP,
            stale_after_hours: STALE_AFTER_HOURS,
        }
    }
}

#[derive(Serialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct StatsResponse {
    pub window: StatsWindow,
    pub since: DateTime<Utc>,
    pub generated_at: DateTime<Utc>,
    pub cap_ms: i32,
    pub freshness: Freshness,
    pub coverage: Coverage,
    pub delay: DelayStats,
    pub ping: PingStats,
    pub fairness: Fairness,
    pub gap_buckets: Vec<GapBucket>,
    pub ai: AiStats,
    pub advisories: Vec<Advisory>,
    pub thresholds: Thresholds,
}

fn gap_label(bucket: usize) -> String {
    let b = GAP_BUCKETS_MS;
    match bucket {
        0 => format!("<{}", b[0]),
        1 => format!("{}–{}", b[0], b[1] - 1),
        2 => format!("{}–{}", b[1], b[2] - 1),
        _ => format!("≥{}", b[2]),
    }
}

fn ai_label(bucket: i32) -> String {
    let b = AI_RTT_BUCKETS_MS;
    match bucket {
        -1 => "unknown".into(),
        0 => format!("<{}", b[0]),
        1 => format!("{}–{}", b[0], b[1] - 1),
        _ => format!("≥{}", b[1]),
    }
}

fn pct(v: f64) -> String {
    format!("{:.0} %", v * 100.0)
}

/// The full answer from the raw aggregates: pure, so every rule is unit-tested.
pub fn compute(
    raw: &RawStats,
    window: StatsWindow,
    since: DateTime<Utc>,
    now: DateTime<Utc>,
    cap_ms: i32,
) -> StatsResponse {
    let s = &raw.summary;
    let coverage = Coverage {
        h2h_rounds: s.h2h,
        ai_rounds: s.ai,
        h2h_fairplay_on: s.h2h_on,
        h2h_applied: Rate::of(s.h2h_applied, s.h2h_on),
        h2h_capped: Rate::of(s.h2h_capped, s.h2h_on),
        ai_follows: s.ai_follows,
        ai_applied: Rate::of(s.ai_applied, s.ai_follows),
        ai_capped: Rate::of(s.ai_capped, s.ai_follows),
    };
    let delay = DelayStats {
        h2h_hold_ms: Spread {
            p50: s.h2h_delay_p50,
            p90: s.h2h_delay_p90,
            max: s.h2h_delay_max.map(f64::from),
        },
        ai_lag_ms: Spread {
            p50: s.ai_lag_p50,
            p90: s.ai_lag_p90,
            max: s.ai_lag_max.map(f64::from),
        },
    };
    let ping = PingStats {
        rtt_ms: Spread {
            p50: raw.ping.p50,
            p90: raw.ping.p90,
            max: None,
        },
        rtt_samples: raw.ping.n,
        h2h_gap_ms: Spread {
            p50: s.gap_p50,
            p90: s.gap_p90,
            max: None,
        },
    };

    let side = |on: bool| {
        let rows = || {
            raw.h2h
                .iter()
                .filter(move |r| r.fairplay_on == on && r.bucket >= 1)
        };
        FairnessSide {
            hi_win: rows().fold(Rate::default(), |a, r| a.add(Rate::of(r.hi_wins, r.n))),
            blocks: SideBlocks::from_rows(rows()),
        }
    };
    let fairness = Fairness {
        min_gap_ms: MEANINGFUL_GAP_MS,
        on: side(true),
        off: side(false),
    };
    let mut gap_buckets = Vec::new();
    for on in [true, false] {
        for b in 0..=3 {
            let rows: Vec<&H2hRow> = raw
                .h2h
                .iter()
                .filter(|r| r.fairplay_on == on && r.bucket == b)
                .collect();
            gap_buckets.push(GapBucket {
                label: gap_label(b as usize),
                fairplay_on: on,
                hi_win: rows
                    .iter()
                    .fold(Rate::default(), |a, r| a.add(Rate::of(r.hi_wins, r.n))),
                blocks: SideBlocks::from_rows(rows.into_iter()),
            });
        }
    }

    let ai_rate = |follows: bool, bucket: Option<i32>| {
        raw.ai
            .iter()
            .filter(|r| r.follows == follows && bucket.is_none_or(|b| r.bucket == b))
            .fold(Rate::default(), |a, r| a.add(Rate::of(r.human_wins, r.n)))
    };
    let (follows, legacy) = (ai_rate(true, None), ai_rate(false, None));
    let shift = diff_ci(follows.hits, follows.n, legacy.hits, legacy.n);
    let ai = AiStats {
        follows,
        legacy,
        shift_ci_low: shift.map(|c| c.0),
        shift_ci_high: shift.map(|c| c.1),
        buckets: [0, 1, 2, -1]
            .into_iter()
            .map(|b| AiBucket {
                label: ai_label(b),
                follows: ai_rate(true, Some(b)),
                legacy: ai_rate(false, Some(b)),
            })
            .collect(),
    };

    let advisories = advisories(&coverage, &delay, &fairness, &ai, &raw.summary, now);
    StatsResponse {
        window,
        since,
        generated_at: now,
        cap_ms,
        freshness: Freshness {
            newest_ended_at: s.newest,
            rows: s.rows,
        },
        coverage,
        delay,
        ping,
        fairness,
        gap_buckets,
        ai,
        advisories,
        thresholds: Thresholds::default(),
    }
}

/// The update rules. Each is a verdict for a human to act on; none flips a switch.
pub fn advisories(
    coverage: &Coverage,
    delay: &DelayStats,
    fairness: &Fairness,
    ai: &AiStats,
    summary: &SummaryRow,
    now: DateTime<Utc>,
) -> Vec<Advisory> {
    use AdvisoryStatus::*;
    let min = MIN_ROUNDS_FOR_VERDICT;
    let (lo, hi) = FAIR_BAND;
    let mut out = Vec::new();

    // 1. Primary: is the higher-ping player still winning about half?
    let w = &fairness.on.hi_win;
    let capped_share = coverage.h2h_capped.rate.unwrap_or(0.0);
    let (status, note) = match w.rate {
        _ if w.n < min => (NotEnoughData, format!("{} of {min} rounds so far.", w.n)),
        Some(r) if (lo..=hi).contains(&r) => (Ok, "Within the fair band.".into()),
        Some(r) => {
            let st = if w.ci_excludes(0.5) { Act } else { Watch };
            let why = if r < lo && capped_share > CAP_SUSPECT_SHARE {
                format!(
                    "Higher-ping players still lose more and the cap binds in {} of rounds — consider raising ARENA_FAIRPLAY_CAP_MS.",
                    pct(capped_share)
                )
            } else if r < lo {
                "Higher-ping players still lose more although the cap rarely binds — look beyond input delay (packet loss, jitter, client-side timing).".into()
            } else {
                "Higher-ping players now win more — fairplay may over-correct; consider a lower cap or check the RTT estimate.".into()
            };
            let why = if st == Watch {
                format!("{why} (95 % interval still includes 50 % — keep watching.)")
            } else {
                why
            };
            (st, why)
        }
        None => (NotEnoughData, "No rounds.".into()),
    };
    out.push(Advisory {
        id: "hi-ping-win-rate",
        title: "Higher-ping win rate (fairplay on)",
        rule: format!(
            "h2h rounds with gap ≥ {MEANINGFUL_GAP_MS} ms, n ≥ {min}: ok inside {}–{}; outside → act if the 95 % CI excludes 50 %, else watch. Below with capped share > {} → raise the cap; above → over-correcting.",
            pct(lo),
            pct(hi),
            pct(CAP_SUSPECT_SHARE)
        ),
        value: w.rate,
        n: w.n,
        status,
        note,
    });

    // 2. Does the cap bind often?
    let c = &coverage.h2h_capped;
    let (status, note) = match c.rate {
        _ if c.n < min => (NotEnoughData, format!("{} of {min} rounds so far.", c.n)),
        Some(r) if r > CAP_BINDS_SHARE => (
            Watch,
            "The cap binds often: in those rounds the slower player keeps the rest of the gap."
                .into(),
        ),
        _ => (Ok, "The cap rarely binds.".into()),
    };
    out.push(Advisory {
        id: "cap-binds",
        title: "Cap binds",
        rule: format!(
            "Share of fairplay-on h2h rounds whose RTT gap exceeded the cap; n ≥ {min}: > {} → watch.",
            pct(CAP_BINDS_SHARE)
        ),
        value: c.rate,
        n: c.n,
        status,
        note,
    });

    // 3. Sluggishness: how long is the faster player held?
    let n_applied = coverage.h2h_applied.hits;
    let (status, note) = match delay.h2h_hold_ms.p50 {
        _ if n_applied < min => (
            NotEnoughData,
            format!("{n_applied} of {min} held rounds so far."),
        ),
        Some(m) if m > SLUGGISH_MEDIAN_MS => (
            Watch,
            "The faster player is typically held long — matches may feel sluggish to them.".into(),
        ),
        _ => (Ok, "Typical hold is short.".into()),
    };
    out.push(Advisory {
        id: "median-hold",
        title: "Median hold (h2h)",
        rule: format!(
            "Median hold on the faster player, rounds where one applied; n ≥ {min}: > {SLUGGISH_MEDIAN_MS:.0} ms → watch."
        ),
        value: delay.h2h_hold_ms.p50,
        n: n_applied,
        status,
        note,
    });

    // 4. Block-rate gap between the sides (secondary KPI).
    let b = &fairness.on.blocks;
    let (value, status, note) = match (b.hi_rate, b.lo_rate) {
        _ if b.hi_incoming.min(b.lo_incoming) < min => (
            b.hi_rate.zip(b.lo_rate).map(|(h, l)| h - l),
            NotEnoughData,
            format!(
                "{} of {min} incoming hits on the thinner side so far.",
                b.hi_incoming.min(b.lo_incoming)
            ),
        ),
        (Some(h), Some(l)) => {
            let d = h - l;
            let ci = diff_ci(b.hi_blocked, b.hi_incoming, b.lo_blocked, b.lo_incoming);
            if d < -BLOCK_GAP_PP && ci.is_some_and(|c| c.1 < 0.0) {
                (
                    Some(d),
                    Watch,
                    "Higher-ping players block clearly less — their reaction window is still shorter.".into(),
                )
            } else {
                (Some(d), Ok, "Both sides block about equally.".into())
            }
        }
        _ => (None, NotEnoughData, "No hits recorded.".into()),
    };
    out.push(Advisory {
        id: "block-gap",
        title: "Block-rate gap (fairplay on)",
        rule: format!(
            "Higher-ping block rate − lower-ping block rate, gap ≥ {MEANINGFUL_GAP_MS} ms; ≥ {min} incoming hits per side: below −{:.0} pp with the CI below 0 → watch.",
            BLOCK_GAP_PP * 100.0
        ),
        value,
        n: b.hi_incoming.min(b.lo_incoming),
        status,
        note,
    });

    // 5. AI difficulty shift.
    let n_ai = ai.follows.n.min(ai.legacy.n);
    let shift = ai.follows.rate.zip(ai.legacy.rate).map(|(f, l)| f - l);
    let (status, note) = match shift {
        _ if n_ai < min => (
            NotEnoughData,
            format!(
                "Needs {min} rounds on each side (follows {}, legacy {}). Legacy rounds only accrue while the AI switch is off.",
                ai.follows.n, ai.legacy.n
            ),
        ),
        Some(d)
            if d.abs() > AI_SHIFT_PP
                && matches!((ai.shift_ci_low, ai.shift_ci_high), (Some(l), Some(h)) if l > 0.0 || h < 0.0) =>
        {
            (
                Watch,
                if d > 0.0 {
                    "Humans beat the AI clearly more under AI-follows-fairplay — the AI got easier."
                } else {
                    "Humans beat the AI clearly less under AI-follows-fairplay — the AI got harder."
                }
                .into(),
            )
        }
        _ => (Ok, "AI difficulty about unchanged.".into()),
    };
    out.push(Advisory {
        id: "ai-difficulty",
        title: "AI difficulty shift",
        rule: format!(
            "Human round win rate vs AI, follows − legacy; n ≥ {min} each: |shift| > {:.0} pp with the CI excluding 0 → watch.",
            AI_SHIFT_PP * 100.0
        ),
        value: shift,
        n: n_ai,
        status,
        note,
    });

    // 6. Freshness: is telemetry arriving at all?
    let age_h = summary
        .newest
        .map(|t| (now - t).num_minutes() as f64 / 60.0);
    let (status, note) = match age_h {
        None => (
            NotEnoughData,
            "No rounds recorded in this window (fork not deployed yet, or no matches).".into(),
        ),
        Some(h) if h > STALE_AFTER_HOURS as f64 => (
            Watch,
            "No round recorded recently — telemetry broken, or the arena idle.".into(),
        ),
        _ => (Ok, "Rounds are being recorded.".into()),
    };
    out.push(Advisory {
        id: "freshness",
        title: "Telemetry freshness",
        rule: format!("Newest recorded round older than {STALE_AFTER_HOURS} h → watch."),
        value: age_h,
        n: summary.rows,
        status,
        note,
    });
    out
}

#[derive(Deserialize, Debug)]
pub struct StatsQuery {
    #[serde(default)]
    pub window: Option<String>,
}

const BAD_WINDOW: u64 = 170;
const QUERY_FAILED: u64 = 171;
const QUERY_TIMEOUT: u64 = 172;
/// The whole stats read gives up after this (the page then says "unavailable").
const STATS_TIMEOUT: Duration = Duration::from_secs(10);

/// `GET /…/dev/v1/arena/fairplay/stats?window=24h|7d|30d|all` (default 7d).
#[get("/blades.bgs.services/api/dev/v1/arena/fairplay/stats")]
pub async fn get_fairplay_stats_route(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    query: web::Query<StatsQuery>,
) -> Result<Json<serde_json::Value>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let window = StatsWindow::parse(query.window.as_deref()).ok_or_else(|| {
        BladeApiError::new(StatusCode::BAD_REQUEST, IMPORT_SERVICE_ID, BAD_WINDOW)
    })?;
    let key = format!("fairplay-stats:{}", window.key());
    if let Some(v) = cached(&key) {
        return Ok(Json(v));
    }
    let now = Utc::now();
    let since = window.since(now);
    let pool = app_state.db_pool.clone();
    let raw = tokio::time::timeout(STATS_TIMEOUT, async move {
        let mut conn = pool.get().await.map_err(|e| e.to_string())?;
        load_raw(&mut conn, since).await.map_err(|e| e.to_string())
    })
    .await
    .map_err(|_| {
        warn!("fairplay stats: query timed out");
        BladeApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            IMPORT_SERVICE_ID,
            QUERY_TIMEOUT,
        )
    })?
    .map_err(|e| {
        warn!("fairplay stats: query failed: {e}");
        BladeApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            IMPORT_SERVICE_ID,
            QUERY_FAILED,
        )
    })?;
    let cap_ms = ms_i32(super::combat::input_delay::cap());
    let value = serde_json::to_value(compute(&raw, window, since, now, cap_ms))
        .map_err(BladeApiError::generic_internal_error)?;
    store(key, &value);
    Ok(Json(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use diesel_async::{AsyncConnection, SimpleAsyncConnection};

    fn ms(v: u64) -> Duration {
        Duration::from_millis(v)
    }

    fn h2h(rtt: [u64; 2], delays: [u64; 2], on: bool) -> RoundStart {
        RoundStart {
            kind: RoundKind::H2h,
            fairplay_on: on,
            ai_fairplay_on: true,
            cap: ms(150),
            rtts: rtt.iter().map(|v| ms(*v)).collect(),
            humans: 2,
            delays: delays.iter().map(|v| ms(*v)).collect(),
            ai_lag: None,
        }
    }

    #[test]
    fn an_h2h_row_names_the_held_slot_and_the_tally() {
        let r = build_row(
            "m",
            2,
            &h2h([20, 150], [130, 0], true),
            Some(1),
            false,
            [[3, 1], [2, 4]],
        )
        .unwrap();
        assert_eq!(r.kind, RoundKind::H2h);
        assert_eq!(r.rtt_ms, [Some(20), Some(150)]);
        assert_eq!(
            (r.delayed_slot, r.delay_ms, r.capped),
            (Some(0), 130, false)
        );
        assert_eq!((r.winner_slot, r.round, r.conceded), (Some(1), 2, false));
        assert_eq!((r.hits, r.blocks), ([3, 2], [1, 4]));
        assert_eq!(r.human, [true, true]);
    }

    #[test]
    fn a_gap_over_the_cap_is_capped_even_with_fairplay_off() {
        let r = build_row(
            "m",
            1,
            &h2h([20, 400], [150, 0], true),
            Some(0),
            false,
            [[0; 2]; 2],
        )
        .unwrap();
        assert!(r.capped);
        assert_eq!(r.delay_ms, 150);
        let r = build_row(
            "m",
            1,
            &h2h([20, 400], [0, 0], false),
            None,
            true,
            [[0; 2]; 2],
        )
        .unwrap();
        assert!(r.capped && !r.fairplay_on);
        assert_eq!((r.delayed_slot, r.delay_ms), (None, 0));
        assert!(r.conceded && r.winner_slot.is_none());
    }

    #[test]
    fn an_ai_row_records_the_lag_on_the_bot_and_no_bot_rtt() {
        let start = RoundStart {
            kind: RoundKind::Ai,
            fairplay_on: true,
            ai_fairplay_on: true,
            cap: ms(150),
            rtts: vec![ms(200), ms(0)],
            humans: 1,
            delays: vec![ms(0), ms(0)],
            ai_lag: Some(ms(150)),
        };
        let r = build_row("m", 1, &start, Some(0), false, [[1, 0], [0, 0]]).unwrap();
        assert_eq!(r.human, [true, false]);
        assert_eq!(r.rtt_ms, [Some(200), None]);
        assert_eq!((r.delayed_slot, r.delay_ms, r.capped), (Some(1), 150, true));
        // Legacy: no lag recorded, still marked capped (the RTT exceeded it).
        let legacy = RoundStart {
            ai_fairplay_on: false,
            ai_lag: None,
            ..start
        };
        let r = build_row("m", 1, &legacy, Some(1), false, [[0; 2]; 2]).unwrap();
        assert_eq!((r.delayed_slot, r.delay_ms, r.capped), (None, 0, true));
    }

    #[test]
    fn only_two_slot_matches_are_recorded() {
        let mut s = h2h([20, 30], [10, 0], true);
        s.rtts.push(ms(40));
        assert!(build_row("m", 1, &s, Some(0), false, [[0; 2]; 2]).is_none());
    }

    #[test]
    fn record_without_a_queue_is_a_no_op() {
        let r = build_row(
            "m",
            1,
            &h2h([20, 30], [10, 0], true),
            Some(0),
            false,
            [[0; 2]; 2],
        )
        .unwrap();
        record(r); // must not panic
    }

    #[test]
    fn wilson_matches_known_values() {
        // 50 of 100: 0.4038–0.5962 (standard table).
        let (l, h) = wilson(50, 100).unwrap();
        assert!(
            (l - 0.4038).abs() < 1e-3 && (h - 0.5962).abs() < 1e-3,
            "{l} {h}"
        );
        // 0 of 10: 0–0.2775.
        let (l, h) = wilson(0, 10).unwrap();
        assert!(l.abs() < 1e-9 && (h - 0.2775).abs() < 1e-3, "{l} {h}");
        assert!(wilson(0, 0).is_none());
        // Newcombe for 56/70 vs 48/80 (his paper's example 1): 0.0524–0.3339.
        let (l, h) = diff_ci(56, 70, 48, 80).unwrap();
        assert!(
            (l - 0.0524).abs() < 2e-3 && (h - 0.3339).abs() < 2e-3,
            "{l} {h}"
        );
    }

    #[test]
    fn windows_parse_and_default_to_a_week() {
        assert_eq!(StatsWindow::parse(None), Some(StatsWindow::D7));
        assert_eq!(StatsWindow::parse(Some("24h")), Some(StatsWindow::H24));
        assert_eq!(StatsWindow::parse(Some("all")), Some(StatsWindow::All));
        assert_eq!(StatsWindow::parse(Some("1y")), None);
    }

    fn h2h_row(on: bool, bucket: i32, n: i64, hi_wins: i64) -> H2hRow {
        H2hRow {
            fairplay_on: on,
            bucket,
            n,
            hi_wins,
            hi_blocks: 0,
            hi_hit_on: 0,
            lo_blocks: 0,
            lo_hit_on: 0,
        }
    }

    fn status(resp: &StatsResponse, id: &str) -> AdvisoryStatus {
        resp.advisories.iter().find(|a| a.id == id).unwrap().status
    }

    fn now() -> DateTime<Utc> {
        "2026-12-20T12:00:00Z".parse().unwrap()
    }

    #[test]
    fn too_few_rounds_gives_no_verdict() {
        let raw = RawStats {
            h2h: vec![h2h_row(true, 1, 50, 10)],
            ..Default::default()
        };
        let r = compute(&raw, StatsWindow::D7, now(), now(), 150);
        for a in &r.advisories {
            assert_eq!(a.status, AdvisoryStatus::NotEnoughData, "{}", a.id);
        }
        assert_eq!(r.fairness.on.hi_win.n, 50);
    }

    #[test]
    fn the_primary_kpi_ignores_small_gaps_and_judges_the_band() {
        // Small-gap rounds (bucket 0) never count.
        let mut raw = RawStats {
            h2h: vec![
                h2h_row(true, 0, 5000, 0),
                h2h_row(true, 1, 150, 75),
                h2h_row(true, 2, 150, 75),
            ],
            ..Default::default()
        };
        let r = compute(&raw, StatsWindow::D7, now(), now(), 150);
        assert_eq!(r.fairness.on.hi_win.n, 300);
        assert_eq!(status(&r, "hi-ping-win-rate"), AdvisoryStatus::Ok);
        // 35 % of 400 → CI excludes 50 % → act; cap rarely binds → "look beyond".
        raw.h2h = vec![h2h_row(true, 1, 400, 140)];
        raw.summary.h2h_on = 400;
        raw.summary.h2h_capped = 20;
        let r = compute(&raw, StatsWindow::D7, now(), now(), 150);
        let a = r
            .advisories
            .iter()
            .find(|a| a.id == "hi-ping-win-rate")
            .unwrap();
        assert_eq!(a.status, AdvisoryStatus::Act);
        assert!(a.note.contains("look beyond"), "{}", a.note);
        // Same, but the cap binds in 30 % → suggest raising it.
        raw.summary.h2h_capped = 120;
        let r = compute(&raw, StatsWindow::D7, now(), now(), 150);
        let a = r
            .advisories
            .iter()
            .find(|a| a.id == "hi-ping-win-rate")
            .unwrap();
        assert!(a.note.contains("raising"), "{}", a.note);
        assert_eq!(status(&r, "cap-binds"), AdvisoryStatus::Watch);
        // 56 % of 200: outside the band but the CI still includes 50 % → watch.
        raw.h2h = vec![h2h_row(true, 3, 200, 112)];
        let r = compute(&raw, StatsWindow::D7, now(), now(), 150);
        let a = r
            .advisories
            .iter()
            .find(|a| a.id == "hi-ping-win-rate")
            .unwrap();
        assert_eq!(a.status, AdvisoryStatus::Watch);
        assert!(a.note.contains("over-correct"), "{}", a.note);
        // Off rounds land on the off side only.
        raw.h2h.push(h2h_row(false, 2, 30, 10));
        let r = compute(&raw, StatsWindow::D7, now(), now(), 150);
        assert_eq!((r.fairness.off.hi_win.n, r.fairness.on.hi_win.n), (30, 200));
        assert_eq!(r.gap_buckets.len(), 8);
    }

    #[test]
    fn the_hold_block_ai_and_freshness_rules() {
        let mut raw = RawStats::default();
        raw.summary.h2h_on = 1000;
        raw.summary.h2h_applied = 300;
        raw.summary.h2h_delay_p50 = Some(120.0);
        raw.summary.newest = Some(now() - chrono::Duration::hours(30));
        raw.summary.rows = 1000;
        let mut row = h2h_row(true, 2, 300, 150);
        // hi blocks 100 of 400 (25 %), lo blocks 200 of 400 (50 %).
        (row.hi_blocks, row.hi_hit_on, row.lo_blocks, row.lo_hit_on) = (100, 300, 200, 200);
        raw.h2h = vec![row];
        raw.ai = vec![
            AiRow {
                follows: true,
                bucket: 0,
                n: 300,
                human_wins: 210,
            },
            AiRow {
                follows: false,
                bucket: 0,
                n: 300,
                human_wins: 150,
            },
        ];
        let r = compute(&raw, StatsWindow::D7, now(), now(), 150);
        assert_eq!(status(&r, "median-hold"), AdvisoryStatus::Watch);
        assert_eq!(status(&r, "block-gap"), AdvisoryStatus::Watch);
        assert_eq!(status(&r, "ai-difficulty"), AdvisoryStatus::Watch);
        assert_eq!(status(&r, "freshness"), AdvisoryStatus::Watch);
        assert_eq!(status(&r, "cap-binds"), AdvisoryStatus::Ok);
        assert_eq!(r.fairness.on.blocks.hi_rate, Some(0.25));
        assert_eq!(r.ai.buckets[0].follows.n, 300);
        // And healthy numbers say ok.
        raw.summary.h2h_delay_p50 = Some(60.0);
        raw.summary.newest = Some(now() - chrono::Duration::hours(1));
        raw.ai[0].human_wins = 155;
        raw.h2h[0].hi_blocks = 190;
        raw.h2h[0].hi_hit_on = 210;
        let r = compute(&raw, StatsWindow::D7, now(), now(), 150);
        for id in ["median-hold", "block-gap", "ai-difficulty", "freshness"] {
            assert_eq!(status(&r, id), AdvisoryStatus::Ok, "{id}");
        }
        let json = serde_json::to_value(&r).unwrap();
        assert_eq!(json["advisories"][0]["status"], "ok");
        assert_eq!(json["window"], "7d");
        assert!(json["thresholds"]["minRoundsForVerdict"].is_number());
    }

    /// The website's test fixture (`web/lib/arena-fairplay-stats.fixture.json`
    /// in newblades-project): a real answer, so a renamed field fails there.
    /// Regenerate: `cargo test -p server dump_web_fixture -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn dump_web_fixture() {
        let mut raw = RawStats::default();
        raw.summary = SummaryRow {
            rows: 1240,
            newest: Some(now() - chrono::Duration::minutes(12)),
            h2h: 640,
            ai: 600,
            h2h_on: 520,
            h2h_applied: 470,
            h2h_capped: 61,
            ai_follows: 560,
            ai_applied: 548,
            ai_capped: 40,
            h2h_delay_p50: Some(64.0),
            h2h_delay_p90: Some(141.0),
            h2h_delay_max: Some(150),
            ai_lag_p50: Some(72.0),
            ai_lag_p90: Some(150.0),
            ai_lag_max: Some(150),
            gap_p50: Some(58.0),
            gap_p90: Some(170.0),
        };
        raw.ping = PingRow {
            n: 1880,
            p50: Some(68.0),
            p90: Some(190.0),
        };
        let mut r = h2h_row(true, 2, 180, 86);
        (r.hi_blocks, r.hi_hit_on, r.lo_blocks, r.lo_hit_on) = (310, 420, 330, 400);
        raw.h2h = vec![
            h2h_row(true, 0, 120, 61),
            h2h_row(true, 1, 160, 77),
            r,
            h2h_row(true, 3, 60, 25),
            h2h_row(false, 1, 70, 29),
            h2h_row(false, 2, 30, 11),
        ];
        raw.ai = vec![
            AiRow {
                follows: true,
                bucket: 0,
                n: 220,
                human_wins: 120,
            },
            AiRow {
                follows: true,
                bucket: 1,
                n: 250,
                human_wins: 131,
            },
            AiRow {
                follows: true,
                bucket: 2,
                n: 90,
                human_wins: 41,
            },
            AiRow {
                follows: false,
                bucket: 1,
                n: 40,
                human_wins: 22,
            },
        ];
        let resp = compute(
            &raw,
            StatsWindow::D7,
            now() - chrono::Duration::days(7),
            now(),
            150,
        );
        println!("{}", serde_json::to_string_pretty(&resp).unwrap());
    }

    // -- Against Postgres ----------------------------------------------------

    async fn fixture() -> Option<AsyncPgConnection> {
        let url = std::env::var("TEST_DATABASE_URL").ok()?;
        let mut conn = AsyncPgConnection::establish(&url)
            .await
            .expect("TEST_DATABASE_URL is set but unreachable");
        conn.begin_test_transaction().await.unwrap();
        let schema = format!("t{}", uuid::Uuid::new_v4().simple());
        conn.batch_execute(&format!(
            "CREATE SCHEMA {schema}; SET LOCAL search_path TO {schema};"
        ))
        .await
        .unwrap();
        conn.batch_execute(include_str!(
            "../../../migrations/2026-12-20-090000-0000_arena_fairplay_rounds/up.sql"
        ))
        .await
        .unwrap();
        Some(conn)
    }

    #[tokio::test]
    async fn rows_round_trip_and_aggregate_in_sql() {
        let Some(mut c) = fixture().await else {
            eprintln!("SKIP: TEST_DATABASE_URL unset — fairplay stats DB test NOT verified");
            return;
        };
        // 3 h2h rounds, fairplay on, gap 130 (bucket 80–149): hi (slot 1) wins 2.
        for (round, winner) in [(1i16, 1usize), (2, 0), (3, 1)] {
            let row = build_row(
                "s1",
                round,
                &h2h([20, 150], [130, 0], true),
                Some(winner),
                false,
                [[2, 1], [1, 3]],
            )
            .unwrap();
            insert(&mut c, &row).await.unwrap();
        }
        // A duplicate is ignored.
        let dup = build_row(
            "s1",
            1,
            &h2h([20, 150], [130, 0], true),
            Some(0),
            false,
            [[0; 2]; 2],
        )
        .unwrap();
        insert(&mut c, &dup).await.unwrap();
        // A conceded round is not in the KPI; an off round is on the off side.
        let conc = build_row(
            "s1",
            4,
            &h2h([20, 150], [130, 0], true),
            Some(0),
            true,
            [[0; 2]; 2],
        )
        .unwrap();
        insert(&mut c, &conc).await.unwrap();
        let off = build_row(
            "s2",
            1,
            &h2h([200, 20], [0, 0], false),
            Some(1),
            false,
            [[0; 2]; 2],
        )
        .unwrap();
        insert(&mut c, &off).await.unwrap();
        // AI rounds: one follows (human wins), one legacy (bot wins), one old.
        let ai = RoundStart {
            kind: RoundKind::Ai,
            fairplay_on: true,
            ai_fairplay_on: true,
            cap: ms(150),
            rtts: vec![ms(70), ms(0)],
            humans: 1,
            delays: vec![ms(0); 2],
            ai_lag: Some(ms(70)),
        };
        insert(
            &mut c,
            &build_row("s3", 1, &ai, Some(0), false, [[0; 2]; 2]).unwrap(),
        )
        .await
        .unwrap();
        let legacy = RoundStart {
            ai_fairplay_on: false,
            ai_lag: None,
            ..ai.clone()
        };
        insert(
            &mut c,
            &build_row("s4", 1, &legacy, Some(1), false, [[0; 2]; 2]).unwrap(),
        )
        .await
        .unwrap();
        c.batch_execute(
            "INSERT INTO arena_fairplay_rounds (game_session_id, round, ended_at, kind, fairplay_on, \
             ai_fairplay_on, cap_ms, rtt_a_ms, human_a, human_b, winner_slot) \
             VALUES ('old', 1, now() - interval '40 days', 'ai', true, true, 150, 70, true, false, 0)",
        )
        .await
        .unwrap();

        let since = Utc::now() - chrono::Duration::days(7);
        let raw = load_raw(&mut c, since).await.unwrap();
        assert_eq!(raw.summary.rows, 7, "the 40-day-old row is outside 7d");
        assert_eq!((raw.summary.h2h, raw.summary.ai), (5, 2));
        assert_eq!((raw.summary.h2h_on, raw.summary.h2h_applied), (4, 4));
        assert_eq!(raw.summary.h2h_delay_p50, Some(130.0));
        assert_eq!(raw.summary.ai_lag_max, Some(70));
        assert_eq!(raw.summary.gap_p50, Some(130.0));
        // Human RTT samples: 5 h2h rounds × 2 + 2 AI rounds × 1.
        assert_eq!(raw.ping.n, 12);
        let on = raw.h2h.iter().find(|r| r.fairplay_on).unwrap();
        assert_eq!((on.bucket, on.n, on.hi_wins), (2, 3, 2));
        // hi = slot 1: blocks_b 3×3, hit by slot 0's 2×3; lo blocks 1×3, hit 1×3.
        assert_eq!(
            (on.hi_blocks, on.hi_hit_on, on.lo_blocks, on.lo_hit_on),
            (9, 6, 3, 3)
        );
        let off = raw.h2h.iter().find(|r| !r.fairplay_on).unwrap();
        assert_eq!(
            (off.bucket, off.n, off.hi_wins),
            (3, 1, 0),
            "slot 0 is hi (200 ms) and lost"
        );
        let f = raw.ai.iter().find(|r| r.follows).unwrap();
        assert_eq!((f.bucket, f.n, f.human_wins), (1, 1, 1));
        let l = raw.ai.iter().find(|r| !r.follows).unwrap();
        assert_eq!((l.n, l.human_wins), (1, 0));

        let all = load_raw(&mut c, DateTime::<Utc>::UNIX_EPOCH).await.unwrap();
        assert_eq!(all.summary.rows, 8);
        let resp = compute(&raw, StatsWindow::D7, since, Utc::now(), 150);
        assert_eq!(resp.fairness.on.hi_win.n, 3);
        assert_eq!(status(&resp, "freshness"), AdvisoryStatus::Ok);
        assert_eq!(
            status(&resp, "hi-ping-win-rate"),
            AdvisoryStatus::NotEnoughData
        );
    }

    #[tokio::test]
    async fn an_empty_table_answers_with_nothing_to_judge() {
        let Some(mut c) = fixture().await else {
            eprintln!("SKIP: TEST_DATABASE_URL unset — fairplay stats DB test NOT verified");
            return;
        };
        let raw = load_raw(&mut c, DateTime::<Utc>::UNIX_EPOCH).await.unwrap();
        assert_eq!(raw.summary.rows, 0);
        assert!(raw.summary.newest.is_none() && raw.h2h.is_empty() && raw.ai.is_empty());
        let r = compute(
            &raw,
            StatsWindow::All,
            DateTime::<Utc>::UNIX_EPOCH,
            Utc::now(),
            150,
        );
        assert!(
            r.advisories
                .iter()
                .all(|a| a.status == AdvisoryStatus::NotEnoughData)
        );
    }

    /// A failed write (here: the table is missing) is an error the writer logs —
    /// never a panic. The engine never sees it: `record` only queues.
    #[tokio::test]
    async fn a_failed_insert_is_only_an_error() {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
            eprintln!("SKIP: TEST_DATABASE_URL unset — fairplay stats DB test NOT verified");
            return;
        };
        let mut c = AsyncPgConnection::establish(&url).await.unwrap();
        c.begin_test_transaction().await.unwrap();
        let schema = format!("t{}", uuid::Uuid::new_v4().simple());
        c.batch_execute(&format!(
            "CREATE SCHEMA {schema}; SET LOCAL search_path TO {schema};"
        ))
        .await
        .unwrap();
        let row = build_row(
            "m",
            1,
            &h2h([20, 30], [10, 0], true),
            Some(0),
            false,
            [[0; 2]; 2],
        )
        .unwrap();
        assert!(insert(&mut c, &row).await.is_err());
    }
}
