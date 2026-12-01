//! Alchemy / decoration recipe id → what a brew or a Workshop craft costs.
//!
//! From the client's `AlchemyRecipeList` and `DecorationRecipeList` (`craft_inputs.json`,
//! compiled in, produced by `script/extract_craft_inputs.py`). `inputs` is what ONE batch
//! unit consumes when the craft STARTS; a brew of 5 costs five times that, as a forge
//! craft does ([`super::smithing_inputs`]). Gold (`f8d27767`) is a wallet currency,
//! everything else a backpack stackable. Both kinds used to be free on this server: the
//! inputs had never been extracted.
//!
//! Identity: the extractor refuses to write unless every recipe's duration, crafting type
//! and output equal the APK-extracted `recipe_durations.json` / `recipe_outputs.json`, and
//! the same parser reproduces `smithing_inputs.json` exactly. Retail check: capture 16538
//! (a brew of recipe e8034051, batch 1) and 17250 (Ancient Tree, 6d164b3d) took exactly
//! these inputs.
//!
//! Tracker #645 (HauDrauf) gives a full brew 20 potions instead of retail's 5 "with the
//! same brew time and the same cost" — the cost here is that same retail cost.

use std::collections::HashMap;
use std::sync::OnceLock;

use serde::Deserialize;
use uuid::Uuid;

static CRAFT_INPUTS_RAW: &str = include_str!("../craft_inputs.json");

#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct CraftRecipe {
    /// `Alchemy` or `DecorationCrafting`.
    pub crafting_type: String,
    pub max_batch_size: u32,
    pub output_item_template_id: Option<Uuid>,
    /// template → quantity, per batch unit.
    pub inputs: HashMap<Uuid, u64>,
}

#[derive(Deserialize)]
struct Corpus {
    recipes: HashMap<Uuid, CraftRecipe>,
}

fn table() -> &'static HashMap<Uuid, CraftRecipe> {
    static TABLE: OnceLock<HashMap<Uuid, CraftRecipe>> = OnceLock::new();
    TABLE.get_or_init(|| {
        serde_json::from_str::<Corpus>(CRAFT_INPUTS_RAW)
            .map(|c| c.recipes)
            .unwrap_or_default()
    })
}

/// The retail Alchemy / DecorationCrafting recipe with this id.
pub fn recipe(recipe_id: &Uuid) -> Option<&'static CraftRecipe> {
    table().get(recipe_id)
}

/// What starting `batch_size` units of this recipe costs, or `None` when it is not a
/// retail Alchemy / DecorationCrafting recipe.
pub fn inputs_for(recipe_id: &Uuid, batch_size: u32) -> Option<Vec<(Uuid, u64)>> {
    let r = recipe(recipe_id)?;
    let n = u64::from(batch_size.max(1));
    let mut v: Vec<(Uuid, u64)> = r.inputs.iter().map(|(t, q)| (*t, q * n)).collect();
    v.sort();
    Some(v)
}

pub fn len() -> usize {
    table().len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(s: &str) -> Uuid {
        s.parse().unwrap()
    }

    const GOLD: &str = "f8d27767-a85e-4fd6-a5bb-bf8a13d0daa2";

    #[test]
    fn the_table_loads() {
        if let Err(e) = serde_json::from_str::<Corpus>(CRAFT_INPUTS_RAW) {
            panic!("craft_inputs.json failed to parse: {e}");
        }
        assert_eq!(len(), 281, "140 Alchemy + 141 DecorationCrafting recipes");
        let mut alchemy = 0;
        for (rid, r) in table() {
            assert!(!r.inputs.is_empty(), "{rid} has no inputs");
            assert!(r.inputs.contains_key(&u(GOLD)), "{rid} costs no gold");
            let out = crate::features::recipe_outputs::output_for(rid)
                .unwrap_or_else(|| panic!("{rid} missing from recipe_outputs"));
            assert_eq!(
                r.output_item_template_id,
                Some(out.output_item_template_id),
                "{rid}"
            );
            match r.crafting_type.as_str() {
                "Alchemy" => {
                    alchemy += 1;
                    assert_eq!(r.max_batch_size, 5, "{rid}: a full brew is 5");
                }
                "DecorationCrafting" => assert_eq!(r.max_batch_size, 1, "{rid}"),
                other => panic!("{rid}: unexpected type {other}"),
            }
            // A recipe is in exactly one table: never charged twice.
            assert!(
                crate::features::smithing_inputs::recipe(rid).is_none(),
                "{rid}"
            );
        }
        assert_eq!(alchemy, 140);
    }

    /// Retail capture 16538: a brew of recipe e8034051 (batch 1) took 6/4/2/8 of its
    /// four materials and 1,090 gold.
    #[test]
    fn the_captured_brew_costs_what_retail_charged() {
        let got: HashMap<_, _> = inputs_for(&u("e8034051-4d5d-4f2d-8213-ee10a9787c12"), 1)
            .unwrap()
            .into_iter()
            .collect();
        let want = HashMap::from([
            (u("4d7420db-8042-4946-a43f-e0b3bd9bec81"), 6),
            (u("0de08119-d316-4933-a5d3-8ef702d4efdc"), 4),
            (u("dba6adde-b1f3-4146-8155-91426652495a"), 2),
            (u("f1c5c03c-5297-48fb-a9d2-5f32bffb467c"), 8),
            (u(GOLD), 1090),
        ]);
        assert_eq!(got, want);
    }

    /// Retail capture 17250: the Ancient Tree took 25 + 10 materials and 22,500 gold.
    #[test]
    fn the_captured_decoration_costs_what_retail_charged() {
        let got: HashMap<_, _> = inputs_for(&u("6d164b3d-6532-4c4b-adcc-b4b8bc75f2dd"), 1)
            .unwrap()
            .into_iter()
            .collect();
        let want = HashMap::from([
            (u("b94c2028-dba7-44bd-b6f9-6f85ab0195b6"), 25),
            (u("8ac9076c-cba9-4cf4-a8a5-d2303aab22b0"), 10),
            (u(GOLD), 22500),
        ]);
        assert_eq!(got, want);
    }

    #[test]
    fn a_full_brew_costs_five_units() {
        let rid = u("e8034051-4d5d-4f2d-8213-ee10a9787c12");
        let one = inputs_for(&rid, 1).unwrap();
        let five = inputs_for(&rid, 5).unwrap();
        for ((t1, q1), (t5, q5)) in one.iter().zip(five.iter()) {
            assert_eq!(t1, t5);
            assert_eq!(q1 * 5, *q5);
        }
        assert!(inputs_for(&Uuid::nil(), 1).is_none());
    }
}
