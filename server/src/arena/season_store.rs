//! Seasons as DATA, so a season can be opened and closed without a rebuild.
//!
//! `arena_season::SEASONS` is a compile-time `[SeasonConfig; 1]`. Opening a
//! season therefore meant editing Rust, rebuilding the image and redeploying —
//! which is exactly why the 2026-09-01 attempt never landed: nothing could
//! actually run it, and zero characters ever carried that season's id.
//!
//! This module keeps seasons in `arena_seasons` and converts a row into the
//! same `SeasonConfig` the existing rollover already understands, so the proven
//! `roll_character_into` path is reused rather than reimplemented.
//!
//! Ending a season is three things in one order, and the order matters:
//!
//! 1. **Freeze the ladder** into `arena_season_standings`. The live standings
//!    live on the character (`pvpTrophies`) and step 3 zeroes them, so a
//!    snapshot taken afterwards would record all zeros. This is also what makes
//!    "keep all the data" true: matches were already durable in
//!    `arena_match_results`, but the final placings existed nowhere.
//! 2. **Record awards** from that frozen ladder, ungranted.
//! 3. **Roll characters** into the next season (zeroing counters).
//!
//! The close handler performs all three steps in one transaction. Any failure
//! rolls back the standings, awards, season status, and character resets
//! together, leaving the active season safe to retry.

use std::collections::HashMap;

use diesel::prelude::*;
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::arena_season::{ScoringVariant, SeasonConfig, TrophyResetRule};

/// A row of `arena_seasons`.
#[derive(Debug, Clone, Queryable, QueryableByName, Selectable, Serialize)]
#[diesel(table_name = crate::schema::arena_seasons)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct SeasonRow {
    pub id: Uuid,
    pub number: i32,
    pub name: String,
    pub starts_at: i64,
    pub ends_at: i64,
    pub status: String,
    pub scoring: String,
    pub reset_rule: String,
    pub created_at: i64,
    pub ended_at: Option<i64>,
}

#[derive(Insertable)]
#[diesel(table_name = crate::schema::arena_seasons)]
pub struct NewSeason {
    pub id: Uuid,
    pub number: i32,
    pub name: String,
    pub starts_at: i64,
    pub ends_at: i64,
    pub status: String,
    pub scoring: String,
    pub reset_rule: String,
}

impl SeasonRow {
    /// The `SeasonConfig` the existing rollover takes.
    ///
    /// Unknown `scoring` / `reset_rule` strings fall back to the shipped
    /// behaviour rather than erroring: a season row written by a future build
    /// must not make an older binary refuse to close it, which would strand a
    /// live ladder with no way out.
    pub fn config(&self) -> SeasonConfig {
        SeasonConfig {
            id: self.id,
            number: self.number.max(0) as u32,
            start_unix: self.starts_at,
            end_unix: self.ends_at,
            scoring: match self.scoring.as_str() {
                "shipped" => ScoringVariant::Shipped,
                _ => ScoringVariant::Shipped,
            },
            reset: match self.reset_rule.as_str() {
                "hard_reset" => TrophyResetRule::HardReset,
                _ => TrophyResetRule::HardReset,
            },
        }
    }
}

/// One row of the frozen ladder, including the last audit row's sticky Arena
/// high-water. The three high-water fields are used to record the participation
/// reward but are not columns in `arena_season_standings`; [`StandingInsertRow`]
/// is the deliberately narrower database shape.
#[derive(Debug, Clone, Serialize)]
pub struct StandingRow {
    pub season_id: Uuid,
    pub character_id: Uuid,
    /// The alt this placing belongs to. A user's alts share `character_id` (one
    /// live row per user), so the alt is what tells two placings apart.
    pub source_alt_uuid: Option<Uuid>,
    pub rank: i32,
    pub trophies: i64,
    pub matches: i32,
    pub wins: i32,
    pub guild_id: Option<String>,
    pub high_water: i64,
    pub arena: i32,
    pub arena_level: i32,
}

/// Database projection of [`StandingRow`]. Keeping the season-reward inputs in
/// memory avoids an `ALTER TABLE` on the production standings table.
#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = crate::schema::arena_season_standings)]
pub struct StandingInsertRow {
    pub season_id: Uuid,
    pub character_id: Uuid,
    pub source_alt_uuid: Option<Uuid>,
    pub rank: i32,
    pub trophies: i64,
    pub matches: i32,
    pub wins: i32,
    pub guild_id: Option<String>,
}

impl From<&StandingRow> for StandingInsertRow {
    fn from(row: &StandingRow) -> Self {
        Self {
            season_id: row.season_id,
            character_id: row.character_id,
            source_alt_uuid: row.source_alt_uuid,
            rank: row.rank,
            trophies: row.trophies,
            matches: row.matches,
            wins: row.wins,
            guild_id: row.guild_id.clone(),
        }
    }
}

#[derive(Debug, Clone, Insertable, Serialize)]
#[diesel(table_name = crate::schema::arena_season_guild_standings)]
pub struct GuildStandingRow {
    pub season_id: Uuid,
    pub guild_id: String,
    pub rank: i32,
    pub trophies: i64,
    pub members: i32,
}

#[derive(Debug, Clone, Insertable, Serialize)]
#[diesel(table_name = crate::schema::arena_season_awards)]
pub struct AwardRow {
    pub id: Uuid,
    pub season_id: Uuid,
    pub character_id: Uuid,
    /// The alt that earned it; only that alt can claim it (owner decision
    /// 2026-10-10, tracker #348).
    pub source_alt_uuid: Option<Uuid>,
    pub kind: String,
    pub rank: i32,
    pub tier: String,
    pub payload: Value,
}

/// Ungranted award fields consumed by the bounded admin grant endpoint.
#[derive(Debug, Clone, Queryable, Selectable, QueryableByName)]
#[diesel(table_name = crate::schema::arena_season_awards)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct AwardGrantCandidate {
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    pub id: Uuid,
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    pub character_id: Uuid,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
    pub source_alt_uuid: Option<Uuid>,
    #[diesel(sql_type = diesel::sql_types::Text)]
    pub kind: String,
    #[diesel(sql_type = diesel::sql_types::Text)]
    pub tier: String,
    #[diesel(sql_type = diesel::sql_types::Jsonb)]
    pub payload: Value,
}

/// Full award state used by the game-facing, one-shot season gift. The unique
/// `(season_id, character_id, kind)` index makes this at most three rows.
#[derive(Debug, Clone, Queryable, Selectable)]
#[diesel(table_name = crate::schema::arena_season_awards)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct AwardClaimRow {
    pub id: Uuid,
    pub source_alt_uuid: Option<Uuid>,
    pub kind: String,
    pub tier: String,
    pub payload: Value,
    pub granted_at: Option<i64>,
}

/// Which bracket a placing falls in.
///
/// Captured per-character season gifts establish three player brackets: gold
/// through rank 10, silver through 50, and bronze through 100. There is no
/// separate champion or top-three prize.
///
/// `None` beyond 100: the ladder the client shows is a top-100, so a placing
/// outside it is not a placing anyone saw.
pub fn rank_tier(rank: i32) -> Option<&'static str> {
    match rank {
        1..=10 => Some("top10"),
        11..=50 => Some("top50"),
        51..=100 => Some("top100"),
        _ => None,
    }
}

/// Later retail seasons deliberately paid every member of every top-100 guild
/// the same guild reward. Do not reuse the player ladder's 1/3/10/50 brackets:
/// that was the server's old, unsupported assumption.
pub fn guild_rank_tier(rank: i32) -> Option<&'static str> {
    (1..=100).contains(&rank).then_some("top100")
}

/// The reward payload recorded for a tier. Granting resolves it through the
/// capture-derived table in `season_rewards`; nothing here grants by itself.
pub fn award_payload(kind: &str, tier: &str, rank: i32) -> Value {
    json!({
        "kind": kind,
        "tier": tier,
        "rank": rank,
        // Nothing is handed out until a grant step runs, so an award being
        // recorded can never silently duplicate items.
        "granted": false,
        "source": "arena-season-end",
    })
}

/// Does an award (or standing) recorded for `award_alt` belong to the alt that
/// currently occupies the live row?
///
/// A user's alts share one `characters.id`, so the id alone cannot say whose a
/// season reward is — that is how spacemunk's claim screen paid out a placing
/// recorded while another alt was live (#348). NULL on the award means it was
/// recorded before alts were tracked: it stays claimable by whoever is live, as
/// every award was before.
pub fn award_belongs_to_alt(award_alt: Option<Uuid>, live_alt: Option<Uuid>) -> bool {
    award_alt.is_none() || award_alt == live_alt
}

/// The same rule as [`award_belongs_to_alt`], as SQL over an award row `a`.
pub const AWARD_BELONGS_TO_LIVE_ALT_SQL: &str = "(a.source_alt_uuid IS NULL \
     OR a.source_alt_uuid IS NOT DISTINCT FROM \
        (SELECT live.source_alt_uuid FROM characters live WHERE live.id = a.character_id))";

/// The season ladder, one row per ALT (owner decision 2026-10-10).
///
/// Partitioned by `(character_id, alt)`: a user's alts share the character id,
/// so partitioning by the id alone summed every alt's matches into one placing —
/// NBS-1's rank 2 was three alts' 4018 cups added together. A match recorded
/// before alts were tracked (`source_alt_uuid` NULL) counts for the alt live now,
/// which is what this query did for every match before.
///
/// The guild is the one the alt itself is in: the live alt's membership row, or,
/// for an alt switched out, the membership parked in its newest version — and
/// only while that guild still exists.
///
/// An operator test alt (`crate::testchar`) has no standing: it is not
/// placed, not awarded, and adds nothing to its guild's season score or to
/// `guilds.trophies` (`guild::recompute_guild_trophies` reads this). Neither has
/// an AI copy (`arena_ai_copy_users`, tracker #677): it is an opponent, not a
/// player, so it is never placed, awarded or counted toward a guild.
pub(crate) const FREEZE_STANDINGS_SQL: &str = "\
    WITH season_results AS ( \
         SELECT r.character_id, r.recorded_at, r.id, r.trophy_delta, r.win, \
                COALESCE(r.source_alt_uuid, c.source_alt_uuid) AS alt \
         FROM arena_match_results r \
         JOIN characters c ON c.id = r.character_id \
         WHERE r.recorded_at >= to_timestamp($1) \
           AND r.recorded_at < to_timestamp($2) \
           AND NOT EXISTS (SELECT 1 FROM dev_alt_lock_accounts dl \
                            WHERE dl.child_character_id IN (r.character_id, r.opponent_character_id)) \
     ), season_deltas AS ( \
         SELECT character_id, alt, recorded_at, id, \
                (SUM(trophy_delta) OVER ( \
                    PARTITION BY character_id, alt ORDER BY recorded_at, id \
                    ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW \
                ))::bigint AS raw_score, \
                COUNT(*) OVER (PARTITION BY character_id, alt) AS matches, \
                COUNT(*) FILTER (WHERE win) OVER (PARTITION BY character_id, alt) AS wins, \
                ROW_NUMBER() OVER ( \
                    PARTITION BY character_id, alt ORDER BY recorded_at DESC, id DESC \
                ) AS latest \
         FROM season_results \
     ), season_scores AS ( \
         SELECT character_id, alt, recorded_at, id, matches, wins, latest, \
                raw_score - LEAST( \
                    0, \
                    MIN(raw_score) OVER ( \
                        PARTITION BY character_id, alt ORDER BY recorded_at, id \
                        ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW \
                    ) \
                ) AS trophies \
         FROM season_deltas \
     ), season_matches AS ( \
         SELECT character_id, alt, trophies, matches, wins, latest, \
                MAX(trophies) OVER (PARTITION BY character_id, alt) AS high_water \
         FROM season_scores \
     ) \
     SELECT c.id AS character_id, m.alt AS source_alt_uuid, m.trophies, m.matches, m.wins, \
            m.high_water, \
            CASE WHEN m.alt IS NOT DISTINCT FROM c.source_alt_uuid THEN gm.guild_id \
                 ELSE pg.id END AS guild_id \
     FROM season_matches m \
     JOIN characters c ON c.id = m.character_id \
     LEFT JOIN guild_members gm ON gm.character_id = c.id \
     LEFT JOIN LATERAL ( \
         SELECT (SELECT s.guild_id FROM guild_alt_seats s WHERE s.user_id = v.user_id AND s.alt_key = v.source_alt_uuid) AS guild_id \
         FROM character_versions v \
         WHERE v.character_id = m.character_id AND v.source_alt_uuid = m.alt \
         ORDER BY v.saved_at DESC \
         LIMIT 1 \
     ) parked ON true \
     LEFT JOIN guilds pg ON pg.id = parked.guild_id \
     WHERE m.latest = 1 \
       AND NOT EXISTS (SELECT 1 FROM test_characters tc WHERE tc.alt_uuid = m.alt) \
       AND NOT EXISTS (SELECT 1 FROM dev_alt_lock_accounts dl WHERE dl.child_character_id = c.id) \
       AND NOT EXISTS (SELECT 1 FROM arena_ai_copy_users ai WHERE ai.user_id = c.user_id) \
     ORDER BY m.trophies DESC, m.matches DESC, c.id, m.alt";

/// Live standings for every character that scored, best first.
///
/// Replays the in-window trophy deltas from zero (including the zero floor), and
/// reads the match count from `arena_match_results`, which is already durable per
/// match. Current character JSON and imported `trophies_after` baselines are
/// deliberately not season boundaries.
pub async fn freeze_standings(
    conn: &mut AsyncPgConnection,
    season: &SeasonRow,
) -> QueryResult<Vec<StandingRow>> {
    #[derive(QueryableByName)]
    struct Row {
        #[diesel(sql_type = diesel::sql_types::Uuid)]
        character_id: Uuid,
        #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
        source_alt_uuid: Option<Uuid>,
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        trophies: i64,
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        matches: i64,
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        wins: i64,
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        high_water: i64,
        #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
        guild_id: Option<String>,
    }

    // `arena_match_results` is the season boundary: current character JSON may
    // already belong to the next season when a delayed/retried close runs, and
    // lifetime aggregation made every old match appear in every new season.
    //
    // Replay deltas from the season's required zero baseline. `trophies_after`
    // cannot be trusted here because a character imported after season start used
    // to carry retail cups into its first result; counting only local wins beside
    // that inherited total produced impossible standings (including cups with zero
    // wins). The running-prefix minimum implements the per-result `max(0)` clamp:
    // final = raw_sum - min(0, lowest_prefix_sum).
    let cutoff = season.ends_at.min(super::arena_season::now_unix());
    let rows: Vec<Row> = diesel::sql_query(FREEZE_STANDINGS_SQL)
        .bind::<diesel::sql_types::BigInt, _>(season.starts_at)
        .bind::<diesel::sql_types::BigInt, _>(cutoff)
        .get_results(conn)
        .await?;

    Ok(rows
        .into_iter()
        .enumerate()
        .map(|(i, r)| {
            let tier = super::arena_ladder::tier_for_trophies(r.high_water);
            StandingRow {
                season_id: season.id,
                character_id: r.character_id,
                source_alt_uuid: r.source_alt_uuid,
                rank: (i as i32) + 1,
                trophies: r.trophies,
                matches: r.matches as i32,
                wins: r.wins as i32,
                guild_id: r.guild_id,
                high_water: r.high_water,
                arena: tier.arena as i32,
                arena_level: tier.level as i32,
            }
        })
        .collect())
}

/// Guild ladder for the season, derived from the character standings just
/// frozen rather than from `guilds.trophies` — the guild row is a running
/// total that the rollover does not reset, so using it would carry last
/// season's score into this one's result.
/// A guild member's share of their own trophies, by their rank INSIDE the guild.
///
/// Retail does not sum a guild's members flat — it weights them by standing, so a
/// guild is carried by its strongest four and a tail of low-trophy members adds
/// almost nothing. Guilds cap at 20 players (`UI.Help.Guilds.Description`), which is
/// exactly the five brackets below.
///
/// **Measured**, not assumed. Pairing captured `guilds/leaderboard` scores against
/// the arena leaderboard snapshot taken at the same moment (`arena_leaderboard_
/// snapshots`, which carries each ranked player's `cups` and `guild_name`), over the
/// 12 observations where at most 3 of a guild's members sat below the top-100 board:
///
/// | | exact | within 2% |
/// | --- | --- | --- |
/// | this table | 1 | **10 / 12** |
/// | flat sum | 0 | **0 / 12** |
///
/// Shadowblades with 18 of 20 members on the board reported **2833** against 2833.2
/// from this table, and 12,507 from a flat sum. The residuals on the rest are tens of
/// trophies against totals of 3–5k, and they track how many members were missing from
/// the board — which is what an undercount of the 10% tail looks like.
const GUILD_MEMBER_WEIGHT_PCT: [i64; 20] = [
    30, 30, 30, 30, // ranks 1-4
    25, 25, 25, 25, // ranks 5-8
    20, 20, 20, 20, // 9-12
    15, 15, 15, 15, // 13-16
    10, 10, 10, 10, // 17-20
];

/// One member's part of a guild score ([`guild_weighted_shares`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct GuildShare {
    /// Where this member was in the input slice.
    pub index: usize,
    /// The member's own score (season trophies, or h2h rating).
    pub score: i64,
    /// Standing inside the guild, 1-based, best first.
    pub rank_in_guild: usize,
    /// The member's weight in percent: 30/25/20/15/10, or 0 past the 20th.
    pub weight_pct: i64,
    /// `score * weight_pct`, i.e. the contribution in HUNDREDTHS of a point —
    /// exact, so the parts add up to the guild score with no float drift.
    pub contribution_centi: i64,
}

/// Each member's share of the guild score, best member first. THE guild rule:
/// [`guild_weighted_score`] is the rounded sum of these, so a per-member breakdown
/// (the website's guild member list) cannot disagree with the score it explains.
///
/// Sorted highest score first; equal scores keep their input order (their shares
/// are equal anyway). Members past the 20th get weight 0.
pub fn guild_weighted_shares(member_scores: &[i64]) -> Vec<GuildShare> {
    let mut order: Vec<usize> = (0..member_scores.len()).collect();
    // Highest first: the weight is for the member's standing in the guild.
    order.sort_by(|a, b| member_scores[*b].cmp(&member_scores[*a]));
    order
        .into_iter()
        .enumerate()
        .map(|(pos, index)| {
            let score = member_scores[index];
            let weight_pct = GUILD_MEMBER_WEIGHT_PCT.get(pos).copied().unwrap_or(0);
            GuildShare {
                index,
                score,
                rank_in_guild: pos + 1,
                weight_pct,
                contribution_centi: score * weight_pct,
            }
        })
        .collect()
}

/// The guild score from its members' shares: their sum, rounded to a whole point
/// (half away from zero).
pub fn guild_score_from_shares(shares: &[GuildShare]) -> i64 {
    let centi: i64 = shares.iter().map(|s| s.contribution_centi).sum();
    if centi >= 0 {
        (centi + 50) / 100
    } else {
        -((-centi + 50) / 100)
    }
}

/// A guild's score from its members' individual scores: sorted best first, each
/// weighted by its standing INSIDE the guild ([`GUILD_MEMBER_WEIGHT_PCT`]); members
/// past the 20th add nothing. The one implementation of the guild rule — the season
/// ladder uses it on trophies, and the website's human-vs-human guild board
/// (`arena::top100_boards::get_arena_h2h_guilds`) uses it on h2h ratings, so the two
/// cannot drift. Built on [`guild_weighted_shares`], which the website's per-member
/// breakdown (`arena::top100_boards::get_arena_guild_members`) serves.
pub fn guild_weighted_score(member_scores: Vec<i64>) -> i64 {
    guild_score_from_shares(&guild_weighted_shares(&member_scores))
}

pub fn guild_standings_from(season_id: Uuid, standings: &[StandingRow]) -> Vec<GuildStandingRow> {
    // Collect each guild's member trophies, then weight them by rank WITHIN the guild.
    let mut members: HashMap<&str, Vec<i64>> = HashMap::new();
    for s in standings {
        if let Some(g) = s.guild_id.as_deref() {
            members.entry(g).or_default().push(s.trophies);
        }
    }
    let mut rows: Vec<GuildStandingRow> = members
        .into_iter()
        .map(|(g, trophies)| {
            let count = trophies.len() as i32;
            GuildStandingRow {
                season_id,
                guild_id: g.to_string(),
                rank: 0,
                trophies: guild_weighted_score(trophies),
                members: count,
            }
        })
        .collect();
    // Ties broken by guild id so two runs of the same data produce the same
    // ladder; an unstable sort here would make awards non-reproducible.
    rows.sort_by(|a, b| {
        b.trophies
            .cmp(&a.trophies)
            .then_with(|| a.guild_id.cmp(&b.guild_id))
    });
    for (i, r) in rows.iter_mut().enumerate() {
        r.rank = (i as i32) + 1;
    }
    rows
}

/// One placing on the season's human-vs-human Elo board — what decides the
/// `rank` (top10/top50/top100) awards. Built from the same rows the website's
/// `arena-ranking/h2h-top` serves ([`super::ranking::h2h_board`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct H2hPlacing {
    pub character_id: Uuid,
    /// The board's alt key: the alt's uuid, or the character id for a character
    /// that has never had an alt id ([`super::ranking::H2H_REPLAY_ROWS_CTE`]).
    pub alt_key: Uuid,
    pub rank: i32,
    pub rating: i32,
    pub matches: i32,
}

impl H2hPlacing {
    /// The award's `source_alt_uuid`. A character without an alt id is keyed by
    /// its own id on the board, but awards (and the claim check,
    /// [`award_belongs_to_alt`]) carry NULL for it, exactly as the cups standings
    /// do — `Some(character_id)` would never match the live row's NULL alt and
    /// the player could not claim the reward.
    pub fn source_alt_uuid(&self) -> Option<Uuid> {
        (self.alt_key != self.character_id).then_some(self.alt_key)
    }
}

impl From<&super::ranking::H2hBoardEntry> for H2hPlacing {
    fn from(e: &super::ranking::H2hBoardEntry) -> Self {
        Self {
            character_id: e.character_id,
            alt_key: e.alt_key,
            rank: e.rank as i32,
            rating: e.rating,
            matches: e.matches,
        }
    }
}

/// The season's h2h Elo board, top 100, exactly as the website lists it.
///
/// Board 23 (HauDrauf, 2027-01-01): the season's top 10 / 50 / 100 rewards are
/// paid by the Elo rating, as the owner announced at the start. So this, not the
/// cups ladder, decides `rank` awards. Same SQL, same config value, same order as
/// `arena-ranking/h2h-top`:
/// - only players with at least `h2h_rating.min_games_listed` h2h matches this
///   season are listed (default 3); fewer = not on the board = no rank award;
/// - humans only: AI copies, operator test alts and device-locked children are
///   never listed;
/// - ties: rating, then MORE h2h matches, then whoever reached it first (earlier
///   last match), then ids — every place is distinct, so exactly ten players get
///   top10, forty top50 and fifty top100.
pub async fn h2h_placings(
    conn: &mut AsyncPgConnection,
    season_id: Uuid,
    min_games: i32,
) -> QueryResult<Vec<H2hPlacing>> {
    Ok(super::ranking::h2h_board(conn, Some(season_id), min_games, 100)
        .await?
        .iter()
        .map(Into::into)
        .collect())
}

/// Awards implied by a frozen ladder. Pure: it grants nothing and writes
/// nothing, so a dry run can show exactly what a real run would record.
///
/// `arena_reached` and `guild_rank` come from the cups ladder (`standings`);
/// `rank` comes from the h2h Elo board (`h2h`, board 23), with a `top100` floor
/// for every alt on the cups ladder that has no Elo rank award.
pub fn awards_from(
    season_id: Uuid,
    standings: &[StandingRow],
    guilds: &[GuildStandingRow],
    h2h: &[H2hPlacing],
) -> Vec<AwardRow> {
    let mut out = Vec::new();

    for s in standings {
        let tier = format!("arena{}_level{}", s.arena, s.arena_level);
        let mut payload = award_payload("arena_reached", &tier, s.rank);
        payload["arena"] = json!(s.arena);
        payload["arenaLevel"] = json!(s.arena_level);
        payload["highWaterTrophies"] = json!(s.high_water);
        out.push(AwardRow {
            id: Uuid::new_v4(),
            season_id,
            character_id: s.character_id,
            source_alt_uuid: s.source_alt_uuid,
            kind: "arena_reached".into(),
            rank: s.rank,
            tier,
            payload,
        });
    }

    // Personal placing: the season's h2h Elo board (board 23), not the cups ladder.
    let mut ranked: std::collections::HashSet<(Uuid, Option<Uuid>)> =
        std::collections::HashSet::new();
    for p in h2h {
        if let Some(tier) = rank_tier(p.rank) {
            ranked.insert((p.character_id, p.source_alt_uuid()));
            let mut payload = award_payload("rank", tier, p.rank);
            payload["ranking"] = json!("h2h_elo");
            payload["rating"] = json!(p.rating);
            payload["h2hMatches"] = json!(p.matches);
            out.push(AwardRow {
                id: Uuid::new_v4(),
                season_id,
                character_id: p.character_id,
                source_alt_uuid: p.source_alt_uuid(),
                kind: "rank".into(),
                rank: p.rank,
                tier: tier.into(),
                payload,
            });
        }
    }

    // Floor (board 23, HauDrauf): "Manche schauen nur kurz in der Arena vorbei. Um
    // sie zu motivieren sollten sie wenigstens die Belohnungen der Top 100
    // bekommen, wenn sie in der Rangliste im Spiel gelistet sind." Every alt on the
    // in-game (cups) ladder — exactly the frozen `standings`, so AI copies, test
    // alts and device-locked children are already out — that got no Elo rank award
    // (too few h2h matches, or past Elo place 100) gets `top100`. One rank award
    // per alt: an Elo award is never topped up or doubled. `rank` is the cups place.
    for st in standings {
        if !ranked.insert((st.character_id, st.source_alt_uuid)) {
            continue;
        }
        let mut payload = award_payload("rank", "top100", st.rank);
        payload["ranking"] = json!("ladder_floor");
        out.push(AwardRow {
            id: Uuid::new_v4(),
            season_id,
            character_id: st.character_id,
            source_alt_uuid: st.source_alt_uuid,
            kind: "rank".into(),
            rank: st.rank,
            tier: "top100".into(),
            payload,
        });
    }

    // Guild awards go to the MEMBERS, because a guild cannot hold an item.
    let guild_rank: HashMap<&str, i32> = guilds
        .iter()
        .map(|g| (g.guild_id.as_str(), g.rank))
        .collect();
    for s in standings {
        let Some(g) = s.guild_id.as_deref() else {
            continue;
        };
        let Some(&rank) = guild_rank.get(g) else {
            continue;
        };
        if let Some(tier) = guild_rank_tier(rank) {
            out.push(AwardRow {
                id: Uuid::new_v4(),
                season_id,
                character_id: s.character_id,
                source_alt_uuid: s.source_alt_uuid,
                kind: "guild_rank".into(),
                rank,
                tier: tier.into(),
                payload: award_payload("guild_rank", tier, rank),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn standing(id: Uuid, rank: i32, trophies: i64, guild: Option<&str>) -> StandingRow {
        StandingRow {
            season_id: Uuid::nil(),
            character_id: id,
            source_alt_uuid: None,
            rank,
            trophies,
            matches: 0,
            wins: 0,
            guild_id: guild.map(|g| g.to_string()),
            high_water: trophies,
            arena: 1,
            arena_level: 1,
        }
    }

    fn placing(id: Uuid, alt: Uuid, rank: i32, rating: i32) -> H2hPlacing {
        H2hPlacing {
            character_id: id,
            alt_key: alt,
            rank,
            rating,
            matches: 5,
        }
    }

    /// Owner decision 2026-10-10: a season reward belongs to the alt that
    /// earned it. Legacy (unstamped) awards stay claimable by whoever is live.
    #[test]
    fn an_award_belongs_only_to_the_alt_that_earned_it() {
        let (a, b) = (Uuid::from_u128(0xa), Uuid::from_u128(0xb));
        assert!(award_belongs_to_alt(Some(a), Some(a)));
        assert!(
            !award_belongs_to_alt(Some(a), Some(b)),
            "another alt must not claim it"
        );
        assert!(
            !award_belongs_to_alt(Some(a), None),
            "nor a row that lost its alt id"
        );
        assert!(
            award_belongs_to_alt(None, Some(b)),
            "a legacy award stays claimable"
        );
        assert!(award_belongs_to_alt(None, None));
    }

    /// Two alts of one user share the character id; each placing carries its
    /// own alt onto every award it implies, guild awards included.
    #[test]
    fn awards_carry_the_alt_of_their_standing() {
        let cid = Uuid::from_u128(7);
        let (a, b) = (Uuid::from_u128(0xa), Uuid::from_u128(0xb));
        let mut first = standing(cid, 1, 900, Some("g1"));
        first.source_alt_uuid = Some(a);
        let mut second = standing(cid, 2, 500, Some("g2"));
        second.source_alt_uuid = Some(b);
        let standings = vec![first, second];
        let guilds = guild_standings_from(Uuid::nil(), &standings);
        let h2h = vec![placing(cid, a, 1, 1100), placing(cid, b, 2, 1050)];
        let awards = awards_from(Uuid::nil(), &standings, &guilds, &h2h);
        for alt in [a, b] {
            let kinds: Vec<&str> = awards
                .iter()
                .filter(|w| w.source_alt_uuid == Some(alt))
                .map(|w| w.kind.as_str())
                .collect();
            assert!(kinds.contains(&"rank") && kinds.contains(&"arena_reached"));
            assert!(
                kinds.contains(&"guild_rank"),
                "guild award of {alt} missing: {kinds:?}"
            );
        }
        assert!(awards.iter().all(|w| w.source_alt_uuid.is_some()));
    }

    #[test]
    fn tiers_cover_the_top_hundred_and_stop_there() {
        assert_eq!(rank_tier(1), Some("top10"));
        assert_eq!(rank_tier(3), Some("top10"));
        assert_eq!(rank_tier(10), Some("top10"));
        assert_eq!(rank_tier(50), Some("top50"));
        assert_eq!(rank_tier(100), Some("top100"));
        // The client's ladder is a top-100; 101st is not a placing anyone saw,
        // so it must not silently earn the bottom bracket.
        assert_eq!(rank_tier(101), None);
        assert_eq!(rank_tier(0), None, "rank is 1-based");
        assert_eq!(guild_rank_tier(1), Some("top100"));
        assert_eq!(guild_rank_tier(57), Some("top100"));
        assert_eq!(guild_rank_tier(100), Some("top100"));
        assert_eq!(guild_rank_tier(101), None);
    }

    #[test]
    fn guild_ladder_weights_members_by_rank_not_a_flat_sum() {
        let g1 = Uuid::nil();
        let st = vec![
            standing(Uuid::from_u128(1), 1, 100, Some("g1")),
            standing(Uuid::from_u128(2), 2, 50, Some("g1")),
            standing(Uuid::from_u128(3), 3, 10, None),
        ];
        let g = guild_standings_from(g1, &st);
        assert_eq!(g.len(), 1, "the guildless character forms no guild");
        assert_eq!(g[0].guild_id, "g1");
        assert_eq!(g[0].members, 2);
        // Both sit in the top-4 bracket: 30% each. A flat sum would say 150.
        assert_eq!(
            g[0].trophies, 45,
            "0.30*100 + 0.30*50 = 45, not the flat 150"
        );
    }

    /// The bracket boundaries, walked one member at a time.
    ///
    /// 20 members of 100 trophies each: 4x30 + 4x25 + 4x20 + 4x15 + 4x10 = 400.
    /// A flat sum would be 2000 — the 5x that made the flat rule obvious in the
    /// captures.
    #[test]
    fn the_five_brackets_cover_exactly_twenty_members() {
        let st: Vec<StandingRow> = (0..20)
            .map(|i| standing(Uuid::from_u128(i + 1), i as i32 + 1, 100, Some("g1")))
            .collect();
        let g = guild_standings_from(Uuid::nil(), &st);
        assert_eq!(g[0].members, 20);
        assert_eq!(g[0].trophies, 400, "4x(30+25+20+15+10) of 100 = 400");
    }

    /// Rank is by TROPHIES inside the guild, so the order rows arrive in cannot
    /// change the score — otherwise a guild's total would depend on the ladder's
    /// tie-breaking.
    #[test]
    fn the_weighting_follows_trophies_not_arrival_order() {
        let asc = vec![
            standing(Uuid::from_u128(1), 9, 10, Some("g1")),
            standing(Uuid::from_u128(2), 8, 900, Some("g1")),
        ];
        let desc = vec![
            standing(Uuid::from_u128(2), 8, 900, Some("g1")),
            standing(Uuid::from_u128(1), 9, 10, Some("g1")),
        ];
        let a = guild_standings_from(Uuid::nil(), &asc);
        let b = guild_standings_from(Uuid::nil(), &desc);
        assert_eq!(a[0].trophies, b[0].trophies);
        assert_eq!(a[0].trophies, 273, "0.30*900 + 0.30*10");
    }

    /// A 21st member would fall off the table; guilds cap at 20, but the score must
    /// not panic or start reading past the array if a stale row ever says otherwise.
    #[test]
    fn a_guild_over_twenty_members_ignores_the_overflow() {
        let st: Vec<StandingRow> = (0..25)
            .map(|i| standing(Uuid::from_u128(i + 1), i as i32 + 1, 100, Some("g1")))
            .collect();
        let g = guild_standings_from(Uuid::nil(), &st);
        assert_eq!(g[0].members, 25, "the count still reports what was there");
        assert_eq!(g[0].trophies, 400, "but only 20 members are weighted");
    }

    /// The per-member breakdown IS the score: its rounded sum equals
    /// `guild_weighted_score`, for every guild size including the overflow past 20
    /// and half-point sums (0.15 * an odd score ends in .x5).
    #[test]
    fn the_shares_add_up_to_the_guild_score() {
        for n in 0..=25usize {
            let scores: Vec<i64> = (0..n as i64)
                .map(|i| 1001 + 37 * i - (i % 3) * 211)
                .collect();
            let shares = guild_weighted_shares(&scores);
            assert_eq!(shares.len(), n);
            assert_eq!(
                guild_score_from_shares(&shares),
                guild_weighted_score(scores.clone())
            );
            // Best first, ranks 1..n, each share exactly score * weight.
            for (i, s) in shares.iter().enumerate() {
                assert_eq!(s.rank_in_guild, i + 1);
                assert_eq!(s.score, scores[s.index]);
                assert_eq!(s.contribution_centi, s.score * s.weight_pct);
                if i > 0 {
                    assert!(shares[i - 1].score >= s.score);
                }
            }
            assert!(
                shares
                    .iter()
                    .skip(20)
                    .all(|s| s.weight_pct == 0 && s.contribution_centi == 0)
            );
        }
        // 0.30 * (1200 + 1100 + 1000 + 990) + 0.25 * 950 = 1524.5 -> 1525 (half up).
        let shares = guild_weighted_shares(&[950, 1200, 1100, 1000, 990]);
        assert_eq!(
            shares
                .iter()
                .map(|s| (s.score, s.weight_pct))
                .collect::<Vec<_>>(),
            [(1200, 30), (1100, 30), (1000, 30), (990, 30), (950, 25)]
        );
        assert_eq!(
            shares.iter().map(|s| s.contribution_centi).sum::<i64>(),
            152_450
        );
        assert_eq!(guild_score_from_shares(&shares), 1525);
    }

    /// A member with no season trophies is listed and contributes exactly 0.
    #[test]
    fn a_zero_score_member_contributes_zero() {
        let shares = guild_weighted_shares(&[0, 500]);
        assert_eq!(shares[1].score, 0);
        assert_eq!(shares[1].contribution_centi, 0);
        assert_eq!(guild_score_from_shares(&shares), 150);
    }

    /// Two runs over the same ladder must produce the same guild order, or the
    /// awards a player gets would depend on hash iteration order.
    #[test]
    fn guild_ladder_is_deterministic_on_ties() {
        let st = vec![
            standing(Uuid::new_v4(), 1, 10, Some("bbb")),
            standing(Uuid::new_v4(), 2, 10, Some("aaa")),
            standing(Uuid::new_v4(), 3, 10, Some("ccc")),
        ];
        let first = guild_standings_from(Uuid::nil(), &st);
        for _ in 0..20 {
            let again = guild_standings_from(Uuid::nil(), &st);
            let a: Vec<_> = first.iter().map(|g| (&g.guild_id, g.rank)).collect();
            let b: Vec<_> = again.iter().map(|g| (&g.guild_id, g.rank)).collect();
            assert_eq!(a, b, "tie order must not depend on hash iteration");
        }
        assert_eq!(first[0].guild_id, "aaa", "ties break by id, ascending");
    }

    #[test]
    fn awards_cover_both_kinds_and_never_double_up_per_kind() {
        let a = Uuid::new_v4();
        let st = vec![standing(a, 1, 100, Some("g1"))];
        let g = guild_standings_from(Uuid::nil(), &st);
        let aw = awards_from(Uuid::nil(), &st, &g, &[placing(a, a, 1, 1040)]);
        let kinds: Vec<&str> = aw.iter().map(|x| x.kind.as_str()).collect();
        assert!(kinds.contains(&"rank"));
        assert!(kinds.contains(&"guild_rank"));
        // The unique index is (season, character, kind); producing two of one
        // kind would make the insert fail at season end, in production.
        assert_eq!(kinds.iter().filter(|k| **k == "rank").count(), 1);
        assert_eq!(kinds.iter().filter(|k| **k == "guild_rank").count(), 1);
        assert_eq!(kinds.iter().filter(|k| **k == "arena_reached").count(), 1);
    }

    #[test]
    fn a_guildless_player_gets_only_a_rank_award() {
        let id = Uuid::new_v4();
        let st = vec![standing(id, 1, 100, None)];
        let g = guild_standings_from(Uuid::nil(), &st);
        assert!(g.is_empty());
        let aw = awards_from(Uuid::nil(), &st, &g, &[placing(id, id, 1, 1040)]);
        assert_eq!(aw.len(), 2);
        assert!(aw.iter().any(|a| a.kind == "rank"));
        assert!(aw.iter().any(|a| a.kind == "arena_reached"));
    }

    #[test]
    fn nothing_is_granted_at_record_time() {
        let st = vec![standing(Uuid::new_v4(), 1, 5, None)];
        let id = st[0].character_id;
        let aw = awards_from(Uuid::nil(), &st, &[], &[placing(id, id, 1, 1040)]);
        assert_eq!(aw.len(), 2);
        assert!(aw.iter().all(|a| a.payload["granted"] == json!(false)));
    }

    #[test]
    fn arena_participation_award_uses_the_sticky_high_water() {
        let mut s = standing(Uuid::new_v4(), 101, 0, None);
        s.high_water = 1_275;
        s.arena = 3;
        s.arena_level = 6;
        let awards = awards_from(Uuid::nil(), &[s], &[], &[]);
        assert_eq!(awards.len(), 2, "participation, plus the board-23 top100 floor");
        assert_eq!(awards[0].kind, "arena_reached");
        assert_eq!((awards[1].kind.as_str(), awards[1].tier.as_str()), ("rank", "top100"));
        assert_eq!(awards[0].tier, "arena3_level6");
        assert_eq!(awards[0].payload["highWaterTrophies"], json!(1_275));
    }

    /// Board 23: the top10/top50/top100 reward follows the h2h Elo board, not the
    /// cups ladder. Ravena's Season 4 case: 11th on cups (top50), in the Elo top 10.
    #[test]
    fn rank_awards_follow_the_h2h_elo_board_not_the_cups_ladder() {
        let cups_leader = Uuid::from_u128(1);
        let ravena = Uuid::from_u128(2);
        let st = vec![standing(cups_leader, 1, 9_000, None), standing(ravena, 11, 4_000, None)];
        let h2h = vec![placing(ravena, ravena, 7, 1_180), placing(cups_leader, cups_leader, 60, 990)];
        let aw = awards_from(Uuid::nil(), &st, &[], &h2h);
        let rank_of = |id: Uuid| {
            aw.iter()
                .find(|a| a.kind == "rank" && a.character_id == id)
                .map(|a| (a.tier.clone(), a.rank))
        };
        assert_eq!(rank_of(ravena), Some(("top10".to_string(), 7)));
        assert_eq!(rank_of(cups_leader), Some(("top100".to_string(), 60)));
        let r = aw.iter().find(|a| a.kind == "rank" && a.character_id == ravena).unwrap();
        assert_eq!(r.payload["ranking"], json!("h2h_elo"));
        assert_eq!(r.payload["rating"], json!(1_180));
        // arena_reached still comes from the cups ladder, with the cups rank.
        let reached = aw
            .iter()
            .find(|a| a.kind == "arena_reached" && a.character_id == ravena)
            .unwrap();
        assert_eq!(reached.rank, 11);
    }

    /// Not on the h2h board (too few human matches) = the top100 floor, whatever
    /// the cups say (board 23 floor). Participation and guild awards unaffected.
    #[test]
    fn a_cups_leader_without_enough_h2h_matches_gets_the_top100_floor() {
        let id = Uuid::new_v4();
        let st = vec![standing(id, 1, 9_000, Some("g1"))];
        let g = guild_standings_from(Uuid::nil(), &st);
        let aw = awards_from(Uuid::nil(), &st, &g, &[]);
        let kinds: Vec<&str> = aw.iter().map(|a| a.kind.as_str()).collect();
        assert_eq!(kinds, vec!["arena_reached", "rank", "guild_rank"]);
        let r = aw.iter().find(|a| a.kind == "rank").unwrap();
        assert_eq!((r.tier.as_str(), r.rank), ("top100", 1));
        assert_eq!(r.payload["ranking"], json!("ladder_floor"));
    }

    /// Board 23 floor: Elo top10/top50/top100 keep their tier and are never
    /// doubled; everyone else on the cups ladder — past Elo place 100 or not on
    /// the board — gets exactly one top100. Each alt separately.
    #[test]
    fn every_ladder_alt_gets_exactly_one_rank_award() {
        let cid = Uuid::from_u128(1);
        let (a, b) = (Uuid::from_u128(0xa), Uuid::from_u128(0xb));
        let elo10 = Uuid::from_u128(2);
        let elo50 = Uuid::from_u128(3);
        let no_alt = Uuid::from_u128(4);
        let mut sa = standing(cid, 1, 900, None);
        sa.source_alt_uuid = Some(a);
        let mut sb = standing(cid, 2, 800, None);
        sb.source_alt_uuid = Some(b);
        let st = vec![
            sa,
            sb,
            standing(elo10, 3, 700, None),
            standing(elo50, 4, 600, None),
            standing(no_alt, 5, 0, None),
        ];
        let h2h = vec![
            placing(elo10, elo10, 4, 1_300),
            placing(cid, a, 30, 1_100), // alt a: Elo top50
            placing(elo50, elo50, 45, 1_050),
        ];
        let aw = awards_from(Uuid::nil(), &st, &[], &h2h);
        let mut rank: Vec<_> = aw
            .iter()
            .filter(|w| w.kind == "rank")
            .map(|w| (w.character_id, w.source_alt_uuid, w.tier.clone()))
            .collect();
        rank.sort();
        let mut want = vec![
            (cid, Some(a), "top50".to_string()),
            (cid, Some(b), "top100".to_string()),
            (elo10, None, "top10".to_string()),
            (elo50, None, "top50".to_string()),
            (no_alt, None, "top100".to_string()),
        ];
        want.sort();
        assert_eq!(rank, want);
        // An Elo player who is not on the cups ladder still gets the Elo award,
        // and nothing is added for them.
        let only_elo = awards_from(Uuid::nil(), &[], &[], &[placing(elo10, elo10, 4, 1_300)]);
        assert_eq!(only_elo.len(), 1);
    }

    /// A character with no alt id is keyed by its own id on the board; its award
    /// must carry NULL, or the claim check would never match the live row.
    #[test]
    fn a_character_without_alts_gets_a_claimable_null_alt_award() {
        let id = Uuid::new_v4();
        let alt = Uuid::new_v4();
        assert_eq!(placing(id, id, 1, 1000).source_alt_uuid(), None);
        assert_eq!(placing(id, alt, 1, 1000).source_alt_uuid(), Some(alt));
        let aw = awards_from(Uuid::nil(), &[], &[], &[placing(id, id, 3, 1000)]);
        assert_eq!(aw.len(), 1);
        assert_eq!(aw[0].source_alt_uuid, None);
        assert!(award_belongs_to_alt(aw[0].source_alt_uuid, None));
    }

    /// Only places 1-100 pay; the tiers are the same tables as before.
    #[test]
    fn h2h_places_past_one_hundred_earn_nothing() {
        let h2h: Vec<H2hPlacing> = (1..=101)
            .map(|r| {
                let id = Uuid::from_u128(r as u128);
                placing(id, id, r, 2000 - r)
            })
            .collect();
        let aw = awards_from(Uuid::nil(), &[], &[], &h2h);
        let count = |t: &str| aw.iter().filter(|a| a.tier == t).count();
        assert_eq!((count("top10"), count("top50"), count("top100")), (10, 40, 50));
        assert_eq!(aw.len(), 100);
    }
}
