//! HauDrauf's "8000 boundary" points rule (tracker #949, decided 2026-12-29),
//! [`CupsRule::Haudrauf8000`](crate::arena::ranking::CupsRule::Haudrauf8000),
//! scheduled from arena season 5 (2027-01) by the ranking config's
//! `cups_rule_from_season`.
//!
//! His rule, verbatim:
//!
//! > unter 8000 gegen KI Sieg 2:0 24 Punkte 2:1 16 Punkte Niederlage 0:2 6, 1:2 10.
//! > Gegen Menschen Sieg 2:0 32, 2:1 26. Niederlage 0:2 8, 1:2 12. Bonus 15 Punkte
//! > nur für die ersten 3 Kämpfe am Tag, nur gegen Menschen. Über 8000 KI Gegner
//! > 1 Punkt Sieg 0 Punkte Niederlage. Kein Bonus. Gegen Menschen Sieg 2:0 20,
//! > 2:1 15. Niederlage 0:2 minus 12, 1:2 minus 8.
//!
//! Unlike the 2500 rules it is NOT a transform of the classic change: every cell
//! is a fixed number, decided on the player's own total BEFORE the match. The
//! whole table lives in the ranking config (`boundary_rule`, defaults below), so
//! it can be tuned on the admin page and switched off by scheduling another rule.
//! The classic change is still stored beside every result
//! (`classic_trophy_delta`), so a switch back is recalculated losslessly
//! ([`crate::arena::cups_rule`]).
//!
//! # Readings (the simulation HauDrauf saw on #949 is the reference)
//!
//! * The band is chosen on the total before the match: `< boundary` pays the
//!   lower table, `>= boundary` the upper one. A player who falls below the
//!   boundary through minus points is on the lower table again from the next
//!   fight. Below the boundary a loss still GIVES points.
//! * The +15 bonus is for the player's first 3 fights vs humans of the UTC day
//!   that were scored on the lower table (per character and alt, as every ladder
//!   is). A fight vs a human at/above the boundary pays no bonus and does not use
//!   up one of the 3.
//! * Round score: a win with no round lost pays 2:0, any other win 2:1; a loss
//!   with no round won pays 0:2, any other loss 1:2 (forfeits and disconnects
//!   are scored by the shape they ended in; a match with no winner is a loss).
//! * An AI copy (a bot built from a player) is an AI opponent. A voided AI match
//!   (the player never arrived) still pays 0, as under every rule. A fight with a
//!   developer's (TST) character still moves no cups.

use serde::{Deserialize, Serialize};

use crate::DbPool;
use crate::arena::arena_ladder::MatchOutcome;
use crate::arena::ranking::ValidationErrors;

/// One band's four results. `delta` maps any outcome onto them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BandTable {
    pub win_2_0: i64,
    pub win_2_1: i64,
    pub loss_1_2: i64,
    pub loss_0_2: i64,
}

impl BandTable {
    pub fn delta(&self, outcome: MatchOutcome) -> i64 {
        match (
            outcome.win,
            outcome.rounds_lost == 0,
            outcome.rounds_won == 0,
        ) {
            (true, true, _) => self.win_2_0,
            (true, false, _) => self.win_2_1,
            (false, _, true) => self.loss_0_2,
            (false, _, false) => self.loss_1_2,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundaryRuleConfig {
    /// From this total (inclusive) the upper tables apply.
    pub boundary: i64,
    pub below_ai: BandTable,
    pub below_human: BandTable,
    /// Added to a lower-table fight vs a human while the player has had fewer
    /// than `daily_bonus_fights` such fights that UTC day.
    pub daily_bonus: i64,
    pub daily_bonus_fights: usize,
    pub above_ai: BandTable,
    pub above_human: BandTable,
}

impl Default for BoundaryRuleConfig {
    /// HauDrauf's numbers (#949).
    fn default() -> Self {
        Self {
            boundary: 8000,
            below_ai: BandTable {
                win_2_0: 24,
                win_2_1: 16,
                loss_1_2: 10,
                loss_0_2: 6,
            },
            below_human: BandTable {
                win_2_0: 32,
                win_2_1: 26,
                loss_1_2: 12,
                loss_0_2: 8,
            },
            daily_bonus: 15,
            daily_bonus_fights: 3,
            above_ai: BandTable {
                win_2_0: 1,
                win_2_1: 1,
                loss_1_2: 0,
                loss_0_2: 0,
            },
            above_human: BandTable {
                win_2_0: 20,
                win_2_1: 15,
                loss_1_2: -8,
                loss_0_2: -12,
            },
        }
    }
}

impl BoundaryRuleConfig {
    /// Whether a fight at `own_before` vs a human (`h2h`) is one of the fights
    /// the daily bonus counts. The live count ([`bonus_fights_today`]) asks the
    /// same of stored rows: `trophies_after - trophy_delta < boundary`.
    pub fn counts_toward_daily_bonus(&self, h2h: bool, own_before: i64) -> bool {
        h2h && own_before < self.boundary
    }

    /// What one match pays. `bonus_fights_today` = the player's earlier fights
    /// that UTC day for which [`Self::counts_toward_daily_bonus`] held.
    pub fn delta(
        &self,
        h2h: bool,
        outcome: MatchOutcome,
        own_before: i64,
        bonus_fights_today: usize,
    ) -> i64 {
        if own_before < self.boundary {
            if h2h {
                let bonus = if bonus_fights_today < self.daily_bonus_fights {
                    self.daily_bonus
                } else {
                    0
                };
                self.below_human.delta(outcome) + bonus
            } else {
                self.below_ai.delta(outcome)
            }
        } else if h2h {
            self.above_human.delta(outcome)
        } else {
            self.above_ai.delta(outcome)
        }
    }

    pub fn validate(&self, errors: &mut ValidationErrors) {
        if self.boundary <= 0 {
            errors.insert("boundary_rule.boundary".into(), "must be positive".into());
        }
        if self.daily_bonus < 0 {
            errors.insert(
                "boundary_rule.daily_bonus".into(),
                "must be non-negative".into(),
            );
        }
        if self.daily_bonus_fights > 100 {
            errors.insert(
                "boundary_rule.daily_bonus_fights".into(),
                "must be at most 100".into(),
            );
        }
        for (name, t) in [
            ("below_ai", &self.below_ai),
            ("below_human", &self.below_human),
            ("above_ai", &self.above_ai),
            ("above_human", &self.above_human),
        ] {
            if t.win_2_0 < t.win_2_1 || t.win_2_1 < t.loss_1_2 || t.loss_1_2 < t.loss_0_2 {
                errors.insert(
                    format!("boundary_rule.{name}"),
                    "must be ordered 2-0 >= 2-1 >= 1-2 >= 0-2".into(),
                );
            }
        }
    }
}

/// The match-path count for [`BoundaryRuleConfig::delta`]: the character's
/// fights vs humans so far this UTC day, with the alt it is playing now, in the
/// active season, that were played below `boundary`. Runs in the caller's realm.
/// 0 on any error (the bonus is then paid; a database that cannot answer must
/// not stall matchmaking).
pub async fn bonus_fights_today(db: &Option<DbPool>, character: &str, boundary: i64) -> usize {
    let (Some(db), Ok(character)) = (db, uuid::Uuid::parse_str(character)) else {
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
    use diesel_async::RunQueryDsl;
    diesel::sql_query(BONUS_FIGHTS_TODAY_SQL)
        .bind::<diesel::sql_types::Uuid, _>(character)
        .bind::<diesel::sql_types::BigInt, _>(boundary)
        .get_result::<CountRow>(&mut conn)
        .await
        .map(|r| r.count.max(0) as usize)
        .unwrap_or(0)
}

pub(crate) const BONUS_FIGHTS_TODAY_SQL: &str = "\
    SELECT COUNT(*) AS count FROM arena_match_results r \
    WHERE r.character_id = $1 \
      AND r.source_alt_uuid IS NOT DISTINCT FROM \
          (SELECT c.source_alt_uuid FROM characters c WHERE c.id = $1) \
      AND r.is_h2h = true \
      AND r.recorded_at >= (date_trunc('day', now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC') \
      AND r.recorded_at >= to_timestamp(COALESCE( \
          (SELECT s.starts_at FROM arena_seasons s WHERE s.status = 'active' \
           ORDER BY s.starts_at DESC LIMIT 1), 0)) \
      AND r.trophies_after - r.trophy_delta < $2";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arena::cups_rule::{ReplayInput, replay, replay_delta};
    use crate::arena::ranking::{self, CupsRule, RankingConfig, SeasonCupsRule, TrophyDeltaInput};

    fn o(w: u8, l: u8) -> MatchOutcome {
        MatchOutcome::new(w, l)
    }

    fn cfg() -> RankingConfig {
        RankingConfig {
            cups_rule: CupsRule::Haudrauf8000,
            ..RankingConfig::default()
        }
    }

    /// Through the live path ([`ranking::trophy_delta`]).
    fn live(own: i64, w: u8, l: u8, h2h: bool, bonus_today: usize) -> i64 {
        ranking::trophy_delta(
            &cfg(),
            TrophyDeltaInput {
                outcome: o(w, l),
                own_trophies: own,
                opponent_trophies_for_pricing: own,
                h2h,
                h2h_pair_matches_today: 0,
                own_h2h_bonus_fights_today: bonus_today,
            },
        )
    }

    #[test]
    fn every_cell_of_haudraufs_table() {
        // (own before, won, lost, vs human, bonus fights so far today) → points
        let cells: &[(i64, u8, u8, bool, usize, i64)] = &[
            // unter 8000, gegen KI
            (0, 2, 0, false, 0, 24),
            (0, 2, 1, false, 0, 16),
            (0, 0, 2, false, 0, 6),
            (0, 1, 2, false, 0, 10),
            (7999, 2, 0, false, 0, 24),
            (7999, 0, 2, false, 0, 6),
            // unter 8000, gegen Menschen, ohne Bonus (4th fight of the day)
            (5000, 2, 0, true, 3, 32),
            (5000, 2, 1, true, 3, 26),
            (5000, 0, 2, true, 3, 8),
            (5000, 1, 2, true, 3, 12),
            // … and with the +15 bonus (first fight of the day)
            (5000, 2, 0, true, 0, 47),
            (5000, 2, 1, true, 0, 41),
            (5000, 0, 2, true, 0, 23),
            (5000, 1, 2, true, 0, 27),
            // über 8000, KI: Sieg 1, Niederlage 0, kein Bonus
            (8000, 2, 0, false, 0, 1),
            (8000, 2, 1, false, 0, 1),
            (8000, 0, 2, false, 0, 0),
            (8000, 1, 2, false, 0, 0),
            // über 8000, Menschen, kein Bonus even as the first fight of the day
            (8000, 2, 0, true, 0, 20),
            (8000, 2, 1, true, 0, 15),
            (8000, 0, 2, true, 0, -12),
            (8000, 1, 2, true, 0, -8),
            (20000, 2, 0, true, 3, 20),
            (20000, 0, 2, true, 3, -12),
        ];
        for &(own, w, l, h2h, today, want) in cells {
            assert_eq!(
                live(own, w, l, h2h, today),
                want,
                "{own} {w}:{l} h2h={h2h} today={today}"
            );
            // The recalculation pays the same as the live path.
            assert_eq!(
                replay_delta(&cfg(), CupsRule::Haudrauf8000, 30, h2h, o(w, l), own, today),
                want
            );
        }
    }

    #[test]
    fn odd_outcomes_map_onto_the_four_results() {
        let t = BoundaryRuleConfig::default().below_human;
        let won = |w, l| MatchOutcome {
            rounds_won: w,
            rounds_lost: l,
            win: true,
        };
        let lost = |w, l| MatchOutcome {
            rounds_won: w,
            rounds_lost: l,
            win: false,
        };
        assert_eq!(
            t.delta(won(1, 0)),
            t.win_2_0,
            "a forfeit win at 1:0 is clean"
        );
        assert_eq!(t.delta(won(1, 1)), t.win_2_1);
        assert_eq!(t.delta(lost(0, 1)), t.loss_0_2);
        assert_eq!(t.delta(lost(1, 1)), t.loss_1_2);
        assert_eq!(t.delta(lost(0, 0)), t.loss_0_2, "no winner = a loss");
    }

    #[test]
    fn the_daily_bonus_is_for_the_first_three_fights_only() {
        let rows: Vec<ReplayInput<u8>> = (0..5)
            .map(|_| ReplayInput {
                key: 1,
                h2h: true,
                outcome: o(2, 0),
                classic: 55,
                day: 20454,
            })
            .chain((0..2).map(|_| ReplayInput {
                key: 1,
                h2h: true,
                outcome: o(2, 0),
                classic: 55,
                day: 20455,
            }))
            .collect();
        let (d, totals) = replay(&cfg(), CupsRule::Haudrauf8000, &rows);
        assert_eq!(
            d,
            vec![47, 47, 47, 32, 32, 47, 47],
            "the cap resets at the UTC day"
        );
        assert_eq!(totals[&1], 47 * 5 + 32 * 2);
        // AI fights in between neither get nor use a bonus.
        let mixed = [
            ReplayInput {
                key: 2u8,
                h2h: false,
                outcome: o(2, 0),
                classic: 32,
                day: 1,
            },
            ReplayInput {
                key: 2,
                h2h: true,
                outcome: o(0, 2),
                classic: 35,
                day: 1,
            },
            ReplayInput {
                key: 2,
                h2h: false,
                outcome: o(0, 2),
                classic: -20,
                day: 1,
            },
            ReplayInput {
                key: 2,
                h2h: true,
                outcome: o(1, 2),
                classic: 40,
                day: 1,
            },
            ReplayInput {
                key: 2,
                h2h: true,
                outcome: o(2, 1),
                classic: 85,
                day: 1,
            },
            ReplayInput {
                key: 2,
                h2h: true,
                outcome: o(2, 1),
                classic: 35,
                day: 1,
            },
        ];
        let (d, _) = replay(&cfg(), CupsRule::Haudrauf8000, &mixed);
        assert_eq!(d, vec![24, 23, 6, 27, 41, 26]);
        // Each player (alt) has their own count.
        let two = [
            ReplayInput {
                key: 3u8,
                h2h: true,
                outcome: o(2, 0),
                classic: 1,
                day: 1,
            },
            ReplayInput {
                key: 4,
                h2h: true,
                outcome: o(0, 2),
                classic: 1,
                day: 1,
            },
        ];
        assert_eq!(replay(&cfg(), CupsRule::Haudrauf8000, &two).0, vec![47, 23]);
    }

    #[test]
    fn crossing_8000_upwards_and_back_down() {
        let r = |h2h, w, l| ReplayInput {
            key: 0u8,
            h2h,
            outcome: o(w, l),
            classic: 1,
            day: 7,
        };
        // 7990: an AI win (+24) crosses; the next AI win pays 1, an h2h loss −12
        // takes the player to 8002, another to 7990, and from there the lower
        // table (and a bonus) applies again.
        let start = 7990;
        let seq = [
            r(false, 2, 0),
            r(false, 2, 0),
            r(true, 0, 2),
            r(true, 0, 2),
            r(true, 0, 2),
        ];
        let mut total = start;
        let mut bonus_fights = 0;
        let mut got = Vec::new();
        let b = BoundaryRuleConfig::default();
        for s in &seq {
            let d = replay_delta(
                &cfg(),
                CupsRule::Haudrauf8000,
                1,
                s.h2h,
                s.outcome,
                total,
                bonus_fights,
            );
            if b.counts_toward_daily_bonus(s.h2h, total) {
                bonus_fights += 1;
            }
            total = (total + d).max(0);
            got.push((d, total));
        }
        assert_eq!(
            got,
            vec![(24, 8014), (1, 8015), (-12, 8003), (-12, 7991), (23, 8014)],
            "the h2h losses at/above 8000 used no bonus, so the one at 7991 gets it"
        );
        // Exactly at the boundary is the upper band; one below is the lower.
        assert_eq!(live(8000, 0, 2, true, 0), -12);
        assert_eq!(live(7999, 0, 2, true, 0), 23);
        assert_eq!(live(8000, 2, 0, false, 0), 1);
        assert_eq!(live(7999, 2, 0, false, 0), 24);
    }

    #[test]
    fn a_voided_ai_match_still_pays_nothing() {
        assert_eq!(
            replay_delta(&cfg(), CupsRule::Haudrauf8000, 0, false, o(0, 2), 100, 0),
            0
        );
    }

    #[test]
    fn the_table_is_config_and_round_trips() {
        let c = cfg();
        let v = serde_json::to_value(&c).unwrap();
        assert_eq!(v["cups_rule"], "haudrauf_8000");
        assert_eq!(v["boundary_rule"]["boundary"], 8000);
        let back: RankingConfig = serde_json::from_value(v).unwrap();
        assert_eq!(back, c);
        // A config row written before this field existed gets HauDrauf's numbers.
        let old: RankingConfig = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(old.boundary_rule, BoundaryRuleConfig::default());
        // Tuning a cell changes what is paid.
        let mut tuned = cfg();
        tuned.boundary_rule.boundary = 6000;
        tuned.boundary_rule.above_ai.win_2_0 = 3;
        let i = TrophyDeltaInput {
            outcome: o(2, 0),
            own_trophies: 6500,
            opponent_trophies_for_pricing: 6500,
            h2h: false,
            h2h_pair_matches_today: 0,
            own_h2h_bonus_fights_today: 0,
        };
        assert_eq!(ranking::trophy_delta(&tuned, i), 3);
        assert!(tuned.validate().is_ok());
        let mut bad = cfg();
        bad.boundary_rule.above_human.loss_0_2 = 50;
        bad.boundary_rule.boundary = 0;
        let e = bad.validate().unwrap_err();
        assert!(e.contains_key("boundary_rule.above_human"));
        assert!(e.contains_key("boundary_rule.boundary"));
    }

    /// Season 4 (December) keeps v2; season 5 on pays the 8000 rule — the prod
    /// config of 2026-12-29 plus what the #949 migration adds.
    #[test]
    fn season_4_is_untouched_and_season_5_runs_the_8000_rule() {
        let prod = serde_json::json!({
            "cups_rule": "haudrauf_2500",
            "cups_rule_from_season": [{"from_season": 4, "rule": "haudrauf_2500_v2"}],
            "human": {"mode": "flat", "fixed": {"tie": 0, "win_2_0": 40, "win_2_1": 35,
                      "loss_0_2": -15, "loss_1_2": -10}, "flat_award": 50, "pair_daily_cap": 3},
        });
        let mut after = prod.clone();
        after["cups_rule_from_season"] = serde_json::json!([
            {"from_season": 4, "rule": "haudrauf_2500_v2"},
            {"from_season": 5, "rule": "haudrauf_8000"}
        ]);
        after["boundary_rule"] = serde_json::from_str(MIGRATION_BOUNDARY_RULE_JSON).unwrap();
        let c: RankingConfig = serde_json::from_value(after).unwrap();
        assert!(c.validate().is_ok());
        assert_eq!(c.boundary_rule, BoundaryRuleConfig::default());
        assert_eq!(c.cups_rule_for_season(Some(3)), CupsRule::Haudrauf2500);
        assert_eq!(c.cups_rule_for_season(Some(4)), CupsRule::Haudrauf2500V2);
        assert_eq!(c.cups_rule_for_season(Some(5)), CupsRule::Haudrauf8000);
        assert_eq!(c.cups_rule_for_season(Some(6)), CupsRule::Haudrauf8000);
        assert_eq!(
            c.next_cups_rule_after(4),
            Some(SeasonCupsRule {
                from_season: 5,
                rule: CupsRule::Haudrauf8000
            })
        );
        // An AI 0-2 at 100 cups: season 4 pays v2's +10, season 5 the 8000 rule's +6.
        let i = TrophyDeltaInput {
            outcome: o(0, 2),
            own_trophies: 100,
            opponent_trophies_for_pricing: 100,
            h2h: false,
            h2h_pair_matches_today: 0,
            own_h2h_bonus_fights_today: 0,
        };
        assert_eq!(ranking::trophy_delta(&c.for_season(Some(4)), i), 10);
        assert_eq!(ranking::trophy_delta(&c.for_season(Some(5)), i), 6);
        // The classic change stored beside the result is the same either way.
        assert_eq!(
            ranking::classic_trophy_delta(&c.for_season(Some(4)), i),
            ranking::classic_trophy_delta(&c.for_season(Some(5)), i)
        );
    }

    const MIGRATION_UP: &str = include_str!(
        "../../../migrations/2026-12-29-000000-0000_cups_rule_haudrauf_8000_from_season_5/up.sql"
    );
    const MIGRATION_BOUNDARY_RULE_JSON: &str = r#"{"boundary": 8000, "below_ai": {"win_2_0": 24, "win_2_1": 16, "loss_1_2": 10, "loss_0_2": 6}, "below_human": {"win_2_0": 32, "win_2_1": 26, "loss_1_2": 12, "loss_0_2": 8}, "daily_bonus": 15, "daily_bonus_fights": 3, "above_ai": {"win_2_0": 1, "win_2_1": 1, "loss_1_2": 0, "loss_0_2": 0}, "above_human": {"win_2_0": 20, "win_2_1": 15, "loss_1_2": -8, "loss_0_2": -12}}"#;

    #[test]
    fn the_migration_schedules_the_8000_rule_from_season_5() {
        assert!(MIGRATION_UP.contains(&format!("'{MIGRATION_BOUNDARY_RULE_JSON}'::jsonb")));
        assert!(MIGRATION_UP.contains(r#"'[{"from_season": 5, "rule": "haudrauf_8000"}]'::jsonb"#));
    }

    /// The #949 simulation sent to HauDrauf (every Season 4 fight 2026-12-01 to
    /// 12-28 replayed from 0) for five players, as `player|h2h|win|won|lost|UTC
    /// day`: one who ends far above 8000, two who cross it 37 and 73 times, two
    /// who stay below. Their totals as sent: 13446, 8102, 8165, 5874, 2834. The
    /// two crossers come out at 8091 and 8162 if a fight vs a human above 8000
    /// used up a daily bonus, so this also pins that reading.
    #[test]
    fn replay_reproduces_the_simulation_sent_to_haudrauf() {
        let mut rows = Vec::new();
        for line in include_str!("testdata/r949_slice.psv").lines() {
            let p: Vec<&str> = line.split('|').collect();
            let (key, h2h, win, rw, rl, day) = (
                p[0].parse::<u8>().unwrap(),
                p[1] == "t",
                p[2] == "t",
                p[3].parse::<u8>().unwrap(),
                p[4].parse::<u8>().unwrap(),
                p[5].parse::<i64>().unwrap(),
            );
            rows.push(ReplayInput {
                key,
                h2h,
                outcome: MatchOutcome {
                    rounds_won: rw,
                    rounds_lost: rl,
                    win,
                },
                // Not a voided AI row; the 8000 rule ignores the classic value.
                classic: 1,
                day,
            });
        }
        let (_, totals) = replay(&cfg(), CupsRule::Haudrauf8000, &rows);
        assert_eq!(
            totals.into_iter().collect::<Vec<_>>(),
            vec![(1, 13446), (2, 8102), (3, 8165), (4, 5874), (5, 2834)]
        );
    }

    mod db {
        use super::*;
        use diesel::QueryableByName;
        use diesel_async::{
            AsyncConnection, AsyncPgConnection, RunQueryDsl, SimpleAsyncConnection,
        };
        use uuid::Uuid;

        async fn fixture() -> Option<AsyncPgConnection> {
            let url = std::env::var("TEST_DATABASE_URL").ok()?;
            let mut conn = AsyncPgConnection::establish(&url)
                .await
                .expect("TEST_DATABASE_URL is set but unreachable");
            conn.begin_test_transaction()
                .await
                .expect("test transaction");
            let schema = format!("t{}", Uuid::new_v4().simple());
            conn.batch_execute(&format!(
                "CREATE SCHEMA {schema}; SET LOCAL search_path TO {schema}; \
                 CREATE TABLE characters (id UUID PRIMARY KEY, user_id UUID NOT NULL, \
                     character JSONB NOT NULL DEFAULT '{{}}', source_alt_uuid UUID); \
                 CREATE TABLE character_versions (id UUID PRIMARY KEY, character_id UUID NOT NULL, \
                     user_id UUID NOT NULL, source_alt_uuid UUID, character JSONB NOT NULL, \
                     server_state JSONB NOT NULL DEFAULT '{{}}', saved_at BIGINT NOT NULL); \
                 CREATE TABLE arena_matches (ticket_id UUID PRIMARY KEY, game_session_id UUID, \
                     paired BOOLEAN NOT NULL DEFAULT false);"
            ))
            .await
            .unwrap();
            for ddl in [
                include_str!(
                    "../../../migrations/2026-07-25-000000-0000_add_arena_match_results/up.sql"
                ),
                include_str!(
                    "../../../migrations/2026-09-28-000000-0000_add_arena_match_results_h2h_flag/up.sql"
                ),
                include_str!("../../../migrations/2026-09-05-000000-0000_add_arena_seasons/up.sql"),
                include_str!(
                    "../../../migrations/2026-10-10-000000-0000_alts_own_arena_history/up.sql"
                ),
                include_str!(
                    "../../../migrations/2026-11-15-000001-0000_arena_match_results_classic_delta/up.sql"
                ),
                include_str!(
                    "../../../migrations/2026-09-27-000000-0000_add_arena_ranking_v2/up.sql"
                ),
            ] {
                conn.batch_execute(ddl).await.unwrap();
            }
            Some(conn)
        }

        macro_rules! db {
            () => {
                match fixture().await {
                    Some(c) => c,
                    None => {
                        eprintln!("SKIP: TEST_DATABASE_URL unset — #949 SQL NOT verified");
                        return;
                    }
                }
            };
        }

        #[derive(QueryableByName)]
        struct Count {
            #[diesel(sql_type = diesel::sql_types::BigInt)]
            count: i64,
        }

        async fn count(c: &mut AsyncPgConnection, character: Uuid) -> i64 {
            diesel::sql_query(BONUS_FIGHTS_TODAY_SQL)
                .bind::<diesel::sql_types::Uuid, _>(character)
                .bind::<diesel::sql_types::BigInt, _>(8000i64)
                .get_result::<Count>(c)
                .await
                .unwrap()
                .count
        }

        /// The live count: today's fights vs humans of the alt playing now, in
        /// the active season, played below 8000 — and nothing else.
        #[tokio::test]
        async fn the_live_bonus_count_is_this_alts_lower_band_h2h_fights_today() {
            let mut c = db!();
            let (me, alt, other_alt) = (
                Uuid::from_u128(1),
                Uuid::from_u128(0xa),
                Uuid::from_u128(0xb),
            );
            diesel::sql_query(
                "INSERT INTO characters (id, user_id, source_alt_uuid) VALUES ($1, $1, $2); \
                 ",
            )
            .bind::<diesel::sql_types::Uuid, _>(me)
            .bind::<diesel::sql_types::Uuid, _>(alt)
            .execute(&mut c)
            .await
            .unwrap();
            c.batch_execute(
                "INSERT INTO arena_seasons (id, number, name, starts_at, ends_at, status) \
                 VALUES (gen_random_uuid(), 5, 'S5', extract(epoch FROM now())::bigint - 5 * 86400, \
                         extract(epoch FROM now())::bigint + 86400, 'active')",
            )
            .await
            .unwrap();
            // (alt, h2h, delta, after, recorded) — counted ones marked.
            let rows: [(Uuid, bool, i64, i64, &str); 7] = [
                (alt, true, 47, 5047, "now()"),                   // counted
                (alt, true, 23, 7999 + 23, "now()"),              // counted: 7999 before
                (alt, true, -12, 7988, "now()"),                  // 8000 before: no
                (alt, false, 24, 5071, "now()"),                  // AI: no
                (other_alt, true, 47, 147, "now()"),              // another alt: no
                (alt, true, 47, 147, "now() - interval '1 day'"), // yesterday: no
                (alt, true, 0, 0, "now()"),                       // floored at 0 from 0: counted
            ];
            for (a, h2h, d, after, at) in rows {
                diesel::sql_query(format!(
                    "INSERT INTO arena_match_results (id, character_id, win, is_h2h, trophy_delta, \
                     trophies_after, recorded_at, source_alt_uuid) \
                     VALUES (gen_random_uuid(), $1, true, $2, $3, $4, {at}, $5)"
                ))
                .bind::<diesel::sql_types::Uuid, _>(me)
                .bind::<diesel::sql_types::Bool, _>(h2h)
                .bind::<diesel::sql_types::BigInt, _>(d)
                .bind::<diesel::sql_types::BigInt, _>(after)
                .bind::<diesel::sql_types::Uuid, _>(a)
                .execute(&mut c)
                .await
                .unwrap();
            }
            assert_eq!(count(&mut c, me).await, 3);
            // Switch to the other alt: its own count.
            diesel::sql_query("UPDATE characters SET source_alt_uuid = $1 WHERE id = $2")
                .bind::<diesel::sql_types::Uuid, _>(other_alt)
                .bind::<diesel::sql_types::Uuid, _>(me)
                .execute(&mut c)
                .await
                .unwrap();
            assert_eq!(count(&mut c, me).await, 1);
            // Fights before the active season started (season 4's last morning)
            // do not count toward season 5's first day.
            c.batch_execute(
                "UPDATE arena_seasons SET starts_at = extract(epoch FROM now())::bigint + 60",
            )
            .await
            .unwrap();
            assert_eq!(count(&mut c, me).await, 0);
        }

        #[derive(QueryableByName)]
        struct Cfg {
            #[diesel(sql_type = diesel::sql_types::Integer)]
            version: i32,
            #[diesel(sql_type = diesel::sql_types::Jsonb)]
            config: serde_json::Value,
        }

        async fn newest(c: &mut AsyncPgConnection) -> Cfg {
            diesel::sql_query(
                "SELECT version, config FROM arena_ranking_config ORDER BY version DESC LIMIT 1",
            )
            .get_result(c)
            .await
            .unwrap()
        }

        /// On the prod config of 2026-12-29 the migration adds one version that
        /// keeps season 4 and schedules season 5; a re-run adds nothing; down
        /// removes it.
        #[tokio::test]
        async fn the_migration_appends_season_5_once_and_reverts() {
            let mut c = db!();
            c.batch_execute(
                r#"INSERT INTO arena_ranking_config (id, version, config, updated_by) VALUES
                   (gen_random_uuid(), 2, '{"cups_rule": "haudrauf_2500",
                     "cups_rule_from_season": [{"rule": "haudrauf_2500_v2", "from_season": 4}],
                     "human": {"mode": "flat", "fixed": {"tie": 0, "win_2_0": 40, "win_2_1": 35,
                       "loss_0_2": -15, "loss_1_2": -10}, "flat_award": 50, "pair_daily_cap": 3}}',
                    'migration')"#,
            )
            .await
            .unwrap();
            c.batch_execute(MIGRATION_UP).await.unwrap();
            let n = newest(&mut c).await;
            assert_eq!(n.version, 3);
            let cfg: RankingConfig = serde_json::from_value(n.config).unwrap();
            assert!(cfg.validate().is_ok());
            assert_eq!(cfg.cups_rule, CupsRule::Haudrauf2500);
            assert_eq!(cfg.cups_rule_for_season(Some(4)), CupsRule::Haudrauf2500V2);
            assert_eq!(cfg.cups_rule_for_season(Some(5)), CupsRule::Haudrauf8000);
            assert_eq!(cfg.boundary_rule, BoundaryRuleConfig::default());
            assert_eq!(cfg.human.flat_award, 50, "the rest of the config is kept");

            c.batch_execute(MIGRATION_UP).await.unwrap();
            assert_eq!(newest(&mut c).await.version, 3, "idempotent");

            c.batch_execute(include_str!(
                "../../../migrations/2026-12-29-000000-0000_cups_rule_haudrauf_8000_from_season_5/down.sql"
            ))
            .await
            .unwrap();
            assert_eq!(newest(&mut c).await.version, 2);
        }
    }
}
