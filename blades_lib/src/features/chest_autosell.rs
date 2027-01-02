//! "Dismantle gear from chests" — tracker #882, HauDrauf's rule of 2026-12-17,
//! changed on board 45 (2027-01-02) from gold to materials.
//!
//! > Nur neu erhaltene Truhen: … die Gegenstände erscheinen nicht im Inventar.
//! > Alles, was man schon besitzt, bleibt unberührt. Es soll für alle gelten,
//! > und der Schalter muss erst vom Spieler aktiviert werden. (#882)
//!
//! > Alles bringt nur Materialien. (board 45)
//!
//! A per-account opt-in (default OFF, stored by the server crate; the module
//! keeps its #882 name). With it ON, the gear a chest rolls — every instanced
//! item: weapon (2), armour (3), shield (9), ring (10), jewellery (11), see
//! [`crate::economy::bucket_for_template`] — is taken out of the chest's
//! `reward.items` and its salvage yield is added to the chest's
//! `stackable_items`. Everything else (gold, gems, materials, soul gems,
//! potions, ...) is untouched, and nothing already in the inventory is read or
//! written: this works on the freshly rolled reward only, before it is applied.
//!
//! THE YIELD is [`salvage::salvage_reward`], the function behind `POST /salvages`,
//! at the item's tempering level, with the caller's `pick` roll (the server
//! seeds it by the item's id, exactly as the supporter salvage agent does). So a
//! dismantled piece gives what salvaging it at the smithy would, and never gold.
//! Until board 45 the switch paid the merchant sell price in gold instead.
//!
//! THE WIRE stays consistent by construction: the chest's response carries the
//! same `reward` that is applied, so the reward screen lists the materials and
//! never an item that did not reach the backpack.
//!
//! WHAT IS KEPT. An item whose template the game data cannot name, or that has
//! no salvage recipe (rings, necklaces and artifacts: the APK ships no salvage
//! recipe for them, so the game cannot dismantle them), is delivered as
//! before rather than turned into nothing. Anything else HauDrauf later wants
//! kept goes in [`KEEP_IN_INVENTORY`].

use std::collections::{BTreeMap, HashMap};

use uuid::Uuid;

use crate::economy::{ItemBucket, RewardGrant, bucket_for_template};
use crate::features::salvage;
use crate::game_data::GameDataItem;

/// Gear the switch never dismantles, even when on.
pub struct Keep {
    /// Keep every artifact ([`crate::features::store_bundles::ARTIFACT_TEMPLATES`]).
    /// Artifacts have no salvage recipe, so they are kept anyway.
    pub artifacts: bool,
    /// Keep these templates (e.g. Divine pieces). Matched on the template id and
    /// on its retail base, so a newblades clone of a kept template is kept too.
    pub templates: &'static [Uuid],
}

/// THE exclusion list (#882). Empty by HauDrauf's rule.
pub const KEEP_IN_INVENTORY: Keep = Keep {
    artifacts: false,
    templates: &[],
};

/// What one chest's dismantling did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Dismantled {
    /// Items taken out of the reward.
    pub items: usize,
    /// Materials added to the reward for them, template -> units.
    pub materials: BTreeMap<Uuid, u64>,
}

/// The two tables dismantling needs, borrowed from the server's globals.
pub struct ChestAutosell<'a> {
    /// Item types, to tell gear from everything else.
    pub items: &'a HashMap<Uuid, GameDataItem>,
    /// The captured salvage fallback (`static_data.salvage_recipes`), as
    /// `POST /salvages` uses it.
    pub salvage: &'a HashMap<Uuid, HashMap<Uuid, u64>>,
}

impl ChestAutosell<'_> {
    /// Dismantle the gear in ONE chest's freshly rolled `reward` into its
    /// salvage materials. `pick(item_id, lo, hi)` is the uniform roll.
    ///
    /// Call this on chest loot only — never on a reward that also carries an
    /// authored item (a gift's own weapon), which is not chest loot.
    pub fn dismantle_gear(
        &self,
        reward: &mut RewardGrant,
        pick: &mut impl FnMut(Uuid, u64, u64) -> u64,
    ) -> Dismantled {
        self.dismantle_gear_keeping(reward, &KEEP_IN_INVENTORY, pick)
    }

    fn dismantle_gear_keeping(
        &self,
        reward: &mut RewardGrant,
        keep: &Keep,
        pick: &mut impl FnMut(Uuid, u64, u64) -> u64,
    ) -> Dismantled {
        let mut out = Dismantled::default();
        reward.items.retain(|ri| {
            let template = ri.item.item_template_id;
            let base = crate::game_data::newblades_content::base_template(template);
            if keep.templates.contains(&template) || keep.templates.contains(&base) {
                return true;
            }
            if keep.artifacts
                && (crate::features::store_bundles::is_artifact(&template)
                    || crate::features::store_bundles::is_artifact(&base))
            {
                return true;
            }
            let is_gear = bucket_for_template(template, self.items)
                .or_else(|| bucket_for_template(base, self.items))
                == Some(ItemBucket::Instance);
            if !is_gear || salvage::recipe_for_item(&template).is_none() {
                return true;
            }
            let one = salvage::SalvagedItem {
                // Nil: the item's own recipe, exactly what the client names.
                recipe_id: Uuid::nil(),
                item_template_id: template,
                tempering_level: ri.item.tempering_level,
            };
            let id = ri.id;
            let yielded =
                salvage::salvage_reward(&[one], self.salvage, &mut |lo, hi| pick(id, lo, hi));
            for (t, n) in yielded.stackable_items {
                *out.materials.entry(t).or_insert(0) += n;
            }
            out.items += 1;
            false
        });
        for (t, n) in &out.materials {
            let have = reward.stackable_items.entry(*t).or_insert(0);
            *have = have.saturating_add(*n);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::economy::{GOLD, RewardItem};
    use crate::user_data::{Item, ItemPropertiesAll};

    /// A real APK template with a salvage recipe (Captain Kordan's Saber).
    const SABER: Uuid = uuid::uuid!("ebea463a-8084-400c-b583-6fab3fab0258");
    const NO_RECIPE_RING: Uuid = Uuid::from_u128(0xA_0001);
    const UNKNOWN: Uuid = Uuid::from_u128(0xDEAD);
    const SOUL_GEM: Uuid = Uuid::from_u128(0x7_0001);
    const GEMS: Uuid = Uuid::from_u128(0x470c8f58_a8dd_4c07_8c92_843b785e1139);

    fn items() -> HashMap<Uuid, GameDataItem> {
        [(SABER, 2), (NO_RECIPE_RING, 10), (SOUL_GEM, 7)]
            .into_iter()
            .map(|(id, t)| {
                (
                    id,
                    GameDataItem {
                        name: format!("{id}"),
                        r#type: t,
                    },
                )
            })
            .collect()
    }

    fn gear(n: u128, template: Uuid, temper: u64) -> RewardItem {
        RewardItem {
            id: Uuid::from_u128(n),
            item: Item {
                item_template_id: template,
                tempering_level: temper,
                durability: 100.0,
                grade: None,
                arcane_tier: None,
                properties: ItemPropertiesAll::default(),
            },
        }
    }

    fn chest() -> RewardGrant {
        RewardGrant {
            currencies: HashMap::from([(GOLD, 1000), (GEMS, 2)]),
            stackable_items: HashMap::from([(SOUL_GEM, 3)]),
            items: vec![gear(1, SABER, 0), gear(2, SABER, 3)],
            character_xp: 50,
            ..Default::default()
        }
    }

    /// The minimum of each output of the saber's recipe at `temper`.
    fn minimum(temper: usize, into: &mut BTreeMap<Uuid, u64>) {
        let r = salvage::recipe_for_item(&SABER).unwrap();
        for o in &r.levels[temper.min(r.levels.len() - 1)] {
            *into.entry(o.item_template_id).or_insert(0) += o.min;
        }
    }

    #[test]
    fn gear_becomes_salvage_materials_never_gold_and_everything_else_stays() {
        let i = items();
        let salvage_table = HashMap::new();
        let autosell = ChestAutosell {
            items: &i,
            salvage: &salvage_table,
        };
        let mut reward = chest();
        let before = reward.clone();
        let mut seen = Vec::new();
        let d = autosell.dismantle_gear(&mut reward, &mut |id, lo, _hi| {
            seen.push(id);
            lo
        });
        let mut want = BTreeMap::new();
        minimum(0, &mut want);
        minimum(3, &mut want);
        want.retain(|_, n| *n > 0);
        assert_eq!(d.items, 2);
        assert_eq!(
            d.materials, want,
            "the salvage table's yield per temper level"
        );
        assert!(seen.contains(&Uuid::from_u128(1)) && seen.contains(&Uuid::from_u128(2)));
        assert!(
            reward.items.is_empty(),
            "no gear left to reach the inventory"
        );
        assert_eq!(reward.currencies, before.currencies, "no gold for the gear");
        assert_eq!(reward.stackable_items[&SOUL_GEM], 3);
        for (t, n) in &want {
            assert_eq!(
                reward.stackable_items.get(t).copied().unwrap_or(0),
                *n + before.stackable_items.get(t).copied().unwrap_or(0)
            );
        }
        assert_eq!(reward.character_xp, 50);
    }

    #[test]
    fn a_chest_without_gear_is_unchanged() {
        let i = items();
        let salvage_table = HashMap::new();
        let autosell = ChestAutosell {
            items: &i,
            salvage: &salvage_table,
        };
        let mut no_gear = RewardGrant {
            items: vec![],
            ..chest()
        };
        let before = no_gear.clone();
        assert_eq!(
            autosell.dismantle_gear(&mut no_gear, &mut |_, lo, _| lo),
            Dismantled::default()
        );
        assert_eq!(no_gear, before);
    }

    #[test]
    fn unsalvageable_and_unknown_templates_are_delivered_not_destroyed() {
        let i = items();
        let salvage_table = HashMap::new();
        let autosell = ChestAutosell {
            items: &i,
            salvage: &salvage_table,
        };
        let artifact = crate::features::store_bundles::ARTIFACT_TEMPLATES[0];
        let mut reward = RewardGrant {
            items: vec![
                gear(3, NO_RECIPE_RING, 0),
                gear(4, UNKNOWN, 0),
                gear(5, artifact, 0),
            ],
            ..Default::default()
        };
        let before = reward.clone();
        assert_eq!(
            autosell.dismantle_gear(&mut reward, &mut |_, lo, _| lo),
            Dismantled::default()
        );
        assert_eq!(reward, before, "nothing changes, not even an empty line");
    }

    #[test]
    fn the_keep_list_keeps_a_template() {
        let i = items();
        let salvage_table = HashMap::new();
        let autosell = ChestAutosell {
            items: &i,
            salvage: &salvage_table,
        };
        assert!(!KEEP_IN_INVENTORY.artifacts && KEEP_IN_INVENTORY.templates.is_empty());
        static KEEP_SABER: [Uuid; 1] = [SABER];
        let mut kept = RewardGrant {
            items: vec![gear(6, SABER, 0)],
            ..Default::default()
        };
        let keep = Keep {
            artifacts: false,
            templates: &KEEP_SABER,
        };
        assert_eq!(
            autosell.dismantle_gear_keeping(&mut kept, &keep, &mut |_, lo, _| lo),
            Dismantled::default()
        );
        assert_eq!(kept.items.len(), 1);
    }

    /// The real committed tables (`parsed.json` item types + the APK salvage
    /// table) dismantle real captured chest gear, so the switch works on prod
    /// rather than silently keeping everything, and never touches the gold.
    #[test]
    fn committed_tables_dismantle_real_chest_gear() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../deploy/static/");
        let read = |name: &str| -> serde_json::Value {
            serde_json::from_reader(std::io::BufReader::new(
                std::fs::File::open(format!("{dir}{name}")).expect("file is committed"),
            ))
            .expect("file parses")
        };
        let game_data: crate::game_data::GameData =
            serde_json::from_value(read("parsed.json")).expect("parsed.json is GameData");
        let salvage_table = HashMap::new();
        let autosell = ChestAutosell {
            items: &game_data.items_template,
            salvage: &salvage_table,
        };
        let loots: serde_json::Value =
            serde_json::from_str(include_str!("../../../server/src/chest_loots.json")).unwrap();
        let (mut total, mut taken) = (0, 0);
        for tier in loots["tiers"].as_object().unwrap().values() {
            for sample in tier.as_array().unwrap() {
                let mut reward: RewardGrant =
                    serde_json::from_value(sample["reward"].clone()).unwrap();
                let before = reward.clone();
                total += before.items.len();
                let d = autosell.dismantle_gear(&mut reward, &mut |_, lo, _| lo);
                taken += d.items;
                assert_eq!(reward.items.len() + d.items, before.items.len());
                assert_eq!(reward.currencies, before.currencies, "never gold");
                for (t, n) in &before.stackable_items {
                    assert!(reward.stackable_items[t] >= *n);
                }
            }
        }
        assert!(total > 100, "chest samples carry gear ({total})");
        // The rest is jewellery (and artifacts): the APK ships no salvage
        // recipe for rings or necklaces, so the game cannot dismantle them and
        // they are delivered (789 of 889 samples dismantled).
        assert!(
            taken * 100 >= total * 85,
            "{taken} of {total} captured chest items were dismantled"
        );
    }
}
