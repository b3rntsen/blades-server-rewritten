//! Build a `Fighter`'s combat [`Loadout`] from the imported character.
//!
//! [`from_character`] is a **pure** parser (no DB) over the stored
//! `CompleteCharacter` + `CompleteInventory` (the matchmaker does the async query
//! and calls this).
//!
//! # Phase 3 — this now runs on real item data
//!
//! Every equipped item's `itemTemplateId` is looked up in [`gamedata`]:
//!
//! * **weapon** → `base_damage` / `damage_type` / `weapon_class` / `attack_delay` /
//!   `recovery_time` / `block_base` / `optimal_block_boost`, plus the item's own
//!   `tempering_level` via [`tables::tempering_bonus`];
//! * **armor** → summed `armor_rating` (Phase 3.3);
//! * **shield** → `block_base` + `optimal_block_boost` (Phase 3.5);
//! * **enchantments** → dispatched on the family's **logic class**
//!   (`WeaponDamageFirePropertyLogic`, `ResistFrostPropertyLogic`, …), with the
//!   magnitude from that family's own tier curve (Phase 3.6/3.7);
//! * **abilities** → the full 63-ability shipped table (Phase 3.11).
//!
//! What is *deleted*: `DEFAULT_WEAPON_WEIGHT` (the hardcoded `Light`), the
//! 8-char-prefix `defensive_enchant` matcher and its four invented per-tier
//! constants (`RESIST_PER_TIER` 8.0, `FORTIFY_CONDITION_PER_TIER` 0.02,
//! `ELEM_PIERCE_PER_TIER` 0.04, `STATUS_DUR_STEP` 0.03), and the single-prefix
//! `ability_tag_for_template`.

use blades_lib::user_data::{CompleteCharacter, CompleteInventory};
use serde_json::Value;
use std::collections::HashMap;
use uuid::Uuid;

use super::gamedata;
use super::state::{
    AbilityTag, ActorAnimation, DamageSource, DamageType, EquippedAbility, InnateBaseResistance,
    InnateDamageFactor, Loadout, StatusEffectType, WeaponProfile,
};
use super::tables;

/// A representative starter loadout, used when there is no character row / no DB
/// (bots, ghosts, tests). Built from **real shipped templates** rather than the
/// UESP fallback surface, so even the bot path exercises the real data model:
/// a tempering-4 **Glass Dagger** + **Chaurus Shield**, both L28-equippable, with a
/// tier-3 `Weapon Shock Damage` enchant (the historical starter flavour).
pub fn starter() -> Loadout {
    const STARTER_LEVEL: u16 = 30;
    let mut lo = Loadout {
        level: STARTER_LEVEL,
        status_dur_mult: 1.0,
        shield_optimal_block_boost: 1.0,
        weapon_optimal_block_boost: 1.0,
        ..Default::default()
    };
    // The shield goes on FIRST. `install_weapon` reads `has_shield` to decide
    // whether the weapon is being wielded two-handed, and the starter carries a
    // Chaurus Shield — installing the weapon first would classify it as
    // two-handed and quietly hand the starter 15% more damage.
    if let Some(sh) = gamedata::shield(STARTER_SHIELD) {
        install_shield(&mut lo, sh, 0);
    }
    match gamedata::weapon(STARTER_WEAPON) {
        Some(w) => install_weapon(&mut lo, w, STARTER_TEMPERING),
        None => lo.weapon = fallback_weapon_profile(STARTER_LEVEL),
    }
    lo.enchants = vec![(DamageType::Shock, STARTER_ENCHANT_TIER)];
    lo
}

/// `Glass Dagger` — Light / Slashing, `base_damage` 72.0, `block_base` 36.0, req L28.
const STARTER_WEAPON: &str = "82ed9c7a-bda4-446d-a83f-586d239e2fb9";
/// `Chaurus Shield` — `block_base` 240.0, req L28.
const STARTER_SHIELD: &str = "069654c7-32a6-4391-a944-3f1f97efa11c";
/// Tempering 4 → `QUALITY_BONUS[4] 15.0 × Light 0.60 = 9.0` → base 81.0.
const STARTER_TEMPERING: u64 = 4;
/// `Weapon Shock Damage` tier 3 (`value 1318`) → 23.84 damage + an equal Magicka drain.
const STARTER_ENCHANT_TIER: u8 = 3;

/// Build a [`WeaponProfile`] from a resolved shipped template + the instance's
/// `tempering_level`. [Phase 3.1/3.2]
pub fn weapon_profile(w: &'static gamedata::WeaponStats, tempering_level: u64) -> WeaponProfile {
    let weight = tables::Weight::from_class(w.weapon_class);
    let ty = map_damage_type(w.damage_type);
    let base = w.base_damage + tables::tempering_bonus(weight, tempering_level);
    WeaponProfile {
        primary_type: Some(ty),
        base_by_type: vec![(ty, base)],
        weight: Some(weight),
    }
}

/// The base damage a template deals in the hands it is actually being used in.
///
/// Every one of the 370 shipped weapon templates carries BOTH figures and nothing
/// read the two-handed one, so every two-handed wielder has been swinging at the
/// one-handed number. 129 templates set it 1.15x higher (Steel Longsword
/// 132 → 151.8, Thunderfell 192 → 220.8); 238 set the two figures equal, where
/// this changes nothing.
///
/// **Guard on zero.** Three templates — Goblin Caster Staff, Lich Sword, Outcast
/// Staff — ship `base_two_handed_damage: 0.0`. Taking that literally would make
/// them deal nothing at all, so a zero falls back to the one-handed figure rather
/// than being treated as data.
fn base_damage_in_hand(w: &gamedata::WeaponStats, two_handed: bool) -> f32 {
    if two_handed && w.base_two_handed_damage > 0.0 {
        w.base_two_handed_damage
    } else {
        w.base_damage
    }
}

/// Install a resolved weapon template onto `lo`: the damage profile, the template
/// (for cadence, Phase 3.12) and the weapon's Block Rating contribution.
///
/// Handedness comes from `lo.has_shield`: Blades lets the same weapon be used
/// one-handed with a shield or two-handed without one, and the shipped data
/// carries a separate base damage for each. So the shield must already be
/// installed when this runs — see the ordering note in [`starter`].
fn install_weapon(lo: &mut Loadout, w: &'static gamedata::WeaponStats, tempering_level: u64) {
    let two_handed = !lo.has_shield;
    let weight = tables::Weight::from_class(w.weapon_class);
    let ty = map_damage_type(w.damage_type);
    let base = base_damage_in_hand(w, two_handed)
        + tables::tempering_bonus_in_hand(weight, tempering_level, two_handed);
    lo.weapon = WeaponProfile {
        primary_type: Some(ty),
        base_by_type: vec![(ty, base)],
        weight: Some(weight),
    };
    lo.weapon_template = Some(w);
    lo.weapon_optimal_block_boost = w.optimal_block_boost;
    // The weapon is the blocking item only when no shield is equipped.
    if !lo.has_shield {
        lo.block_rating = blocking_item_rating(w.uuid, w.block_base, tempering_level);
    }
}

/// Install an equipped shield: it becomes the blocking item, whatever the weapon.
fn install_shield(lo: &mut Loadout, s: &'static gamedata::ShieldStats, tempering_level: u64) {
    lo.has_shield = true;
    lo.block_rating = blocking_item_rating(s.uuid, s.block_base, tempering_level);
    lo.shield_optimal_block_boost = s.optimal_block_boost;
    // A Shield Bash hits with the shield's own `_damageBase` (M-bash-source, PR-05).
    lo.shield_damage = s.damage_base;
}

/// The blocking item's rating `R0`: the temper-level block value when the item is
/// tempered, otherwise its `blockBase`, ceiled.
///
/// `get_EquippedBlockRating@0x1c54420` adds `CeilToInt(item rating)` from
/// `GetDisplayedBlockRatingForItem@0x1c56504`, which reads
/// `GetTemperPropertiesForLevel(level) +0x18` for a tempered item and
/// `IBlockingItemTemplate.GetBlockBase()` otherwise. The broken-item factor is not
/// applied: PvP items do not degrade (`DegradeBlockingItem` is a `ret` stub on both
/// PvP actors) and its value is not extracted.
pub fn blocking_item_rating(uuid: &str, block_base: f32, tempering_level: u64) -> f32 {
    blocking_item_raw_rating(uuid, block_base, tempering_level).ceil()
}

/// The blocking item's rating before `CeilToInt`: what `GetRawXValue@0x24d0ae4`
/// multiplies a material property by (tracker #562).
pub fn blocking_item_raw_rating(uuid: &str, block_base: f32, tempering_level: u64) -> f32 {
    super::block_temper::tempered_block_value(uuid, tempering_level).unwrap_or(block_base)
}

/// One armour piece's rating `P`: the temper-level `protection` value when the piece
/// is tempered, otherwise the template's `armorRating`.
///
/// `Actor$$GetDisplayedProtectionRatingForItem@0x1c56260` reads
/// `GetTemperPropertiesForLevel(level) +0x18` for a tempered item and the template
/// `armorRating` (+0x110) for an untempered one, then `CeilToInt`s it, and
/// `GetEquippedProtectionRating@0x1c55da4` sums those per-piece integers. A material
/// property's `GetRawXValue@0x24d0ae4` multiplies by the same `P`, un-ceiled, so
/// this returns the raw value and the Armor Rating sum ceils it.
pub fn armor_piece_rating(a: &gamedata::ArmorStats, tempering_level: u64) -> f32 {
    super::armor_temper::tempered_armor_value(a.uuid, tempering_level).unwrap_or(a.armor_rating)
}

/// The UESP fallback surface, for characters whose weapon does not resolve to a
/// shipped template (imported without inventory, bots).
fn fallback_weapon_profile(level: u16) -> WeaponProfile {
    let weight = tables::Weight::Light;
    WeaponProfile {
        primary_type: Some(DamageType::Slashing),
        base_by_type: vec![(
            DamageType::Slashing,
            tables::fallback::weapon_base_for_level(level, weight),
        )],
        weight: Some(weight),
    }
}

/// `gamedata::DamageType` → the combat model's `DamageType`. The two enums share
/// the client's raw values (`1 = Slashing, 2 = Cleaving, 3 = Bashing, 4..7 =
/// Fire/Frost/Shock/Poison`) — correction 3: the physical trio is a *swing shape*,
/// not a physical/elemental split.
pub fn map_damage_type(t: gamedata::DamageType) -> DamageType {
    match t {
        gamedata::DamageType::None => DamageType::None,
        gamedata::DamageType::Slashing => DamageType::Slashing,
        gamedata::DamageType::Cleaving => DamageType::Cleaving,
        gamedata::DamageType::Bashing => DamageType::Bashing,
        gamedata::DamageType::Fire => DamageType::Fire,
        gamedata::DamageType::Frost => DamageType::Frost,
        gamedata::DamageType::Shock => DamageType::Shock,
        gamedata::DamageType::Poison => DamageType::Poison,
    }
}

/// Parse a combat [`Loadout`] from a player's stored character + inventory.
pub fn from_character(character: &CompleteCharacter, inventory: &CompleteInventory) -> Loadout {
    let mut lo = Loadout {
        level: character.level,
        // The character's own attribute spend. `Fighter::new` turns these into max
        // Stamina / Magicka; see `state::pool_for_points`.
        stamina_points: character.stamina_attribute_points as u16,
        magicka_points: character.magicka_attribute_points as u16,
        has_character: true,
        display_name: character.name.clone(),
        status_dur_mult: 1.0,
        shield_optimal_block_boost: 1.0,
        // The shipped value on 363 of 370 weapons; replaced when the weapon resolves.
        weapon_optimal_block_boost: 1.0,
        ..Default::default()
    };

    // Prepass: Synergy and perk ranks both need actor-wide information before any
    // property's xValue is resolved.
    let mut armor_pieces: Vec<(u8, u8)> = Vec::new();
    let mut grade_bonus: HashMap<String, u16> = HashMap::new();
    let mut property_counts: HashMap<Uuid, usize> = HashMap::new();
    for eq in inventory.loadout.equipped_items.0.values() {
        let template = eq.item.item_template_id.as_hyphenated().to_string();
        if let Some(a) = gamedata::armor(&template) {
            armor_pieces.push((a.equipment_slot, a.armor_set));
        }
        collect_grade_bonus_for_item(&template, &eq.item.properties.grading, &mut grade_bonus);
        collect_template_grade_bonus(&template, &mut grade_bonus);
        for (property_uuid, _) in gamedata::mandatory_properties(&template)
            .iter()
            .chain(super::artifact_properties::mandatory_properties(&template))
        {
            if let Ok(id) = Uuid::parse_str(property_uuid) {
                *property_counts.entry(id).or_default() += 1;
            }
        }
        for prop in &eq.item.properties.enchanting {
            *property_counts.entry(prop.id).or_default() += 1;
        }
    }

    lo.abilities = parse_equipped_abilities(&character.equipped_abilities, &character.abilities);
    apply_grade_bonuses(&mut lo.abilities, &grade_bonus);
    let mut learned = learned_perks(&character.abilities);
    apply_grade_bonuses(&mut learned, &grade_bonus);
    lo.perks = super::perks::PerkBonuses::resolve(
        &learned,
        super::perks::matched_armor_set(&armor_pieces),
    );

    // WEAPON RAVAGE NEEDS THE WEAPON'S CLASS while the properties are applied
    // (report #542). `push_ravage` reads its curve (light/versatile/heavy) off
    // `lo.weapon.weight`, but the weapon is only installed after the item loop below,
    // so every weapon ravage — template (Baridan's Axe) or rolled enchant — saw `None`
    // and was dropped. Resolve the class first, picking the same weapon the loop will
    // (highest base damage, first wins); `install_weapon` then replaces the profile.
    lo.weapon.weight = inventory
        .loadout
        .equipped_items
        .0
        .values()
        .filter_map(|eq| gamedata::weapon(&eq.item.item_template_id.as_hyphenated().to_string()))
        .fold(
            None::<&'static gamedata::WeaponStats>,
            |best, w| match best {
                Some(b) if w.base_damage <= b.base_damage => Some(b),
                _ => Some(w),
            },
        )
        .map(|w| tables::Weight::from_class(w.weapon_class));

    let mut weapon: Option<(&'static gamedata::WeaponStats, u64)> = None;

    for eq in inventory.loadout.equipped_items.0.values() {
        let template = eq.item.item_template_id.as_hyphenated().to_string();
        let mut item_rating_for_material = None;

        // --- item stats (Phase 3.1/3.2/3.3/3.5) ---
        if let Some(w) = gamedata::weapon(&template) {
            // Prefer the highest-damage resolvable weapon if several are equipped
            // (the client only ever equips one, but be deterministic).
            let better = weapon
                .map(|(p, _)| w.base_damage > p.base_damage)
                .unwrap_or(true);
            if better {
                weapon = Some((w, eq.item.tempering_level));
            }
        } else if let Some(a) = gamedata::armor(&template) {
            // The piece's TEMPERED rating (tracker #536). The Armor Rating sums it
            // ceiled per piece; material properties scale by it un-ceiled.
            let rating = armor_piece_rating(a, eq.item.tempering_level);
            lo.armor_rating += rating.ceil();
            item_rating_for_material = Some(rating);
        } else if let Some(s) = gamedata::shield(&template) {
            install_shield(&mut lo, s, eq.item.tempering_level);
            // Material properties scale by the UNROUNDED rating, as the armour path
            // does; only the equipped block rating is ceiled.
            item_rating_for_material = Some(blocking_item_raw_rating(
                &template,
                s.block_base,
                eq.item.tempering_level,
            ));
        }

        // --- the TEMPLATE's mandatory properties -------------------------------
        //
        // Artifact effects live on the template, not on the item instance. Captured
        // artifact instances carry `properties: null` outright — Ebony Mail,
        // Dragon's Blight and Warlock's Ring all do — while ordinary items carry an
        // ENCHANTING array. So the instance loop below sees ZERO properties for every
        // artifact, and all 24 of them were pure stat-sticks: Dawnbreaker's fire
        // damage and its EDIR, Dragon's Blight's 4961 armour piercing, Lord's Mail's
        // poison resist, Guardian's Claymore's PowerfulBlock — every one discarded.
        //
        // These run through the SAME `apply_enchant` as instance enchants, so nothing
        // new is modelled here; the properties simply arrive. A property whose logic
        // has no arm yet still falls through `apply_enchant`'s `_ => {}` exactly as
        // before, so this cannot switch on anything unmodelled by accident.
        // `1 + Σ Fortify Primary Enchant` over EVERY property of this item. The client
        // walks `Item._properties` (`GetXValueMultiplier@0x24d0d2c`), and
        // `Item$$SetupDefaultProperties@0x1f2bae0` puts the template's mandatory
        // properties into that same list (`Item$$AddProperty@0x1f2d200`), so an
        // artifact's built-in Fortify Primary (Sunderblade, Onyx Saber/Cleaver,
        // Akaviri Blade, Stendarr's Hammer) raises its built-in primaries too.
        let instance_props = eq.item.properties.enchanting.iter().map(|prop| {
            (
                prop.id.as_hyphenated().to_string(),
                prop.tier.min(u8::MAX as u64) as u8,
            )
        });
        let template_props = gamedata::mandatory_properties(&template)
            .iter()
            .chain(super::artifact_properties::mandatory_properties(&template))
            .map(|(id, tier)| ((*id).to_string(), *tier));
        let primary_mult = 1.0
            + instance_props
                .chain(template_props)
                .filter_map(|(id, tier)| {
                    let family = gamedata::enchant_family(&id)?;
                    (family.logic == "FortifyPrimaryEnchantPropertyLogic")
                        .then(|| gamedata::enchant_magnitude(&family.uuid, tier).unwrap_or(0.15))
                })
                .sum::<f32>();

        apply_template_properties_with_context(
            &mut lo,
            &template,
            item_rating_for_material,
            &property_counts,
            primary_mult,
        );

        // --- enchantments, dispatched on the family's LOGIC CLASS (Phase 3.6/3.7) ---
        for prop in &eq.item.properties.enchanting {
            let tier = prop.tier.min(u8::MAX as u64) as u8;
            // Record the property id for EVERY equipped item before dispatching.
            // Enchantment Synergy counts identical property ids ACTOR-WIDE
            // (`ActorBonusHandler.HasMatchingItemBonus` walks `_bonusesByItem` across
            // all items and returns `matchCount > 1`), so armour and jewellery count
            // just as much as the weapon.
            lo.property_ids.push(prop.id);
            let before = lo.enchants.len();
            let family = gamedata::enchant_family(&prop.id.as_hyphenated().to_string());
            let xvalue_multiplier = family
                .map(|f| {
                    item_property_xvalue_multiplier(
                        f.logic,
                        primary_mult,
                        lo.perks.enchantment_synergy,
                        property_counts.get(&prop.id).copied().unwrap_or(0),
                    )
                })
                .unwrap_or(1.0);
            apply_enchant_with_rating_and_multiplier(
                &mut lo,
                &prop.id,
                tier,
                item_rating_for_material,
                xvalue_multiplier,
            );
            // Keep `enchant_property_ids` positionally aligned with `enchants`: an
            // enchant that produced a damage track records the property behind it.
            //
            // The track's damage is read from the weapon-class table at hit time, so
            // the Fortify Primary share of its xValue multiplier rides along in
            // `enchant_primary_multipliers`; the magnitude `apply_enchant` scaled is
            // not used for a weapon damage track (report #608). A template track
            // (Dawnbreaker's fire) pushed earlier carries none: pad it with 1.0 so
            // this item's entries land on their own indices.
            lo.enchant_primary_multipliers.resize(before, 1.0);
            for _ in before..lo.enchants.len() {
                lo.enchant_property_ids.push(prop.id);
                lo.enchant_primary_multipliers.push(primary_mult);
            }
        }
    }

    match weapon {
        Some((w, tempering)) => install_weapon(&mut lo, w, tempering),
        None => lo.weapon = fallback_weapon_profile(character.level),
    }

    // PERKS come from the LEARNED abilities, not the equip slots.
    //
    // The client registers every learned perk (`LearnedAbilitiesHandler$$
    // RegisterAbility@0x1A89724` tail-calls `ApplyPerkBonuses` iff `_abilityType ==
    // Perk`, for every member of the persisted `Abilities` node), and its ability
    // menu has six slots — spells 0-2, maneuvers 3-5 — and no perk slot. We read
    // perks from `equippedAbilities` only, so on prod (2026-09-25) 0 of 73 characters
    // with equip slots had a perk there while 67 had learned perks: NO real character
    // got any perk in the arena.
    //
    // Rank per `PlayerActor$$GetHighestAvailableRank@0x1868F8C`:
    // `min(_maximumLevel, learnedRank + Σ gear bonus ranks)` — the same
    // `apply_grade_bonuses` the equipped abilities use, after grading, so a perk
    // raised by jewellery pays out at the raised rank.
    if !learned.is_empty() {
        // One line per fighter per match: the only evidence on prod that perks are
        // reaching the arena at all (the defect this replaces was silent).
        log::info!(
            "loadout: {} learned perk(s): {}",
            learned.len(),
            learned
                .iter()
                .map(|a| format!(
                    "{}@{}",
                    gamedata::ability(&a.instance_uuid)
                        .map(|x| x.editor_name)
                        .unwrap_or("?"),
                    a.level
                ))
                .collect::<Vec<_>>()
                .join(", "),
        );
    }
    // Matching Set is a static gear property once the set test has passed, so it
    // folds straight into the rating rather than being re-checked per hit.
    lo.armor_rating += lo.perks.matching_set_armor;

    lo.paralyze_rank = lo
        .abilities
        .iter()
        .find(|a| a.tag == AbilityTag::Paralyze)
        .map(|a| a.level)
        .unwrap_or(0);

    lo
}

/// Apply `CharacterVisualCategory._innateBonuses` from `.cre/reference/game-defs/races.json`.
///
/// `from_character` deliberately stays a pure parser over character + inventory; race
/// lives in `data.customization.CharacterUID`, so callers with that profile blob opt
/// in here after building the equipment loadout.
pub fn apply_racial_innates_from_customization(lo: &mut Loadout, customization: &Value) {
    let Some(uid) = customization_character_uid(customization) else {
        return;
    };
    match racial_innate_category_for_character_uid(uid) {
        Some(BRETON_RACE_CATEGORY) => {
            push_base_resist(
                lo,
                &[],
                &[
                    DamageSource::Spell,
                    DamageSource::ContinuousSpell,
                    DamageSource::AreaEffect,
                    DamageSource::EchoWeapon,
                ],
                0.10,
            );
            push_weapon_factor(lo, tables::Weight::Versatile, 0.05);
        }
        Some(ORC_RACE_CATEGORY) => {
            lo.innate_armor_multiplier += 0.05;
            push_source_factor(
                lo,
                &[DamageSource::WeaponManeuver, DamageSource::ShieldManeuver],
                0.05,
            );
        }
        Some(IMPERIAL_RACE_CATEGORY) => {
            lo.innate_healing_multiplier += 0.05;
            push_weapon_factor(lo, tables::Weight::Versatile, 0.05);
        }
        Some(REDGUARD_RACE_CATEGORY) => {
            push_base_resist(lo, &[DamageType::Poison], &[], 0.15);
            lo.innate_regen_multipliers[1] += 0.05;
        }
        Some(NORD_RACE_CATEGORY) => {
            push_base_resist(lo, &[DamageType::Frost], &[], 0.15);
            push_weapon_factor(lo, tables::Weight::Heavy, 0.05);
        }
        Some(WOOD_ELF_RACE_CATEGORY) => {
            push_base_resist(lo, &[DamageType::Poison], &[], 0.15);
            push_source_factor(
                lo,
                &[DamageSource::WeaponManeuver, DamageSource::ShieldManeuver],
                0.05,
            );
        }
        Some(DARK_ELF_RACE_CATEGORY) => {
            push_base_resist(lo, &[DamageType::Fire], &[], 0.15);
            push_source_factor(
                lo,
                &[
                    DamageSource::Spell,
                    DamageSource::ContinuousSpell,
                    DamageSource::AreaEffect,
                    DamageSource::EchoWeapon,
                ],
                0.05,
            );
        }
        Some(HIGH_ELF_RACE_CATEGORY) | Some(HIGH_ELF_VARIANT_RACE_CATEGORY) => {
            push_base_resist(lo, &[DamageType::Shock], &[], 0.15);
            lo.innate_regen_multipliers[2] += 0.05;
        }
        Some(KHAJIIT_RACE_CATEGORY) => {
            lo.innate_armor_multiplier += 0.05;
            push_type_factor(lo, &[DamageType::Poison], 0.10);
        }
        Some(ARGONIAN_RACE_CATEGORY) => {
            lo.innate_regen_multipliers[0] += 0.05;
            push_weapon_factor(lo, tables::Weight::Light, 0.05);
        }
        _ => {}
    }
}

const BRETON_RACE_CATEGORY: &str = "342a912a-ab40-4acc-8a48-c5a10476bac0";
const ORC_RACE_CATEGORY: &str = "e1bb7fe2-4d60-4b7f-bd4d-a55da2edf922";
const IMPERIAL_RACE_CATEGORY: &str = "ff21fc3d-6afa-4c18-9844-05daaa60fb19";
const REDGUARD_RACE_CATEGORY: &str = "a183c3ad-dc3d-42fd-9566-8727f9543304";
const NORD_RACE_CATEGORY: &str = "6a386cd0-36c2-463a-b6a4-418b0bbeb159";
const DREMORA_RACE_CATEGORY: &str = "5961c0ba-0193-45f9-a45d-42c1cb70a9e0";
const WOOD_ELF_RACE_CATEGORY: &str = "8905a147-84f6-4730-ae2f-cf6f69559d3f";
const DARK_ELF_RACE_CATEGORY: &str = "84cb19ea-f66f-4451-8f66-018338d070b4";
const HIGH_ELF_RACE_CATEGORY: &str = "8d9c8503-d992-45f2-910e-befd2201d3a1";
const HIGH_ELF_VARIANT_RACE_CATEGORY: &str = "468f591f-5f01-4b41-9d98-cda62918f83b";
const KHAJIIT_RACE_CATEGORY: &str = "127a8438-5903-4f91-9587-a4142ed12866";
const ARGONIAN_RACE_CATEGORY: &str = "8accc37f-1a14-453a-b30a-7d4163de2a11";

/// The playable races as `(CharacterUID category, name)`, for callers that let a
/// person pick one (the gear calculator). The innates themselves stay in
/// [`apply_racial_innates_from_customization`].
pub(crate) const RACE_CATEGORIES: [(&str, &str); 11] = [
    (ARGONIAN_RACE_CATEGORY, "Argonian"),
    (BRETON_RACE_CATEGORY, "Breton"),
    (DARK_ELF_RACE_CATEGORY, "Dark Elf"),
    (DREMORA_RACE_CATEGORY, "Dremora"),
    (HIGH_ELF_RACE_CATEGORY, "High Elf"),
    (IMPERIAL_RACE_CATEGORY, "Imperial"),
    (KHAJIIT_RACE_CATEGORY, "Khajiit"),
    (NORD_RACE_CATEGORY, "Nord"),
    (ORC_RACE_CATEGORY, "Orc"),
    (REDGUARD_RACE_CATEGORY, "Redguard"),
    (WOOD_ELF_RACE_CATEGORY, "Wood Elf"),
];

/// The race category a profile's `CharacterUID` belongs to, if it is a known one.
pub(crate) fn race_category(customization: &Value) -> Option<&'static str> {
    let category =
        racial_innate_category_for_character_uid(customization_character_uid(customization)?)?;
    RACE_CATEGORIES
        .iter()
        .map(|(id, _)| *id)
        .find(|id| *id == category)
        .or((category == HIGH_ELF_VARIANT_RACE_CATEGORY).then_some(HIGH_ELF_RACE_CATEGORY))
}

/// Resolve the live profile `CharacterUID` (a CharacterVisual/player-preset id)
/// to the `CharacterVisualCategory` id whose `_innateBonuses` retail applies.
///
/// Provenance:
/// * race category ids and bonuses: `reference/game-defs/races.json`, generated
///   from the APK `CharacterVisualCategoryList` ScriptableObject by
///   `reference/game-defs/extract/x_races.py`;
/// * live visual ids: `~/Projects/blades-capture/web/lib/arena-appearance.ts`
///   `PLAYER_VISUALS`, cross-checked against
///   `scripts/profile_parser.py::derive_race`. Male Nord is the recovered
///   `WIRE_VISUALS_NOT_IN_CAPTURES` entry there.
///
/// Direct category ids are accepted too, so tests and any already-normalized
/// callers keep behaving.
fn racial_innate_category_for_character_uid(uid: &str) -> Option<&str> {
    match uid {
        BRETON_RACE_CATEGORY
        | ORC_RACE_CATEGORY
        | IMPERIAL_RACE_CATEGORY
        | REDGUARD_RACE_CATEGORY
        | NORD_RACE_CATEGORY
        | DREMORA_RACE_CATEGORY
        | WOOD_ELF_RACE_CATEGORY
        | DARK_ELF_RACE_CATEGORY
        | HIGH_ELF_RACE_CATEGORY
        | HIGH_ELF_VARIANT_RACE_CATEGORY
        | KHAJIIT_RACE_CATEGORY
        | ARGONIAN_RACE_CATEGORY => Some(uid),

        "a84028f9-aa59-4a02-995d-e6125b0efd27" | "9c2cc2b3-804c-4e97-8ad5-56371690bdf5" => {
            Some(ARGONIAN_RACE_CATEGORY)
        }
        "6e8d9d40-6d1b-4167-a223-f9a3c5c0936b" | "46b0d965-00be-478d-914a-996ff8f3e5a0" => {
            Some(BRETON_RACE_CATEGORY)
        }
        "142ed7a5-efdd-40b7-8a69-78f802404ecb" | "95d7a396-de4b-4803-ac37-6c068946d52c" => {
            Some(DARK_ELF_RACE_CATEGORY)
        }
        "a3e00d58-d589-4b37-aa9c-01a4ecf1e1dc" | "ab8fa65a-84db-4698-8788-a77f557286cc" => {
            Some(DREMORA_RACE_CATEGORY)
        }
        "370c058c-140d-4840-90ae-eac4efc11726" | "18db9526-81b9-4df3-8355-454bfabe5ba3" => {
            Some(HIGH_ELF_RACE_CATEGORY)
        }
        "ccce1d22-f862-4b83-9636-6c5dfb53f528" | "d6eac1b4-2f2d-46c1-b039-8ee73d844e5d" => {
            Some(IMPERIAL_RACE_CATEGORY)
        }
        "81c01573-8c66-48d2-856a-25459fbb97b8" | "33e66455-3bc5-4fe9-89de-607ba3e975cc" => {
            Some(KHAJIIT_RACE_CATEGORY)
        }
        "2a36970f-ab56-4ae6-966f-d826f30a4e36" | "79c1d00e-a0ac-495a-910c-23d3040c1193" => {
            Some(NORD_RACE_CATEGORY)
        }
        "9fe5a7ee-8126-46e7-9f89-362fb455cf49" | "5b5f2f42-fc18-4173-82fa-1108b947264f" => {
            Some(ORC_RACE_CATEGORY)
        }
        "40c381f6-4004-4580-908e-22b1c130174f" | "7fc6073c-93ca-43c2-9235-0dc72ad108e7" => {
            Some(REDGUARD_RACE_CATEGORY)
        }
        "e48c092b-8ddf-492d-85b8-ad71207be644" | "c65c7a08-ed74-4f55-be60-52822b04cbd0" => {
            Some(WOOD_ELF_RACE_CATEGORY)
        }
        _ => None,
    }
}

pub(crate) fn customization_character_uid(customization: &Value) -> Option<&str> {
    let uid = customization.get("CharacterUID")?;
    uid.as_str()
        .or_else(|| {
            uid.get("id")
                .and_then(|id| id.get("_v"))
                .and_then(Value::as_str)
        })
        .or_else(|| uid.get("_v").and_then(Value::as_str))
}

fn push_type_factor(lo: &mut Loadout, damage_types: &[DamageType], factor: f32) {
    lo.innate_damage_factors.push(InnateDamageFactor {
        damage_types: damage_types.to_vec(),
        damage_sources: Vec::new(),
        weapon_class: None,
        factor,
    });
}

fn push_source_factor(lo: &mut Loadout, damage_sources: &[DamageSource], factor: f32) {
    lo.innate_damage_factors.push(InnateDamageFactor {
        damage_types: Vec::new(),
        damage_sources: damage_sources.to_vec(),
        weapon_class: None,
        factor,
    });
}

fn push_weapon_factor(lo: &mut Loadout, weapon_class: tables::Weight, factor: f32) {
    lo.innate_damage_factors.push(InnateDamageFactor {
        damage_types: Vec::new(),
        damage_sources: Vec::new(),
        weapon_class: Some(weapon_class),
        factor,
    });
}

fn push_base_resist(
    lo: &mut Loadout,
    damage_types: &[DamageType],
    damage_sources: &[DamageSource],
    factor: f32,
) {
    lo.innate_base_resistances.push(InnateBaseResistance {
        damage_types: damage_types.to_vec(),
        damage_sources: damage_sources.to_vec(),
        factor,
    });
}

fn profile_base(p: &WeaponProfile) -> f32 {
    p.base_by_type.iter().map(|(_, v)| *v).sum()
}

// ---------------------------------------------------------------------------
// Enchantments — dispatched on the shipped `ItemPropertyLogic` subclass
// ---------------------------------------------------------------------------

/// The ability Spellbreaker's `ShieldWardSpellCastPropertyLogic` casts
/// (`_abilityToCast._abilityUid`): editor name `Spellbreaker`, one rank.
const SPELLBREAKER_ABILITY: &str = "63c09fe6-a62b-42bd-93df-a9a6db6a2321";

/// Apply one `{id, tier}` ENCHANTING property to `lo`, dispatching on the shipped
/// family's **logic class** (correction 2: the `_value` curve is *shared* — 32 of
/// 116 families use the identical `268 … 7591` ramp — so the logic class, not the
/// magnitude, is what an enchantment *is*).
///
/// Unknown families are ignored (they are cosmetic / out-of-combat / economy
/// logics such as `SelfRepairOnFrostDamagePropertyLogic`).
pub(super) fn apply_enchant(lo: &mut Loadout, id: &Uuid, tier: u8) {
    apply_enchant_with_rating(lo, id, tier, None);
}

fn apply_enchant_with_rating(lo: &mut Loadout, id: &Uuid, tier: u8, item_rating: Option<f32>) {
    apply_enchant_with_rating_and_multiplier(lo, id, tier, item_rating, 1.0);
}

fn apply_enchant_with_rating_and_multiplier(
    lo: &mut Loadout,
    id: &Uuid,
    tier: u8,
    item_rating: Option<f32>,
    xvalue_multiplier: f32,
) {
    let uuid = id.as_hyphenated().to_string();
    let Some(family) = gamedata::enchant_family(&uuid) else {
        return;
    };
    let value = family.value(tier).unwrap_or(0.0);
    // SHIPPED magnitude first. `enchant_value x ENCHANT_DAMAGE_PER_VALUE` is a
    // back-solve from ONE capture of ONE family and is wrong by 0.5x to 915x
    // elsewhere; the client ships the real per-family curve. Falls back to the old
    // inference only where the client ships no table, so nothing silently drops to
    // zero. See `gamedata::ENCHANT_MAGNITUDES`.
    let mut magnitude = gamedata::enchant_magnitude(&uuid, tier)
        .unwrap_or_else(|| value * tables::ENCHANT_DAMAGE_PER_VALUE);
    if family.logic != "FortifyPrimaryEnchantPropertyLogic" {
        magnitude *= xvalue_multiplier.max(0.0);
    }

    match family.logic {
        // ---- offensive weapon damage tracks -------------------------------
        "WeaponDamageFirePropertyLogic" => push_enchant(lo, DamageType::Fire, tier),
        "WeaponDamageFrostPropertyLogic" => push_enchant(lo, DamageType::Frost, tier),
        "WeaponDamageShockPropertyLogic" => push_enchant(lo, DamageType::Shock, tier),
        "WeaponDamagePoisonPropertyLogic" => push_enchant(lo, DamageType::Poison, tier),
        "WeaponDamageStaminaPropertyLogic" => push_enchant(lo, DamageType::Stamina, tier),
        "WeaponDamageMagickaPropertyLogic" => push_enchant(lo, DamageType::Magicka, tier),

        // ---- primary maximum Health ---------------------------------------
        // PvP's ×3 cheat applies after primary Health enchantments. This is a
        // flat stat, not resistance or regeneration: Flappety's two t10 enchants
        // contribute 2 × 110.64 before the arena multiplier.
        "FortifyHealthPropertyLogic" => lo.max_health_bonus += magnitude,
        "FortifyStaminaPropertyLogic" => lo.max_stamina_bonus += magnitude,
        "FortifyMagickaPropertyLogic" => lo.max_magicka_bonus += magnitude,

        // ---- regeneration -------------------------------------------------
        // Flat families are points per second. Material families use the same
        // `GetRawXValue` shape as material resistances: the shipped per-family
        // magnitude times this armour/shield item's rating.
        "FortifyHealthRegenerationPropertyLogic" => lo.health_regen += magnitude,
        "FortifyHealthRegenerationMaterialPropertyLogic" => {
            lo.health_regen += material_magnitude(magnitude, item_rating)
        }
        "FortifyStaminaRegenerationPropertyLogic" => lo.stamina_regen += magnitude,
        "FortifyStaminaRegenerationMaterialPropertyLogic" => {
            lo.stamina_regen += material_magnitude(material_regen_xvalue(tier), item_rating)
        }
        "FortifyMagickaRegenerationPropertyLogic" => lo.magicka_regen += magnitude,
        "FortifyMagickaRegenerationMaterialPropertyLogic" => {
            lo.magicka_regen += material_magnitude(material_regen_xvalue(tier), item_rating)
        }

        // Savior's Hide: "+{0} Health regeneration per second while Health is
        // critical" (tracker #231). `MultiplyRegenerationBonusInstance.GetRegenerationBonus`
        // (libil2cpp `0x1D50B34`) returns `GetXValue()` into the same additive list as
        // Regenerate Health when `CanApplyMultiplier` (`0x1D50BD0`, condition 1 =
        // OnCriticalStat) sees `Actor.get_IsAtCriticalHealth`. The asset ships
        // `_xValueByTier = [5.0]` (`property_logic_static.json`); the generated tier
        // table has no magnitude for this single-tier artifact family, so the shipped
        // value is used here.
        "MultiplyHealthRegenOnCriticalPropertyLogic" => {
            lo.health_regen_on_critical += CRITICAL_HEALTH_REGEN_PER_S
        }

        // Lord's Mail: "+{0} Health per second during combat" (tracker #363).
        // `AbsoluteHealingBonusInstance.Register` (libil2cpp `0x1E831D8`) adds
        // `GetHealthGainedPerSecond` to the wearer's `RegenerationAdditiveSources`
        // (`ActorBonusHandler+0x168`) — the same additive list Regenerate Health
        // feeds. `GetHealthGainedPerSecond` (`0x1E83334`) returns `GetXValue()` when
        // the asked stat is `_healingStat` (0 = Health), else 0. The generated tier
        // row is 0.0, so the shipped asset value is used.
        "AbsoluteHealthHealingPropertyLogic" => lo.health_regen += ADDITIONAL_REGENERATION_PER_S,

        // Lord's Mail: "Target loses {0} Health per second" (tracker #363). Ticked by
        // `resolve::apply_continuous_area_damage`; see `continuous_health_reduction`.
        "ContinuousHealthReductionPropertyLogic" => {
            lo.continuous_health_reduction += CONTINUOUS_HEALTH_REDUCTION_PER_S
        }

        // Fork of Horripilation: "Prevents the wielder's Magicka regeneration."
        // `BlockRegenerationBonusInstance.ShouldBlockRegeneration` (`0x1D4AB04`) is
        // `_blockStats == stat`, and the asset's `_blockStats` is 2 (Magicka).
        "BlockMagickaRegenerationPropertyLogic" => lo.blocks_magicka_regen = true,

        // ---- Ravage: a cut to the target's MAXIMUM pool ---------------------
        // "Reduces target's maximum Stamina by {0}." Per landed swing, and it does
        // not cross a round. The magnitude is read on the WEAPON'S OWN WEIGHT CURVE
        // (31.66 light / 42.0 versatile / 52.66 heavy at tier 10) — reading the base
        // table for a mace would under-report by a third.
        //
        // This is one of the game's decisive enchants and was previously unwired:
        // 30 characters in the capture corpus carry Ravage Stamina and 24 Ravage
        // Magicka. Enough of it takes Reckless Fury (425 stamina) out of reach and
        // voids Maximum Power, which needs a FULL magicka pool.
        // The WEAPON families ride a landed swing and ravage the victim.
        "WeaponRavageStaminaPropertyLogic" => push_ravage(lo, DamageType::Stamina, &uuid, tier),
        "WeaponRavageMagickaPropertyLogic" => push_ravage(lo, DamageType::Magicka, &uuid, tier),
        "WeaponRavageHealthPropertyLogic" => push_ravage(lo, DamageType::Health, &uuid, tier),

        // The SHIELD families fire on the opposite event — "on a blocked attack or
        // Shield Bash" — so they ravage whoever swung INTO the guard. Same magnitude
        // shape, opposite direction; kept in their own list so the resolver cannot
        // apply one as if it were the other.
        "ShieldRavageStaminaPropertyLogic" => {
            push_shield_ravage(lo, DamageType::Stamina, magnitude)
        }
        "ShieldRavageMagickaPropertyLogic" => {
            push_shield_ravage(lo, DamageType::Magicka, magnitude)
        }
        "ShieldRavageHealthPropertyLogic" => push_shield_ravage(lo, DamageType::Health, magnitude),

        // ---- Absorb (combat-spec 09 §2.3) ------------------------------------
        // `AbsorbBonusInstance$$DamageGiven@0x1e836b0`: on every landed hit by the
        // wearer (any source, target != self, an equipped weapon) restore
        // `min(health damage dealt, X)` of `_targetStat`. X is read per weapon class
        // (`GetAbsorbAmount@0x1e83960`), so all three columns are stored. The
        // Bloodthirst variant ("Absorb Health Or Self Repair") is the same class with
        // `_durabilityGainedIfAbsorbOnFull` set; durability does not exist in the
        // arena, so only its absorb half applies.
        "AbsorbHealthPropertyLogic" | "AbsorbHealthGainDurabilityPropertyLogic" => {
            push_absorb(lo, DamageType::Health, &uuid, tier, xvalue_multiplier)
        }
        "AbsorbStaminaPropertyLogic" => {
            push_absorb(lo, DamageType::Stamina, &uuid, tier, xvalue_multiplier)
        }
        "AbsorbMagickaPropertyLogic" => {
            push_absorb(lo, DamageType::Magicka, &uuid, tier, xvalue_multiplier)
        }

        // ---- situational physical adders (combat-spec 09 §2.1) ----------------
        // Both register in `_situationalAdditiveDamage` and add X to the component
        // of the weapon's own `_damageType` on a weapon-based source; see
        // `damage::RetailDamageModel::physical_base_components`.
        "FortifyComboDamagePropertyLogic" => lo.fortify_combo_damage += magnitude,
        "ExtraDamageOnBlockingEnemyPropertyLogic" => lo.fortify_blocked_damage += magnitude,

        // ---- heal fold (combat-spec 11 §3.1) ----------------------------------
        "FortifyHealingPropertyLogic" => lo.fortify_healing += magnitude,
        "ShieldFireDamagePropertyLogic" => {
            lo.shield_enchant_damage.push((DamageType::Fire, magnitude))
        }
        "ShieldFrostDamagePropertyLogic" => lo
            .shield_enchant_damage
            .push((DamageType::Frost, magnitude)),
        "ShieldShockDamagePropertyLogic" => lo
            .shield_enchant_damage
            .push((DamageType::Shock, magnitude)),
        "ShieldPoisonDamagePropertyLogic" => lo
            .shield_enchant_damage
            .push((DamageType::Poison, magnitude)),
        "ShieldStaminaDamagePropertyLogic" => lo
            .shield_enchant_damage
            .push((DamageType::Stamina, magnitude)),
        "ShieldMagickaDamagePropertyLogic" => lo
            .shield_enchant_damage
            .push((DamageType::Magicka, magnitude)),

        // ---- elemental retaliation (Revenge) -------------------------------
        // These families cap at the post-mitigation same-element damage suffered
        // and then resolve through generic Revenge damage. SpellRevenge is live on
        // Warlock's Ring; BlockSpellRevenge has no shipped carrier, but the asset
        // values are non-zero and the trigger is modelled.
        "RevengeFirePropertyLogic" => lo.revenge.push((DamageType::Fire, magnitude)),
        "RevengeFrostPropertyLogic" => lo.revenge.push((DamageType::Frost, magnitude)),
        "RevengeShockPropertyLogic" => lo.revenge.push((DamageType::Shock, magnitude)),
        "RevengePoisonPropertyLogic" => lo.revenge.push((DamageType::Poison, magnitude)),
        "SpellRevengeFirePropertyLogic" => lo.spell_revenge.push((DamageType::Fire, magnitude)),
        "SpellRevengeFrostPropertyLogic" => lo.spell_revenge.push((DamageType::Frost, magnitude)),
        "SpellRevengeShockPropertyLogic" => lo.spell_revenge.push((DamageType::Shock, magnitude)),
        "SpellRevengePoisonPropertyLogic" => lo.spell_revenge.push((DamageType::Poison, magnitude)),
        "BlockSpellRevengeFirePropertyLogic" => {
            lo.block_spell_revenge.push((DamageType::Fire, magnitude))
        }
        "BlockSpellRevengeFrostPropertyLogic" => {
            lo.block_spell_revenge.push((DamageType::Frost, magnitude))
        }
        "BlockSpellRevengeShockPropertyLogic" => {
            lo.block_spell_revenge.push((DamageType::Shock, magnitude))
        }
        "BlockSpellRevengePoisonPropertyLogic" => {
            lo.block_spell_revenge.push((DamageType::Poison, magnitude))
        }

        // ---- resistance ratings (Phase 3.4) --------------------------------
        "ResistFirePropertyLogic" => push_resist(lo, DamageType::Fire, magnitude),
        "ResistFireMaterialPropertyLogic" => push_resist(
            lo,
            DamageType::Fire,
            material_magnitude(magnitude, item_rating),
        ),
        "ResistFrostPropertyLogic" => push_resist(lo, DamageType::Frost, magnitude),
        "ResistFrostMaterialPropertyLogic" => push_resist(
            lo,
            DamageType::Frost,
            material_magnitude(magnitude, item_rating),
        ),
        "ResistShockPropertyLogic" => push_resist(lo, DamageType::Shock, magnitude),
        "ResistShockMaterialPropertyLogic" => push_resist(
            lo,
            DamageType::Shock,
            material_magnitude(magnitude, item_rating),
        ),
        "ResistPoisonPropertyLogic" => push_resist(lo, DamageType::Poison, magnitude),
        "ResistPoisonMaterialPropertyLogic" => push_resist(
            lo,
            DamageType::Poison,
            material_magnitude(magnitude, item_rating),
        ),
        "ResistSlashingPropertyLogic" => push_resist(lo, DamageType::Slashing, magnitude),
        "ResistSlashingMaterialPropertyLogic" => push_resist(
            lo,
            DamageType::Slashing,
            material_magnitude(magnitude, item_rating),
        ),
        "ResistCleavingPropertyLogic" => push_resist(lo, DamageType::Cleaving, magnitude),
        "ResistCleavingMaterialPropertyLogic" => push_resist(
            lo,
            DamageType::Cleaving,
            material_magnitude(magnitude, item_rating),
        ),
        "ResistBashingPropertyLogic" => push_resist(lo, DamageType::Bashing, magnitude),
        "ResistBashingMaterialPropertyLogic" => push_resist(
            lo,
            DamageType::Bashing,
            material_magnitude(magnitude, item_rating),
        ),

        // ---- block rating -------------------------------------------------
        // A typed "+Block Rating vs X" is a MATERIAL property (`_propertyType` 2 in
        // `property_logic_static.json`, xValue 2.0 physical / 2.667 elemental), so
        // `GetRawXValue@0x24d0ae4` multiplies it by the item's rating, exactly as the
        // `Resist*Material` arms above do: a T10 (or untempered 360) Stasis gives
        // 2.667 × 360 = 960 vs Frost, not 2.667 (tracker #562).
        //
        // Retail proof (T1 corpus): a matching material shield takes the blocked
        // element to the 5 % floor even on a LOW block — Stalhrim T10 vs 81.32 frost
        // blocked to 4.07 = 5 % on both low and optimal blocks (s615), Dwarven Light
        // and Stasis to 4.78 = 5 % of 95.68 — while a shield without the matching
        // bonus shows the textbook cut (Dragonscale 95.68 → 27.0 = 0.082 × 837.5).
        // A raw +2.667 cannot reach the floor on a low block (it leaves ~51 of 81).
        //
        // It is a flat ADDITIVE to `R`, applied after the optimal boost, and only for
        // its own damage type ([`Fighter::block_rating_against`]).
        "BlockReductionFirePropertyLogic" => lo
            .block_rating_bonuses
            .push((DamageType::Fire, material_magnitude(magnitude, item_rating))),
        "BlockReductionFrostPropertyLogic" => lo.block_rating_bonuses.push((
            DamageType::Frost,
            material_magnitude(magnitude, item_rating),
        )),
        "BlockReductionShockPropertyLogic" => lo.block_rating_bonuses.push((
            DamageType::Shock,
            material_magnitude(magnitude, item_rating),
        )),
        "BlockReductionPoisonPropertyLogic" => lo.block_rating_bonuses.push((
            DamageType::Poison,
            material_magnitude(magnitude, item_rating),
        )),
        "BlockReductionSlashingPropertyLogic" => lo.block_rating_bonuses.push((
            DamageType::Slashing,
            material_magnitude(magnitude, item_rating),
        )),
        "BlockReductionCleavingPropertyLogic" => lo.block_rating_bonuses.push((
            DamageType::Cleaving,
            material_magnitude(magnitude, item_rating),
        )),
        "BlockReductionBashingPropertyLogic" => lo.block_rating_bonuses.push((
            DamageType::Bashing,
            material_magnitude(magnitude, item_rating),
        )),
        // Templar is `_propertyType` 4: flat, never scaled by the item.
        "BlockReductionTemplarPropertyLogic" => lo.block_rating_bonus += magnitude,

        // Powerful Block is NOT block rating. Its shipped tooltip is "Target stunned
        // by a blocked attack takes {0} extra damage while stunned", and in the client
        // the ONLY thing that constructs a `CombatStatusStaggeredWeaknessEffect` is
        // `PowerfulBlockBonusInstance.CausedStagger`. Adding it to block rating made
        // every point of it reduce incoming damage instead of punishing the attacker.
        "PowerfulBlockPropertyLogic" => lo.powerful_block += magnitude,

        // Spellbreaker (tracker #550). `ShieldSpellCastBonusInstance` casts its
        // `_abilityToCast` — `SpellbreakerRank1` — when the Blocking status is
        // added and force-ends it when Blocking is removed (`CastSpell@0x1d52e88` /
        // `EndSpell@0x1d52eb4`, both gated on `StatusEffectType == 1`). This arm
        // records the ward's numbers; `resolve::sync_spellbreaker_ward` runs it.
        "ShieldWardSpellCastPropertyLogic" => {
            lo.spellbreaker_ward = gamedata::ability_rank_clamped(SPELLBREAKER_ABILITY, 1)
                .and_then(|r| Some((r.ward_health()?, r.ward_armor()?)));
        }

        // ---- piercing ------------------------------------------------------
        "ResistancePiercingElementalPropertyLogic" => lo.elem_resist_piercing_rating += magnitude,
        "ConvertDamageFirePropertyLogic" => lo.convert_damage.push((DamageType::Fire, magnitude)),
        "ConvertDamageFrostPropertyLogic" => lo.convert_damage.push((DamageType::Frost, magnitude)),
        "ConvertDamageShockPropertyLogic" => lo.convert_damage.push((DamageType::Shock, magnitude)),
        "ConvertDamagePoisonPropertyLogic" => {
            lo.convert_damage.push((DamageType::Poison, magnitude))
        }
        // `HasteBonusInstance$$GetRawXValue@0x1d4fff4` is `1 - tier value` (0.70 at
        // tier 10 -> 30%), and `GetXValue@0x24d0a84` multiplies THAT by the item's
        // xValue multiplier, so Fortify Primary Enchant makes it 0.30 x 1.15 = 0.345.
        // Scaling the tier value first and subtracting afterwards inverted the bonus:
        // 1 - 0.70 x 1.15 = 0.195, a weapon slower than with no Fortify Primary at all
        // (report #612). Each source then subtracts from the speed multiplier
        // (`Actor$$WeaponSpeedMultiplierMethod@0x1c5c560`), so Warlock's Ring adds.
        "HastePropertyLogic" => {
            let raw = gamedata::enchant_magnitude(&uuid, tier).unwrap_or(1.0);
            lo.haste += (1.0 - raw).max(0.0) * xvalue_multiplier.max(0.0);
        }
        "CoolDownPenaltyPropertyLogic" => lo.cooldown_penalty_secs += magnitude,
        "ShortenStaggerPropertyLogic" => lo.shorten_stagger += magnitude,
        "ResistSpellsPropertyLogic" => push_resist(lo, DamageType::None, magnitude),

        // ---- Opportunist (PDOC / EDOC) ---------------------------------------
        // "Increases physical damage by {0} against targets suffering a condition."
        // No percent sign, so a FLAT add — the same shape as Fortify.
        "OpportunistPhysicalPropertyLogic" => lo.opportunist_physical += magnitude,
        "OpportunistElementalPropertyLogic" => lo.opportunist_elemental += magnitude,

        // ---- critical-health families (report #530) ---------------------------
        // Both were missing: every Adrenaline and Mercy piece fell through `_ => {}`
        // and did nothing. Gated on the wearer's `IsAtCriticalHealth` where they are
        // read (`damage::apply_adrenaline`, `Fighter::mercy_against`).
        "AdrenalinePhysicalPropertyLogic" => lo.adrenaline_physical += magnitude,
        "AdrenalineElementalPropertyLogic" => lo.adrenaline_elemental += magnitude,
        "MercyPhysicalPropertyLogic" => lo.mercy_physical += magnitude,
        "MercyElementalPropertyLogic" => lo.mercy_elemental += magnitude,
        "ArmorPiercingPhysicalPropertyLogic" => lo.armor_piercing_rating += magnitude,

        // ---- status-threshold fortifies (Phase 3.8) ------------------------
        "FortifyPoisonedPropertyLogic" => {
            push_status_fortify(lo, StatusEffectType::Poisoned, magnitude)
        }
        "FortifyBurningPropertyLogic" => {
            push_status_fortify(lo, StatusEffectType::Burning, magnitude)
        }
        "FortifyFrozenPropertyLogic" => {
            push_status_fortify(lo, StatusEffectType::Frozen, magnitude)
        }
        "FortifyEnervatedPropertyLogic" => {
            push_status_fortify(lo, StatusEffectType::Enervated, magnitude)
        }

        // ---- status duration ------------------------------------------------
        // The shared curve is a magnitude, not a percentage; express it as a
        // fraction of the family's own tier-10 ceiling so the multiplier stays in
        // a sane band. [Class 3: shape authored, family + curve real]
        "ShortenElementalStatusPropertyLogic" => lo.status_shorten += magnitude,
        "ExtendElementalStatusesPropertyLogic" => {
            lo.status_extend += magnitude;
        }

        // ---- offensive element amplification --------------------------------
        // `Fortify <Element> Damage` raises the attacker's own element track.
        //
        // A FLAT add, in damage units — the shipped text is "Increases frost damage
        // by {0}." with no percent sign, where `Haste` next to it reads "{0}%". It
        // used to store `curve_fraction` and be consumed as `(1.0 + f) x`, which was
        // wrong twice over: wrong shape, and it under-paid every sub-tier-10 enchant.
        // (At tier 10 the two happen to coincide exactly, because the weapon-enchant
        // base and the fortify magnitude share the same curve — which is why this
        // survived so long.)
        "FortifyFirePropertyLogic" => push_fortify(lo, DamageType::Fire, magnitude),
        "FortifyFrostPropertyLogic" => push_fortify(lo, DamageType::Frost, magnitude),
        "FortifyShockPropertyLogic" => push_fortify(lo, DamageType::Shock, magnitude),
        "FortifyPoisonPropertyLogic" => push_fortify(lo, DamageType::Poison, magnitude),

        // ---- continuous gear damage: Ebony Mail, Rimelink ---------------------
        // Damage the wearer's opponent takes every tick, swing or no swing. The
        // generated tier table carries 0.0 for these (tier 0 is their only tier), so
        // `magnitude` is useless here; the rate comes from the logic asset itself.
        // `ContinuousTemplarDamagePropertyLogic` is left out on purpose: its filter is
        // an undead enemy group with no actor types, so it can never match a player.
        "ContinuousPoisonDamagePropertyLogic" | "ContinuousFrostDamagePropertyLogic" => {
            if let Some(entry) = continuous_damage_rate(family.logic) {
                lo.continuous_damage.push(entry);
            }
        }

        _ => {}
    }
}

/// The logics whose static data ships `_isPrimary: 1`
/// (`reference/game-defs/property_logic_static.json` in blades-capture): Fortify
/// Primary Enchant raises exactly these, on its own item. SpellRevenge and
/// BlockSpellRevenge ship `_isPrimary: 0` and are not in the list (report #608).
fn enchant_logic_is_primary(logic: &str) -> bool {
    matches!(
        logic,
        "WeaponDamageFirePropertyLogic"
            | "WeaponDamageFrostPropertyLogic"
            | "WeaponDamageShockPropertyLogic"
            | "WeaponDamagePoisonPropertyLogic"
            | "WeaponDamageStaminaPropertyLogic"
            | "WeaponDamageMagickaPropertyLogic"
            | "RevengeFirePropertyLogic"
            | "RevengeFrostPropertyLogic"
            | "RevengeShockPropertyLogic"
            | "RevengePoisonPropertyLogic"
            | "ResistFirePropertyLogic"
            | "ResistFrostPropertyLogic"
            | "ResistShockPropertyLogic"
            | "ResistPoisonPropertyLogic"
            | "FortifyFirePropertyLogic"
            | "FortifyFrostPropertyLogic"
            | "FortifyShockPropertyLogic"
            | "FortifyPoisonPropertyLogic"
            | "FortifyHealthPropertyLogic"
            | "FortifyStaminaPropertyLogic"
            | "FortifyMagickaPropertyLogic"
            | "FortifyHealthRegenerationPropertyLogic"
            | "FortifyStaminaRegenerationPropertyLogic"
            | "FortifyMagickaRegenerationPropertyLogic"
            | "AbsorbHealthPropertyLogic"
            | "AbsorbStaminaPropertyLogic"
            | "AbsorbMagickaPropertyLogic"
            | "ShieldFireDamagePropertyLogic"
            | "ShieldFrostDamagePropertyLogic"
            | "ShieldShockDamagePropertyLogic"
            | "ShieldPoisonDamagePropertyLogic"
            | "ShieldStaminaDamagePropertyLogic"
            | "ShieldMagickaDamagePropertyLogic"
            | "HastePropertyLogic"
            | "PowerfulBlockPropertyLogic"
            | "FortifyComboDamagePropertyLogic"
            | "ExtraDamageOnBlockingEnemyPropertyLogic"
    )
}

/// A material property (`_propertyType` 2): the client scales it by the item's
/// rating and never by Synergy or the primary multiplier. Most carry "Material" in
/// the logic name; the typed block bonuses do not (tracker #562), and Templar is
/// `_propertyType` 4, so it is not one of them.
fn enchant_logic_is_material(logic: &str) -> bool {
    logic.contains("MaterialPropertyLogic")
        || (logic.starts_with("BlockReduction") && logic != "BlockReductionTemplarPropertyLogic")
}

fn item_property_xvalue_multiplier(
    logic: &str,
    primary_mult: f32,
    synergy: f32,
    matching_property_count: usize,
) -> f32 {
    if enchant_logic_is_material(logic) || logic == "FortifyPrimaryEnchantPropertyLogic" {
        return 1.0;
    }
    let mut mult = if enchant_logic_is_primary(logic) {
        primary_mult
    } else {
        1.0
    };
    if synergy > 0.0 && matching_property_count > 1 {
        mult += synergy;
    }
    mult
}

/// Apply an item TEMPLATE's `mandatory_properties` (where every artifact effect
/// lives) through [`apply_enchant`].
/// `MultiplyHealthRegenOnCriticalPropertyLogic._xValueByTier[0]` — Savior's Hide's
/// per-second Health regeneration at critical health, from
/// `reference/game-defs/property_logic_static.json` in blades-capture. A type-4
/// (ArtifactPower) property, so `GetRawXValue` does not scale it by the item.
const CRITICAL_HEALTH_REGEN_PER_S: f32 = 5.0;

/// `AbsoluteHealthHealingPropertyLogic._xValueByTier[0]` — Lord's Mail's "Additional
/// Regeneration", Health per second (`_healingStat = 0`). From
/// `reference/game-defs/property_logic_static.json` in blades-capture. A type-4
/// (ArtifactPower) property, so `GetRawXValue` does not scale it by the item.
pub(crate) const ADDITIONAL_REGENERATION_PER_S: f32 = 6.9;

/// `ContinuousHealthReductionPropertyLogic._xValueByTier[0]` — Lord's Mail's
/// "Continuous Untyped Damage", Health per second taken from the wearer's target
/// (`_reductionStats = 0`). Same source and same type-4 flat value as above.
pub(crate) const CONTINUOUS_HEALTH_REDUCTION_PER_S: f32 = 6.9;

pub(crate) fn apply_template_properties(lo: &mut Loadout, template: &str) {
    apply_template_properties_with_rating(lo, template, None);
}

pub(crate) fn apply_template_properties_with_rating(
    lo: &mut Loadout,
    template: &str,
    item_rating: Option<f32>,
) {
    apply_template_properties_with_context(lo, template, item_rating, &HashMap::new(), 1.0);
}

fn apply_template_properties_with_context(
    lo: &mut Loadout,
    template: &str,
    item_rating: Option<f32>,
    property_counts: &HashMap<Uuid, usize>,
    primary_mult: f32,
) {
    for (property_uuid, tier) in gamedata::mandatory_properties(template)
        .iter()
        .chain(super::artifact_properties::mandatory_properties(template))
    {
        // The generated table stores the uuid as a string; `apply_enchant` keys on
        // `Uuid`. A malformed one is skipped rather than panicking — a bad row in a
        // 37k-line generated file must not take the arena down.
        if let Ok(id) = uuid::Uuid::parse_str(property_uuid) {
            lo.property_ids.push(id);
            let family = gamedata::enchant_family(property_uuid);
            let xvalue_multiplier = family
                .map(|f| {
                    item_property_xvalue_multiplier(
                        f.logic,
                        primary_mult,
                        lo.perks.enchantment_synergy,
                        property_counts.get(&id).copied().unwrap_or(0),
                    )
                })
                .unwrap_or(1.0);
            let before = lo.enchants.len();
            apply_enchant_with_rating_and_multiplier(
                lo,
                &id,
                *tier,
                item_rating,
                xvalue_multiplier,
            );
            // A built-in weapon damage track (Stormkiss's frost) is read at hit time
            // from the weapon-class table; carry this item's Fortify Primary with it,
            // aligned like the instance tracks in `from_character`.
            lo.enchant_primary_multipliers.resize(before, 1.0);
            for _ in before..lo.enchants.len() {
                lo.enchant_primary_multipliers.push(primary_mult);
            }
        }
    }
}

/// The damage type and shipped PER-SECOND rate of a `ContinuousDamagePropertyLogic`
/// asset, or `None` for any other logic.
///
/// Source: `ItemPropertyList` → the asset's `ContinuousDamageStaticData`, dumped to
/// `reference/game-defs/property_logic_static.json` in blades-capture:
///
/// | asset                                | `_damageTypes` | `_xValueByTier` |
/// |--------------------------------------|----------------|-----------------|
/// | `ContinuousPoisonDamagePropertyLogic` | `[7]` Poison   | `[9.4]`         |
/// | `ContinuousFrostDamagePropertyLogic`  | `[5]` Frost    | `[7.93]`        |
///
/// Both have `_damageSource = 7` (AreaEffect), `_propertyType = 4` and
/// `_damageEnemyGroup._actorTypes = [0 Enemy, 1 Player]`. The item text reads the same
/// value: `Artifact.Effect.ContinuousPoisonDamage` = "Does {0} poison damage per
/// second." `GetRawXValue` scales the tier value by the item only for
/// `_propertyType == 2` (libil2cpp `0x24D0AE4`), so a type-4 property is the flat
/// 9.4 at every item level.
pub(crate) fn continuous_damage_rate(logic: &str) -> Option<(DamageType, f32)> {
    match logic {
        "ContinuousPoisonDamagePropertyLogic" => Some((DamageType::Poison, 9.4)),
        "ContinuousFrostDamagePropertyLogic" => Some((DamageType::Frost, 7.93)),
        _ => None,
    }
}

/// This tier's position on its family's own curve, 0..1 (tier value ÷ the family's
/// maximum tier value). Used where a family's magnitude must become a *fraction*.
fn curve_fraction(family: &'static gamedata::EnchantFamily, tier: u8) -> f32 {
    let max = family
        .tiers()
        .iter()
        .map(|t| t.value)
        .fold(0.0_f32, f32::max);
    if max <= 0.0 {
        return 0.0;
    }
    (family.value(tier).unwrap_or(0.0) / max).clamp(0.0, 1.0)
}

/// Record one Ravage family on the loadout, at the magnitude for this weapon's weight.
fn push_ravage(lo: &mut Loadout, ty: DamageType, uuid: &str, tier: u8) {
    let Some(weight) = lo.weapon.weight else {
        return;
    };
    let Some(magnitude) = gamedata::enchant_magnitude_for_weight(uuid, tier, weight) else {
        return;
    };
    if magnitude > 0.0 {
        lo.ravage.push((ty, magnitude));
    }
}

/// Store one Absorb enchantment with all three weapon-class columns of its shipped
/// table, each scaled by the item's X-value multiplier (Fortify Primary Effect).
fn push_absorb(lo: &mut Loadout, stat: DamageType, uuid: &str, tier: u8, xmult: f32) {
    let col =
        |w| gamedata::enchant_magnitude_for_weight(uuid, tier, w).unwrap_or(0.0) * xmult.max(0.0);
    let by_weight = [
        col(tables::Weight::Light),
        col(tables::Weight::Versatile),
        col(tables::Weight::Heavy),
    ];
    if by_weight.iter().any(|v| *v > 0.0) {
        lo.absorb
            .push(super::state::AbsorbEnchant { stat, by_weight });
    }
}

/// A shield family carries one curve (no weapon weight), so the shared `magnitude`
/// the dispatch already resolved is the right value.
fn push_shield_ravage(lo: &mut Loadout, ty: DamageType, magnitude: f32) {
    if magnitude > 0.0 {
        lo.shield_ravage.push((ty, magnitude));
    }
}

fn push_enchant(lo: &mut Loadout, ty: DamageType, tier: u8) {
    lo.enchants.push((ty, tier));
}

/// `_xValueByTier[tier]` of the two regeneration MATERIAL families
/// (`FortifyStamina/MagickaRegenerationMaterialPropertyLogic`), report #709.
///
/// Both ship 81 entries (`property_logic_static.json`): 0.035 for tiers 0-30,
/// 0.053 for 31-40, 0.07 for 41-70 and 0.106 for 71-80, and
/// `StandardItemPropertyStaticData.GetXValueForTier@0x1d534bc` indexes that array by
/// the property's own tier. The generated `ENCHANT_MAGNITUDES` row keeps only
/// entries 0..=10, so every template tier read 0.035. The tier is how the data
/// tells a regeneration-only piece (Elven, Hide: tiers 41-70; their shields 71-80)
/// from one that also carries a resistance (Dark Seducer, Glass, Chitin: 0-30;
/// their shields 31-40).
fn material_regen_xvalue(tier: u8) -> f32 {
    match tier {
        0..=30 => 0.035,
        31..=40 => 0.053,
        41..=70 => 0.07,
        _ => 0.106,
    }
}

fn material_magnitude(magnitude: f32, item_rating: Option<f32>) -> f32 {
    item_rating.map(|r| magnitude * r).unwrap_or(magnitude)
}

/// Bonus ranks a jewellery GRADING affix grants at `tier`.
///
/// CONTESTED. The values below are measured, and the shipped data disagrees with
/// them by a factor of 2.5. Read this before touching either.
///
/// ## The premise this comment used to rest on was false
///
/// It said: "the shipped data carries NO magnitude for these —
/// `AbilityBonusRanksStaticData` has exactly one field, `_abilityUid` — so the
/// number is not extractable". The first half is true and the conclusion does not
/// follow. `AbilityBonusRanksStaticData` extends **`StandardItemPropertyStaticData`**,
/// which declares
///
/// ```text
/// [SerializeField] [ExcelVariable] private float[] _xValueByTier;  // 0x30
/// ```
///
/// I read the subclass, saw one field, and concluded no magnitude existed. It is
/// on the base class, and `reference/game-defs/extract/x_grade_properties.py` has
/// been extracting it into `grade_properties.json` the whole time.
///
/// ## What the data says
///
/// All **49** grade properties ship the identical array `[0.0, 1.0, 2.0]`, indexed
/// by tier, and all 49 have `PropertyType == 3`. Tracker #54 traced `GetRawXValue`:
/// it returns the raw per-tier value unless `PropertyType == 2`, which is the
/// gear-tempering-multiplied branch these do not take. So the shipped grant is
///
/// ```text
/// tier 1 -> +1 rank      tier 2 -> +2 ranks
/// ```
///
/// against the `+4 / +5` below. Grade tiers only ever occur as 1 or 2, which
/// matches the array having exactly three entries.
///
/// ## One measurement disagrees, and it is not dismissable
///
/// The owner's skills menu reads "Frostbite 4+10". His equipped gear carries
/// `FrostbiteBonusRanks` (d5676014) at tier 2 on **two** items — prod, verified.
/// The shipped array gives +2 each, so +4, and a rank of 8. The client's own menu
/// says 14. The client computes that display from the same shipped data we are
/// reading, so one of the two readings of `_xValueByTier` is wrong.
///
/// ## What was genuinely wrong in the old reasoning
///
/// The headroom argument — `maximum_level - maximum_purchaseable_level == 5 x
/// slots` — bounds the CEILING, not the per-item grant. A cap of 5 is perfectly
/// consistent with +2 per tier-2 item; it says what you may reach, not what one
/// ring gives. Treating a cap as a grant is how `+5` got here, and that step was
/// unsound regardless of which number turns out to be right.
///
/// ## SOLVED (2026-09-08) — the divisor is 3, and 4/5 is now DERIVED
///
/// The blocker was `BONUS_RANKS_DIVISOR`: a `static readonly int`, so absent from
/// any il2cpp dump. It is set in the class's `.cctor` (RVA 0x1E82D94), which the
/// dump does list, and the store is plain to read:
///
/// ```text
///   1e82dcc: orr  w9, wzr, #0x3      ; w9 = 3
///   1e82dd4: ldr  x8, [x8, #0xb8]    ; static-fields base
///   1e82dd8: str  w9, [x8]           ; static_fields[0x0] = 3
/// ```
///
/// The dump gives `BONUS_RANKS_DIVISOR; // 0x0`, so that store IS the divisor.
/// **BONUS_RANKS_DIVISOR = 3.**
///
/// `g` at 0x28AAD04 is not class-init boilerplate — it is a call, and the dump
/// names that RVA: **`Mathf.FloorToInt(float)`**. It is a no-op here, because the
/// `sdiv` above it already produced an integer that is then widened with `scvtf`;
/// the source was `Mathf.FloorToInt(intA / intB)`, where the division happens in
/// integers before the cast.
///
/// So the grant is:
///
/// ```text
///   bonusRanks = (w20 - w21) / 3  +  (int) xValueByTier[tier]
/// ```
///
/// **Correcting the register reading in the previous pass**, which had both terms
/// coming from the ability. They do not — the pointer chains are two different
/// objects, and each offset is confirmed against the dump:
///
/// ```text
///   w20:  ldr x8,[x19,#0x10]   this->_item          (AbstractItemPropertyBonusInstance._item  0x10)
///         ldr x8,[x8, #0x10]   item->_template      (Item._template                          0x10)
///         ldr w20,[x8,#0x70]   template->_tier      (ItemTemplate._tier                      0x70)
///
///   w21:  str x0,[x20,#0x30]!  x20 = &_boostedAbility  (pre-index; _boostedAbility            0x30)
///         ldr x9,[x20]         the ability
///         ldr w21,[x9,#0x3c]   ability->_bonusRanksOffset (LearnableAbility._bonusRanksOffset 0x3C)
/// ```
///
/// ## Why this leaves 4 / 5 exactly where it is
///
/// The previous pass measured `w20 - w21 == 10` for every ability it checked
/// (Frostbite, Ice Spike, Ward, Paralyze, Fireball). With the divisor now known:
///
/// ```text
///   tier 1 -> FloorToInt(10 / 3) + 1 = 3 + 1 = 4
///   tier 2 -> FloorToInt(10 / 3) + 2 = 3 + 2 = 5
/// ```
///
/// which is the owner's own skills menu — "Frostbite 4+10" on two tier-2 rings,
/// i.e. +5 each. So the shipped numbers were right, and are now derived from the
/// game's own arithmetic instead of asserted. **No behaviour changes here.** That
/// also retires the decisive on-device observation this function has been waiting
/// on (equip one tier-1 grade item, read the menu): the binary answered it.
///
/// The earlier `floor(n_ranks / 3)` attempt is still wrong and must not come back
/// — its `3` was the right constant reached for the wrong reason, applied to the
/// ability's rank COUNT rather than to `itemTier - bonusRanksOffset`.
///
/// ## The one thing still open
///
/// `10` is measured on 5 of 49 abilities, not derived. `_bonusRanksOffset` is a
/// per-ability field and `_tier` a per-item one, so an item or ability where the
/// difference is not 10 would grant something other than 4/5 — and we extract
/// NEITHER field today (`grep bonusRanksOffset` over `deploy/static` and the
/// server: no hits). Generalising means extracting both, and until then this
/// function is a constant standing in for a formula whose inputs we do not carry.
/// That is a narrower and better-understood gap than "the divisor is unknown".
/// The FALLBACK grant, for a template or ability the APK tables do not name: the
/// tier-10 / offset-1 case of [`grade_bonus_ranks_for`] (report #705).
fn grade_bonus_ranks(tier: u8) -> u8 {
    // The game's formula is `(itemTier - ability.bonusRanksOffset) / DIVISOR +
    // xValueByTier[tier]`. We carry neither input, so the first term is pinned at
    // the measured 10/3; see the note above before changing that to a real lookup.
    const BONUS_RANKS_DIVISOR: u8 = 3;
    /// `itemTier - ability._bonusRanksOffset`, measured as 10 on all five abilities
    /// checked in prod. NOT derived — the two fields it comes from are unextracted.
    const MEASURED_TIER_HEADROOM: u8 = 10;

    if tier == 0 {
        // Tier 0 is "no grade property", not "a grade property worth nothing", so
        // it grants nothing at all rather than the headroom term on its own.
        return 0;
    }
    // `xValueByTier` ships [0.0, 1.0, 2.0] on all 49 properties, and the engine
    // truncates it (`fcvtzs`). Tiers above 2 do not exist in the shipped data;
    // clamping rather than extrapolating keeps an unexpected tier from inventing
    // ranks.
    let x_value = tier.min(2);
    MEASURED_TIER_HEADROOM / BONUS_RANKS_DIVISOR + x_value
}

#[cfg(test)]
mod bonus_ranks_divisor {
    use super::grade_bonus_ranks;
    use super::{ability_bonus_ranks_offset, grade_bonus_ranks_for, jewellery_template_tier};

    /// Report #705: the full formula over the shipped inputs. The tier-10 rows
    /// reproduce the old constant; lower tiers and offset-4 abilities do not.
    #[test]
    fn the_grant_uses_the_template_tier_and_the_ability_offset() {
        // Every tier-10 ring with an offset-1 ability: the owner's +5 per ring.
        assert_eq!(grade_bonus_ranks_for(2, 10, 1), 5);
        assert_eq!(grade_bonus_ranks_for(1, 10, 1), 4);
        assert_eq!(
            grade_bonus_ranks_for(2, 10, 0),
            5,
            "10/3 = 3, as for offset 1"
        );
        // Lower template tiers.
        assert_eq!(grade_bonus_ranks_for(2, 6, 1), 3, "Gold Sapphire Necklace");
        assert_eq!(grade_bonus_ranks_for(2, 7, 1), 4, "Gold Emerald Necklace");
        assert_eq!(grade_bonus_ranks_for(2, 8, 1), 4, "Ebony Diamond Necklace");
        assert_eq!(grade_bonus_ranks_for(2, 9, 1), 4, "Ebony Atronite");
        // Offset 4 (Reckless Fury, Magicka Surge, Echo Weapon) on tier 10: 6/3 = 2.
        assert_eq!(grade_bonus_ranks_for(2, 10, 4), 4);
        assert_eq!(grade_bonus_ranks_for(0, 10, 1), 0, "tier 0 is no property");
    }

    /// The generated table carries the APK values the formula reads.
    #[test]
    fn the_generated_inputs_carry_the_apk_values() {
        assert_eq!(
            jewellery_template_tier("36c43eae-867b-44e6-a45e-5065c4f86002"),
            Some(6)
        );
        assert_eq!(
            jewellery_template_tier("54a7fc91-93e7-4908-a29a-0667d0b07179"),
            Some(10)
        );
        assert_eq!(
            jewellery_template_tier("240eb001-fe3e-4899-b0cc-dd87cb8a72b6"),
            Some(10)
        );
        // Enchantment Synergy (1), Echo Weapon (4); control: an unknown template.
        assert_eq!(
            ability_bonus_ranks_offset("780b82d1-a371-4454-baea-e18389f315e5"),
            Some(1)
        );
        assert_eq!(
            jewellery_template_tier("00000000-0000-0000-0000-000000000000"),
            None
        );
        // Every grade property's ability has an offset, so none falls back.
        for g in super::gamedata::GRADE_PROPERTIES.iter() {
            assert!(
                ability_bonus_ranks_offset(g.ability_uuid).is_some(),
                "{} boosts {} which has no bonus_ranks_offset",
                g.editor_name,
                g.ability_uuid
            );
        }
    }

    /// The whole point of the change: the numbers are unchanged, but they now come
    /// out of the game's arithmetic rather than a `match`.
    #[test]
    fn the_derived_formula_reproduces_the_shipped_grants() {
        assert_eq!(grade_bonus_ranks(0), 0, "tier 0 is no property at all");
        assert_eq!(grade_bonus_ranks(1), 4, "FloorToInt(10/3) + 1");
        assert_eq!(grade_bonus_ranks(2), 5, "FloorToInt(10/3) + 2");
    }

    /// The owner's observation, which is what the formula had to match: two tier-2
    /// rings on Frostbite read "4+10" in the skills menu, i.e. +5 each.
    #[test]
    fn two_tier_two_rings_give_the_plus_ten_the_menu_showed() {
        assert_eq!(grade_bonus_ranks(2) * 2, 10);
    }

    /// A tier the shipped data does not contain must not extrapolate. `xValueByTier`
    /// has exactly three entries, so tier 3 cannot mean "+3".
    #[test]
    fn an_unexpected_tier_clamps_instead_of_inventing_ranks() {
        assert_eq!(grade_bonus_ranks(3), grade_bonus_ranks(2));
        assert_eq!(grade_bonus_ranks(255), grade_bonus_ranks(2));
        // control: the clamp has not flattened the real tiers into each other.
        assert_ne!(grade_bonus_ranks(1), grade_bonus_ranks(2));
    }
}

/// Sum a jewellery item's GRADING affixes into `out`, keyed by boosted ability.
///
/// Split out from `from_character` so it is testable without constructing a whole
/// character: the collection half and the application half are where the bugs live,
/// and neither is reachable from a test of the tier rule alone.
#[cfg(test)]
fn collect_grade_bonus(
    grading: &[blades_lib::user_data::ItemSingleProperty],
    out: &mut std::collections::HashMap<String, u16>,
) {
    collect_grade_bonus_for_item("", grading, out);
}

/// [`collect_grade_bonus`] for a real item: the grant depends on the item
/// TEMPLATE's `_tier` as well as the affix tier (report #705), so a tier-6 Gold
/// Sapphire Necklace grants fewer ranks than a tier-10 Ebony Faerite one.
fn collect_grade_bonus_for_item(
    template: &str,
    grading: &[blades_lib::user_data::ItemSingleProperty],
    out: &mut std::collections::HashMap<String, u16>,
) {
    let item_tier = jewellery_template_tier(template);
    for prop in grading {
        let guid = prop.id.as_hyphenated().to_string();
        let Some(g) = gamedata::grade_property(&guid) else {
            continue;
        };
        let tier = prop.tier.min(u8::MAX as u64) as u8;
        let ranks = match (item_tier, ability_bonus_ranks_offset(g.ability_uuid)) {
            (Some(item_tier), Some(offset)) => grade_bonus_ranks_for(tier, item_tier, offset),
            // A template or ability the APK tables do not name keeps the measured
            // tier-10 grant rather than silently granting nothing.
            _ => grade_bonus_ranks(tier),
        };
        *out.entry(g.ability_uuid.to_string()).or_insert(0) += u16::from(ranks);
    }
}

/// The two shipped inputs of the bonus-rank formula, generated by
/// `script/extract_grade_bonus_inputs.py` from the APK tables.
struct GradeBonusInputs {
    jewellery_template_tier: HashMap<String, i32>,
    ability_bonus_ranks_offset: HashMap<String, i32>,
}

fn grade_bonus_inputs() -> &'static GradeBonusInputs {
    static INPUTS: std::sync::OnceLock<GradeBonusInputs> = std::sync::OnceLock::new();
    INPUTS.get_or_init(|| {
        let raw: Value = serde_json::from_str(include_str!("grade_bonus_inputs.json"))
            .unwrap_or_else(|e| panic!("grade_bonus_inputs.json failed to parse: {e}"));
        let table = |key: &str| -> HashMap<String, i32> {
            raw[key]
                .as_object()
                .unwrap_or_else(|| panic!("grade_bonus_inputs.json has no {key}"))
                .iter()
                .filter_map(|(k, v)| Some((k.clone(), i32::try_from(v.as_i64()?).ok()?)))
                .collect()
        };
        GradeBonusInputs {
            jewellery_template_tier: table("jewelleryTemplateTier"),
            ability_bonus_ranks_offset: table("abilityBonusRanksOffset"),
        }
    })
}

/// `ItemTemplate._tier` of a ring or necklace template; `None` for anything else.
fn jewellery_template_tier(template: &str) -> Option<i32> {
    grade_bonus_inputs()
        .jewellery_template_tier
        .get(template)
        .copied()
}

/// `LearnableAbility._bonusRanksOffset` of an ability.
fn ability_bonus_ranks_offset(ability_uuid: &str) -> Option<i32> {
    grade_bonus_inputs()
        .ability_bonus_ranks_offset
        .get(ability_uuid)
        .copied()
}

/// The client's grant, `AbilityBonusRanksBonusInstance$$InitializeData@0x1E827CC`:
///
/// ```text
///   FloorToInt((item._template._tier - ability._bonusRanksOffset) / 3)
///     + (int) xValueByTier[tier]
/// ```
///
/// The division is integer (`sdiv`, truncating toward zero) before `FloorToInt`.
/// [`grade_bonus_ranks`] pinned the first term at 10 / 3 = 3, which is right only
/// for a tier-10 item and an offset of 1 (or 0): every tier-10 ring, and the
/// Ebony Faerite Necklace. A tier-6 Gold Sapphire Necklace grants 1 + x, a tier-7/8
/// necklace 2 + x, and the three offset-4 abilities (Reckless Fury, Magicka Surge,
/// Echo Weapon) get 2 + x even on tier-10 jewellery.
fn grade_bonus_ranks_for(tier: u8, item_tier: i32, offset: i32) -> u8 {
    if tier == 0 {
        return 0;
    }
    const BONUS_RANKS_DIVISOR: i32 = 3;
    let x_value = i32::from(tier.min(2));
    ((item_tier - offset) / BONUS_RANKS_DIVISOR + x_value).clamp(0, i32::from(u8::MAX)) as u8
}

/// Raise each equipped ability by its accumulated jewellery bonus, clamped to the
/// ability's shipped `maximum_level`.
fn apply_grade_bonuses(
    abilities: &mut [EquippedAbility],
    bonus: &std::collections::HashMap<String, u16>,
) {
    for a in abilities.iter_mut() {
        let Some(extra) = bonus.get(&a.instance_uuid) else {
            continue;
        };
        let cap = gamedata::ability(&a.instance_uuid)
            .map(|ab| ab.maximum_level)
            .unwrap_or_else(|| u16::from(a.level));
        let raised = (u16::from(a.level) + *extra).min(cap);
        if raised != u16::from(a.level) {
            // info!, not debug!: production runs RUST_LOG=info, and at debug this —
            // the only evidence that gear ranks were applied at all — is invisible.
            // Volume is trivial: at most one line per equipped ability per match, and
            // every sibling combat diagnostic (STUNNED / FROZEN / REVENGE / damage)
            // is already info!.
            log::info!(
                "loadout: ability {} rank {} -> {raised} (+{extra} from jewellery, cap {cap})",
                a.instance_uuid,
                a.level,
            );
        }
        a.level = raised.min(u16::from(u8::MAX)) as u8;
    }
}

/// The TEMPLATE's rank-bonus properties, folded in exactly as an instance GRADING
/// affix is (report #709).
///
/// Fixed jewellery (Master Ring of Shock, Ring of Dremora, Amulet of Mara, ...)
/// authors its `FireballBonusRanks`-style properties on the template, and retail
/// instances carry no GRADING of their own (`fixed_templates`: 0 of 25 captured
/// instances), so `collect_grade_bonus` over the instance saw nothing. The client
/// puts mandatory properties into the same `Item._properties` list
/// (`Item$$SetupDefaultProperties@0x1f2bae0`), where `AbilityBonusRanksBonusInstance`
/// reads them like any other.
fn collect_template_grade_bonus(template: &str, out: &mut HashMap<String, u16>) {
    let grading: Vec<blades_lib::user_data::ItemSingleProperty> =
        gamedata::mandatory_properties(template)
            .iter()
            .chain(super::artifact_properties::mandatory_properties(template))
            .filter(|(id, _)| gamedata::grade_property(id).is_some())
            .filter_map(|(id, tier)| {
                Some(blades_lib::user_data::ItemSingleProperty {
                    id: Uuid::parse_str(id).ok()?,
                    tier: u64::from(*tier),
                })
            })
            .collect();
    // The grant follows the template's own tier (#773), as for an instance affix.
    collect_grade_bonus_for_item(template, &grading, out);
}

fn push_resist(lo: &mut Loadout, ty: DamageType, rating: f32) {
    lo.resistances.push((ty, rating));
}

fn push_status_fortify(lo: &mut Loadout, cond: StatusEffectType, magnitude: f32) {
    lo.status_fortify.push((cond, magnitude));
}

fn push_fortify(lo: &mut Loadout, ty: DamageType, frac: f32) {
    lo.element_fortify.push((ty, frac));
}

// ---------------------------------------------------------------------------
// Abilities (Phase 3.11)
// ---------------------------------------------------------------------------

/// Classify an ability by its shipped `editor_name` / `kind` — the **full 63-row
/// table**, replacing the single `"91078132" => ResistElements` prefix match.
/// The [`ActorAnimation`] a maneuver plays, for op58 propId 10.
///
/// Derived from the ability's shipped `editor_name`, never a UUID table: the
/// captured value is the same-named `ActorAnimation` member for every maneuver
/// except the shield-bash family, which all send `ShieldBashBegin`. See the enum's
/// own doc comment for the per-ability frame counts behind that.
///
/// Returns `None` for anything that is not a maneuver — a spell animates off op53
/// instead, and a caller that gets `None` must not emit an op58.
pub fn actor_animation_for_maneuver(uuid_str: &str) -> Option<ActorAnimation> {
    let a = gamedata::ability(uuid_str)?;
    if a.kind != gamedata::AbilityKind::Maneuver {
        return None;
    }
    Some(match a.editor_name {
        // The shield-bash family — the shared wind-up, not each ability's own member.
        "ShieldBash" | "HarryingBash" | "StaggeringBash" | "ReflectingBash" => {
            ActorAnimation::ShieldBashBegin
        }
        "PowerAttack" => ActorAnimation::PowerAttack,
        "QuickStrikes" => ActorAnimation::QuickStrikes,
        "DodgingStrike" => ActorAnimation::DodgingStrike,
        "Skullcrusher" => ActorAnimation::Skullcrusher,
        "Guardbreaker" => ActorAnimation::Guardbreaker,
        "IndomitableSmash" => ActorAnimation::IndomitableSmash,
        "PiercingStrikes" => ActorAnimation::PiercingStrikes,
        "VenomStrikes" => ActorAnimation::VenomStrikes,
        "RecoveryStrikes" => ActorAnimation::RecoveryStrikes,
        "AdrenalineDodge" => ActorAnimation::AdrenalineDodge,
        "FocusingDodge" => ActorAnimation::FocusingDodge,
        "RenewingDodge" => ActorAnimation::RenewingDodge,
        "RecklessFury" => ActorAnimation::RecklessFury,
        // A maneuver the corpus never showed. Emitting `None` (0) would ask the
        // client to play nothing, which is the bug we are fixing; skip the frame
        // instead so the omission is visible rather than silently wrong.
        _ => return None,
    })
}

pub fn ability_tag_for_template(uuid_str: &str) -> AbilityTag {
    let Some(a) = gamedata::ability(uuid_str) else {
        return AbilityTag::Generic;
    };
    match a.editor_name {
        "Ward" | "Spellbreaker" => AbilityTag::Ward,
        "Absorb" | "SiphonLife" => AbilityTag::Absorb,
        "ResistElements" => AbilityTag::ResistElements,
        "Paralyze" => AbilityTag::Paralyze,
        _ => match a.kind {
            gamedata::AbilityKind::Perk => AbilityTag::Perk,
            gamedata::AbilityKind::Maneuver => AbilityTag::Maneuver,
            gamedata::AbilityKind::Spell => {
                if a.damage_type.is_some() {
                    AbilityTag::Damage
                } else {
                    AbilityTag::Generic
                }
            }
        },
    }
}

/// Every player PERK in the learned `abilities` map (`{abilityUuid: level}`), at
/// its learned rank clamped to `[1, maximum_level]`.
///
/// Skipped: non-perks (spells and maneuvers are cast from the equip slots, not
/// from here), enemy-only perks, unknown uuids, and a level of 0 or a non-integer
/// level (the client never persists rank 0 — `GetAbilityByRank(0)` would index
/// `_abilityRankData[-1]` and throw — so such an entry is not a learned perk).
fn learned_perks(learned: &Value) -> Vec<EquippedAbility> {
    let Some(map) = learned.as_object() else {
        return Vec::new();
    };
    let mut out: Vec<EquippedAbility> = map
        .iter()
        .filter_map(|(uuid, level)| {
            let a = gamedata::ability(uuid)?;
            if a.kind != gamedata::AbilityKind::Perk || a.enemy_only {
                return None;
            }
            let level = level.as_u64().filter(|l| *l > 0)?;
            let cap = u64::from(a.maximum_level.min(u16::from(u8::MAX)));
            Some(EquippedAbility {
                instance_uuid: uuid.clone(),
                level: level.min(cap).max(1) as u8,
                tag: AbilityTag::Perk,
            })
        })
        .collect();
    // Deterministic order, whatever the JSON map's iteration order.
    out.sort_by(|a, b| a.instance_uuid.cmp(&b.instance_uuid));
    out
}

/// `equippedAbilities` is `{slot: uuid}` — take the VALUES (the ability instance
/// UUIDs, NOT the slot keys); level each from `abilities` (`{uuid: level}`),
/// defaulting to 1. The level is clamped to the ability's shipped `maximum_level`.
fn parse_equipped_abilities(equipped: &Value, levels: &Value) -> Vec<EquippedAbility> {
    let mut out = Vec::new();
    let Some(slots) = equipped.as_object() else {
        return out;
    };
    let levels = levels.as_object();
    for v in slots.values() {
        if let Some(uuid) = v.as_str() {
            if gamedata::ability(uuid).is_some_and(|a| a.enemy_only) {
                continue;
            }
            let mut level = levels
                .and_then(|m| m.get(uuid))
                .and_then(Value::as_u64)
                .unwrap_or(1)
                .min(u8::MAX as u64) as u8;
            if let Some(a) = gamedata::ability(uuid) {
                level = level.clamp(1, a.maximum_level.min(u8::MAX as u16) as u8);
            }
            out.push(EquippedAbility {
                instance_uuid: uuid.to_string(),
                level,
                tag: ability_tag_for_template(uuid),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {

    /// Collection: a ring's GRADING affixes become per-ability bonus ranks.
    ///
    /// This half is what a test of `grade_bonus_ranks` alone cannot reach — zeroing
    /// the accumulation leaves the tier rule perfectly correct and the mechanic dead.
    #[test]
    fn grading_affixes_collect_into_per_ability_bonuses() {
        use blades_lib::user_data::ItemSingleProperty;
        let mut out = std::collections::HashMap::new();
        // FrostbiteBonusRanks at tier 2 -> +5 on Frostbite.
        super::collect_grade_bonus(
            &[ItemSingleProperty {
                id: Uuid::parse_str("d5676014-c4f7-4da6-a6e7-3a5e3d495da9").unwrap(),
                tier: 2,
            }],
            &mut out,
        );
        assert_eq!(out.get("4be1d681-c35d-4540-b255-c2910ac80664"), Some(&5));
    }

    /// The owner's actual gear: the SAME ring in both hands, so Frostbite gets +10.
    ///
    /// His skills menu reads "Frostbite 4+10" — base 4 plus two rings at +5. This is
    /// the end-to-end fixture for the whole mechanic: additive stacking across slots,
    /// then the per-ability clamp.
    #[test]
    fn the_same_ring_in_both_hands_stacks_additively() {
        use blades_lib::user_data::ItemSingleProperty;
        let frostbite_affix = || ItemSingleProperty {
            id: Uuid::parse_str("d5676014-c4f7-4da6-a6e7-3a5e3d495da9").unwrap(),
            tier: 2,
        };
        let mut bonus = std::collections::HashMap::new();
        super::collect_grade_bonus(&[frostbite_affix()], &mut bonus); // ring 1
        super::collect_grade_bonus(&[frostbite_affix()], &mut bonus); // ring 2
        assert_eq!(bonus.get("4be1d681-c35d-4540-b255-c2910ac80664"), Some(&10));

        let mut abilities = vec![EquippedAbility {
            instance_uuid: "4be1d681-c35d-4540-b255-c2910ac80664".into(),
            level: 4,
            tag: AbilityTag::Damage,
        }];
        super::apply_grade_bonuses(&mut abilities, &bonus);
        assert_eq!(abilities[0].level, 14, "base 4 + two rings at +5 = 14");
    }

    /// The owner's Paralyze is base rank 2 plus two max-grade rings. Pin that exact
    /// path: the effective combat rank must be 12, which selects the 3.1 s lock and
    /// the rank-12 poison damage/threshold rather than silently resolving at rank 2.
    #[test]
    fn two_paralyze_rings_raise_the_cast_to_rank_twelve() {
        use blades_lib::user_data::ItemSingleProperty;
        let paralyze_affix = || ItemSingleProperty {
            id: Uuid::parse_str("d1749122-5ada-4017-918d-990fc7717481").unwrap(),
            tier: 2,
        };
        let mut bonus = std::collections::HashMap::new();
        super::collect_grade_bonus(&[paralyze_affix()], &mut bonus);
        super::collect_grade_bonus(&[paralyze_affix()], &mut bonus);

        let uuid = "9fdc4d52-ce90-44f8-9b5d-21f31e27dbda";
        let mut abilities = vec![EquippedAbility {
            instance_uuid: uuid.into(),
            level: 2,
            tag: AbilityTag::Paralyze,
        }];
        super::apply_grade_bonuses(&mut abilities, &bonus);

        assert_eq!(abilities[0].level, 12, "base 2 + two rings at +5");
        assert_eq!(gamedata::ability(uuid).unwrap().maximum_level, 12);
    }

    /// The bonus is clamped to the ability's shipped `maximum_level`.
    #[test]
    fn a_gear_bonus_cannot_exceed_the_abilitys_maximum_level() {
        let uuid = "4be1d681-c35d-4540-b255-c2910ac80664"; // Frostbite, maximum_level 16
        let cap = gamedata::ability(uuid).unwrap().maximum_level;
        let mut bonus = std::collections::HashMap::new();
        bonus.insert(uuid.to_string(), 99u16);

        let mut abilities = vec![EquippedAbility {
            instance_uuid: uuid.into(),
            level: 10,
            tag: AbilityTag::Damage,
        }];
        super::apply_grade_bonuses(&mut abilities, &bonus);
        assert_eq!(
            u16::from(abilities[0].level),
            cap,
            "must clamp at maximum_level"
        );
    }

    /// An ability with no jewellery bonus is left exactly as it was.
    #[test]
    fn abilities_without_a_grade_bonus_are_untouched() {
        let mut abilities = vec![EquippedAbility {
            instance_uuid: "4be1d681-c35d-4540-b255-c2910ac80664".into(),
            level: 4,
            tag: AbilityTag::Damage,
        }];
        super::apply_grade_bonuses(&mut abilities, &std::collections::HashMap::new());
        assert_eq!(abilities[0].level, 4);
    }

    /// The measured tier -> ranks rule, and its ceiling.
    #[test]
    fn grade_bonus_is_four_at_tier_one_and_five_above() {
        assert_eq!(super::grade_bonus_ranks(0), 0);
        assert_eq!(super::grade_bonus_ranks(1), 4, "observed in game");
        assert_eq!(super::grade_bonus_ranks(2), 5, "observed in game");
        // Only tiers 1 and 2 exist in the whole captured corpus. Anything higher is
        // clamped to the measured ceiling rather than extrapolated — the shipped
        // headroom is 5 per slot for 46 of 49 abilities, so 5 IS the ceiling.
        assert_eq!(super::grade_bonus_ranks(9), 5, "clamped, not extrapolated");
    }

    /// The rule must NOT be the rank-count formula that was published and retracted.
    ///
    /// `floor(n_ranks / 3)` fits all three in-game observations exactly and is wrong:
    /// it contradicts the shipped headroom on 36 of 49 abilities. Ice Spike has 14
    /// ranks, so that formula caps gear at +4/slot and its ceiling at 12 — but the
    /// game ships `maximum_level` 14. This pins the difference so it cannot come back.
    #[test]
    fn the_retracted_rank_count_formula_is_not_what_we_use() {
        // Ice Spike: 14 ranks. floor(14/3) = 4, which would be tier-independent.
        // The real rule gives 4 at tier 1 but 5 at tier 2.
        assert_ne!(
            super::grade_bonus_ranks(2),
            14 / 3,
            "tier 2 must grant 5, not the rank-count formula's 4",
        );
    }

    /// Every shipped grade property resolves to a real ability.
    ///
    /// The table is generated, so the failure mode is a silent mismatch after a
    /// regeneration — a property pointing at an ability uuid that no longer exists
    /// would simply never grant its bonus, with nothing to notice.
    #[test]
    fn every_grade_property_points_at_a_known_ability() {
        assert!(
            !gamedata::GRADE_PROPERTIES.is_empty(),
            "the table must not be empty"
        );
        for g in gamedata::GRADE_PROPERTIES.iter() {
            assert!(
                gamedata::ability(g.ability_uuid).is_some(),
                "{} ({}) points at unknown ability {}",
                g.editor_name,
                g.uuid,
                g.ability_uuid,
            );
        }
    }

    /// `perk_bonus` is a BINARY SEARCH over `(perk, rank)`, so the generated
    /// table has to be sorted that way. Nothing in the generator enforces it —
    /// a future change to the emit order would leave the lookup silently
    /// returning `None`, or worse, another perk's number.
    #[test]
    fn perk_ranks_are_sorted_the_way_perk_bonus_searches() {
        let t = &gamedata::PERK_RANKS;
        assert!(!t.is_empty(), "the table must not be empty");
        for w in t.windows(2) {
            let (a, b) = (&w[0], &w[1]);
            assert!(
                (a.perk, a.rank) < (b.perk, b.rank),
                "PERK_RANKS out of order: {} rank {} before {} rank {}",
                a.perk,
                a.rank,
                b.perk,
                b.rank,
            );
        }
    }

    /// The three weapon perks, and the ordering that says the table is aligned.
    ///
    /// Light below versatile below heavy at every rank. A table with perks
    /// mis-assigned to weapon classes would break this — it is how a tester's
    /// correction (tracker #49, Scout is light, not Armsman) was confirmed.
    #[test]
    fn the_weapon_perks_order_light_versatile_heavy() {
        for rank in 1..=11u8 {
            let light = gamedata::perk_bonus("Scout", rank).expect("Scout rank");
            let versatile = gamedata::perk_bonus("Armsman", rank).expect("Armsman rank");
            let heavy = gamedata::perk_bonus("Barbarian", rank).expect("Barbarian rank");
            assert!(
                light < versatile && versatile < heavy,
                "rank {rank}: expected light < versatile < heavy, got {light} / {versatile} / {heavy}",
            );
        }
    }

    /// Spot values straight off the shipped assets, so a regeneration that
    /// silently changes the numbers is caught rather than absorbed.
    #[test]
    fn perk_bonus_returns_the_shipped_values() {
        assert_eq!(gamedata::perk_bonus("Armsman", 1), Some(4.22));
        assert_eq!(gamedata::perk_bonus("Scout", 1), Some(3.43));
        assert_eq!(gamedata::perk_bonus("Barbarian", 11), Some(28.34));

        // Unknown perk and out-of-range rank are None, never a silent 0.0 — a
        // zero is indistinguishable from a perk that does nothing, which is the
        // bug this table exists to fix.
        assert_eq!(gamedata::perk_bonus("NoSuchPerk", 1), None);
        assert_eq!(gamedata::perk_bonus("Armsman", 99), None);
        assert_eq!(gamedata::perk_bonus("Armsman", 0), None);
    }

    /// Skill points stop at level 50 — reported by a player (tracker #49) and
    /// true of the shipped data, which is why a level 100 has no skill edge over
    /// a level 50 and the advantage above 50 is gear.
    #[test]
    fn no_perk_rank_is_purchasable_above_level_fifty() {
        let buyable: Vec<_> = gamedata::PERK_RANKS
            .iter()
            .filter(|p| p.required_hero_level > 0)
            .collect();
        assert!(!buyable.is_empty());
        for p in &buyable {
            assert!(
                p.required_hero_level <= 50,
                "{} rank {} requires level {}",
                p.perk,
                p.rank,
                p.required_hero_level,
            );
        }
        // And the rest are gear-only: -1 for both level and cost, never one of
        // the two, which would mean the sentinel had drifted.
        for p in gamedata::PERK_RANKS
            .iter()
            .filter(|p| p.required_hero_level < 0)
        {
            assert_eq!(
                p.ability_point_cost, -1,
                "{} rank {} is unbuyable but still has a point cost",
                p.perk, p.rank,
            );
        }
    }

    /// Frostbite's grade property, looked up the way the loadout does it.
    #[test]
    fn the_frostbite_grade_property_resolves() {
        let g = gamedata::grade_property("d5676014-c4f7-4da6-a6e7-3a5e3d495da9")
            .expect("FrostbiteBonusRanks must be in the generated table");
        assert_eq!(g.editor_name, "FrostbiteBonusRanks");
        assert_eq!(g.ability_uuid, "4be1d681-c35d-4540-b255-c2910ac80664");
        assert_eq!(g.slot, "Ring");
    }

    /// The shipped Frost Revenge enchantment must land as ~137.32, not 7591.
    ///
    /// This goes through `apply_enchant` deliberately. A test that sets
    /// `loadout.revenge` by hand cannot catch the scaling bug, and that bug has real
    /// form in this file — the block-rating arm shipped unscaled once and put a single
    /// tier-10 enchant 8x past its cap.
    ///
    /// 7591 * ENCHANT_DAMAGE_PER_VALUE = 137.32, and 137.21 is an observed value on
    /// the wire in s615.
    /// Report #530: "The enchantment that activates at critical health doesn't work."
    /// Adrenaline and Mercy (Physical and Elemental) fell through `_ => {}`. Each now
    /// loads its SHIPPED tier-10 value (`_xValueByTier[10]`: 25.2 physical, 10.08
    /// elemental, `property_logic_static.json`).
    #[test]
    fn report_530_adrenaline_and_mercy_load_their_shipped_values() {
        let cases: [(&str, fn(&Loadout) -> f32, f32); 4] = [
            (
                "8fd72d41-3e82-4865-b49e-b576b8384aa9",
                |l| l.adrenaline_physical,
                25.2,
            ),
            (
                "262ece9b-bd65-4876-b698-5926ca4422be",
                |l| l.adrenaline_elemental,
                10.08,
            ),
            (
                "10f57d40-98e9-4181-972b-d654f81afc27",
                |l| l.mercy_physical,
                25.2,
            ),
            (
                "d8638848-d706-4ddd-b096-2a56e7696436",
                |l| l.mercy_elemental,
                10.08,
            ),
        ];
        for (id, field, want) in cases {
            let mut lo = Loadout::default();
            assert_eq!(field(&lo), 0.0, "control: bare loadout");
            super::apply_enchant(&mut lo, &Uuid::parse_str(id).unwrap(), 10);
            assert!(
                (field(&lo) - want).abs() < 1e-3,
                "{id}: expected {want}, got {}",
                field(&lo)
            );
        }
    }

    #[test]
    fn frost_revenge_t10_is_scaled_to_the_captured_magnitude() {
        use super::super::state::DamageType;
        let mut lo = starter();
        lo.revenge.clear();
        let id = Uuid::parse_str("17718cb7-fb8a-4fbc-adeb-c4cdbc37faf4").unwrap();
        super::apply_enchant(&mut lo, &id, 10);

        assert_eq!(
            lo.revenge.len(),
            1,
            "the enchantment must register exactly once"
        );
        let (ty, mag) = lo.revenge[0];
        assert_eq!(ty, DamageType::Frost);
        // 36.86 is the SHIPPED `RevengeFrostPropertyLogic._xValueByTier[10]`.
        //
        // This used to assert 137.32 "matching the wire". It never matched the wire:
        // 137.32 is `7591 x ENCHANT_DAMAGE_PER_VALUE`, and that constant was
        // back-solved from s506's *Weapon Poison Damage*, a different family entirely.
        // The 203 recorded Revenge frames in s615/s616 carry magnitudes like 105.0 —
        // never 137.32 — so the old number was the shared tier-weight curve times a
        // borrowed constant, not an observation.
        assert!(
            (mag - 36.86).abs() < 0.05,
            "expected the SHIPPED 36.86, got {mag} — 137.32 was the old inferred value",
        );
    }

    /// SpellRevenge powers are live on Warlock's Ring at tier 5. Their zero in
    /// `enchantments.json` is the artifact price curve, not the combat magnitude.
    #[test]
    fn warlocks_ring_registers_spell_revenge() {
        use super::super::state::DamageType;
        let mut lo = starter();
        lo.revenge.clear();
        lo.spell_revenge.clear();
        lo.block_spell_revenge.clear();

        super::apply_template_properties(&mut lo, "23607f09-a103-4ed3-a0de-33e0498f8018");

        assert!(
            lo.revenge.is_empty(),
            "Warlock's Ring carries SpellRevenge, not ordinary Revenge"
        );
        assert!(
            lo.block_spell_revenge.is_empty(),
            "no Warlock block-only SpellRevenge"
        );
        assert_eq!(lo.spell_revenge.len(), 4);
        let has = |ty: DamageType, want: f32| {
            lo.spell_revenge
                .iter()
                .any(|(got_ty, got)| *got_ty == ty && (*got - want).abs() < 0.01)
        };
        assert!(has(DamageType::Fire, 28.08));
        assert!(has(DamageType::Poison, 28.08));
        assert!(has(DamageType::Frost, 23.69));
        assert!(has(DamageType::Shock, 23.69));
    }
    use super::*;
    use serde_json::json;

    /// Six families every prod character carrying them got NOTHING from: each fell
    /// through `apply_enchant`'s `_ => {}`. Each now loads its SHIPPED tier-10 value
    /// (`enchant_magnitudes.json`), per weapon class where the family has a table per
    /// class (`AbsorbBonusInstance$$GetAbsorbAmount@0x1e83960`).
    #[test]
    fn missing_enchantments_load_their_shipped_tier_ten_values() {
        use crate::arena::combat::state::AbsorbEnchant;
        let id = |s: &str| Uuid::parse_str(s).unwrap();
        let bare = Loadout::default();
        assert!(
            bare.absorb.is_empty(),
            "control: bare loadout absorbs nothing"
        );

        let absorb = |uuid: &str| {
            let mut lo = Loadout::default();
            apply_enchant(&mut lo, &id(uuid), 10);
            lo.absorb
        };
        let close3 = |a: [f32; 3], b: [f32; 3]| a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-3);
        let one = |v: Vec<AbsorbEnchant>, stat: DamageType, want: [f32; 3]| {
            assert_eq!(v.len(), 1, "{stat:?}: one absorb entry");
            assert_eq!(v[0].stat, stat);
            assert!(
                close3(v[0].by_weight, want),
                "{stat:?}: {:?} != {want:?}",
                v[0].by_weight
            );
        };
        one(
            absorb("cc432e27-813c-4afa-a3df-d587cfd550d2"),
            DamageType::Health,
            [3.17, 4.15, 5.27],
        );
        one(
            absorb("652d5ac9-3076-405b-a163-dde1a950fb26"),
            DamageType::Stamina,
            [9.5, 12.45, 15.8],
        );
        one(
            absorb("94aa3774-cd7e-400c-9d17-a4652fb88a93"),
            DamageType::Magicka,
            [9.5, 12.45, 15.8],
        );
        // Bloodthirst variant: same class, its own (flat across classes) table.
        one(
            absorb("13a46a9b-3d02-48c7-b57c-f9424f10ab1d"),
            DamageType::Health,
            [4.15, 4.15, 4.15],
        );

        let flat = |uuid: &str, tier: u8, field: fn(&Loadout) -> f32, want: f32| {
            let mut lo = Loadout::default();
            assert_eq!(field(&lo), 0.0, "{uuid}: control");
            apply_enchant(&mut lo, &id(uuid), tier);
            assert!(
                (field(&lo) - want).abs() < 1e-3,
                "{uuid} t{tier}: {} != {want}",
                field(&lo)
            );
        };
        flat(
            "a9b9695e-78f6-42cb-9f54-5f2e11e3cafd",
            10,
            |l| l.fortify_combo_damage,
            51.53,
        );
        flat(
            "a9b9695e-78f6-42cb-9f54-5f2e11e3cafd",
            1,
            |l| l.fortify_combo_damage,
            18.41,
        );
        flat(
            "af1e56bf-1974-452c-aa70-36b2140cbb07",
            10,
            |l| l.fortify_blocked_damage,
            156.98,
        );
        flat(
            "af1e56bf-1974-452c-aa70-36b2140cbb07",
            1,
            |l| l.fortify_blocked_damage,
            56.06,
        );
        flat(
            "c02cf339-2c63-4456-bdd1-f4ad1e25bf3f",
            10,
            |l| l.fortify_healing,
            16.6,
        );
        flat(
            "c02cf339-2c63-4456-bdd1-f4ad1e25bf3f",
            1,
            |l| l.fortify_healing,
            6.8,
        );
    }

    const WEAPON_POISON_DAMAGE: &str = "08ea75d0-5cf1-44a9-9816-d3c6740c4191";
    const FORTIFY_HEALTH: &str = "b4de8d1b-d8a1-4575-8517-c1e5800a7525";
    const RESIST_FIRE: &str = "464bedb7-a631-43b6-a2df-f65f089d39da";
    const RESIST_FIRE_MATERIAL: &str = "11af0ed4-72de-4884-90d1-d465078247bc";
    const ELEM_PIERCE: &str = "98757a01-33b8-40ea-bb45-6acd89811ae3";
    /// `Powerful Block` — `PowerfulBlockPropertyLogic`. The ONLY one of the nine
    /// logic classes in the block-rating arm whose shipped curve is non-zero
    /// (tiers 1/3/5/7/9/10 → `268 … 7591`); the eight `Material Block Bonus Vs …`
    /// families and `Templar Set Block Bonus` all ship 0.0 at every tier, so this
    /// is the family that carries the defect.
    const POWERFUL_BLOCK: &str = "f8e9dec5-c6e7-4976-b24b-2155f1921692";

    fn lo() -> Loadout {
        Loadout {
            status_dur_mult: 1.0,
            shield_optimal_block_boost: 1.0,
            ..Default::default()
        }
    }

    fn has_any_racial_innates(lo: &Loadout) -> bool {
        !lo.innate_base_resistances.is_empty()
            || !lo.innate_damage_factors.is_empty()
            || lo.innate_armor_multiplier != 0.0
            || lo.innate_healing_multiplier != 0.0
            || lo.innate_regen_multipliers.iter().any(|v| *v != 0.0)
    }

    /// Enchants are routed by the family's LOGIC CLASS, and the magnitude comes
    /// from that family's own tier curve (correction 2).
    #[test]
    fn enchants_dispatch_on_logic_class_not_uuid_prefix() {
        let mut l = lo();
        apply_enchant(&mut l, &Uuid::parse_str(WEAPON_POISON_DAMAGE).unwrap(), 10);
        assert_eq!(l.enchants, vec![(DamageType::Poison, 10)]);
        let dmg = tables::enchant_damage(WEAPON_POISON_DAMAGE, 10).unwrap();
        assert!((dmg - 137.32).abs() < 0.5, "s506 poison enchant base {dmg}");

        // A RESIST family with the SAME shared curve becomes a resistance RATING,
        // not a damage track — the value alone cannot tell them apart.
        let mut r = lo();
        let fire_family = gamedata::enchant_family(RESIST_FIRE).unwrap();
        let a_real_tier = fire_family.tiers().last().unwrap().tier;
        apply_enchant(&mut r, &Uuid::parse_str(RESIST_FIRE).unwrap(), a_real_tier);
        assert!(
            r.enchants.is_empty(),
            "a resist enchant is not a damage track"
        );
        assert!(
            r.resistances
                .iter()
                .any(|(t, v)| *t == DamageType::Fire && *v > 0.0),
            "Resist Fire becomes a Fire Resistance RATING, got {:?}",
            r.resistances
        );

        // Elemental Resistance Piercing is a RATING now, not a 0.04/tier fraction.
        let mut p = lo();
        apply_enchant(&mut p, &Uuid::parse_str(ELEM_PIERCE).unwrap(), 10);
        assert!(p.elem_resist_piercing_rating > 0.0);
        assert_eq!(
            p.elem_resist_piercing, 0.0,
            "the fractional field is ability-side only"
        );
    }

    /// Thunderfell is the reported weapon: a Shock Mace carrying BOTH ravage
    /// suffixes at tier 10. It is versatile (`weaponClass` 2), so each reads 42.0 —
    /// the owner's number — not the 31.66 on the light table.
    #[test]
    fn thunderfells_two_ravage_suffixes_read_the_versatile_curve() {
        for (uuid, ty) in [
            ("9be2e7e9-5ef5-4ee8-aeec-b864bca07f07", DamageType::Stamina),
            ("7cdb7179-4cd4-466e-8b77-4caf2fddb268", DamageType::Magicka),
        ] {
            let m = gamedata::enchant_magnitude_for_weight(uuid, 10, tables::Weight::Versatile)
                .expect("Thunderfell's suffix ships a versatile curve");
            assert!(
                (m - 42.0).abs() < 1e-3,
                "{ty:?} ravage t10 versatile = 42.0, got {m}"
            );
        }
    }

    /// The weight scaling itself: light is smaller, heavy larger. A single curve read
    /// for every weapon would silently mis-price two thirds of the weapons.
    #[test]
    fn ravage_scales_with_weapon_weight() {
        let u = "9be2e7e9-5ef5-4ee8-aeec-b864bca07f07";
        let light = gamedata::enchant_magnitude_for_weight(u, 10, tables::Weight::Light).unwrap();
        let vers =
            gamedata::enchant_magnitude_for_weight(u, 10, tables::Weight::Versatile).unwrap();
        let heavy = gamedata::enchant_magnitude_for_weight(u, 10, tables::Weight::Heavy).unwrap();
        assert!(
            (light - 31.66).abs() < 1e-2,
            "light t10 = 31.66, got {light}"
        );
        assert!(
            (vers - 42.0).abs() < 1e-2,
            "versatile t10 = 42.0, got {vers}"
        );
        assert!(
            (heavy - 52.66).abs() < 1e-2,
            "heavy t10 = 52.66, got {heavy}"
        );
        assert!(light < vers && vers < heavy, "light < versatile < heavy");
    }

    #[test]
    fn weapon_ravage_pays_nothing_without_a_weapon_class() {
        let id = Uuid::parse_str("9be2e7e9-5ef5-4ee8-aeec-b864bca07f07").unwrap();
        let mut l = lo();
        l.weapon.weight = None;
        apply_enchant_with_rating(&mut l, &id, 10, None);
        assert!(
            l.ravage.is_empty(),
            "class-None weapon enchants have no authored track"
        );
    }

    #[test]
    fn material_resistance_multiplies_by_the_piece_rating() {
        let id = Uuid::parse_str(RESIST_FIRE_MATERIAL).unwrap();
        let magnitude = gamedata::enchant_magnitude(RESIST_FIRE_MATERIAL, 10).unwrap();
        let mut l = lo();
        apply_enchant_with_rating(&mut l, &id, 10, Some(230.4));
        let got: f32 = l
            .resistances
            .iter()
            .filter(|(ty, _)| *ty == DamageType::Fire)
            .map(|(_, v)| *v)
            .sum();
        assert!(
            (got - magnitude * 230.4).abs() < 0.01,
            "material resist is xValue x AR"
        );

        let mut control = lo();
        apply_enchant(&mut control, &id, 10);
        let unscaled: f32 = control
            .resistances
            .iter()
            .filter(|(ty, _)| *ty == DamageType::Fire)
            .map(|(_, v)| *v)
            .sum();
        assert!(
            (unscaled - magnitude).abs() < 0.001,
            "direct calls keep the raw xValue fallback"
        );
    }

    #[test]
    fn racial_innates_read_character_uid_from_customization() {
        let mut argonian = lo();
        apply_racial_innates_from_customization(
            &mut argonian,
            &json!({ "CharacterUID": { "id": { "_v": "8accc37f-1a14-453a-b30a-7d4163de2a11" } } }),
        );
        argonian.weapon.weight = Some(tables::Weight::Light);
        assert!((argonian.regen_multiplier(0) - 1.05).abs() < 1e-6);
        assert!(
            (argonian.innate_damage_multiplier(DamageType::Slashing, DamageSource::Attack) - 1.05)
                .abs()
                < 1e-6
        );

        let mut nord = lo();
        apply_racial_innates_from_customization(
            &mut nord,
            &json!({ "CharacterUID": "6a386cd0-36c2-463a-b6a4-418b0bbeb159" }),
        );
        assert!(
            (nord.innate_base_resistance_multiplier(DamageType::Frost, DamageSource::Attack)
                - 0.85)
                .abs()
                < 1e-6
        );
        assert!(
            (nord.innate_base_resistance_multiplier(DamageType::Fire, DamageSource::Attack) - 1.0)
                .abs()
                < 1e-6
        );
    }

    #[test]
    fn huge_goobers_wire_visual_resolves_to_nord_innates() {
        let mut goober = lo();
        apply_racial_innates_from_customization(
            &mut goober,
            &json!({ "CharacterUID": "79c1d00e-a0ac-495a-910c-23d3040c1193" }),
        );
        assert_eq!(
            racial_innate_category_for_character_uid("79c1d00e-a0ac-495a-910c-23d3040c1193"),
            Some(NORD_RACE_CATEGORY),
            "Huge Goober's recovered male-Nord visual must map to Nord"
        );
        assert!(
            (goober.innate_base_resistance_multiplier(DamageType::Frost, DamageSource::Attack)
                - 0.85)
                .abs()
                < 1e-6
        );
        goober.weapon.weight = Some(tables::Weight::Heavy);
        assert!(
            (goober.innate_damage_multiplier(DamageType::Cleaving, DamageSource::Attack) - 1.05)
                .abs()
                < 1e-6
        );
    }

    #[test]
    fn prod_wire_visuals_resolve_to_race_categories() {
        let cases = [
            (
                "9c2cc2b3-804c-4e97-8ad5-56371690bdf5",
                ARGONIAN_RACE_CATEGORY,
            ),
            ("46b0d965-00be-478d-914a-996ff8f3e5a0", BRETON_RACE_CATEGORY),
            ("79c1d00e-a0ac-495a-910c-23d3040c1193", NORD_RACE_CATEGORY),
            (
                "142ed7a5-efdd-40b7-8a69-78f802404ecb",
                DARK_ELF_RACE_CATEGORY,
            ),
            ("6e8d9d40-6d1b-4167-a223-f9a3c5c0936b", BRETON_RACE_CATEGORY),
            (
                "d6eac1b4-2f2d-46c1-b039-8ee73d844e5d",
                IMPERIAL_RACE_CATEGORY,
            ),
            (
                "33e66455-3bc5-4fe9-89de-607ba3e975cc",
                KHAJIIT_RACE_CATEGORY,
            ),
            (
                "95d7a396-de4b-4803-ac37-6c068946d52c",
                DARK_ELF_RACE_CATEGORY,
            ),
            (
                "81c01573-8c66-48d2-856a-25459fbb97b8",
                KHAJIIT_RACE_CATEGORY,
            ),
            ("2a36970f-ab56-4ae6-966f-d826f30a4e36", NORD_RACE_CATEGORY),
            (
                "c65c7a08-ed74-4f55-be60-52822b04cbd0",
                WOOD_ELF_RACE_CATEGORY,
            ),
            ("5b5f2f42-fc18-4173-82fa-1108b947264f", ORC_RACE_CATEGORY),
            (
                "e48c092b-8ddf-492d-85b8-ad71207be644",
                WOOD_ELF_RACE_CATEGORY,
            ),
            (
                "ccce1d22-f862-4b83-9636-6c5dfb53f528",
                IMPERIAL_RACE_CATEGORY,
            ),
            (
                "18db9526-81b9-4df3-8355-454bfabe5ba3",
                HIGH_ELF_RACE_CATEGORY,
            ),
            ("9fe5a7ee-8126-46e7-9f89-362fb455cf49", ORC_RACE_CATEGORY),
            (
                "a84028f9-aa59-4a02-995d-e6125b0efd27",
                ARGONIAN_RACE_CATEGORY,
            ),
        ];
        for (visual, category) in cases {
            assert_eq!(
                racial_innate_category_for_character_uid(visual),
                Some(category),
                "{visual} resolves to its race category"
            );
        }
    }

    #[test]
    fn complete_player_visual_table_resolves() {
        let cases = [
            (
                "a84028f9-aa59-4a02-995d-e6125b0efd27",
                ARGONIAN_RACE_CATEGORY,
            ),
            (
                "9c2cc2b3-804c-4e97-8ad5-56371690bdf5",
                ARGONIAN_RACE_CATEGORY,
            ),
            ("6e8d9d40-6d1b-4167-a223-f9a3c5c0936b", BRETON_RACE_CATEGORY),
            ("46b0d965-00be-478d-914a-996ff8f3e5a0", BRETON_RACE_CATEGORY),
            (
                "142ed7a5-efdd-40b7-8a69-78f802404ecb",
                DARK_ELF_RACE_CATEGORY,
            ),
            (
                "95d7a396-de4b-4803-ac37-6c068946d52c",
                DARK_ELF_RACE_CATEGORY,
            ),
            (
                "a3e00d58-d589-4b37-aa9c-01a4ecf1e1dc",
                DREMORA_RACE_CATEGORY,
            ),
            (
                "ab8fa65a-84db-4698-8788-a77f557286cc",
                DREMORA_RACE_CATEGORY,
            ),
            (
                "370c058c-140d-4840-90ae-eac4efc11726",
                HIGH_ELF_RACE_CATEGORY,
            ),
            (
                "18db9526-81b9-4df3-8355-454bfabe5ba3",
                HIGH_ELF_RACE_CATEGORY,
            ),
            (
                "ccce1d22-f862-4b83-9636-6c5dfb53f528",
                IMPERIAL_RACE_CATEGORY,
            ),
            (
                "d6eac1b4-2f2d-46c1-b039-8ee73d844e5d",
                IMPERIAL_RACE_CATEGORY,
            ),
            (
                "81c01573-8c66-48d2-856a-25459fbb97b8",
                KHAJIIT_RACE_CATEGORY,
            ),
            (
                "33e66455-3bc5-4fe9-89de-607ba3e975cc",
                KHAJIIT_RACE_CATEGORY,
            ),
            ("2a36970f-ab56-4ae6-966f-d826f30a4e36", NORD_RACE_CATEGORY),
            ("79c1d00e-a0ac-495a-910c-23d3040c1193", NORD_RACE_CATEGORY),
            ("9fe5a7ee-8126-46e7-9f89-362fb455cf49", ORC_RACE_CATEGORY),
            ("5b5f2f42-fc18-4173-82fa-1108b947264f", ORC_RACE_CATEGORY),
            (
                "40c381f6-4004-4580-908e-22b1c130174f",
                REDGUARD_RACE_CATEGORY,
            ),
            (
                "7fc6073c-93ca-43c2-9235-0dc72ad108e7",
                REDGUARD_RACE_CATEGORY,
            ),
            (
                "e48c092b-8ddf-492d-85b8-ad71207be644",
                WOOD_ELF_RACE_CATEGORY,
            ),
            (
                "c65c7a08-ed74-4f55-be60-52822b04cbd0",
                WOOD_ELF_RACE_CATEGORY,
            ),
        ];
        for (visual, category) in cases {
            assert_eq!(
                racial_innate_category_for_character_uid(visual),
                Some(category)
            );
        }
    }

    #[test]
    fn unknown_empty_and_no_bonus_visuals_apply_no_innates() {
        for customization in [
            json!({ "CharacterUID": "00000000-0000-0000-0000-000000000000" }),
            json!({ "CharacterUID": "" }),
            json!({}),
            json!({ "CharacterUID": "a3e00d58-d589-4b37-aa9c-01a4ecf1e1dc" }),
        ] {
            let mut l = lo();
            apply_racial_innates_from_customization(&mut l, &customization);
            assert!(
                !has_any_racial_innates(&l),
                "unknown, empty, missing, and Dremora visuals carry no arena innates"
            );
        }
    }

    #[test]
    fn fortify_health_uses_the_shipped_curve() {
        let mut l = lo();
        apply_enchant(&mut l, &Uuid::parse_str(FORTIFY_HEALTH).unwrap(), 10);
        assert!((l.max_health_bonus - 110.64).abs() < 0.01);
    }

    /// tracker #24: a block enchant is scaled like every one of its siblings.
    ///
    /// The block-rating arm added the family's RAW `_value` (the shared 268…7591
    /// curve) while the resist / piercing / fortify arms all multiply by
    /// [`tables::ENCHANT_DAMAGE_PER_VALUE`] first. Under the old fractional block, a

    /// THE CALIBRATION. The shipped tables are the wire magnitudes; the old global
    /// constant was a back-solve that only ever fitted the one family it came from.
    ///
    /// Two independent exact matches against the s506 capture, using nothing but
    /// shipped numbers:
    ///
    ///   1. `ShieldMagickaDamage` t10 ships **255.83**, and seq 342 records the
    ///      opponent's ShieldManeuver dealing **255.83 Magicka**. Exact.
    ///   2. `WeaponDamagePoison` t10 light **57.25** + `FortifyPoison` t10 **11.45**
    ///      = **68.70**, and seq 323's connected-block elemental is **68.65**. The
    ///      unblocked 137.32 (seq 27/37/277/287/488) is exactly 2x that.
    ///
    /// The second also settles the shape question independently of the loc text:
    /// Fortify only lands on 68.70 if it is a FLAT ADD.
    #[test]
    fn shipped_magnitudes_reproduce_the_s506_anchors() {
        const SHIELD_MAGICKA: &str = "ShieldMagickaDamagePropertyLogic";
        const WEAPON_POISON: &str = "WeaponDamagePoisonPropertyLogic";
        const FORTIFY_POISON: &str = "FortifyPoisonPropertyLogic";

        let by_logic = |logic: &str| -> &'static gamedata::EnchantMagnitude {
            gamedata::ENCHANT_MAGNITUDES
                .iter()
                .find(|e| e.logic == logic)
                .unwrap_or_else(|| panic!("{logic} must ship a magnitude table"))
        };

        // 1. the shield anchor — shipped == wire, exactly.
        let shield = by_logic(SHIELD_MAGICKA).tiers[10];
        assert!(
            (shield - 255.83).abs() < 0.05,
            "ShieldMagickaDamage t10 must be the recorded 255.83, got {shield}"
        );

        // 2. the poison anchor — base + fortify == the connected-block elemental.
        let poison = by_logic(WEAPON_POISON).tiers[10]; // the LIGHT table: a dagger
        let fortify = by_logic(FORTIFY_POISON).tiers[10];
        assert!(
            (poison + fortify - 68.65).abs() < 0.10,
            "shipped poison {poison} + fortify {fortify} must reproduce the recorded \
             blocked elemental 68.65, got {}",
            poison + fortify
        );
        // ...and the unblocked hit is exactly twice it.
        assert!(
            ((poison + fortify) * 2.0 - 137.32).abs() < 0.20,
            "and 2x that must reproduce the recorded unblocked 137.32, got {}",
            (poison + fortify) * 2.0
        );
    }

    /// single tier-10 `Powerful Block` on its own pinned every guard at the 0.95 cap.
    #[test]
    fn a_block_enchant_is_scaled_like_its_siblings_not_raw() {
        let family = gamedata::enchant_family(POWERFUL_BLOCK).unwrap();
        assert_eq!(family.logic, "PowerfulBlockPropertyLogic");
        let top = family.tiers().last().unwrap().tier;
        let raw = family.value(top).unwrap();
        assert!(
            raw > 7000.0,
            "Powerful Block t{top} ships the 7591 curve top, got {raw}"
        );

        let mut l = lo();
        apply_enchant(&mut l, &Uuid::parse_str(POWERFUL_BLOCK).unwrap(), top);

        // The rating is the SHIPPED magnitude, not the raw curve value and not the
        // old `raw x ENCHANT_DAMAGE_PER_VALUE` inference. The point of the test — that
        // the raw 7591 must never reach the loadout — is unchanged; only the correct
        // answer moved, from a borrowed constant to the client's own table.
        let want = gamedata::enchant_magnitude(POWERFUL_BLOCK, top)
            .expect("Powerful Block ships a magnitude table");
        assert!(
            want < raw / 10.0,
            "the shipped magnitude is nothing like the raw curve"
        );
        // Powerful Block lands on `powerful_block`, NOT `block_rating`. Its shipped
        // tooltip is "Target stunned by a blocked attack takes {0} extra damage while
        // stunned", and in the client the only thing constructing a
        // `CombatStatusStaggeredWeaknessEffect` is `PowerfulBlockBonusInstance
        // .CausedStagger`. Parsing it as block rating made every point of it reduce
        // incoming damage instead of punishing the attacker.
        //
        // What this test is FOR is unchanged: the raw 7591 curve value must never
        // reach the loadout.
        assert_eq!(l.block_rating, 0.0, "Powerful Block is not block rating");
        assert!(
            (l.powerful_block - want).abs() < 1e-3,
            "weakness rating {} should be the scaled magnitude {want} (raw curve {raw})",
            l.powerful_block,
        );
        assert!(
            l.block_rating < raw / 10.0,
            "the raw curve value {raw} is ~55x the magnitude — adding it raw is the bug",
        );

        assert_eq!(l.block_rating_bonus, 0.0, "nor a Block Reduction bonus");

        // A starter set PLUS a top-tier Powerful Block keeps the shield's own rating.
        let mut s = starter();
        let before = s.block_rating;
        apply_enchant(&mut s, &Uuid::parse_str(POWERFUL_BLOCK).unwrap(), top);
        assert_eq!(s.block_rating, before);
        assert_eq!(s.block_rating_bonus, 0.0);
    }

    /// The seven `Material Block Bonus Vs <type>` families and `Templar Set Block
    /// Bonus` route through the same arm but ship 0.0 at every tier, so they are
    /// unaffected either way. Asserted so a future data regeneration that gives
    /// them a real curve shows up here instead of silently widening the blast
    /// radius of the arm above.
    #[test]
    fn the_material_block_families_ship_a_zero_curve() {
        let zeroed: Vec<&str> = gamedata::ENCHANT_FAMILIES
            .iter()
            .filter(|f| {
                f.logic.starts_with("BlockReduction") && f.tiers().iter().all(|t| t.value == 0.0)
            })
            .map(|f| f.logic)
            .collect();
        assert_eq!(
            zeroed.len(),
            8,
            "expected the 7 Material + 1 Templar block families to be all-zero, got {zeroed:?}",
        );
        // …and Powerful Block is NOT among them: it is the one that matters.
        assert!(
            gamedata::enchant_family(POWERFUL_BLOCK)
                .unwrap()
                .tiers()
                .iter()
                .any(|t| t.value > 0.0),
            "Powerful Block must carry a real curve — it is the family under test above",
        );
    }

    /// The full ability table drives routing — not one hardcoded prefix.
    #[test]
    fn ability_routing_covers_the_shipped_table() {
        assert_eq!(
            ability_tag_for_template(gamedata::ids::WARD),
            AbilityTag::Ward
        );
        assert_eq!(
            ability_tag_for_template(gamedata::ids::PARALYZE),
            AbilityTag::Paralyze
        );
        assert_eq!(
            ability_tag_for_template(gamedata::ids::RESIST_ELEMENTS),
            AbilityTag::ResistElements
        );
        assert_eq!(
            ability_tag_for_template(gamedata::ids::FIREBALL),
            AbilityTag::Damage
        );
        // Absorb (a spell with no damage_type) is its own negation class.
        assert_eq!(
            ability_tag_for_template("4e760726-b012-4b25-bc92-0cd6312d6601"),
            AbilityTag::Absorb
        );
        // Maneuvers and perks are distinguished.
        assert_eq!(
            ability_tag_for_template("ce6b63e9-9f18-49c4-aee0-51f7985f9892"),
            AbilityTag::Maneuver
        );
        assert_eq!(
            ability_tag_for_template("09aa3390-8f42-4cd5-a88c-5c94d5e1dd29"),
            AbilityTag::Perk
        );
        assert_eq!(ability_tag_for_template("not-a-uuid"), AbilityTag::Generic);
    }

    #[test]
    fn equipped_enemy_only_abilities_are_not_imported() {
        let tempest = gamedata::ABILITIES
            .iter()
            .find(|a| a.editor_name == "TempestArmor")
            .expect("TempestArmor");
        assert!(
            tempest.enemy_only,
            "precondition: Tempest Armor is enemy-only"
        );
        let equipped = serde_json::json!({
            "0": tempest.uuid,
            "1": gamedata::ids::WARD,
        });
        let levels = serde_json::json!({
            tempest.uuid: 1,
            gamedata::ids::WARD: 1,
        });

        let got = super::parse_equipped_abilities(&equipped, &levels);

        assert_eq!(
            got.len(),
            1,
            "only the player-legal control ability imports"
        );
        assert_eq!(got[0].instance_uuid, gamedata::ids::WARD);
        assert_eq!(got[0].tag, AbilityTag::Ward);
    }

    /// A resolved weapon carries the shipped cadence + block stats and the
    /// tempering bonus — the old `DEFAULT_WEAPON_WEIGHT` is gone.
    #[test]
    fn weapon_profile_uses_real_template_and_tempering() {
        let w = gamedata::weapon(gamedata::ids::DRAGONBONE_DAGGER).unwrap();
        let p = weapon_profile(w, 10);
        assert_eq!(p.weight, Some(tables::Weight::Light));
        assert_eq!(p.primary_type, Some(DamageType::Slashing));
        assert!(
            (profile_base(&p) - 144.0).abs() < 1e-3,
            "99 + 45 tempering = 144"
        );
        assert!((w.block_base - 49.5).abs() < 1e-3);
        let mut lo = Loadout::default();
        install_weapon(&mut lo, w, 10);
        assert!((lo.swing_interval().as_secs_f32() - 0.333333).abs() < 1e-4);
        assert!((lo.neutral_interval().as_secs_f32() - 0.633333).abs() < 1e-4);
        // The dagger's charge plateau is (0.315, 0.350] s and pays maxF 0.325
        // (combat-spec 02 §2.3); its combo factor is the shipped 0.54 (02 §4.2).
        let cp = lo.charge_params();
        assert!((cp.plateau_start_time(1.0) - 0.315).abs() < 1e-3);
        assert!((cp.decay_start_time(1.0) - 0.350).abs() < 1e-3);
        assert!((cp.max_damage_factor - 0.325).abs() < 1e-4);
        assert!((cp.combo_damage_factor - 0.54).abs() < 1e-4);
        // No shield, so the weapon is the blocking item, at its TEMPERED block value:
        // tempering.json `levels[9].protection` = 72.0 for tempering 10 (not the
        // untempered blockBase 49.5).
        assert_eq!(lo.block_rating, 72.0);
        // Untempered = the shipped quality-0 cell exactly.
        assert!((profile_base(&weapon_profile(w, 0)) - 99.0).abs() < 1e-3);
    }

    /// 03-D3: the blocking item is the shield if one is equipped, otherwise the
    /// weapon — never the two summed — at its TEMPERED block value, ceiled.
    /// Expected values are the shipped `tempering.json` rows and `blockBase`.
    #[test]
    fn the_blocking_item_is_the_shield_else_the_weapon_never_both() {
        const STEEL_LONGSWORD: &str = "68577fab-83f5-4bd1-983c-f396963ac14b"; // blockBase 115.5
        const DAEDRIC_SHIELD: &str = "fc5ef036-e045-4920-b95f-b32067b00163"; // blockBase 300
        let sword = gamedata::weapon(STEEL_LONGSWORD).unwrap();
        let shield = gamedata::shield(DAEDRIC_SHIELD).unwrap();

        // Sword and board: the shield alone, T10 → 450 (not 450 + the sword's 116).
        let mut sb = Loadout::default();
        install_shield(&mut sb, shield, 10);
        install_weapon(&mut sb, sword, 10);
        assert_eq!(sb.block_rating, 450.0);
        assert_eq!(sb.blocking_item_boost(), 1.0);
        // Untempered, the shield's own blockBase.
        let mut sb0 = Loadout::default();
        install_shield(&mut sb0, shield, 0);
        install_weapon(&mut sb0, sword, 10);
        assert_eq!(sb0.block_rating, 300.0);
        // Tempering 5 reads row 4 (345), tempering 11+ clamps to row 9.
        assert_eq!(blocking_item_rating(DAEDRIC_SHIELD, 300.0, 5), 345.0);
        assert_eq!(blocking_item_rating(DAEDRIC_SHIELD, 300.0, 12), 450.0);

        // Two-handed: the sword blocks, untempered blockBase 115.5 ceiled to 116.
        let mut two = Loadout::default();
        install_weapon(&mut two, sword, 0);
        assert_eq!(two.block_rating, 116.0);

        // The T1 fixture items (blades-capture capture-tests.md §1).
        assert_eq!(
            blocking_item_rating("905ee635-200e-445a-89de-db5ecbb17989", 148.5, 10),
            216.0
        );
        assert_eq!(
            blocking_item_rating("aa4ffedf-ad74-4aa1-bd82-18a041100f79", 247.5, 10),
            360.0
        );
        assert_eq!(
            blocking_item_rating("28000fc8-4208-4036-90d4-5e698b680d96", 147.0, 0),
            147.0
        );
    }

    /// The generated temper table covers the weapon and shield templates, and never
    /// LOWERS an item below its untempered `blockBase` (row 0 is tempering level 1).
    #[test]
    fn the_temper_table_is_consistent_with_the_templates() {
        use super::super::block_temper::{BLOCK_TEMPER, tempered_block_value};
        assert!(
            BLOCK_TEMPER.windows(2).all(|w| w[0].0 < w[1].0),
            "sorted for binary search"
        );
        let mut covered = 0;
        for w in gamedata::WEAPONS.iter() {
            if let Some(v1) = tempered_block_value(w.uuid, 1) {
                covered += 1;
                assert!(
                    v1 >= w.block_base,
                    "{}: T1 {v1} < blockBase {}",
                    w.name,
                    w.block_base
                );
                assert!(
                    tempered_block_value(w.uuid, 10).unwrap() >= v1,
                    "{}",
                    w.name
                );
            }
            assert_eq!(
                tempered_block_value(w.uuid, 0),
                None,
                "level 0 is the template"
            );
        }
        for sh in gamedata::SHIELDS.iter() {
            if let Some(v1) = tempered_block_value(sh.uuid, 1) {
                covered += 1;
                assert!(
                    v1 >= sh.block_base,
                    "{}: T1 {v1} < blockBase {}",
                    sh.name,
                    sh.block_base
                );
            }
        }
        assert_eq!(covered, BLOCK_TEMPER.len());
        assert_eq!(
            covered,
            332 + 46,
            "332 weapon and 46 shield templates carry a temper table"
        );
    }

    #[test]
    fn starter_resolves_a_real_item() {
        let s = starter();
        assert!(
            s.weapon_template.is_some(),
            "starter uses a shipped template"
        );
        assert_eq!(s.weapon.weight, Some(tables::Weight::Light));
        // Glass Dagger 72.0 + tempering-4 bonus 9.0.
        let base: f32 = s.weapon.base_by_type.iter().map(|(_, v)| *v).sum();
        assert!((base - 81.0).abs() < 1e-3, "starter base {base}");
        // The Chaurus Shield alone (blockBase 240, untempered). The dagger's 36 is NOT
        // added: the shield, when equipped, is the one blocking item (03-D3).
        assert_eq!(
            s.block_rating, 240.0,
            "starter block rating {}",
            s.block_rating
        );
        assert!(s.has_shield);
        assert_eq!(s.enchants, vec![(DamageType::Shock, 3)]);
    }

    #[test]
    fn parses_equipped_abilities_by_value_with_levels() {
        let equipped = json!({ "0": "aaaaaaaa-0000-0000-0000-000000000001", "1": "bbbbbbbb-0000-0000-0000-000000000002" });
        let levels = json!({ "aaaaaaaa-0000-0000-0000-000000000001": 3 });
        let abilities = parse_equipped_abilities(&equipped, &levels);
        assert_eq!(abilities.len(), 2);
        let a = abilities
            .iter()
            .find(|a| a.instance_uuid.starts_with("aaaa"))
            .unwrap();
        let b = abilities
            .iter()
            .find(|a| a.instance_uuid.starts_with("bbbb"))
            .unwrap();
        assert_eq!(a.level, 3);
        assert_eq!(b.level, 1, "missing level defaults to 1");
    }

    /// A rank above the ability's shipped `maximum_level` is clamped.
    #[test]
    fn ability_level_is_clamped_to_the_shipped_maximum() {
        let equipped = json!({ "0": gamedata::ids::FIREBALL });
        let levels = json!({ gamedata::ids::FIREBALL: 250 });
        let a = parse_equipped_abilities(&equipped, &levels);
        let max = gamedata::ability(gamedata::ids::FIREBALL)
            .unwrap()
            .maximum_level as u8;
        assert_eq!(a[0].level, max);
    }

    #[test]
    fn empty_abilities_value_is_safe() {
        assert!(parse_equipped_abilities(&Value::Null, &Value::Null).is_empty());
    }
}

#[cfg(test)]
mod two_handed_tests {

    /// THE ARTIFACT BUG: every artifact was a stat-stick.
    ///
    /// Artifact effects live on the item TEMPLATE's `mandatory_properties`, not on the
    /// item instance's `properties.ENCHANTING` — and captured artifact instances carry
    /// `properties: null` outright, while ordinary items carry an ENCHANTING array. The
    /// generated table dropped the template field entirely, so all 24 artifacts arrived
    /// with zero properties and `apply_enchant` ran zero times for them.
    ///
    /// Dawnbreaker is the sharpest case: it carries the SAME EDIR family that was just
    /// fixed on the spell path, so fixing EDIR did not fix Dawnbreaker — the property
    /// never arrived to be piercing with.
    #[test]
    fn dawnbreaker_delivers_its_template_properties() {
        const DAWNBREAKER: &str = "ca1e2d0f-b902-4c82-b8d6-e82b83dcc9e0";
        let props = super::super::gamedata::mandatory_properties(DAWNBREAKER);
        assert!(
            !props.is_empty(),
            "Dawnbreaker's template properties must reach the generated table"
        );
        let mut lo = Loadout::default();
        for (id, tier) in props {
            if let Ok(u) = uuid::Uuid::parse_str(id) {
                super::apply_enchant(&mut lo, &u, *tier);
            }
        }
        assert!(
            lo.elem_resist_piercing_rating > 0.0,
            "Dawnbreaker carries the EDIR family — it must pierce, got {}",
            lo.elem_resist_piercing_rating
        );
        assert!(
            lo.enchants.iter().any(|(t, _)| *t == DamageType::Fire),
            "and its fire damage must land: {:?}",
            lo.enchants
        );
    }

    /// Dragon's Blight ships 4961 armour piercing — a real PvP number, silently lost.
    #[test]
    fn dragons_blight_delivers_its_armour_piercing() {
        const DRAGONS_BLIGHT: &str = "515450b1-ab21-4cbf-a8ed-c4e0e51df4c0";
        let mut lo = Loadout::default();
        for (id, tier) in super::super::gamedata::mandatory_properties(DRAGONS_BLIGHT) {
            if let Ok(u) = uuid::Uuid::parse_str(id) {
                super::apply_enchant(&mut lo, &u, *tier);
            }
        }
        assert!(
            lo.armor_piercing_rating > 0.0,
            "Dragon's Blight must pierce armour, got {}",
            lo.armor_piercing_rating
        );
    }

    /// Ebony Mail's "Does {0} poison damage per second." must reach the loadout as a
    /// continuous 9.4/s poison. Its template carries four properties: Fortify Poison
    /// t6, Physical Opportunist t6, Continuous Poison Damage t0 and the smoke VFX t0.
    /// The continuous one used to fall through `apply_enchant`'s `_ => {}`.
    #[test]
    fn ebony_mail_delivers_its_continuous_poison() {
        const EBONY_MAIL: &str = "def810af-e9f5-4e23-9247-1edf391d82e1";
        let mut lo = Loadout::default();
        for (id, tier) in super::super::gamedata::mandatory_properties(EBONY_MAIL) {
            if let Ok(u) = uuid::Uuid::parse_str(id) {
                super::apply_enchant(&mut lo, &u, *tier);
            }
        }
        assert_eq!(lo.continuous_damage, vec![(DamageType::Poison, 9.4)]);
        // The other properties still arrive: this adds an arm and removes none.
        assert!(
            lo.opportunist_physical > 0.0,
            "Physical Opportunist must still load"
        );
    }

    /// Controls. Rimelink carries the frost version of the same logic class. The
    /// Templar asset can never match a player, and no ordinary item or other artifact
    /// may pick up continuous damage from this arm.
    #[test]
    fn continuous_damage_is_limited_to_its_two_assets() {
        const RIMELINK_FAMILY: &str = "59144365-ceb5-47a0-8f48-6eceecb15d2c";
        const TEMPLAR_FAMILY: &str = "52f60d1a-c6e4-405a-9420-7212ba228e3c";
        let mut lo = Loadout::default();
        super::apply_enchant(&mut lo, &uuid::Uuid::parse_str(RIMELINK_FAMILY).unwrap(), 0);
        assert_eq!(lo.continuous_damage, vec![(DamageType::Frost, 7.93)]);

        let mut lo = Loadout::default();
        super::apply_enchant(&mut lo, &uuid::Uuid::parse_str(TEMPLAR_FAMILY).unwrap(), 0);
        assert!(
            lo.continuous_damage.is_empty(),
            "Templar only hits undead enemies"
        );

        let carriers: Vec<&str> = super::super::gamedata::ARMORS
            .iter()
            .map(|a| a.uuid)
            .chain(super::super::gamedata::WEAPONS.iter().map(|w| w.uuid))
            .filter(|t| {
                let mut lo = Loadout::default();
                for (id, tier) in super::super::gamedata::mandatory_properties(t) {
                    if let Ok(u) = uuid::Uuid::parse_str(id) {
                        super::apply_enchant(&mut lo, &u, *tier);
                    }
                }
                !lo.continuous_damage.is_empty()
            })
            .collect();
        assert_eq!(
            carriers,
            vec![
                "def810af-e9f5-4e23-9247-1edf391d82e1",
                "8a69bdb2-d179-4f2d-984a-322f9397aedf"
            ],
            "only Ebony Mail and Rimelink carry continuous damage"
        );
    }

    /// An ordinary, non-artifact template must carry NOTHING here — otherwise the new
    /// path is handing out free stats across the board rather than fixing artifacts.
    #[test]
    fn an_ordinary_item_has_no_mandatory_properties() {
        let ordinary = super::super::gamedata::ARMORS
            .iter()
            .find(|a| a.mandatory_properties.is_empty())
            .expect("most armours carry none");
        assert!(super::super::gamedata::mandatory_properties(ordinary.uuid).is_empty());
    }

    use super::*;

    /// Steel Longsword: 132.0 one-handed, 151.8 two-handed (1.15x).
    const STEEL_LONGSWORD: &str = "68577fab-83f5-4bd1-983c-f396963ac14b";
    /// Lich Sword ships `base_two_handed_damage: 0.0` — a value that must NOT be
    /// taken literally.
    const LICH_SWORD: &str = "474165c0-7657-48ee-ab54-aa443f5c009e";

    fn base_of(lo: &Loadout) -> f32 {
        lo.weapon.base_by_type.iter().map(|(_, v)| *v).sum()
    }

    fn with_weapon(uuid: &str, has_shield: bool) -> Loadout {
        let mut lo = Loadout {
            level: 30,
            status_dur_mult: 1.0,
            shield_optimal_block_boost: 1.0,
            weapon_optimal_block_boost: 1.0,
            ..Default::default()
        };
        lo.has_shield = has_shield; // handedness, before the weapon goes on
        let w = gamedata::weapon(uuid).expect("template must resolve");
        install_weapon(&mut lo, w, 0);
        lo
    }

    /// Every shipped template carries a two-handed base damage and nothing read it,
    /// so a two-handed wielder swung at the one-handed number. 129 of 370 templates
    /// set it 1.15x higher.
    #[test]
    fn a_weapon_without_a_shield_uses_the_two_handed_base() {
        let two = base_of(&with_weapon(STEEL_LONGSWORD, false));
        assert!(
            (two - 151.8).abs() < 0.01,
            "Steel Longsword two-handed ships 151.8, got {two}",
        );
    }

    /// The control. Same weapon, shield equipped, must be unchanged at 132.0 — a
    /// change that simply raised all weapon damage would pass the test above and
    /// fail this one.
    #[test]
    fn the_same_weapon_with_a_shield_is_unchanged() {
        let one = base_of(&with_weapon(STEEL_LONGSWORD, true));
        assert!(
            (one - 132.0).abs() < 0.01,
            "Steel Longsword one-handed ships 132.0, got {one}",
        );
    }

    /// Three templates ship `base_two_handed_damage: 0.0`. Believing that would make
    /// them deal nothing at all.
    #[test]
    fn a_zero_two_handed_value_falls_back_rather_than_disarming_the_weapon() {
        let two = base_of(&with_weapon(LICH_SWORD, false));
        assert!(
            two > 0.0,
            "Lich Sword ships 0.0 two-handed; a literal reading disarms it (got {two})",
        );
        assert!(
            (two - 7.0).abs() < 0.01,
            "it should fall back to the one-handed 7.0, got {two}",
        );
    }

    /// The starter carries a Chaurus Shield, so it is one-handed, and its damage is
    /// the one-handed figure.
    ///
    /// **This test does NOT pin the ordering inside `starter()`, though I first
    /// claimed it did.** Red-proofing showed why: the starter's Glass Dagger ships
    /// `base_damage` 72.0 and `base_two_handed_damage` 72.0 — identical — so the
    /// starter is insensitive to which way round the shield and weapon go in, and
    /// reverting that ordering leaves this test green. The ordering is guarded by
    /// the comment in `starter()` and by `the_same_weapon_with_a_shield_is_unchanged`,
    /// which uses a weapon whose two figures actually differ.
    #[test]
    fn the_starter_loadout_is_one_handed() {
        let lo = starter();
        assert!(lo.has_shield, "the starter carries a shield");
        let dagger_one_handed = 72.0 + tables::tempering_bonus(tables::Weight::Light, 4);
        let got = base_of(&lo);
        assert!(
            (got - dagger_one_handed).abs() < 0.01,
            "starter must stay one-handed at {dagger_one_handed}, got {got}",
        );
        // Why this cannot detect an ordering regression — asserted, not just claimed.
        let w = gamedata::weapon(STARTER_WEAPON).unwrap();
        assert_eq!(
            w.base_damage, w.base_two_handed_damage,
            "if the starter weapon ever ships differing figures this becomes an \
             ordering guard, and the note above is then out of date",
        );
    }
}

/// D4 (combat-spec ch. 07 / ch. 10 §0.1): perks come from the LEARNED abilities.
#[cfg(test)]
mod learned_perk_tests {
    use super::super::damage::{DamageModel, RetailDamageModel};
    use super::super::state::{ActiveSide, DamageSource, Fighter};
    use super::*;
    use blades_lib::user_data::{
        Backpack, Item, ItemPropertiesAll, ItemSingleProperty, SingleEquippedItem, Treasury,
    };
    use serde_json::json;
    use std::time::Instant;

    const SCOUT: &str = "11ebd583-fc0c-44f0-8dbf-5c7207526064";
    /// `ScoutBonusRanks` — a Necklace grading affix that raises Scout.
    const SCOUT_BONUS_RANKS: &str = "33f0477b-704c-48a3-a4f1-6ab1a9a1916b";
    const AUGMENTED_SHOCK: &str = "3c0510d4-84ef-40b6-b0f4-2b096ae89860";
    const ENCHANTMENT_SYNERGY: &str = "780b82d1-a371-4454-baea-e18389f315e5";
    const WEAPON_SHOCK: &str = "139024a7-3965-4e90-a4c1-60e3d7ca3133";
    const FORTIFY_SHOCK: &str = "848e02b4-32ae-4e1b-809c-83bca039542a";

    fn inventory(items: Vec<Item>) -> CompleteInventory {
        let mut lo = blades_lib::user_data::Loadout::default();
        for (i, item) in items.into_iter().enumerate() {
            let slot = Uuid::from_u128(1000 + i as u128);
            lo.equipped_items.0.insert(
                slot,
                SingleEquippedItem {
                    id: Uuid::from_u128(2000 + i as u128),
                    slot,
                    item,
                },
            );
        }
        CompleteInventory {
            backpack: Backpack::default(),
            loadout: lo,
            treasury: Treasury::default(),
            overflow_treasury: Treasury::default(),
            backpack_version: 1,
            treasury_version: 0,
        }
    }

    fn character(equipped: Value, learned: Value) -> CompleteCharacter {
        CompleteCharacter {
            level: 50,
            equipped_abilities: equipped,
            abilities: learned,
            ..Default::default()
        }
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-3
    }

    fn report284_goober_loadout() -> Loadout {
        let fixture: Value =
            serde_json::from_str(include_str!("testdata/report284_goober_character.json"))
                .expect("report #284 fixture JSON");
        let character: CompleteCharacter =
            serde_json::from_value(fixture["character"].clone()).expect("fixture character");
        let loadout: blades_lib::user_data::Loadout =
            serde_json::from_value(fixture["loadout"].clone()).expect("fixture loadout");
        let inventory = CompleteInventory {
            backpack: Backpack::default(),
            loadout,
            treasury: Treasury::default(),
            overflow_treasury: Treasury::default(),
            backpack_version: 1,
            treasury_version: 0,
        };
        let mut lo = from_character(&character, &inventory);
        if let Some(customization) = fixture
            .get("data")
            .and_then(|data| data.get("customization"))
            .or_else(|| fixture.get("customization"))
        {
            apply_racial_innates_from_customization(&mut lo, customization);
        }
        lo
    }

    #[test]
    fn report284_goober_fixture_defensive_resistance_sources() {
        let lo = report284_goober_loadout();
        let rating = |ty| {
            lo.resistances
                .iter()
                .filter(|(got, _)| *got == ty)
                .map(|(_, v)| *v)
                .sum::<f32>()
        };

        assert_eq!(lo.display_name, "Huge Goober");
        assert_eq!(lo.level, 74);
        assert!(
            lo.innate_base_resistances.is_empty(),
            "the report fixture contains no customization/CharacterUID blob, so it cannot prove race"
        );
        assert!(
            close(rating(DamageType::Fire), 0.0),
            "no equipped Resist Fire enchant"
        );
        assert!(
            close(rating(DamageType::Frost), 30.97548),
            "Material Resist Frost x the TEMPERED piece ratings (#536): \
             0.0667 x (Stalhrim Helmet t9 162.0 + Dwarven Mail Armor t10 302.4)"
        );
        assert!(
            close(rating(DamageType::Shock), 0.0),
            "no equipped Resist Shock enchant"
        );
        let spell_only = rating(DamageType::None);
        assert!(
            close(spell_only, 42.0),
            "the active loadout's Resist Spells enchant is parsed as spell-only resistance, got {spell_only}"
        );
    }

    fn item_with_enchants(template: Uuid, enchants: &[(&str, u64)]) -> Item {
        Item {
            item_template_id: template,
            tempering_level: 0,
            durability: 75.0,
            grade: None,
            arcane_tier: None,
            properties: ItemPropertiesAll {
                enchanting: enchants
                    .iter()
                    .map(|(id, tier)| ItemSingleProperty {
                        id: Uuid::parse_str(id).unwrap(),
                        tier: *tier,
                    })
                    .collect(),
                grading: vec![],
            },
        }
    }

    /// A REAL prod row (`characters.character`, read-only SELECT, 2026-09-25): the
    /// `equippedAbilities` object keyed "0".."5" holds three spells and three
    /// maneuvers, and every perk the character owns is only in the learned
    /// `abilities` map. Before the fix this character resolved NO perk at all.
    ///
    /// Expected magnitudes are literals from the shipped rank tables
    /// (`abilities_full.json ranks[].bonusValue`), not values computed by the code
    /// under test.
    #[test]
    fn a_prod_shaped_character_gets_its_learned_perks() {
        let equipped = json!({
            "0": "c4b48518-e847-4f3d-81a2-2856bdb4ed98",
            "1": "91078132-ef5c-492a-97f2-ac69be5140a8",
            "2": "65ede044-d68a-4b2b-8f0c-02075ad133cc",
            "3": "be56c560-a4ba-47ad-8513-f24c342ca594",
            "4": "e685e88f-34e7-4fdc-bacd-618763078d65",
            "5": "7f78d342-f346-4210-9f62-01a540687bb3"
        });
        let learned = json!({
            "09aa3390-8f42-4cd5-a88c-5c94d5e1dd29": 2,
            "11ebd583-fc0c-44f0-8dbf-5c7207526064": 1,
            "1e7f0dd6-6015-4f65-b811-3246e407e330": 1,
            "3dcb91c5-2279-4003-b6a6-53eac6fb86c8": 1,
            "3f575c09-ca6d-40a8-977b-b2c5d44d1b5c": 1,
            "4be1d681-c35d-4540-b255-c2910ac80664": 1,
            "4e760726-b012-4b25-bc92-0cd6312d6601": 1,
            "64a6a981-0dc8-4fc1-b043-a75d052b00f5": 1,
            "65ede044-d68a-4b2b-8f0c-02075ad133cc": 1,
            "66faf7c6-426c-4689-99e6-ccdd25b9bc11": 1,
            "69ffa3fd-deb7-4824-bab6-ac6450f19676": 1,
            "780b82d1-a371-4454-baea-e18389f315e5": 1,
            "788aa75e-4796-4d57-bbab-b1b901623f16": 1,
            "7f0c9202-2130-4376-aa17-890c25040e7b": 7,
            "7f78d342-f346-4210-9f62-01a540687bb3": 1,
            "91078132-ef5c-492a-97f2-ac69be5140a8": 3,
            "a901ed60-c546-484c-aec3-0b221847360e": 3,
            "be56c560-a4ba-47ad-8513-f24c342ca594": 1,
            "c4b48518-e847-4f3d-81a2-2856bdb4ed98": 1,
            "ce6b63e9-9f18-49c4-aee0-51f7985f9892": 1,
            "cfee0b02-6d91-4d34-869c-a7e54329060d": 1,
            "d6d7ad89-0c41-410f-8a19-c4850ab9fe4f": 1,
            "e0b549c8-a686-49d4-a800-4661fff73e1d": 1,
            "e685e88f-34e7-4fdc-bacd-618763078d65": 1,
            "f9a2373b-a84f-4716-90ce-165baa2dd6ed": 1
        });
        let lo = from_character(&character(equipped, learned), &inventory(vec![]));

        // Control: the equip slots genuinely hold no perk, so the old source
        // (`lo.abilities`) resolves to nothing — this is the prod defect.
        assert_eq!(lo.abilities.len(), 6);
        assert!(lo.abilities.iter().all(|a| a.tag != AbilityTag::Perk));
        assert!(super::super::perks::PerkBonuses::resolve(&lo.abilities, true).is_empty());

        let p = &lo.perks;
        assert!(
            close(p.healing_surge, 9.6),
            "HealingSurge r2 = 9.6, got {}",
            p.healing_surge
        );
        assert!(
            close(p.weapon_bonus(Some(tables::Weight::Light)), 3.43),
            "Scout r1"
        );
        assert!(
            close(p.weapon_bonus(Some(tables::Weight::Versatile)), 4.22),
            "Armsman r1"
        );
        assert!(
            close(p.weapon_bonus(Some(tables::Weight::Heavy)), 6.74),
            "Barbarian r1"
        );
        assert!(
            close(p.element_bonus(DamageType::Poison), 9.0),
            "AugmentedPoison r1"
        );
        assert!(
            close(p.elemental_block_rating, 32.5),
            "ElementalProtection r1"
        );
        assert!(close(p.enchantment_synergy, 0.07), "EnchantmentSynergy r1");
        assert!(close(p.mettle, 0.20), "Mettle r1");
        assert!(close(p.combat_focus, 8.78), "CombatFocus r1");
        // Matching Set is learned but this fixture wears no armour, so it pays 0.
        assert_eq!(p.matching_set_armor, 0.0);
        // Not learned by this character: must stay zero.
        assert_eq!(p.max_power, 0.0, "MaximumPower is not in the learned map");
        assert_eq!(
            p.conservationist, 0.0,
            "Conservationist is not in the learned map"
        );
    }

    // ---- Report #707: Synergy across gauntlets, ring 1, ring 2 and necklace ----
    //
    // Expected values are the shipped `_xValueByTier` literals
    // (`property_logic_static.json`) times `1 + Σ Fortify Primary (primaries only) + S`,
    // never values read back from the code under test.

    const PDOC: &str = "1d85511d-66bf-46ad-87b5-bd7a115afafd";
    const EDOC: &str = "2e56b620-15ce-4db2-9eef-2faf139f6185";
    const EDIR: &str = "98757a01-33b8-40ea-bb45-6acd89811ae3";
    const PDIA: &str = "59c3b082-e57a-4243-ace5-9b55475e9b17";
    const PHYS_ADRENALINE: &str = "8fd72d41-3e82-4865-b49e-b576b8384aa9";
    const PHYS_MERCY: &str = "10f57d40-98e9-4181-972b-d654f81afc27";
    const ABSORB_HEALTH: &str = "cc432e27-813c-4afa-a3df-d587cfd550d2";
    const ABSORB_MAGICKA: &str = "94aa3774-cd7e-400c-9d17-a4652fb88a93";
    const FORTIFY_PRIMARY_707: &str = "64a15ab5-f7be-42be-ad25-4a136a4ec62a";
    const EXTEND_STATUSES: &str = "be17fe64-c8f9-47e1-8803-49227119c2b3";
    const FIRE_REVENGE: &str = "d1e286a7-7c90-4e1b-aaaa-fa04b607e698";
    const CONJURERS_GLOVES: &str = "b7720f92-6838-4b9d-ab4a-37c5fd0ce724";

    /// Gauntlets, ring 1, ring 2, necklace — each a distinct item instance.
    fn jewellery(pieces: &[&[(&str, u64)]], synergy_rank: u64) -> Loadout {
        let items = pieces
            .iter()
            .enumerate()
            .map(|(i, e)| item_with_enchants(Uuid::from_u128(9100 + i as u128), e))
            .collect();
        let learned = if synergy_rank > 0 {
            json!({ ENCHANTMENT_SYNERGY: synergy_rank })
        } else {
            json!({})
        };
        from_character(&character(Value::Null, learned), &inventory(items))
    }

    #[test]
    fn report_707_two_pieces_of_different_tiers_group_and_both_get_synergy() {
        // Gauntlets PDOC T10 (25.2) + ring PDOC T6 (18.0), rank 7 (25 %).
        let lo = jewellery(&[&[(PDOC, 10)], &[(PDOC, 6)]], 7);
        assert!(close(lo.opportunist_physical, (25.2 + 18.0) * 1.25));
    }

    #[test]
    fn report_707_three_and_four_pieces_get_the_same_flat_bonus() {
        // Three EDOC (gauntlets + both rings) and four EDIR (all four slots), rank 2.
        let lo3 = jewellery(&[&[(EDOC, 10)], &[(EDOC, 10)], &[(EDOC, 10)]], 2);
        assert!(close(lo3.opportunist_elemental, 3.0 * 10.08 * 1.10));
        let lo4 = jewellery(
            &[&[(EDIR, 10)], &[(EDIR, 10)], &[(EDIR, 10)], &[(EDIR, 10)]],
            2,
        );
        assert!(close(lo4.elem_resist_piercing_rating, 4.0 * 5.04 * 1.10));
    }

    #[test]
    fn report_707_a_lone_enchantment_gets_no_synergy() {
        // One PDIA on the necklace, a Fire Revenge (necklace-only primary) beside
        // a ring with something else: neither has a twin, so both stay raw.
        let lo = jewellery(&[&[(FIRE_REVENGE, 10), (PDIA, 10)], &[(PDOC, 10)]], 7);
        assert!(close(lo.armor_piercing_rating, 126.0));
        assert!(close(lo.opportunist_physical, 25.2));
        assert_eq!(lo.revenge, vec![(DamageType::Fire, 43.68)]);
    }

    #[test]
    fn report_707_related_but_different_enchantments_do_not_match() {
        // Physical Adrenaline (gauntlets) and Physical Mercy (necklace) share a curve
        // but are different properties; PDOC and EDOC likewise.
        let lo = jewellery(
            &[
                &[(PHYS_ADRENALINE, 10), (PDOC, 10)],
                &[(PHYS_MERCY, 10), (EDOC, 10)],
            ],
            7,
        );
        assert!(close(lo.adrenaline_physical, 25.2));
        assert!(close(lo.mercy_physical, 25.2));
        assert!(close(lo.opportunist_physical, 25.2));
        assert!(close(lo.opportunist_elemental, 10.08));
    }

    #[test]
    fn report_707_absorb_adds_fortify_primary_and_synergy_per_piece() {
        // Gauntlets Absorb Health T10 + ring Absorb Health T10 with Fortify Primary
        // on the ring, rank 7. Light column 3.17, heavy column 5.27 (#706 example K).
        let lo = jewellery(
            &[
                &[(ABSORB_HEALTH, 10)],
                &[(ABSORB_HEALTH, 10), (FORTIFY_PRIMARY_707, 10)],
            ],
            7,
        );
        assert_eq!(lo.absorb.len(), 2, "two separate Absorb instances");
        let lights: Vec<f32> = lo.absorb.iter().map(|a| a.by_weight[0]).collect();
        assert!(close(lights[0] + lights[1], 3.17 * 1.25 + 3.17 * 1.40));
        assert!(lights.iter().any(|v| close(*v, 3.17 * 1.40)));
    }

    #[test]
    fn report_707_a_secondary_is_not_raised_by_fortify_primary() {
        // Extend Elemental Statuses on both rings, Fortify Primary on one, rank 7:
        // 2 x 0.15 x 1.25 — Fortify Primary raises primaries only.
        let lo = jewellery(
            &[
                &[(EXTEND_STATUSES, 10), (FORTIFY_PRIMARY_707, 10)],
                &[(EXTEND_STATUSES, 10)],
            ],
            7,
        );
        assert!(close(lo.status_extend, 2.0 * 0.15 * 1.25));
    }

    #[test]
    fn report_707_an_artifact_gauntlet_matches_an_ordinary_ring() {
        // Conjurer's Gloves carry Absorb Magicka T10 and PDOC T10 on the TEMPLATE; a
        // ring with the same two properties makes both pairs stack.
        let gloves = item_with_enchants(Uuid::parse_str(CONJURERS_GLOVES).unwrap(), &[]);
        let ring = item_with_enchants(Uuid::from_u128(9200), &[(ABSORB_MAGICKA, 10), (PDOC, 10)]);
        let lo = from_character(
            &character(Value::Null, json!({ ENCHANTMENT_SYNERGY: 7 })),
            &inventory(vec![gloves, ring]),
        );
        assert!(close(lo.opportunist_physical, 2.0 * 25.2 * 1.25));
        let magicka: f32 = lo
            .absorb
            .iter()
            .filter(|a| a.stat == DamageType::Magicka)
            .map(|a| a.by_weight[0])
            .sum();
        assert!(close(magicka, 2.0 * 9.5 * 1.25), "got {magicka}");
    }

    #[test]
    fn report_707_no_synergy_perk_no_bonus() {
        let lo = jewellery(&[&[(PDOC, 10)], &[(PDOC, 10)]], 0);
        assert!(close(lo.opportunist_physical, 50.4));
    }

    /// Report #705: a necklace's Enchantment Synergy bonus ranks depend on the
    /// necklace TEMPLATE's tier. `FloorToInt((_tier - _bonusRanksOffset) / 3) +
    /// xValueByTier[tier]` (`AbilityBonusRanksBonusInstance$$InitializeData
    /// @0x1E827CC`): a tier-6 Gold Sapphire Necklace with the tier-2 affix grants
    /// (6 - 1) / 3 + 2 = 3, so learned rank 2 becomes rank 5 (19%), not the 7 (25%)
    /// the tier-10 constant gave. The tier-10 Ebony Faerite Necklace still grants 5.
    #[test]
    fn synergy_necklace_ranks_follow_the_necklace_template_tier() {
        const SYNERGY_BONUS_RANKS: &str = "7ed4d49b-5053-4a5d-bbac-b32a96871a85";
        const GOLD_SAPPHIRE_NECKLACE: &str = "36c43eae-867b-44e6-a45e-5065c4f86002"; // tier 6
        const GOLD_EMERALD_NECKLACE: &str = "9e0714d7-2a10-406d-a3eb-9b8ca95e14ad"; // tier 7
        const EBONY_FAERITE_NECKLACE: &str = "54a7fc91-93e7-4908-a29a-0667d0b07179"; // tier 10
        let synergy_with = |necklace: &str, affix_tier: u64| {
            let mut item = item_with_enchants(Uuid::parse_str(necklace).unwrap(), &[]);
            item.properties.grading = vec![ItemSingleProperty {
                id: Uuid::parse_str(SYNERGY_BONUS_RANKS).unwrap(),
                tier: affix_tier,
            }];
            from_character(
                &character(Value::Null, json!({ ENCHANTMENT_SYNERGY: 2 })),
                &inventory(vec![item]),
            )
            .perks
            .enchantment_synergy
        };
        // Literals from the shipped rank table: r4 0.16, r5 0.19, r6 0.22, r7 0.25.
        let gold_sapphire = synergy_with(GOLD_SAPPHIRE_NECKLACE, 2);
        assert!(
            close(gold_sapphire, 0.19),
            "tier-6 necklace: rank 2+3 = 5, got {gold_sapphire}"
        );
        let gold_sapphire_t1 = synergy_with(GOLD_SAPPHIRE_NECKLACE, 1);
        assert!(
            close(gold_sapphire_t1, 0.16),
            "tier-6, affix 1: 2+2 = 4, got {gold_sapphire_t1}"
        );
        let gold_emerald = synergy_with(GOLD_EMERALD_NECKLACE, 2);
        assert!(
            close(gold_emerald, 0.22),
            "tier-7: rank 2+(6/3+2) = 6, got {gold_emerald}"
        );
        // control: the tier-10 necklace keeps the +5 the owner's menu showed on rings.
        let ebony = synergy_with(EBONY_FAERITE_NECKLACE, 2);
        assert!(close(ebony, 0.25), "tier-10 necklace: 2+5 = 7, got {ebony}");
    }

    #[test]
    fn enchantment_synergy_matches_oracle_v4_stacked_fortify_scope() {
        let weapon = item_with_enchants(
            Uuid::parse_str(gamedata::ids::DRAGONBONE_DAGGER).unwrap(),
            &[(WEAPON_SHOCK, 10)],
        );
        let fortify_piece =
            |n: u128| item_with_enchants(Uuid::from_u128(9000 + n), &[(FORTIFY_SHOCK, 10)]);
        let learned = json!({
            AUGMENTED_SHOCK: 5,
            ENCHANTMENT_SYNERGY: 7,
        });
        let lo = from_character(
            &character(Value::Null, learned.clone()),
            &inventory(vec![
                weapon,
                fortify_piece(1),
                fortify_piece(2),
                fortify_piece(3),
            ]),
        );

        assert!(close(lo.perks.enchantment_synergy, 0.25), "Synergy rank 7");
        assert_eq!(lo.enchants, vec![(DamageType::Shock, 10)]);
        let fortify_total: f32 = lo
            .element_fortify
            .iter()
            .filter(|(ty, _)| *ty == DamageType::Shock)
            .map(|(_, v)| *v)
            .sum();
        assert!(
            close(fortify_total, 3.0 * 9.66 * 1.25),
            "three stacked Fortify Shock properties get +25%, got {fortify_total}",
        );

        let target = Fighter::new(
            1,
            565,
            Loadout {
                level: 100,
                ..Default::default()
            },
            Instant::now(),
        );
        let hit = RetailDamageModel.resolve_attack(
            &lo,
            &target,
            DamageSource::Attack,
            ActiveSide::Right,
            1.0,
            0,
            Instant::now(),
        );
        let shock: f32 = hit
            .components
            .iter()
            .filter(|(ty, _)| *ty == DamageType::Shock)
            .map(|(_, v)| *v)
            .sum();
        let want = 48.31 + 15.19 + (3.0 * 9.66 * 1.25);
        assert!(
            close(shock, want),
            "oracle v4 D1 Shock should be the spec value {want}, got {shock}",
        );

        let single_weapon = item_with_enchants(
            Uuid::parse_str(gamedata::ids::DRAGONBONE_DAGGER).unwrap(),
            &[(WEAPON_SHOCK, 10)],
        );
        let control = from_character(
            &character(Value::Null, learned),
            &inventory(vec![single_weapon]),
        );
        let control_hit = RetailDamageModel.resolve_attack(
            &control,
            &target,
            DamageSource::Attack,
            ActiveSide::Right,
            1.0,
            0,
            Instant::now(),
        );
        let control_shock: f32 = control_hit
            .components
            .iter()
            .filter(|(ty, _)| *ty == DamageType::Shock)
            .map(|(_, v)| *v)
            .sum();
        assert!(
            close(control_shock, 48.31 + 15.19),
            "a single Weapon Shock enchant must not receive Synergy, got {control_shock}",
        );
    }

    /// Control for the test above: a perk that is NOT learned does not resolve,
    /// even when its uuid sits in an equip slot (the client registers perks from
    /// the learned set only) — and a learned level of 0 is not a learned perk.
    #[test]
    fn an_unlearned_perk_does_not_resolve() {
        // Scout in an equip slot, but absent from the learned map.
        let lo = from_character(
            &character(json!({ "0": SCOUT }), json!({ gamedata::ids::FIREBALL: 3 })),
            &inventory(vec![]),
        );
        assert!(
            lo.perks.is_empty(),
            "an equipped-but-unlearned perk must not pay: {:?}",
            lo.perks
        );

        // Scout "learned" at level 0.
        let lo = from_character(
            &character(Value::Null, json!({ SCOUT: 0 })),
            &inventory(vec![]),
        );
        assert!(
            lo.perks.is_empty(),
            "level 0 is not learned: {:?}",
            lo.perks
        );

        // No learned map at all.
        let lo = from_character(&character(Value::Null, Value::Null), &inventory(vec![]));
        assert!(lo.perks.is_empty());

        // And the positive case with the same fixture shape, so the two tests above
        // cannot pass by resolving nothing for every input.
        let lo = from_character(
            &character(Value::Null, json!({ SCOUT: 1 })),
            &inventory(vec![]),
        );
        assert!(close(
            lo.perks.weapon_bonus(Some(tables::Weight::Light)),
            3.43
        ));
    }

    /// `GetHighestAvailableRank`: `min(_maximumLevel, learnedRank + Σ bonus ranks)`.
    /// Scout learned at 5 plus a tier-2 `ScoutBonusRanks` necklace (+5) pays the
    /// rank-10 value (13.06); without the necklace it pays rank 5 (8.52).
    #[test]
    fn a_gear_bonus_rank_raises_a_learned_perk() {
        let necklace = Item {
            item_template_id: Uuid::from_u128(9),
            tempering_level: 0,
            durability: 75.0,
            grade: None,
            arcane_tier: None,
            properties: ItemPropertiesAll {
                enchanting: vec![],
                grading: vec![ItemSingleProperty {
                    id: Uuid::parse_str(SCOUT_BONUS_RANKS).unwrap(),
                    tier: 2,
                }],
            },
        };
        let ch = character(Value::Null, json!({ SCOUT: 5 }));

        let bare = from_character(&ch, &inventory(vec![]));
        assert!(
            close(bare.perks.weapon_bonus(Some(tables::Weight::Light)), 8.52),
            "Scout r5"
        );

        let raised = from_character(&ch, &inventory(vec![necklace]));
        assert!(
            close(
                raised.perks.weapon_bonus(Some(tables::Weight::Light)),
                13.06
            ),
            "Scout r5 + 5 bonus ranks = r10 = 13.06, got {}",
            raised.perks.weapon_bonus(Some(tables::Weight::Light)),
        );
    }

    /// The learned rank is clamped to the perk's shipped `maximum_level` (Scout 11).
    #[test]
    fn a_learned_rank_above_the_maximum_is_clamped() {
        let got = learned_perks(&json!({ SCOUT: 250 }));
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].level, 11);
    }

    /// Report #814 follow-up: Enchantment Synergy counts Elemental Resistance
    /// Piercing (EDIR) and Elemental Opportunist (EDOC) across gloves, rings and the
    /// necklace like any other equipped item, adds its bonus once per copy only when
    /// the same property is on MORE THAN ONE item (`matchCount > 1`), and leaves a
    /// lone copy at the shipped tier value. T10 = 5.04 EDIR / 10.08 EDOC
    /// (`property_logic_static.json`; the item text shows them rounded UP, 6 and 11,
    /// via `Mathf.CeilToInt` in `ItemPropertyBonusInstance.BuildDescription`).
    #[test]
    fn synergy_counts_edir_and_edoc_across_gloves_rings_and_necklace() {
        const EDIR: &str = "98757a01-33b8-40ea-bb45-6acd89811ae3";
        const EDOC: &str = "2e56b620-15ce-4db2-9eef-2faf139f6185";
        let t = |s: &str| Uuid::parse_str(s).unwrap();
        let gauntlets = t("f11986c2-dc3c-4810-a5b8-7a5bd015013c"); // Divine Ebony Gauntlets
        let ring = t("240eb001-fe3e-4899-b0cc-dd87cb8a72b6"); // Ebony Faerite Ring
        let necklace = t("54a7fc91-93e7-4908-a29a-0667d0b07179"); // Ebony Faerite Necklace
        let gear = |with_necklace: bool| {
            let mut items = vec![
                item_with_enchants(gauntlets, &[(EDIR, 10), (EDOC, 10)]),
                item_with_enchants(ring, &[(EDIR, 10)]),
                item_with_enchants(ring, &[(EDIR, 10)]),
            ];
            if with_necklace {
                items.push(item_with_enchants(necklace, &[(EDOC, 10)]));
            }
            inventory(items)
        };
        let synergy7 = character(Value::Null, json!({ ENCHANTMENT_SYNERGY: 7 }));
        let no_synergy = character(Value::Null, Value::Null);

        let lo = from_character(&synergy7, &gear(true));
        assert!(close(lo.perks.enchantment_synergy, 0.25), "Synergy rank 7");
        assert!(
            close(lo.elem_resist_piercing_rating, 3.0 * 5.04 * 1.25),
            "EDIR on gauntlets + two rings is stacked: 3 x 5.04 x 1.25, got {}",
            lo.elem_resist_piercing_rating
        );
        assert!(
            close(lo.opportunist_elemental, 2.0 * 10.08 * 1.25),
            "EDOC on gauntlets + necklace is stacked: 2 x 10.08 x 1.25, got {}",
            lo.opportunist_elemental
        );

        let plain = from_character(&no_synergy, &gear(true));
        assert!(close(plain.elem_resist_piercing_rating, 3.0 * 5.04));
        assert!(close(plain.opportunist_elemental, 2.0 * 10.08));

        let lone = from_character(&synergy7, &gear(false));
        assert!(
            close(lone.opportunist_elemental, 10.08),
            "a lone EDOC is not stacked and gets no Synergy, got {}",
            lone.opportunist_elemental
        );
        assert!(close(lone.elem_resist_piercing_rating, 3.0 * 5.04 * 1.25));
    }
}

/// Reports #259/#265: Elven material bonuses regenerate Magicka from item rating.
#[cfg(test)]
mod report_259_material_regen_tests {
    use super::*;
    use blades_lib::user_data::{
        Backpack, Item, ItemPropertiesAll, ItemSingleProperty, SingleEquippedItem, Treasury,
    };

    const ELVEN_HELMET: &str = "9dd7847c-47c5-41ec-9348-cadbbfe9eb3d";
    const ELVEN_ARMOR: &str = "c27073f5-a144-4c3a-a950-ad207e6ba94b";
    const ELVEN_BOOTS: &str = "c3ef8fda-5698-468e-9553-7a84f8cd9418";
    const ELVEN_GAUNTLETS: &str = "d0da3047-a813-412a-a16f-d42585110828";
    const ELVEN_SHIELD: &str = "e225e0bf-1fbb-432a-a118-e94a70507203";
    const FORTIFY_MAGICKA_REGEN: &str = "04228b59-5718-4b55-acb3-5557726a6df9";

    fn item(template: &str, tempering_level: u64) -> Item {
        Item {
            item_template_id: Uuid::parse_str(template).unwrap(),
            tempering_level,
            durability: 100.0,
            grade: None,
            arcane_tier: None,
            properties: ItemPropertiesAll::default(),
        }
    }

    fn enchanted_necklace() -> Item {
        Item {
            item_template_id: Uuid::from_u128(999),
            tempering_level: 0,
            durability: 100.0,
            grade: None,
            arcane_tier: None,
            properties: ItemPropertiesAll {
                enchanting: vec![ItemSingleProperty {
                    id: Uuid::parse_str(FORTIFY_MAGICKA_REGEN).unwrap(),
                    tier: 10,
                }],
                grading: vec![],
            },
        }
    }

    fn inventory(items: Vec<Item>) -> CompleteInventory {
        let mut lo = blades_lib::user_data::Loadout::default();
        for (i, item) in items.into_iter().enumerate() {
            let slot = Uuid::from_u128(0x2590 + i as u128);
            lo.equipped_items.0.insert(
                slot,
                SingleEquippedItem {
                    id: Uuid::from_u128(0x2650 + i as u128),
                    slot,
                    item,
                },
            );
        }
        CompleteInventory {
            backpack: Backpack::default(),
            loadout: lo,
            treasury: Treasury::default(),
            overflow_treasury: Treasury::default(),
            backpack_version: 1,
            treasury_version: 0,
        }
    }

    fn character() -> CompleteCharacter {
        CompleteCharacter {
            level: 50,
            ..Default::default()
        }
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-3
    }

    #[test]
    fn control_non_material_gear_does_not_add_regeneration() {
        let lo = from_character(
            &character(),
            &inventory(vec![item(gamedata::ids::DRAGONBONE_DAGGER, 10)]),
        );

        assert_eq!(lo.health_regen, 0.0);
        assert_eq!(lo.stamina_regen, 0.0);
        assert_eq!(lo.magicka_regen, 0.0);
    }

    #[test]
    fn elven_set_and_tempered_shield_add_material_magicka_regeneration() {
        let lo = from_character(
            &character(),
            &inventory(vec![
                item(ELVEN_HELMET, 0),
                item(ELVEN_ARMOR, 0),
                item(ELVEN_BOOTS, 0),
                item(ELVEN_GAUNTLETS, 0),
                item(ELVEN_SHIELD, 10),
            ]),
        );

        // Material Fortify Magicka Regeneration ships `_xValueByTier[tier]` per
        // rating point (#709): the tier-6 Elven armour carries tiers 46-66 (0.07),
        // the tier-6 Elven Shield tier 76 (0.106).
        // Tier-6 Elven armour base ratings: 75.6 + 132.3 + 53.55 + 53.55.
        // Tier-6 Elven Shield at tempering 10 uses the shipped block temper row: 270.
        let expected = (75.6 + 132.3 + 53.55 + 53.55) * 0.07 + 270.0 * 0.106;
        assert!(
            close(lo.magicka_regen, expected),
            "expected {expected}, got {}",
            lo.magicka_regen
        );
        assert_eq!(lo.stamina_regen, 0.0);
        assert_eq!(lo.health_regen, 0.0);
    }

    /// Tracker #550: every light shield's material properties reach the fighter.
    /// Tier-10 templates. The shipped data gives light shields typed BLOCK bonuses
    /// (`BlockReduction*PropertyLogic`, "Block vs X") and material regeneration,
    /// not armour resistances.
    #[test]
    fn report_550_every_light_shield_applies_its_material_properties() {
        use DamageType::*;
        // (template, name, block-bonus types, stamina regen?, magicka regen?)
        let cases: [(&str, &str, &[DamageType], bool, bool); 6] = [
            (
                "80af12db-32e9-47b5-aa04-14a3d610e426",
                "Stalhrim",
                &[Bashing, Frost],
                false,
                false,
            ),
            (
                "08a302c9-fc5b-4a03-bd6c-e7974a81009f",
                "Daedric Light",
                &[Slashing, Fire],
                false,
                false,
            ),
            (
                "33ffc2ba-10d7-4f2a-9c1c-1dd9667334d6",
                "Glass",
                &[Shock],
                true,
                false,
            ),
            (
                "e5bf5f11-665a-4ca4-83c8-4bbaaebd6ada",
                "Hide",
                &[],
                true,
                false,
            ),
            (
                "616b64ef-4184-4efb-af55-1a3f122431dc",
                "Elven",
                &[],
                false,
                true,
            ),
            (
                "0d491a77-762d-4c31-85ad-5baf39eb90a7",
                "Chitin",
                &[Poison],
                false,
                true,
            ),
        ];
        for (template, name, types, stamina, magicka) in cases {
            let lo = from_character(&character(), &inventory(vec![item(template, 0)]));
            for ty in [Slashing, Cleaving, Bashing, Fire, Frost, Shock, Poison] {
                let bonus: f32 = lo
                    .block_rating_bonuses
                    .iter()
                    .filter(|(t, _)| *t == ty)
                    .map(|(_, v)| *v)
                    .sum();
                assert_eq!(
                    bonus > 0.0,
                    types.contains(&ty),
                    "{name} Shield: block bonus vs {ty:?} = {bonus}"
                );
            }
            assert_eq!(
                lo.stamina_regen > 0.0,
                stamina,
                "{name}: stamina regen {}",
                lo.stamina_regen
            );
            assert_eq!(
                lo.magicka_regen > 0.0,
                magicka,
                "{name}: magicka regen {}",
                lo.magicka_regen
            );
            assert_eq!(lo.health_regen, 0.0, "{name}: health regen");
        }
    }

    /// Tracker #550, follow-up: EVERY shield in `ShieldTemplateList`, not only the
    /// light ones the reporter listed. For each template, every shipped mandatory
    /// property must show up on the fighter as the effect its logic class names, and
    /// a shield's block rating must reach the fighter. A logic this test has no
    /// mapping for fails it, so a newly shipped property cannot slip through
    /// unchecked. The two staves that live in the same list (block 0) are skipped.
    #[test]
    fn report_550_every_shield_applies_every_property() {
        use DamageType::*;
        let elem = |logic: &str, prefix: &str, suffix: &str| -> Option<DamageType> {
            let ty = logic.strip_prefix(prefix)?.strip_suffix(suffix)?;
            Some(match ty {
                "Fire" => Fire,
                "Frost" => Frost,
                "Shock" => Shock,
                "Poison" => Poison,
                "Slashing" => Slashing,
                "Cleaving" => Cleaving,
                "Bashing" => Bashing,
                "Stamina" => Stamina,
                "Magicka" => Magicka,
                "Health" => Health,
                other => panic!("{logic}: unknown type {other}"),
            })
        };
        let mut checked = 0;
        let mut with_properties = 0;
        for sh in gamedata::SHIELDS.iter().filter(|s| s.block_base > 0.0) {
            checked += 1;
            let lo = from_character(&character(), &inventory(vec![item(sh.uuid, 0)]));
            let name = sh.name;
            assert!(
                lo.block_rating > 0.0,
                "{name}: block rating {}",
                lo.block_rating
            );
            let mut want_block: Vec<DamageType> = Vec::new();
            let (mut stamina, mut magicka) = (false, false);
            let mut want_ravage: Vec<DamageType> = Vec::new();
            let mut want_bash: Vec<DamageType> = Vec::new();
            let mut spellbreaker = false;
            for (uuid, _) in sh.mandatory_properties {
                let logic = gamedata::enchant_family(uuid)
                    .unwrap_or_else(|| panic!("{name}: unknown property {uuid}"))
                    .logic;
                if let Some(t) = elem(logic, "BlockReduction", "PropertyLogic") {
                    want_block.push(t);
                } else if let Some(t) = elem(logic, "ShieldRavage", "PropertyLogic") {
                    want_ravage.push(t);
                } else if let Some(t) = elem(logic, "Shield", "DamagePropertyLogic") {
                    want_bash.push(t);
                } else {
                    match logic {
                        "FortifyStaminaRegenerationMaterialPropertyLogic" => stamina = true,
                        "FortifyMagickaRegenerationMaterialPropertyLogic" => magicka = true,
                        "ShieldWardSpellCastPropertyLogic" => spellbreaker = true,
                        other => panic!("{name}: no check for {other} — model and pin it"),
                    }
                }
            }
            if !sh.mandatory_properties.is_empty() {
                with_properties += 1;
            }
            for ty in [Slashing, Cleaving, Bashing, Fire, Frost, Shock, Poison] {
                let bonus: f32 = lo
                    .block_rating_bonuses
                    .iter()
                    .filter(|(t, _)| *t == ty)
                    .map(|(_, v)| *v)
                    .sum();
                assert_eq!(
                    bonus > 0.0,
                    want_block.contains(&ty),
                    "{name}: block vs {ty:?} = {bonus}"
                );
            }
            assert_eq!(
                lo.stamina_regen > 0.0,
                stamina,
                "{name}: stamina regen {}",
                lo.stamina_regen
            );
            assert_eq!(
                lo.magicka_regen > 0.0,
                magicka,
                "{name}: magicka regen {}",
                lo.magicka_regen
            );
            assert_eq!(lo.health_regen, 0.0, "{name}: health regen");
            let mut ravage: Vec<DamageType> = lo
                .shield_ravage
                .iter()
                .filter(|(_, v)| *v > 0.0)
                .map(|(t, _)| *t)
                .collect();
            ravage.sort_by_key(|t| *t as u8);
            want_ravage.sort_by_key(|t| *t as u8);
            assert_eq!(ravage, want_ravage, "{name}: shield ravage");
            let mut bash: Vec<DamageType> = lo
                .shield_enchant_damage
                .iter()
                .filter(|(_, v)| *v > 0.0)
                .map(|(t, _)| *t)
                .collect();
            bash.sort_by_key(|t| *t as u8);
            want_bash.sort_by_key(|t| *t as u8);
            assert_eq!(bash, want_bash, "{name}: shield bash damage");
            match (spellbreaker, lo.spellbreaker_ward) {
                (true, Some((health, armor))) => {
                    assert!(close(health, 176.59), "{name}: ward health {health}");
                    assert!(close(armor, 111.43), "{name}: ward armor {armor}");
                }
                (false, Option::None) => {}
                (want, got) => panic!("{name}: Spellbreaker ward want {want}, got {got:?}"),
            }
            assert!(
                lo.resistances.is_empty(),
                "{name}: resistances {:?}",
                lo.resistances
            );
        }
        assert_eq!(checked, 49, "49 shields (51 rows minus two staves)");
        assert_eq!(
            with_properties, 25,
            "23 light shields, Pandemonium and Spellbreaker carry properties"
        );
    }

    #[test]
    fn negative_control_flat_necklace_regeneration_stays_flat() {
        let lo = from_character(&character(), &inventory(vec![enchanted_necklace()]));

        assert!(
            close(lo.magicka_regen, 16.6),
            "T10 flat Fortify Magicka Regeneration is 16.6/s, got {}",
            lo.magicka_regen,
        );
    }
}

/// Tracker #231: the two artifact regeneration properties Sprint 2 left unwired.
/// Fortify Stamina/Magicka and the three Fortify … Regeneration families are covered
/// by main; Savior's Hide and Fork of Horripilation still fell through `_ => {}`.
#[cfg(test)]
mod report_231_artifact_regen_tests {
    use super::super::state::Loadout;
    use super::apply_template_properties;

    const SAVIORS_HIDE: &str = "12c4920e-a9e0-4498-b134-3ce66fb9558f";
    const FORK_OF_HORRIPILATION: &str = "e86a6f9a-4e40-40d6-a9dd-1036b4190caa";

    /// Control: a bare loadout carries neither property.
    #[test]
    fn control_no_artifact_no_bonus() {
        let lo = Loadout::default();
        assert_eq!(lo.health_regen_on_critical, 0.0);
        assert!(!lo.blocks_magicka_regen);
    }

    #[test]
    fn saviors_hide_regenerates_health_at_critical() {
        let mut lo = Loadout::default();
        apply_template_properties(&mut lo, SAVIORS_HIDE);
        assert!((lo.health_regen_on_critical - 5.0).abs() < 1e-6);
        assert_eq!(lo.health_regen, 0.0, "only at critical, not always");
    }

    #[test]
    fn fork_of_horripilation_blocks_magicka_regen() {
        let mut lo = Loadout::default();
        apply_template_properties(&mut lo, FORK_OF_HORRIPILATION);
        assert!(lo.blocks_magicka_regen);
    }
}

/// Tracker #536: armour TEMPERING feeds the Armor Rating and every material
/// property of the piece.
///
/// `Actor$$GetDisplayedProtectionRatingForItem@0x1c56260` reads a tempered piece's
/// `GetTemperPropertiesForLevel(level) +0x18` (the `protection` column), falls back
/// to the template's `armorRating` only when untempered, and `CeilToInt`s the
/// result; `GetEquippedProtectionRating@0x1c55da4` sums those integers. A material
/// property (`_propertyType == 2`) multiplies its xValue by the same temper-level
/// value (`GetRawXValue@0x24d0ae4`). We read the untempered template value for
/// both, so a tempering-10 set lost roughly a third of its armour and of its
/// material resistances.
///
/// Expected values are literals from `tempering.json` (`levels[9].protection`) and
/// the shipped material xValue `0.0667`, not values computed by the code under test.
#[cfg(test)]
mod report_536_armor_tempering {
    use super::*;
    use blades_lib::user_data::{
        Backpack, CompleteInventory, Item, ItemPropertiesAll, SingleEquippedItem, Treasury,
    };

    /// Leather Armor (armorSet 20, `armorRating` 207.9, tempering-10 protection
    /// 302.4) carrying Material Resist Bashing + Material Resist Shock.
    const LEATHER_ARMOR: &str = "7f495ddd-f2ca-44d8-aeba-df09e25deda5";
    const MATERIAL_XVALUE: f32 = 0.0667;

    fn one_piece(template: &str, tempering_level: u64) -> Loadout {
        let mut inv = blades_lib::user_data::Loadout::default();
        let slot = Uuid::from_u128(1);
        inv.equipped_items.0.insert(
            slot,
            SingleEquippedItem {
                id: Uuid::from_u128(2),
                slot,
                item: Item {
                    item_template_id: Uuid::parse_str(template).unwrap(),
                    tempering_level,
                    durability: 100.0,
                    grade: None,
                    arcane_tier: None,
                    properties: ItemPropertiesAll::default(),
                },
            },
        );
        let inventory = CompleteInventory {
            backpack: Backpack::default(),
            loadout: inv,
            treasury: Treasury::default(),
            overflow_treasury: Treasury::default(),
            backpack_version: 1,
            treasury_version: 0,
        };
        from_character(&CompleteCharacter::default(), &inventory)
    }

    fn resist(lo: &Loadout, ty: DamageType) -> f32 {
        lo.resistances
            .iter()
            .filter(|(t, _)| *t == ty)
            .map(|(_, v)| *v)
            .sum()
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.01
    }

    #[test]
    fn a_tempered_piece_counts_its_temper_level_armor_rating() {
        let lo = one_piece(LEATHER_ARMOR, 10);
        assert_eq!(
            lo.armor_rating, 303.0,
            "ceil(302.4), not the template's 207.9"
        );
    }

    #[test]
    fn an_untempered_piece_counts_its_template_rating_ceiled() {
        let lo = one_piece(LEATHER_ARMOR, 0);
        assert_eq!(lo.armor_rating, 208.0, "ceil(207.9)");
    }

    #[test]
    fn material_resistances_scale_with_the_tempered_rating() {
        let tempered = one_piece(LEATHER_ARMOR, 10);
        let raw = one_piece(LEATHER_ARMOR, 0);
        for ty in [DamageType::Bashing, DamageType::Shock] {
            assert!(
                close(resist(&tempered, ty), MATERIAL_XVALUE * 302.4),
                "{ty:?}: tempered {} want {}",
                resist(&tempered, ty),
                MATERIAL_XVALUE * 302.4
            );
            assert!(
                close(resist(&raw, ty), MATERIAL_XVALUE * 207.9),
                "{ty:?}: untempered {}",
                resist(&raw, ty)
            );
        }
    }

    #[test]
    fn every_armor_temper_row_rises_from_the_template_value() {
        let mut checked = 0;
        for a in gamedata::ARMORS.iter() {
            let Some(t1) = super::super::armor_temper::tempered_armor_value(a.uuid, 1) else {
                continue;
            };
            let t10 = super::super::armor_temper::tempered_armor_value(a.uuid, 10).unwrap();
            assert!(t1 >= a.armor_rating, "{}: level 1 {t1} < base", a.name);
            assert!(t10 >= t1, "{}: level 10 {t10} < level 1 {t1}", a.name);
            checked += 1;
        }
        assert_eq!(
            checked, 199,
            "armour templates with a non-zero temper table"
        );
    }

    /// Pogagoga's live loadout (prod, read-only SELECT 2026-11-16): four
    /// tempering-10 armour pieces. Per piece, ceiled temper-10 protection:
    /// Dragonscale Helmet 172.8 → 173, Hide Gauntlets 122.4 → 123, Leather Armor
    /// 302.4 → 303, Stalhrim Boots 122.4 → 123 = 722. We used to count the template
    /// values 118.8 + 84.15 + 207.9 + 84.15 = 495.
    #[test]
    fn pogagogas_tempered_set_counts_in_full() {
        let fixture: Value =
            serde_json::from_str(include_str!("testdata/report536_pogagoga_character.json"))
                .expect("fixture JSON");
        let character: CompleteCharacter =
            serde_json::from_value(fixture["character"].clone()).expect("character");
        let loadout: blades_lib::user_data::Loadout =
            serde_json::from_value(fixture["loadout"].clone()).expect("loadout");
        let inventory = CompleteInventory {
            backpack: Backpack::default(),
            loadout,
            treasury: Treasury::default(),
            overflow_treasury: Treasury::default(),
            backpack_version: 1,
            treasury_version: 0,
        };
        let lo = from_character(&character, &inventory);
        assert_eq!(lo.display_name, "Pogagoga");
        assert_eq!(lo.armor_rating - lo.perks.matching_set_armor, 722.0);
        // Material resistances off the tempered ratings:
        // Cleaving/Poison from the helmet, Shock from the cuirass, Frost from the
        // boots, Bashing from cuirass + boots.
        assert!(close(
            resist(&lo, DamageType::Cleaving),
            MATERIAL_XVALUE * 172.8
        ));
        assert!(close(
            resist(&lo, DamageType::Poison),
            MATERIAL_XVALUE * 172.8
        ));
        assert!(close(
            resist(&lo, DamageType::Shock),
            MATERIAL_XVALUE * 302.4
        ));
        assert!(close(
            resist(&lo, DamageType::Frost),
            MATERIAL_XVALUE * 122.4
        ));
        assert!(close(
            resist(&lo, DamageType::Bashing),
            MATERIAL_XVALUE * (302.4 + 122.4)
        ));
    }
}

/// Report #711 (Enchantment Synergy audit, part 07): physical damage mitigation,
/// end to end, from real item and enchantment IDs.
///
/// Retail order (`Actor.<>c__DisplayClass328_0.<ResolveResistanceReduction>b__0
/// @0x1fd1944`, per component, after the block stage):
///
/// ```text
/// A   = (Σ ceil(piece rating, tempered) + Matching Set + Ward) × (1 + racial)
///                                     // GetEquippedProtectionRating@0x1c55da4
/// d1  = max(0.05·d, d − (d/Σphys) · max(0, A − attacker armour piercing) · 0.1)
/// d2  = d1 × (1 − base resistance %)  // racial, _baseResistanceSources (+0x88)
/// R   = innate + material + enchants + Mercy + Combat Focus/Willpower + potions
/// out = max(0.05·d2, d2 − R)          // physical: no resistance piercing
/// ```
///
/// Armour reads only physical components; resistance reads every type.
#[cfg(test)]
mod physical_mitigation_711 {
    use super::super::damage::mitigate_components;
    use super::super::state::{ActiveSide, DamageSource, Fighter};
    use super::*;
    use blades_lib::user_data::{
        Backpack, Item, ItemPropertiesAll, ItemSingleProperty, SingleEquippedItem, Treasury,
    };
    use serde_json::json;
    use std::time::Instant;

    const ENCHANTMENT_SYNERGY: &str = "780b82d1-a371-4454-baea-e18389f315e5";
    const MATCHING_SET: &str = "3dcb91c5-2279-4003-b6a6-53eac6fb86c8";
    const RESIST_SLASHING: &str = "d12b80eb-1c2e-42a3-b939-b92e308f1b22";
    const PHYSICAL_MERCY: &str = "10f57d40-98e9-4181-972b-d654f81afc27";
    const COMBAT_FOCUS: &str = "e0b549c8-a686-49d4-a800-4661fff73e1d";

    const HELMET: &str = "a0c419d0-613c-44fe-91a3-6e48f88e01cc"; // Daedric Mail, 118.8
    const CUIRASS: &str = "769fdae8-2341-494f-931e-40d8a4468286"; // 207.9
    const GAUNTLETS: &str = "9586ac2b-5ee1-4377-ae08-04bb61edfba7"; // 84.15
    const BOOTS: &str = "919009b4-e38c-408b-a972-b873831204bf"; // 84.15
    const NECKLACE: &str = "54a7fc91-93e7-4908-a29a-0667d0b07179";

    fn item(template: &str, enchants: &[(&str, u64)]) -> Item {
        Item {
            item_template_id: Uuid::parse_str(template).unwrap(),
            tempering_level: 0,
            durability: 75.0,
            grade: None,
            arcane_tier: None,
            properties: ItemPropertiesAll {
                enchanting: enchants
                    .iter()
                    .map(|(id, tier)| ItemSingleProperty {
                        id: Uuid::parse_str(id).unwrap(),
                        tier: *tier,
                    })
                    .collect(),
                grading: vec![],
            },
        }
    }

    fn wear(items: Vec<Item>, perks: Value) -> Loadout {
        let mut lo = blades_lib::user_data::Loadout::default();
        for (i, item) in items.into_iter().enumerate() {
            let slot = Uuid::from_u128(1000 + i as u128);
            lo.equipped_items.0.insert(
                slot,
                SingleEquippedItem {
                    id: Uuid::from_u128(2000 + i as u128),
                    slot,
                    item,
                },
            );
        }
        let inventory = CompleteInventory {
            backpack: Backpack::default(),
            loadout: lo,
            treasury: Treasury::default(),
            overflow_treasury: Treasury::default(),
            backpack_version: 1,
            treasury_version: 0,
        };
        let character = CompleteCharacter {
            level: 50,
            equipped_abilities: Value::Null,
            abilities: perks,
            ..Default::default()
        };
        from_character(&character, &inventory)
    }

    /// Full Divine Daedric Mail. `matching` adds Matching Set rank 9; `resists`
    /// puts Resist Slashing T10 on the helmet and boots with Synergy rank 7.
    fn daedric(matching: bool, resists: bool) -> Loadout {
        let rs: &[(&str, u64)] = if resists { &[(RESIST_SLASHING, 10)] } else { &[] };
        let mut perks = serde_json::Map::new();
        if matching {
            perks.insert(MATCHING_SET.into(), json!(9));
        }
        if resists {
            perks.insert(ENCHANTMENT_SYNERGY.into(), json!(7));
        }
        wear(
            vec![
                item(HELMET, rs),
                item(CUIRASS, &[]),
                item(GAUNTLETS, &[]),
                item(BOOTS, rs),
            ],
            Value::Object(perks),
        )
    }

    fn take(
        defender: Loadout,
        attacker: &Loadout,
        hit: &[(DamageType, f32)],
        critical: bool,
    ) -> f32 {
        let now = Instant::now();
        let mut target = Fighter::new(1, 2, defender, now);
        if critical {
            target.health = 1;
        }
        let mut comps = hit.to_vec();
        mitigate_components(
            attacker,
            &target,
            DamageSource::Attack,
            ActiveSide::Right,
            ActiveSide::Right,
            &mut comps,
            now,
            1.0,
        )
        .total
    }

    fn close(got: f32, want: f32, what: &str) {
        assert!((got - want).abs() < 0.02, "{what}: got {got}, want {want}");
    }

    const SWORD: [(DamageType, f32); 1] = [(DamageType::Slashing, 300.0)];
    const MACE: [(DamageType, f32); 1] = [(DamageType::Bashing, 300.0)];

    #[test]
    fn armor_rating_sums_ceiled_pieces_plus_matching_set() {
        close(daedric(false, false).armor_rating, 119.0 + 208.0 + 85.0 + 85.0, "A");
        let lo = daedric(true, false);
        close(lo.perks.matching_set_armor, 141.0, "Matching Set r9");
        close(lo.armor_rating, 638.0, "A with Matching Set");
    }

    #[test]
    fn worked_examples() {
        let atk = super::starter();
        close(take(Loadout::default(), &atk, &SWORD, false), 300.0, "A no armour");
        // B: 497 armour → 49.7, innate Slashing 495 × 0.0667 = 33.02.
        close(take(daedric(false, false), &atk, &SWORD, false), 217.28, "B");
        // C: + Matching Set 141 → 63.8.
        close(take(daedric(true, false), &atk, &SWORD, false), 203.18, "C");
        // D: a mace meets no Bashing resistance on Daedric Mail.
        close(take(daedric(true, false), &atk, &MACE, false), 236.2, "D");
        // E: + Resist Slashing T10 ×2 with Synergy 25% = 42.0.
        close(take(daedric(true, true), &atk, &SWORD, false), 161.18, "E");
        // F: attacker PDIA T10 on four items with Synergy 25% = 630 → A' = 8.
        let mut pdia = super::starter();
        pdia.armor_piercing_rating = 4.0 * 126.0 * 1.25;
        close(take(daedric(true, true), &pdia, &SWORD, false), 224.18, "F");
        // G: the same swing after a ×2 multiplier (crit / power attack): flat cuts.
        close(
            take(daedric(true, true), &atk, &[(DamageType::Slashing, 600.0)], false),
            461.18,
            "G",
        );
        // H: Orc / Khajiit +5 % armour → 669.9.
        let mut orc = daedric(true, true);
        orc.innate_armor_multiplier = 0.05;
        close(take(orc, &atk, &SWORD, false), 157.99, "H");
        // L: a 40 hit floors at 5 % per stage: 2.0 after armour, 0.1 after resistance.
        close(
            take(daedric(true, true), &atk, &[(DamageType::Slashing, 40.0)], false),
            0.1,
            "L",
        );
        // M: 300 Slashing + 100 Fire: armour skips the Fire, innate Fire 33.02 takes it.
        close(
            take(
                daedric(true, true),
                &atk,
                &[(DamageType::Slashing, 300.0), (DamageType::Fire, 100.0)],
                false,
            ),
            161.18 + 66.98,
            "M",
        );
    }

    /// J: Combat Focus rank 10 (31.05) adds to every type while the DEFENDER is
    /// performing a maneuver (`CombatFocusPerk$$GetResistanceBonus@0x1A5AA60`).
    #[test]
    fn combat_focus_adds_physical_resistance_during_a_maneuver() {
        let mut lo = daedric(true, true);
        lo.perks.combat_focus = gamedata::ability_rank_clamped(COMBAT_FOCUS, 10)
            .and_then(|r| r.get(gamedata::AbilityField::BonusValue))
            .unwrap();
        close(lo.perks.combat_focus, 31.05, "Combat Focus r10");
        let now = Instant::now();
        let mut target = Fighter::new(1, 2, lo, now);
        let hit = |t: &Fighter| {
            let mut comps = SWORD.to_vec();
            mitigate_components(
                &super::starter(),
                t,
                DamageSource::Attack,
                ActiveSide::Right,
                ActiveSide::Right,
                &mut comps,
                now,
                1.0,
            )
            .total
        };
        close(hit(&target), 161.18, "J idle");
        target.maneuver_state_until = Some(now + std::time::Duration::from_secs(1));
        close(hit(&target), 130.13, "J during a maneuver");
    }

    /// I: Physical Mercy on the cuirass and necklace (Synergy 25 %) adds 63.0 to
    /// every physical type, only at critical Health.
    #[test]
    fn physical_mercy_is_conditional_physical_resistance() {
        let mut perks = serde_json::Map::new();
        perks.insert(MATCHING_SET.into(), json!(9));
        perks.insert(ENCHANTMENT_SYNERGY.into(), json!(7));
        let lo = wear(
            vec![
                item(HELMET, &[(RESIST_SLASHING, 10)]),
                item(CUIRASS, &[(PHYSICAL_MERCY, 10)]),
                item(GAUNTLETS, &[]),
                item(BOOTS, &[(RESIST_SLASHING, 10)]),
                item(NECKLACE, &[(PHYSICAL_MERCY, 10)]),
            ],
            Value::Object(perks),
        );
        let atk = super::starter();
        close(take(lo.clone(), &atk, &SWORD, false), 161.18, "I healthy");
        close(take(lo.clone(), &atk, &SWORD, true), 98.18, "I critical");
        close(take(lo, &atk, &MACE, true), 173.2, "I critical mace");
    }
}

/// Report #542 follow-up (Pogagoga): "check the Baridan Axe, maybe the ravage mana cut
/// doesn't work there". It did not — and neither did any other WEAPON ravage.
/// `push_ravage` reads the curve off the weapon's class, but `from_character` applied
/// every item's properties before it installed the weapon, so the class was still
/// `None` and the ravage was dropped. Prod, 2026-11-10..17: 1,349 ravaging hits, every
/// one a shield bash (shield ravage has no class curve); zero from a weapon.
#[cfg(test)]
mod report542_weapon_ravage_tests {
    use super::*;
    use blades_lib::user_data::{
        Backpack, Item, ItemPropertiesAll, ItemSingleProperty, SingleEquippedItem, Treasury,
    };

    const BARIDANS_AXE: &str = "1f174bab-d765-4f9c-917a-69d4c1abcd82";
    const RAVAGE_MAGICKA: &str = "7cdb7179-4cd4-466e-8b77-4caf2fddb268";
    const RAVAGE_STAMINA: &str = "9be2e7e9-5ef5-4ee8-aeec-b864bca07f07";

    fn item(template: &str, enchanting: Vec<(&str, u64)>) -> Item {
        Item {
            item_template_id: Uuid::parse_str(template).unwrap(),
            tempering_level: 0,
            durability: 100.0,
            grade: None,
            arcane_tier: None,
            properties: ItemPropertiesAll {
                enchanting: enchanting
                    .into_iter()
                    .map(|(id, tier)| ItemSingleProperty {
                        id: Uuid::parse_str(id).unwrap(),
                        tier,
                    })
                    .collect(),
                grading: vec![],
            },
        }
    }

    fn loadout_of(items: Vec<Item>) -> Loadout {
        let mut lo = blades_lib::user_data::Loadout::default();
        for (i, item) in items.into_iter().enumerate() {
            let slot = Uuid::from_u128(0x5420 + i as u128);
            lo.equipped_items.0.insert(
                slot,
                SingleEquippedItem {
                    id: Uuid::from_u128(0x5430 + i as u128),
                    slot,
                    item,
                },
            );
        }
        let inventory = CompleteInventory {
            backpack: Backpack::default(),
            loadout: lo,
            treasury: Treasury::default(),
            overflow_treasury: Treasury::default(),
            backpack_version: 1,
            treasury_version: 0,
        };
        let character = CompleteCharacter {
            level: 50,
            ..Default::default()
        };
        from_character(&character, &inventory)
    }

    fn ravage(lo: &Loadout, ty: DamageType) -> f32 {
        lo.ravage
            .iter()
            .filter(|(t, _)| *t == ty)
            .map(|(_, v)| *v)
            .sum()
    }

    /// Baridan's Axe carries Weapon Ravage Magicka t10 on its TEMPLATE. It is a
    /// versatile war axe, so the cut is the balanced curve's 42.0 per hit.
    #[test]
    fn baridans_axe_ravages_magicka_on_the_versatile_curve() {
        let lo = loadout_of(vec![item(BARIDANS_AXE, vec![])]);
        assert!(
            lo.weapon.weight == Some(tables::Weight::Versatile),
            "precondition: the axe resolved as a versatile weapon"
        );
        let want =
            gamedata::enchant_magnitude_for_weight(RAVAGE_MAGICKA, 10, tables::Weight::Versatile)
                .unwrap();
        assert!(
            (ravage(&lo, DamageType::Magicka) - want).abs() < 1e-3,
            "Baridan's Axe must ravage {want} magicka, got {:?}",
            lo.ravage
        );
    }

    /// The same defect on an ordinary instance enchant: any weapon with a rolled
    /// Ravage Stamina lost it.
    #[test]
    fn an_instance_ravage_enchant_on_a_weapon_survives_the_load() {
        let lo = loadout_of(vec![item(
            gamedata::ids::DRAGONBONE_DAGGER,
            vec![(RAVAGE_STAMINA, 10)],
        )]);
        let weight = lo.weapon.weight.expect("the dagger resolved");
        let want = gamedata::enchant_magnitude_for_weight(RAVAGE_STAMINA, 10, weight).unwrap();
        assert!(
            (ravage(&lo, DamageType::Stamina) - want).abs() < 1e-3,
            "a t10 Ravage Stamina dagger must ravage {want}, got {:?}",
            lo.ravage
        );
    }

    /// Control: no weapon ravage on the gear, no ravage in the loadout.
    #[test]
    fn a_plain_weapon_ravages_nothing() {
        let lo = loadout_of(vec![item(gamedata::ids::DRAGONBONE_DAGGER, vec![])]);
        assert!(lo.ravage.is_empty(), "got {:?}", lo.ravage);
    }
}

/// Tracker #562: a shield's typed "+Block Rating vs X" is a material property
/// (`_propertyType` 2) and scales with the shield's rating, like `Resist*Material`.
///
/// Expected values are retail measurements (T1 corpus, decrypted retail arena
/// captures) and the shipped xValues (2.0 physical, 2.667 elemental), not values
/// computed by the code under test.
#[cfg(test)]
mod report_562_material_block_bonus {
    use super::*;
    use crate::arena::combat::damage::BlockOutcome;
    use blades_lib::user_data::{Backpack, Item, ItemPropertiesAll, SingleEquippedItem, Treasury};

    const SHIELD_OF_STASIS: &str = "d3851100-d3ee-4b24-b2b1-2d46a907bd56";
    const STALHRIM_SHIELD: &str = "80af12db-32e9-47b5-aa04-14a3d610e426";
    const DRAGONSCALE_SHIELD: &str = "6362ecf3-42d9-4d8d-af30-2b9fc2deb92a";
    const ELEMENTAL_XVALUE: f32 = 2.667;
    const PHYSICAL_XVALUE: f32 = 2.0;

    fn loadout(template: &str, tempering_level: u64) -> Loadout {
        let mut lo = blades_lib::user_data::Loadout::default();
        let slot = Uuid::from_u128(0x5620);
        lo.equipped_items.0.insert(
            slot,
            SingleEquippedItem {
                id: Uuid::from_u128(0x5621),
                slot,
                item: Item {
                    item_template_id: Uuid::parse_str(template).unwrap(),
                    tempering_level,
                    durability: 100.0,
                    grade: None,
                    arcane_tier: None,
                    properties: ItemPropertiesAll::default(),
                },
            },
        );
        let inv = CompleteInventory {
            backpack: Backpack::default(),
            loadout: lo,
            treasury: Treasury::default(),
            overflow_treasury: Treasury::default(),
            backpack_version: 1,
            treasury_version: 0,
        };
        from_character(
            &CompleteCharacter {
                level: 50,
                ..Default::default()
            },
            &inv,
        )
    }

    fn bonus(lo: &Loadout, ty: DamageType) -> f32 {
        lo.block_rating_bonuses
            .iter()
            .filter(|(t, _)| *t == ty)
            .map(|(_, v)| *v)
            .sum()
    }

    /// The block a fighter with `lo` makes, `optimal` or low, with `elem_protection`.
    fn block(lo: &Loadout, optimal: bool, elem_protection: f32) -> BlockOutcome {
        let r = lo.block_rating * if optimal { 2.0 } else { 1.0 };
        let typed = |ty: DamageType| (ty, bonus(lo, ty));
        BlockOutcome {
            optimal,
            blocking: true,
            rating: r,
            typed_rating_bonus: [
                typed(DamageType::Slashing),
                typed(DamageType::Cleaving),
                typed(DamageType::Bashing),
                typed(DamageType::Fire),
                typed(DamageType::Frost),
                typed(DamageType::Shock),
                typed(DamageType::Poison),
            ],
            block_piercing: 0.0,
            elem_block_piercing: 0.0,
            elem_rating_bonus: elem_protection,
        }
    }

    fn blocked(b: &BlockOutcome, comps: &[(DamageType, f32)], ty: DamageType) -> f32 {
        let mut c = comps.to_vec();
        b.apply(&mut c, false);
        c.iter().filter(|(t, _)| *t == ty).map(|(_, v)| *v).sum()
    }

    #[test]
    fn the_bonus_scales_with_the_shields_rating() {
        // Untempered Stasis: R0 = its blockBase 360 (T1 shows R0 = 360).
        let stasis = loadout(SHIELD_OF_STASIS, 0);
        assert_eq!(stasis.block_rating, 360.0);
        let frost = bonus(&stasis, DamageType::Frost);
        assert!(
            (frost - ELEMENTAL_XVALUE * 360.0).abs() < 1.0,
            "Stasis vs Frost {frost}"
        );
        let bash = bonus(&stasis, DamageType::Bashing);
        assert!(
            (bash - PHYSICAL_XVALUE * 360.0).abs() < 1.0,
            "Stasis vs Bashing {bash}"
        );
        // Only its own types.
        assert_eq!(bonus(&stasis, DamageType::Fire), 0.0);
        assert_eq!(bonus(&stasis, DamageType::Slashing), 0.0);

        // Tempered Stalhrim T10: R0 = 360 from the temper table, bonus scales with it.
        let stalhrim = loadout(STALHRIM_SHIELD, 10);
        assert_eq!(stalhrim.block_rating, 360.0);
        let f = bonus(&stalhrim, DamageType::Frost);
        assert!(
            (f - ELEMENTAL_XVALUE * 360.0).abs() < 1.0,
            "Stalhrim vs Frost {f}"
        );
    }

    /// s615 Gğrrreeeeaat, Stalhrim T10, attacker 430: unblocked frost 81.32, blocked
    /// 4.07 on BOTH a low and an optimal block (two low blocks, one optimal). 4.07 is
    /// the 5 % floor of 81.32. A raw +2.667 left ~51.6 on the low block.
    #[test]
    fn stalhrim_takes_frost_to_the_floor_on_low_and_optimal_blocks() {
        let lo = loadout(STALHRIM_SHIELD, 10);
        let comps = [(DamageType::Slashing, 117.23), (DamageType::Frost, 81.32)];
        for optimal in [false, true] {
            let got = blocked(&block(&lo, optimal, 0.0), &comps, DamageType::Frost);
            assert!(
                (got - 4.07).abs() < 0.5,
                "optimal={optimal}: frost {got}, retail 4.07"
            );
        }
    }

    /// Retail clip 410 ("Garfield Again"): a Daedric mace hit of 90 bashing + 87 frost
    /// blocked with Shield of Stasis came out at 5 HP (5 frost, 0 bashing).
    #[test]
    fn stasis_blocks_the_daedric_mace_clip_to_about_five() {
        let lo = loadout(SHIELD_OF_STASIS, 0);
        let comps = [(DamageType::Bashing, 90.0), (DamageType::Frost, 87.0)];
        for optimal in [false, true] {
            let b = block(&lo, optimal, 0.0);
            let frost = blocked(&b, &comps, DamageType::Frost);
            let bash = blocked(&b, &comps, DamageType::Bashing);
            assert!(
                (frost - 4.35).abs() < 0.5,
                "optimal={optimal}: frost {frost}"
            );
            assert!(
                bash <= 4.5 + 1e-3,
                "optimal={optimal}: bashing {bash} before armour"
            );
        }
    }

    /// A material block bonus is never multiplied by Enchantment Synergy, even when
    /// the same property sits on two equipped items (`_propertyType` 2).
    #[test]
    fn synergy_never_multiplies_a_material_block_bonus() {
        for logic in [
            "BlockReductionFrostPropertyLogic",
            "BlockReductionBashingPropertyLogic",
        ] {
            assert_eq!(
                item_property_xvalue_multiplier(logic, 1.0, 0.25, 2),
                1.0,
                "{logic}"
            );
        }
        // Templar is `_propertyType` 4, not material: unchanged behaviour.
        assert!(!enchant_logic_is_material(
            "BlockReductionTemplarPropertyLogic"
        ));
    }

    /// Control: a shield WITHOUT a matching bonus keeps the textbook cut. s572 ALF,
    /// Dragonscale T10 (bonuses vs Cleaving and Poison only), optimal block with
    /// Elemental Protection 117.5: 95.68 frost → 27.0 (cut 68.68 = 0.082 × 837.5).
    #[test]
    fn a_shield_without_the_matching_bonus_is_unchanged() {
        let lo = loadout(DRAGONSCALE_SHIELD, 10);
        assert_eq!(lo.block_rating, 360.0);
        assert_eq!(bonus(&lo, DamageType::Frost), 0.0);
        let got = blocked(
            &block(&lo, true, 117.5),
            &[(DamageType::Frost, 95.68)],
            DamageType::Frost,
        );
        assert!((got - 27.0).abs() < 0.5, "frost {got}, retail 27.0");
    }

    /// Report #815: "a high block with a Stalhrim shield may not protect against the
    /// stun from Ice Spike". Runs the real spell path (`resolve_ability`) against a
    /// fighter built from the Stalhrim Shield template at temper 10, guarding.
    ///
    /// Retail rule for the stun (`AbilityApplyIceSpikeDamage$$OnDamage@0x1e8ea14`):
    /// the hit's post-mitigation **Frost** component strictly greater than
    /// `_damageToCauseStagger`, target without Absorb. There is no block exemption.
    /// The shield's "+Block Rating vs Frost" (2.667 x 360 = 960) is a flat additive
    /// after the optimal boost (`Actor$$ResolveBlocking@0x1c54284`).
    mod report_815_ice_spike_vs_matching_shield {
        use super::*;
        use crate::arena::combat::damage::{DamageModel, RetailDamageModel};
        use crate::arena::combat::perks::CasterPerks;
        use crate::arena::combat::state::{ActiveSide, Fighter};
        use std::time::{Duration, Instant};

        const ICE_SPIKE: &str = "cfee0b02-6d91-4d34-869c-a7e54329060d";

        /// Post-block, post-resistance Frost of one Ice Spike on a guarding fighter.
        /// `guard_age` decides the phase: < 2.0 s is a high (optimal) block.
        fn ice_spike_frost(
            defender: &Loadout,
            rank: u8,
            guard_age: f32,
            caster: &CasterPerks<'_>,
        ) -> (f32, f32) {
            let t0 = Instant::now();
            let mut f = Fighter::new(1, 565, defender.clone(), t0);
            f.raise_guard(t0);
            let now = t0 + Duration::from_secs_f32(guard_age);
            let r = RetailDamageModel.resolve_ability(
                ICE_SPIKE,
                rank,
                caster,
                &f,
                ActiveSide::Middle,
                now,
            );
            assert!(r.blocked, "rank {rank}: the guard must take the spell");
            let frost = r
                .components
                .iter()
                .filter(|(t, _)| *t == DamageType::Frost)
                .map(|(_, v)| *v)
                .sum();
            let threshold =
                crate::arena::combat::gamedata::ability_rank_clamped(ICE_SPIKE, rank as u16)
                    .and_then(|r| r.damage_to_cause_stagger())
                    .expect("Ice Spike ships _damageToCauseStagger");
            (frost, threshold)
        }

        /// An unbuffed Ice Spike of ANY rank is held below its stun threshold by a
        /// high block with a T10 Stalhrim shield, even without Elemental Protection.
        #[test]
        fn a_high_stalhrim_block_stops_every_unbuffed_ice_spike_stun() {
            let lo = loadout(STALHRIM_SHIELD, 10);
            for rank in 1..=14u8 {
                let (frost, threshold) = ice_spike_frost(&lo, rank, 0.5, &CasterPerks::none());
                assert!(
                    frost <= threshold,
                    "rank {rank}: {frost:.1} frost after a high block > stun threshold {threshold:.1}"
                );
            }
        }

        /// The same high block does NOT guarantee safety: the stun compares the
        /// frost that gets THROUGH, so a caster's flat frost bonuses (Fortify Frost
        /// Damage, Augmented Frost, Maximum Power) can carry a rank-14 spike over the
        /// threshold. This is the retail rule, not a block failure.
        #[test]
        fn a_buffed_ice_spike_can_still_stun_through_a_high_stalhrim_block() {
            let lo = loadout(STALHRIM_SHIELD, 10);
            // Three T10 Fortify Frost Damage pieces (9.66 each, shipped) at Enchantment
            // Synergy rank 7 (+25 %): 36.2 flat frost.
            let fortify = [(DamageType::Frost, 3.0 * 9.66_f32 * 1.25)];
            let caster = CasterPerks {
                element_fortify: &fortify,
                ..CasterPerks::none()
            };
            let (frost, threshold) = ice_spike_frost(&lo, 14, 0.5, &caster);
            assert!(
                frost > threshold,
                "three Fortify Frost pieces should carry rank 14 through: {frost:.1} vs {threshold:.1}"
            );
        }

        /// A LOW block (guard up past 2.0 s) uses R x 1, so a high-rank spike stuns
        /// through it even with Stalhrim's frost bonus.
        #[test]
        fn a_low_stalhrim_block_lets_a_high_rank_spike_stun() {
            let lo = loadout(STALHRIM_SHIELD, 10);
            let (frost, threshold) = ice_spike_frost(&lo, 14, 2.5, &CasterPerks::none());
            assert!(
                frost > threshold,
                "rank 14 after a low block: {frost:.1} vs {threshold:.1}"
            );
        }

        /// Control: with no matching bonus (Dragonscale T10, same 360 rating), the
        /// same high block lets an unbuffed rank-12 spike stun.
        #[test]
        fn without_the_frost_bonus_a_high_block_does_not_stop_the_stun() {
            let lo = loadout(DRAGONSCALE_SHIELD, 10);
            let (frost, threshold) = ice_spike_frost(&lo, 12, 0.5, &CasterPerks::none());
            assert!(
                frost > threshold,
                "rank 12 vs Dragonscale high block: {frost:.1} vs {threshold:.1}"
            );
        }
    }
}

/// Report #709: the fixed jewellery templates (Master Ring of Shock, Band of the
/// Wraith, Ring of Dremora, ...) author their properties on the TEMPLATE, exactly
/// like artifact weapons and armour. `gamedata::mandatory_properties` covers only the
/// weapon/armour/shield tables, so every one of them but Warlock's Ring reached the
/// arena with no properties at all.
#[cfg(test)]
mod report_709_jewellery_template_props {
    use super::*;
    use blades_lib::user_data::{
        Backpack, Item, ItemPropertiesAll, ItemSingleProperty, SingleEquippedItem, Treasury,
    };
    use serde_json::json;

    const MASTER_RING_OF_SHOCK: &str = "85c44edf-2fc6-4b4d-b8a9-3340f127f9f0";
    const GRAND_INQUISITORS_RING: &str = "01f4a08e-ffd7-45eb-8a65-0a4ca6d0b7fd";
    const BAND_OF_THE_WRAITH: &str = "5a67da20-ddaa-4468-9b93-a4e60320f95c";
    const RING_OF_NAMIRA: &str = "05862206-b6db-4cd4-9f7a-ed2e03fc90af";
    const WARLOCKS_RING: &str = "23607f09-a103-4ed3-a0de-33e0498f8018";
    /// An ordinary merchant ring with no template properties (control).
    const BRASS_PEARL_RING: &str = "869bf6f4-f7fb-43cf-b264-02b84f9a5425";

    const ABSORB_MAGICKA: &str = "94aa3774-cd7e-400c-9d17-a4652fb88a93";
    const WARLOCK_SPELL_REVENGE_FIRE: &str = "874f28f1-cdc3-4af5-af4e-4e4d0e2a4969";
    const FIREBALL: &str = "d07a8d30-9a1c-49b0-866d-97a8aa1534cf";
    const LIGHTNING_BOLT: &str = "7fc15804-1637-40a9-8dcc-3ea1eb0f778d";
    /// `FireballBonusRanks`, a ring GRADING property.
    const FIREBALL_BONUS_RANKS: &str = "7f66e203-4e89-47fc-8287-7e27590ad673";

    /// A retail instance of a fixed ring: `properties` empty (captured instances
    /// carry `null`; see `fixed_templates`), everything comes from the template.
    fn bare(template: &str) -> Item {
        Item {
            item_template_id: Uuid::parse_str(template).unwrap(),
            tempering_level: 0,
            durability: 75.0,
            grade: None,
            arcane_tier: None,
            properties: ItemPropertiesAll {
                enchanting: vec![],
                grading: vec![],
            },
        }
    }

    fn inventory(items: Vec<Item>) -> CompleteInventory {
        let mut lo = blades_lib::user_data::Loadout::default();
        for (i, item) in items.into_iter().enumerate() {
            let slot = Uuid::from_u128(1000 + i as u128);
            lo.equipped_items.0.insert(
                slot,
                SingleEquippedItem {
                    id: Uuid::from_u128(2000 + i as u128),
                    slot,
                    item,
                },
            );
        }
        CompleteInventory {
            backpack: Backpack::default(),
            loadout: lo,
            treasury: Treasury::default(),
            overflow_treasury: Treasury::default(),
            backpack_version: 1,
            treasury_version: 0,
        }
    }

    fn character() -> CompleteCharacter {
        CompleteCharacter {
            level: 50,
            equipped_abilities: json!({ "0": FIREBALL, "1": LIGHTNING_BOLT }),
            abilities: json!({ FIREBALL: 3, LIGHTNING_BOLT: 3 }),
            ..Default::default()
        }
    }

    fn level_of(lo: &Loadout, ability: &str) -> u8 {
        lo.abilities
            .iter()
            .find(|a| a.instance_uuid == ability)
            .map(|a| a.level)
            .unwrap_or_else(|| panic!("{ability} not equipped"))
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-3
    }

    /// Master Ring of Shock: Absorb Magicka, Physical Opportunist and Physical
    /// Adrenaline at tier 10. Expected magnitudes are the SHIPPED
    /// `_xValueByTier[10]` (`property_logic_static.json`: 25.2 for both adders).
    #[test]
    fn master_ring_of_shock_carries_its_enchantments() {
        let control = from_character(&character(), &inventory(vec![bare(BRASS_PEARL_RING)]));
        assert!(control.absorb.is_empty());
        assert!(close(control.opportunist_physical, 0.0));
        assert!(close(control.adrenaline_physical, 0.0));

        let lo = from_character(&character(), &inventory(vec![bare(MASTER_RING_OF_SHOCK)]));
        assert_eq!(
            lo.absorb
                .iter()
                .filter(|a| a.stat == DamageType::Magicka)
                .count(),
            1,
            "Absorb Magicka t10"
        );
        assert!(
            close(lo.opportunist_physical, 25.2),
            "Physical Opportunist t10, got {}",
            lo.opportunist_physical
        );
        assert!(
            close(lo.adrenaline_physical, 25.2),
            "Physical Adrenaline t10, got {}",
            lo.adrenaline_physical
        );
    }

    /// The template's GRADING-list properties (rank bonuses) raise abilities the
    /// same way an instance GRADING affix does. Tier-10 rings, so the grant is the
    /// same with or without the template-tier formula (report #705): +4 for a
    /// tier-1 rank property.
    #[test]
    fn template_rank_bonuses_raise_equipped_abilities() {
        let bare_lo = from_character(&character(), &inventory(vec![]));
        assert_eq!(level_of(&bare_lo, FIREBALL), 3);
        assert_eq!(level_of(&bare_lo, LIGHTNING_BOLT), 3);

        // Grand Inquisitor's Ring: FireballBonusRanks t1.
        let gi = from_character(&character(), &inventory(vec![bare(GRAND_INQUISITORS_RING)]));
        assert_eq!(level_of(&gi, FIREBALL), 7, "Fireball 3 + 4");
        assert_eq!(level_of(&gi, LIGHTNING_BOLT), 3, "no Lightning Bolt rank");

        // Master Ring of Shock: LightningBoltBonusRanks t1.
        let shock = from_character(&character(), &inventory(vec![bare(MASTER_RING_OF_SHOCK)]));
        assert_eq!(level_of(&shock, LIGHTNING_BOLT), 7, "Lightning Bolt 3 + 4");
        assert_eq!(level_of(&shock, FIREBALL), 3);

        // Equivalence: the template grant matches an instance GRADING affix of the
        // same property and tier on the same template tier.
        let mut graded = bare(BAND_OF_THE_WRAITH);
        graded.properties.grading.push(ItemSingleProperty {
            id: Uuid::parse_str(FIREBALL_BONUS_RANKS).unwrap(),
            tier: 1,
        });
        let via_instance = from_character(&character(), &inventory(vec![graded]));
        assert_eq!(level_of(&via_instance, FIREBALL), level_of(&gi, FIREBALL));
    }

    /// Ring of Namira: Fortify Stamina t3 = the shipped 75.0.
    #[test]
    fn ring_of_namira_fortifies_stamina() {
        let control = from_character(&character(), &inventory(vec![]));
        let lo = from_character(&character(), &inventory(vec![bare(RING_OF_NAMIRA)]));
        assert!(
            close(lo.max_stamina_bonus - control.max_stamina_bonus, 75.0),
            "Fortify Stamina t3, got +{}",
            lo.max_stamina_bonus - control.max_stamina_bonus
        );
    }

    /// Template properties count actor-wide for Enchantment Synergy, as artifact
    /// gauntlets' do: two rings carrying Absorb Magicka match.
    #[test]
    fn template_jewellery_properties_count_for_synergy() {
        let lo = from_character(
            &character(),
            &inventory(vec![bare(GRAND_INQUISITORS_RING), bare(BAND_OF_THE_WRAITH)]),
        );
        let absorb = Uuid::parse_str(ABSORB_MAGICKA).unwrap();
        assert_eq!(lo.property_ids.iter().filter(|p| **p == absorb).count(), 2);
    }

    /// Warlock's Ring was already handled by hand; moving it into the jewellery
    /// table must not register its properties twice.
    #[test]
    fn warlocks_ring_registers_once() {
        let lo = from_character(&character(), &inventory(vec![bare(WARLOCKS_RING)]));
        let id = Uuid::parse_str(WARLOCK_SPELL_REVENGE_FIRE).unwrap();
        assert_eq!(lo.property_ids.iter().filter(|p| **p == id).count(), 1);
        assert_eq!(lo.spell_revenge.len(), 4);
    }
}

/// Report #608 follow-up: "check the additional 15% enchantment for all armor".
/// Fortify Primary Enchant adds 0.15 to the xValue multiplier of every `_isPrimary`
/// property on the SAME item (`ItemPropertyBonusInstance$$GetXValueMultiplier
/// @0x24d0d2c`), whatever the item is. Each family below is parsed off an Ebony
/// Faerite Necklace through `from_character`, with and without Fortify Primary t10.
#[cfg(test)]
pub(crate) mod fortify_primary_on_every_item {
    use super::super::state::Loadout;
    use blades_lib::user_data::{Backpack, CompleteCharacter, CompleteInventory, Treasury};

    const FORTIFY_PRIMARY: &str = "64a15ab5-f7be-42be-ad25-4a136a4ec62a";
    const NECKLACE: &str = "54a7fc91-93e7-4908-a29a-0667d0b07179";

    pub(crate) fn necklace(family: &str, fortify_primary: bool) -> Loadout {
        let mut enchanting = vec![serde_json::json!({"id": family, "tier": 10})];
        if fortify_primary {
            enchanting.push(serde_json::json!({"id": FORTIFY_PRIMARY, "tier": 10}));
        }
        let slot = "8c6a3c55-2c5e-4c0e-9d0e-6f1f7b3d9a10";
        let loadout: blades_lib::user_data::Loadout = serde_json::from_value(serde_json::json!({
            "equippedItems": { slot: {
                "id": "1b0f8f0e-4b8e-4f43-9c7e-2f6d3c1a9e21",
                "slot": slot,
                "durability": 100.0,
                "temperingLevel": 0,
                "itemTemplateId": NECKLACE,
                "properties": {"GRADING": [], "ENCHANTING": enchanting},
            }}
        }))
        .expect("loadout JSON");
        let inventory = CompleteInventory {
            backpack: Backpack::default(),
            loadout,
            treasury: Treasury::default(),
            overflow_treasury: Treasury::default(),
            backpack_version: 1,
            treasury_version: 0,
        };
        super::from_character(&CompleteCharacter::default(), &inventory)
    }

    /// Every number a non-weapon family can write on the loadout.
    fn signature(lo: &Loadout) -> f32 {
        let pairs = |v: &[(super::super::state::DamageType, f32)]| -> f32 {
            v.iter().map(|(_, x)| *x).sum()
        };
        pairs(&lo.resistances)
            + pairs(&lo.element_fortify)
            + pairs(&lo.revenge)
            + pairs(&lo.spell_revenge)
            + pairs(&lo.block_spell_revenge)
            + pairs(&lo.shield_enchant_damage)
            + lo.absorb.iter().flat_map(|a| a.by_weight).sum::<f32>()
            + lo.max_health_bonus
            + lo.max_stamina_bonus
            + lo.max_magicka_bonus
            + lo.health_regen
            + lo.stamina_regen
            + lo.magicka_regen
            + lo.powerful_block
            + lo.fortify_combo_damage
            + lo.fortify_blocked_damage
    }

    fn ratio(family: &str) -> f32 {
        let base = signature(&necklace(FORTIFY_PRIMARY, false));
        let plain = signature(&necklace(family, false)) - base;
        let boosted = signature(&necklace(family, true)) - base;
        assert!(plain > 0.0, "{family}: the family parsed to nothing");
        boosted / plain
    }

    /// The `_isPrimary: 1` families an armour piece, shield or jewel can carry.
    #[test]
    fn every_primary_family_gains_fifteen_percent_on_its_own_item() {
        for (family, name) in [
            ("464bedb7-a631-43b6-a2df-f65f089d39da", "Resist Fire"),
            ("e4d9f320-6a0d-4dd3-947a-9ab887e2a866", "Resist Frost"),
            ("5297713f-c60e-42fd-ade0-500daf0d632e", "Resist Shock"),
            ("dbc82d4d-3be1-4735-af21-316c54cfae55", "Resist Poison"),
            ("626121b7-708d-455f-b32f-38e5b68bb80c", "Fortify Fire"),
            ("23746263-41c1-4023-8859-41e698dcf49d", "Fortify Frost"),
            ("848e02b4-32ae-4e1b-809c-83bca039542a", "Fortify Shock"),
            ("2b8fd511-80da-4128-81b1-bd7ab6023223", "Fortify Poison"),
            ("b4de8d1b-d8a1-4575-8517-c1e5800a7525", "Fortify Health"),
            ("3335b921-b380-4144-8414-06832e29b011", "Fortify Stamina"),
            ("da0ebf22-6d7b-4504-bfc1-b78b674c7c5c", "Fortify Magicka"),
            (
                "80980773-a388-4f71-9ba5-ac69a7e307be",
                "Health Regeneration",
            ),
            (
                "1691d3cf-4dec-4755-965a-ead0b451b052",
                "Stamina Regeneration",
            ),
            (
                "04228b59-5718-4b55-acb3-5557726a6df9",
                "Magicka Regeneration",
            ),
            ("d1e286a7-7c90-4e1b-aaaa-fa04b607e698", "Fire Revenge"),
            ("17718cb7-fb8a-4fbc-adeb-c4cdbc37faf4", "Frost Revenge"),
            ("4a50e3f9-eb0b-413d-8166-290eddeeac6a", "Shock Revenge"),
            ("ef292fb2-27ad-4b47-9eb8-2f0ffbfd66c4", "Poison Revenge"),
            ("cc432e27-813c-4afa-a3df-d587cfd550d2", "Absorb Health"),
            ("652d5ac9-3076-405b-a163-dde1a950fb26", "Absorb Stamina"),
            ("94aa3774-cd7e-400c-9d17-a4652fb88a93", "Absorb Magicka"),
            ("b64fa9d4-4f13-4bb4-9129-16df08e84757", "Shield Fire Damage"),
            (
                "366ce3d7-ac40-459b-b363-4565e3c5ce17",
                "Shield Frost Damage",
            ),
            (
                "2b253847-5061-4a07-acfe-fbdc3c702922",
                "Shield Shock Damage",
            ),
            (
                "31dc0cd5-8f9c-4d0a-aec8-2052e72f58b2",
                "Shield Poison Damage",
            ),
            (
                "38ca6ee2-1765-4122-a5e5-d036a7d31fe3",
                "Shield Stamina Damage",
            ),
            (
                "338ec948-d1b7-4390-8a88-ab6ac11841aa",
                "Shield Magicka Damage",
            ),
            ("f8e9dec5-c6e7-4976-b24b-2155f1921692", "Powerful Block"),
            (
                "a9b9695e-78f6-42cb-9f54-5f2e11e3cafd",
                "Fortify Combo Damage",
            ),
            ("af1e56bf-1974-452c-aa70-36b2140cbb07", "Breaching"),
        ] {
            let r = ratio(family);
            assert!((r - 1.15).abs() < 1e-3, "{name}: x{r}, retail x1.15");
        }
    }

    /// SpellRevenge and BlockSpellRevenge ship `_isPrimary: 0`, so Fortify Primary
    /// leaves them alone. We listed all eight as primary.
    #[test]
    fn spell_revenge_is_not_primary() {
        for (family, name) in [
            ("8a107a03-26ed-4ea9-97ac-e7f44c2bb5d3", "Spell Revenge Fire"),
            (
                "18ef65f2-7585-401b-b7a4-3fe66a830721",
                "Spell Revenge Frost",
            ),
            (
                "7ea448a6-0415-461f-8ef8-2cec9f5004f9",
                "Spell Revenge Shock",
            ),
            (
                "5665da58-5fce-4b5e-863d-0395afdf3554",
                "Spell Revenge Poison",
            ),
            (
                "7b8a958f-9a84-4802-8a8c-3fdf82481fbb",
                "Block Spell Revenge Fire",
            ),
            (
                "9dd3a8d4-3c48-46f8-a392-79bf8871cdc5",
                "Block Spell Revenge Frost",
            ),
            (
                "a9713cb3-fe76-4291-a976-2a1e70edc0e9",
                "Block Spell Revenge Shock",
            ),
            (
                "9fa6ea46-be39-4c0a-8a7f-1180b2d20afb",
                "Block Spell Revenge Poison",
            ),
        ] {
            let r = ratio(family);
            assert!((r - 1.0).abs() < 1e-3, "{name}: x{r}, retail x1.0");
        }
    }

    /// Exactly once and additive with Enchantment Synergy: the client's multiplier
    /// is ONE sum, `1 + 0.15 + synergy`, not `1.15 x (1 + synergy)`.
    #[test]
    fn fortify_primary_and_synergy_add() {
        assert!(
            (super::item_property_xvalue_multiplier("ResistFirePropertyLogic", 1.15, 0.2, 2)
                - 1.35)
                .abs()
                < 1e-6
        );
        assert!(
            (super::item_property_xvalue_multiplier("SpellRevengeFirePropertyLogic", 1.15, 0.2, 2)
                - 1.2)
                .abs()
                < 1e-6
        );
    }
}

/// Report #708 (Enchantment Synergy audit, part 04): the ARMOUR pool — helmet,
/// cuirass and boots carry Fortify Health/Stamina/Magicka and Resist
/// Fire/Frost/Shock/Poison as primaries, and Fortify Healing, Physical/Elemental
/// Mercy, Resist Slashing/Cleaving/Bashing, Resist Spells and Shorten Elemental
/// Statuses as secondaries (`deploy/static/enchanting.json` recipes for slots
/// 1/3/7; `SecondaryEnchantmentEffectDataList` in the APK). Every one of their
/// bonus instances reads `ItemPropertyBonusInstance.GetXValue@0x24d0a84`, i.e.
/// `raw × (1 + Σ Fortify Primary on the item [primaries only] + Synergy if the
/// same property id is on 2+ equipped items)`; a material property
/// (`_propertyType` 2) returns 1.0 from `GetXValueMultiplier@0x24d0d2c` before
/// either is added. Expected values are literals from the shipped tier tables.
#[cfg(test)]
mod armor_synergy_708 {
    use super::*;
    use blades_lib::user_data::{
        Backpack, Item, ItemPropertiesAll, ItemSingleProperty, SingleEquippedItem, Treasury,
    };
    use serde_json::json;

    const ENCHANTMENT_SYNERGY: &str = "780b82d1-a371-4454-baea-e18389f315e5";
    const FORTIFY_HEALTH: &str = "b4de8d1b-d8a1-4575-8517-c1e5800a7525";
    const FORTIFY_STAMINA: &str = "3335b921-b380-4144-8414-06832e29b011";
    const RESIST_FIRE: &str = "464bedb7-a631-43b6-a2df-f65f089d39da";
    const RESIST_SPELLS: &str = "33f866a5-f2f5-46af-ac13-fa5f02bedfbf";
    const RESIST_SLASHING: &str = "d12b80eb-1c2e-42a3-b939-b92e308f1b22";
    const PHYSICAL_MERCY: &str = "10f57d40-98e9-4181-972b-d654f81afc27";
    const ELEMENTAL_MERCY: &str = "d8638848-d706-4ddd-b096-2a56e7696436";
    const FORTIFY_HEALING: &str = "c02cf339-2c63-4456-bdd1-f4ad1e25bf3f";
    const SHORTEN_ELEMENTAL: &str = "5d3eb782-7789-4f28-81b8-3b547f6633ea";
    const FORTIFY_PRIMARY: &str = "64a15ab5-f7be-42be-ad25-4a136a4ec62a";

    const ELVEN_HELMET: &str = "9dd7847c-47c5-41ec-9348-cadbbfe9eb3d";
    const ELVEN_ARMOR: &str = "c27073f5-a144-4c3a-a950-ad207e6ba94b";
    const ELVEN_BOOTS: &str = "c3ef8fda-5698-468e-9553-7a84f8cd9418";
    const NECKLACE: &str = "54a7fc91-93e7-4908-a29a-0667d0b07179";
    const PALADINS_HELMET: &str = "0c39d0f3-79c8-4e58-b435-3622a42e4d3d";
    const PALADINS_MAIL: &str = "2fee3aa3-7ce8-4f28-85fc-bc03bf467bea";
    const BOOTS_OF_DISPERSION: &str = "21a977f0-1382-4956-a7ce-afe9bb8f0fe7";
    const GOLDEN_CHAMPIONS_HELM: &str = "e8ed4e66-2957-431e-a0a5-810ad443a88c";

    fn item(template: &str, enchants: &[(&str, u64)]) -> Item {
        Item {
            item_template_id: Uuid::parse_str(template).unwrap(),
            tempering_level: 0,
            durability: 75.0,
            grade: None,
            arcane_tier: None,
            properties: ItemPropertiesAll {
                enchanting: enchants
                    .iter()
                    .map(|(id, tier)| ItemSingleProperty {
                        id: Uuid::parse_str(id).unwrap(),
                        tier: *tier,
                    })
                    .collect(),
                grading: vec![],
            },
        }
    }

    fn wear(items: Vec<Item>, synergy_rank: u8) -> Loadout {
        let mut lo = blades_lib::user_data::Loadout::default();
        for (i, item) in items.into_iter().enumerate() {
            let slot = Uuid::from_u128(1000 + i as u128);
            lo.equipped_items.0.insert(
                slot,
                SingleEquippedItem {
                    id: Uuid::from_u128(2000 + i as u128),
                    slot,
                    item,
                },
            );
        }
        let inventory = CompleteInventory {
            backpack: Backpack::default(),
            loadout: lo,
            treasury: Treasury::default(),
            overflow_treasury: Treasury::default(),
            backpack_version: 1,
            treasury_version: 0,
        };
        let learned = if synergy_rank > 0 {
            json!({ ENCHANTMENT_SYNERGY: synergy_rank })
        } else {
            json!({})
        };
        let character = CompleteCharacter {
            level: 50,
            equipped_abilities: Value::Null,
            abilities: learned,
            ..Default::default()
        };
        from_character(&character, &inventory)
    }

    fn resist(lo: &Loadout, ty: DamageType) -> f32 {
        lo.resistances
            .iter()
            .filter(|(t, _)| *t == ty)
            .map(|(_, v)| *v)
            .sum()
    }

    fn assert_close(got: f32, want: f32, what: &str) {
        assert!((got - want).abs() < 0.01, "{what}: got {got}, want {want}");
    }

    #[test]
    fn fortify_health_mixed_tiers_stack_with_synergy() {
        let lo = wear(
            vec![
                item(ELVEN_HELMET, &[(FORTIFY_HEALTH, 10)]),
                item(ELVEN_ARMOR, &[(FORTIFY_HEALTH, 6)]),
            ],
            7,
        );
        assert_close(lo.perks.enchantment_synergy, 0.25, "Synergy rank 7");
        assert_close(lo.max_health_bonus, (110.64 + 85.31) * 1.25, "Fortify Health");
    }

    #[test]
    fn fortify_health_without_the_perk_is_the_raw_sum() {
        let lo = wear(
            vec![
                item(ELVEN_HELMET, &[(FORTIFY_HEALTH, 10)]),
                item(ELVEN_ARMOR, &[(FORTIFY_HEALTH, 10)]),
            ],
            0,
        );
        assert_close(lo.max_health_bonus, 2.0 * 110.64, "no perk");
    }

    #[test]
    fn fortify_primary_raises_only_its_own_piece() {
        let lo = wear(
            vec![
                item(ELVEN_HELMET, &[(FORTIFY_HEALTH, 10), (FORTIFY_PRIMARY, 10)]),
                item(ELVEN_ARMOR, &[(FORTIFY_HEALTH, 10)]),
            ],
            7,
        );
        assert_close(
            lo.max_health_bonus,
            110.64 * 1.40 + 110.64 * 1.25,
            "FP + Synergy on the helmet, Synergy on the cuirass",
        );
    }

    #[test]
    fn fortify_stamina_two_pieces() {
        let lo = wear(
            vec![
                item(ELVEN_HELMET, &[(FORTIFY_STAMINA, 10)]),
                item(ELVEN_BOOTS, &[(FORTIFY_STAMINA, 10)]),
            ],
            7,
        );
        assert_close(lo.max_stamina_bonus, 2.0 * 138.33 * 1.25, "Fortify Stamina");
    }

    #[test]
    fn three_resist_fire_pieces_rank_2() {
        let lo = wear(
            vec![
                item(ELVEN_HELMET, &[(RESIST_FIRE, 10)]),
                item(ELVEN_ARMOR, &[(RESIST_FIRE, 10)]),
                item(ELVEN_BOOTS, &[(RESIST_FIRE, 10)]),
            ],
            2,
        );
        assert_close(lo.perks.enchantment_synergy, 0.10, "Synergy rank 2");
        // Elven armour carries no material fire resistance.
        assert_close(resist(&lo, DamageType::Fire), 3.0 * 67.2 * 1.10, "Resist Fire");
    }

    #[test]
    fn different_physical_resists_do_not_match() {
        let lo = wear(
            vec![
                item(ELVEN_HELMET, &[(RESIST_SPELLS, 10)]),
                item(ELVEN_BOOTS, &[(RESIST_SLASHING, 10)]),
            ],
            7,
        );
        assert_close(resist(&lo, DamageType::None), 16.8, "lone Resist Spells");
        let slashing_material = resist(
            &wear(vec![item(ELVEN_HELMET, &[]), item(ELVEN_BOOTS, &[])], 7),
            DamageType::Slashing,
        );
        assert_close(
            resist(&lo, DamageType::Slashing) - slashing_material,
            16.8,
            "lone Resist Slashing",
        );
    }

    #[test]
    fn mercy_on_armour_matches_mercy_on_the_necklace() {
        let lo = wear(
            vec![
                item(ELVEN_ARMOR, &[(PHYSICAL_MERCY, 10)]),
                item(NECKLACE, &[(PHYSICAL_MERCY, 10)]),
                item(ELVEN_BOOTS, &[(ELEMENTAL_MERCY, 10)]),
            ],
            7,
        );
        assert_close(lo.mercy_physical, 2.0 * 25.2 * 1.25, "Physical Mercy x2");
        assert_close(lo.mercy_elemental, 10.08, "lone Elemental Mercy");
    }

    #[test]
    fn fortify_healing_and_shorten_elemental_statuses() {
        let lo = wear(
            vec![
                item(ELVEN_HELMET, &[(FORTIFY_HEALING, 10), (SHORTEN_ELEMENTAL, 10)]),
                item(ELVEN_ARMOR, &[(FORTIFY_HEALING, 10), (SHORTEN_ELEMENTAL, 10)]),
                item(ELVEN_BOOTS, &[(SHORTEN_ELEMENTAL, 10), (FORTIFY_PRIMARY, 10)]),
            ],
            7,
        );
        assert_close(lo.fortify_healing, 2.0 * 16.6 * 1.25, "Fortify Healing");
        // A secondary: the boots' Fortify Primary does not raise it.
        assert_close(lo.status_shorten, 3.0 * 0.15 * 1.25, "Shorten Elemental");
    }

    #[test]
    fn paladin_artifacts_synergise_all_three_properties() {
        let lo = wear(
            vec![item(PALADINS_HELMET, &[]), item(PALADINS_MAIL, &[])],
            7,
        );
        assert_close(lo.max_health_bonus, 2.0 * 110.64 * 1.25, "Fortify Health");
        assert_close(resist(&lo, DamageType::None), 2.0 * 16.8 * 1.25, "Resist Spells");
        assert_close(lo.mercy_physical, 2.0 * 25.2 * 1.25, "Physical Mercy");
    }

    #[test]
    fn material_resistance_never_takes_synergy() {
        // Both carry `Material Resist Shock` (01842871-…): same property id, two
        // items, but `_propertyType` 2.
        let set = || {
            vec![
                item(BOOTS_OF_DISPERSION, &[]),
                item(GOLDEN_CHAMPIONS_HELM, &[]),
            ]
        };
        let with = wear(set(), 7);
        let without = wear(set(), 0);
        assert_close(
            resist(&with, DamageType::Shock),
            resist(&without, DamageType::Shock),
            "material Shock resistance with vs without Synergy",
        );
        assert!(resist(&with, DamageType::Shock) > 67.2, "material part present");
    }
}

/// Report #709 (Enchantment Synergy audit, part 05): the material ("innate")
/// properties of light armour and light shields, Divine (tier-10, set 20) pieces
/// included, next to rolled enchantments.
///
/// A material property is `_propertyType` 2. `GetRawXValue@0x24d0ae4` returns
/// `GetXValueForTier(tier) × the piece's rating` (armour: template `armorRating`
/// +0x110 or the temper row's +0x18; shield: its block rating), and
/// `GetXValueMultiplier@0x24d0d2c` returns 1.0 for it before Fortify Primary or
/// Synergy is added. `GetXValueForTier@0x1d534bc` indexes `_xValueByTier[tier]`
/// directly. `property_logic_static.json` ships 31 entries (all 0.0667) for every
/// `Resist*MaterialPropertyLogic`, and 81 for the two regeneration families:
/// 0.035 for tiers 0-30, 0.053 for 31-40, 0.07 for 41-70, 0.106 for 71-80. The
/// expected values below are literals from those tables and the template ratings.
#[cfg(test)]
mod light_armor_materials_709 {
    use super::*;
    use blades_lib::user_data::{
        Backpack, Item, ItemPropertiesAll, ItemSingleProperty, SingleEquippedItem, Treasury,
    };
    use serde_json::json;

    const ENCHANTMENT_SYNERGY: &str = "780b82d1-a371-4454-baea-e18389f315e5";
    const RESIST_FIRE: &str = "464bedb7-a631-43b6-a2df-f65f089d39da";
    const RESIST_SLASHING: &str = "d12b80eb-1c2e-42a3-b939-b92e308f1b22";
    const PHYSICAL_MERCY: &str = "10f57d40-98e9-4181-972b-d654f81afc27";
    const FORTIFY_PRIMARY: &str = "64a15ab5-f7be-42be-ad25-4a136a4ec62a";

    // Divine (tier 10, armour set 20) light pieces.
    const DAEDRIC_MAIL_HELMET: &str = "a0c419d0-613c-44fe-91a3-6e48f88e01cc"; // 118.8
    const DAEDRIC_MAIL_ARMOR: &str = "769fdae8-2341-494f-931e-40d8a4468286"; // 207.9
    const DAEDRIC_MAIL_BOOTS: &str = "919009b4-e38c-408b-a972-b873831204bf"; // 84.15
    const DAEDRIC_MAIL_GAUNTLETS: &str = "9586ac2b-5ee1-4377-ae08-04bb61edfba7"; // 84.15
    const ELVEN_HELMET: &str = "4079609b-9692-4742-aab7-6701d9b34d97"; // 118.8, tier 60
    const ELVEN_ARMOR: &str = "5c1d2998-2544-4969-be3e-38171ebdb093"; // 207.9, tier 50
    const ELVEN_BOOTS: &str = "49698526-0c8f-4cd7-bab4-f5c802cbf6ad"; // 84.15, tier 70
    const ELVEN_GAUNTLETS: &str = "e7be6731-5db2-48d7-8072-8bfbf923b25f"; // 84.15, tier 70
    const HIDE_HELMET: &str = "aa96f1a4-9324-4dc6-83a0-5b24dc1b438a"; // 118.8, tier 60
    const DARK_SEDUCER_HELMET: &str = "0c2869fb-3a95-45c6-8dcc-706d43f0fab0"; // 118.8, tier 20
    const DARK_SEDUCER_ARMOR: &str = "1063c3f9-1bbf-4962-b80d-fb9832075c1c"; // 207.9, tier 10
    const ELVEN_SHIELD: &str = "616b64ef-4184-4efb-af55-1a3f122431dc"; // 247.5, tier 80
    const GLASS_SHIELD: &str = "33ffc2ba-10d7-4f2a-9c1c-1dd9667334d6"; // 247.5, tier 40
    const NECKLACE: &str = "54a7fc91-93e7-4908-a29a-0667d0b07179";

    const MATERIAL_RESIST: f32 = 0.0667;

    fn item(template: &str, enchants: &[(&str, u64)]) -> Item {
        Item {
            item_template_id: Uuid::parse_str(template).unwrap(),
            tempering_level: 0,
            durability: 75.0,
            grade: None,
            arcane_tier: None,
            properties: ItemPropertiesAll {
                enchanting: enchants
                    .iter()
                    .map(|(id, tier)| ItemSingleProperty {
                        id: Uuid::parse_str(id).unwrap(),
                        tier: *tier,
                    })
                    .collect(),
                grading: vec![],
            },
        }
    }

    fn wear(items: Vec<Item>, synergy_rank: u8) -> Loadout {
        let mut lo = blades_lib::user_data::Loadout::default();
        for (i, item) in items.into_iter().enumerate() {
            let slot = Uuid::from_u128(0x7090 + i as u128);
            lo.equipped_items.0.insert(
                slot,
                SingleEquippedItem {
                    id: Uuid::from_u128(0x7190 + i as u128),
                    slot,
                    item,
                },
            );
        }
        let inventory = CompleteInventory {
            backpack: Backpack::default(),
            loadout: lo,
            treasury: Treasury::default(),
            overflow_treasury: Treasury::default(),
            backpack_version: 1,
            treasury_version: 0,
        };
        let learned = if synergy_rank > 0 {
            json!({ ENCHANTMENT_SYNERGY: synergy_rank })
        } else {
            json!({})
        };
        let character = CompleteCharacter {
            level: 50,
            equipped_abilities: Value::Null,
            abilities: learned,
            ..Default::default()
        };
        from_character(&character, &inventory)
    }

    fn resist(lo: &Loadout, ty: DamageType) -> f32 {
        lo.resistances
            .iter()
            .filter(|(t, _)| *t == ty)
            .map(|(_, v)| *v)
            .sum()
    }

    fn assert_close(got: f32, want: f32, what: &str) {
        assert!((got - want).abs() < 0.01, "{what}: got {got}, want {want}");
    }

    // ---- regeneration materials: the tier selects the xValue ----------------

    #[test]
    fn elven_set_regenerates_at_the_tier_50_to_70_rate() {
        let lo = wear(
            vec![
                item(ELVEN_HELMET, &[]),
                item(ELVEN_ARMOR, &[]),
                item(ELVEN_BOOTS, &[]),
                item(ELVEN_GAUNTLETS, &[]),
            ],
            0,
        );
        assert_close(
            lo.magicka_regen,
            (118.8 + 207.9 + 84.15 + 84.15) * 0.07,
            "Elven Magicka regeneration",
        );
    }

    #[test]
    fn hide_helmet_regenerates_stamina_at_the_tier_60_rate() {
        let lo = wear(vec![item(HIDE_HELMET, &[])], 0);
        assert_close(lo.stamina_regen, 118.8 * 0.07, "Hide Stamina regeneration");
    }

    #[test]
    fn control_dark_seducer_regeneration_stays_at_the_tier_10_to_30_rate() {
        // Dark Seducer carries regeneration AND a resistance, at tiers 10/20.
        let lo = wear(
            vec![item(DARK_SEDUCER_HELMET, &[]), item(DARK_SEDUCER_ARMOR, &[])],
            0,
        );
        assert_close(lo.stamina_regen, (118.8 + 207.9) * 0.035, "Dark Seducer Stamina");
        assert_close(
            resist(&lo, DamageType::Poison),
            (118.8 + 207.9) * MATERIAL_RESIST,
            "Dark Seducer Poison resistance",
        );
    }

    #[test]
    fn light_shields_regenerate_at_their_own_tier_rate() {
        let elven = wear(vec![item(ELVEN_SHIELD, &[])], 0);
        assert_close(elven.magicka_regen, 247.5 * 0.106, "Elven Shield, tier 80");
        let glass = wear(vec![item(GLASS_SHIELD, &[])], 0);
        assert_close(glass.stamina_regen, 247.5 * 0.053, "Glass Shield, tier 40");
    }

    #[test]
    fn material_regeneration_never_takes_synergy_or_fortify_primary() {
        let set = || {
            vec![
                item(ELVEN_HELMET, &[(FORTIFY_PRIMARY, 10)]),
                item(ELVEN_ARMOR, &[]),
            ]
        };
        assert_close(
            wear(set(), 7).magicka_regen,
            (118.8 + 207.9) * 0.07,
            "same id on two items, rank 7, Fortify Primary on one",
        );
    }

    // ---- resistance materials --------------------------------------------

    #[test]
    fn matching_material_resistances_add_per_piece_without_synergy() {
        let set = || {
            vec![
                item(DAEDRIC_MAIL_HELMET, &[]),
                item(DAEDRIC_MAIL_ARMOR, &[]),
                item(DAEDRIC_MAIL_BOOTS, &[]),
                item(DAEDRIC_MAIL_GAUNTLETS, &[]),
            ]
        };
        let rating = 118.8 + 207.9 + 84.15 + 84.15;
        for rank in [0, 7] {
            let lo = wear(set(), rank);
            assert_close(resist(&lo, DamageType::Fire), rating * MATERIAL_RESIST, "Fire");
            assert_close(
                resist(&lo, DamageType::Slashing),
                rating * MATERIAL_RESIST,
                "Slashing",
            );
        }
    }

    #[test]
    fn material_and_enchanted_resist_fire_add_but_do_not_match() {
        // One Resist Fire enchant beside material Fire on two pieces: different
        // property ids, so no Synergy.
        let lo = wear(
            vec![
                item(DAEDRIC_MAIL_HELMET, &[(RESIST_FIRE, 10)]),
                item(DAEDRIC_MAIL_BOOTS, &[]),
            ],
            7,
        );
        assert_close(
            resist(&lo, DamageType::Fire),
            (118.8 + 84.15) * MATERIAL_RESIST + 67.2,
            "material + lone Resist Fire",
        );
    }

    #[test]
    fn two_enchanted_resist_fire_take_synergy_and_the_material_does_not() {
        let lo = wear(
            vec![
                item(DAEDRIC_MAIL_HELMET, &[(RESIST_FIRE, 10), (FORTIFY_PRIMARY, 10)]),
                item(DAEDRIC_MAIL_BOOTS, &[(RESIST_FIRE, 10)]),
            ],
            7,
        );
        assert_close(
            resist(&lo, DamageType::Fire),
            (118.8 + 84.15) * MATERIAL_RESIST + 67.2 * 1.40 + 67.2 * 1.25,
            "material + two Resist Fire (FP on the helmet)",
        );
    }

    #[test]
    fn material_slashing_and_a_secondary_resist_slashing_add() {
        let lo = wear(
            vec![item(DAEDRIC_MAIL_ARMOR, &[(RESIST_SLASHING, 10), (FORTIFY_PRIMARY, 10)])],
            7,
        );
        // A secondary: Fortify Primary does not raise it; a lone copy, no Synergy.
        assert_close(
            resist(&lo, DamageType::Slashing),
            207.9 * MATERIAL_RESIST + 16.8,
            "material + Resist Slashing",
        );
    }

    #[test]
    fn necklace_mercy_sits_beside_the_material_resistance() {
        let lo = wear(
            vec![
                item(DAEDRIC_MAIL_ARMOR, &[(PHYSICAL_MERCY, 10)]),
                item(NECKLACE, &[(PHYSICAL_MERCY, 10)]),
            ],
            7,
        );
        assert_close(lo.mercy_physical, 2.0 * 25.2 * 1.25, "Physical Mercy x2");
        assert_close(
            resist(&lo, DamageType::Slashing),
            207.9 * MATERIAL_RESIST,
            "material Slashing unchanged by Mercy",
        );
    }
}

/// Matching Set (`3dcb91c5-…`) over Newblades item clones (`itemClones` in
/// newblades_content.json). A clone is a retail armour piece under its own
/// template uid; it must count as its base's armour set, so a set made of clones,
/// or of clones mixed with retail pieces of the same set, pays Matching Set
/// exactly as the all-retail set does — and a clone of a piece from another set
/// breaks the set exactly as that retail piece would.
///
/// The set test reads `gamedata::armor(template).armor_set`; `armor()` resolves a
/// clone to its base through `newblades_content::base_template_str`. The clones
/// come from the production loader (see `clone_registry_fixture`).
#[cfg(test)]
mod clone_matching_set {
    use super::*;
    use blades_lib::user_data::{
        Backpack, CompleteInventory, Item, ItemPropertiesAll, SingleEquippedItem, Treasury,
    };
    use serde_json::json;

    const MATCHING_SET: &str = "3dcb91c5-2279-4003-b6a6-53eac6fb86c8";

    // Retail Dragonplate, armorSet 10, slots 1 / 3 / 4 / 7.
    const HELMET: &str = "a7630f30-40c4-4485-afee-eeeb95fb397d";
    const CUIRASS: &str = "b0af182d-d15f-4fed-8be5-b09a3ee02eb2";
    const GAUNTLETS: &str = "207acfa0-2d32-4db6-8778-216dbe3a0e8e";
    const BOOTS: &str = "01d19d80-cd29-4afc-80d1-0d8ff4a0219f";
    /// Retail Daedric Mail Helmet, armorSet 20.
    const DAEDRIC_HELMET: &str = "a0c419d0-613c-44fe-91a3-6e48f88e01cc";

    // Their clones. The cuirass clone is the COMMITTED one (Flappety's trophy);
    // the rest are test-only (testdata/clone_sets_registry.json).
    const CLONE_HELMET: &str = "c10e5e70-0000-4000-8000-000000000001";
    const CLONE_CUIRASS: &str = "d63185ce-5616-4eec-aa56-e9be159ca82a";
    const CLONE_GAUNTLETS: &str = "c10e5e70-0000-4000-8000-000000000004";
    const CLONE_BOOTS: &str = "c10e5e70-0000-4000-8000-000000000007";
    const CLONE_DAEDRIC_HELMET: &str = "c10e5e70-0000-4000-8000-000000000020";

    const RETAIL: [&str; 4] = [HELMET, CUIRASS, GAUNTLETS, BOOTS];
    const CLONES: [&str; 4] = [CLONE_HELMET, CLONE_CUIRASS, CLONE_GAUNTLETS, CLONE_BOOTS];

    /// A level-50 character with Matching Set rank 9 wearing `templates`, built
    /// by the production loadout builder.
    fn wear(templates: &[&str]) -> Loadout {
        super::super::clone_registry_fixture::install();
        let mut inv = blades_lib::user_data::Loadout::default();
        for (i, t) in templates.iter().enumerate() {
            let slot = Uuid::from_u128(1000 + i as u128);
            inv.equipped_items.0.insert(
                slot,
                SingleEquippedItem {
                    id: Uuid::from_u128(2000 + i as u128),
                    slot,
                    item: Item {
                        item_template_id: Uuid::parse_str(t).unwrap(),
                        tempering_level: 0,
                        durability: 100.0,
                        grade: None,
                        arcane_tier: None,
                        properties: ItemPropertiesAll::default(),
                    },
                },
            );
        }
        let inventory = CompleteInventory {
            backpack: Backpack::default(),
            loadout: inv,
            treasury: Treasury::default(),
            overflow_treasury: Treasury::default(),
            backpack_version: 1,
            treasury_version: 0,
        };
        let character = CompleteCharacter {
            level: 50,
            abilities: json!({ MATCHING_SET: 9 }),
            ..Default::default()
        };
        from_character(&character, &inventory)
    }

    /// The all-retail baseline every clone combination is compared with.
    fn retail_set() -> Loadout {
        let lo = wear(&RETAIL);
        assert!(
            lo.perks.matching_set_armor > 0.0,
            "baseline: full retail Dragonplate must pay Matching Set"
        );
        lo
    }

    #[test]
    fn a_full_set_of_clones_pays_matching_set_like_retail() {
        let retail = retail_set();
        // CONTROL: no clone is a row of the retail armour table; only the registry
        // can make them armour at all.
        for c in CLONES {
            assert!(gamedata::ARMORS.iter().all(|a| a.uuid != c), "{c}");
        }
        let clones = wear(&CLONES);
        assert_eq!(
            clones.perks.matching_set_armor, retail.perks.matching_set_armor,
            "a set made entirely of Dragonplate clones is a Dragonplate set"
        );
        assert_eq!(clones.armor_rating, retail.armor_rating);
    }

    #[test]
    fn every_mix_of_clone_and_retail_pieces_pays_matching_set_like_retail() {
        let retail = retail_set();
        // All 16 per-slot choices of clone or retail (0b0000 = all retail,
        // 0b1111 = all clones).
        for mask in 0u8..16 {
            let pieces: Vec<&str> = (0..4)
                .map(|i| {
                    if mask & (1 << i) != 0 {
                        CLONES[i]
                    } else {
                        RETAIL[i]
                    }
                })
                .collect();
            let lo = wear(&pieces);
            assert_eq!(
                lo.perks.matching_set_armor, retail.perks.matching_set_armor,
                "mask {mask:04b}: {pieces:?}"
            );
            assert_eq!(lo.armor_rating, retail.armor_rating, "mask {mask:04b}");
        }
    }

    /// CONTROL: a clone of a piece from a DIFFERENT set breaks the set, exactly
    /// as that retail piece does — clones inherit their base's set, not "any set".
    #[test]
    fn a_clone_from_another_set_breaks_the_set_like_its_base() {
        assert_eq!(gamedata::armor(DAEDRIC_HELMET).unwrap().armor_set, 20);
        let retail_mixed = wear(&[DAEDRIC_HELMET, CUIRASS, GAUNTLETS, BOOTS]);
        assert_eq!(retail_mixed.perks.matching_set_armor, 0.0);

        for rest in [&RETAIL[1..], &CLONES[1..]] {
            let mut pieces = vec![CLONE_DAEDRIC_HELMET];
            pieces.extend_from_slice(rest);
            let lo = wear(&pieces);
            assert_eq!(lo.perks.matching_set_armor, 0.0, "{pieces:?}");
            assert_eq!(lo.armor_rating, retail_mixed.armor_rating, "{pieces:?}");
        }
    }

    /// Champion's Breastplate (#731, d206) "counts as Dragonplate for the Matching
    /// Set perk": with retail Dragonplate helmet, gauntlets and boots it pays
    /// Matching Set exactly as the all-retail set. The Hero's Helm (base
    /// Dragonplate Helmet) counts too, alone and together with the breastplate.
    #[test]
    fn champions_breastplate_counts_as_dragonplate_for_matching_set() {
        use blades_lib::game_data::newblades_content::happy_hour_trophies as hh;
        let retail = retail_set();
        for pieces in [
            [HELMET, hh::CHAMPIONS_BREASTPLATE, GAUNTLETS, BOOTS],
            [hh::HEROS_HELM, CUIRASS, GAUNTLETS, BOOTS],
            [hh::HEROS_HELM, hh::CHAMPIONS_BREASTPLATE, GAUNTLETS, BOOTS],
        ] {
            let lo = wear(&pieces);
            assert_eq!(
                lo.perks.matching_set_armor, retail.perks.matching_set_armor,
                "{pieces:?}"
            );
            assert_eq!(lo.armor_rating, retail.armor_rating, "{pieces:?}");
        }
        // CONTROL: the breastplate's LOOK, the retail Enforcer's Breastplate
        // (armorSet 5), breaks the set: the trophy counts by its base, not its art.
        let enforcer = wear(&[
            HELMET,
            "9a92d6dc-4167-4f65-9541-37abdcdccaa3",
            GAUNTLETS,
            BOOTS,
        ]);
        assert_eq!(enforcer.perks.matching_set_armor, 0.0);
    }

    /// The Hero's weapons in hand at Mythical (tempering 10) deal exactly their
    /// Dragonbone base's damage and block, by the production loadout builder.
    #[test]
    fn the_heros_weapons_wield_like_their_dragonbone_bases_at_mythical() {
        use blades_lib::game_data::newblades_content::happy_hour_trophies as hh;
        let wield = |template: &str| {
            super::super::clone_registry_fixture::install();
            let mut inv = blades_lib::user_data::Loadout::default();
            let slot = Uuid::from_u128(3000);
            inv.equipped_items.0.insert(
                slot,
                SingleEquippedItem {
                    id: Uuid::from_u128(3001),
                    slot,
                    item: Item {
                        item_template_id: Uuid::parse_str(template).unwrap(),
                        tempering_level: 10,
                        durability: 100.0,
                        grade: None,
                        arcane_tier: Some(2),
                        properties: ItemPropertiesAll::default(),
                    },
                },
            );
            let inventory = CompleteInventory {
                backpack: Backpack::default(),
                loadout: inv,
                treasury: Treasury::default(),
                overflow_treasury: Treasury::default(),
                backpack_version: 1,
                treasury_version: 0,
            };
            let character = CompleteCharacter {
                level: 10,
                ..Default::default()
            };
            from_character(&character, &inventory)
        };
        for (clone, base) in [
            (hh::HEROS_KNIFE, "03b1e366-3d2a-48b8-99f2-f06be005e207"),
            (hh::HEROS_CLAYMORE, "dad106ff-62e9-4d23-b7a7-e897b554bd5d"),
            (hh::HEROS_BLADE, "c4e077d7-2a55-4b4d-a5b8-bcec9121d3d6"),
        ] {
            let (c, b) = (wield(clone), wield(base));
            assert_eq!(c.weapon_template.map(|w| w.uuid), Some(base));
            assert_eq!(c.weapon.base_by_type, b.weapon.base_by_type, "{clone}");
            assert_eq!(c.block_rating, b.block_rating, "{clone}");
            // CONTROL: Mythical is stronger than untempered.
            let fresh = gamedata::weapon(base).unwrap();
            assert!(c.weapon.base_by_type[0].1 > fresh.base_damage, "{clone}");
        }
    }

    /// CONTROL: the same four pieces under template uids the registry does NOT
    /// list are not armour at all, so no set — the clone result above comes from
    /// the registry's base resolution, not from the uid shape or the slots.
    #[test]
    fn unregistered_templates_do_not_pay_matching_set() {
        let unregistered = [
            "c10e5e70-0000-4000-8000-0000000000f1",
            "c10e5e70-0000-4000-8000-0000000000f3",
            "c10e5e70-0000-4000-8000-0000000000f4",
            "c10e5e70-0000-4000-8000-0000000000f7",
        ];
        let lo = wear(&unregistered);
        assert_eq!(lo.perks.matching_set_armor, 0.0);
        assert!(retail_set().perks.matching_set_armor > 0.0);
    }
}
