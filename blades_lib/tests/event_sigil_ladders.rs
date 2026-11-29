//! Every event template's Sigil ladder follows its quest's APK rarity (report #672).
//!
//! Retail's Sigil ladder is a function of the event quest's rarity and the
//! character's level band, nothing else: all 39 captured events match the
//! `SIGIL_BANDS` row of their rarity in `script/extract_event_level_bands.py`.
//! The seven AUTHORED templates (report #189) were copied whole from an uncommon
//! event, so five legendary events and one rare one paid the uncommon ladder —
//! 50 Sigils at the top band where retail paid 100 or 66. This pins every
//! template, captured or authored, to its rarity's rows so a future copy cannot
//! drift the same way.

use blades_lib::static_data::{EventQuestTemplate, EventQuestsData};
use std::collections::HashMap;
use uuid::Uuid;

const SIGIL: &str = "c64bcb53-41f4-41ba-892a-fe2cca423caa";

#[derive(Debug, Clone, Copy, PartialEq)]
enum Rarity {
    Uncommon,
    Rare,
    Epic,
    Legendary,
}
use Rarity::*;

/// `SIGIL_BANDS` of `script/extract_event_level_bands.py`, one row per level band
/// (minLevel 1, 16, 26, 36, 46). Legendary's band 1 was never captured; the
/// captured legendary templates derive it from band 2, so it is band 2's row.
fn sigil_bands(r: Rarity) -> [[u64; 5]; 5] {
    match r {
        Uncommon => [
            [1, 2, 5, 7, 10],
            [1, 3, 6, 9, 12],
            [1, 4, 7, 11, 16],
            [1, 4, 8, 12, 18],
            [1, 4, 9, 14, 22],
        ],
        Rare => [
            [3, 4, 7, 10, 15],
            [3, 6, 9, 12, 16],
            [3, 6, 9, 15, 21],
            [3, 6, 10, 16, 24],
            [3, 6, 12, 18, 27],
        ],
        Epic => [
            [4, 5, 8, 12, 17],
            [4, 6, 10, 14, 20],
            [4, 7, 11, 17, 24],
            [4, 7, 12, 19, 29],
            [4, 8, 14, 22, 34],
        ],
        Legendary => [
            [5, 8, 12, 18, 26],
            [5, 8, 12, 18, 26],
            [5, 8, 14, 21, 32],
            [5, 9, 15, 24, 37],
            [5, 9, 16, 27, 43],
        ],
    }
}

/// The APK's rarity for every event quest that `event_quests.json` carries
/// (`reference/game-defs/quests.json` "rarity"; the template's objective uuid
/// resolves to exactly one APK quest). A template missing here fails the test:
/// add its rarity from the APK, not from the template it was copied from.
const RARITY: &[(&str, Rarity)] = &[
    ("7f0d1508-312b-4036-970f-ff5f4c342526", Uncommon), // EQ01 The Spectral Forest
    ("260f2cdf-adea-4ad1-b221-8c4cb8abaefe", Rare),     // EQ02 Frigid Corruption
    ("1f26d523-f182-436a-9f50-f99fffd51b66", Epic),     // EQ03 The Impenetrable Grove
    ("90f184df-71e7-43a3-abf8-09a639fa2431", Epic),     // EQ04 The Pit of Pestilence
    ("a846b491-b439-447d-a8a1-9c2611522610", Rare),     // EQ05 The Eldritch Grotto
    ("5675e806-8842-4791-870f-d8558ba035ec", Uncommon), // EQ06 The Sundered Caves
    ("6249e106-70f7-4395-8a19-3211a312bb0e", Uncommon), // EQ07 The Purifying Flames
    ("beb2284b-9525-4bfa-83bd-5ed6e089c97c", Uncommon), // EQ08 A Blizzard of Blades
    ("838e49aa-6139-4938-84d3-e09e1da80ae8", Uncommon), // EQ09 Vault of Lightning
    ("0dd37f6b-28ad-4cb7-8e12-2ebbf43fb366", Rare),     // EQ10 Sticks and Stones
    ("4f562a99-d298-486c-b3f5-1e3188e85db2", Uncommon), // EQ11 Crypt of Flames
    ("8ef9fad8-e7f6-4f7e-90e3-b0d2daf782bd", Uncommon), // EQ12 The Blade's Edge
    ("31baf922-2b1a-4605-ae52-4946e26994c6", Uncommon), // EQ13 The Thunder and the Fury
    ("61f7a386-dd0c-4119-acf6-7f41a9c5b62b", Rare),     // EQ14 Golden Madness
    ("e8f3614c-8672-4f77-9dad-4b400676f4b6", Rare),     // EQ15 A Battle Unceasing
    ("26eb6ab5-2d8c-4993-820e-ada79f6f00a8", Epic),     // EQ16 Wrath of the Undying
    ("7486296a-335a-4b46-aee1-5102090ce34f", Epic),     // EQ19 Saints' Revenge
    ("e5b3c53d-a3af-409e-9f50-2c0a65227e25", Legendary), // EQ20 Oblivion's Call
    ("ff662bf7-a7fa-4ba7-9107-a8556db391e1", Uncommon), // EQ21 The Lich's Tower
    ("bd05e8f6-439a-4c77-919e-edf33595c044", Uncommon), // EQ22 Rage of the Ayleids
    ("2d1200ee-ecb8-4ea6-9892-54d1f538d83d", Rare),     // EQ23 The Web Mother's Trap
    ("816ff4c8-b56f-4645-bd2a-29bc7c1baf96", Rare),     // EQ24 Death's Shadow
    ("a85408a6-7107-433d-b616-50105080574e", Rare),     // EQ25 Servants of the Blue God
    ("f4023a38-195a-4977-bfbc-f443a257566f", Epic),     // EQ26 Fortress of the Savage Throne
    ("a008cbbc-a164-4183-8b69-470ac8cd5707", Rare),     // EQ27 Fire and Ice
    ("3405ea07-6655-49c0-b149-b0e19f9f1c85", Rare),     // EQ28 The Trickster (authored)
    ("fbeeaa85-13ae-479a-a751-5625688d682d", Rare),     // EQ29 Unholy Quickenings
    ("11ffa10c-f587-432b-8901-fde27f37f65a", Legendary), // EQ30 Spirit of the Hunt (authored)
    ("79cef1e4-0aa3-4c3e-bfba-385f0bf62405", Epic),     // EQ31 Trapped!
    ("2290ab73-8f56-4dba-a4f0-7a23270eb93c", Uncommon), // EQ32 The Biting Blade
    ("9181f784-9eb8-4872-953d-30ba8b6bc9d1", Legendary), // EQ33 Gauntlet of the Impenitent
    ("a1aafdc9-a35c-45c9-89f6-27f7d3a628e6", Uncommon), // EQ34 Prisoner of the Golden Keep
    ("cd66c93c-5086-4311-b0f6-e90af54099b2", Epic),     // EQ35 A Darker Dungeon
    ("e2bda86c-0f80-43e4-9394-cdbff00a34c1", Uncommon), // EQ36 Return to the Wizard's Tower
    ("ed1414eb-e94f-4d02-90e7-041ecc2b73d3", Uncommon), // EQ37 Children of Muluk
    ("c08cf606-e3e8-42ed-adc3-f5d5af7e2490", Legendary), // EQ38 Attack of the Spell Casters (authored)
    ("c23cd046-a7f1-431b-9c14-5b023d6a104b", Uncommon),  // EQ39 The Trap (authored)
    ("f116b952-9932-4b1a-b20d-246ca2945bb4", Legendary), // EQ40 Season of the Witch (authored)
    ("41aef1a7-bbf7-4f32-9eb5-9cf6fe5332a0", Legendary), // EQ41 Feats of Strength (authored)
    ("b82b5384-5d68-4703-9450-1815f6d7d28b", Legendary), // EQ42 The Long Night (authored)
    ("01121c2f-6806-4b8c-998e-adc5d0e21db7", Uncommon),  // EQ43 The Beast in the Shadows
    ("6fe1271e-66eb-4f71-aa23-4576710e071f", Uncommon),  // EQ44 The Ancient One
    ("be7732ad-2ff0-4fb4-8684-e2f6d089965e", Uncommon),  // EQ45 The Green and the Black
    ("cbc5a18d-42ae-4c3f-a48d-7d7a6da9c42c", Uncommon),  // EQ46 Kill It With Fire
    ("9c9cf9d4-c8f1-4ae8-9868-0ce695e9509b", Uncommon),  // EQ47 The Noxious Menagerie
    ("7f07d85f-f4ed-4762-b670-79e36b224902", Uncommon),  // EQ48 Curse of the Ayleids
];

fn templates() -> HashMap<Uuid, EventQuestTemplate> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../deploy/static/event_quests.json"
    );
    let raw = std::fs::read_to_string(path).expect("deploy/static/event_quests.json");
    serde_json::from_str::<EventQuestsData>(&raw)
        .expect("event_quests.json deserializes")
        .templates
}

fn sigils<'a>(tiers: impl Iterator<Item = &'a HashMap<Uuid, u64>>) -> Vec<u64> {
    let s = Uuid::parse_str(SIGIL).unwrap();
    tiers.map(|m| m.get(&s).copied().unwrap_or(0)).collect()
}

#[test]
fn every_event_template_pays_the_sigil_ladder_of_its_rarity() {
    let templates = templates();
    let rarity: HashMap<Uuid, Rarity> = RARITY
        .iter()
        .map(|(id, r)| (Uuid::parse_str(id).unwrap(), *r))
        .collect();
    let mut bad = Vec::new();
    for (id, t) in &templates {
        let Some(&r) = rarity.get(id) else {
            bad.push(format!("{id}: no APK rarity in this test's RARITY table"));
            continue;
        };
        let rows = sigil_bands(r);
        let is_row = |s: &[u64]| rows.iter().any(|row| row[..] == *s);

        let mins: Vec<i64> = t.level_bands.iter().map(|b| b.min_level).collect();
        if mins != [1, 16, 26, 36, 46] {
            bad.push(format!("{id}: levelBands minLevels {mins:?}"));
            continue;
        }
        for (i, b) in t.level_bands.iter().enumerate() {
            let got = sigils(b.rewards.iter().map(|g| &g.stackable_items));
            if got != rows[i] {
                bad.push(format!(
                    "{id} ({r:?}) band {i}: {got:?}, want {:?}",
                    rows[i]
                ));
            }
        }
        // The payout path: the band an instance is minted at, per level.
        for (level, want) in [
            (1, 0),
            (15, 0),
            (16, 1),
            (25, 1),
            (26, 2),
            (35, 2),
            (36, 3),
            (44, 3),
            (45, 4),
            (100, 4),
        ] {
            let got = t
                .band_for_level(level)
                .map(|b| sigils(b.rewards.iter().map(|g| &g.stackable_items)));
            if got.as_deref() != Some(&rows[want][..]) {
                bad.push(format!(
                    "{id} ({r:?}) level {level}: {got:?}, want {:?}",
                    rows[want]
                ));
            }
        }
        // The template-level fallbacks (an instance row without its own ladder):
        // each is one band of the template's own rarity, never another rarity's.
        let wire = sigils(t.rewards.iter().map(|g| &g.stackable_items));
        if !is_row(&wire) {
            bad.push(format!(
                "{id} ({r:?}) rewards[]: {wire:?} is not a {r:?} row"
            ));
        }
        let paid: Vec<u64> = (0..t.milestone_count())
            .map(|n| {
                let g = t.payout(n).unwrap_or_default();
                sigils([&g.currencies, &g.stackable_items].into_iter())
                    .iter()
                    .sum()
            })
            .collect();
        // payableRewards is the modal `/complete` body PER completion index, so a
        // captured template can mix bands across tiers (EQ03, EQ04 and EQ35 pay
        // 4, 8, 11, 17, 24: tier 1 from band 5, the rest from band 3). Each tier
        // must still be a value its rarity pays at that tier, in some band.
        let tier_ok = paid.len() == 5
            && paid
                .iter()
                .enumerate()
                .all(|(n, v)| rows.iter().any(|row| row[n] == *v));
        if !tier_ok {
            bad.push(format!(
                "{id} ({r:?}) payableRewards: {paid:?} has a tier no {r:?} band pays"
            ));
        }
    }
    assert!(
        bad.is_empty(),
        "{} Sigil ladder mismatch(es):\n{}",
        bad.len(),
        bad.join("\n")
    );
    assert_eq!(
        templates.len(),
        RARITY.len(),
        "RARITY lists a template the file lacks"
    );
}
