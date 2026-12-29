//! AI opponent strength by the human's cups (tracker #842, HauDrauf 2026-12-21).
//!
//! > "Bis 2000 sollen sie so bleiben wie jetzt. Danach sollen sie schrittweise alle
//! > 500 Punkte stärker werden."
//!
//! Tier 0 (below 2000 cups) is the bot exactly as it was before this module: every
//! value in [`TIERS`]`[0]` is the old constant, and the charge choice keeps its old
//! `% 3` draw. From 2000 cups each 500 cups adds one tier, capped at [`MAX_TIER`].
//!
//! Only behaviour levers the bot already had are tuned — how fast it reacts
//! (which also decides how fast its guard comes up against a wind-up), how
//! noisy its ability choice is, and how far it charges a swing. Damage formulae,
//! gear and stats are untouched.
//!
//! The tier is fixed per match from the human's `pvpTrophies` at match start (the
//! same value the matchmaker prices the bot at), so a match is deterministic given
//! its game session id and the human's cups.

use super::state::Loadout;

/// Cups where tier 1 begins; below this the bot is unchanged.
pub const FIRST_TIER_CUPS: i64 = 2000;
/// Cups per tier above [`FIRST_TIER_CUPS`].
pub const CUPS_PER_TIER: i64 = 500;
/// Highest tier (reached at 4500 cups).
pub const MAX_TIER: u8 = 6;

/// One tier's tuning.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BotStrength {
    pub tier: u8,
    /// The per-match reaction time is drawn from this window (seconds). It is the
    /// wait between the bot's decisions: guard against a wind-up, cast, swing.
    pub reaction_min_secs: f32,
    pub reaction_max_secs: f32,
    /// Gaussian noise on ability scores. Lower = it picks the better ability more
    /// often (e.g. a counter while the human is winding up).
    pub ability_noise_sigma: f32,
    /// Weights for how long a swing is charged: minimum, half-way, full (plateau).
    /// Out of 12. Tier 0 is the old uniform `% 3` choice.
    pub charge_weights: [u8; 3],
}

impl BotStrength {
    /// Share of swings charged to full, in percent (for the table we post).
    pub fn full_charge_percent(&self) -> u32 {
        let total: u32 = self.charge_weights.iter().map(|&w| w as u32).sum();
        (self.charge_weights[2] as u32 * 100 + total / 2) / total
    }

    /// Pick 0 = minimum, 1 = half-way, 2 = full charge from one RNG word.
    /// Tier 0 keeps the historical `% 3` mapping exactly.
    pub fn charge_roll(&self, word: u64) -> u8 {
        if self.tier == 0 {
            return (word % 3) as u8;
        }
        let total: u64 = self.charge_weights.iter().map(|&w| w as u64).sum();
        let mut r = word % total;
        for (i, &w) in self.charge_weights.iter().enumerate() {
            if r < w as u64 {
                return i as u8;
            }
            r -= w as u64;
        }
        2
    }
}

/// The tier table. Row 0 MUST stay the pre-#842 bot (200–300 ms, sigma 10,
/// uniform charge) — `tier_zero_is_the_old_bot` pins it.
pub const TIERS: [BotStrength; MAX_TIER as usize + 1] = [
    t(0, 0.200, 0.300, 10.0, [4, 4, 4]),
    t(1, 0.185, 0.275, 8.5, [3, 4, 5]),
    t(2, 0.170, 0.250, 7.0, [3, 3, 6]),
    t(3, 0.155, 0.225, 5.5, [2, 3, 7]),
    t(4, 0.140, 0.200, 4.0, [2, 2, 8]),
    t(5, 0.125, 0.175, 2.5, [1, 2, 9]),
    t(6, 0.110, 0.150, 1.0, [1, 1, 10]),
];

const fn t(tier: u8, min: f32, max: f32, sigma: f32, w: [u8; 3]) -> BotStrength {
    BotStrength {
        tier,
        reaction_min_secs: min,
        reaction_max_secs: max,
        ability_noise_sigma: sigma,
        charge_weights: w,
    }
}

/// Tier for a human with `cups`: 0 below 2000, then +1 per 500, capped.
pub fn tier_for_cups(cups: i64) -> u8 {
    if cups < FIRST_TIER_CUPS {
        return 0;
    }
    let steps = (cups - FIRST_TIER_CUPS) / CUPS_PER_TIER + 1;
    steps.min(MAX_TIER as i64) as u8
}

pub fn strength_for_cups(cups: i64) -> BotStrength {
    TIERS[tier_for_cups(cups) as usize]
}

/// The human's cups as carried in their loadout's profile (`pvpTrophies`), the
/// value the matchmaker priced the bot at. `None` when absent or unreadable — the
/// caller then uses tier 0.
pub fn cups_from_loadout(lo: &Loadout) -> Option<i64> {
    serde_json::from_str::<serde_json::Value>(&lo.profile_character_json)
        .ok()
        .and_then(|v| v.get("pvpTrophies").and_then(|x| x.as_i64()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tier_boundaries_follow_haudraufs_rule() {
        assert_eq!(tier_for_cups(-5), 0);
        assert_eq!(tier_for_cups(0), 0);
        assert_eq!(tier_for_cups(1999), 0);
        assert_eq!(tier_for_cups(2000), 1);
        assert_eq!(tier_for_cups(2499), 1);
        assert_eq!(tier_for_cups(2500), 2);
        assert_eq!(tier_for_cups(2999), 2);
        assert_eq!(tier_for_cups(3000), 3);
        assert_eq!(tier_for_cups(4499), 5);
        assert_eq!(tier_for_cups(4500), 6);
        assert_eq!(tier_for_cups(16_960), MAX_TIER, "capped");
    }

    #[test]
    fn tier_zero_is_the_old_bot() {
        let s = TIERS[0];
        assert_eq!(s.tier, 0);
        assert_eq!(s.reaction_min_secs, 0.20);
        assert_eq!(s.reaction_max_secs, 0.30);
        assert_eq!(s.ability_noise_sigma, 10.0);
        for word in 0..1000u64 {
            assert_eq!(s.charge_roll(word), (word % 3) as u8);
        }
        assert_eq!(strength_for_cups(1999), s);
    }

    #[test]
    fn every_tier_is_at_least_as_strong_as_the_one_below() {
        for (i, w) in TIERS.windows(2).enumerate() {
            let (lo, hi) = (w[0], w[1]);
            assert_eq!(lo.tier as usize, i);
            assert_eq!(hi.tier as usize, i + 1);
            assert!(
                hi.reaction_min_secs < lo.reaction_min_secs,
                "tier {}",
                hi.tier
            );
            assert!(
                hi.reaction_max_secs < lo.reaction_max_secs,
                "tier {}",
                hi.tier
            );
            assert!(hi.reaction_min_secs < hi.reaction_max_secs);
            assert!(hi.ability_noise_sigma < lo.ability_noise_sigma);
            assert!(hi.full_charge_percent() > lo.full_charge_percent());
            assert!(hi.charge_weights[0] <= lo.charge_weights[0]);
            assert_eq!(hi.charge_weights.iter().map(|&x| x as u32).sum::<u32>(), 12);
        }
        // Never faster than a very good human.
        assert!(TIERS[MAX_TIER as usize].reaction_min_secs >= 0.10);
    }

    #[test]
    fn charge_roll_matches_the_weights() {
        for s in &TIERS[1..] {
            let mut n = [0u32; 3];
            for word in 0..12u64 {
                n[s.charge_roll(word) as usize] += 1;
            }
            assert_eq!(n.map(|x| x as u8), s.charge_weights, "tier {}", s.tier);
        }
    }

    #[test]
    fn cups_come_from_the_profile_and_default_to_none() {
        let mut lo = super::super::loadout::starter();
        lo.profile_character_json = r#"{"name":"x","pvpTrophies":2500}"#.into();
        assert_eq!(cups_from_loadout(&lo), Some(2500));
        lo.profile_character_json = "not json".into();
        assert_eq!(cups_from_loadout(&lo), None);
        lo.profile_character_json = r#"{"name":"x"}"#.into();
        assert_eq!(cups_from_loadout(&lo), None);
    }
}
