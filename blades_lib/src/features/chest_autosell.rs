//! "Auto-sell gear from chests" — tracker #882, HauDrauf's rule of 2026-12-17.
//!
//! > Nur neu erhaltene Truhen: beim Öffnen wird der Wert von Schmuck, Waffen und
//! > Rüstung als Gold gutgeschrieben, und die Gegenstände erscheinen nicht im
//! > Inventar. Alles, was man schon besitzt, bleibt unberührt. Es soll für alle
//! > gelten, und der Schalter muss erst vom Spieler aktiviert werden.
//!
//! A per-account opt-in (default OFF, stored by the server crate). With it ON, the
//! gear a chest rolls — every instanced item: weapon (2), armour (3), shield (9),
//! ring (10), jewellery (11), see [`crate::economy::bucket_for_template`] — is
//! taken out of the chest's `reward.items` and its merchant price is added to the
//! chest's gold. Everything else (gold, gems, materials, soul gems, potions, ...)
//! is untouched, and nothing already in the inventory is read or written: this
//! works on the freshly rolled reward only, before it is applied.
//!
//! THE PRICE is [`SellPrices::item_price`], the very function `POST /shops/{id}/sell`
//! pays with (`sellValue` × temper multiplier + enchantment values). A merchant
//! also clamps that to its remaining purse; a chest has no purse, so the full
//! price is paid — what the item would fetch at a merchant with money left.
//!
//! THE WIRE stays consistent by construction: the chest's response carries the
//! same `reward` that is applied, so the reward screen lists the extra gold and
//! never an item that did not reach the backpack. A chest bundle with gold and
//! stackables but no items is a shape retail itself returned (tier-1 samples in
//! `chest_loots.json`), so the screen is not shown anything new.
//!
//! WHAT IS KEPT. An item whose template the game data cannot name, or whose sell
//! value is 0 (retail's "unsellable"), is delivered as before rather than turned
//! into nothing. Anything else HauDrauf later wants kept goes in
//! [`KEEP_IN_INVENTORY`] — artifacts and Divine items are sold today, as his rule
//! says, and keeping them is a one-line change there.

use std::collections::HashMap;

use uuid::Uuid;

use crate::economy::{GOLD, ItemBucket, RewardGrant, bucket_for_template};
use crate::features::merchant::SellPrices;
use crate::game_data::GameDataItem;

/// Gear the switch never sells, even when on.
pub struct Keep {
    /// Keep every artifact ([`crate::features::store_bundles::ARTIFACT_TEMPLATES`]).
    pub artifacts: bool,
    /// Keep these templates (e.g. Divine pieces). Matched on the template id and
    /// on its retail base, so a newblades clone of a kept template is kept too.
    pub templates: &'static [Uuid],
}

/// THE exclusion list (#882). Empty by HauDrauf's rule: artifacts and Divine items
/// are weapons, armour or jewellery, so they are sold like the rest. To keep them,
/// set `artifacts: true` and/or list the templates here.
pub const KEEP_IN_INVENTORY: Keep = Keep {
    artifacts: false,
    templates: &[],
};

/// What one chest's auto-sell did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Sold {
    /// Items taken out of the reward.
    pub items: usize,
    /// Gold added to the reward for them.
    pub gold: u64,
}

/// The two tables a sale needs, borrowed from the server's globals.
pub struct ChestAutosell<'a> {
    pub prices: &'a SellPrices,
    pub items: &'a HashMap<Uuid, GameDataItem>,
}

impl ChestAutosell<'_> {
    /// Sell the gear in ONE chest's freshly rolled `reward`, crediting its gold.
    ///
    /// Call this on chest loot only — never on a reward that also carries an
    /// authored item (a gift's own weapon), which is not chest loot.
    pub fn sell_gear(&self, reward: &mut RewardGrant) -> Sold {
        self.sell_gear_keeping(reward, &KEEP_IN_INVENTORY)
    }

    fn sell_gear_keeping(&self, reward: &mut RewardGrant, keep: &Keep) -> Sold {
        let mut sold = Sold::default();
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
            if !is_gear {
                return true;
            }
            let price = self.prices.item_price(&ri.item);
            if price == 0 {
                return true;
            }
            sold.items += 1;
            sold.gold = sold.gold.saturating_add(price);
            false
        });
        if sold.gold > 0 {
            let gold = reward.currencies.entry(GOLD).or_insert(0);
            *gold = gold.saturating_add(sold.gold);
        }
        sold
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::economy::RewardItem;
    use crate::user_data::{Item, ItemPropertiesAll, ItemSingleProperty};
    use serde_json::json;

    const SWORD: Uuid = Uuid::from_u128(0x2_0001);
    const RING: Uuid = Uuid::from_u128(0xA_0001);
    const ARMOUR: Uuid = Uuid::from_u128(0x3_0001);
    const UNSELLABLE: Uuid = Uuid::from_u128(0x2_0002);
    const UNKNOWN: Uuid = Uuid::from_u128(0xDEAD);
    const SOUL_GEM: Uuid = Uuid::from_u128(0x7_0001);
    const GEMS: Uuid = Uuid::from_u128(0x470c8f58_a8dd_4c07_8c92_843b785e1139);
    const ENCH: Uuid = Uuid::from_u128(0x44);

    fn prices() -> SellPrices {
        SellPrices::from_json(
            &json!({
                SWORD.to_string(): { "sellValue": 635, "temperMult": [2.25, 2.6] },
                RING.to_string(): { "sellValue": 900 },
                ARMOUR.to_string(): { "sellValue": 120 },
                UNSELLABLE.to_string(): { "sellValue": 0 },
                SOUL_GEM.to_string(): { "sellValue": 40 },
            }),
            &json!({ ENCH.to_string(): { "1": 268, "2": 736 } }),
        )
    }

    fn items() -> HashMap<Uuid, GameDataItem> {
        [
            (SWORD, 2),
            (RING, 10),
            (ARMOUR, 3),
            (UNSELLABLE, 2),
            (SOUL_GEM, 7),
        ]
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

    fn gear(template: Uuid, temper: u64, enchant_tier: Option<u64>) -> RewardItem {
        RewardItem {
            id: {
                static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
                Uuid::from_u128(u128::from(
                    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                ))
            },
            item: Item {
                item_template_id: template,
                tempering_level: temper,
                durability: 100.0,
                grade: None,
                arcane_tier: None,
                properties: ItemPropertiesAll {
                    enchanting: enchant_tier
                        .map(|tier| vec![ItemSingleProperty { id: ENCH, tier }])
                        .unwrap_or_default(),
                    grading: vec![],
                },
            },
        }
    }

    fn chest() -> RewardGrant {
        RewardGrant {
            currencies: HashMap::from([(GOLD, 1000), (GEMS, 2)]),
            stackable_items: HashMap::from([(SOUL_GEM, 3)]),
            items: vec![
                gear(SWORD, 1, Some(2)),
                gear(RING, 0, None),
                gear(ARMOUR, 0, None),
            ],
            character_xp: 50,
            ..Default::default()
        }
    }

    #[test]
    fn gear_becomes_gold_at_the_merchant_price_and_everything_else_stays() {
        let (p, i) = (prices(), items());
        let autosell = ChestAutosell {
            prices: &p,
            items: &i,
        };
        let mut reward = chest();
        let before = reward.clone();
        // The price is the merchant's own function, item by item.
        let expected: u64 = before.items.iter().map(|ri| p.item_price(&ri.item)).sum();
        // 635*2.25 rounds to 1429, +736 for the tier-2 enchant; ring 900; armour 120.
        assert_eq!(expected, 1429 + 736 + 900 + 120);

        let sold = autosell.sell_gear(&mut reward);

        assert_eq!(
            sold,
            Sold {
                items: 3,
                gold: expected
            }
        );
        assert!(
            reward.items.is_empty(),
            "no gear left to reach the inventory"
        );
        assert_eq!(reward.currencies[&GOLD], 1000 + expected);
        assert_eq!(reward.currencies[&GEMS], 2, "gems delivered as rolled");
        assert_eq!(reward.stackable_items, before.stackable_items);
        assert_eq!(reward.character_xp, 50);
    }

    #[test]
    fn a_chest_without_gold_gets_a_gold_line_and_one_without_gear_is_unchanged() {
        let (p, i) = (prices(), items());
        let autosell = ChestAutosell {
            prices: &p,
            items: &i,
        };
        let mut no_gold = RewardGrant {
            items: vec![gear(ARMOUR, 0, None)],
            ..Default::default()
        };
        autosell.sell_gear(&mut no_gold);
        assert_eq!(no_gold.currencies, HashMap::from([(GOLD, 120)]));

        let mut no_gear = RewardGrant {
            items: vec![],
            ..chest()
        };
        let before = no_gear.clone();
        assert_eq!(autosell.sell_gear(&mut no_gear), Sold::default());
        assert_eq!(no_gear, before);
    }

    #[test]
    fn unsellable_and_unknown_templates_are_delivered_not_destroyed() {
        let (p, i) = (prices(), items());
        let autosell = ChestAutosell {
            prices: &p,
            items: &i,
        };
        let mut reward = RewardGrant {
            items: vec![gear(UNSELLABLE, 0, None), gear(UNKNOWN, 0, None)],
            ..Default::default()
        };
        let before = reward.clone();
        assert_eq!(autosell.sell_gear(&mut reward), Sold::default());
        assert_eq!(reward, before, "nothing changes, not even a 0-gold line");
    }

    #[test]
    fn artifacts_are_sold_by_default_and_the_keep_list_keeps_them() {
        let artifact = crate::features::store_bundles::ARTIFACT_TEMPLATES[0];
        let p = SellPrices::from_json(
            &json!({ artifact.to_string(): { "sellValue": 5000 } }),
            &json!({}),
        );
        let i: HashMap<Uuid, GameDataItem> = HashMap::from([(
            artifact,
            GameDataItem {
                name: "artifact".into(),
                r#type: 2,
            },
        )]);
        let autosell = ChestAutosell {
            prices: &p,
            items: &i,
        };
        assert!(
            !KEEP_IN_INVENTORY.artifacts && KEEP_IN_INVENTORY.templates.is_empty(),
            "HauDrauf's rule (#882) sells artifacts and Divine items too"
        );
        let mut sold = RewardGrant {
            items: vec![gear(artifact, 0, None)],
            ..Default::default()
        };
        assert_eq!(autosell.sell_gear(&mut sold).gold, 5000);
        assert!(sold.items.is_empty());

        for keep in [
            Keep {
                artifacts: true,
                templates: &[],
            },
            Keep {
                artifacts: false,
                templates: &crate::features::store_bundles::ARTIFACT_TEMPLATES,
            },
        ] {
            let mut kept = RewardGrant {
                items: vec![gear(artifact, 0, None)],
                ..Default::default()
            };
            assert_eq!(
                autosell.sell_gear_keeping(&mut kept, &keep),
                Sold::default()
            );
            assert_eq!(kept.items.len(), 1);
        }
    }

    /// The real committed tables (sell prices + `parsed.json` item types) sell real
    /// captured chest gear, so the switch pays on prod rather than silently keeping
    /// everything, and only ever removes gear.
    #[test]
    fn committed_tables_sell_real_chest_gear() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../deploy/static/");
        let read = |name: &str| -> serde_json::Value {
            serde_json::from_reader(std::io::BufReader::new(
                std::fs::File::open(format!("{dir}{name}")).expect("file is committed"),
            ))
            .expect("file parses")
        };
        let p = SellPrices::from_json(&read("item_sell_values.json"), &read("enchant_values.json"));
        let game_data: crate::game_data::GameData =
            serde_json::from_value(read("parsed.json")).expect("parsed.json is GameData");
        let autosell = ChestAutosell {
            prices: &p,
            items: &game_data.items_template,
        };
        let loots: serde_json::Value =
            serde_json::from_str(include_str!("../../../server/src/chest_loots.json")).unwrap();
        let (mut total, mut sold_items) = (0, 0);
        for tier in loots["tiers"].as_object().unwrap().values() {
            for sample in tier.as_array().unwrap() {
                let mut reward: RewardGrant =
                    serde_json::from_value(sample["reward"].clone()).unwrap();
                let before = reward.clone();
                total += before.items.len();
                let sold = autosell.sell_gear(&mut reward);
                sold_items += sold.items;
                assert_eq!(reward.items.len() + sold.items, before.items.len());
                assert_eq!(reward.stackable_items, before.stackable_items);
                let gold = |r: &RewardGrant| r.currencies.get(&GOLD).copied().unwrap_or(0);
                assert_eq!(gold(&reward), gold(&before) + sold.gold);
                assert_eq!(
                    reward.currencies.len(),
                    before.currencies.len() + usize::from(gold(&before) == 0 && sold.gold > 0)
                );
            }
        }
        assert!(total > 100, "chest samples carry gear ({total})");
        assert!(
            sold_items * 100 >= total * 95,
            "{sold_items} of {total} captured chest items were sold"
        );
    }
}
