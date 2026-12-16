//! The d215 starter pack — an **owner-approved deviation from retail** (decision
//! d215, approved by the owner and HauDrauf, 2026-12-15).
//!
//! # Who gets it (d224, 2026-12-16 — supersedes d215's "once per account")
//!
//! Once per CHARACTER — every alt counts on its own — for every character that
//! was born on this server rather than imported from retail, at any level and
//! whenever it was made. The owner (d224): "any non-imported (hence rich)
//! character should get the starter pack, even if they passed the level 45
//! line, or have played before the cut-off", and "I don't understand why alts
//! should not get it. One cannot pass the good stuff between alts anyway."
//!
//! * A born-here character at **level 45 or above** is paid on its next
//!   `/announcements` (the next login): no mass write, a natural backfill.
//! * One **below 45** is paid on reaching 45, as d215 did for a level-1 start.
//!   Paying those at once would hand a pack to every unplayed level-1
//!   "Adventurer" an unknown device is given (over a thousand on production)
//!   and make a new alt an instant pack; 45 keeps it for characters someone
//!   actually plays.
//! * Never: a **retail import**, an **arena AI copy** (`arena_ai_copy_users`),
//!   an operator **test character** (`test_characters`; its level is set by hand).
//!
//! "A character" is its alt key, `COALESCE(source_alt_uuid, characters.id)` —
//! the identity every per-alt table here uses — and the ledger is
//! `starter_pack_characters`, one row per (account, alt key), ever.
//!
//! # The import rule ([`origin`])
//!
//! The arena keeps no "imported" flag; the website decides what it sends, and
//! the alt id it sends says where the character came from:
//!
//! * `source_alt_uuid` is a **version-5** uuid: a character the website BUILT —
//!   its starter clone (`uuidv5("starter:<discord>[:n]")`) or a level-1
//!   character (`uuidv5("level1:<discord>[:n]")`), `web/lib/arena-transfer.ts`.
//!   Born here.
//! * any **other** `source_alt_uuid`: the retail character's own id, which the
//!   website sends for a captured alt and for a save-file recovery (retail ids
//!   are version 4). A retail import.
//! * **no** `source_alt_uuid` (a row from before alts were stamped): born here
//!   when its `tagId` is the arena's default character's (`"1234"`,
//!   `CompleteCharacter::default`, the character an unknown device is handed),
//!   or the website's per-account starter tag ([`starter_tag_id`], which every
//!   starter clone is given). Any other tag is a retail import.
//!
//! On production (2026-12-16, live rows of players, AI copies left out) this
//! splits cleanly: 82 of the 83 v5 alts carry the starter tag, 1,137 unstamped
//! rows carry `1234`, 35 unstamped rows at 45-52 carry the starter tag (the
//! pre-#318 starter clones), and the 16 other unstamped rows carry retail tags.
//!
//! # A character that is stamped later
//!
//! An unstamped row is keyed by its row id, and its parts carry no alt (the
//! gift feed offers such a row to whichever alt is live). When that character
//! later leaves the row, the snapshot taken of it is filed under the alt id the
//! website names for it, and it comes back under that id. So every check first
//! adopts the account's unstamped grants whose row's FIRST snapshot after the
//! grant is labelled: the ledger row is re-keyed to that alt and its unclaimed
//! parts are bound to it. Same character, one pack, and no other alt can
//! claim its parts. (The one d215 grant on production is such a row: its
//! character left the row 226 seconds after the grant, filed under its own
//! alt id, with part 1 unclaimed.)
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
//! with its own small negative milestone, so the banner, the gift view and the
//! claim are the weapon gift's own paths, and `UNIQUE (user_id, milestone)` is
//! a second guard against paying twice. Each paid character of an account gets
//! a `slot` (0, 1, 2, ...) in the ledger, and slot `s` owns milestones
//! `-(3s+1)..=-(3s+3)` ([`milestone`]); slot 0 is d215's -1, -2, -3, so the one
//! pack paid under d215 keeps its rows. The events' milestones are at most
//! -1,000,000 (`arena_event`), so they can never collide.
//!
//! A part is minted for the live row and stamped with the live alt
//! (`source_alt_uuid`), and the gift feed offers a stamped row only to that alt
//! (`arena_fight_gift::pending_rows`), so an alt's pack never lands on another
//! alt. A part is only ever minted while its own alt is the one being played.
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

/// The level a born-here character must have (or reach) to be paid. The
/// website's starter clone starts at 48, above it, so it is paid at once.
pub const GRANT_AT_LEVEL: i32 = 45;

/// The `tagId` of the arena's default character (`CompleteCharacter::default`
/// in `blades_lib::user_data`) — the one an unknown device is handed.
pub const ARENA_DEFAULT_TAG: &str = "1234";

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

/// The lowest milestone a starter-pack part may use. An arena event's
/// milestones are `-(ordinal * 1_000_000 + seq)` with a date ordinal, so they
/// are all at most -1,000,000.
pub const MILESTONE_FLOOR: i64 = -999_999;

/// The highest ledger slot: one account cannot have more paid characters than
/// fit above [`MILESTONE_FLOOR`] (333,333 — `MAX_ALTS_PER_USER` is 10).
pub const MAX_SLOT: i64 = (-MILESTONE_FLOOR) / PARTS as i64 - 1;

/// The `arena_fight_gifts.milestone` of part `part` (0-based) of the pack in
/// ledger slot `slot`: slot 0 is -1, -2, -3 (d215's), slot 1 is -4, -5, -6, ...
pub const fn milestone(slot: i64, part: usize) -> i64 {
    -(slot * PARTS as i64) - part as i64 - 1
}

/// Whether an `arena_fight_gifts` milestone is a starter-pack part.
pub fn is_starter_milestone(milestone: i64) -> bool {
    (MILESTONE_FLOOR..=-1).contains(&milestone)
}

/// The 0-based part a starter-pack milestone is.
pub fn part_of_milestone(milestone: i64) -> usize {
    ((-milestone - 1) % PARTS as i64) as usize
}

/// The gift's server-side description.
pub fn description(milestone: i64) -> String {
    format!(
        "Starter pack ({} of {PARTS})",
        part_of_milestone(milestone) + 1
    )
}

/// The website's per-account starter `tagId` (`starterTagId` in
/// `web/lib/arena-starter.ts`): a 31-polynomial hash of the arena user id's
/// lowercase hyphenated text, mod 10,000, as four digits. Every starter clone
/// of the account carries it.
pub fn starter_tag_id(user_id: Uuid) -> String {
    let h = user_id
        .hyphenated()
        .to_string()
        .bytes()
        .fold(0u32, |h, b| (h * 31 + u32::from(b)) % 10_000);
    format!("{h:04}")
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

/// Where a character came from — the import rule (see the module doc).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// A character the website built: a version-5 alt id (starter clone or
    /// level-1 character).
    WebsiteBuilt,
    /// An unstamped row carrying the arena default character's tag.
    ArenaDefault,
    /// An unstamped row carrying the account's starter tag: a starter clone
    /// from before starter clones had an alt id.
    LegacyStarterClone,
    /// Anything else: a retail character, by its retail alt id or its tag.
    RetailImport,
}

impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Origin::WebsiteBuilt => "website_built",
            Origin::ArenaDefault => "arena_default",
            Origin::LegacyStarterClone => "legacy_starter_clone",
            Origin::RetailImport => "retail_import",
        }
    }

    pub fn born_here(self) -> bool {
        self != Origin::RetailImport
    }
}

/// The import rule: where the character in a row with this alt id and tag,
/// on account `user_id`, came from.
pub fn origin(user_id: Uuid, source_alt_uuid: Option<Uuid>, tag_id: Option<&str>) -> Origin {
    match source_alt_uuid {
        Some(alt) if alt.get_version_num() == 5 => Origin::WebsiteBuilt,
        Some(_) => Origin::RetailImport,
        None => match tag_id {
            Some(ARENA_DEFAULT_TAG) => Origin::ArenaDefault,
            Some(t) if t == starter_tag_id(user_id) => Origin::LegacyStarterClone,
            _ => Origin::RetailImport,
        },
    }
}

/// What the rule looks at, for a character with no ledger row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Facts {
    /// The live character's level now.
    pub level: i32,
    pub origin: Origin,
    /// The account is an arena AI copy.
    pub ai_copy: bool,
    /// The alt is an operator test character.
    pub test_character: bool,
}

/// The rule (see the module doc). A character already in the ledger never
/// reaches it.
pub fn eligible(f: &Facts) -> bool {
    !f.ai_copy && !f.test_character && f.origin.born_here() && f.level >= GRANT_AT_LEVEL
}

#[derive(diesel::QueryableByName)]
struct Ledger {
    #[diesel(sql_type = diesel::sql_types::Integer)]
    slot: i32,
}

#[derive(diesel::QueryableByName)]
struct Live {
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    user_id: Uuid,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
    source_alt_uuid: Option<Uuid>,
    #[diesel(sql_type = diesel::sql_types::Integer)]
    level: i32,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    tag_id: Option<String>,
}

#[derive(diesel::QueryableByName)]
struct Flag {
    #[diesel(sql_type = diesel::sql_types::Bool)]
    flag: bool,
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
    /// The character was just found eligible; part 1 was minted under this id.
    Granted(Origin, Uuid),
    /// The next part of an already granted pack was minted under this id.
    NextPart(i64, Uuid),
}

/// Check the character playing in row `character_id` and mint what is due:
/// the first part on becoming eligible, the next part once the previous one is
/// claimed.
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
                COALESCE((\"character\"->>'level')::int, 0) AS level, \
                \"character\"->>'tagId' AS tag_id \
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
    let alt_key = live.source_alt_uuid.unwrap_or(character_id);

    let Flag { flag: ai_copy } = diesel::sql_query(
        "SELECT EXISTS (SELECT 1 FROM arena_ai_copy_users WHERE user_id = $1) AS flag",
    )
    .bind::<diesel::sql_types::Uuid, _>(user_id)
    .get_result(conn)
    .await?;
    if ai_copy {
        return Ok(Outcome::Nothing);
    }

    adopt_unstamped_grants(conn, user_id).await?;
    let slot = ledger_slot(conn, user_id, alt_key).await?;
    if let Some(slot) = slot {
        return next_part(conn, &live, character_id, slot, now_secs).await;
    }

    let Flag {
        flag: test_character,
    } = diesel::sql_query(
        "SELECT EXISTS (SELECT 1 FROM test_characters WHERE alt_uuid = $1) AS flag",
    )
    .bind::<diesel::sql_types::Uuid, _>(alt_key)
    .get_result(conn)
    .await?;
    let facts = Facts {
        level: live.level,
        origin: origin(user_id, live.source_alt_uuid, live.tag_id.as_deref()),
        ai_copy,
        test_character,
    };
    if !eligible(&facts) {
        return Ok(Outcome::Nothing);
    }
    let recorded = diesel::sql_query(
        "INSERT INTO starter_pack_characters \
             (user_id, alt_key, slot, origin, character_id, alt_uuid, level, recorded_at) \
         SELECT $1, $2, COALESCE(MAX(slot) + 1, 0), $3, $4, $5, $6, $7 \
           FROM starter_pack_characters WHERE user_id = $1 \
         ON CONFLICT DO NOTHING \
         RETURNING slot",
    )
    .bind::<diesel::sql_types::Uuid, _>(user_id)
    .bind::<diesel::sql_types::Uuid, _>(alt_key)
    .bind::<diesel::sql_types::Text, _>(facts.origin.as_str())
    .bind::<diesel::sql_types::Uuid, _>(character_id)
    .bind::<diesel::sql_types::Nullable<diesel::sql_types::Uuid>, _>(live.source_alt_uuid)
    .bind::<diesel::sql_types::Integer, _>(live.level)
    .bind::<diesel::sql_types::BigInt, _>(now_secs)
    .get_result::<Ledger>(conn)
    .await
    .optional()?;
    let Some(Ledger { slot }) = recorded else {
        return Ok(Outcome::Nothing);
    };
    let slot = i64::from(slot);
    anyhow::ensure!(
        slot <= MAX_SLOT,
        "starter pack: account {user_id} has no slot left"
    );
    let id = mint(conn, &live, character_id, slot, 0, now_secs)
        .await?
        .ok_or_else(|| {
            anyhow::anyhow!("starter pack slot {slot} part 1 already exists for {user_id}")
        })?;
    log::info!(
        "starter pack (d224): character {alt_key} of account {user_id} eligible ({}) at \
         level {} in row {character_id}; slot {slot}, part 1 gift {id}",
        facts.origin.as_str(),
        live.level
    );
    Ok(Outcome::Granted(facts.origin, id))
}

async fn ledger_slot(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
    alt_key: Uuid,
) -> Result<Option<i64>> {
    let row: Option<Ledger> = diesel::sql_query(
        "SELECT slot FROM starter_pack_characters WHERE user_id = $1 AND alt_key = $2",
    )
    .bind::<diesel::sql_types::Uuid, _>(user_id)
    .bind::<diesel::sql_types::Uuid, _>(alt_key)
    .get_result(conn)
    .await
    .optional()?;
    Ok(row.map(|r| i64::from(r.slot)))
}

/// Grants made to an UNSTAMPED row whose character has since left it (see the
/// module doc): the earliest snapshot of that row taken at or after the grant
/// is the character itself, filed under the alt id it will come back as. Each
/// such ledger row is re-keyed to that alt and its unclaimed parts are bound to
/// it, so neither a second pack for it nor another alt claiming its parts is
/// possible. Runs on every check, whichever alt is live. A snapshot with no
/// label (a caller from before alt ids) leaves the grant as it is.
async fn adopt_unstamped_grants(conn: &mut AsyncPgConnection, user_id: Uuid) -> Result<()> {
    #[derive(diesel::QueryableByName)]
    struct Adopted {
        #[diesel(sql_type = diesel::sql_types::Integer)]
        slot: i32,
        #[diesel(sql_type = diesel::sql_types::Uuid)]
        alt_key: Uuid,
    }
    let adopted: Vec<Adopted> = diesel::sql_query(
        "UPDATE starter_pack_characters p SET alt_key = f.label, alt_uuid = f.label \
           FROM (SELECT q.alt_key AS old_key, \
                        (SELECT v.source_alt_uuid FROM character_versions v \
                          WHERE v.user_id = q.user_id AND v.character_id = q.character_id \
                            AND v.saved_at >= q.recorded_at \
                          ORDER BY v.saved_at, v.id LIMIT 1) AS label \
                   FROM starter_pack_characters q \
                  WHERE q.user_id = $1 AND q.alt_uuid IS NULL) f \
          WHERE p.user_id = $1 AND p.alt_key = f.old_key AND f.label IS NOT NULL \
            AND NOT EXISTS (SELECT 1 FROM starter_pack_characters o \
                             WHERE o.user_id = $1 AND o.alt_key = f.label) \
         RETURNING p.slot, p.alt_key",
    )
    .bind::<diesel::sql_types::Uuid, _>(user_id)
    .load(conn)
    .await?;
    for Adopted { slot, alt_key: alt } in adopted {
        let slot = i64::from(slot);
        diesel::sql_query(
            "UPDATE arena_fight_gifts SET source_alt_uuid = $2 \
              WHERE user_id = $1 AND source_alt_uuid IS NULL AND granted_at IS NULL \
                AND milestone BETWEEN $3 AND $4",
        )
        .bind::<diesel::sql_types::Uuid, _>(user_id)
        .bind::<diesel::sql_types::Uuid, _>(alt)
        .bind::<diesel::sql_types::BigInt, _>(milestone(slot, PARTS - 1))
        .bind::<diesel::sql_types::BigInt, _>(milestone(slot, 0))
        .execute(conn)
        .await?;
        log::info!("starter pack (d224): account {user_id} slot {slot} bound to alt {alt}");
    }
    Ok(())
}

/// Mint the next part of the pack in `slot` once every earlier part is
/// claimed. Only reached while the slot's own alt is live.
async fn next_part(
    conn: &mut AsyncPgConnection,
    live: &Live,
    character_id: Uuid,
    slot: i64,
    now_secs: i64,
) -> Result<Outcome> {
    let parts: Vec<Part> = diesel::sql_query(
        "SELECT milestone, granted_at FROM arena_fight_gifts \
         WHERE user_id = $1 AND milestone BETWEEN $2 AND $3",
    )
    .bind::<diesel::sql_types::Uuid, _>(live.user_id)
    .bind::<diesel::sql_types::BigInt, _>(milestone(slot, PARTS - 1))
    .bind::<diesel::sql_types::BigInt, _>(milestone(slot, 0))
    .load(conn)
    .await?;
    let next = parts.len();
    if next >= PARTS || parts.iter().any(|p| p.granted_at.is_none()) {
        return Ok(Outcome::Nothing);
    }
    debug_assert!(parts.iter().all(|p| is_starter_milestone(p.milestone)));
    Ok(
        match mint(conn, live, character_id, slot, next, now_secs).await? {
            Some(id) => Outcome::NextPart(milestone(slot, next), id),
            None => Outcome::Nothing,
        },
    )
}

/// Insert part `part` of slot `slot` as a claimable gift for the live row,
/// stamped with the live alt. `None` when the part already exists.
async fn mint(
    conn: &mut AsyncPgConnection,
    live: &Live,
    character_id: Uuid,
    slot: i64,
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
    .bind::<diesel::sql_types::Uuid, _>(live.user_id)
    .bind::<diesel::sql_types::Uuid, _>(character_id)
    .bind::<diesel::sql_types::Nullable<diesel::sql_types::Uuid>, _>(live.source_alt_uuid)
    .bind::<diesel::sql_types::BigInt, _>(milestone(slot, part))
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

    /// A version-5 alt id (what the website mints for its starter and level-1
    /// characters) and a version-4 one (a retail character's own id).
    const WEB_ALT: Uuid = Uuid::from_u128(0x1234_5678_9abc_5def_8123_4567_89ab_cdef);
    const RETAIL_ALT: Uuid = Uuid::from_u128(0x0f0e_0d0c_0b0a_4908_a29a_0667_d0b0_7179);

    fn facts(origin: Origin, level: i32) -> Facts {
        Facts {
            level,
            origin,
            ai_copy: false,
            test_character: false,
        }
    }

    fn all_lines() -> Vec<GiftItem> {
        let mut rng = rand::rng();
        (0..PARTS).flat_map(|p| part_lines(p, &mut rng)).collect()
    }

    // ------------------------------------------------------- the import rule

    /// The website's starter tag, checked against `starterTagId` in
    /// `web/lib/arena-starter.ts` (values computed with that function).
    #[test]
    fn the_starter_tag_matches_the_website() {
        assert_eq!(starter_tag_id(Uuid::nil()), "8096");
        assert_eq!(starter_tag_id(Uuid::max()), "5664");
        assert_eq!(starter_tag_id(WEB_ALT), "7127");
    }

    #[test]
    fn a_v5_alt_is_website_built_and_any_other_alt_id_is_a_retail_import() {
        let user = Uuid::nil();
        assert_eq!(WEB_ALT.get_version_num(), 5);
        assert_eq!(RETAIL_ALT.get_version_num(), 4);
        // The tag does not matter once the row carries an alt id.
        for tag in [None, Some("1234"), Some("8096"), Some("0042")] {
            assert_eq!(origin(user, Some(WEB_ALT), tag), Origin::WebsiteBuilt);
            assert_eq!(origin(user, Some(RETAIL_ALT), tag), Origin::RetailImport);
        }
        let v7 = Uuid::now_v7();
        assert_eq!(origin(user, Some(v7), None), Origin::RetailImport);
    }

    #[test]
    fn an_unstamped_row_is_told_by_its_tag() {
        let user = Uuid::nil();
        assert_eq!(origin(user, None, Some("1234")), Origin::ArenaDefault);
        assert_eq!(
            origin(user, None, Some("8096")),
            Origin::LegacyStarterClone,
            "this account's starter tag"
        );
        assert_eq!(
            origin(Uuid::max(), None, Some("8096")),
            Origin::RetailImport,
            "another account's starter tag"
        );
        assert_eq!(origin(user, None, Some("0042")), Origin::RetailImport);
        assert_eq!(origin(user, None, None), Origin::RetailImport);
    }

    // ------------------------------------------------------------ eligibility

    /// A born-here character at 45 or above is paid, whatever its level and
    /// however it was born.
    #[test]
    fn a_born_here_character_at_45_or_above_is_paid() {
        for o in [
            Origin::WebsiteBuilt,
            Origin::ArenaDefault,
            Origin::LegacyStarterClone,
        ] {
            for level in [45, 48, 52, 60, 100] {
                assert!(eligible(&facts(o, level)), "{o:?} at {level}");
            }
            for level in [0, 1, 10, 44] {
                assert!(!eligible(&facts(o, level)), "{o:?} at {level}");
            }
        }
    }

    /// A retail import is never paid, at any level.
    #[test]
    fn a_retail_import_is_never_paid() {
        for level in [1, 44, 45, 48, 60, 100] {
            assert!(!eligible(&facts(Origin::RetailImport, level)), "{level}");
        }
    }

    #[test]
    fn an_ai_copy_or_a_test_character_is_never_paid() {
        let mut f = facts(Origin::WebsiteBuilt, 48);
        f.ai_copy = true;
        assert!(!eligible(&f));
        let mut f = facts(Origin::WebsiteBuilt, 48);
        f.test_character = true;
        assert!(!eligible(&f));
    }

    /// Slot 0 is d215's -1..-3, so the pack d215 paid keeps its rows; every
    /// slot's parts are their own, and none reaches an event's milestones.
    #[test]
    fn every_slot_has_its_own_milestones() {
        assert_eq!(
            (0..PARTS).map(|p| milestone(0, p)).collect::<Vec<_>>(),
            [-1, -2, -3]
        );
        assert_eq!(
            (0..PARTS).map(|p| milestone(1, p)).collect::<Vec<_>>(),
            [-4, -5, -6]
        );
        let mut seen = HashSet::new();
        for slot in (0..50).chain([MAX_SLOT]) {
            for p in 0..PARTS {
                let m = milestone(slot, p);
                assert!(is_starter_milestone(m), "{slot}/{p}");
                assert_eq!(part_of_milestone(m), p);
                assert!(seen.insert(m));
                assert!(crate::arena::arena_event::event_of_milestone(m).is_none());
            }
        }
        assert!(milestone(MAX_SLOT, PARTS - 1) >= MILESTONE_FLOOR);
        assert!(!is_starter_milestone(MILESTONE_FLOOR - 1));
        assert_eq!(description(-4), "Starter pack (1 of 3)");
        assert_eq!(description(-6), "Starter pack (3 of 3)");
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
            let m = milestone(0, p);
            assert!(m < 0 && is_starter_milestone(m));
            assert!(crate::arena::arena_event::event_of_milestone(m).is_none());
            assert!(seen.insert(m));
        }
        assert!(part_lines(PARTS, &mut rng).is_empty());
        assert!(!is_starter_milestone(0) && !is_starter_milestone(25));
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
    const D215_UP: &str =
        include_str!("../../migrations/2026-12-15-170300-0000_d215_starter_pack/up.sql");
    const D224_UP: &str = include_str!(
        "../../migrations/2026-12-16-230000-0000_d224_starter_pack_per_character/up.sql"
    );

    /// A fresh schema with the tables the rule reads, and d215's migration
    /// applied (as on production) unless `d215` is false.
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
            "CREATE TABLE characters (id UUID PRIMARY KEY, user_id UUID NOT NULL UNIQUE, \
             character JSONB NOT NULL, source_alt_uuid UUID)"
                .into(),
            "CREATE TABLE character_versions (id UUID PRIMARY KEY, character_id UUID NOT NULL, \
             user_id UUID NOT NULL, source_alt_uuid UUID, level INT NOT NULL, \
             saved_at BIGINT NOT NULL DEFAULT 0)"
                .into(),
            "CREATE TABLE arena_ai_copy_users (user_id UUID PRIMARY KEY)".into(),
            "CREATE TABLE test_characters (alt_uuid UUID PRIMARY KEY, user_id UUID NOT NULL)"
                .into(),
        ] {
            exec(&mut conn, &s).await;
        }
        for s in statements(GIFTS_UP) {
            exec(&mut conn, &s).await;
        }
        Some(conn)
    }

    async fn run(conn: &mut AsyncPgConnection, sql: &str) {
        for s in statements(sql) {
            exec(conn, &s).await;
        }
    }

    /// Production's order: d215 ran on 2026-12-15 (marking every account that
    /// had a character `existing`), d224 after it.
    async fn migrate(conn: &mut AsyncPgConnection) {
        run(conn, D215_UP).await;
        run(conn, D224_UP).await;
    }

    async fn new_user(conn: &mut AsyncPgConnection) -> Uuid {
        let user = Uuid::new_v4();
        diesel::sql_query("INSERT INTO users (id) VALUES ($1)")
            .bind::<diesel::sql_types::Uuid, _>(user)
            .execute(conn)
            .await
            .unwrap();
        user
    }

    /// An account whose live row holds a character at `level` with tag `tag`
    /// and alt `alt`; returns (user, row id).
    async fn account(
        conn: &mut AsyncPgConnection,
        level: i32,
        alt: Option<Uuid>,
        tag: &str,
    ) -> (Uuid, Uuid) {
        let user = new_user(conn).await;
        let character = Uuid::new_v4();
        diesel::sql_query(
            "INSERT INTO characters (id, user_id, character, source_alt_uuid) VALUES ($1, $2, $3, $4)",
        )
        .bind::<diesel::sql_types::Uuid, _>(character)
        .bind::<diesel::sql_types::Uuid, _>(user)
        .bind::<diesel::sql_types::Jsonb, _>(
            serde_json::json!({"name": "Hero", "level": level, "tagId": tag}),
        )
        .bind::<diesel::sql_types::Nullable<diesel::sql_types::Uuid>, _>(alt)
        .execute(conn)
        .await
        .unwrap();
        (user, character)
    }

    /// A v5 alt id, as the website mints for its starter and level-1 alts.
    fn web_alt() -> Uuid {
        uuid::Builder::from_random_bytes(*Uuid::new_v4().as_bytes())
            .with_version(uuid::Version::Sha1)
            .into_uuid()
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

    /// Switch the row to another alt, as `switch-alt` does: the outgoing
    /// character is snapshotted under `outgoing_label` at `at`, and the row
    /// takes the incoming alt and its level.
    async fn switch(
        conn: &mut AsyncPgConnection,
        user: Uuid,
        character: Uuid,
        outgoing_label: Option<Uuid>,
        incoming: Option<Uuid>,
        level: i32,
        at: i64,
    ) {
        diesel::sql_query(
            "INSERT INTO character_versions \
             (id, character_id, user_id, source_alt_uuid, level, saved_at) \
             SELECT $1, id, user_id, $2, (character->>'level')::int, $3 FROM characters \
              WHERE id = $4",
        )
        .bind::<diesel::sql_types::Uuid, _>(Uuid::new_v4())
        .bind::<diesel::sql_types::Nullable<diesel::sql_types::Uuid>, _>(outgoing_label)
        .bind::<diesel::sql_types::BigInt, _>(at)
        .bind::<diesel::sql_types::Uuid, _>(character)
        .execute(conn)
        .await
        .unwrap();
        diesel::sql_query("UPDATE characters SET source_alt_uuid = $2 WHERE id = $1")
            .bind::<diesel::sql_types::Uuid, _>(character)
            .bind::<diesel::sql_types::Nullable<diesel::sql_types::Uuid>, _>(incoming)
            .execute(conn)
            .await
            .unwrap();
        set_level(conn, character, level).await;
        let _ = user;
    }

    #[derive(diesel::QueryableByName, Debug, PartialEq)]
    struct GiftRow {
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        milestone: i64,
        #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
        source_alt_uuid: Option<Uuid>,
        #[diesel(sql_type = diesel::sql_types::Bool)]
        granted: bool,
    }

    async fn rows(conn: &mut AsyncPgConnection, user: Uuid) -> Vec<GiftRow> {
        diesel::sql_query(
            "SELECT milestone, source_alt_uuid, granted_at IS NOT NULL AS granted \
             FROM arena_fight_gifts WHERE user_id = $1 ORDER BY milestone DESC",
        )
        .bind::<diesel::sql_types::Uuid, _>(user)
        .load(conn)
        .await
        .unwrap()
    }

    async fn claim_all(conn: &mut AsyncPgConnection, character: Uuid) -> usize {
        let pending = crate::arena::arena_fight_gift::pending_for_live_alt(conn, character)
            .await
            .unwrap();
        for row in &pending {
            assert!(
                crate::arena::arena_fight_gift::mark_granted(conn, row.id, NOW)
                    .await
                    .unwrap()
            );
        }
        pending.len()
    }

    /// Claim every part of the pack the live alt is offered, one after another.
    async fn take_whole_pack(conn: &mut AsyncPgConnection, character: Uuid) {
        for _ in 0..PARTS {
            assert_eq!(claim_all(conn, character).await, 1);
            ensure(conn, character, NOW).await.unwrap();
        }
        assert_eq!(claim_all(conn, character).await, 0);
    }

    async fn ledger_count(conn: &mut AsyncPgConnection, user: Uuid) -> i64 {
        #[derive(diesel::QueryableByName)]
        struct N {
            #[diesel(sql_type = diesel::sql_types::BigInt)]
            n: i64,
        }
        let N { n } = diesel::sql_query(
            "SELECT count(*) AS n FROM starter_pack_characters WHERE user_id = $1",
        )
        .bind::<diesel::sql_types::Uuid, _>(user)
        .get_result(conn)
        .await
        .unwrap();
        n
    }

    /// A born-here character above 45 is paid at first sight, the parts one
    /// after another as each is claimed, offered to its own alt, and then
    /// never again.
    #[tokio::test]
    async fn a_fresh_character_above_45_gets_every_part_once() {
        let Some(mut conn) = fixture().await else {
            return;
        };
        migrate(&mut conn).await;
        let alt = web_alt();
        let (user, character) = account(&mut conn, 60, Some(alt), "0007").await;

        let out = ensure(&mut conn, character, NOW).await.unwrap();
        assert!(
            matches!(out, Outcome::Granted(Origin::WebsiteBuilt, _)),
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
        for (k, m) in [(1usize, -2i64), (2, -3)] {
            claim_all(&mut conn, character).await;
            let out = ensure(&mut conn, character, NOW).await.unwrap();
            assert!(
                matches!(out, Outcome::NextPart(mm, _) if mm == m),
                "part {k}: {out:?}"
            );
        }
        claim_all(&mut conn, character).await;
        for level in [60, 61, 80] {
            set_level(&mut conn, character, level).await;
            assert_eq!(
                ensure(&mut conn, character, NOW).await.unwrap(),
                Outcome::Nothing
            );
        }
        let got: Vec<_> = rows(&mut conn, user)
            .await
            .into_iter()
            .map(|r| (r.milestone, r.source_alt_uuid, r.granted))
            .collect();
        assert_eq!(
            got,
            vec![
                (-1, Some(alt), true),
                (-2, Some(alt), true),
                (-3, Some(alt), true)
            ]
        );
        assert_eq!(ledger_count(&mut conn, user).await, 1);
    }

    /// A character that existed before d215 shipped (its account marked
    /// `existing`) is paid now: the cut-off is gone. So is a character that
    /// passed 45 long ago, and the level-48 starter clone.
    #[tokio::test]
    async fn a_pre_cutoff_fresh_character_gets_it() {
        let Some(mut conn) = fixture().await else {
            return;
        };
        let (old_default, c1) = account(&mut conn, 52, None, ARENA_DEFAULT_TAG).await;
        let (old_clone, c2) = account(&mut conn, 48, None, "0000").await;
        let tag = starter_tag_id(old_clone);
        diesel::sql_query(
            "UPDATE characters SET character = jsonb_set(character, '{tagId}', to_jsonb($2::text)) \
             WHERE id = $1",
        )
        .bind::<diesel::sql_types::Uuid, _>(c2)
        .bind::<diesel::sql_types::Text, _>(tag)
        .execute(&mut conn)
        .await
        .unwrap();
        let (old_web, c3) = account(&mut conn, 45, Some(web_alt()), "0001").await;
        migrate(&mut conn).await;
        // Re-running the idempotent migrations changes nothing.
        migrate(&mut conn).await;

        for (user, c, want) in [
            (old_default, c1, Origin::ArenaDefault),
            (old_clone, c2, Origin::LegacyStarterClone),
            (old_web, c3, Origin::WebsiteBuilt),
        ] {
            let out = ensure(&mut conn, c, NOW).await.unwrap();
            assert!(
                matches!(out, Outcome::Granted(o, _) if o == want),
                "{out:?}"
            );
            assert_eq!(rows(&mut conn, user).await.len(), 1);
        }
    }

    /// A born-here character below 45 waits for 45.
    #[tokio::test]
    async fn a_fresh_character_below_45_is_paid_on_reaching_45() {
        let Some(mut conn) = fixture().await else {
            return;
        };
        migrate(&mut conn).await;
        let (user, character) = account(&mut conn, 1, Some(web_alt()), "0003").await;
        for level in [1, 10, 44] {
            set_level(&mut conn, character, level).await;
            assert_eq!(
                ensure(&mut conn, character, NOW).await.unwrap(),
                Outcome::Nothing
            );
        }
        assert!(rows(&mut conn, user).await.is_empty());
        assert_eq!(ledger_count(&mut conn, user).await, 0);
        set_level(&mut conn, character, 45).await;
        assert!(matches!(
            ensure(&mut conn, character, NOW).await.unwrap(),
            Outcome::Granted(Origin::WebsiteBuilt, _)
        ));
    }

    /// A retail import is never paid, at any level, whether its row carries
    /// the retail alt id or (from before alt ids) only a retail tag.
    #[tokio::test]
    async fn an_imported_character_is_never_paid_at_any_level() {
        let Some(mut conn) = fixture().await else {
            return;
        };
        migrate(&mut conn).await;
        let (stamped, c) = account(&mut conn, 1, Some(Uuid::new_v4()), "0420").await;
        for level in [1, 44, 45, 48, 60, 100] {
            set_level(&mut conn, c, level).await;
            assert_eq!(ensure(&mut conn, c, NOW).await.unwrap(), Outcome::Nothing);
        }
        assert!(rows(&mut conn, stamped).await.is_empty());

        let (unstamped, c) = account(&mut conn, 48, None, "0420").await;
        assert_ne!(starter_tag_id(unstamped), "0420");
        for level in [48, 90] {
            set_level(&mut conn, c, level).await;
            assert_eq!(ensure(&mut conn, c, NOW).await.unwrap(), Outcome::Nothing);
        }
        assert!(rows(&mut conn, unstamped).await.is_empty());
    }

    #[tokio::test]
    async fn an_ai_copy_and_a_test_character_are_never_paid() {
        let Some(mut conn) = fixture().await else {
            return;
        };
        migrate(&mut conn).await;
        let (ai, c) = account(&mut conn, 48, Some(web_alt()), "0001").await;
        diesel::sql_query("INSERT INTO arena_ai_copy_users (user_id) VALUES ($1)")
            .bind::<diesel::sql_types::Uuid, _>(ai)
            .execute(&mut conn)
            .await
            .unwrap();
        assert_eq!(ensure(&mut conn, c, NOW).await.unwrap(), Outcome::Nothing);
        assert!(rows(&mut conn, ai).await.is_empty());

        let alt = web_alt();
        let (tester, c) = account(&mut conn, 60, Some(alt), "0002").await;
        diesel::sql_query("INSERT INTO test_characters (alt_uuid, user_id) VALUES ($1, $2)")
            .bind::<diesel::sql_types::Uuid, _>(alt)
            .bind::<diesel::sql_types::Uuid, _>(tester)
            .execute(&mut conn)
            .await
            .unwrap();
        assert_eq!(ensure(&mut conn, c, NOW).await.unwrap(), Outcome::Nothing);
        assert!(rows(&mut conn, tester).await.is_empty());
    }

    /// Each alt of an account gets its own pack once, on its own milestones,
    /// and a pack is only ever offered to — and continued for — its own alt.
    #[tokio::test]
    async fn each_alt_gets_its_own_pack_once_and_it_lands_on_that_alt() {
        let Some(mut conn) = fixture().await else {
            return;
        };
        migrate(&mut conn).await;
        let (a, b) = (web_alt(), web_alt());
        let (user, row) = account(&mut conn, 48, Some(a), "0005").await;

        // Alt A is paid part 1, then the player switches to B without claiming.
        assert!(matches!(
            ensure(&mut conn, row, NOW).await.unwrap(),
            Outcome::Granted(..)
        ));
        switch(&mut conn, user, row, Some(a), Some(b), 50, NOW + 10).await;

        // B does not see A's part, and gets its own pack on slot 1.
        let out = ensure(&mut conn, row, NOW).await.unwrap();
        assert!(matches!(out, Outcome::Granted(..)), "{out:?}");
        let pending = crate::arena::arena_fight_gift::pending_for_live_alt(&mut conn, row)
            .await
            .unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].source_alt_uuid, Some(b));
        assert_eq!(pending[0].milestone, -4);
        take_whole_pack(&mut conn, row).await;

        // While B is live, A's pack does not advance.
        assert_eq!(ensure(&mut conn, row, NOW).await.unwrap(), Outcome::Nothing);

        // Back on A: its own part 1 is waiting, and the rest follows.
        switch(&mut conn, user, row, Some(b), Some(a), 48, NOW + 20).await;
        assert_eq!(ensure(&mut conn, row, NOW).await.unwrap(), Outcome::Nothing);
        take_whole_pack(&mut conn, row).await;

        // Never again for either.
        for (alt, label) in [(b, a), (a, b)] {
            switch(&mut conn, user, row, Some(label), Some(alt), 60, NOW + 30).await;
            assert_eq!(ensure(&mut conn, row, NOW).await.unwrap(), Outcome::Nothing);
        }
        let got: Vec<_> = rows(&mut conn, user)
            .await
            .into_iter()
            .map(|r| (r.milestone, r.source_alt_uuid, r.granted))
            .collect();
        assert_eq!(
            got,
            vec![
                (-1, Some(a), true),
                (-2, Some(a), true),
                (-3, Some(a), true),
                (-4, Some(b), true),
                (-5, Some(b), true),
                (-6, Some(b), true),
            ]
        );
        assert_eq!(ledger_count(&mut conn, user).await, 2);
    }

    /// The account paid under d215 keeps its pack on slot 0 and that
    /// character is not paid again; another alt on the account now is.
    #[tokio::test]
    async fn a_d215_grant_is_carried_over_and_never_paid_twice() {
        let Some(mut conn) = fixture().await else {
            return;
        };
        run(&mut conn, D215_UP).await;
        let a = web_alt();
        let (user, row) = account(&mut conn, 48, Some(a), "0006").await;
        // d215 pays it (inserted as d215's ensure did) ...
        diesel::sql_query(
            "INSERT INTO starter_pack_accounts \
             (user_id, status, path, character_id, alt_uuid, level, recorded_at) \
             VALUES ($1, 'granted', 'level48_start', $2, $3, 48, $4)",
        )
        .bind::<diesel::sql_types::Uuid, _>(user)
        .bind::<diesel::sql_types::Uuid, _>(row)
        .bind::<diesel::sql_types::Uuid, _>(a)
        .bind::<diesel::sql_types::BigInt, _>(NOW - 100)
        .execute(&mut conn)
        .await
        .unwrap();
        diesel::sql_query(
            "INSERT INTO arena_fight_gifts \
             (id, user_id, character_id, source_alt_uuid, milestone, item, created_at, granted_at) \
             VALUES ($1, $2, $3, $4, -1, '[]'::jsonb, $5, $5)",
        )
        .bind::<diesel::sql_types::Uuid, _>(Uuid::new_v4())
        .bind::<diesel::sql_types::Uuid, _>(user)
        .bind::<diesel::sql_types::Uuid, _>(row)
        .bind::<diesel::sql_types::Uuid, _>(a)
        .bind::<diesel::sql_types::BigInt, _>(NOW - 100)
        .execute(&mut conn)
        .await
        .unwrap();
        // ... then d224 ships.
        run(&mut conn, D224_UP).await;

        // The carried-over pack continues with part 2, not a new pack.
        let out = ensure(&mut conn, row, NOW).await.unwrap();
        assert!(matches!(out, Outcome::NextPart(-2, _)), "{out:?}");
        assert_eq!(claim_all(&mut conn, row).await, 1);
        let out = ensure(&mut conn, row, NOW).await.unwrap();
        assert!(matches!(out, Outcome::NextPart(-3, _)), "{out:?}");
        assert_eq!(claim_all(&mut conn, row).await, 1);
        assert_eq!(ensure(&mut conn, row, NOW).await.unwrap(), Outcome::Nothing);

        // A second alt of that account is paid now, on slot 1.
        let b = web_alt();
        switch(&mut conn, user, row, Some(a), Some(b), 49, NOW + 10).await;
        let out = ensure(&mut conn, row, NOW).await.unwrap();
        assert!(matches!(out, Outcome::Granted(..)), "{out:?}");
        assert_eq!(rows(&mut conn, user).await.last().unwrap().milestone, -4);
    }

    /// An unstamped character paid under its row id and later stamped with an
    /// alt id is the same character: no second pack, and its unclaimed parts
    /// follow it to the alt id. An alt that merely lived in the same row
    /// afterwards is a different character and gets its own.
    #[tokio::test]
    async fn an_unstamped_character_stamped_later_is_not_paid_twice() {
        let Some(mut conn) = fixture().await else {
            return;
        };
        migrate(&mut conn).await;
        let (user, row) = account(&mut conn, 46, None, ARENA_DEFAULT_TAG).await;
        assert!(matches!(
            ensure(&mut conn, row, NOW).await.unwrap(),
            Outcome::Granted(Origin::ArenaDefault, _)
        ));
        // It leaves (filed under S, the id the website names for it), alt B
        // is played and leaves too, and the character comes back as S.
        let (s, b) = (web_alt(), web_alt());
        switch(&mut conn, user, row, Some(s), Some(b), 47, NOW + 10).await;
        // Before the check, B would be offered the unstamped part 1 ...
        let before = crate::arena::arena_fight_gift::pending_for_live_alt(&mut conn, row)
            .await
            .unwrap();
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].source_alt_uuid, None);
        // ... B's first check binds it to S and pays B its own.
        assert!(matches!(
            ensure(&mut conn, row, NOW + 11).await.unwrap(),
            Outcome::Granted(..)
        ));
        let pending = crate::arena::arena_fight_gift::pending_for_live_alt(&mut conn, row)
            .await
            .unwrap();
        assert_eq!(pending.len(), 1, "only B's own part 1");
        assert_eq!(pending[0].source_alt_uuid, Some(b));
        assert_eq!(pending[0].milestone, -4);
        switch(&mut conn, user, row, Some(b), Some(s), 46, NOW + 20).await;

        let out = ensure(&mut conn, row, NOW + 21).await.unwrap();
        assert_eq!(out, Outcome::Nothing, "the same character: no new pack");
        let pending = crate::arena::arena_fight_gift::pending_for_live_alt(&mut conn, row)
            .await
            .unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].milestone, -1);
        assert_eq!(pending[0].source_alt_uuid, Some(s), "bound to the alt now");
        take_whole_pack(&mut conn, row).await;
        assert_eq!(ledger_count(&mut conn, user).await, 2);
        assert_eq!(rows(&mut conn, user).await.len(), 4, "3 + B's part 1");
    }

    /// Before the migration is applied the check fails and pays nothing.
    #[tokio::test]
    async fn without_the_migration_nothing_is_paid() {
        let Some(mut conn) = fixture().await else {
            return;
        };
        run(&mut conn, D215_UP).await;
        let (user, c) = account(&mut conn, 48, Some(web_alt()), "0001").await;
        // Inside the test transaction a failed statement aborts it, so check
        // the error and the absence of rows through a savepoint.
        let res = conn
            .transaction(|conn| ensure(conn, c, NOW).scope_boxed())
            .await;
        assert!(res.is_err());
        assert!(rows(&mut conn, user).await.is_empty());
    }
}
