//! Report #675 (HauDrauf): low-level characters get gear far above their level — a
//! level-20 character looted a level-39 Daedric Shield.
//!
//! Retail capped gear by the CHARACTER's level: 1,135 retail enemy-drop gear items
//! and none above the character's level; 792 treasury chest gear items and none
//! more than two above (snapshot lag). One check over every source a character
//! below 45 loots gear from, through the production paths: job and story-quest and
//! event dungeons, treasury chests (opened by a character below the chest's
//! level), daily chests and the band-drawn store chests. Legendary and Elder store
//! chests follow retail's own measured tier rule (#339, #378) and artifacts their
//! APK level windows (#378); both are owner-approved and left out.

use std::collections::HashSet;

use blades_lib::economy::RewardGrant;
use blades_lib::features::daily_reward::{ChestDef, DailyRewardPayload};
use blades_lib::features::loot_level::{gear_cap, required_level};
use blades_lib::features::{chests, store_bundles};
use blades_lib::user_data::{DungeonGeneratedData, LootTableResult};
use serde_json::Value;
use uuid::Uuid;

use super::Ctx;
use crate::quest::jobs_gen;

const LEVELS: [u16; 8] = [1, 4, 9, 14, 20, 27, 35, 44];

fn over_in_grant(grant: &RewardGrant, level: u16) -> Vec<Uuid> {
    grant
        .items
        .iter()
        .map(|i| i.item.item_template_id)
        .filter(|t| !store_bundles::is_artifact(t))
        .filter(|t| required_level(t).is_some_and(|r| r > u64::from(level)))
        .collect()
}

fn over_in_dungeon(data: &DungeonGeneratedData, level: u16) -> (usize, Vec<Uuid>) {
    let mut gear = Vec::new();
    let mut take = |loot: &LootTableResult| {
        gear.extend(loot.item.0.values().map(|i| i.item_template_id));
    };
    for enemy in data.enemy_generated_data.values().flatten().flatten() {
        take(&enemy.spawn_group_loot);
        enemy.loot_table_loot.values().for_each(&mut take);
    }
    for item in data.item_generated_data.values().flatten() {
        item.loot_table_loot.values().for_each(&mut take);
    }
    let over = gear
        .iter()
        .copied()
        .filter(|t| required_level(t).is_some_and(|r| r > u64::from(level)))
        .collect();
    (gear.len(), over)
}

/// No source pays a character below 45 gear above its level.
#[test]
fn no_source_pays_gear_above_the_character_level() {
    let ctx = Ctx::load();
    let gd: blades_lib::game_data::GameData = super::read("deploy/static/parsed.json");
    let pools: Value = super::read("deploy/static/job_pools.json");
    let scaling = crate::quest::shipped_scaling();
    let mut failures = Vec::new();
    let mut dungeon_gear = 0usize;

    let mut quests: Vec<Uuid> = gd
        .quests
        .iter()
        .filter(|(_, q)| {
            q.dungeon_info
                .as_ref()
                .is_some_and(|d| !d.dungeon_uuid.is_nil())
        })
        .map(|(id, _)| *id)
        .collect();
    quests.sort_unstable();
    let mut events: Vec<Uuid> = ctx
        .sd
        .event_quests
        .templates
        .keys()
        .filter_map(|id| {
            gd.quests
                .get(id)?
                .dungeon_info
                .as_ref()
                .map(|d| d.dungeon_uuid)
        })
        .collect();
    events.sort_unstable();
    events.dedup();

    for level in LEVELS {
        // Jobs: three boards, each job's dungeon as `/quests` stores it.
        for ch in 0..3u128 {
            let (jobs, _) = jobs_gen::generate(
                &pools,
                Uuid::from_u128(0x675_0000 + ch),
                level,
                ch as i64,
                1_792_022_400,
                1_792_030_000,
            );
            for job in &jobs {
                let Some(data) = jobs_gen::job_dungeon_for(&gd, job, &scaling, &pools, level)
                else {
                    continue;
                };
                let (n, over) = over_in_dungeon(&data, level);
                dungeon_gear += n;
                if !over.is_empty() {
                    failures.push(format!("job at {level}: {over:?}"));
                }
            }
        }
        // Story quests, seeded per character as `/accept` seeds them.
        for (i, quest) in quests.iter().step_by(7).enumerate() {
            let seed = blades_lib::util::quest::story_run_seed(
                &Uuid::from_u128(0x675 + i as u128),
                quest,
                u64::from(level),
            );
            let Ok((_, Some(data))) = blades_lib::util::quest::generate_quest_data_for_run(
                &gd,
                *quest,
                i64::from(level),
                &scaling,
                Some(seed),
            ) else {
                continue;
            };
            let (n, over) = over_in_dungeon(&data, level);
            dungeon_gear += n;
            if !over.is_empty() {
                failures.push(format!("story quest {quest} at {level}: {over:?}"));
            }
        }
        // Event dungeons, as `/enter` generates them.
        for (i, dungeon) in events.iter().enumerate() {
            let Some(data) = blades_lib::util::quest::generate_for_event_dungeon_for_character(
                &gd,
                dungeon,
                Some(0x675 ^ i as u64),
                scaling.enemy_level(i64::from(level)),
                &scaling,
                i64::from(level),
            ) else {
                continue;
            };
            let (n, over) = over_in_dungeon(&data, level);
            dungeon_gear += n;
            if !over.is_empty() {
                failures.push(format!("event dungeon {dungeon} at {level}: {over:?}"));
            }
        }
        // Treasury chests minted at, and ten levels above, the opener's level.
        for tier in 1..=3i64 {
            for n in 0..60u64 {
                for chest_level in [u64::from(level), u64::from(level) + 10] {
                    let key = format!("675:{tier}:{level}:{chest_level}:{n}");
                    let grant = chests::roll_loot_for_opener(
                        &ctx.sd.chest_loots,
                        tier,
                        chest_level,
                        &key,
                        &HashSet::new(),
                        i64::from(level),
                    );
                    if let Some(over) = grant
                        .map(|g| over_in_grant(&g, level))
                        .filter(|o| !o.is_empty())
                    {
                        failures.push(format!(
                            "tier {tier} chest {chest_level} at {level}: {over:?}"
                        ));
                    }
                }
            }
        }
        // Daily chests, collected through the handler's function.
        for tier in 2..=3u64 {
            let payload = DailyRewardPayload {
                chests: vec![ChestDef {
                    tier,
                    level: u64::from(level) + 10,
                }],
                ..Default::default()
            };
            for n in 0..40u64 {
                let grant = crate::daily_reward::collect_reward_for(
                    &payload,
                    &ctx.sd.chest_loots,
                    Uuid::from_u128(0x675),
                    &format!("675:{n}"),
                    &HashSet::new(),
                    i64::from(level),
                );
                let over = over_in_grant(&grant, level);
                if !over.is_empty() {
                    failures.push(format!("daily tier {tier} at {level}: {over:?}"));
                }
            }
        }
        // The Golden store chest (its band draw; the Elder picks its own tier).
        for n in 0..60u64 {
            let golden = Uuid::from_u128(0x0e224ca0_1506_490f_884a_8871ffe6399b);
            let grant = store_bundles::roll_store_chest(
                &golden,
                u64::from(level),
                n,
                &HashSet::new(),
                Some(&ctx.sd.chest_loots),
            );
            if let Some(over) = grant
                .map(|g| over_in_grant(&g, level))
                .filter(|o| !o.is_empty())
            {
                failures.push(format!("Golden store chest at {level}: {over:?}"));
            }
        }
        assert!(gear_cap(i64::from(level)).is_some());
    }
    assert!(
        dungeon_gear > 500,
        "vacuous: {dungeon_gear} dungeon gear drops"
    );
    assert!(
        failures.is_empty(),
        "{} over-level gear sources:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
