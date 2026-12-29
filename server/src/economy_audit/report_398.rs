//! Report #398 — "from level 49 there should be no difference to level 100" —
//! and #432, which moved it to 45.
//!
//! HauDrauf (2026-10-16): Gold chests at 45-48 paid low-value items; "from level 49,
//! is everything at the highest level? From then on there should be no difference
//! to level 100." His standing rule: Blades is done at 45, complete by 50, many
//! stopped at 49, so everything must be obtainable by 49.
//!
//! HauDrauf (#432, 2026-10-26): "No more differences between levels 45 and 100,
//! except in events with fixed rewards."
//!
//! Every level-keyed loot and reward source now rolls a level 45+ character as a
//! level-100 one ([`blades_lib::features::loot_level`]). These tests pin both halves:
//!
//! * BELOW 45 NOTHING MOVED. [`levels_below_45_are_unchanged`] hashes every source
//!   at levels 1-44 through the production paths; the digests were taken on
//!   fork/main (54cfbccb) before #432.
//! * FROM 45 EVERY SOURCE IS LEVEL 100'S. For levels 45, 46, 48, 49, 60 and 80
//!   against 100, with the same seeds: chests (treasury, daily, gift, store, Abyss
//!   rung, dungeon), enemy and container loot (story quests, events, jobs, the Abyss
//!   bonus), job gold, daily rewards and the Abyss `/end` and rungs. Enemy levels
//!   and XP are asserted UNCHANGED alongside.
//! * EXCEPT AN EVENT'S FIXED REWARDS (milestones, final reward), which keep #398's
//!   49: level 100's from 49 ([`event_rewards_from_49_are_level_100s`]), unchanged
//!   at 45-48 ([`event_fixed_rewards_at_45_to_48_are_unchanged`]).
//! * AND EVENT SOUL GEMS AT 45-60, which stay Grand
//!   ([`blades_lib::features::loot_level::EVENT_GRAND_SOUL_GEM_LEVELS`], HauDrauf
//!   2026-10-16): level 100's event rewards and event-dungeon loot with every
//!   Glorious and Transcendent gem paid as Grand. Pinned at 45-60 (rewards 49-60)
//!   against 61 and 100.
//!
//! `part_a` (ignored) prints the report's numbers: `cargo test -p server
//! report_398::part_a -- --ignored --nocapture`.

use std::collections::{BTreeMap, HashMap, HashSet};

use blades_lib::economy::RewardGrant;
use blades_lib::features::loot_level::{
    GRAND_SOUL_GEM, SOUL_GEMS_ABOVE_GRAND, cap_event_dungeon_soul_gems, cap_event_soul_gems,
    effective_loot_level, effective_loot_level_u64,
};
use blades_lib::features::{abyss_rewards, chests, store_bundles};
use blades_lib::static_data::QuestLevelScaling;
use blades_lib::user_data::DungeonGeneratedData;
use serde_json::Value;
use uuid::Uuid;

use super::Ctx;
use crate::quest::jobs_gen;

fn fnv(h: &mut u64, s: &str) {
    for b in s.as_bytes() {
        *h ^= *b as u64;
        *h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
}

/// `to_value` sorts every map, so equal content hashes equal.
fn digest_of<T: serde::Serialize>(h: &mut u64, t: &T) {
    fnv(h, &serde_json::to_value(t).unwrap().to_string());
}

const FNV0: u64 = 0xcbf2_9ce4_8422_2325;

fn gd() -> blades_lib::game_data::GameData {
    super::read("deploy/static/parsed.json")
}

fn job_pools() -> Value {
    super::read("deploy/static/job_pools.json")
}

const BOUNDARY: u64 = 1_792_022_400;
const NOW: u64 = 1_792_030_000;

fn board(pools: &Value, ch: u128, level: u16) -> Vec<Value> {
    jobs_gen::generate(
        pools,
        Uuid::from_u128(0x398_0000 + ch),
        level,
        ch as i64,
        BOUNDARY,
        NOW,
    )
    .0
}

/// A job's dungeon, as `/quests` stores and serves it for a character of `level`.
fn job_dungeon(
    gd: &blades_lib::game_data::GameData,
    pools: &Value,
    job: &Value,
    level: u16,
) -> Option<DungeonGeneratedData> {
    jobs_gen::generated_data_for_job_capped(
        gd,
        job,
        &crate::quest::shipped_scaling(),
        jobs_gen::loot_shift_for(pools, job, level),
        blades_lib::features::loot_level::gear_cap(i64::from(level)),
    )
}

/// An event dungeon run, as `/enter` generates it for a character of `level`.
fn event_dungeon(
    gd: &blades_lib::game_data::GameData,
    scaling: &QuestLevelScaling,
    dungeon: &Uuid,
    seed: u64,
    level: i64,
) -> Option<DungeonGeneratedData> {
    blades_lib::util::quest::generate_for_event_dungeon_for_character(
        gd,
        dungeon,
        Some(seed),
        scaling.enemy_level(level),
        scaling,
        level,
    )
}

fn event_dungeons(ctx: &Ctx, gd: &blades_lib::game_data::GameData) -> Vec<Uuid> {
    let mut ids: Vec<&Uuid> = ctx.sd.event_quests.templates.keys().collect();
    ids.sort();
    ids.into_iter()
        .filter_map(|id| {
            gd.quests
                .get(id)
                .and_then(|q| q.dungeon_info.as_ref())
                .map(|d| d.dungeon_uuid)
        })
        .collect()
}

/// Everything a dungeon PAYS — corpse, container and chest — without the enemies'
/// levels and XP, which must not move.
fn loot_of(d: &DungeonGeneratedData) -> Value {
    let mut v = serde_json::to_value(d).unwrap();
    for spawners in v["enemyGeneratedData"]
        .as_object_mut()
        .into_iter()
        .flat_map(|m| m.values_mut())
    {
        for enemies in spawners.as_array_mut().into_iter().flatten() {
            for e in enemies.as_array_mut().into_iter().flatten() {
                let e = e.as_object_mut().unwrap();
                e.remove("enemyLevel");
                e.remove("givenXP");
            }
        }
    }
    v
}

/// Every enemy's (level, XP), in a canonical order.
fn enemy_levels(d: &DungeonGeneratedData) -> Vec<(String, i64, u64)> {
    let mut out: Vec<(String, i64, u64)> = d
        .enemy_generated_data
        .iter()
        .flat_map(|(g, s)| {
            s.iter().enumerate().flat_map(move |(i, es)| {
                es.iter()
                    .enumerate()
                    .map(move |(j, e)| (format!("{g}:{i}:{j}"), e.enemy_level, e.given_xp))
            })
        })
        .collect();
    out.sort();
    out
}

// ---------------------------------------------------------------------------
// Below 49: unchanged
// ---------------------------------------------------------------------------

/// Digests of every source at `levels` through today's production paths, in the
/// order [`levels_below_45_are_unchanged`] pins them.
fn digests(levels: std::ops::RangeInclusive<i64>) -> Vec<(&'static str, u64)> {
    let ctx = Ctx::load();
    let gd = gd();
    let scaling = crate::quest::shipped_scaling();
    let mut got: Vec<(&'static str, u64)> = Vec::new();

    let mut h = FNV0;
    let mut ids: Vec<&Uuid> = ctx.sd.event_quests.templates.keys().collect();
    ids.sort();
    for l in levels.clone() {
        for id in &ids {
            let t = &ctx.sd.event_quests.templates[*id];
            digest_of(&mut h, &t.rewards_for_level(l));
            digest_of(&mut h, &t.final_reward_for_level(l));
        }
    }
    got.push(("events", h));

    let mut h = FNV0;
    for l in levels.clone() {
        for d in &ctx.sd.daily_rewards {
            digest_of(&mut h, &d.daily_reward_for_level(l as u16));
        }
    }
    got.push(("daily", h));

    let mut h = FNV0;
    for l in levels.clone() {
        for seed in 0..6i64 {
            for score in [20.0, 40.0, 80.0, 200.0, 700.0] {
                digest_of(
                    &mut h,
                    &abyss_rewards::end_package(score, l as u64, seed * 7919),
                );
                digest_of(
                    &mut h,
                    &abyss_rewards::next_future_reward(score, l as u64, seed * 7919),
                );
            }
            for rung in abyss_rewards::ABYSS_LADDER {
                digest_of(
                    &mut h,
                    &abyss_rewards::future_reward_for_rung(rung, l as u64, seed * 7919),
                );
            }
        }
    }
    got.push(("abyss_rewards", h));

    let mut dungeons: Vec<&Uuid> = gd.dungeons.keys().collect();
    dungeons.sort();
    let mut h = FNV0;
    for l in levels.clone() {
        for d in dungeons.iter().step_by(17) {
            digest_of(
                &mut h,
                &blades_lib::util::dungeon::generate_for_abyss_floor(&gd, d, 4242, 60, Some(l)),
            );
        }
    }
    got.push(("abyss_floor", h));

    let mut quests: Vec<&Uuid> = gd.quests.keys().collect();
    quests.sort();
    let mut h = FNV0;
    for l in levels.clone() {
        for q in quests.iter().step_by(5) {
            let r = blades_lib::util::quest::generate_quest_data(&gd, **q, l, &scaling).ok();
            digest_of(
                &mut h,
                &r.map(|(q, d)| (serde_json::to_value(q).unwrap(), d)),
            );
        }
    }
    got.push(("quests", h));

    let mut h = FNV0;
    for l in levels.clone() {
        for id in ids.iter().step_by(3) {
            let Some(dungeon) = gd
                .quests
                .get(*id)
                .and_then(|q| q.dungeon_info.as_ref())
                .map(|d| d.dungeon_uuid)
            else {
                continue;
            };
            digest_of(&mut h, &event_dungeon(&gd, &scaling, &dungeon, 99, l));
        }
    }
    got.push(("event_dungeons", h));

    let pools = job_pools();
    let mut h = FNV0;
    for l in levels.clone() {
        for ch in 0..3u128 {
            let jobs = board(&pools, ch, l as u16);
            digest_of(&mut h, &jobs);
            for j in &jobs {
                digest_of(&mut h, &job_dungeon(&gd, &pools, j, l as u16));
            }
        }
    }
    got.push(("jobs", h));

    let treasury = Some(&ctx.sd.chest_loots);
    let mut h = FNV0;
    for l in levels.clone() {
        for (p, _) in super::STORE_CHESTS {
            for n in 0..20u64 {
                digest_of(
                    &mut h,
                    &store_bundles::roll_store_chest(
                        &Uuid::from_u128(p),
                        l as u64,
                        n,
                        &HashSet::new(),
                        treasury,
                    ),
                );
            }
        }
    }
    got.push(("store", h));

    let mut h = FNV0;
    for l in levels {
        for tier in [-1i64, 1, 2, 3, 4, 5] {
            for n in 0..10u64 {
                let key = format!("k:{tier}:{l}:{n}");
                digest_of(
                    &mut h,
                    &chests::roll_loot_for_opener(
                        &ctx.sd.chest_loots,
                        tier,
                        l as u64,
                        &key,
                        &HashSet::new(),
                        l,
                    ),
                );
            }
        }
    }
    got.push(("treasury", h));

    got
}

/// The event milestones and final rewards of every template at `levels`.
fn event_fixed_rewards_digest(ctx: &Ctx, levels: std::ops::RangeInclusive<i64>) -> u64 {
    let mut h = FNV0;
    let mut ids: Vec<&Uuid> = ctx.sd.event_quests.templates.keys().collect();
    ids.sort();
    for l in levels {
        for id in &ids {
            let t = &ctx.sd.event_quests.templates[*id];
            digest_of(&mut h, &t.rewards_for_level(l));
            digest_of(&mut h, &t.final_reward_for_level(l));
        }
    }
    h
}

/// Every source at levels 1-44 is what it was before #432 moved the paid-as-100
/// threshold from 49 to 45.
///
/// RE-PINNED FOR #432 (HauDrauf, 2026-10-26: "No more differences between levels
/// 45 and 100, except in events with fixed rewards"). Until then this test hashed
/// levels 1-48 against fork/main 6933e04c (before #398), re-pinned through #388,
/// #404, #407, #421, #424 and #429. 45-48 now pay as level 100 on purpose, so the
/// range is 1-44 and these digests were printed by [`digests`] on fork/main
/// 54cfbccb, BEFORE the #432 change: nothing below 45 moved. 45-48 are pinned by the
/// level-100 tests below, and an event's fixed rewards at 45-48 by
/// [`event_fixed_rewards_at_45_to_48_are_unchanged`].
#[test]
fn levels_below_45_are_unchanged() {
    assert_eq!(
        // Pinned before #964 (Abyss gear paid as smithing materials) and board item
        // 48's Elevated `/end` gem at 39-44, so with both off.
        blades_lib::features::abyss_smithing::without(|| {
            blades_lib::features::abyss_rewards::without_end_gem_chest_parity(|| digests(1..=44))
        }),
        PINNED_BELOW_45.to_vec(),
        "a source moved for a character below level 45"
    );
}

const PINNED_BELOW_45: [(&str, u64); 9] = [
    // #672 re-pins events (2026-11-29): EQ30, EQ38, EQ40, EQ41 and EQ42 pay the
    // legendary Sigil ladder and EQ28 the rare one, per their APK rarity, instead of
    // the uncommon ladder they were copied with. Only Sigil counts moved; every
    // other source's digest is unchanged (was 0x5d87_480d_30be_15bb).
    ("events", 0xac4e_c016_29af_08f2),
    ("daily", 0x9383_a385_9613_ac82),
    ("abyss_rewards", 0x6978_dbed_683e_0aee),
    ("abyss_floor", 0xbda8_123f_7ab4_feb4),
    // #461 (HauDrauf, 2026-11-04) re-pins quests and event_dungeons in the 2026-11-14b
    // batch: the seven enchanting ingredients drop equally often in quest, job and
    // event loot at every level.
    // #521 re-pins quests (2026-11-15): the digest covers the whole quest body, and
    // an accepted gated quest now lists only its prerequisite-free objectives (was
    // 0x38d2_54b3_fb43_9c3e). Rewards and dungeon data are untouched.
    // #564 re-pins quests (2026-11-19): the DS02 "Scorched Earth", BQ203 and BQ204
    // key-holders now carry the DoorKey retail gave them (was 0xdec4_7c84_7bae_6360).
    // #675 re-pins quests, event_dungeons, jobs, store and treasury (2026-11-29): no
    // source pays a character below 45 gear above its level. Only a draw that paid
    // over-level gear moved: an enemy result is swapped for a fitting gear result
    // of its table, a chest or store slot for a fitting piece; everything else is
    // the same draw (the cap is not part of any seed). This file's job and
    // treasury digests now go through the capped production paths
    // (`generated_data_for_job_capped`, `roll_loot_for_opener`). Were quests
    // 0xb4cf_a26d_1bfa_389a, event_dungeons 0xa38a_4214_0438_3fdf, jobs
    // 0xc175_8e7b_a846_24ee, store 0x46d6_4f30_3642_1ea7, treasury
    // 0xa1c5_590f_12ec_5edf.
    ("quests", 0x1f91_ed35_899a_90d0),
    ("event_dungeons", 0x1943_4ca0_aae4_9fed),
    // #431 re-pins jobs in the 2026-11-10 batch: a Duel's champion is +8 over the
    // job and capped at 70 (was 0x1455_a9aa_6819_838d with a 4-8 delta).
    // #641 re-pins jobs (2026-11-27): a Duel's title and description now name the
    // champion in `duelBossId`. Diffed pre/post over levels 1-44: only those two
    // `dynamicElements[0]` names moved, in all 132 Duels; no other field of any job
    // or job dungeon changed (was 0xeba3_7100_b29b_cbc6).
    ("jobs", 0xa4f4_fc83_ac72_98db),
    ("store", 0xb538_1df3_c4e2_a821),
    ("treasury", 0xf60a_ff91_f27a_019f),
];

/// HauDrauf #432: "... except in events with fixed rewards". An event's milestones
/// and final reward at 45-48 are exactly what they were before #432 (their own
/// level's, every soul gem Grand by #388): the 45-48 digest printed on fork/main
/// 54cfbccb before the change. The 1-48 digest is also still the one this test
/// file pinned for #398's `levels_below_49_are_unchanged` (0x5351_4151_1ca6_22e9).
/// Both were re-pinned once since, for #672's Sigil ladders (see the constant).
#[test]
fn event_fixed_rewards_at_45_to_48_are_unchanged() {
    let ctx = Ctx::load();
    assert_eq!(
        event_fixed_rewards_digest(&ctx, 45..=48),
        PINNED_EVENT_FIXED_45_TO_48,
        "an event's fixed rewards moved at 45-48"
    );
    assert_eq!(
        event_fixed_rewards_digest(&ctx, 1..=48),
        0xeea0_8ae1_57bb_987e,
        "an event's fixed rewards moved below 49"
    );
}

// #672 re-pins (2026-11-29): six authored events' Sigil ladders now follow their APK
// rarity (was 0x6f1f_349b_ab8b_f2d3; the 1-48 digest was 0x5351_4151_1ca6_22e9).
const PINNED_EVENT_FIXED_45_TO_48: u64 = 0x541a_cf84_d6f5_21e5;

/// Prints the digests the two tests above pin: `cargo test -p server
/// report_398::print_digests -- --ignored --nocapture`.
#[test]
#[ignore]
fn print_digests() {
    let ctx = Ctx::load();
    for (k, v) in digests(1..=44) {
        println!("1-44 {k} {v:#018x}");
    }
    println!(
        "events 45-48 {:#018x}",
        event_fixed_rewards_digest(&ctx, 45..=48)
    );
    println!(
        "events 1-48 {:#018x}",
        event_fixed_rewards_digest(&ctx, 1..=48)
    );
}

// ---------------------------------------------------------------------------
// From 45: level 100's
// ---------------------------------------------------------------------------

/// Levels paid as 100. 45, 46 and 48 since #432 (HauDrauf, 2026-10-26); 49, 60 and
/// 80 since #398.
const PAID_AS_100: [i64; 6] = [45, 46, 48, 49, 60, 80];

/// Levels whose EVENT fixed rewards (milestones, final reward) are paid as 100:
/// still from 49 (#432: "except in events with fixed rewards").
const EVENT_FIXED_PAID_AS_100: [i64; 3] = [49, 60, 80];

/// Level 100's event rewards, with its soul gems paid as `level`'s
/// ([`cap_event_soul_gems`]: Grand at 49-60, untouched elsewhere).
fn event_rewards_at_100_for(
    tmpl: &blades_lib::static_data::EventQuestTemplate,
    level: i64,
) -> (Value, Value) {
    let mut milestones = tmpl.rewards_for_level(100);
    for r in &mut milestones {
        cap_event_soul_gems(&mut r.stackable_items, level);
    }
    let mut last = tmpl.final_reward_for_level(100);
    if let Some(r) = &mut last {
        cap_event_soul_gems(&mut r.stackable_items, level);
    }
    (
        serde_json::to_value(milestones).unwrap(),
        serde_json::to_value(last).unwrap(),
    )
}

/// Event milestones and final reward from 49 are level 100's, but for the soul
/// gems at 49-60, which are Grand (HauDrauf, 2026-10-16).
#[test]
fn event_rewards_from_49_are_level_100s() {
    let ctx = Ctx::load();
    for tmpl in ctx.sd.event_quests.templates.values() {
        for l in EVENT_FIXED_PAID_AS_100 {
            let (milestones, last) = event_rewards_at_100_for(tmpl, l);
            assert_eq!(
                serde_json::to_value(tmpl.rewards_for_level(l)).unwrap(),
                milestones,
                "{} milestones at {l}",
                tmpl.gld_quest_id
            );
            assert_eq!(
                serde_json::to_value(tmpl.final_reward_for_level(l)).unwrap(),
                last,
                "{} final at {l}",
                tmpl.gld_quest_id
            );
        }
    }
}

/// THE REPORT (HauDrauf #398, 2026-10-16): "At the end of events you get Grand
/// soul gems instead of Glorious. Within the events themselves you get Grand from
/// level 49." At 49, 55 and 60 every soul gem an event pays — milestones, final
/// reward, corpses and containers — is Grand, and at least one is (so the test
/// cannot pass on an event that pays none). 61 and 100 still pay Glorious, and
/// everything that is not a soul gem is level 100's at all five levels.
///
/// #432: an event DUNGEON at 45-48 is level 100's too, so it is pinned at 45 and 48
/// with the same rule; its fixed rewards are not (see
/// [`event_fixed_rewards_at_45_to_48_are_unchanged`]).
#[test]
fn event_soul_gems_at_45_to_60_are_grand_and_glorious_from_61() {
    let ctx = Ctx::load();
    let gd = gd();
    let scaling = crate::quest::shipped_scaling();
    let soul_gem = |id: &Uuid| ctx.name(id).starts_with("SoulGem");
    let gems_of = |v: &Value| -> BTreeMap<String, u64> {
        fn walk(v: &Value, out: &mut BTreeMap<String, u64>) {
            match v {
                Value::Object(m) => {
                    for (k, x) in m {
                        match (k.as_str(), x.as_object()) {
                            ("stackableItems", Some(o)) => o.iter().for_each(|(id, n)| {
                                *out.entry(id.clone()).or_default() += n.as_u64().unwrap_or(0)
                            }),
                            _ => walk(x, out),
                        }
                    }
                }
                Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
                _ => {}
            }
        }
        let mut all = BTreeMap::new();
        walk(v, &mut all);
        all.into_iter()
            .filter(|(id, _)| soul_gem(&id.parse().unwrap()))
            .collect()
    };
    let without_gems = |v: &Value| -> Value {
        fn strip(v: &mut Value, is_gem: &dyn Fn(&str) -> bool) {
            match v {
                Value::Object(m) => {
                    for (k, x) in m.iter_mut() {
                        match (k.as_str(), x.as_object_mut()) {
                            ("stackableItems", Some(o)) => o.retain(|id, _| !is_gem(id)),
                            _ => strip(x, is_gem),
                        }
                    }
                }
                Value::Array(a) => a.iter_mut().for_each(|x| strip(x, is_gem)),
                _ => {}
            }
        }
        let mut v = v.clone();
        strip(&mut v, &|id| id.parse().is_ok_and(|id| soul_gem(&id)));
        v
    };
    let grand = GRAND_SOUL_GEM.to_string();
    let glorious = SOUL_GEMS_ABOVE_GRAND[0].to_string();

    let rewards_at = |l: i64| -> Value {
        let mut ids: Vec<&Uuid> = ctx.sd.event_quests.templates.keys().collect();
        ids.sort();
        let t = |id: &Uuid| &ctx.sd.event_quests.templates[id];
        Value::Array(
            ids.iter()
                .map(|id| {
                    serde_json::json!([t(id).rewards_for_level(l), t(id).final_reward_for_level(l)])
                })
                .collect(),
        )
    };
    let dungeons_at = |l: i64| -> Value {
        let mut out = Vec::new();
        for dungeon in event_dungeons(&ctx, &gd) {
            for seed in [0u64, 7, 99] {
                out.extend(event_dungeon(&gd, &scaling, &dungeon, seed, l).map(|d| loot_of(&d)));
            }
        }
        Value::Array(out)
    };
    let (rewards_100, dungeons_100) = (rewards_at(100), dungeons_at(100));
    for (what, at_100, at, grand_levels) in [
        (
            "rewards",
            &rewards_100,
            &rewards_at as &dyn Fn(i64) -> Value,
            &[49i64, 55, 60][..],
        ),
        (
            "dungeons",
            &dungeons_100,
            &dungeons_at,
            &[45, 48, 49, 55, 60],
        ),
    ] {
        assert!(
            gems_of(at_100).contains_key(&glorious),
            "{what}: level 100 pays Glorious"
        );
        for &l in grand_levels {
            let v = at(l);
            let gems = gems_of(&v);
            assert!(
                gems.get(&grand).is_some_and(|n| *n > 0),
                "{what} at {l}: no Grand paid: {gems:?}"
            );
            assert_eq!(
                gems.keys().collect::<Vec<_>>(),
                vec![&grand],
                "{what} at {l}: only Grand, never Glorious"
            );
            assert_eq!(
                without_gems(&v),
                without_gems(at_100),
                "{what} at {l}: the rest is level 100's"
            );
        }
        for l in [61i64, 100] {
            let v = at(l);
            assert_eq!(
                gems_of(&v),
                gems_of(at_100),
                "{what} at {l}: level 100's gems, Glorious included"
            );
            assert_eq!(v, *at_100, "{what} at {l}: exactly level 100's");
        }
    }
}

#[test]
fn daily_rewards_from_45_are_level_100s() {
    let ctx = Ctx::load();
    for d in &ctx.sd.daily_rewards {
        for l in PAID_AS_100 {
            assert_eq!(
                serde_json::to_value(d.daily_reward_for_level(l as u16)).unwrap(),
                serde_json::to_value(d.daily_reward_for_level(100)).unwrap(),
            );
        }
        for l in [45u16, 49] {
            for chest in d.daily_reward_for_level(l).chests {
                assert_eq!(
                    chest.level, 100,
                    "a level-{l} daily chest is a level-100 chest"
                );
            }
        }
    }
}

/// No daily or event reward is worth less at 45-99 (49-99 before #432) than at the
/// character's own level: where level 100's pays less of the same thing, the
/// larger count is kept.
#[test]
fn no_daily_or_event_reward_is_worth_less_from_45() {
    let ctx = Ctx::load();
    let p = prices();
    let value = |r: &HashMap<Uuid, u64>| -> u64 {
        r.iter().map(|(id, n)| p.stackable_price(*id, *n)).sum()
    };
    let unmapped = |d: &blades_lib::features::daily_reward::DailyRewardDef, l: u16| -> u64 {
        // The tier a character of `l` was paid before #398.
        let tier = d
            .level_tiers
            .iter()
            .filter(|t| t.min_level <= l)
            .max_by_key(|t| t.min_level);
        value(
            &tier
                .map_or(&d.daily_reward, |t| &t.daily_reward)
                .stackable_items,
        )
    };
    for d in &ctx.sd.daily_rewards {
        for l in 45..=99u16 {
            let paid = value(&d.daily_reward_for_level(l).stackable_items);
            assert!(
                paid >= unmapped(d, l),
                "daily {} at {l}: {paid} < {}",
                d.reward_uid,
                unmapped(d, l)
            );
        }
    }
    // Event milestones: the level-100 ladder is worth at least each level's own.
    for tmpl in ctx.sd.event_quests.templates.values() {
        let at_100: u64 = tmpl
            .rewards_for_level(100)
            .iter()
            .map(|r| value(&r.stackable_items))
            .sum();
        for l in [45i64, 46, 47, 48] {
            let own: u64 = tmpl
                .rewards_for_level(l)
                .iter()
                .map(|r| value(&r.stackable_items))
                .sum();
            assert!(
                at_100 >= own,
                "event {} level {l}: 100 pays {at_100} < {own}",
                tmpl.gld_quest_id
            );
        }
    }
}

/// `/end` and every rung but 190 and 490, which keep #371's extra Grand gem at 39-59
/// (see `rung_reward`): the same seed, the same reward.
#[test]
fn abyss_rewards_from_45_are_level_100s() {
    for seed in 0..200i64 {
        let seed = seed * 104_729;
        for l in PAID_AS_100 {
            let l = l as u64;
            for score in [20.0, 40.0, 80.0, 200.0, 700.0] {
                assert_eq!(
                    abyss_rewards::end_package(score, l, seed),
                    abyss_rewards::end_package(score, 100, seed)
                );
            }
            for rung in abyss_rewards::ABYSS_LADDER {
                let kept_grand = (190 == rung || 490 == rung) && l <= 59;
                if !kept_grand {
                    assert_eq!(
                        abyss_rewards::future_reward_for_rung(rung, l, seed),
                        abyss_rewards::future_reward_for_rung(rung, 100, seed),
                        "rung {rung} level {l}"
                    );
                }
            }
        }
    }
    // The rung chests are level-100 chests.
    for rung in [50u32, 360] {
        for l in [45u64, 49] {
            let g = abyss_rewards::future_reward_for_rung(rung, l, 7).unwrap();
            assert_eq!(g.chests[0].level, 100, "rung {rung} level {l}");
        }
    }
}

/// The Abyss bonus material (#383) is banded to the level the character is paid as.
#[test]
fn abyss_corpse_bonus_from_45_is_level_100s() {
    let gd = gd();
    let mut dungeons: Vec<&Uuid> = gd.dungeons.keys().collect();
    dungeons.sort();
    for d in dungeons.iter().step_by(9) {
        for seed in [1u64, 4242] {
            let at_100 =
                blades_lib::util::dungeon::generate_for_abyss_floor(&gd, d, seed, 100, Some(100));
            for l in PAID_AS_100 {
                let at =
                    blades_lib::util::dungeon::generate_for_abyss_floor(&gd, d, seed, 100, Some(l));
                assert_eq!(
                    serde_json::to_value(&at).unwrap(),
                    serde_json::to_value(&at_100).unwrap()
                );
            }
        }
    }
}

/// Story quests: the same corpse, container and chest loot as level 100's; the
/// enemies stay at the character's own enemy level and XP.
#[test]
fn story_quest_loot_from_45_is_level_100s_and_enemies_stay() {
    let gd = gd();
    let scaling = crate::quest::shipped_scaling();
    let mut quests: Vec<&Uuid> = gd.quests.keys().collect();
    quests.sort();
    let mut compared = 0;
    for q in quests {
        let Ok((_, Some(at_100))) =
            blades_lib::util::quest::generate_quest_data(&gd, *q, 100, &scaling)
        else {
            continue;
        };
        for l in PAID_AS_100 {
            let (quest, Some(at)) =
                blades_lib::util::quest::generate_quest_data(&gd, *q, l, &scaling).unwrap()
            else {
                panic!("{q} lost its dungeon at {l}");
            };
            assert_eq!(loot_of(&at), loot_of(&at_100), "quest {q} level {l}");
            let e = scaling.enemy_level(l);
            assert_eq!(quest.difficulty_level, e);
            assert!(
                at.enemy_generated_data
                    .values()
                    .flatten()
                    .flatten()
                    .all(|x| x.enemy_level == e && x.given_xp == scaling.given_xp(e))
            );
            compared += 1;
        }
    }
    assert!(compared > 100, "only {compared} quest dungeons compared");
}

/// Events: loot as level 100's run of the same seed, soul gems Grand at 45-60;
/// enemies at the row's level plus their group delta, as before.
#[test]
fn event_dungeon_loot_from_45_is_level_100s_and_enemies_stay() {
    let ctx = Ctx::load();
    let gd = gd();
    let scaling = crate::quest::shipped_scaling();
    for dungeon in event_dungeons(&ctx, &gd) {
        for seed in [0u64, 99] {
            let Some(at_100) = event_dungeon(&gd, &scaling, &dungeon, seed, 100) else {
                continue;
            };
            for l in PAID_AS_100 {
                let at = event_dungeon(&gd, &scaling, &dungeon, seed, l).unwrap();
                // Level 100's loot, its soul gems Grand at 45-60 (HauDrauf, 2026-10-16;
                // from 45 since #432).
                let mut want = at_100.clone();
                cap_event_dungeon_soul_gems(&mut want, l);
                assert_eq!(loot_of(&at), loot_of(&want), "event {dungeon} level {l}");
                let unshifted = blades_lib::util::quest::generate_for_event_dungeon_with_seed(
                    &gd,
                    &dungeon,
                    seed,
                    scaling.enemy_level(l),
                    &scaling,
                )
                .unwrap();
                assert_eq!(
                    enemy_levels(&at),
                    enemy_levels(&unshifted),
                    "event {dungeon} enemies moved at {l}"
                );
            }
        }
    }
}

/// The job difficulty rows are one set of bands translated, shared by every job
/// type — what makes [`jobs_gen::loot_shift`] land a draw exactly where the
/// level-100 board's same draw lands.
#[test]
fn job_difficulty_rows_are_translations_shared_by_every_type() {
    let pools = job_pools();
    let types = pools["perTypeDifficulty"].as_array().unwrap();
    let rows = |t: &Value| t["difficultyByLevel"].clone();
    for t in types {
        assert_eq!(
            rows(t),
            rows(&types[0]),
            "job type {} has its own rows",
            t["jobType"]
        );
    }
    let shape = |r: &Value| -> Vec<i64> {
        let lo = r["veryEasyMin"].as_i64().unwrap();
        [
            "easyMin",
            "normalMin",
            "hardMin",
            "veryHardMin",
            "veryHardMax",
        ]
        .iter()
        .map(|k| r[*k].as_i64().unwrap() - lo)
        .collect()
    };
    let all = types[0]["difficultyByLevel"].as_array().unwrap();
    for r in all {
        assert_eq!(
            shape(r),
            shape(&all[0]),
            "row {} is not a translation",
            r["level"]
        );
    }
}

/// Jobs: the same gold and the same corpse and container loot as the level-100
/// board's job of the same draw; the job's own difficulty, enemy levels and XP stay.
#[test]
fn job_rewards_from_45_are_level_100s_and_enemies_stay() {
    let gd = gd();
    let pools = job_pools();
    for ch in 0..12u128 {
        let at_100 = board(&pools, ch, 100);
        for l in PAID_AS_100 {
            let at = board(&pools, ch, l as u16);
            assert_eq!(at.len(), at_100.len());
            for (j, j100) in at.iter().zip(&at_100) {
                assert_eq!(
                    j["jobSetup"]["rewardItemCount"], j100["jobSetup"]["rewardItemCount"],
                    "gold, char {ch} level {l}"
                );
                assert_eq!(
                    j["jobSetup"]["rewardGemCount"],
                    j100["jobSetup"]["rewardGemCount"]
                );
                let d = job_dungeon(&gd, &pools, j, l as u16).unwrap();
                let d100 = job_dungeon(&gd, &pools, j100, 100).unwrap();
                assert_eq!(loot_of(&d), loot_of(&d100), "job loot, char {ch} level {l}");
                // The job's own difficulty and XP are untouched.
                let own =
                    jobs_gen::generated_data_for_job(&gd, j, &crate::quest::shipped_scaling(), 0)
                        .unwrap();
                assert_eq!(enemy_levels(&d), enemy_levels(&own));
                assert_eq!(
                    j["jobSetup"]["rewardXp"],
                    serde_json::json!(jobs_gen::job_reward_xp(
                        j["difficultyLevel"].as_i64().unwrap()
                    ))
                );
            }
        }
    }
}

/// Dungeon chests: a level 45+ character's chest (49+ before #432) is minted at the
/// level a level-100 character's chest from the same dungeon is (story quest,
/// event, job).
#[test]
fn dungeon_chests_from_45_are_minted_at_level_100s_level() {
    let scaling = crate::quest::shipped_scaling();
    let pools = job_pools();
    let paid = |l: i64, is_job: bool, level: u64| {
        crate::dungeon_update::paid_chest_level(&scaling, &pools, l as u16, is_job, level)
    };
    let e100 = scaling.enemy_level(100) as u64;
    assert_eq!(paid(100, false, e100), e100, "level 100 is unchanged");
    for l in PAID_AS_100 {
        let e = scaling.enemy_level(l) as u64;
        assert_eq!(paid(l, false, e), e100, "story/event chest at level {l}");
    }
    // A job: the level-100 board's same draw.
    for ch in 0..6u128 {
        let at_100 = board(&pools, ch, 100);
        for l in PAID_AS_100 {
            for (j, j100) in board(&pools, ch, l as u16).iter().zip(&at_100) {
                let own = j["difficultyLevel"].as_u64().unwrap();
                assert_eq!(
                    paid(l, true, own),
                    j100["difficultyLevel"].as_u64().unwrap(),
                    "job chest at {l}"
                );
            }
        }
    }
    for l in 1..45 {
        let e = scaling.enemy_level(l) as u64;
        assert_eq!(paid(l, false, e), e, "level {l} moved");
        assert_eq!(paid(l, true, e), e, "level {l} job moved");
    }
}

/// Part C (#398): a story quest's dungeon is entered at the level its enemies were
/// generated at, not at 1, so its chests are no longer level-1 chests.
#[test]
fn story_dungeon_chests_are_minted_at_the_dungeons_enemy_level() {
    let ctx = Ctx::load();
    let gd = gd();
    let scaling = crate::quest::shipped_scaling();
    let mut quests: Vec<&Uuid> = gd.quests.keys().collect();
    quests.sort();
    let data = quests
        .into_iter()
        .filter_map(|q| {
            blades_lib::util::quest::generate_quest_data(&gd, *q, 45, &scaling)
                .ok()?
                .1
        })
        .find(|d| {
            d.enemy_generated_data
                .values()
                .flatten()
                .flatten()
                .next()
                .is_some()
        })
        .expect("a story dungeon with enemies");
    let level = crate::dungeon::quest_dungeon_level(
        blades_lib::user_data::STORY_QUEST_DIFFICULTY_LEVEL,
        Some(&data),
    );
    assert_eq!(
        level,
        scaling.enemy_level(45) as u64,
        "the story dungeon's level"
    );
    // A dungeon_state written before the fix (level 1) still mints at that level.
    assert_eq!(crate::dungeon_update::dungeon_chest_level(1, &data), level);
    assert_eq!(
        crate::dungeon_update::dungeon_chest_level(30, &data),
        30,
        "a job or event keeps its own"
    );
    // And that is what the report was about: a level-45 Gold chest from a story
    // quest paid ~3,000 gold and Iron/Steel gear at level 1.
    let gold = |chest_level: u64| -> u64 {
        (0..200u64)
            .filter_map(|n| {
                chests::roll_loot(
                    &ctx.sd.chest_loots,
                    3,
                    chest_level,
                    &format!("s:{n}"),
                    &HashSet::new(),
                )
            })
            .map(|r| {
                r.currencies
                    .get(&blades_lib::economy::GOLD)
                    .copied()
                    .unwrap_or(0)
            })
            .sum::<u64>()
            / 200
    };
    let (before, after) = (gold(1), gold(level));
    assert!(
        before < 4_000 && after > 7_500,
        "Gold chest gold: level 1 {before}, level {level} {after}"
    );
}

/// Store chests bought with gems, and season/gift chests: rolled at the level the
/// buyer or claimant is paid as.
#[test]
fn store_and_gift_chests_from_45_are_level_100s() {
    let ctx = Ctx::load();
    let treasury = Some(&ctx.sd.chest_loots);
    for (p, _) in super::STORE_CHESTS {
        for n in 0..40u64 {
            let at_100 = store_bundles::roll_bundle_with(
                &Uuid::from_u128(p),
                100,
                n,
                &HashSet::new(),
                treasury,
            );
            for l in PAID_AS_100 {
                let at = store_bundles::roll_bundle_with(
                    &Uuid::from_u128(p),
                    effective_loot_level_u64(l as u64),
                    n,
                    &HashSet::new(),
                    treasury,
                );
                assert_eq!(
                    serde_json::to_value(&at).unwrap(),
                    serde_json::to_value(&at_100).unwrap()
                );
            }
        }
    }
    for l in PAID_AS_100 {
        assert_eq!(effective_loot_level(l), 100);
    }
}

// ---------------------------------------------------------------------------
// Part A report (ignored)
// ---------------------------------------------------------------------------

const GEMS: [&str; 9] = [
    "Pearl",
    "Topaz",
    "Garnet",
    "Amethyst",
    "Ruby",
    "Sapphire",
    "Emerald",
    "Diamond",
    "FirebreathOpal",
];
const MATERIALS: [&str; 16] = [
    "Iron",
    "Steel",
    "Silver",
    "Orcish",
    "Dwarven",
    "Elven",
    "Glass",
    "Ebony",
    "Daedric",
    "Dragon",
    "Stalhrim",
    "Orichalcum",
    "Imperial",
    "Nordic",
    "Chitin",
    "Leather",
];

fn material_of(name: &str) -> String {
    MATERIALS
        .iter()
        .find(|m| name.starts_with(*m))
        .map(|m| m.to_string())
        .unwrap_or_else(|| "other".into())
}

#[derive(Default)]
struct Tally {
    n: u64,
    gold: u64,
    sell: u64,
    items: u64,
    weapons: BTreeMap<String, u64>,
    gems: BTreeMap<String, u64>,
    stacks: BTreeMap<String, u64>,
}

type Prices = blades_lib::features::merchant::SellPrices;

fn prices() -> Prices {
    Prices::from_json(
        &super::read("deploy/static/item_sell_values.json"),
        &super::read("deploy/static/enchant_values.json"),
    )
}

fn add_stacks(ctx: &Ctx, t: &mut Tally, p: &Prices, s: &HashMap<Uuid, u64>) {
    for (id, q) in s {
        let name = ctx.name(id);
        t.sell += p.stackable_price(*id, *q);
        if GEMS.contains(&name.as_str()) {
            *t.gems.entry(name.clone()).or_default() += q;
        }
        *t.stacks.entry(name).or_default() += q;
    }
}

fn add_item(ctx: &Ctx, t: &mut Tally, p: &Prices, i: &blades_lib::user_data::Item) {
    t.items += 1;
    t.sell += p.item_price(i);
    if ctx.item_type(&i.item_template_id) == Some(2) {
        *t.weapons
            .entry(material_of(&ctx.name(&i.item_template_id)))
            .or_default() += 1;
    }
}

fn add_reward(ctx: &Ctx, t: &mut Tally, p: &Prices, r: &RewardGrant) {
    t.n += 1;
    let g = r
        .currencies
        .get(&blades_lib::economy::GOLD)
        .copied()
        .unwrap_or(0);
    t.gold += g;
    t.sell += g;
    add_stacks(ctx, t, p, &r.stackable_items);
    for i in &r.items {
        add_item(ctx, t, p, &i.item);
    }
}

fn add_loot(ctx: &Ctx, t: &mut Tally, p: &Prices, r: &blades_lib::user_data::LootTableResult) {
    let g = r
        .currencies
        .get(&blades_lib::economy::GOLD)
        .copied()
        .unwrap_or(0);
    t.gold += g;
    t.sell += g;
    add_stacks(ctx, t, p, &r.stackable_items);
    for i in r.item.0.values() {
        add_item(ctx, t, p, i);
    }
}

fn add_enemies(ctx: &Ctx, t: &mut Tally, p: &Prices, d: &DungeonGeneratedData) {
    for e in d.enemy_generated_data.values().flatten().flatten() {
        t.n += 1;
        for r in e.loot_table_loot.values() {
            add_loot(ctx, t, p, r);
        }
    }
}

fn share(m: &BTreeMap<String, u64>) -> String {
    let total: u64 = m.values().sum();
    if total == 0 {
        return "-".into();
    }
    let mut v: Vec<(&String, &u64)> = m.iter().collect();
    v.sort_by(|a, b| b.1.cmp(a.1));
    v.iter()
        .map(|(k, n)| format!("{k} {:.0}%", **n as f64 * 100.0 / total as f64))
        .collect::<Vec<_>>()
        .join(", ")
}

fn print_tally(label: &str, t: &Tally) {
    let n = t.n.max(1) as f64;
    println!(
        "{label}: n={} gold/ea={:.0} sell/ea={:.0} items/ea={:.2} | weapons: {} | gems/ea={:.3}: {}",
        t.n,
        t.gold as f64 / n,
        t.sell as f64 / n,
        t.items as f64 / n,
        share(&t.weapons),
        t.gems.values().sum::<u64>() as f64 / n,
        share(&t.gems),
    );
}

#[test]
#[ignore]
fn part_a() {
    let ctx = Ctx::load();
    let gd = gd();
    let p = prices();
    let scaling = crate::quest::shipped_scaling();
    let pools = job_pools();
    let levels = [45i64, 46, 47, 48, 49, 100];

    for c in levels {
        // Gold chests at the level each source mints them for this character.
        let e = scaling.enemy_level(c) as u64;
        for (src, lvl) in [
            ("daily/gift/abyss", effective_loot_level_u64(c as u64)),
            (
                "story/event dungeon",
                crate::dungeon_update::paid_chest_level(&scaling, &pools, c as u16, false, e),
            ),
        ] {
            let mut t = Tally::default();
            for n in 0..400u64 {
                if let Some(r) = chests::roll_loot(
                    &ctx.sd.chest_loots,
                    3,
                    lvl,
                    &format!("a398:{c}:{n}"),
                    &HashSet::new(),
                ) {
                    add_reward(&ctx, &mut t, &p, &r);
                }
            }
            print_tally(&format!("GOLD CHEST c={c} {src} (chest level {lvl})"), &t);
        }
        let mut story = Tally::default();
        let mut quests: Vec<&Uuid> = gd.quests.keys().collect();
        quests.sort();
        for q in quests {
            if let Ok((_, Some(d))) =
                blades_lib::util::quest::generate_quest_data(&gd, *q, c, &scaling)
            {
                add_enemies(&ctx, &mut story, &p, &d);
            }
        }
        print_tally(&format!("STORY ENEMIES c={c}"), &story);
        let mut ev = Tally::default();
        for dungeon in event_dungeons(&ctx, &gd) {
            for run in 0..4u64 {
                if let Some(d) = event_dungeon(&gd, &scaling, &dungeon, run, c) {
                    add_enemies(&ctx, &mut ev, &p, &d);
                }
            }
        }
        print_tally(&format!("EVENT ENEMIES c={c}"), &ev);
        let mut jobs = Tally::default();
        let (mut gold, mut n) = (0u64, 0u64);
        for ch in 0..40u128 {
            for j in board(&pools, ch, c as u16) {
                gold += j["jobSetup"]["rewardItemCount"].as_u64().unwrap_or(0);
                n += 1;
                if let Some(d) = job_dungeon(&gd, &pools, &j, c as u16) {
                    add_enemies(&ctx, &mut jobs, &p, &d);
                }
            }
        }
        print_tally(
            &format!(
                "JOB ENEMIES c={c} (gold per job {:.0})",
                gold as f64 / n.max(1) as f64
            ),
            &jobs,
        );
        let mut evr = Tally::default();
        for tmpl in ctx.sd.event_quests.templates.values() {
            for r in tmpl
                .rewards_for_level(c)
                .iter()
                .chain(tmpl.final_reward_for_level(c).as_ref())
            {
                add_reward(&ctx, &mut evr, &p, r);
            }
        }
        let soul: Vec<_> = evr
            .stacks
            .iter()
            .filter(|(k, _)| k.starts_with("SoulGem"))
            .collect();
        println!(
            "EVENT REWARDS c={c}: sell/milestone={:.0} soul gems {soul:?}",
            evr.sell as f64 / evr.n.max(1) as f64
        );
    }
}
