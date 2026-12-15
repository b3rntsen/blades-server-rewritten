//! The d215 starter pack — an **owner-approved deviation from retail** (decision
//! d215, approved by the owner and HauDrauf, 2026-12-15).
//!
//! # Who gets it
//!
//! Once per ACCOUNT (`users.id`), permanently, and only to new players:
//!
//! * a new account whose first character **starts at level 48** (the website's
//!   level-48 starter clone) gets it at once;
//! * a brand-new player who **starts at level 1** gets it on reaching level 45,
//!   if that character is the account's first — no alts.
//!
//! "New" means the account had no character when this shipped: the migration
//! records every such account as `existing` in `starter_pack_accounts`, so a
//! veteran is never paid and nothing is backfilled. "Starts at" is the level the
//! character had the first time this module saw it (`starter_pack_alt_seen`,
//! recorded on every `/announcements`): 1 for a fresh character, 48 for the
//! starter clone. A retail import arrives at its own level — anything else — and
//! is not a starter, so it is never paid. Another alt that has been played
//! (level above 1) means the character is not the account's first; an unplayed
//! level-1 "Adventurer" (the throwaway an unknown device is handed) does not
//! count. Arena AI copies are never paid.
//!
//! # What it is
//!
//! [`PARTS`]: 500 Gems, 250 Sigils, 1,500,000 Gold; 500 each of Dragon Bones,
//! Dragon Scales, Ebony and Malachite Ingots, Lumber, Limestone and Copper; 200
//! each of the seven enchanting ingredients; soul gems 200 Elevated, 100 Grand,
//! 50 Glorious, 50 Transcendent — and (the owner's addition) one Ebony Faerite
//! Necklace (level 45, the top tier) at Arcane II, "two guaranteed bonus
//! enchantments" when it is enchanted, graded with Enchantment Synergy and one
//! other necklace bonus drawn from the APK's necklace list ([`necklace_line`]).
//!
//! Enchantment Synergy is a necklace GRADING property in the game data
//! (`EnchantmentSynergyBonusRanks`, `NecklaceGradePropertyList`); it is never an
//! enchanting secondary. So the necklace's two named bonuses are its GRADING
//! (grade 2: two properties at tier 1, `JewelryGradeData`), and its Arcane II is
//! what guarantees the two bonus enchantments once the player enchants it.
//!
//! # Delivery
//!
//! Through the arena gift channel: each part is a row of `arena_fight_gifts`
//! with its own small negative milestone ([`milestone`]: -1, -2, -3), so the
//! banner, the gift view and the claim are the weapon gift's own paths, and
//! `UNIQUE (user_id, milestone)` is a second guard against paying twice. The
//! events' milestones are at most -1,000,000 (`arena_event`), so they can never
//! collide.
//!
//! The parts are offered ONE AFTER ANOTHER: the next is minted once the previous
//! is claimed. Every part is a handful of lines (at most 8). Stackables and
//! currencies take no backpack room, and the only gear is the one necklace, so
//! the backpack item count that hung clients (`bulk_item_grant_hangs_client`) is
//! not touched; splitting keeps each gift screen short as well, because the feed
//! bundles every pending arena row into one gift (#658).

use anyhow::Result;
use blades_lib::economy::{GEMS, GOLD, SIGIL};
use blades_lib::static_data::{GiftItem, JewelGrade};
use blades_lib::user_data::ItemSingleProperty;
use diesel::OptionalExtension;
use diesel_async::scoped_futures::ScopedFutureExt;
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use rand::{Rng, RngExt};
use uuid::Uuid;

use crate::arena::combat::gamedata::GRADE_PROPERTIES;

/// The level a fresh character starts at.
pub const LEVEL_1_START: i32 = 1;
/// The level the website's starter clone starts at (152 of the character
/// versions between levels 44 and 52 on production are at exactly 48).
pub const LEVEL_48_START: i32 = 48;
/// The level a level-1 starter must reach.
pub const LEVEL_1_GRANT_AT: i32 = 45;

/// Ebony Faerite Necklace — the top-tier necklace, required level 45 (so a
/// level-45 and a level-48 player can both wear it), the necklace the Sigil
/// shop sells at Arcane II.
pub const NECKLACE: Uuid = Uuid::from_u128(0x54a7_fc91_93e7_4908_a29a_0667_d0b0_7179);
/// The necklace's Arcane tier: two guaranteed bonus enchantments.
pub const NECKLACE_ARCANE_TIER: u64 = 2;
/// `EnchantmentSynergyBonusRanks`, a necklace GRADING property.
pub const ENCHANTMENT_SYNERGY: Uuid = Uuid::from_u128(0x7ed4_d49b_5053_4a5d_bbac_b32a_9687_1a85);

/// Dragon Bones, Dragon Scales, Ebony Ingot, Malachite Ingot, Lumber, Limestone,
/// Copper (`Item.TownResource.Clay`, shown as "Item.TownResource.Clay").
pub const MATERIALS: [(Uuid, &str); 7] = [
    (
        Uuid::from_u128(0xd523_932f_8c7f_4192_9112_5dbd_6088_3c2b),
        "Items.Name.DragonBone",
    ),
    (
        Uuid::from_u128(0x34dd_fe0e_5119_4e52_8eef_a77b_6bc8_10a7),
        "Items.Name.DragonScale",
    ),
    (
        Uuid::from_u128(0x7511_2030_b248_49b0_9c70_0da8_dea1_50d1),
        "Items.Name.EbonyIngot",
    ),
    (
        Uuid::from_u128(0x85ed_5500_3581_4699_8095_4b5f_f651_4355),
        "Items.Name.MalachiteIngot",
    ),
    (
        Uuid::from_u128(0xe719_3116_d761_479b_8a20_5633_7379_77f5),
        "Item.TownResource.Lumber",
    ),
    (
        Uuid::from_u128(0xfd67_bbc6_20f4_44a3_9614_2826_5ebb_8c67),
        "Item.TownResource.Limestone",
    ),
    (
        Uuid::from_u128(0x42d9_1529_c88b_4c5b_815b_b555_08b4_e7ef),
        "Item.TownResource.Clay",
    ),
];
/// Of each material.
pub const MATERIAL_QUANTITY: u64 = 500;

/// The seven enchanting ingredients: Fire, Frost and Void Salts, Glow Dust,
/// Honeycomb, Imp Stool, Deathbell.
pub const ENCHANTING_INGREDIENTS: [(Uuid, &str); 7] = [
    (
        Uuid::from_u128(0xf1c5_c03c_5297_48fb_a9d2_5f32_bffb_467c),
        "Items.Name.FireSalts",
    ),
    (
        Uuid::from_u128(0x05b4_dd6b_796f_4088_a772_0e33_ea3d_b976),
        "Items.Name.FrostSalts",
    ),
    (
        Uuid::from_u128(0x10c5_4e43_a2a1_4833_9491_4c19_149f_43b5),
        "Items.Name.VoidSalts",
    ),
    (
        Uuid::from_u128(0x9687_d83c_aa7b_4cf3_a69f_0bba_8204_fa61),
        "Items.Name.GlowDust",
    ),
    (
        Uuid::from_u128(0x7116_a2a8_ac2d_4cd9_8b7c_b80c_397d_3f50),
        "Items.Name.Honeycomb",
    ),
    (
        Uuid::from_u128(0x07f3_80dd_f123_4ef7_9b12_8b9f_db03_c3e1),
        "Items.Name.ImpStool",
    ),
    (
        Uuid::from_u128(0x8b7d_0044_3a38_4ee0_af45_d289_2b0f_508d),
        "Items.Name.Deathbell",
    ),
];
/// Of each enchanting ingredient.
pub const INGREDIENT_QUANTITY: u64 = 200;

/// Soul gems: Elevated (`SoulGem7`), Grand (`SoulGem8`), Glorious (`SoulGem9`),
/// Transcendent (`SoulGem10`).
pub const SOUL_GEMS: [(Uuid, &str, u64); 4] = [
    (
        Uuid::from_u128(0xa335_1353_f613_4368_bac7_0578_3f85_7b07),
        "Items.Name.SoulGem7",
        200,
    ),
    (
        Uuid::from_u128(0x68d7_941e_8c8d_47bf_9f66_becb_058f_1817),
        "Items.Name.SoulGem8",
        100,
    ),
    (
        Uuid::from_u128(0xbafe_6ed5_6473_4a4c_aef5_421d_3af5_c8cb),
        "Items.Name.SoulGem9",
        50,
    ),
    (
        Uuid::from_u128(0xd94b_ab85_53d5_4c9c_a637_acd9_4fc6_6c98),
        "Items.Name.SoulGem10",
        50,
    ),
];

/// The currencies: (currency, amount).
pub const CURRENCIES: [(Uuid, u64); 3] = [(GEMS, 500), (SIGIL, 250), (GOLD, 1_500_000)];

/// How many gifts the pack is split into.
pub const PARTS: usize = 3;

/// The `arena_fight_gifts.milestone` of part `part` (0-based): -1, -2, -3.
pub const fn milestone(part: usize) -> i64 {
    -(part as i64) - 1
}

/// Whether an `arena_fight_gifts` milestone is a starter-pack part.
pub fn is_starter_milestone(milestone: i64) -> bool {
    (-(PARTS as i64)..=-1).contains(&milestone)
}

/// The gift's server-side description.
pub fn description(milestone: i64) -> String {
    format!("Starter pack ({} of {PARTS})", -milestone)
}

fn line(item_template_id: Uuid, quantity: u64) -> GiftItem {
    GiftItem {
        item_template_id,
        quantity,
        arcane_tier: None,
        enchanting: Vec::new(),
        jewel_grade: None,
    }
}

/// The necklace: Arcane II, blank (the player enchants it, and Arcane II pays
/// the primary plus exactly two bonus enchantments), graded 2 with Enchantment
/// Synergy and one other necklace property drawn uniformly from the APK list.
pub fn necklace_line<R: Rng + ?Sized>(rng: &mut R) -> GiftItem {
    let others: Vec<Uuid> = GRADE_PROPERTIES
        .iter()
        .filter(|g| g.slot == "Necklace")
        .filter_map(|g| Uuid::parse_str(g.uuid).ok())
        .filter(|id| *id != ENCHANTMENT_SYNERGY)
        .collect();
    let other = others[rng.random_range(0..others.len())];
    // Grade 2 is `JewelryGradeData`'s two-property grade: tiers [1, 1].
    let grading = vec![
        ItemSingleProperty {
            id: ENCHANTMENT_SYNERGY,
            tier: 1,
        },
        ItemSingleProperty { id: other, tier: 1 },
    ];
    GiftItem {
        item_template_id: NECKLACE,
        quantity: 1,
        arcane_tier: Some(NECKLACE_ARCANE_TIER),
        enchanting: Vec::new(),
        jewel_grade: Some(JewelGrade {
            grade: grading.iter().map(|p| p.tier).sum(),
            grading,
        }),
    }
}

/// The lines of part `part` (0-based). Part 0 carries the currencies, the
/// necklace and the soul gems; part 1 the crafting materials; part 2 the
/// enchanting ingredients.
pub fn part_lines<R: Rng + ?Sized>(part: usize, rng: &mut R) -> Vec<GiftItem> {
    match part {
        0 => CURRENCIES
            .iter()
            .map(|&(c, q)| line(c, q))
            .chain(std::iter::once(necklace_line(rng)))
            .chain(SOUL_GEMS.iter().map(|&(t, _, q)| line(t, q)))
            .collect(),
        1 => MATERIALS
            .iter()
            .map(|&(t, _)| line(t, MATERIAL_QUANTITY))
            .collect(),
        2 => ENCHANTING_INGREDIENTS
            .iter()
            .map(|&(t, _)| line(t, INGREDIENT_QUANTITY))
            .collect(),
        _ => Vec::new(),
    }
}

/// Why an account is paid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Path {
    /// A new account whose first character started at level 48.
    Level48Start,
    /// A brand-new level-1 character that reached level 45.
    Level1ReachedLevel45,
}

impl Path {
    pub fn as_str(self) -> &'static str {
        match self {
            Path::Level48Start => "level48_start",
            Path::Level1ReachedLevel45 => "level1_reached_45",
        }
    }
}

/// What the rule looks at, for an account with no ledger row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Facts {
    /// The live character's level now.
    pub level: i32,
    /// Its level the first time this module saw it.
    pub first_seen_level: i32,
    /// The account has another alt that has been played (level above 1).
    pub other_played_alt: bool,
    /// The account is an arena AI copy.
    pub ai_copy: bool,
}

/// The rule (see the module doc). Accounts already in the ledger — `existing`
/// at deploy, or paid — never reach it.
pub fn eligible(f: &Facts) -> Option<Path> {
    if f.ai_copy || f.other_played_alt {
        return None;
    }
    if f.first_seen_level == LEVEL_48_START && f.level >= LEVEL_48_START {
        return Some(Path::Level48Start);
    }
    if f.first_seen_level <= LEVEL_1_START && f.level >= LEVEL_1_GRANT_AT {
        return Some(Path::Level1ReachedLevel45);
    }
    None
}

#[derive(diesel::QueryableByName)]
struct Ledger {
    #[diesel(sql_type = diesel::sql_types::Text)]
    status: String,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
    character_id: Option<Uuid>,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
    alt_uuid: Option<Uuid>,
}

#[derive(diesel::QueryableByName)]
struct Live {
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    user_id: Uuid,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
    source_alt_uuid: Option<Uuid>,
    #[diesel(sql_type = diesel::sql_types::Integer)]
    level: i32,
}

#[derive(diesel::QueryableByName)]
struct Flag {
    #[diesel(sql_type = diesel::sql_types::Bool)]
    flag: bool,
}

#[derive(diesel::QueryableByName)]
struct FirstLevel {
    #[diesel(sql_type = diesel::sql_types::Integer)]
    first_level: i32,
}

#[derive(diesel::QueryableByName)]
struct Part {
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    milestone: i64,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::BigInt>)]
    granted_at: Option<i64>,
}

/// What [`ensure`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing: not eligible (yet), or nothing new to mint.
    Nothing,
    /// The account was just found eligible; part 1 was minted under this id.
    Granted(Path, Uuid),
    /// The next part of an already granted pack was minted under this id.
    NextPart(i64, Uuid),
}

/// Check the account playing `character_id` and mint what is due: the first
/// part on becoming eligible, the next part once the previous one is claimed.
///
/// Called on every `/announcements` before the pending arena gifts are read, so
/// a part minted here is advertised by the same response. One transaction; the
/// ledger's primary key and the gift table's `UNIQUE (user_id, milestone)` make
/// two racing requests pay once. A missing table (the migration not yet
/// applied) is an error, which the caller logs: it never pays.
pub async fn ensure(
    conn: &mut AsyncPgConnection,
    character_id: Uuid,
    now_secs: i64,
) -> Result<Outcome> {
    conn.transaction(|conn| ensure_in(conn, character_id, now_secs).scope_boxed())
        .await
}

async fn ensure_in(
    conn: &mut AsyncPgConnection,
    character_id: Uuid,
    now_secs: i64,
) -> Result<Outcome> {
    let Some(live) = diesel::sql_query(
        "SELECT user_id, source_alt_uuid, \
                COALESCE((\"character\"->>'level')::int, 0) AS level \
         FROM characters WHERE id = $1",
    )
    .bind::<diesel::sql_types::Uuid, _>(character_id)
    .get_result::<Live>(conn)
    .await
    .optional()?
    else {
        return Ok(Outcome::Nothing);
    };
    let user_id = live.user_id;

    let ledger: Option<Ledger> = diesel::sql_query(
        "SELECT status, character_id, alt_uuid FROM starter_pack_accounts WHERE user_id = $1",
    )
    .bind::<diesel::sql_types::Uuid, _>(user_id)
    .get_result(conn)
    .await
    .optional()?;
    match ledger {
        Some(l) if l.status == "granted" => {
            let Some(paid_character) = l.character_id else {
                return Ok(Outcome::Nothing);
            };
            return next_part(conn, user_id, paid_character, l.alt_uuid, now_secs).await;
        }
        Some(_) => return Ok(Outcome::Nothing),
        None => {}
    }

    let alt_key = live.source_alt_uuid.unwrap_or(character_id);
    diesel::sql_query(
        "INSERT INTO starter_pack_alt_seen (user_id, alt_key, first_level, first_seen_at) \
         VALUES ($1, $2, $3, $4) ON CONFLICT (user_id, alt_key) DO NOTHING",
    )
    .bind::<diesel::sql_types::Uuid, _>(user_id)
    .bind::<diesel::sql_types::Uuid, _>(alt_key)
    .bind::<diesel::sql_types::Integer, _>(live.level)
    .bind::<diesel::sql_types::BigInt, _>(now_secs)
    .execute(conn)
    .await?;
    let FirstLevel { first_level } = diesel::sql_query(
        "SELECT first_level FROM starter_pack_alt_seen WHERE user_id = $1 AND alt_key = $2",
    )
    .bind::<diesel::sql_types::Uuid, _>(user_id)
    .bind::<diesel::sql_types::Uuid, _>(alt_key)
    .get_result(conn)
    .await?;

    let Flag {
        flag: other_played_alt,
    } = diesel::sql_query(
        "SELECT EXISTS (SELECT 1 FROM character_versions v \
                         WHERE v.user_id = $1 \
                           AND COALESCE(v.source_alt_uuid, v.character_id) <> $2 \
                           AND v.level > 1) \
             OR EXISTS (SELECT 1 FROM starter_pack_alt_seen s \
                         WHERE s.user_id = $1 AND s.alt_key <> $2 AND s.first_level > 1) \
             AS flag",
    )
    .bind::<diesel::sql_types::Uuid, _>(user_id)
    .bind::<diesel::sql_types::Uuid, _>(alt_key)
    .get_result(conn)
    .await?;
    let Flag { flag: ai_copy } = diesel::sql_query(
        "SELECT EXISTS (SELECT 1 FROM arena_ai_copy_users WHERE user_id = $1) AS flag",
    )
    .bind::<diesel::sql_types::Uuid, _>(user_id)
    .get_result(conn)
    .await?;

    let facts = Facts {
        level: live.level,
        first_seen_level: first_level,
        other_played_alt,
        ai_copy,
    };
    let Some(path) = eligible(&facts) else {
        return Ok(Outcome::Nothing);
    };
    let recorded = diesel::sql_query(
        "INSERT INTO starter_pack_accounts \
             (user_id, status, path, character_id, alt_uuid, level, recorded_at) \
         VALUES ($1, 'granted', $2, $3, $4, $5, $6) ON CONFLICT (user_id) DO NOTHING",
    )
    .bind::<diesel::sql_types::Uuid, _>(user_id)
    .bind::<diesel::sql_types::Text, _>(path.as_str())
    .bind::<diesel::sql_types::Uuid, _>(character_id)
    .bind::<diesel::sql_types::Nullable<diesel::sql_types::Uuid>, _>(live.source_alt_uuid)
    .bind::<diesel::sql_types::Integer, _>(live.level)
    .bind::<diesel::sql_types::BigInt, _>(now_secs)
    .execute(conn)
    .await?;
    if recorded != 1 {
        return Ok(Outcome::Nothing);
    }
    let id = mint(
        conn,
        user_id,
        character_id,
        live.source_alt_uuid,
        0,
        now_secs,
    )
    .await?
    .ok_or_else(|| anyhow::anyhow!("starter pack part 1 already exists for {user_id}"))?;
    log::info!(
        "starter pack (d215): account {user_id} eligible ({}) at level {} on character \
         {character_id}; part 1 gift {id}",
        path.as_str(),
        live.level
    );
    Ok(Outcome::Granted(path, id))
}

/// Mint the next part of a granted pack once every earlier part is claimed.
async fn next_part(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
    character_id: Uuid,
    alt: Option<Uuid>,
    now_secs: i64,
) -> Result<Outcome> {
    let parts: Vec<Part> = diesel::sql_query(
        "SELECT milestone, granted_at FROM arena_fight_gifts \
         WHERE user_id = $1 AND milestone BETWEEN $2 AND -1",
    )
    .bind::<diesel::sql_types::Uuid, _>(user_id)
    .bind::<diesel::sql_types::BigInt, _>(milestone(PARTS - 1))
    .load(conn)
    .await?;
    let next = parts.len();
    if next >= PARTS || parts.iter().any(|p| p.granted_at.is_none()) {
        return Ok(Outcome::Nothing);
    }
    debug_assert!(parts.iter().all(|p| is_starter_milestone(p.milestone)));
    Ok(
        match mint(conn, user_id, character_id, alt, next, now_secs).await? {
            Some(id) => Outcome::NextPart(milestone(next), id),
            None => Outcome::Nothing,
        },
    )
}

/// Insert part `part` as a claimable gift for `character_id` / `alt`. `None`
/// when the part already exists.
async fn mint(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
    character_id: Uuid,
    alt: Option<Uuid>,
    part: usize,
    now_secs: i64,
) -> Result<Option<Uuid>> {
    let id = Uuid::new_v4();
    let lines = part_lines(part, &mut rand::rng());
    let inserted = diesel::sql_query(
        "INSERT INTO arena_fight_gifts \
         (id, user_id, character_id, source_alt_uuid, milestone, item, created_at, granted_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, NULL) \
         ON CONFLICT (user_id, milestone) DO NOTHING",
    )
    .bind::<diesel::sql_types::Uuid, _>(id)
    .bind::<diesel::sql_types::Uuid, _>(user_id)
    .bind::<diesel::sql_types::Uuid, _>(character_id)
    .bind::<diesel::sql_types::Nullable<diesel::sql_types::Uuid>, _>(alt)
    .bind::<diesel::sql_types::BigInt, _>(milestone(part))
    .bind::<diesel::sql_types::Jsonb, _>(serde_json::to_value(&lines)?)
    .bind::<diesel::sql_types::BigInt, _>(now_secs)
    .execute(conn)
    .await?;
    Ok((inserted == 1).then_some(id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};

    fn items() -> &'static HashMap<Uuid, blades_lib::game_data::GameDataItem> {
        static GD: std::sync::OnceLock<blades_lib::game_data::GameData> =
            std::sync::OnceLock::new();
        &GD.get_or_init(|| {
            let p = concat!(env!("CARGO_MANIFEST_DIR"), "/../deploy/static/parsed.json");
            serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
        })
        .items_template
    }

    fn repair() -> blades_lib::features::repair::RepairData {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../deploy/static");
        let read = |name: &str| -> serde_json::Value {
            serde_json::from_slice(&std::fs::read(dir.join(name)).expect(name)).expect(name)
        };
        blades_lib::features::repair::RepairData::from_json(
            &read("item_durability.json"),
            &read("repair_costs.json"),
        )
    }

    fn facts(first_seen_level: i32, level: i32) -> Facts {
        Facts {
            level,
            first_seen_level,
            other_played_alt: false,
            ai_copy: false,
        }
    }

    fn all_lines() -> Vec<GiftItem> {
        let mut rng = rand::rng();
        (0..PARTS).flat_map(|p| part_lines(p, &mut rng)).collect()
    }

    // ------------------------------------------------------------ eligibility

    /// A character first seen at level 48 (the starter clone) is paid at once.
    #[test]
    fn a_level_48_start_is_paid_at_once() {
        assert_eq!(eligible(&facts(48, 48)), Some(Path::Level48Start));
        assert_eq!(eligible(&facts(48, 52)), Some(Path::Level48Start));
    }

    /// A level-1 start is paid at 45, not a level earlier.
    #[test]
    fn a_level_1_start_is_paid_on_reaching_45() {
        for level in 1..45 {
            assert_eq!(eligible(&facts(1, level)), None, "level {level}");
        }
        assert_eq!(eligible(&facts(1, 45)), Some(Path::Level1ReachedLevel45));
        assert_eq!(eligible(&facts(1, 60)), Some(Path::Level1ReachedLevel45));
    }

    /// A character that arrived at any other level is an import, not a start:
    /// never paid, whatever level it reaches.
    #[test]
    fn an_import_at_its_own_level_is_never_paid() {
        for first in [2, 10, 44, 45, 47, 49, 60, 80] {
            assert_eq!(eligible(&facts(first, 90)), None, "first seen at {first}");
        }
    }

    /// Another played alt means this is not the account's first character.
    #[test]
    fn an_account_with_another_played_alt_is_never_paid() {
        let mut f = facts(48, 48);
        f.other_played_alt = true;
        assert_eq!(eligible(&f), None);
        let mut f = facts(1, 45);
        f.other_played_alt = true;
        assert_eq!(eligible(&f), None);
    }

    #[test]
    fn an_ai_copy_is_never_paid() {
        let mut f = facts(48, 48);
        f.ai_copy = true;
        assert_eq!(eligible(&f), None);
    }

    // --------------------------------------------------------------- contents

    /// Every line of the pack, totalled across its parts, is exactly what was
    /// approved, and nothing else.
    #[test]
    fn the_pack_holds_exactly_the_approved_contents() {
        let mut totals: HashMap<Uuid, u64> = HashMap::new();
        for l in all_lines() {
            *totals.entry(l.item_template_id).or_default() += l.quantity;
        }
        let mut want: HashMap<Uuid, u64> =
            HashMap::from([(GEMS, 500), (SIGIL, 250), (GOLD, 1_500_000), (NECKLACE, 1)]);
        for (t, _) in MATERIALS {
            want.insert(t, 500);
        }
        for (t, _) in ENCHANTING_INGREDIENTS {
            want.insert(t, 200);
        }
        for (t, _, q) in SOUL_GEMS {
            want.insert(t, q);
        }
        assert_eq!(totals, want);
        assert_eq!(want.len(), 4 + 7 + 7 + 4);
    }

    /// The material and ingredient ids are the game's own, by name key, so a
    /// mistyped uuid cannot hand out the wrong thing.
    #[test]
    fn every_template_is_the_named_game_item() {
        let names = |id: Uuid| items().get(&id).map(|i| i.name.clone());
        for (t, name) in MATERIALS.iter().chain(ENCHANTING_INGREDIENTS.iter()) {
            assert_eq!(names(*t).as_deref(), Some(*name), "{t}");
        }
        for (t, name, _) in SOUL_GEMS {
            assert_eq!(names(t).as_deref(), Some(name), "{t}");
        }
        assert_eq!(
            names(NECKLACE).as_deref(),
            Some("Items.Name.Jewelry.Necklace.EbonyFaerite")
        );
        assert_eq!(items()[&NECKLACE].r#type, 11, "a necklace");
    }

    /// Each part is a short gift screen, and the parts' milestones collide with
    /// neither the every-25th weapon (positive) nor an arena event (<= -1e6).
    #[test]
    fn parts_are_short_and_their_milestones_are_their_own() {
        let mut rng = rand::rng();
        let mut seen = HashSet::new();
        for p in 0..PARTS {
            let lines = part_lines(p, &mut rng);
            assert!(
                !lines.is_empty() && lines.len() <= 8,
                "part {p}: {}",
                lines.len()
            );
            let m = milestone(p);
            assert!(m < 0 && is_starter_milestone(m));
            assert!(crate::arena::arena_event::event_of_milestone(m).is_none());
            assert!(seen.insert(m));
        }
        assert!(part_lines(PARTS, &mut rng).is_empty());
        assert!(!is_starter_milestone(0) && !is_starter_milestone(25));
        assert!(!is_starter_milestone(milestone(PARTS)));
        for e in crate::arena::arena_event::events() {
            assert!(!is_starter_milestone(e.milestone(0)));
        }
    }

    /// The necklace: Arcane II, grade 2, Enchantment Synergy plus one other
    /// necklace property, never Synergy twice, drawn across the whole list.
    #[test]
    fn the_necklace_is_arcane_ii_with_synergy_and_one_other_necklace_bonus() {
        let necklace_props: HashSet<Uuid> = GRADE_PROPERTIES
            .iter()
            .filter(|g| g.slot == "Necklace")
            .map(|g| Uuid::parse_str(g.uuid).unwrap())
            .collect();
        assert!(necklace_props.contains(&ENCHANTMENT_SYNERGY));
        let mut others = HashSet::new();
        let mut rng = rand::rng();
        for _ in 0..2000 {
            let l = necklace_line(&mut rng);
            assert_eq!(l.item_template_id, NECKLACE);
            assert_eq!(l.quantity, 1);
            assert_eq!(l.arcane_tier, Some(2));
            assert!(l.enchanting.is_empty(), "blank: the player enchants it");
            let g = l.jewel_grade.unwrap();
            assert_eq!(g.grade, 2);
            assert_eq!(g.grading.len(), 2);
            assert_eq!(g.grading[0].id, ENCHANTMENT_SYNERGY);
            assert!(g.grading.iter().all(|p| p.tier == 1));
            assert_ne!(g.grading[1].id, ENCHANTMENT_SYNERGY);
            assert!(necklace_props.contains(&g.grading[1].id));
            others.insert(g.grading[1].id);
        }
        assert_eq!(
            others.len(),
            necklace_props.len() - 1,
            "every other bonus can roll"
        );
    }

    /// What a claim pays, through the gift path every claim uses: the
    /// currencies to the wallet, one graded Arcane II necklace with no
    /// durability, and everything else as stackables — no other gear.
    #[test]
    fn a_claim_pays_currencies_one_necklace_and_stackables() {
        let def = blades_lib::static_data::GiftDef {
            global_gift_id: Uuid::nil(),
            items: all_lines(),
            chests: vec![],
            start_time: 0,
            end_time: 0,
            claim_count_limit: 1,
            description: None,
        };
        let reward = blades_lib::features::gifts::build_gift_reward(&def, items(), &repair());
        assert_eq!(reward.currencies[&GEMS], 500);
        assert_eq!(reward.currencies[&SIGIL], 250);
        assert_eq!(reward.currencies[&GOLD], 1_500_000);
        assert_eq!(reward.items.len(), 1, "the necklace is the only gear");
        let n = &reward.items[0].item;
        assert_eq!(n.item_template_id, NECKLACE);
        assert_eq!(n.arcane_tier, Some(2));
        assert_eq!(n.grade, Some(2));
        assert_eq!(n.durability, 0.0);
        assert_eq!(n.properties.grading.len(), 2);
        assert_eq!(n.properties.grading[0].id, ENCHANTMENT_SYNERGY);
        assert_eq!(reward.stackable_items.len(), 7 + 7 + 4);
        assert_eq!(reward.stackable_items[&MATERIALS[0].0], 500);
        assert_eq!(reward.stackable_items[&SOUL_GEMS[3].0], 50);
    }

    /// The client is shown retail's `{itemTemplateId, quantity}`: the grade is
    /// server-side only, like the arcane tier.
    #[test]
    fn the_gift_screen_never_sees_the_grade() {
        let def = blades_lib::static_data::GiftDef {
            global_gift_id: Uuid::nil(),
            items: part_lines(0, &mut rand::rng()),
            chests: vec![],
            start_time: 0,
            end_time: 0,
            claim_count_limit: 1,
            description: None,
        };
        let wire = serde_json::to_value(def.for_client()).unwrap();
        for line in wire["items"].as_array().unwrap() {
            let keys: Vec<&String> = line.as_object().unwrap().keys().collect();
            assert_eq!(keys.len(), 2, "{line}");
        }
        let stored = serde_json::to_value(&def.items).unwrap();
        assert!(stored.to_string().contains("jewelGrade"), "kept in the row");
    }

    // ----------------------------------------------------------- the database

    use diesel_async::AsyncConnection;

    const NOW: i64 = 1_797_000_000;

    async fn exec(conn: &mut AsyncPgConnection, sql: &str) {
        diesel::sql_query(sql).execute(conn).await.unwrap();
    }

    fn statements(sql: &str) -> Vec<String> {
        sql.lines()
            .filter(|l| !l.trim_start().starts_with("--"))
            .collect::<Vec<_>>()
            .join("\n")
            .split(';')
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
            .collect()
    }

    const GIFTS_UP: &str = concat!(
        include_str!("../../migrations/2026-10-16-000000-0000_add_arena_fight_gifts/up.sql"),
        // #731: when a gift becomes claimable.
        "\nALTER TABLE arena_fight_gifts ADD COLUMN IF NOT EXISTS available_from BIGINT;\n"
    );
    const STARTER_UP: &str =
        include_str!("../../migrations/2026-12-15-170300-0000_d215_starter_pack/up.sql");

    /// A fresh schema with the tables the rule reads. `before` runs before the
    /// starter-pack migration — the accounts that exist at deploy.
    async fn fixture() -> Option<AsyncPgConnection> {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
            eprintln!("TEST_DATABASE_URL unset; skipping");
            return None;
        };
        let mut conn = AsyncPgConnection::establish(&url)
            .await
            .expect("TEST_DATABASE_URL unreachable");
        conn.begin_test_transaction().await.unwrap();
        let name = format!("t{}", Uuid::new_v4().simple());
        for s in [
            format!("CREATE SCHEMA {name}"),
            format!("SET LOCAL search_path TO {name}"),
            "CREATE TABLE users (id UUID PRIMARY KEY)".into(),
            "CREATE TABLE characters (id UUID PRIMARY KEY, user_id UUID NOT NULL, \
             character JSONB NOT NULL, source_alt_uuid UUID)"
                .into(),
            "CREATE TABLE character_versions (id UUID PRIMARY KEY, character_id UUID NOT NULL, \
             user_id UUID NOT NULL, source_alt_uuid UUID, level INT NOT NULL, \
             saved_at BIGINT NOT NULL DEFAULT 0)"
                .into(),
            "CREATE TABLE arena_ai_copy_users (user_id UUID PRIMARY KEY)".into(),
        ] {
            exec(&mut conn, &s).await;
        }
        for s in statements(GIFTS_UP) {
            exec(&mut conn, &s).await;
        }
        Some(conn)
    }

    async fn migrate(conn: &mut AsyncPgConnection) {
        for s in statements(STARTER_UP) {
            exec(conn, &s).await;
        }
    }

    /// An account with a live character at `level`; returns (user, character).
    async fn account(conn: &mut AsyncPgConnection, level: i32, alt: Option<Uuid>) -> (Uuid, Uuid) {
        let (user, character) = (Uuid::new_v4(), Uuid::new_v4());
        diesel::sql_query("INSERT INTO users (id) VALUES ($1)")
            .bind::<diesel::sql_types::Uuid, _>(user)
            .execute(conn)
            .await
            .unwrap();
        diesel::sql_query(
            "INSERT INTO characters (id, user_id, character, source_alt_uuid) VALUES ($1, $2, $3, $4)",
        )
        .bind::<diesel::sql_types::Uuid, _>(character)
        .bind::<diesel::sql_types::Uuid, _>(user)
        .bind::<diesel::sql_types::Jsonb, _>(serde_json::json!({"name": "Hero", "level": level}))
        .bind::<diesel::sql_types::Nullable<diesel::sql_types::Uuid>, _>(alt)
        .execute(conn)
        .await
        .unwrap();
        (user, character)
    }

    async fn set_level(conn: &mut AsyncPgConnection, character: Uuid, level: i32) {
        diesel::sql_query(
            "UPDATE characters SET character = jsonb_set(character, '{level}', to_jsonb($2)) \
             WHERE id = $1",
        )
        .bind::<diesel::sql_types::Uuid, _>(character)
        .bind::<diesel::sql_types::Integer, _>(level)
        .execute(conn)
        .await
        .unwrap();
    }

    async fn park_alt(conn: &mut AsyncPgConnection, user: Uuid, character: Uuid, level: i32) {
        diesel::sql_query(
            "INSERT INTO character_versions (id, character_id, user_id, source_alt_uuid, level) \
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind::<diesel::sql_types::Uuid, _>(Uuid::new_v4())
        .bind::<diesel::sql_types::Uuid, _>(character)
        .bind::<diesel::sql_types::Uuid, _>(user)
        .bind::<diesel::sql_types::Uuid, _>(Uuid::new_v4())
        .bind::<diesel::sql_types::Integer, _>(level)
        .execute(conn)
        .await
        .unwrap();
    }

    async fn rows(conn: &mut AsyncPgConnection, user: Uuid) -> Vec<(i64, bool)> {
        let parts: Vec<Part> = diesel::sql_query(
            "SELECT milestone, granted_at FROM arena_fight_gifts WHERE user_id = $1 \
             ORDER BY milestone DESC",
        )
        .bind::<diesel::sql_types::Uuid, _>(user)
        .load(conn)
        .await
        .unwrap();
        parts
            .into_iter()
            .map(|p| (p.milestone, p.granted_at.is_some()))
            .collect()
    }

    async fn claim_all(conn: &mut AsyncPgConnection, character: Uuid) {
        for row in crate::arena::arena_fight_gift::pending_for_live_alt(conn, character)
            .await
            .unwrap()
        {
            assert!(
                crate::arena::arena_fight_gift::mark_granted(conn, row.id, NOW)
                    .await
                    .unwrap()
            );
        }
    }

    /// The whole life of a level-48 start: paid at first sight, the parts one
    /// after another as each is claimed, offered to the alt that earned it,
    /// and then never again.
    #[tokio::test]
    async fn a_new_level_48_account_gets_every_part_once() {
        let Some(mut conn) = fixture().await else {
            return;
        };
        migrate(&mut conn).await;
        let alt = Uuid::new_v4();
        let (user, character) = account(&mut conn, 48, Some(alt)).await;

        let out = ensure(&mut conn, character, NOW).await.unwrap();
        assert!(
            matches!(out, Outcome::Granted(Path::Level48Start, _)),
            "{out:?}"
        );
        let pending = crate::arena::arena_fight_gift::pending_for_live_alt(&mut conn, character)
            .await
            .unwrap();
        assert_eq!(pending.len(), 1, "advertised by the same /announcements");
        assert_eq!(pending[0].source_alt_uuid, Some(alt));
        let def = pending[0].gift_def().unwrap();
        assert_eq!(def.items.len(), 8);
        assert_eq!(def.description.as_deref(), Some("Starter pack (1 of 3)"));

        // Unclaimed: nothing new, however often the feed is read.
        for _ in 0..3 {
            assert_eq!(
                ensure(&mut conn, character, NOW).await.unwrap(),
                Outcome::Nothing
            );
        }
        assert_eq!(rows(&mut conn, user).await, vec![(-1, false)]);

        for (k, m) in [(1usize, -2i64), (2, -3)] {
            claim_all(&mut conn, character).await;
            let out = ensure(&mut conn, character, NOW).await.unwrap();
            assert!(
                matches!(out, Outcome::NextPart(mm, _) if mm == m),
                "part {k}: {out:?}"
            );
        }
        claim_all(&mut conn, character).await;
        for level in [48, 49, 60] {
            set_level(&mut conn, character, level).await;
            assert_eq!(
                ensure(&mut conn, character, NOW).await.unwrap(),
                Outcome::Nothing
            );
        }
        assert_eq!(
            rows(&mut conn, user).await,
            vec![(-1, true), (-2, true), (-3, true)]
        );
    }

    /// A level-1 start: nothing until 45, then the pack.
    #[tokio::test]
    async fn a_new_level_1_account_is_paid_at_45() {
        let Some(mut conn) = fixture().await else {
            return;
        };
        migrate(&mut conn).await;
        let (user, character) = account(&mut conn, 1, None).await;
        for level in [1, 10, 44] {
            set_level(&mut conn, character, level).await;
            assert_eq!(
                ensure(&mut conn, character, NOW).await.unwrap(),
                Outcome::Nothing
            );
        }
        set_level(&mut conn, character, 45).await;
        let out = ensure(&mut conn, character, NOW).await.unwrap();
        assert!(
            matches!(out, Outcome::Granted(Path::Level1ReachedLevel45, _)),
            "{out:?}"
        );
        assert_eq!(rows(&mut conn, user).await, vec![(-1, false)]);
    }

    /// An account that had a character when the migration ran is `existing`:
    /// never paid, not on the level-48 path nor the level-1 one.
    #[tokio::test]
    async fn an_existing_account_is_never_paid() {
        let Some(mut conn) = fixture().await else {
            return;
        };
        let (old48, c48) = account(&mut conn, 48, None).await;
        let (old1, c1) = account(&mut conn, 1, None).await;
        // An account whose only character is parked counts too.
        let parked = Uuid::new_v4();
        diesel::sql_query("INSERT INTO users (id) VALUES ($1)")
            .bind::<diesel::sql_types::Uuid, _>(parked)
            .execute(&mut conn)
            .await
            .unwrap();
        park_alt(&mut conn, parked, Uuid::new_v4(), 30).await;
        migrate(&mut conn).await;
        // Re-running the idempotent migration changes nothing.
        migrate(&mut conn).await;

        assert_eq!(ensure(&mut conn, c48, NOW).await.unwrap(), Outcome::Nothing);
        for level in [1, 45, 50] {
            set_level(&mut conn, c1, level).await;
            assert_eq!(ensure(&mut conn, c1, NOW).await.unwrap(), Outcome::Nothing);
        }
        assert!(rows(&mut conn, old48).await.is_empty());
        assert!(rows(&mut conn, old1).await.is_empty());
        #[derive(diesel::QueryableByName)]
        struct N {
            #[diesel(sql_type = diesel::sql_types::BigInt)]
            n: i64,
        }
        let N { n } = diesel::sql_query(
            "SELECT count(*) AS n FROM starter_pack_accounts WHERE status = 'existing'",
        )
        .get_result(&mut conn)
        .await
        .unwrap();
        assert_eq!(n, 3);
    }

    /// Alts: a played alt anywhere on the account excludes it; an unplayed
    /// level-1 throwaway does not.
    #[tokio::test]
    async fn a_played_alt_excludes_the_account_and_a_throwaway_does_not() {
        let Some(mut conn) = fixture().await else {
            return;
        };
        migrate(&mut conn).await;

        let (played, c) = account(&mut conn, 48, Some(Uuid::new_v4())).await;
        park_alt(&mut conn, played, c, 20).await;
        assert_eq!(ensure(&mut conn, c, NOW).await.unwrap(), Outcome::Nothing);
        assert!(rows(&mut conn, played).await.is_empty());

        let (thrown, c) = account(&mut conn, 48, Some(Uuid::new_v4())).await;
        park_alt(&mut conn, thrown, c, 1).await;
        assert!(matches!(
            ensure(&mut conn, c, NOW).await.unwrap(),
            Outcome::Granted(Path::Level48Start, _)
        ));

        // A level-1 character seen earlier as a different alt: the account's
        // first alt was played to 30 and is now parked; the new level-1 alt that
        // reaches 45 is not the account's first character.
        let (second, c) = account(&mut conn, 30, Some(Uuid::new_v4())).await;
        assert_eq!(ensure(&mut conn, c, NOW).await.unwrap(), Outcome::Nothing);
        diesel::sql_query("UPDATE characters SET source_alt_uuid = $2 WHERE id = $1")
            .bind::<diesel::sql_types::Uuid, _>(c)
            .bind::<diesel::sql_types::Uuid, _>(Uuid::new_v4())
            .execute(&mut conn)
            .await
            .unwrap();
        set_level(&mut conn, c, 1).await;
        assert_eq!(ensure(&mut conn, c, NOW).await.unwrap(), Outcome::Nothing);
        set_level(&mut conn, c, 45).await;
        assert_eq!(ensure(&mut conn, c, NOW).await.unwrap(), Outcome::Nothing);
        assert!(rows(&mut conn, second).await.is_empty());
    }

    /// A retail import onto a new account arrives at its own level: never paid.
    /// An AI copy is never paid.
    #[tokio::test]
    async fn an_import_and_an_ai_copy_are_never_paid() {
        let Some(mut conn) = fixture().await else {
            return;
        };
        migrate(&mut conn).await;
        let (imported, c) = account(&mut conn, 70, Some(Uuid::new_v4())).await;
        assert_eq!(ensure(&mut conn, c, NOW).await.unwrap(), Outcome::Nothing);
        set_level(&mut conn, c, 71).await;
        assert_eq!(ensure(&mut conn, c, NOW).await.unwrap(), Outcome::Nothing);
        assert!(rows(&mut conn, imported).await.is_empty());

        let (ai, c) = account(&mut conn, 48, Some(Uuid::new_v4())).await;
        diesel::sql_query("INSERT INTO arena_ai_copy_users (user_id) VALUES ($1)")
            .bind::<diesel::sql_types::Uuid, _>(ai)
            .execute(&mut conn)
            .await
            .unwrap();
        assert_eq!(ensure(&mut conn, c, NOW).await.unwrap(), Outcome::Nothing);
        assert!(rows(&mut conn, ai).await.is_empty());
    }

    /// Before the migration is applied the check fails and pays nothing.
    #[tokio::test]
    async fn without_the_migration_nothing_is_paid() {
        let Some(mut conn) = fixture().await else {
            return;
        };
        let (user, c) = account(&mut conn, 48, None).await;
        // Inside the test transaction a failed statement aborts it, so check
        // the error and the absence of rows through a savepoint.
        let res = conn
            .transaction(|conn| ensure(conn, c, NOW).scope_boxed())
            .await;
        assert!(res.is_err());
        assert!(rows(&mut conn, user).await.is_empty());
    }
}
