//! The level a character's LOOT is rolled at (reports #398, #432).
//!
//! HauDrauf (#398, 2026-10-16), who played retail to the end: "From level 49, is
//! everything at the highest level? From then on there should be no difference to
//! level 100." His standing rule for the server: Blades is effectively finished at
//! 45 and complete by 50, many players stopped at 49, so everything must be
//! obtainable by 49.
//!
//! HauDrauf (#432, 2026-10-26) then moved it down to 45: "No more differences
//! between levels 45 and 100, except in events with fixed rewards."
//!
//! So from [`TOP_LOOT_FROM_LEVEL`] every level-keyed loot and reward source rolls as
//! for a level-[`TOP_LOOT_LEVEL`] character: treasury and store chests, enemy and
//! container loot, event dungeons, job rewards, daily rewards and the Abyss. Only
//! rewards move. Character stats, experience, enemy levels and difficulty, and gear
//! required-level checks still read the real level.
//!
//! Below 45 nothing changes: [`effective_loot_level`] is the identity there.
//!
//! Two exceptions, both HauDrauf's:
//!
//! - An EVENT's fixed rewards — its milestones and final reward — keep #398's
//!   threshold, 49 ([`EVENT_FIXED_REWARDS_TOP_FROM_LEVEL`],
//!   [`effective_event_reward_level`]): at 45-48 they are what they were (#432).
//! - EVENT soul gems at 45-60 stay Grand ([`EVENT_GRAND_SOUL_GEM_LEVELS`],
//!   [`cap_event_soul_gems`]).

use std::collections::HashMap;
use std::ops::RangeInclusive;

use uuid::Uuid;

use crate::static_data::QuestLevelScaling;
use crate::user_data::{DungeonGeneratedData, LootTableResult};

/// From this character level on, loot is rolled as for [`TOP_LOOT_LEVEL`]: 49 since
/// #398, 45 since #432 (HauDrauf, 2026-10-26: "No more differences between levels
/// 45 and 100, except in events with fixed rewards").
pub const TOP_LOOT_FROM_LEVEL: i64 = 45;

/// From this character level on, an EVENT's fixed rewards (its milestones and
/// final reward) are level 100's. #432 lowered [`TOP_LOOT_FROM_LEVEL`] to 45 for
/// every other source, "except in events with fixed rewards", so these keep #398's
/// 49 and a level 45-48 character's milestones and final reward are unchanged.
pub const EVENT_FIXED_REWARDS_TOP_FROM_LEVEL: i64 = 49;

/// The level a character at or above [`TOP_LOOT_FROM_LEVEL`] is paid as.
pub const TOP_LOOT_LEVEL: i64 = 100;

/// The character level a loot or reward generator is given for a character of
/// `level`: `level` itself below 45, 100 from 45 on.
///
/// HauDrauf, #432: "No more differences between levels 45 and 100, except in
/// events with fixed rewards" (#398 had it from 49).
pub fn effective_loot_level(level: i64) -> i64 {
    paid_as_from(level, TOP_LOOT_FROM_LEVEL)
}

/// The level an EVENT's fixed rewards (milestones, final reward) are minted at for
/// a character of `level`: `level` itself below 49, 100 from 49 on
/// ([`EVENT_FIXED_REWARDS_TOP_FROM_LEVEL`], unchanged by #432).
pub fn effective_event_reward_level(level: i64) -> i64 {
    paid_as_from(level, EVENT_FIXED_REWARDS_TOP_FROM_LEVEL)
}

fn paid_as_from(level: i64, from: i64) -> i64 {
    if level >= from {
        // Exactly the top, also past it: a level 101-150 character (#425) is paid
        // as level 100, the top of every retail loot table, never as 101.
        TOP_LOOT_LEVEL
    } else {
        level
    }
}

/// [`effective_loot_level`] for an unsigned level.
pub fn effective_loot_level_u64(level: u64) -> u64 {
    effective_loot_level(i64::try_from(level).unwrap_or(i64::MAX)) as u64
}

/// [`effective_loot_level`] for a `u16` character level (the character row's type).
pub fn effective_loot_level_u16(level: u16) -> u16 {
    effective_loot_level(i64::from(level)).min(i64::from(u16::MAX)) as u16
}

/// How many levels above `dungeon_level` the loot of a dungeon minted for a
/// character of `character_level` is rolled: the gap between the dungeon level a
/// level-100 character is served ([`QuestLevelScaling::enemy_level`]) and this
/// dungeon's own. Zero below level 45, and never negative, so a dungeon that
/// already stands above the level-100 one keeps its own (better) loot.
///
/// Enemies keep their real level and experience; only what they and the
/// dungeon's containers and chests hold moves. A story quest or event served to a
/// level-49 character stands at enemy level 47 and a level-100 one at 78, so its
/// loot is rolled 31 levels up, at 78 — exactly the level-100 roll, delta for
/// delta (an event boss at 47 + 6 drops what one at 78 + 6 does).
pub fn dungeon_loot_shift(
    scaling: &QuestLevelScaling,
    character_level: i64,
    dungeon_level: i64,
) -> i64 {
    let paid_as = effective_loot_level(character_level);
    if paid_as == character_level {
        return 0;
    }
    (scaling.enemy_level(paid_as) - dungeon_level).max(0)
}

// -- Gear capped at the character's level (#675) ------------------------------

static ITEM_REQUIRED_LEVELS_RAW: &str = include_str!("../item_required_levels.json");

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RequiredLevels {
    required_level: HashMap<Uuid, u64>,
}

fn required_levels() -> &'static HashMap<Uuid, u64> {
    static TABLE: std::sync::OnceLock<HashMap<Uuid, u64>> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        serde_json::from_str::<RequiredLevels>(ITEM_REQUIRED_LEVELS_RAW)
            .map(|t| t.required_level)
            .unwrap_or_default()
    })
}

/// Panics, naming the error, if `item_required_levels.json` does not parse (the
/// accessor above degrades to an empty table, which would silently uncap gear).
#[cfg(test)]
pub(crate) fn assert_required_levels_parse() {
    if let Err(e) = serde_json::from_str::<RequiredLevels>(ITEM_REQUIRED_LEVELS_RAW) {
        panic!("item_required_levels.json failed to parse: {e}");
    }
}

/// The APK's `ItemTemplate.requiredLevel` for a gear template
/// (`script/extract_item_required_levels.py`: every weapon, armour, shield, ring
/// and necklace). It is the item's material tier as the unlock level the gear UI
/// shows: Iron/Steel 1, Silver 8, Orcish 13, Dwarven 18, Elven 23, Glass 28,
/// Ebony/Stalhrim 33, Daedric 39, Dragon 45. A generated piece (#368) can be any
/// template of the tier's loot pool, so the pool answers for anything else.
pub fn required_level(template: &Uuid) -> Option<u64> {
    required_levels()
        .get(template)
        .copied()
        .or_else(|| super::legendary_gear::required_level(template))
}

/// The highest gear `requiredLevel` a loot draw may pay a character of `level`:
/// the level itself below [`TOP_LOOT_FROM_LEVEL`], no cap from there (a 45+
/// character is paid as level 100, #432, and every tier is open to it).
///
/// Retail fix (#675, HauDrauf: a level-20 character looted a level-39 Daedric
/// Shield). Retail capped gear by the CHARACTER's level, not the enemy's or the
/// chest's: of 1,135 retail enemy-drop gear items none was above the character's
/// level, though the enemy stood -30..+15 levels from it; of 792 retail treasury
/// chest gear items none was more than +2 above (snapshot lag). Our corpora band
/// by enemy or chest level, and those bands are wide (a job boss's 12-87), so a
/// draw paid a level-10 character Daedric and Dragonplate.
pub fn gear_cap(level: i64) -> Option<u64> {
    (level < TOP_LOOT_FROM_LEVEL).then(|| level.max(1) as u64)
}

/// Whether `template` may be paid under `cap` ([`gear_cap`]): no cap, a template
/// whose required level is at or below it, or one we know no required level for
/// (not gear: every gear template the corpora pay is covered, pinned by a test).
pub fn gear_fits(template: &Uuid, cap: Option<u64>) -> bool {
    match (cap, required_level(template)) {
        (Some(cap), Some(required)) => required <= cap,
        _ => true,
    }
}

/// The character levels whose EVENT soul gems are Grand, never better (#398, #432).
///
/// HauDrauf (#398, 2026-10-16), after level 49 was made to pay as level 100:
/// "At the end of events you get Grand soul gems instead of Glorious. Within the
/// events themselves you get Grand from level 49. Otherwise there were no big
/// differences between 49 and 60." (translated from German: "mächtige" instead of
/// "herrliche"). It matches the retail captures, which saw events pay Grand at
/// 56-58 and Glorious from 61 (`event_material_ladders.json`).
///
/// So an event's milestones, final reward and dungeon (corpse and container loot)
/// pay a 49-60 character level 100's rewards with every soul gem above Grand
/// (Glorious, Transcendent) paid as Grand, same count. Nothing else moves: not the
/// rest of the event's rewards, not other sources, not 61+.
///
/// #432 starts it at 45 with [`TOP_LOOT_FROM_LEVEL`]: a 45-48 character's event
/// dungeon is now level 100's too, and pays Grand as a 49's does. Its milestones and
/// final reward stay its own level's, every soul gem already Grand there
/// ([`crate::features::beginner_economy::top_event_soul_gems`]), so they do not move.
pub const EVENT_GRAND_SOUL_GEM_LEVELS: RangeInclusive<i64> = TOP_LOOT_FROM_LEVEL..=60;

/// Grand Soul Gem (`Items.Name.SoulGem8`).
pub const GRAND_SOUL_GEM: Uuid = Uuid::from_u128(0x68d7941e_8c8d_47bf_9f66_becb058f1817);

/// The soul gems above Grand: Glorious (`SoulGem9`) and Transcendent (`SoulGem10`).
pub const SOUL_GEMS_ABOVE_GRAND: [Uuid; 2] = [
    Uuid::from_u128(0xbafe6ed5_6473_4a4c_aef5_421d3af5c8cb),
    Uuid::from_u128(0xd94bab85_53d5_4c9c_a637_acd94fc66c98),
];

/// Pay every soul gem above Grand in an EVENT reward's `stacks` as Grand, same
/// count, for a character of `character_level` in [`EVENT_GRAND_SOUL_GEM_LEVELS`].
/// A no-op at every other level.
pub fn cap_event_soul_gems(stacks: &mut HashMap<Uuid, u64>, character_level: i64) {
    if !EVENT_GRAND_SOUL_GEM_LEVELS.contains(&character_level) {
        return;
    }
    let capped: u64 = SOUL_GEMS_ABOVE_GRAND
        .iter()
        .filter_map(|gem| stacks.remove(gem))
        .sum();
    if capped > 0 {
        *stacks.entry(GRAND_SOUL_GEM).or_insert(0) += capped;
    }
}

/// [`cap_event_soul_gems`] over an event dungeon's corpse and container loot.
/// Chests are rolled when opened, from the chest tables every source shares, and
/// are left alone.
pub fn cap_event_dungeon_soul_gems(data: &mut DungeonGeneratedData, character_level: i64) {
    if !EVENT_GRAND_SOUL_GEM_LEVELS.contains(&character_level) {
        return;
    }
    let mut cap = |loot: &mut LootTableResult| {
        cap_event_soul_gems(&mut loot.stackable_items, character_level)
    };
    for enemy in data.enemy_generated_data.values_mut().flatten().flatten() {
        cap(&mut enemy.spawn_group_loot);
        enemy.loot_table_loot.values_mut().for_each(&mut cap);
    }
    for item in data.item_generated_data.values_mut().flatten() {
        item.loot_table_loot.values_mut().for_each(&mut cap);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #432: 45, 46 and 48 are paid as 100 (they were their own level under #398's
    /// 49); 44 is still its own.
    #[test]
    fn below_45_is_the_identity_and_from_45_it_is_100() {
        for level in -1..45 {
            assert_eq!(effective_loot_level(level), level);
        }
        for level in 45..=100 {
            assert_eq!(effective_loot_level(level), 100, "level {level}");
        }
        assert_eq!(effective_loot_level_u64(44), 44);
        assert_eq!(effective_loot_level_u64(45), 100);
        assert_eq!(effective_loot_level_u64(48), 100);
        assert_eq!(effective_loot_level_u16(46), 100);
        assert_eq!(effective_loot_level_u16(60), 100);
        assert_eq!(effective_loot_level_u16(1), 1);
    }

    /// #425: past 100 (cap raised) the paid-as level stays 100, the top of every
    /// retail loot table — not the character's own 101-150 — and the dungeon
    /// loot shift a level-100 character gets is unchanged.
    #[test]
    fn levels_past_100_are_paid_as_100() {
        for level in [100, 101, 120, 150] {
            assert_eq!(effective_loot_level(level), 100, "level {level}");
            assert_eq!(effective_event_reward_level(level), 100, "level {level}");
        }
        assert_eq!(effective_loot_level_u16(150), 100);
        assert_eq!(effective_loot_level_u64(101), 100);
    }

    /// #432 keeps an event's fixed rewards (milestones, final reward) on #398's 49.
    #[test]
    fn event_fixed_rewards_keep_49() {
        for level in -1..49 {
            assert_eq!(effective_event_reward_level(level), level);
        }
        for level in 49..=100 {
            assert_eq!(effective_event_reward_level(level), 100, "level {level}");
        }
    }

    #[test]
    fn no_dungeon_moves_below_45() {
        let scaling = QuestLevelScaling::default();
        for level in 1..45 {
            assert_eq!(
                dungeon_loot_shift(&scaling, level, scaling.enemy_level(level)),
                0
            );
        }
        for level in [45, 46, 48] {
            assert_eq!(
                dungeon_loot_shift(&scaling, level, scaling.enemy_level(level)),
                scaling.enemy_level(100) - scaling.enemy_level(level),
                "level {level}"
            );
        }
    }

    /// HauDrauf #398: Glorious and Transcendent are paid as Grand at 49-60 only;
    /// #432 starts it at 45.
    #[test]
    fn event_soul_gems_above_grand_are_grand_at_45_to_60_only() {
        let [glorious, transcendent] = SOUL_GEMS_ABOVE_GRAND;
        let exceptional: Uuid = "3932e499-441e-4c6d-b671-9a03131ebe6f".parse().unwrap();
        let lumber: Uuid = "e7193116-d761-479b-8a20-5633737977f5".parse().unwrap();
        let stacks = HashMap::from([
            (glorious, 5),
            (transcendent, 2),
            (GRAND_SOUL_GEM, 1),
            (exceptional, 3),
            (lumber, 9),
        ]);
        for level in [45, 48, 49, 55, 60] {
            let mut s = stacks.clone();
            cap_event_soul_gems(&mut s, level);
            assert_eq!(
                s,
                HashMap::from([(GRAND_SOUL_GEM, 8), (exceptional, 3), (lumber, 9)]),
                "level {level}"
            );
        }
        for level in [1, 44, 61, 100] {
            let mut s = stacks.clone();
            cap_event_soul_gems(&mut s, level);
            assert_eq!(s, stacks, "level {level}");
        }
        assert_eq!(
            GRAND_SOUL_GEM.to_string(),
            "68d7941e-8c8d-47bf-9f66-becb058f1817"
        );
        assert_eq!(glorious.to_string(), "bafe6ed5-6473-4a4c-aef5-421d3af5c8cb");
        assert_eq!(
            transcendent.to_string(),
            crate::features::abyss_rewards::TRANSCENDENT_SOUL_GEM
        );
    }
}
