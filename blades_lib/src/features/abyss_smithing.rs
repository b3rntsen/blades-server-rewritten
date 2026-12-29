//! Smithing materials instead of weapons and armour in the Abyss (tracker #964).
//!
//! NOT RETAIL. A player's suggestion (#964, 2026-12-29): "add more crafting/smithing
//! material rewards while playing the abyss, and remove weapons and armor from the
//! reward system ... Smithing materials should be character level based with a cap on
//! what materials can be generated around floor 75 or 80 of the abyss." HauDrauf, who
//! decides reversible common-good rules, approved it on his moderator board (item 48,
//! "Abgrund"), except the silver-chest part of the same suggestion.
//!
//! WHERE WEAPONS AND ARMOUR ENTERED THE ABYSS, and what replaces them:
//!
//! * The rung-260 gauge reward ([`crate::features::abyss_rewards`]) was one piece of
//!   retail's armour. It now pays one smithing-material stack of
//!   [`RUNG_STACK`] — the size #388 gives every crafting material in the Abyss's
//!   `/end` package — before #438's sizes (Dragon Bone and Scale 1-7 from level 45).
//! * Abyss corpses on floors that roll retail's general enemy table (871c2e9b) drop a
//!   weapon, a piece of armour or a shield now and then (~0.8% of floors). Each such
//!   piece becomes one smithing-material stack in the same corpse, sized like every
//!   other corpse material (#388's 5, 10 or 20, then #438).
//!
//! Jewellery is neither weapon nor armour and stays ([`REPLACED_ITEM_TYPES`]).
//! Chests (Wooden at rung 50, Golden at 360 and every third rung past 650) are left
//! as they are: their contents come from the treasury chest tables every chest in
//! the game shares, and a chest does not remember where it came from. Enchanting and
//! potion materials, soul gems, gold and the `/end` package do not move.
//!
//! WHICH MATERIAL. Retail's own dungeon enemy table (871c2e9b) at the material level
//! ([`material_level`]), smithing materials only ([`SMITHING_MATERIALS`]), each
//! weighed by how often retail paid it — the same level window the #383 bonus uses
//! ([`crate::util::dungeon::retail_table_stacks_near_level`]). Nothing is invented: a
//! level-20 character draws the Iron, Steel, Leather and Silver retail paid at 20; a
//! level-30 one Orichalcum, Dwarven and Quicksilver; from 60 retail paid only Dragon
//! Bone and Dragon Scale.
//!
//! THE CAP. The material level is the character's loot level (#432: level 100 from
//! 45), capped at [`MATERIAL_LEVEL_CAP`] = 80. A run's floors up to its starting
//! level have enemies of exactly the floor's level (`slice_difficulty`), so floor 80
//! is level 80: the Abyss never pays a smithing material above what floor 80 does.
//! Retail's table pays the same two dragon materials from 60 to 100, so today the cap
//! changes nothing at 81-100; lowering it (to 55, say) is what would keep the dragon
//! materials out.
//!
//! REVERT: set [`ENABLED`] to `false`. Every draw here is on its own seeded stream,
//! so nothing else a run pays moves either way.

use std::collections::HashMap;

use uuid::Uuid;

use crate::economy::RewardGrant;
use crate::features::store_bundles::mix;
use crate::game_data::GameData;
use crate::user_data::{DungeonGeneratedData, LootTableResult};
use crate::util::dungeon::BonusCandidate;

/// Whether #964 applies. `false` restores the Abyss's weapons and armour exactly.
pub const ENABLED: bool = true;

thread_local! {
    static SWITCHED_OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn enabled() -> bool {
    ENABLED && !SWITCHED_OFF.with(|off| off.get())
}

/// Runs `f` with #964 switched off on this thread, as `ENABLED = false` would. For
/// tests that pin what the Abyss paid before #964 (the precedent of #438's and
/// #490's "blind" digests).
pub fn without<R>(f: impl FnOnce() -> R) -> R {
    let was = SWITCHED_OFF.with(|off| off.replace(true));
    let out = f();
    SWITCHED_OFF.with(|off| off.set(was));
    out
}

/// The highest level a smithing material is drawn at (#964: "a cap on what
/// materials can be generated around floor 75 or 80"; 80 chosen). Floor 80 of a run
/// is enemy level 80 (`slice_difficulty`: floor = level up to the run's start level).
pub const MATERIAL_LEVEL_CAP: i64 = 80;

/// Item template types replaced: weapon (2), armour (3), shield (9) — the game data's
/// `items_template[].type`. Jewellery (ring 10, necklace 11) is kept.
pub const REPLACED_ITEM_TYPES: [u64; 3] = [2, 3, 9];

/// The size of the smithing stack that replaces the rung-260 gear: the Abyss `/end`
/// package's material size under #388
/// ([`crate::features::beginner_economy::ABYSS_END_MATERIAL_STACK`]). #438 then pays
/// Dragon Bone and Dragon Scale 1-7 from level 45, as it does everywhere.
pub const RUNG_STACK: u64 = crate::features::beginner_economy::ABYSS_END_MATERIAL_STACK;

/// Every material the APK tags "Smithing Material" (`bf7064f2…`): ingots, hides,
/// chitin, Daedra Heart, Dragon Bone and Dragon Scale.
pub const SMITHING_MATERIALS: [Uuid; 19] = [
    Uuid::from_u128(0x51f7612f_a797_4417_8a92_493b0aae7f45), // Animal Hide
    Uuid::from_u128(0x55e82826_2d68_469c_8870_753665ca62cd), // Iron Bar
    Uuid::from_u128(0x92b77b2f_bd33_469f_8aad_8a228b9537eb), // Brass
    Uuid::from_u128(0x9d9732a5_cd1c_4a93_8755_0bf92ee65d64), // Leather
    Uuid::from_u128(0xb81952e0_c3c8_4a5c_92c0_8215d3eb71af), // Steel Ingot
    Uuid::from_u128(0xb604fd80_25b0_4bfb_8cc3_aad05bef96c0), // Scrib Chitin
    Uuid::from_u128(0xb74a5c55_a687_4604_aa59_ba3ddfddcd2a), // Silver Ingot
    Uuid::from_u128(0x74f091b5_fd88_464b_a98a_f60a5e8a0f25), // Orichalcum Ingot
    Uuid::from_u128(0x71bb8562_07ad_4f18_855a_96f9156b8e6b), // Gold Ingot
    Uuid::from_u128(0xf11fb90b_b441_4d72_a33f_50d14d3d6778), // Dwarven Ingot
    Uuid::from_u128(0x4312b0ed_e397_4815_9693_a511ecda71de), // Moonstone Ore
    Uuid::from_u128(0xe80bee76_f92c_4005_9eff_20d1e8c64d24), // Quicksilver Ingot
    Uuid::from_u128(0x85ed5500_3581_4699_8095_4b5ff6514355), // Malachite Ingot
    Uuid::from_u128(0x8ef9f10c_3c46_492c_9a00_29fd1626d85e), // Chaurus Chitin
    Uuid::from_u128(0x75112030_b248_49b0_9c70_0da8dea150d1), // Ebony Ingot
    Uuid::from_u128(0xba9fe442_2cf8_48a8_9416_6d91c2a00cab), // Stalhrim Ingot
    Uuid::from_u128(0xf9181a67_b094_4c37_a145_ced9dfe610d6), // Daedra Heart
    Uuid::from_u128(0x34ddfe0e_5119_4e52_8eef_a77b6bc810a7), // Dragon Scale
    Uuid::from_u128(0xd523932f_8c7f_4192_9112_5dbd60883c2b), // Dragon Bone
];

/// Whether `id` is one of the [`SMITHING_MATERIALS`].
pub fn is_smithing_material(id: &Uuid) -> bool {
    SMITHING_MATERIALS.contains(id)
}

/// The level a character of `character_level` draws smithing materials at: its loot
/// level (#432: 100 from 45), capped at [`MATERIAL_LEVEL_CAP`].
pub fn material_level(character_level: i64) -> i64 {
    crate::features::loot_level::effective_loot_level(character_level).clamp(1, MATERIAL_LEVEL_CAP)
}

/// The smithing stacks retail's table paid near `material_level` (already capped),
/// as (item, quantity, times observed).
fn candidates_at(material_level: i64) -> &'static [BonusCandidate] {
    static BY_LEVEL: std::sync::OnceLock<Vec<Vec<BonusCandidate>>> = std::sync::OnceLock::new();
    let table = BY_LEVEL.get_or_init(|| {
        (0..=MATERIAL_LEVEL_CAP)
            .map(|level| {
                let mut c = crate::util::dungeon::retail_table_stacks_near_level(
                    level.max(1),
                    is_smithing_material,
                );
                c.sort();
                c
            })
            .collect()
    });
    &table[material_level.clamp(1, MATERIAL_LEVEL_CAP) as usize]
}

/// The smithing materials a character of `character_level` can draw, each with its
/// total weight. For tests and diagnostics.
pub fn candidate_materials(character_level: i64) -> Vec<(Uuid, u64)> {
    let mut out: Vec<(Uuid, u64)> = Vec::new();
    for (item, _, n) in candidates_at(material_level(character_level)) {
        match out.iter_mut().find(|(i, _)| i == item) {
            Some(entry) => entry.1 += n,
            None => out.push((*item, *n)),
        }
    }
    out
}

/// One smithing material for a character of `character_level`, drawn from `seed`,
/// weighed by how often retail's table paid it at the material level. The quantity
/// is the caller's to set.
pub fn draw_material(character_level: i64, seed: u64) -> Option<Uuid> {
    let candidates = candidates_at(material_level(character_level));
    let total: u64 = candidates.iter().map(|c| c.2).sum();
    if total == 0 {
        return None;
    }
    let mut pick = mix(seed ^ 0x0964_5317_4A11_0964) % total;
    for (item, _, n) in candidates {
        if pick < *n {
            return Some(*item);
        }
        pick -= n;
    }
    candidates.last().map(|c| c.0)
}

/// A gauge rung's reward under #964: every piece of gear it grants becomes one
/// smithing stack of [`RUNG_STACK`]. Rungs grant gear only at 260 (retail armour), so
/// every rung item is replaced; a test holds the corpus to weapons and armour.
/// `seed` is the rung's own draw seed, so advertising and paying agree.
pub fn pay_rung(grant: &mut RewardGrant, real_level: u64, seed: u64) {
    if !enabled() || grant.items.is_empty() {
        return;
    }
    let level = i64::try_from(real_level).unwrap_or(i64::MAX);
    for (ordinal, _) in std::mem::take(&mut grant.items).into_iter().enumerate() {
        if let Some(item) = draw_material(level, mix(seed ^ (ordinal as u64).rotate_left(40))) {
            *grant.stackable_items.entry(item).or_default() += RUNG_STACK;
        }
    }
}

/// Whether a template is a weapon, armour or shield ([`REPLACED_ITEM_TYPES`]).
pub fn is_replaced_gear(game_data: &GameData, template: &Uuid) -> bool {
    game_data
        .items_template
        .get(template)
        .is_some_and(|item| REPLACED_ITEM_TYPES.contains(&item.r#type))
}

/// One Abyss floor's corpse loot under #964: every weapon, armour piece or shield in
/// it becomes one smithing stack in the same loot result, sized as #388 sizes a
/// corpse material (5, 10 or 20). Run before #438's pass, which then sizes Dragon
/// Bone and Scale as it does every other corpse's. Seeded by the run and the corpse,
/// never by map order, so the served floor and the paid corpse agree.
pub fn pay_abyss_dungeon(
    data: &mut DungeonGeneratedData,
    game_data: &GameData,
    character_level: i64,
    run_seed: u64,
) {
    if !enabled() {
        return;
    }
    for (group, spawners) in &mut data.enemy_generated_data {
        for (a, enemies) in spawners.iter_mut().enumerate() {
            for (b, enemy) in enemies.iter_mut().enumerate() {
                let corpse = mix(run_seed
                    ^ (group.as_u128() as u64)
                    ^ ((group.as_u128() >> 64) as u64).rotate_left(7)
                    ^ ((a as u64) << 32)
                    ^ b as u64);
                replace_in(
                    &mut enemy.spawn_group_loot,
                    game_data,
                    character_level,
                    corpse,
                );
                for (table, loot) in &mut enemy.loot_table_loot {
                    replace_in(
                        loot,
                        game_data,
                        character_level,
                        corpse ^ (table.as_u128() as u64).rotate_left(21),
                    );
                }
            }
        }
    }
}

fn replace_in(loot: &mut LootTableResult, game_data: &GameData, level: i64, seed: u64) {
    let mut gear: Vec<(Uuid, Uuid)> = loot
        .item
        .0
        .iter()
        .filter(|(_, item)| is_replaced_gear(game_data, &item.item_template_id))
        .map(|(id, item)| (*id, item.item_template_id))
        .collect();
    gear.sort_unstable();
    let mut added: HashMap<Uuid, u64> = HashMap::new();
    for (instance, template) in gear {
        loot.item.0.remove(&instance);
        let seed = mix(seed ^ (template.as_u128() as u64) ^ (instance.as_u128() as u64));
        if let Some(material) = draw_material(level, seed) {
            let qty = crate::features::beginner_economy::material_stack(seed, &material);
            *added.entry(material).or_default() += qty;
        }
    }
    for (material, qty) in added {
        *loot.stackable_items.entry(material).or_default() += qty;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tier(id: &Uuid) -> usize {
        SMITHING_MATERIALS.iter().position(|m| m == id).unwrap()
    }

    /// The cap: a level-45..150 character (paid as 100, #432) draws at 80, and
    /// anything below 80 draws at its own level.
    #[test]
    fn the_material_level_follows_the_character_and_stops_at_80() {
        assert_eq!(material_level(1), 1);
        assert_eq!(material_level(20), 20);
        assert_eq!(material_level(44), 44);
        for level in [45, 50, 63, 80, 100, 150] {
            assert_eq!(material_level(level), MATERIAL_LEVEL_CAP, "level {level}");
        }
        assert_eq!(MATERIAL_LEVEL_CAP, 80);
    }

    /// Level scaling: only smithing materials, and they climb with the level — a
    /// level-5 character draws hide and iron, a level-30 one no hide or iron, the
    /// cap only dragon materials.
    #[test]
    fn smithing_materials_scale_with_the_character_level() {
        for level in [1, 5, 10, 20, 30, 40, 44, 45, 50, 100] {
            let c = candidate_materials(level);
            assert!(!c.is_empty(), "level {level}: no smithing material at all");
            assert!(
                c.iter().all(|(m, _)| is_smithing_material(m)),
                "level {level}"
            );
        }
        let mean_tier = |level: i64| {
            let c = candidate_materials(level);
            let total: u64 = c.iter().map(|x| x.1).sum();
            c.iter()
                .map(|(m, n)| tier(m) as f64 * *n as f64)
                .sum::<f64>()
                / total as f64
        };
        assert!(mean_tier(5) < mean_tier(20));
        assert!(mean_tier(20) < mean_tier(35));
        assert!(mean_tier(35) < mean_tier(50));
        let hide_or_iron = [SMITHING_MATERIALS[0], SMITHING_MATERIALS[1]];
        let low = candidate_materials(5);
        assert!(low.iter().any(|(m, _)| hide_or_iron.contains(m)));
        let top = candidate_materials(100);
        assert!(top.iter().all(|(m, _)| tier(m) >= 17), "{top:?}");
    }

    /// The cap holds: nothing above what level 80 draws, at any character level.
    #[test]
    fn no_character_draws_above_the_floor_80_materials() {
        let at_cap: Vec<Uuid> = candidate_materials(MATERIAL_LEVEL_CAP)
            .into_iter()
            .map(|(m, _)| m)
            .collect();
        for level in [45, 80, 81, 100, 149] {
            for seed in 0..2_000u64 {
                let m = draw_material(level, seed).unwrap();
                assert!(at_cap.contains(&m), "level {level}: {m}");
            }
        }
    }

    /// A rung's gear becomes one smithing stack of [`RUNG_STACK`], no item left.
    #[test]
    fn a_gear_rung_pays_a_smithing_stack_instead() {
        for level in [7u64, 20, 40, 50, 100] {
            for run_seed in 0..50i64 {
                let grant =
                    crate::features::abyss_rewards::future_reward_for_rung(260, level, run_seed)
                        .unwrap();
                assert!(grant.items.is_empty(), "level {level}: gear still paid");
                let smithing: Vec<_> = grant
                    .stackable_items
                    .iter()
                    .filter(|(id, _)| is_smithing_material(id))
                    .collect();
                assert_eq!(
                    smithing.len(),
                    1,
                    "level {level}: {:?}",
                    grant.stackable_items
                );
                let (id, qty) = smithing[0];
                assert!(*qty > 0);
                if level < 45 {
                    assert_eq!(*qty, RUNG_STACK);
                }
                // Advertised and paid are the same draw.
                let again =
                    crate::features::abyss_rewards::future_reward_for_rung(260, level, run_seed)
                        .unwrap();
                assert_eq!(again.stackable_items.get(id), Some(qty));
            }
        }
    }

    fn game_data() -> GameData {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../deploy/static/parsed.json");
        serde_json::from_str(&std::fs::read_to_string(path).expect("read parsed.json"))
            .expect("parse game data")
    }

    /// Every dungeon an Abyss run can serve: the fixed floors, retail's deep-floor
    /// slice table and the older random pool.
    fn abyss_dungeons() -> Vec<Uuid> {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../deploy/static/abyss.json");
        let abyss: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).expect("read abyss.json"))
                .expect("parse abyss.json");
        let mut ids: Vec<Uuid> = abyss["fixedSlices"]
            .as_array()
            .into_iter()
            .chain(abyss["abyssSlices"].as_array())
            .flatten()
            .filter_map(|s| s["dungeonSettingsId"].as_str())
            .chain(
                abyss["randomPool"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|s| s.as_str()),
            )
            .filter_map(|s| Uuid::parse_str(s).ok())
            .collect();
        ids.sort();
        ids.dedup();
        ids
    }

    fn gear_and_smithing(data: &DungeonGeneratedData, game_data: &GameData) -> (usize, u64) {
        let (mut gear, mut smithing) = (0, 0);
        for enemy in data.enemy_generated_data.values().flatten().flatten() {
            let loot = enemy.merged_loot_table();
            gear += loot
                .item
                .0
                .values()
                .filter(|i| is_replaced_gear(game_data, &i.item_template_id))
                .count();
            smithing += loot
                .stackable_items
                .iter()
                .filter(|(id, _)| is_smithing_material(id))
                .map(|(_, q)| *q)
                .sum::<u64>();
        }
        (gear, smithing)
    }

    fn jewellery(data: &DungeonGeneratedData, game_data: &GameData) -> usize {
        data.enemy_generated_data
            .values()
            .flatten()
            .flatten()
            .flat_map(|e| e.merged_loot_table().item.0.into_values())
            .filter(|i| !is_replaced_gear(game_data, &i.item_template_id))
            .count()
    }

    /// No Abyss corpse drops a weapon, armour piece or shield any more. The
    /// control: the same floors and seeds without a character level (retail's loot
    /// alone, which #964 does not touch) still drop gear, so the probe can see it.
    /// Low-level shallow, level-50 mid and level-100 deep-floor (149) runs.
    #[test]
    fn abyss_corpses_drop_no_weapon_or_armour() {
        let game_data = game_data();
        let dungeons = abyss_dungeons();
        assert!(
            dungeons.len() > 100,
            "only {} Abyss dungeons",
            dungeons.len()
        );
        let (mut control_gear, mut gear) = (0, 0);
        for dungeon in &dungeons {
            for seed in 0..20u64 {
                for (enemy_level, level) in [(20i64, 20i64), (63, 50), (149, 100)] {
                    let run_seed = seed.wrapping_mul(7919);
                    let Some(retail) = crate::util::dungeon::generate_for_abyss_floor(
                        &game_data,
                        dungeon,
                        run_seed,
                        enemy_level,
                        None,
                    ) else {
                        continue;
                    };
                    let paid = crate::util::dungeon::generate_for_abyss_floor(
                        &game_data,
                        dungeon,
                        run_seed,
                        enemy_level,
                        Some(level),
                    )
                    .unwrap();
                    control_gear += gear_and_smithing(&retail, &game_data).0;
                    gear += gear_and_smithing(&paid, &game_data).0;
                    // Jewellery stays.
                    assert_eq!(jewellery(&retail, &game_data), jewellery(&paid, &game_data));
                }
            }
        }
        assert!(
            control_gear > 0,
            "the control dropped no gear: the probe is blind"
        );
        assert_eq!(
            gear, 0,
            "{gear} weapons/armour still dropped (control {control_gear})"
        );
    }

    /// The replacement on one corpse: the gear goes, smithing material at the
    /// character's (capped) level comes, and the floor is the same every time it is
    /// built, so the served floor and the paid corpse agree.
    #[test]
    fn a_replaced_corpse_holds_a_capped_smithing_stack_and_is_stable() {
        let game_data = game_data();
        let at_cap: Vec<Uuid> = candidate_materials(MATERIAL_LEVEL_CAP)
            .into_iter()
            .map(|(m, _)| m)
            .collect();
        let mut checked = 0;
        for dungeon in abyss_dungeons() {
            for seed in 0..20u64 {
                let run_seed = seed.wrapping_mul(7919);
                let Some(retail) = crate::util::dungeon::generate_for_abyss_floor(
                    &game_data, &dungeon, run_seed, 20, None,
                ) else {
                    continue;
                };
                let retail_smithing = gear_and_smithing(&retail, &game_data);
                if retail_smithing.0 == 0 {
                    continue;
                }
                for level in [20i64, 100] {
                    let build = || {
                        crate::util::dungeon::generate_for_abyss_floor(
                            &game_data,
                            &dungeon,
                            run_seed,
                            20,
                            Some(level),
                        )
                        .unwrap()
                    };
                    let (a, b) = (build(), build());
                    assert_eq!(
                        serde_json::to_value(&a).unwrap(),
                        serde_json::to_value(&b).unwrap()
                    );
                    let (gear, smithing) = gear_and_smithing(&a, &game_data);
                    assert_eq!(gear, 0);
                    assert!(smithing > 0, "level {level}: the gear left nothing behind");
                    if level == 100 {
                        // What the replacement itself added, on retail's floor alone
                        // (the corpse's own loot and the #383 bonus may hold lower
                        // materials, which #964 does not touch).
                        let mut replaced = retail.clone();
                        pay_abyss_dungeon(&mut replaced, &game_data, level, run_seed);
                        let totals = |d: &DungeonGeneratedData| {
                            let mut t: HashMap<Uuid, u64> = HashMap::new();
                            for e in d.enemy_generated_data.values().flatten().flatten() {
                                for (id, q) in e.merged_loot_table().stackable_items {
                                    *t.entry(id).or_default() += q;
                                }
                            }
                            t
                        };
                        let (before, after) = (totals(&retail), totals(&replaced));
                        let mut added = 0;
                        for (id, q) in &after {
                            if *q > before.get(id).copied().unwrap_or(0) {
                                assert!(at_cap.contains(id), "level 100 drew {id}");
                                added += 1;
                            }
                        }
                        assert!(added > 0);
                    }
                    checked += 1;
                }
            }
        }
        assert!(checked > 0, "no corpse with gear found to replace");
    }
}
