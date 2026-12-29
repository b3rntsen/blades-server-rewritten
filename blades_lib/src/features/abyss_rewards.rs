//! The Abyss future-reward ladder — which reward the next score rung grants.
//!
//! THE BUG (#172). `deploy/static/abyss.json` carries ONE rung, score 35, so the
//! server advertised rung 1 of 10 forever: a player who passed 35 was shown the
//! same reward for the rest of the run, and the nine rungs above it did not
//! exist. The ladder itself had already been measured — 35, 50, 70, 95, 135,
//! 190, 260, 360, 490, 650 — but the CONTENTS of rungs 2-10 were written off as
//! "a server-side loot table nobody has". They were in the captures all along;
//! the earlier search looked for a key called `futureRewards` and the wire calls
//! it `abyssFutureRewards`.
//!
//! TWO KINDS OF RUNG, AND ONLY ONE NEEDS A TABLE
//!
//! * Rungs 50 and 360 grant a CHEST and are fully deterministic: the tier never
//!   varies within a rung (22 and 50 observations), and the chest's level is the
//!   character's own level in 72 of 72 observations. No table, just the rule.
//! * Every other rung grants a stackable item — or gear, at rung 260, which #964
//!   pays as a smithing material instead (see `abyss_smithing`) — drawn
//!   from a pool. Those are whole observed results with counts, the same shape
//!   as `enemy_loot.json` and for the same reason: a result is what retail
//!   produced, kept whole.
//!
//! THE CORPUS IS THIN, and says so. One observation per retail run and rung —
//! 25 runs reached rung 35, 13 rung 70, and rungs 190-650 rest on four or fewer
//! (650 on one). Every observation carries the character level it was made at.
//!
//! BY LEVEL, NOT BY ONE POOL (#294). The pools are drawn per [`LEVEL_BANDS`]:
//! retail's rung 70 paid a level-3 or level-7 character Brass Ingot or Garlic and
//! a level 66-100 one Nightshade, Giant's Toe, Chaurus Chitin or Malachite Ingot
//! (27-35 of them). The first corpus dropped the level, so a level-100 character
//! at floor 149 could be handed six Garlic.
//!
//! THE `/end` PACKAGE. Retail's `/end` paid one stackable besides the per-floor
//! gold and XP — a material, or a stack of soul gems — see [`end_package`]. A band
//! with no captured gem package (everything below level 60) still pays gems
//! (report #371): at levels 39-48 as retail screenshots show (Grand, up to 7),
//! below that at the pooled retail rate, graded to the character's level. The
//! rungs either side of the golden chest can pay a Grand gem at 39-59.
//!
//! THE TOP BAND OPENS AT 49 (report #383). A character of level 49 or more draws
//! the top band's rewards — see [`TOP_BAND_FROM_LEVEL`].
//!
//! RETAIL END SCREENS (reports #371, #383). Rewards seen on screenshots of the
//! original game, not in a capture, are added beside the corpus by the slot they
//! were paid in: a rung ([`screenshot_results`]) or `/end` ([`screenshot_end_packages`]).
//!
//! PAST 650 THE LADDER GOES ON (report #424). A run that passed 650 used to be
//! advertised an empty `abyssFutureRewards`, and the client cannot take one — see
//! [`END_REWARDS_SCORE_DELTA`]. It goes on as retail's did: a golden chest, then two
//! materials, over and over — see [`END_CYCLE`].

use std::collections::HashMap;

use serde::Deserialize;
use uuid::Uuid;

use crate::{
    economy::{RewardChest, RewardGrant, RewardItem},
    user_data::Item,
};

static ABYSS_FUTURE_REWARDS_RAW: &str = include_str!("../abyss_future_rewards.json");

/// The ten score rungs, in order. Public so the wire layer and the tests share
/// one definition instead of two that can drift.
pub const ABYSS_LADDER: [u32; 10] = [35, 50, 70, 95, 135, 190, 260, 360, 490, 650];

/// The score between rungs above the last measured one (report #424): 810, 970,
/// 1130 and so on, each paying what [`END_CYCLE`] says.
///
/// WHY THERE ARE RUNGS AT ALL. The client cannot be told "nothing left": a `/update`
/// that pays a rung goes `KillPveAction.OnEnemyKilledUpdateComplete` (RVA 0x1C90A50)
/// → `AbyssController.OnNewRewardInformationRecieved` (RVA 0x1C81908), which reads
/// `abyssFutureRewards[0]` unconditionally: an empty list throws
/// `ArgumentOutOfRangeException` (0x1C81990 → 0x261CE5C) and an absent one a null
/// reference (→ 0x1C81F48), before the paid reward is shown or the next rung set.
/// The gauge then sits full at 650 for the rest of the run — the report's "the
/// second reward after the first golden chest is stuck" (360 is the golden chest;
/// 490 and 650 follow). The same retail client never failed there, so retail's
/// server always had a next rung to send.
///
/// WHAT RETAIL DID. The captures cannot say: 707 of 707 retail responses advertised
/// exactly one rung, every one of them 35-650, and the one retail run advertised 650
/// ended before reaching it. Retail's server-only `AbyssScaling_Backend` (absent
/// from the APK; its getters have no caller in the client) keeps its gauge rewards
/// in an `AbyssRewardsContainer { _rewards, _endRewardsScoreDelta }` — a finite list
/// plus ONE score step for after its end. That is the shape implemented here: past
/// 650, one rung every `END_REWARDS_SCORE_DELTA`.
///
/// THE VALUE IS NOT CAPTURED; 160 is the last measured gap (490 → 650), and the one
/// a retail player's account bounds (Durin, #424, message 2927): "completing the
/// Abyss from levels 140 to 149 used to earn two golden chests". Floors 140-149 are
/// ten floors of three kills at the flat deep-floor 30 a kill. His own run from floor
/// 140, on video (recording 379), scored exactly that: 570 on reaching floor 146, 660
/// on 147, 750 on 148 — about 930 once 149 is cleared. The second golden chest sits
/// at 650 + step and the third at 650 + 4 × step ([`END_CYCLE`]), so "exactly two"
/// needs 650 + step <= ~930 < 650 + 4 × step: a step of about 70 to 280. 160 lies
/// inside it with room either side (810 reached on floor 148, 1290 four floors past
/// 149). His "the bar filled more slowly after the first golden chest" is the
/// measured ladder's own gaps, 100 before the chest and 130 then 160 after it.
/// Changing the value re-numbers only the rungs above 650.
pub const END_REWARDS_SCORE_DELTA: u32 = 160;

/// What the rungs past 650 pay, in turn: the golden chest (rung 360's chest — tier 3,
/// at the character's level), then a draw from rung 490's pool, then one from rung
/// 650's, and again — 810 is a golden chest, 970 and 1130 materials, 1290 a golden
/// chest, and so on.
///
/// Durin (#424, message 2927), who played retail's Abyss: "the first golden chest
/// rewarded two materials, then a second golden chest, then two materials, then a
/// third golden chest". In the measured ladder the two after the first golden chest
/// (360) are 490 and 650, so the cycle repeats exactly that triple. No capture
/// reached past 650; where data is missing a detailed player account is trusted.
/// Before this, every rung past 650 paid 650's pool — two Copper Ingots, the one
/// retail observation at 650 — and a run never saw a second golden chest.
pub const END_CYCLE: [u32; 3] = [360, 490, 650];

/// How many rungs past the last measured one are ever considered — a bound on the
/// ladder's iteration for a non-finite or absurd score, not a game rule. 1000 rungs
/// is a score of 160,650, which no run reaches.
const MAX_END_RUNGS: u32 = 1_000;

/// Every rung score in order: the measured ladder, then one every
/// [`END_REWARDS_SCORE_DELTA`] past its end.
pub fn ladder() -> impl Iterator<Item = u32> {
    let measured = corpus().rungs.iter().map(|r| r.score);
    let last = corpus().rungs.last().map(|r| r.score);
    measured.chain(
        last.into_iter()
            .flat_map(|last| (1..=MAX_END_RUNGS).map(move |k| last + k * END_REWARDS_SCORE_DELTA)),
    )
}

/// The rung definition that pays at `score`: a measured rung, or — for a score past
/// the ladder's end that is one of its steps — the measured rung [`END_CYCLE`] repeats
/// there.
fn rung_at(score: u32) -> Option<&'static Rung> {
    let rungs = &corpus().rungs;
    if let Some(rung) = rungs.iter().find(|r| r.score == score) {
        return Some(rung);
    }
    let last = rungs.last()?;
    let past = score.checked_sub(last.score)?;
    if past == 0 || past % END_REWARDS_SCORE_DELTA != 0 {
        return None;
    }
    let step = past / END_REWARDS_SCORE_DELTA;
    if step > MAX_END_RUNGS {
        return None;
    }
    let repeats = END_CYCLE[((step - 1) % END_CYCLE.len() as u32) as usize];
    rungs.iter().find(|r| r.score == repeats)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Corpus {
    rungs: Vec<Rung>,
    #[serde(default)]
    end_package: EndPackage,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Rung {
    score: u32,
    kind: String,
    /// Present only on a chest rung.
    #[serde(default)]
    tier: Option<u64>,
    #[serde(default)]
    observations: u64,
    /// One entry per retail RUN that was advertised this rung.
    #[serde(default)]
    results: Vec<LevelledResult>,
}

/// One retail observation, kept with the character level it was made at — the
/// level is what decides which pool a character draws from (#294).
#[derive(Deserialize)]
struct LevelledResult {
    level: u64,
    reward: ObservedReward,
}

#[derive(Deserialize, Default)]
struct EndPackage {
    #[serde(default)]
    observations: Vec<EndObservation>,
}

/// One retail `/end`. `package` is the stackable it paid on top of gold/XP, or
/// `None` for a run that paid none (both such runs scored under
/// [`END_PACKAGE_MIN_SCORE`]).
#[derive(Deserialize)]
struct EndObservation {
    level: u64,
    #[serde(default)]
    package: Option<ObservedReward>,
}

/// One observed reward body. `Item` deserializes straight from retail's own
/// shape; the corpus strips `items[].id` so a fresh one is minted below.
#[derive(Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
struct ObservedReward {
    #[serde(default)]
    stackable_items: HashMap<Uuid, u64>,
    #[serde(default)]
    items: Vec<Item>,
}

fn corpus() -> &'static Corpus {
    static TABLE: std::sync::OnceLock<Corpus> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        serde_json::from_str(ABYSS_FUTURE_REWARDS_RAW).unwrap_or_else(|_| Corpus {
            rungs: Vec::new(),
            end_package: EndPackage::default(),
        })
    })
}

/// splitmix64. The draw must be STABLE within a run: the client re-reads
/// `/abysses/current` while it plays and has to be advertised the same reward
/// each time, so this is seeded from the run and the rung, never random.
fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn instance_uuid(seed: u64, ordinal: usize) -> Uuid {
    let hi = mix(seed ^ (ordinal as u64).rotate_left(17));
    let lo = mix(hi ^ 0x5DEE_CE66_D1B2_4E35);
    let mut b = (((hi as u128) << 64) | lo as u128).to_be_bytes();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    Uuid::from_bytes(b)
}

/// The character-level bands a reward pool is drawn from.
///
/// Retail's tables are keyed by level, not depth: a level-34 character at floor
/// 118 was advertised the same rung-70 kinds (Nightshade, Chaurus Chitin,
/// Quicksilver) as a level-40 one at floor 43, while level 3 and 7 at floor 1 got
/// Brass Ingot and Garlic. The observed levels cluster as 3-8, 34-57 and 64-100,
/// and the bands follow those clusters. The first corpus threw the level away, so
/// a level-100 character drew level-3 results (#294).
///
/// These bands sort the retail OBSERVATIONS. Which band a CHARACTER draws from is
/// [`character_band`]: the same, except that the top band opens at
/// [`TOP_BAND_FROM_LEVEL`].
pub const LEVEL_BANDS: [std::ops::RangeInclusive<u64>; 3] = [0..=19, 20..=59, 60..=u64::MAX];

/// The character level from which a character draws the top band's rewards — the
/// level 64-100 captures — rather than the level 34-57 ones (report #383).
///
/// NOT A CAPTURED THRESHOLD. The captures put no retail run between level 58 and
/// 63, so the 60 in [`LEVEL_BANDS`] only splits the observed clusters; nothing
/// measured where retail's own boundary was. Only two of the 26 captured runs
/// were made at level 49-59 (54 and 57), and both reached rung 35 alone, where
/// they were paid Fire Salts ×5 and Honeycomb ×6 — kinds the top band pays too
/// (Fire Salts ×5 at level 66, Honeycomb ×5 at 93). No capture shows a level 49-59
/// character paid what only the lower band pays (rung 70's Quicksilver, say).
/// HauDrauf, a trusted retail player: "From 45 a player is practically done, by
/// 50 completely. Many players stayed at 49. So everything must be obtainable by
/// level 49 at the latest." Where the data cannot decide, he is trusted.
///
/// The observations keep their bands, so a level-60+ character draws exactly the
/// pool it drew before, and a level 20-48 one too.
pub const TOP_BAND_FROM_LEVEL: u64 = 49;

fn band(level: u64) -> usize {
    LEVEL_BANDS
        .iter()
        .position(|b| b.contains(&level))
        .unwrap_or(LEVEL_BANDS.len() - 1)
}

/// The band a CHARACTER of `level` draws from — see [`TOP_BAND_FROM_LEVEL`].
fn character_band(level: u64) -> usize {
    if level >= TOP_BAND_FROM_LEVEL {
        LEVEL_BANDS.len() - 1
    } else {
        band(level)
    }
}

/// The observations a character of `level` draws from: those in its own band, or —
/// for a rung no retail run in that band reached — the band of the observation
/// nearest in level. Never empty unless `observations` is.
fn level_pool<T>(observations: &[T], level: u64, level_of: impl Fn(&T) -> u64) -> Vec<&T> {
    let own = character_band(level);
    let target = if observations.iter().any(|o| band(level_of(o)) == own) {
        own
    } else {
        match observations
            .iter()
            .map(&level_of)
            .min_by_key(|l| (l.abs_diff(level), *l))
        {
            Some(nearest) => band(nearest),
            None => return Vec::new(),
        }
    };
    observations
        .iter()
        .filter(|o| band(level_of(o)) == target)
        .collect()
}

/// The lowest run score that earns the `/end` package.
///
/// Retail paid a package on 16 of 18 captured `/end`s. The two that paid none
/// are the two lowest-scoring runs: no kill at all (level 8), and three kills on
/// floor 49 at initialPlayerLevel 59 — delta -10, one point a kill, at most 6 even
/// were all three bosses. The lowest-scoring run that WAS paid killed 38 enemies
/// at delta -13 and below, one point each, so at least 38 × 0.33 = 12.5. The
/// threshold lies in (6, 12.5]; 10 is one same-level kill.
pub const END_PACKAGE_MIN_SCORE: f64 = 10.0;

/// The `/end` package: one stackable on top of the per-floor gold and XP — a
/// crafting material, or a stack of soul gems (#294: "randomly up to 7 greater,
/// glorious or transcendent soul gems, but not every run").
///
/// Drawn whole from the retail packages paid in the character's level band. In
/// the 60+ band that is 5 soul-gem stacks (4-6 Greater/Grand/Elevated/Glorious)
/// and 5 enchanting ingredients (Glow Dust ×7 thrice, Fire Salts ×19, Imp Stool ×7)
/// in 10 captured runs, plus 3 Transcendent ×4 from retail end screens (report #383,
/// [`screenshot_end_packages`]). Seeded from the run, so a retried `/end` pays the
/// same thing.
/// Gear, which retail added to 3 of the 4 runs that passed rung 360, is not
/// modelled here.
///
/// A soul-gem stack is TRANSCENDENT, 4-7 of them, one time in
/// [`TRANSCENDENT_ONE_IN`] — see [`TRANSCENDENT_SOUL_GEM`] for why that rests on
/// players' reports and not on a capture.
///
/// BELOW LEVEL 60 (report #371). The six captured packages under level 60 are all
/// materials, and drawing only from them meant a level-43 character could never
/// be paid a soul gem at `/end` — while a level-60 one was paid them every other
/// run. Six draws are too few to say retail never did: at the level-blind rate
/// of all 16 paid packages (5 gem stacks) six materials in a row happen one time
/// in nine. And retail's own package table (`AbyssPackageRewardLootTable`, in
/// `dump.cs`) is keyed by score tier, then by LEVEL — a `_levelList` of loot
/// entries — so level decides what a stack holds, not whether one is paid. A band
/// with no gem package of its own therefore pays one at that pooled rate, a
/// retail stack re-graded to the character's level ([`regrade_soul_gems`]). The
/// rest of the time it pays its own band's material, as before. The 60+ band is
/// unchanged.
///
/// LEVELS 39-48 follow the retail screenshots the reporter later supplied: half
/// the runs pay 1-3 Grand (39-44) or 1-7 Greater/Elevated/Grand (45-48) — see
/// [`mid_level_soul_gems`]. The re-grading above now applies below level 39 only.
///
/// FROM LEVEL 49 the package is the top band's, drawn as at level 100 (report #383,
/// [`TOP_BAND_FROM_LEVEL`]): Glorious gems and the Transcendent upgrade included.
///
/// HOW MANY (report #407): whatever the draws above make of the count, a soul-gem
/// stack `/end` pays holds 3 to 7 gems, uniformly — [`END_SOUL_GEM_COUNT`].
pub fn end_package(score: f64, character_level: u64, run_seed: i64) -> RewardGrant {
    let mut grant = end_package_drawn(score, character_level, run_seed);
    // The three best soul gems at 45-48 (owner-approved deviation from retail, #388).
    crate::features::beginner_economy::top_soul_gems(
        &mut grant.stackable_items,
        i64::try_from(character_level).unwrap_or(i64::MAX),
        mix((run_seed as u64) ^ 0x388_E4D0),
    );
    // Its materials are always 20 (owner-approved deviation from retail, #388).
    crate::features::beginner_economy::size_abyss_end_materials(&mut grant.stackable_items);
    // Levels 45-100: effect ingredients 30, tempering 1, dragon 1-7 (HauDrauf, #438).
    crate::features::high_level_materials::pay_rewards(
        &mut grant.stackable_items,
        i64::try_from(character_level).unwrap_or(i64::MAX),
        mix((run_seed as u64) ^ 0x0438_E4D0),
    );
    // Its soul gems are 3 to 7 (HauDrauf, #407) — the count only.
    size_end_soul_gems(&mut grant.stackable_items, run_seed);
    // 39-44: no better than a chest at that level, Elevated (HauDrauf, board 48).
    cap_end_gems_like_chests(&mut grant.stackable_items, character_level);
    grant
}

/// The `/end` soul gem's highest grade for a character level, so the Abyss pays no
/// better than a chest at that level: (levels, highest grade). Only `/end`; the
/// count (#407) is kept.
///
/// HauDrauf, moderator board item 48 (2026-12-29), on the level 39-44 `/end` Grand
/// of #371/#388 (chests at those levels pay up to Elevated): "Das ändern wir auf
/// Erhabene, damit alles gleich ist." From 45 nothing is capped ("keine Begrenzung
/// zwischen Stufe 45 und 1xx"). REVERT: empty this table.
pub const END_GEM_CHEST_PARITY: &[(std::ops::RangeInclusive<u64>, usize)] =
    &[(39..=44, ELEVATED)];

thread_local! {
    static CHEST_PARITY_OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f` with [`END_GEM_CHEST_PARITY`] switched off on this thread, as an empty
/// table would. For tests that pin what `/end` paid before board item 48.
pub fn without_end_gem_chest_parity<R>(f: impl FnOnce() -> R) -> R {
    let was = CHEST_PARITY_OFF.with(|off| off.replace(true));
    let out = f();
    CHEST_PARITY_OFF.with(|off| off.set(was));
    out
}

fn cap_end_gems_like_chests(stacks: &mut HashMap<Uuid, u64>, character_level: u64) {
    if CHEST_PARITY_OFF.with(|off| off.get()) {
        return;
    }
    let Some(top) = END_GEM_CHEST_PARITY
        .iter()
        .find(|(levels, _)| levels.contains(&character_level))
        .map(|(_, grade)| *grade)
    else {
        return;
    };
    if !is_soul_gem_stack(stacks) {
        return;
    }
    let capped = Uuid::parse_str(SOUL_GEMS[top]).unwrap();
    let mut out: HashMap<Uuid, u64> = HashMap::new();
    for (id, count) in stacks.drain() {
        let id = match soul_gem_grade(&id) {
            Some(grade) if grade > top => capped,
            _ => id,
        };
        *out.entry(id).or_default() += count;
    }
    *stacks = out;
}

/// [`end_package`] for a run that ended on `floor` (1-based, absolute): from
/// [`DEEP_FLOOR_END_GEMS_FROM_FLOOR`] its soul gems take #490's grade mix — see
/// [`DEEP_FLOOR_END_GEM_MIX`]. Below that floor it is exactly [`end_package`].
pub fn end_package_at_floor(
    score: f64,
    character_level: u64,
    floor: u32,
    run_seed: i64,
) -> RewardGrant {
    let mut grant = end_package(score, character_level, run_seed);
    if character_level >= DEEP_FLOOR_END_GEMS_FROM_LEVEL {
        regrade_deep_floor_end_gems(&mut grant.stackable_items, floor, run_seed);
    }
    grant
}

/// The character level from which #490's deep-floor mix applies. Below it the
/// `/end` soul gem keeps the grade [`end_package`] gives the character's level —
/// graded down by level as a chest's are — at every floor.
///
/// HauDrauf, moderator board item 48 (2026-12-29), on soul gems: from level 45 no
/// limit ("grundsätzlich keine Begrenzung zwischen Stufe 45 und 1xx"), and "die
/// unteren Spielerstufen jeweils abfallend mit Seelensteinen wie in Truhen versorgen".
/// Until then a level-5 character ending a run on floor 120+ was paid the same
/// Grand/Glorious/Transcendent mix as a level-100 one. REVERT: set this to 0.
pub const DEEP_FLOOR_END_GEMS_FROM_LEVEL: u64 =
    crate::features::loot_level::TOP_LOOT_FROM_LEVEL as u64;

/// The Abyss floor from which `/end`'s soul gems follow [`DEEP_FLOOR_END_GEM_MIX`].
///
/// HauDrauf, trusted retail player, tracker #490 (2026-11-11): "ab Level 120 gibt
/// es im Abgrund am Ende nur noch zu 50% mächtige, 25% herrliche und 25%
/// transzendende Seelensteine" — from floor 120, the end-of-run soul gems are
/// Grand 50%, Glorious 25%, Transcendent 25%, nothing lower. "Level" is the floor:
/// no character is above level 100. REVERT: set this to `u32::MAX`.
pub const DEEP_FLOOR_END_GEMS_FROM_FLOOR: u32 = 120;

/// #490's grade mix as (soul-gem grade, weight): Grand 2, Glorious 1,
/// Transcendent 1 — 50/25/25. Only the KIND moves: whether a run pays gems at all
/// and how many ([`END_SOUL_GEM_COUNT`], #407) are drawn exactly as before.
pub const DEEP_FLOOR_END_GEM_MIX: [(usize, u64); 3] =
    [(GRAND, 2), (GLORIOUS, 1), (TRANSCENDENT, 1)];

/// A soul-gem `/end` stack on a floor at or past [`DEEP_FLOOR_END_GEMS_FROM_FLOOR`]
/// re-graded to [`DEEP_FLOOR_END_GEM_MIX`], its count kept. Materials, and every
/// floor below, are untouched.
fn regrade_deep_floor_end_gems(stacks: &mut HashMap<Uuid, u64>, floor: u32, run_seed: i64) {
    if floor < DEEP_FLOOR_END_GEMS_FROM_FLOOR || !is_soul_gem_stack(stacks) {
        return;
    }
    let count: u64 = stacks.values().sum();
    let total: u64 = DEEP_FLOOR_END_GEM_MIX.iter().map(|(_, w)| w).sum();
    let mut roll = mix((run_seed as u64) ^ 0x490_DEE9_50E1) % total;
    let mut grade = DEEP_FLOOR_END_GEM_MIX[0].0;
    for (g, w) in DEEP_FLOOR_END_GEM_MIX {
        if roll < w {
            grade = g;
            break;
        }
        roll -= w;
    }
    *stacks = HashMap::from([(Uuid::parse_str(SOUL_GEMS[grade]).unwrap(), count)]);
}

/// Every soul-gem stack in an `/end` package re-counted, uniformly in
/// [`END_SOUL_GEM_COUNT`], from its own roll — so the kind drawn, and whether gems
/// are paid at all, never move. Anything that is not a soul-gem stack is untouched.
fn size_end_soul_gems(stacks: &mut HashMap<Uuid, u64>, run_seed: i64) {
    if !is_soul_gem_stack(stacks) {
        return;
    }
    let (low, high) = (*END_SOUL_GEM_COUNT.start(), *END_SOUL_GEM_COUNT.end());
    for (id, count) in stacks.iter_mut() {
        let roll = mix((run_seed as u64) ^ 0x407_5017_6E45 ^ (id.as_u128() as u64));
        *count = low + roll % (high - low + 1);
    }
}

/// [`end_package`] as drawn, before #388's soul gems.
fn end_package_drawn(score: f64, character_level: u64, run_seed: i64) -> RewardGrant {
    // From 45 (#432; 49 under #398) everything is drawn as at level 100, its gem
    // re-grading included.
    let character_level = crate::features::loot_level::effective_loot_level_u64(character_level);
    let mut grant = RewardGrant::default();
    if score < END_PACKAGE_MIN_SCORE {
        return grant;
    }
    let paid: Vec<&EndObservation> = corpus()
        .end_package
        .observations
        .iter()
        .filter(|o| o.package.is_some())
        .collect();
    // The captures plus the #383 screenshots ([`screenshot_end_packages`]); `paid`
    // alone still sets the pooled capture rate below.
    let observed: Vec<&EndObservation> = paid
        .iter()
        .copied()
        .chain(screenshot_end_packages())
        .collect();
    let pool = level_pool(&observed, character_level, |o| o.level);
    if pool.is_empty() {
        return grant;
    }
    let seed = mix((run_seed as u64) ^ 0xE4D0_A55E_5EED_0294);
    if MID_LEVEL_GEMS.contains(&character_level) {
        // Report #371, from retail screenshots — see [`mid_level_soul_gems`].
        let roll = mix(seed ^ 0x50_017E_4D00_0371);
        if roll % MID_LEVEL_GEM_ONE_IN == 0 {
            grant.stackable_items = mid_level_soul_gems(character_level, roll >> 8);
        } else if let Some(package) = &pool[(seed % pool.len() as u64) as usize].package {
            grant.stackable_items = package.stackable_items.clone();
        }
        return grant;
    }
    let gem_packages: Vec<&&EndObservation> =
        paid.iter().filter(|o| is_soul_gem_package(o)).collect();
    if !pool.iter().any(|o| is_soul_gem_package(o)) && !gem_packages.is_empty() {
        // A band retail was never seen paying gems in (see the doc above).
        let roll = mix(seed ^ 0x50_017E_4D00_0371);
        if roll % paid.len() as u64 >= gem_packages.len() as u64 {
            if let Some(package) = &pool[(seed % pool.len() as u64) as usize].package {
                grant.stackable_items = package.stackable_items.clone();
            }
            return grant;
        }
        let drawn = gem_packages[((roll >> 32) % gem_packages.len() as u64) as usize];
        if let Some(package) = &drawn.package {
            grant.stackable_items =
                regrade_soul_gems(&package.stackable_items, drawn.level, character_level);
        }
        return grant;
    }
    if let Some(package) = &pool[(seed % pool.len() as u64) as usize].package {
        grant.stackable_items = package.stackable_items.clone();
    }
    let is_soul_gems = is_soul_gem_stack(&grant.stackable_items);
    let upgrade = mix(seed ^ 0x7EA5_CE4D_E400_0294);
    if is_soul_gems && upgrade % TRANSCENDENT_ONE_IN == 0 {
        let count = 4 + (upgrade >> 32) % 4; // 4..=7
        grant.stackable_items =
            HashMap::from([(Uuid::parse_str(TRANSCENDENT_SOUL_GEM).unwrap(), count)]);
    }
    grant
}

/// How many soul gems an `/end` soul-gem stack holds: 3 to 7, uniformly.
///
/// HauDrauf, trusted retail player, tracker #407 (2026-10-17): "The number of soul
/// gems at the end of the Abyss should be 3 to 7." It replaces every count the
/// draws above produce (1-3 Grand at 39-44, 1-7 at 45-48, the captures' 4-6, the
/// screenshots' and the Transcendent upgrade's 4-7) — the KIND, and how often a
/// run pays gems at all, are drawn exactly as before. Only `/end`: the rungs and
/// the rest of the game keep their own counts.
pub const END_SOUL_GEM_COUNT: std::ops::RangeInclusive<u64> = 3..=7;

/// The character levels whose `/end` soul gems follow retail screenshots rather
/// than the captures (report #371) — see [`mid_level_soul_gems`]. It ended at 59;
/// from [`TOP_BAND_FROM_LEVEL`] the top band's captured packages apply instead
/// (report #383). The level-57/58 screenshots' single Grand is still paid there,
/// by the rungs beside the golden chest ([`GRAND_BESIDE_THE_GOLDEN_CHEST`]).
pub const MID_LEVEL_GEMS: std::ops::RangeInclusive<u64> = 39..=TOP_BAND_FROM_LEVEL - 1;

/// A level in [`MID_LEVEL_GEMS`] is paid soul gems at `/end` one run in this many
/// — retail's measured rate at level 60+ (5 gem stacks in 10 paid packages). The
/// screenshots below show gems on three of four end screens at levels 47-58, so
/// the pooled capture rate (5/16) used further down is too low here.
pub const MID_LEVEL_GEM_ONE_IN: u64 = 2;

/// The soul-gem stack `/end` pays a level-39..59 character (report #371).
///
/// EVIDENCE. The captures hold no gem package below level 60 (six materials).
/// The reporter, a trusted retail player, supplied seven screenshots of the
/// original game (community Discord, 2022-2023; tracker #371):
///
/// * Abyss end, level 47, floor 53: Golden Chest, Wooden Chest, **Grand Soul Gem ×6**.
/// * Abyss end, level 58, floor 80: Golden Chest, Wooden Chest, **Grand Soul Gem**.
/// * Abyss end, level 57, floor 100: Wooden Chest, **Grand Soul Gem**, Fire Salts ×6.
/// * Abyss end, level 58, floor 91: Golden Chest, Wooden Chest, Stalhrim Shield.
/// * Abyss end, level 63, floor 68: Golden Chest, Wooden Chest, Giant's Toe ×29.
///
/// and, where the screenshots are silent, his account: "from level 39 to 45, 3
/// Grand at the end; from 45, up to 7 of every kind".
///
/// So: levels 39-44 get 1-3 Grand; 45-59 get 1-7 of Greater, Elevated or Grand —
/// the kinds retail's lowest gem-paying level (66) was paid, of which Grand is the
/// one every screenshot shows. Never Glorious or Transcendent below 60.
/// The `/end` stack used to be re-graded down one step per ten levels from the
/// level-66 stacks, which gave a level-47 character Exceptional at best; the
/// screenshot shows six Grand.
fn mid_level_soul_gems(level: u64, roll: u64) -> HashMap<Uuid, u64> {
    let grand = Uuid::parse_str(SOUL_GEMS[GRAND]).unwrap();
    if level < 45 {
        return HashMap::from([(grand, 1 + roll % 3)]);
    }
    let kind = [GREATER, ELEVATED, GRAND][(roll % 3) as usize];
    let count = 1 + (roll >> 16) % 7; // 1..=7
    HashMap::from([(Uuid::parse_str(SOUL_GEMS[kind]).unwrap(), count)])
}

const GREATER: usize = 5;
const ELEVATED: usize = 6;
const GRAND: usize = 7;
const GLORIOUS: usize = 8;
const TRANSCENDENT: usize = 9;

/// The rungs that sit either side of the golden chest (rung 360): the stackable
/// rungs before (190) and after (490) it.
const RUNGS_BESIDE_THE_GOLDEN_CHEST: [u32; 2] = [190, 490];

/// The character levels a rung beside the golden chest can pay a Grand gem at —
/// see [`grand_gem_beside_the_golden_chest`]. Unchanged by #383: it ADDS a result
/// to the top band's pool these levels already drew at those rungs, and it is how
/// the level-57/58 screenshots' single Grand is reached.
const GRAND_BESIDE_THE_GOLDEN_CHEST: std::ops::RangeInclusive<u64> = 39..=59;

/// A rung beside the golden chest can pay one Grand Soul Gem to a level-39..59
/// character (report #371): "there is a Grand one before a golden chest, and one
/// after", and the level-57/58 end screens above show a single Grand among the
/// rung rewards. Retail's captures have no observation at those rungs below
/// level 60 — the pool a mid-level character draws from there is borrowed from
/// level 66-81 (Emerald, Malachite, Elevated ×1) — so the Grand gem is added to
/// that pool as one more equally likely result, not as a certainty ("mostly
/// after the golden chest").
fn grand_gem_beside_the_golden_chest(rung: u32, level: u64) -> Option<ObservedReward> {
    let beside = RUNGS_BESIDE_THE_GOLDEN_CHEST.contains(&rung);
    (beside && GRAND_BESIDE_THE_GOLDEN_CHEST.contains(&level)).then(|| ObservedReward {
        stackable_items: HashMap::from([(Uuid::parse_str(SOUL_GEMS[GRAND]).unwrap(), 1)]),
        items: Vec::new(),
    })
}

fn is_soul_gem_stack(stacks: &HashMap<Uuid, u64>) -> bool {
    !stacks.is_empty() && stacks.keys().all(|id| soul_gem_grade(id).is_some())
}

fn is_soul_gem_package(o: &EndObservation) -> bool {
    o.package
        .as_ref()
        .is_some_and(|p| is_soul_gem_stack(&p.stackable_items))
}

/// 0 for Petty (SoulGem1) .. 9 for Transcendent (SoulGem10).
fn soul_gem_grade(id: &Uuid) -> Option<usize> {
    let id = id.to_string();
    SOUL_GEMS.iter().position(|g| *g == id)
}

/// A retail soul-gem stack paid at `observed_level`, moved to `level`: one grade
/// down per ten levels below the observation (rounded), never below Petty, same
/// count. Never moved UP — it is only used for characters below every gem
/// observation.
///
/// The slope is retail's own: its `/end` stacks went Greater-Grand at level 66 and
/// Glorious at 79 and 93, and its enemy corpses dropped Common to Greater gems at
/// enemy level 40-45 (`enemy_loot.json`, tables 871c2e9b and 9217b4cd) — which is
/// what this gives a level-43 character from those five stacks.
fn regrade_soul_gems(
    stacks: &HashMap<Uuid, u64>,
    observed_level: u64,
    level: u64,
) -> HashMap<Uuid, u64> {
    let shift = (observed_level.saturating_sub(level) + 5) / 10;
    let mut out = HashMap::new();
    for (id, count) in stacks {
        let to = match soul_gem_grade(id) {
            Some(grade) => {
                Uuid::parse_str(SOUL_GEMS[grade.saturating_sub(shift as usize)]).unwrap()
            }
            None => *id,
        };
        *out.entry(to).or_default() += count;
    }
    out
}

/// The ten soul gems, Petty (SoulGem1) to Transcendent (SoulGem10).
const SOUL_GEMS: [&str; 10] = [
    "19ce1a65-057f-4f34-a0ed-27de7c085662",
    "790a188b-3fa0-4f38-99d9-bc8d3675bc46",
    "eca5bd64-5e5d-4d0d-bfa3-b6fd427be029",
    "1ba210b4-8cca-4f2f-b942-8fab80a52fd8",
    "3932e499-441e-4c6d-b671-9a03131ebe6f",
    "a1d41da0-51e0-4a80-ba9a-b8e9046be27e",
    "a3351353-f613-4368-bac7-05783f857b07",
    "68d7941e-8c8d-47bf-9f66-becb058f1817",
    "bafe6ed5-6473-4a4c-aef5-421d3af5c8cb",
    TRANSCENDENT_SOUL_GEM,
];

/// Transcendent Soul Gem (SoulGem10).
///
/// NOT FROM A CAPTURE. None of the 18 captured retail `/end`s paid one (their gem
/// stacks were 4-6 Greater, Grand, Elevated or Glorious). Three retail end screens
/// at level 82-95 show it paid ×4 (report #383, [`screenshot_end_packages`]), and
/// those join the top band's pool as observations; the upgrade below is kept for
/// the counts above 4 ("up to 7"). #294's reporter, a
/// level-100 player, reports retail's `/end` paying "up to 7 greater, glorious or
/// transcendent soul gems, but not every run", backed by a screenshot, and that
/// players on Discord put the highest count at 7. The APK's server-only
/// `AbyssScaling_Backend.PackageRewardTier` has an `_upgradeChance` the captures
/// cannot measure. So: the retail gem frequency is kept as it was, and a gem stack
/// is upgraded to 4-7 Transcendent one time in [`TRANSCENDENT_ONE_IN`] — an
/// assumption sized so that the 5 captured high-level gem stacks containing none is
/// unremarkable (0.8^5 = 0.33).
pub const TRANSCENDENT_SOUL_GEM: &str = "d94bab85-53d5-4c9c-a637-acd94fc66c98";

/// One soul-gem stack in this many is Transcendent — see [`TRANSCENDENT_SOUL_GEM`].
pub const TRANSCENDENT_ONE_IN: u64 = 5;

/// The number of observations behind a rung, for tests and diagnostics.
pub fn rung_observations(score: u32) -> u64 {
    corpus()
        .rungs
        .iter()
        .find(|r| r.score == score)
        .map(|r| r.observations)
        .unwrap_or(0)
}

/// The next rung a run has NOT yet reached, and what it grants.
///
/// Retail sends exactly one entry — the next unreached rung — in 707 of 707
/// observed responses, so this returns one rung and not the ladder. Past 650 the
/// ladder continues ([`END_REWARDS_SCORE_DELTA`]), so a run always has a next rung:
/// an empty list hangs the client's gauge (#424). `None` only for a score no ladder
/// step lies above (non-finite, or past [`MAX_END_RUNGS`]).
pub fn next_future_reward(
    score: f64,
    character_level: u64,
    run_seed: i64,
) -> Option<(u32, RewardGrant)> {
    let at = ladder().find(|rung| f64::from(*rung) > score)?;
    let rung = rung_at(at)?;
    Some((at, rung_reward(rung, at, character_level, run_seed)))
}

/// Every rung a score has reached (`score >= rung`), lowest first.
///
/// The complement of [`next_future_reward`]'s selection: a rung stops being
/// advertised at exactly the score at which it counts as reached, so a rung is
/// never both advertised and paid, and never neither.
pub fn reached_rungs(score: f64) -> impl Iterator<Item = u32> {
    ladder().take_while(move |rung| f64::from(*rung) <= score)
}

/// What one rung grants this run — the very reward [`next_future_reward`]
/// advertised for it, because both resolve through [`rung_reward`] with the same
/// seed. `None` for a score that is not a rung.
pub fn future_reward_for_rung(
    rung_score: u32,
    character_level: u64,
    run_seed: i64,
) -> Option<RewardGrant> {
    let rung = rung_at(rung_score)?;
    Some(rung_reward(rung, rung_score, character_level, run_seed))
}

/// Rung results seen on retail screenshots rather than in a capture, by rung.
///
/// Rung 70, level 63: Giant's Toe ×29 — the end screen of a level-63, floor-68 run
/// (#371's screenshots, see [`mid_level_soul_gems`]). It is a rung-70 stack: rung 70
/// paid 27-35 at level 66-100 in every capture, while `/end` packages were 4-19.
/// The captures alone hold one Giant's Toe in seven level-60+ rung-70 draws against
/// four Nightshade, which report #381 calls too much Nightshade.
///
/// Rungs 35 and 70, levels 82-95 — three more retail end screens ("INTO THE ABYSS —
/// REWARDS", players' Discord posts of 2024-10-11 and 2025-02-27, tracker #383):
///
/// * level 92, floor 150, 3 kills: Wooden Chest, Transcendent Soul Gem ×4,
///   **Frost Salts ×6**, and a tile cut off at the right edge whose name starts
///   "M". It is not encoded: the screenshot does not say what it is.
/// * level 95, floor 150, 3 kills: Transcendent Soul Gem ×4, **Nightshade ×30**,
///   **Imp Stool ×6** (the left edge may hide a tile: the rung-50 Wooden Chest).
/// * level 82, floor 136, 1 kill: Wooden Chest, Transcendent Soul Gem ×4,
///   **Honeycomb ×5**.
///
/// WHICH SLOT EACH TILE IS. An end screen lists every rung the run reached plus the
/// `/end` package, and `/end` pays ONE stack (16 of 16 paid captures). The Wooden
/// Chest is rung 50 (tier 1, every capture), so each run also reached rung 35 and
/// its reward is on the screen. The level-82 screen has three tiles: the chest, the
/// gems and the Honeycomb. Rung 35 never paid a soul gem (25 captures), so the
/// Honeycomb ×5 is rung 35 and the Transcendent ×4 is `/end` — see
/// [`screenshot_end_packages`]. The same holds for the Frost Salts ×6 and Imp Stool ×6,
/// which are also rung-35 sized (top-band rung 35 paid Fire Salts, Imp Stool, Void
/// Salts, Honeycomb and Glow Dust ×5-6). Nightshade ×30 is a rung-70 stack (27-35;
/// `/end` packages were 4-19). The kills agree: a deep-floor kill scores 30, ×2 for
/// a boss, so one boss reaches rung 50 but not 70 (the level-82 screen: rungs 35 and
/// 50), and three kills reach 70 but not 95 (the level-92/95 screens: rungs 35, 50
/// and 70 — so the cut-off "M…" tile is most likely the level-92 run's rung 70).
fn screenshot_results(rung: u32) -> &'static [LevelledResult] {
    static RUNG_35: std::sync::OnceLock<Vec<LevelledResult>> = std::sync::OnceLock::new();
    static RUNG_70: std::sync::OnceLock<Vec<LevelledResult>> = std::sync::OnceLock::new();
    let seen = |level: u64, item: &str, count: u64| LevelledResult {
        level,
        reward: one_stack(item, count),
    };
    match rung {
        35 => RUNG_35.get_or_init(|| {
            vec![
                seen(92, FROST_SALTS, 6), // #383, level 92, floor 150, 3 kills
                seen(95, IMP_STOOL, 6),   // #383, level 95, floor 150, 3 kills
                seen(82, HONEYCOMB, 5),   // #383, level 82, floor 136, 1 kill
            ]
        }),
        70 => RUNG_70.get_or_init(|| {
            vec![
                seen(63, GIANTS_TOE, 29), // #371, level 63, floor 68
                seen(95, NIGHTSHADE, 30), // #383, level 95, floor 150, 3 kills
            ]
        }),
        _ => &[],
    }
}

/// `/end` packages seen on retail screenshots rather than in a capture: the three
/// #383 end screens above each paid **Transcendent Soul Gem ×4** at `/end` (levels 92,
/// 95 and 82). They join the top band's captured packages as three more observations,
/// so a level-49+ `/end` is drawn from 13 retail packages instead of 10. They are
/// NOT counted in the pooled capture rate a band without gem packages of its own is
/// paid gems at (below level 39): that rate is the captures', and these three are
/// all top-band.
fn screenshot_end_packages() -> &'static [EndObservation] {
    static END: std::sync::OnceLock<Vec<EndObservation>> = std::sync::OnceLock::new();
    END.get_or_init(|| {
        [92u64, 95, 82]
            .into_iter()
            .map(|level| EndObservation {
                level,
                package: Some(one_stack(TRANSCENDENT_SOUL_GEM, 4)),
            })
            .collect()
    })
}

fn one_stack(item: &str, count: u64) -> ObservedReward {
    ObservedReward {
        stackable_items: HashMap::from([(Uuid::parse_str(item).unwrap(), count)]),
        items: Vec::new(),
    }
}

const FROST_SALTS: &str = "05b4dd6b-796f-4088-a772-0e33ea3db976";
const IMP_STOOL: &str = "07f380dd-f123-4ef7-9b12-8b9fdb03c3e1";
const HONEYCOMB: &str = "7116a2a8-ac2d-4cd9-8b7c-b80c397d3f50";
const NIGHTSHADE: &str = "4d7420db-8042-4946-a43f-e0b3bd9bec81";
const GIANTS_TOE: &str = "a4d5e792-5a27-4bb3-851f-e0917c0962db";

/// Report #381: "in the Abyss, instead of Pearls, there should be Diamonds and
/// Atronite". Rungs 190 and 490 were never captured for a level 20-59 character,
/// and [`level_pool`] lent a level 20-36 one the nearest observations in level —
/// the level-3/7 runs: one Pearl, seven Steel Ingots, one Petty Soul Gem. Lending
/// from the level-66/81 runs instead pays Emerald, Malachite and a soul gem, the
/// gem moved down to the character's level ([`regrade_soul_gems`]).
///
/// Only for a pool [`level_pool`] borrowed from a band BELOW the character's, so
/// every character it already served from its own band or from above (37-100,
/// the level-43 and level-100 runs) draws exactly as before. The rung-260 gear is
/// not lent upwards: a level-66 weapon is no fitter for a level-21 character than
/// a level-7 one is. Returns the pool and the lowest level in it.
fn borrow_from_above<'a>(
    observations: &[&'a LevelledResult],
    pool: &[&'a LevelledResult],
    level: u64,
) -> Option<(Vec<&'a LevelledResult>, u64)> {
    let own = character_band(level);
    let pool_band = band(pool.first()?.level);
    if pool_band >= own {
        return None;
    }
    let above = observations
        .iter()
        .map(|o| band(o.level))
        .filter(|b| *b > own)
        .min()?;
    let lent: Vec<&LevelledResult> = observations
        .iter()
        .copied()
        .filter(|o| band(o.level) == above)
        .collect();
    let lowest = lent.iter().map(|o| o.level).min()?;
    Some((lent, lowest))
}

/// The single resolution of a rung's reward, shared by the advertisement and the
/// grant. The draw is a function of the run seed and the rung only — never of
/// the score that selected it — so advertising and paying cannot disagree.
/// From level 45 (#432; 49 under #398) a rung pays what it pays a level-100 character — its chest
/// at level 100, its stack from the level-100 pool — with one exception kept on
/// purpose: a level 49-59 character still has #371's extra Grand Soul Gem among the
/// results beside the golden chest, which level 100 does not. Paying exactly level
/// 100 would take that away, and rewards are never narrowed without HauDrauf.
///
/// `at` is the score the rung pays at. It is `rung.score` for a measured rung; a rung
/// past the ladder's end draws from the pool of the rung it repeats ([`END_CYCLE`])
/// and seeds with its own score, so 970 and 1450 are separate draws (#424).
fn rung_reward(rung: &Rung, at: u32, real_level: u64, run_seed: i64) -> RewardGrant {
    let mut grant = rung_reward_drawn(rung, at, real_level, run_seed);
    // Smithing materials instead of the rung-260 armour (#964), before #438 sizes them.
    crate::features::abyss_smithing::pay_rung(
        &mut grant,
        real_level,
        mix((run_seed as u64) ^ u64::from(at).rotate_left(17) ^ 0x0964_7E40),
    );
    // The three best soul gems at 45-48 (owner-approved deviation from retail, #388).
    crate::features::beginner_economy::top_soul_gems(
        &mut grant.stackable_items,
        i64::try_from(real_level).unwrap_or(i64::MAX),
        mix((run_seed as u64) ^ u64::from(at).rotate_left(17) ^ 0x388_7E40),
    );
    // Levels 45-100: effect ingredients 30, tempering 1, dragon 1-7 (HauDrauf, #438).
    crate::features::high_level_materials::pay_rewards(
        &mut grant.stackable_items,
        i64::try_from(real_level).unwrap_or(i64::MAX),
        mix((run_seed as u64) ^ u64::from(at).rotate_left(17) ^ 0x0438_7E40),
    );
    grant
}

/// [`rung_reward`] as drawn, before #388's soul gems.
fn rung_reward_drawn(rung: &Rung, at: u32, real_level: u64, run_seed: i64) -> RewardGrant {
    let character_level = crate::features::loot_level::effective_loot_level_u64(real_level);
    let mut grant = RewardGrant::default();

    if rung.kind == "chest" {
        // Deterministic: fixed tier, and the chest takes the character's own
        // level. `id` stays None so the treasury assigns its own, and so the
        // wire reads {"level":N,"tier":T} exactly as retail sent it.
        grant.chests.push(RewardChest {
            id: None,
            tier: rung.tier.unwrap_or(1),
            level: character_level,
        });
        return grant;
    }

    let screenshots = screenshot_results(rung.score);
    let observations: Vec<&LevelledResult> = rung.results.iter().chain(screenshots).collect();
    let mut pool: Vec<&LevelledResult> = level_pool(&observations, character_level, |r| r.level)
        .into_iter()
        .copied()
        .collect();
    // A material rung the character's band never showed us borrows from the band
    // ABOVE rather than below (report #381) — see [`borrow_from_above`].
    let mut regrade_from: Option<u64> = None;
    if rung.kind == "stackableItems" {
        if let Some((above, lowest)) = borrow_from_above(&observations, &pool, character_level) {
            pool = above;
            regrade_from = Some(lowest);
        }
    }
    if pool.is_empty() {
        // A rung we somehow hold no observation for advertises nothing rather
        // than inventing a reward. The score still shows, which is what the
        // player is climbing towards.
        return grant;
    }

    let seed = mix((run_seed as u64) ^ (u64::from(at)).rotate_left(29));
    // By the rung it repeats, so a 490 past the ladder's end ([`END_CYCLE`]) keeps
    // 490's extra result; for a measured rung `rung.score` is `at`.
    let extra = grand_gem_beside_the_golden_chest(rung.score, real_level);
    let mut candidates: Vec<&ObservedReward> = pool.iter().map(|r| &r.reward).collect();
    if let Some(grand) = &extra {
        candidates.push(grand);
    }
    let drawn = candidates[(seed % candidates.len() as u64) as usize];

    grant.stackable_items = match regrade_from {
        Some(observed) => regrade_soul_gems(&drawn.stackable_items, observed, character_level),
        None => drawn.stackable_items.clone(),
    };
    for (ordinal, item) in drawn.items.iter().enumerate() {
        grant.items.push(RewardItem {
            id: instance_uuid(seed, ordinal),
            item: item.clone(),
        });
    }
    grant
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The corpus must be compiled in and hold the ladder that was measured.
    /// Everything below is vacuous without it.
    #[test]
    fn the_ladder_is_the_one_that_was_measured() {
        let scores: Vec<u32> = corpus().rungs.iter().map(|r| r.score).collect();
        assert_eq!(scores, ABYSS_LADDER.to_vec());
        assert_eq!(corpus().rungs.len(), 10);
    }

    /// THE BUG: every rung above the first advertised nothing, because static
    /// data held one rung. Each rung must now produce a reward.
    #[test]
    fn every_rung_advertises_something() {
        for (i, score) in ABYSS_LADDER.iter().enumerate() {
            // a score just below this rung selects it
            let below = f64::from(*score) - 1.0;
            let (picked, grant) = next_future_reward(below, 40, 12345)
                .unwrap_or_else(|| panic!("rung {score} advertised nothing"));
            assert_eq!(picked, *score, "rung {i} selected the wrong score");
            assert!(
                !grant.stackable_items.is_empty()
                    || !grant.items.is_empty()
                    || !grant.chests.is_empty(),
                "rung {score} selected but granted nothing"
            );
        }
    }

    /// Retail sends the NEXT unreached rung, one entry — and past 650 there still is
    /// one (#424): an empty list throws in the client's reward handler.
    #[test]
    fn the_next_unreached_rung_is_selected() {
        assert_eq!(next_future_reward(0.0, 40, 1).unwrap().0, 35);
        assert_eq!(next_future_reward(35.0, 40, 1).unwrap().0, 50);
        assert_eq!(next_future_reward(36.0, 40, 1).unwrap().0, 50);
        assert_eq!(next_future_reward(649.0, 40, 1).unwrap().0, 650);
        assert_eq!(next_future_reward(650.0, 40, 1).unwrap().0, 810);
        assert_eq!(next_future_reward(809.9, 40, 1).unwrap().0, 810);
        assert_eq!(next_future_reward(810.0, 40, 1).unwrap().0, 970);
        assert_eq!(next_future_reward(9999.0, 40, 1).unwrap().0, 10_090);
        // A non-finite score ends the search instead of looping.
        assert!(next_future_reward(f64::INFINITY, 40, 1).is_none());
        assert!(next_future_reward(f64::NAN, 40, 1).is_none());
    }

    /// #424, the defect: Dwalin (level 77) passed 650 at ~kill 22 and scored 900-1000.
    /// From 650 on the server advertised `abyssFutureRewards: []`, which the client's
    /// `OnNewRewardInformationRecieved` indexes at [0] — so the rung-650 reward never
    /// showed and the gauge stuck. Every score a run can hold advertises a next rung
    /// with a reward in it, at every level, and pays exactly what it advertised.
    #[test]
    fn every_score_past_650_still_advertises_a_rung_that_pays() {
        for level in [1u64, 9, 40, 49, 77, 100] {
            for seed in [1i64, 0x5EED_294, -42] {
                let mut score = 640.0;
                while score < 5_000.0 {
                    let (rung, advertised) = next_future_reward(score, level, seed)
                        .unwrap_or_else(|| panic!("nothing advertised at {score}, level {level}"));
                    assert!(f64::from(rung) > score);
                    assert!(
                        !advertised.stackable_items.is_empty()
                            || !advertised.items.is_empty()
                            || !advertised.chests.is_empty(),
                        "rung {rung} advertises an empty reward at level {level}"
                    );
                    assert_eq!(future_reward_for_rung(rung, level, seed), Some(advertised));
                    score += 7.5;
                }
            }
        }
    }

    /// Past 650 a rung lies every [`END_REWARDS_SCORE_DELTA`], and they pay in turn a
    /// golden chest, a draw from 490's pool and one from 650's (#424, [`END_CYCLE`]).
    #[test]
    fn rungs_past_650_step_by_the_end_delta() {
        let past: Vec<u32> = ladder().skip(ABYSS_LADDER.len()).take(3).collect();
        assert_eq!(past, vec![810, 970, 1130]);
        assert!(
            future_reward_for_rung(811, 40, 1).is_none(),
            "811 is not a rung"
        );
        assert!(future_reward_for_rung(650 + 160 * MAX_END_RUNGS, 40, 1).is_some());
        assert!(future_reward_for_rung(650 + 160 * (MAX_END_RUNGS + 1), 40, 1).is_none());
    }

    /// Every result a measured rung can pay a character of `level`, over many runs.
    fn pool_of(rung: u32, level: u64) -> Vec<RewardGrant> {
        let mut seen: Vec<RewardGrant> = Vec::new();
        for seed in -200i64..200 {
            let mut grant = future_reward_for_rung(rung, level, seed).unwrap();
            for item in &mut grant.items {
                item.id = Uuid::nil();
            }
            if !seen.contains(&grant) {
                seen.push(grant);
            }
        }
        seen
    }

    /// #424, Durin: "the first golden chest rewarded two materials, then a second
    /// golden chest, then two materials, then a third golden chest". Past 650 the
    /// rungs cycle golden chest → 490's pool → 650's pool, from 810 on, at every level.
    #[test]
    fn past_650_a_golden_chest_comes_every_third_rung() {
        for level in [1u64, 9, 40, 49, 77, 100] {
            let pools = END_CYCLE.map(|rung| pool_of(rung, level));
            for seed in [1i64, 3, 0x5EED_294, -42] {
                let golden = future_reward_for_rung(360, level, seed).unwrap();
                let past: Vec<u32> = ladder().skip(ABYSS_LADDER.len()).take(12).collect();
                for (k, rung) in past.iter().enumerate() {
                    let mut paid = future_reward_for_rung(*rung, level, seed).unwrap();
                    if k % 3 == 0 {
                        assert_eq!(paid, golden, "rung {rung}, level {level}: the golden chest");
                        continue;
                    }
                    assert!(
                        paid.chests.is_empty(),
                        "rung {rung}, level {level}: a material, not a chest"
                    );
                    for item in &mut paid.items {
                        item.id = Uuid::nil();
                    }
                    assert!(
                        pools[k % 3].contains(&paid),
                        "rung {rung}, level {level}: not from {}'s pool",
                        END_CYCLE[k % 3]
                    );
                }
                let golden_rungs: Vec<u32> = past
                    .iter()
                    .copied()
                    .filter(|r| {
                        !future_reward_for_rung(*r, level, seed)
                            .unwrap()
                            .chests
                            .is_empty()
                    })
                    .collect();
                assert_eq!(golden_rungs, vec![810, 1290, 1770, 2250], "level {level}");
            }
        }
    }

    /// The golden chest past 650 is rung 360's: tier 3, at the character's level —
    /// level 100's from 45 on (#398 from 49; #432 from 45), as at 360.
    #[test]
    fn the_golden_chest_past_650_is_rung_360s() {
        for (level, chest_level) in [
            (9u64, 9u64),
            (40, 40),
            (44, 44),
            (45, 100),
            (48, 100),
            (49, 100),
            (77, 100),
            (100, 100),
        ] {
            let chest = future_reward_for_rung(810, level, 7).unwrap();
            assert_eq!(chest.chests.len(), 1);
            assert_eq!(chest.chests[0].tier, 3, "level {level}");
            assert_eq!(chest.chests[0].level, chest_level, "level {level}");
            assert!(chest.stackable_items.is_empty() && chest.items.is_empty());
        }
    }

    /// The chest rungs are the deterministic ones: fixed tier, and the chest is
    /// cut to the character's own level. 72 of 72 observations. From level 49 that
    /// level is the one the character is paid as, 100 (#398).
    #[test]
    fn chest_rungs_take_the_characters_level() {
        for (rung, tier) in [(50u32, 1u64), (360, 3)] {
            for level in [1u64, 7, 40, 66, 100] {
                let (picked, grant) =
                    next_future_reward(f64::from(rung) - 1.0, level, 999).unwrap();
                assert_eq!(picked, rung);
                assert_eq!(grant.chests.len(), 1, "rung {rung} must grant one chest");
                assert_eq!(grant.chests[0].tier, tier, "rung {rung} tier");
                assert_eq!(
                    grant.chests[0].level,
                    crate::features::loot_level::effective_loot_level_u64(level),
                    "rung {rung} must cut the chest to the character's (paid-as) level"
                );
                assert!(grant.chests[0].id.is_none(), "the treasury assigns the id");
                assert!(grant.stackable_items.is_empty() && grant.items.is_empty());
            }
        }
    }

    /// The client re-reads the run while it plays and must be advertised the
    /// same reward every time. A random draw per request would change it.
    #[test]
    fn the_draw_is_stable_within_a_run() {
        for seed in [1i64, 77, -9000, i64::MAX] {
            for rung in ABYSS_LADDER {
                let a = next_future_reward(f64::from(rung) - 1.0, 50, seed).unwrap();
                let b = next_future_reward(f64::from(rung) - 1.0, 50, seed).unwrap();
                assert_eq!(a.0, b.0);
                assert_eq!(a.1.stackable_items, b.1.stackable_items, "rung {rung}");
                assert_eq!(
                    a.1.items.iter().map(|i| i.id).collect::<Vec<_>>(),
                    b.1.items.iter().map(|i| i.id).collect::<Vec<_>>(),
                    "rung {rung} gear instance ids must not move between reads"
                );
            }
        }
    }

    /// Different runs must not all be shown the same thing, or the pool is
    /// decorative. Checked on the rung with the most distinct results.
    #[test]
    fn different_runs_draw_different_rewards() {
        let mut seen = std::collections::HashSet::new();
        for seed in 0..200i64 {
            let (_, grant) = next_future_reward(34.0, 50, seed).unwrap();
            let mut key: Vec<_> = grant
                .stackable_items
                .iter()
                .map(|(k, v)| (*k, *v))
                .collect();
            key.sort();
            seen.insert(format!("{key:?}"));
        }
        assert!(
            seen.len() > 5,
            "rung 35 has 17 distinct observed results but 200 runs drew only {}",
            seen.len()
        );
    }

    /// Gear at rung 260 must come out as a real item with a fresh instance id. Since
    /// #964 the paid rung is a smithing stack instead ([`crate::features::abyss_smithing`]);
    /// the draw underneath it, which `ENABLED = false` pays again, still mints gear.
    #[test]
    fn gear_rungs_mint_an_instance_id() {
        let mut ids = std::collections::HashSet::new();
        let mut with_gear = 0;
        for seed in 0..60i64 {
            let (score, _) = next_future_reward(259.0, 50, seed).unwrap();
            assert_eq!(score, 260);
            let grant = rung_reward_drawn(rung_at(260).unwrap(), 260, 50, seed);
            for item in &grant.items {
                with_gear += 1;
                assert!(!item.item.item_template_id.is_nil());
                assert_eq!(item.id.get_version_num(), 4);
                ids.insert(item.id);
            }
        }
        assert!(with_gear > 0, "rung 260 granted no gear at all");
        assert!(ids.len() > 1, "every run was handed the same instance id");
    }

    /// #964 replaces every rung item, which is right only while the rung corpus
    /// holds weapons, armour and shields alone — no jewellery to keep.
    #[test]
    fn every_rung_item_is_a_weapon_armour_or_shield() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../deploy/static/parsed.json");
        let game_data: crate::game_data::GameData =
            serde_json::from_str(&std::fs::read_to_string(path).expect("read parsed.json"))
                .expect("parse game data");
        let mut seen = 0;
        for rung in &corpus().rungs {
            for result in &rung.results {
                for item in &result.reward.items {
                    seen += 1;
                    assert!(
                        crate::features::abyss_smithing::is_replaced_gear(
                            &game_data,
                            &item.item_template_id
                        ),
                        "rung {}: {} is not a weapon, armour or shield",
                        rung.score,
                        item.item_template_id
                    );
                }
            }
        }
        assert!(seen > 0, "the rung corpus holds no gear: the test is vacuous");
    }

    /// The thin rungs are recorded as thin. If an observation count silently
    /// went to zero the corpus was rebuilt wrong.
    #[test]
    fn every_rung_records_how_thin_it_is() {
        for score in ABYSS_LADDER {
            assert!(
                rung_observations(score) > 0,
                "rung {score} claims zero observations"
            );
        }
        assert_eq!(rung_observations(35), 25, "25 retail runs reached rung 35");
        assert_eq!(rung_observations(70), 13, "13 retail runs reached rung 70");
        assert_eq!(rung_observations(650), 1, "one retail run reached rung 650");
    }

    /// The grant and the advertisement resolve through one function: whatever a
    /// rung was advertised as is exactly what it pays.
    #[test]
    fn a_rung_pays_what_it_advertised() {
        for seed in [1i64, 77, -9000, i64::MAX] {
            for rung in ABYSS_LADDER {
                let (score, advertised) =
                    next_future_reward(f64::from(rung) - 1.0, 42, seed).unwrap();
                assert_eq!(score, rung);
                let paid = future_reward_for_rung(rung, 42, seed).unwrap();
                assert_eq!(paid, advertised, "rung {rung} seed {seed}");
            }
        }
        assert!(
            future_reward_for_rung(36, 42, 1).is_none(),
            "36 is not a rung"
        );
    }

    /// A rung is reached at exactly the score where it stops being advertised.
    #[test]
    fn reached_rungs_complement_the_advertised_one() {
        assert_eq!(reached_rungs(34.9).count(), 0);
        assert_eq!(reached_rungs(35.0).collect::<Vec<_>>(), vec![35]);
        assert_eq!(reached_rungs(69.0).collect::<Vec<_>>(), vec![35, 50]);
        assert_eq!(
            reached_rungs(650.0).collect::<Vec<_>>(),
            ABYSS_LADDER.to_vec()
        );
        let mut past_the_end = ABYSS_LADDER.to_vec();
        past_the_end.extend([810, 970]);
        assert_eq!(reached_rungs(1_129.0).collect::<Vec<_>>(), past_the_end);
        assert_eq!(
            reached_rungs(f64::INFINITY).count(),
            ABYSS_LADDER.len() + MAX_END_RUNGS as usize
        );
        for score in [
            0.0, 34.0, 35.0, 49.9, 50.0, 300.0, 650.0, 809.0, 810.0, 2_000.0,
        ] {
            let next = next_future_reward(score, 1, 1).map(|(s, _)| s);
            let last_reached = reached_rungs(score).last();
            if let Some(next) = next {
                assert!(f64::from(next) > score);
                assert!(last_reached.is_none_or(|r| r < next));
            }
        }
    }

    fn uuid(s: &str) -> Uuid {
        Uuid::parse_str(s).unwrap()
    }

    const NIGHTSHADE: &str = "4d7420db-8042-4946-a43f-e0b3bd9bec81";
    const GIANTS_TOE: &str = "a4d5e792-5a27-4bb3-851f-e0917c0962db";
    const CHAURUS_CHITIN: &str = "8ef9f10c-3c46-492c-9a00-29fd1626d85e";
    const MALACHITE_INGOT: &str = "85ed5500-3581-4699-8095-4b5ff6514355";
    const GARLIC: &str = "fbf96b07-e9aa-4157-8761-10179fa05138";
    const BRASS_INGOT: &str = "92b77b2f-bd33-469f-8aad-8a228b9537eb";
    /// Greater, Elevated, Grand, Glorious — the four retail `/end` paid.
    const SOUL_GEMS_PAID: [&str; 4] = [
        "a1d41da0-51e0-4a80-ba9a-b8e9046be27e",
        "a3351353-f613-4368-bac7-05783f857b07",
        "68d7941e-8c8d-47bf-9f66-becb058f1817",
        "bafe6ed5-6473-4a4c-aef5-421d3af5c8cb",
    ];
    /// Every soul gem, Petty to Transcendent.
    const ALL_SOUL_GEMS: [&str; 10] = [
        "19ce1a65-057f-4f34-a0ed-27de7c085662",
        "790a188b-3fa0-4f38-99d9-bc8d3675bc46",
        "eca5bd64-5e5d-4d0d-bfa3-b6fd427be029",
        "1ba210b4-8cca-4f2f-b942-8fab80a52fd8",
        "3932e499-441e-4c6d-b671-9a03131ebe6f",
        "a1d41da0-51e0-4a80-ba9a-b8e9046be27e",
        "a3351353-f613-4368-bac7-05783f857b07",
        "68d7941e-8c8d-47bf-9f66-becb058f1817",
        "bafe6ed5-6473-4a4c-aef5-421d3af5c8cb",
        "d94bab85-53d5-4c9c-a637-acd94fc66c98",
    ];

    fn single_stack(grant: &RewardGrant) -> (Uuid, u64) {
        assert_eq!(
            grant.stackable_items.len(),
            1,
            "one stack per draw: {:?}",
            grant.stackable_items
        );
        let (k, v) = grant.stackable_items.iter().next().unwrap();
        (*k, *v)
    }

    /// #294: "at floor 149 ... then either Nightshade, Giant's Toe or Moon Sugar".
    /// Retail's rung 70 for a level 66-100 character: Nightshade x4, Giant's Toe,
    /// Chaurus Chitin, Malachite Ingot — 27-35 of them. Never the level-3/7 results.
    #[test]
    fn a_level_100_character_draws_rung_70_from_the_high_level_table() {
        let allowed = [NIGHTSHADE, GIANTS_TOE, CHAURUS_CHITIN, MALACHITE_INGOT].map(uuid);
        let mut seen = std::collections::HashSet::new();
        for seed in 0..500i64 {
            let grant = future_reward_for_rung(70, 100, seed).unwrap();
            let (item, count) = single_stack(&grant);
            assert!(
                allowed.contains(&item),
                "seed {seed}: level 100 drew {item}"
            );
            assert!(
                (27..=35).contains(&count),
                "seed {seed}: {count} is outside retail's 27-35"
            );
            seen.insert(item);
        }
        assert!(seen.contains(&uuid(NIGHTSHADE)) && seen.contains(&uuid(GIANTS_TOE)));
    }

    /// Report #381: "the share of Nightshade is too high, it should alternate more
    /// with Giant's Toe". The captures alone gave a level-60+ character Nightshade
    /// 4 times in 7 and Giant's Toe once; with the level-63 screenshot it is 4 in 8
    /// and 2 in 8, and with #383's level-95 Nightshade ×30 screenshot 5 in 9 and 2 in
    /// 9. The level-43 (20-59) pool, which has no Giant's Toe in retail, is untouched.
    #[test]
    fn rung_70_alternates_nightshade_with_giants_toe_at_high_level() {
        let draws = 4000i64;
        let share = |level: u64, id: &str| {
            (0..draws)
                .filter(|seed| {
                    single_stack(&future_reward_for_rung(70, level, *seed).unwrap()).0 == uuid(id)
                })
                .count() as f64
                / draws as f64
        };
        let (nightshade, toe) = (share(100, NIGHTSHADE), share(100, GIANTS_TOE));
        println!("rung 70, level 100: Nightshade {nightshade:.3}, Giant's Toe {toe:.3}");
        assert!(
            (0.50..=0.61).contains(&nightshade),
            "Nightshade {nightshade}, retail 5/9"
        );
        assert!(
            (0.18..=0.27).contains(&toe),
            "Giant's Toe {toe}, retail 2/9"
        );
        assert_eq!(
            share(43, GIANTS_TOE),
            0.0,
            "level 43 keeps its own retail pool"
        );
        assert!((0.20..=0.30).contains(&share(43, NIGHTSHADE)));
    }

    /// Report #381: "in the Abyss, instead of Pearls, Diamonds and Atronite". Rungs
    /// 190 and 490 have no capture between level 20 and 59; a level 20-36 character
    /// was lent the level-3/7 results (Pearl, Steel Ingot, Petty Soul Gem) and is now
    /// lent the level-66/81 ones (Emerald, Malachite, a soul gem graded to its level).
    /// Level 7 keeps its own retail Pearl; level 43 and 100 draw exactly as before.
    #[test]
    fn a_mid_level_rung_190_and_490_are_never_a_pearl() {
        const PEARL: &str = "89ece62c-9ff6-470a-a152-d45ef4e0c222";
        const STEEL: &str = "b81952e0-c3c8-4a5c-92c0-8215d3eb71af";
        const EMERALD: &str = "4d1231be-d3fa-4282-81b2-0f7bed4aabff";
        let low = [PEARL, STEEL, ALL_SOUL_GEMS[0]].map(uuid);
        for level in [20u64, 25, 30, 36] {
            let mut seen = std::collections::HashSet::new();
            for seed in 0..400i64 {
                for rung in [190, 490] {
                    let (item, _) =
                        single_stack(&future_reward_for_rung(rung, level, seed).unwrap());
                    assert!(
                        !low.contains(&item),
                        "level {level} rung {rung} drew {item}"
                    );
                    if let Some(grade) = soul_gem_grade(&item) {
                        assert!(
                            grade <= 4,
                            "level {level}: soul gem grade {grade} is not regraded"
                        );
                    }
                    seen.insert(item);
                }
            }
            assert!(seen.contains(&uuid(EMERALD)), "level {level}: {seen:?}");
        }
        // Control: retail's own level-3/7 results still serve a level-7 character.
        let level_7: std::collections::HashSet<Uuid> = (0..200i64)
            .map(|seed| single_stack(&future_reward_for_rung(190, 7, seed).unwrap()).0)
            .collect();
        assert!(level_7.contains(&uuid(PEARL)));
        // Level 37+ was already lent the level-66/81 results; unchanged, gems ungraded.
        for level in [43u64, 100] {
            for seed in 0..200i64 {
                let (item, _) = single_stack(&future_reward_for_rung(490, level, seed).unwrap());
                assert!(!low.contains(&item));
                if let Some(grade) = soul_gem_grade(&item) {
                    assert!(grade >= 6, "level {level}: {item} was regraded");
                }
            }
        }
    }

    /// The low-level control: a level-7 character keeps retail's level 3-7 results.
    #[test]
    fn a_low_level_character_draws_rung_70_from_the_low_level_table() {
        let allowed = [GARLIC, BRASS_INGOT].map(uuid);
        for seed in 0..200i64 {
            let (item, count) = single_stack(&future_reward_for_rung(70, 7, seed).unwrap());
            assert!(allowed.contains(&item), "seed {seed}: level 7 drew {item}");
            assert!(count <= 6);
        }
    }

    /// Every rung resolves to something at every level, including the rungs a band
    /// has no retail observation for (rung 650 has one, at level 7).
    #[test]
    fn every_rung_pays_at_every_level() {
        for level in [1u64, 7, 19, 20, 40, 59, 60, 84, 100] {
            for rung in ABYSS_LADDER {
                let g = future_reward_for_rung(rung, level, 3).unwrap();
                assert!(
                    !g.stackable_items.is_empty() || !g.items.is_empty() || !g.chests.is_empty(),
                    "rung {rung} at level {level} paid nothing"
                );
            }
        }
        // A band without its own observation borrows the nearest one in level: a
        // level-50 character's rung 260 is the level-66/81 Glass gear, not Hide.
        // (The draw before #964 replaces the gear with a smithing stack.)
        let gear = rung_reward_drawn(rung_at(260).unwrap(), 260, 50, 1);
        assert!(!gear.items.is_empty());
        let hide_helmet = uuid("4a9fd901-aaf8-40bd-941e-971febf4daf8");
        assert!(
            gear.items
                .iter()
                .all(|i| i.item.item_template_id != hide_helmet)
        );
    }

    /// #294: "at the end of a run, randomly up to 7 greater, glorious or
    /// transcendent soul gems, but not every run". Retail, level 60 and up: 5 of 10
    /// captured packages were a soul-gem stack of 4-6 (Greater, Grand, Elevated,
    /// Glorious x2), and #383's three end screens add Transcendent ×4 — 8 gem stacks
    /// in 13. Transcendent above 4 (up to 7) is the reporter's and Discord's account
    /// — see [`TRANSCENDENT_SOUL_GEM`].
    #[test]
    fn the_end_soul_gem_roll_matches_retails_frequency_and_range() {
        let paid_kinds = SOUL_GEMS_PAID.map(uuid);
        let all_gems = ALL_SOUL_GEMS.map(uuid);
        let runs = 20_000;
        let mut gems = 0;
        let mut transcendent = 0;
        let mut counts = std::collections::BTreeSet::new();
        let mut kinds = std::collections::HashSet::new();
        for seed in 0..runs {
            let grant = end_package(100.0, 100, seed);
            let (item, count) = single_stack(&grant);
            if all_gems.contains(&item) {
                gems += 1;
                if item == uuid(TRANSCENDENT_SOUL_GEM) {
                    transcendent += 1;
                    assert!(
                        END_SOUL_GEM_COUNT.contains(&count),
                        "seed {seed}: {count} transcendent, #407: 3 to 7"
                    );
                    counts.insert(count);
                } else {
                    assert!(
                        paid_kinds.contains(&item),
                        "seed {seed}: a gem retail never paid: {item}"
                    );
                    assert!(
                        END_SOUL_GEM_COUNT.contains(&count),
                        "seed {seed}: {count} gems, #407: 3 to 7"
                    );
                }
                kinds.insert(item);
            }
        }
        let rate = f64::from(gems) / runs as f64;
        assert!(
            (0.57..=0.66).contains(&rate),
            "soul gems on {rate:.3} of level-100 /ends, retail 8/13"
        );
        assert_eq!(
            kinds.len(),
            5,
            "the four retail gem kinds and Transcendent come up"
        );
        // 3 of 8 gem stacks are #383's Transcendent ×4, and one of the other five in
        // five is upgraded to 4-7 Transcendent: 3/8 + 5/8 × 1/5 = 1/2.
        let upgraded = f64::from(transcendent) / f64::from(gems);
        assert!(
            (0.46..=0.54).contains(&upgraded),
            "transcendent on {upgraded:.3} of gem stacks"
        );
        assert_eq!(
            counts,
            END_SOUL_GEM_COUNT.collect(),
            "3 to 7 transcendent gems (#407)"
        );
    }

    /// Every gem stack `/end` pays a character of `level` over `runs` seeds, as
    /// `(kind, count)`, plus how many runs paid one.
    fn end_gems(level: u64, runs: i64) -> (Vec<(Uuid, u64)>, i64) {
        let all_gems = ALL_SOUL_GEMS.map(uuid);
        let mut out = Vec::new();
        for seed in 0..runs {
            let (item, count) = single_stack(&end_package(100.0, level, seed));
            if all_gems.contains(&item) {
                out.push((item, count));
            }
        }
        let n = out.len() as i64;
        (out, n)
    }

    /// Report #371: a level-43 character (Sephoris) was never paid a soul gem at
    /// `/end`, because the six retail packages below level 60 are all materials.
    /// The reporter: "from level 39 to 45, 3 Grand at the end". Levels 39-44 now
    /// get Grand on half their runs (3-7 of them since #407), and their band's
    /// retail material otherwise. Since board item 48 (HauDrauf, 2026-12-29) the gem
    /// is Elevated, as in a chest at these levels ([`END_GEM_CHEST_PARITY`]).
    #[test]
    fn levels_39_to_44_are_paid_three_to_seven_elevated_soul_gems() {
        let elevated = uuid(ALL_SOUL_GEMS[ELEVATED]);
        let materials: std::collections::HashSet<Uuid> = corpus()
            .end_package
            .observations
            .iter()
            .filter(|o| LEVEL_BANDS[1].contains(&o.level))
            .filter_map(|o| o.package.as_ref())
            .flat_map(|p| p.stackable_items.keys().copied())
            .collect();
        for level in [39u64, 43, 44] {
            let runs = 10_000;
            let (gems, n) = end_gems(level, runs);
            let counts: std::collections::BTreeSet<u64> = gems.iter().map(|g| g.1).collect();
            assert!(gems.iter().all(|g| g.0 == elevated), "level {level}: {gems:?}");
            assert_eq!(
                counts,
                END_SOUL_GEM_COUNT.collect(),
                "level {level}: 3 to 7 Elevated (#407)"
            );
            let rate = n as f64 / runs as f64;
            assert!(
                (0.45..=0.55).contains(&rate),
                "level {level}: gems on {rate:.3} of runs"
            );
            for seed in 0..2_000 {
                let (item, _) = single_stack(&end_package(100.0, level, seed));
                assert!(
                    item == elevated || materials.contains(&item),
                    "level {level} seed {seed}: {item}"
                );
            }
        }
    }

    /// The screenshot cases: retail's end screen paid Grand ×6 at level 47, and a
    /// single Grand at levels 57 and 58. From 45 (#432; 49 under #383/#398) `/end`
    /// is the top band's, level 100's for the same seed, and the level-57/58 single
    /// Grand is paid by the rungs beside the golden chest. Before #432, 45-48 drew
    /// 1-7 Greater, Elevated or Grand ("up to 7 of every kind"), re-graded to the
    /// three best by #388.
    #[test]
    fn levels_45_to_48_are_paid_level_100s_end_and_the_screenshots_are_reachable() {
        let grand = uuid(ALL_SOUL_GEMS[GRAND]);
        let at_100 = end_gems(100, 10_000);
        for level in [45u64, 47, 48] {
            assert_eq!(end_gems(level, 10_000), at_100, "level {level}");
        }
        let (at47, _) = end_gems(47, 10_000);
        assert!(
            at47.contains(&(grand, 6)),
            "level 47: retail's Grand ×6 never comes up"
        );
        for level in [57u64, 58] {
            let single_grand = (0..400i64).any(|seed| {
                [190u32, 490].iter().any(|rung| {
                    future_reward_for_rung(*rung, level, seed)
                        .unwrap()
                        .stackable_items
                        == HashMap::from([(grand, 1)])
                })
            });
            assert!(
                single_grand,
                "level {level}: retail's single Grand never comes up"
            );
        }
    }

    /// Report #407 (HauDrauf, 2026-10-17): "The number of soul gems at the end of
    /// the Abyss should be 3 to 7." At every character level 1-100, every soul-gem
    /// stack `/end` pays holds 3 to 7, each count comes up, and about one in five
    /// stacks holds each.
    #[test]
    fn every_end_soul_gem_stack_is_three_to_seven_at_every_level() {
        let all_gems = ALL_SOUL_GEMS.map(uuid);
        let mut counts = std::collections::BTreeMap::<u64, u64>::new();
        for level in 1..=100u64 {
            for seed in 0..400i64 {
                for (id, count) in end_package(100.0, level, seed).stackable_items {
                    if all_gems.contains(&id) {
                        assert!(
                            END_SOUL_GEM_COUNT.contains(&count),
                            "level {level} seed {seed}: {count} gems"
                        );
                        *counts.entry(count).or_default() += 1;
                    }
                }
            }
        }
        assert_eq!(
            counts.keys().copied().collect::<Vec<_>>(),
            END_SOUL_GEM_COUNT.collect::<Vec<_>>()
        );
        let stacks: u64 = counts.values().sum();
        for (count, n) in &counts {
            let share = *n as f64 / stacks as f64;
            assert!(
                (0.18..=0.22).contains(&share),
                "{count} gems on {share:.3} of {stacks} stacks"
            );
        }
    }

    /// Report #383: from level 49 every rung and the `/end` package draw what a
    /// level-100 character draws for the same seed — Giant's Toe at rung 70, the top
    /// band's soul gems at `/end` (Glorious, and the Transcendent upgrade). Chests
    /// take the character's level, and rungs 190/490 keep #371's extra Grand
    /// (39-59). #432 moved it to 45 (45 and 48 are checked with the rest); level 44
    /// is the control: it keeps the level 34-57 pool.
    #[test]
    fn from_level_45_every_reward_is_the_top_bands() {
        let giants_toe = uuid(GIANTS_TOE);
        let top_end: std::collections::HashSet<Uuid> = (0..2_000i64)
            .flat_map(|seed| end_package(100.0, 100, seed).stackable_items.into_keys())
            .collect();
        for level in [45u64, 48, 49, 50, 54, 57, 59] {
            for seed in 0..500i64 {
                for rung in [35u32, 70, 95, 135, 260, 650] {
                    assert_eq!(
                        future_reward_for_rung(rung, level, seed),
                        future_reward_for_rung(rung, 100, seed),
                        "level {level} rung {rung} seed {seed}"
                    );
                }
                assert_eq!(
                    end_package(100.0, level, seed),
                    end_package(100.0, 100, seed)
                );
            }
            let ends: std::collections::HashSet<Uuid> = (0..2_000i64)
                .flat_map(|seed| end_package(100.0, level, seed).stackable_items.into_keys())
                .collect();
            assert_eq!(
                ends, top_end,
                "level {level}: /end reaches every top-band package"
            );
        }
        for glorious_or_better in [ALL_SOUL_GEMS[8], TRANSCENDENT_SOUL_GEM] {
            assert!(
                top_end.contains(&uuid(glorious_or_better)),
                "{glorious_or_better} unreachable"
            );
        }
        let toe = |level: u64| {
            (0..500i64).any(|seed| {
                single_stack(&future_reward_for_rung(70, level, seed).unwrap()).0 == giants_toe
            })
        };
        assert!(toe(45), "level 45 never draws Giant's Toe at rung 70");
        assert!(!toe(44), "level 44 keeps the level 34-57 rung-70 pool");
        let quicksilver = uuid("e80bee76-f92c-4005-9eff-20d1e8c64d24");
        let quick = |level: u64| {
            (0..500i64).any(|seed| {
                single_stack(&future_reward_for_rung(70, level, seed).unwrap()).0 == quicksilver
            })
        };
        assert!(
            quick(44) && !quick(45),
            "Quicksilver at rung 70 is the level 20-48 pool's"
        );
    }

    /// Below 39 the re-graded retail stack still applies: a level-3 character is
    /// paid Petty or Lesser, a level-34 one no better than Common — one grade per
    /// ten levels below the retail stack, never below Petty, never Grand.
    #[test]
    fn soul_gems_below_39_follow_the_level() {
        for (level, allowed) in [(3u64, &ALL_SOUL_GEMS[0..2]), (34, &ALL_SOUL_GEMS[1..5])] {
            let allowed: Vec<Uuid> = allowed.iter().map(|s| uuid(s)).collect();
            let (gems, n) = end_gems(level, 5_000);
            assert!(n > 1_000, "level {level}: only {n} gem packages in 5000");
            for (item, _) in gems {
                assert!(allowed.contains(&item), "level {level}: {item}");
            }
        }
        // Re-grading is downward only, and leaves a material alone.
        let greater = HashMap::from([(uuid(ALL_SOUL_GEMS[5]), 4)]);
        assert_eq!(
            regrade_soul_gems(&greater, 66, 43),
            HashMap::from([(uuid(ALL_SOUL_GEMS[3]), 4)])
        );
        assert_eq!(regrade_soul_gems(&greater, 66, 80), greater);
        let lumber = HashMap::from([(uuid("f2ba4bb2-6a4a-4b4b-9d8e-2c2d4c5e6f70"), 9)]);
        assert_eq!(regrade_soul_gems(&lumber, 66, 3), lumber);
    }

    /// Report #371: "a Grand one before a golden chest, and one after". At levels
    /// 39-59 the rungs either side of the golden chest (190 and 490) can pay one
    /// Grand Soul Gem — one more result in the pool, so not every run — and the
    /// other rungs, and every other level, are untouched.
    #[test]
    fn a_grand_gem_can_come_beside_the_golden_chest_at_mid_levels() {
        let grand = uuid(ALL_SOUL_GEMS[GRAND]);
        assert_eq!(
            corpus()
                .rungs
                .iter()
                .find(|r| r.score == 360)
                .map(|r| r.tier),
            Some(Some(3))
        );
        for level in [39u64, 47, 58] {
            for rung in RUNGS_BESIDE_THE_GOLDEN_CHEST {
                let mut hits = 0;
                for seed in 0..3_000i64 {
                    let g = future_reward_for_rung(rung, level, seed).unwrap();
                    if g.stackable_items.get(&grand) == Some(&1) {
                        assert_eq!(g.stackable_items.len(), 1);
                        hits += 1;
                    }
                }
                assert!(
                    (700..=1300).contains(&hits),
                    "rung {rung} level {level}: Grand on {hits}/3000"
                );
            }
        }
        for (rung, level) in [(190u32, 38u64), (490, 60), (490, 100), (135, 47), (650, 47)] {
            for seed in 0..1_000i64 {
                let g = future_reward_for_rung(rung, level, seed).unwrap();
                assert!(
                    !g.stackable_items.contains_key(&grand),
                    "rung {rung} level {level} paid Grand"
                );
            }
        }
    }

    /// "The order should be random" (report #371: at level 100 the reporter only
    /// ever saw Glorious, then Transcendent). The display order of one end screen
    /// is the client's: `AbyssRewardsMenu.OnRewardsReady` sorts the rewards by
    /// `ItemRarityManager.GetItemRarityLevel` (`dump.cs`, the `<OnRewardsReady>b__1`
    /// comparer). What the server decides — which stack a run is paid — is a fresh
    /// draw per run, so consecutive runs at level 100 follow no fixed sequence:
    /// every gem kind comes up, and comes up after each of the others.
    #[test]
    fn the_end_gem_kind_follows_no_fixed_sequence_at_level_100() {
        let all_gems = ALL_SOUL_GEMS.map(uuid);
        let sequence: Vec<Uuid> = (0..4_000i64)
            .map(|seed| single_stack(&end_package(100.0, 100, seed)).0)
            .filter(|item| all_gems.contains(item))
            .collect();
        let kinds: std::collections::HashSet<Uuid> = sequence.iter().copied().collect();
        assert_eq!(kinds.len(), 5);
        let pairs: std::collections::HashSet<(Uuid, Uuid)> =
            sequence.windows(2).map(|w| (w[0], w[1])).collect();
        for a in &kinds {
            for b in &kinds {
                assert!(pairs.contains(&(*a, *b)), "{a} is never followed by {b}");
            }
        }
    }

    /// The share of `/end` packages paid to a character of `level` that are an
    /// enchanting ingredient ([`crate::util::dungeon::ENCHANTING_INGREDIENTS`]).
    fn end_enchanting_share(level: u64, runs: i64) -> f64 {
        let enchanting = (0..runs)
            .filter(|seed| {
                let (item, _) = single_stack(&end_package(100.0, level, *seed));
                crate::util::dungeon::ENCHANTING_INGREDIENTS.contains(&item.as_u128())
            })
            .count();
        enchanting as f64 / runs as f64
    }

    /// Report #383: from level 49 `/end` is the top band's, and that band pays an
    /// enchanting ingredient (Glow Dust, Fire Salts, Imp Stool) on 5 of its 13 retail
    /// packages — the 10 captured, which had 5, plus the three Transcendent ×4 end
    /// screens. Levels 49, 70 and 100 all draw it.
    #[test]
    fn from_level_49_end_sometimes_pays_an_enchanting_ingredient() {
        for level in [49u64, 59, 70, 100] {
            let share = end_enchanting_share(level, 20_000);
            println!("/end enchanting share, level {level}: {share:.4}");
            assert!(
                (0.35..=0.42).contains(&share),
                "level {level}: {share}, retail 5/13"
            );
        }
    }

    /// The three #383 end screens are each producible, whole, by one run of a
    /// character of the screenshot's level: the rung-35 stack, the rung-50 Wooden
    /// Chest at the character's level, the rung-70 Nightshade ×30 where the screen
    /// shows it, and Transcendent ×4 at `/end`.
    #[test]
    fn the_383_end_screens_are_producible_at_their_level() {
        let transcendent = HashMap::from([(uuid(TRANSCENDENT_SOUL_GEM), 4)]);
        let screens: [(u64, f64, &str, u64, Option<(&str, u64)>); 3] = [
            (92, 90.0, FROST_SALTS, 6, None),
            (95, 90.0, IMP_STOOL, 6, Some((NIGHTSHADE, 30))),
            (82, 60.0, HONEYCOMB, 5, None),
        ];
        // The screens' counts (third column) were retail's; from 45 an effect
        // ingredient is HauDrauf's 30 (#438), so the stack is that item at 30.
        for (level, score, item, _retail_count, seventy) in screens {
            let hit = (0..200_000i64).find(|seed| {
                let rung35 = future_reward_for_rung(35, level, *seed).unwrap();
                let chest = future_reward_for_rung(50, level, *seed).unwrap();
                let rung70 = future_reward_for_rung(70, level, *seed).unwrap();
                rung35.stackable_items
                    == HashMap::from([(
                        uuid(item),
                        crate::features::high_level_materials::EFFECT_INGREDIENT_STACK,
                    )])
                    && chest.chests.iter().any(|c| {
                        (c.tier, c.level)
                            == (
                                1,
                                crate::features::loot_level::effective_loot_level_u64(level),
                            )
                    })
                    && seventy.is_none_or(|(i, n)| {
                        rung70.stackable_items == HashMap::from([(uuid(i), n)])
                    })
                    && end_package(score, level, *seed).stackable_items == transcendent
            });
            assert!(
                hit.is_some(),
                "level {level}: the retail end screen is never produced"
            );
        }
        // Frost Salts is new to rung 35, and like Imp Stool and Honeycomb it is a
        // top-band result: the level 20-48 band does not draw it (from 45 a
        // character is paid as 100, #432, so 44 is the control).
        for item in [FROST_SALTS, IMP_STOOL, HONEYCOMB] {
            let at = |level: u64| {
                (0..2_000i64).any(|seed| {
                    single_stack(&future_reward_for_rung(35, level, seed).unwrap()).0 == uuid(item)
                })
            };
            assert!(
                at(49) && at(100),
                "{item} unreachable at rung 35 from level 49"
            );
        }
        assert!(!(0..2_000i64).any(|seed| {
            single_stack(&future_reward_for_rung(35, 44, seed).unwrap()).0 == uuid(FROST_SALTS)
        }));
    }

    /// No package below the threshold; the same run always pays the same package.
    #[test]
    fn the_end_package_needs_a_score_and_is_stable_per_run() {
        assert_eq!(end_package(0.0, 100, 1), RewardGrant::default());
        assert_eq!(
            end_package(END_PACKAGE_MIN_SCORE - 0.01, 100, 1),
            RewardGrant::default()
        );
        assert_ne!(
            end_package(END_PACKAGE_MIN_SCORE, 100, 1),
            RewardGrant::default()
        );
        for seed in [1i64, -7, i64::MAX] {
            assert_eq!(end_package(50.0, 100, seed), end_package(50.0, 100, seed));
        }
    }

    /// Board item 48 (HauDrauf, 2026-12-29): at levels 39-44 the `/end` soul gem is
    /// Elevated, never Grand — no better than a chest at that level. How often gems
    /// are paid and how many (#407) do not move; 38 and 45 are untouched.
    #[test]
    fn end_gems_at_39_to_44_are_elevated_like_chests() {
        let elevated = Uuid::parse_str(SOUL_GEMS[ELEVATED]).unwrap();
        for level in 39u64..=44 {
            let mut gem_runs = 0;
            for seed in 0..3_000i64 {
                let g = end_package(500.0, level, seed);
                for floor in [1u32, 149] {
                    assert_eq!(end_package_at_floor(500.0, level, floor, seed), g);
                }
                if !is_soul_gem_stack(&g.stackable_items) {
                    continue;
                }
                gem_runs += 1;
                let (id, count) = single_stack(&g);
                assert!(soul_gem_grade(&id).unwrap() <= ELEVATED, "level {level}: {id}");
                assert!(END_SOUL_GEM_COUNT.contains(&count));
                assert_eq!(id, elevated, "level {level}: the former Grand");
            }
            assert!(gem_runs > 1_000, "level {level}: {gem_runs} gem runs");
        }
        // Untouched outside 39-44.
        for level in [38u64, 45, 100] {
            for seed in 0..500i64 {
                let mut g = end_package(500.0, level, seed);
                let before = g.clone();
                cap_end_gems_like_chests(&mut g.stackable_items, level);
                assert_eq!(g, before, "level {level}");
            }
        }
    }

    /// Board item 48 (HauDrauf, 2026-12-29): #490's deep-floor mix only from level
    /// 45. Below it a floor-120+ `/end` is exactly the character's own [`end_package`]
    /// (graded by level, never above Grand); from 45 it is #490's mix, unchanged.
    #[test]
    fn deep_floor_end_gems_are_graded_by_level_below_45() {
        assert_eq!(DEEP_FLOOR_END_GEMS_FROM_LEVEL, 45);
        for level in [5u64, 10, 20, 30, 40, 44] {
            let mut gem_runs = 0;
            for seed in 0..3_000i64 {
                let base = end_package(500.0, level, seed);
                for floor in [120u32, 149] {
                    let deep = end_package_at_floor(500.0, level, floor, seed);
                    assert_eq!(deep, base, "level {level}, floor {floor}");
                    if is_soul_gem_stack(&deep.stackable_items) {
                        gem_runs += 1;
                        let (id, _) = single_stack(&deep);
                        assert!(soul_gem_grade(&id).unwrap() <= GRAND, "level {level}");
                    }
                }
            }
            assert!(gem_runs > 0, "level {level}: no gem /end to check");
        }
        // Low levels draw low grades at depth, the way a chest's are graded.
        let worst = |level: u64| {
            (0..3_000i64)
                .filter_map(|seed| {
                    let g = end_package_at_floor(500.0, level, 149, seed);
                    is_soul_gem_stack(&g.stackable_items)
                        .then(|| soul_gem_grade(&single_stack(&g).0).unwrap())
                })
                .max()
                .unwrap()
        };
        assert!(worst(10) < worst(30));
        assert!(worst(30) < worst(40));
        // From 45 the deep floor still re-grades (no limit at 45-100+).
        let regraded = (0..3_000i64).any(|seed| {
            end_package_at_floor(500.0, 45, 149, seed) != end_package(500.0, 45, seed)
        });
        assert!(regraded, "#490 no longer applies at level 45");
    }

    /// Report #490 (HauDrauf, 2026-11-11): from floor 120 the `/end` soul gems are
    /// Grand 50%, Glorious 25%, Transcendent 25% — nothing lower. Floor 119 is
    /// [`end_package`] unchanged; whether gems are paid and how many never move.
    #[test]
    fn deep_floor_end_soul_gems_are_grand_glorious_transcendent_50_25_25() {
        let grade_of = |id: &Uuid| soul_gem_grade(id);
        for level in [49u64, 60, 100] {
            let runs = 20_000i64;
            let mut before = [0u64; 10];
            let mut after = [0u64; 10];
            let mut gem_runs = 0u64;
            for seed in 0..runs {
                let base = end_package(100.0, level, seed);
                // Floor 119: exactly as before.
                assert_eq!(end_package_at_floor(100.0, level, 119, seed), base);
                for floor in [120u32, 149] {
                    let deep = end_package_at_floor(100.0, level, floor, seed);
                    if !is_soul_gem_stack(&base.stackable_items) {
                        assert_eq!(deep, base, "materials untouched");
                        continue;
                    }
                    let (bi, bc) = single_stack(&base);
                    let (di, dc) = single_stack(&deep);
                    assert_eq!(dc, bc, "count kept (#407)");
                    if floor == 149 {
                        before[grade_of(&bi).unwrap()] += 1;
                        after[grade_of(&di).unwrap()] += 1;
                        gem_runs += 1;
                    }
                }
            }
            eprintln!(
                "#490 level {level}: {gem_runs} gem /ends; before {before:?} after {after:?}"
            );
            assert!(gem_runs > 1_000, "level {level}: {gem_runs} gem runs");
            assert_eq!(after[..GRAND].iter().sum::<u64>(), 0, "nothing below Grand");
            let share = |g: usize| after[g] as f64 / gem_runs as f64;
            assert!((share(GRAND) - 0.50).abs() < 0.03, "Grand {}", share(GRAND));
            assert!(
                (share(GLORIOUS) - 0.25).abs() < 0.03,
                "Glorious {}",
                share(GLORIOUS)
            );
            assert!(
                (share(TRANSCENDENT) - 0.25).abs() < 0.03,
                "Transcendent {}",
                share(TRANSCENDENT)
            );
        }
    }
}
