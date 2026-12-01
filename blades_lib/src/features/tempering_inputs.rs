//! Tempering recipe id → what a temper costs at each target level.
//!
//! From the client's `TemperingRecipeList` (`tempering_inputs.json`, compiled in, produced
//! by `script/extract_tempering_inputs.py`). Each of the 571 recipes tempers one item
//! template and has 10 levels; `levels[temperingLevel - 1]._inputs` is what retail took
//! when that temper STARTED. Gold (`f8d27767`) is a wallet currency, everything else a
//! backpack stackable. Tempering used to be free on this server: the inputs had never
//! been extracted, so `craft.rs` charged nothing for a temper.
//!
//! The durations live in `recipe_durations.json` (extracted separately, from the APK);
//! the extractor refuses to write this table unless every level's duration equals that
//! one, which is the identity test that this table and the client's are the same data.

use std::collections::HashMap;
use std::sync::OnceLock;

use serde::Deserialize;
use uuid::Uuid;

static TEMPERING_INPUTS_RAW: &str = include_str!("../tempering_inputs.json");

#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct TemperingLevel {
    pub duration_secs: u64,
    /// template → quantity.
    pub inputs: HashMap<Uuid, u64>,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct TemperingRecipe {
    pub input_item_type: Uuid,
    pub levels: Vec<TemperingLevel>,
}

#[derive(Deserialize)]
struct Corpus {
    recipes: HashMap<Uuid, TemperingRecipe>,
}

fn table() -> &'static HashMap<Uuid, TemperingRecipe> {
    static TABLE: OnceLock<HashMap<Uuid, TemperingRecipe>> = OnceLock::new();
    TABLE.get_or_init(|| {
        serde_json::from_str::<Corpus>(TEMPERING_INPUTS_RAW)
            .map(|c| c.recipes)
            .unwrap_or_default()
    })
}

/// The retail Tempering recipe with this id.
pub fn recipe(recipe_id: &Uuid) -> Option<&'static TemperingRecipe> {
    table().get(recipe_id)
}

/// What tempering an item to `tempering_level` (1..=10) with this recipe costs, or
/// `None` when the recipe is not a retail Tempering recipe or the level is out of range.
pub fn inputs_for(recipe_id: &Uuid, tempering_level: u64) -> Option<Vec<(Uuid, u64)>> {
    let idx = usize::try_from(tempering_level.checked_sub(1)?).ok()?;
    let level = recipe(recipe_id)?.levels.get(idx)?;
    let mut v: Vec<(Uuid, u64)> = level.inputs.iter().map(|(t, q)| (*t, *q)).collect();
    v.sort();
    Some(v)
}

pub fn len() -> usize {
    table().len()
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOLD: &str = "f8d27767-a85e-4fd6-a5bb-bf8a13d0daa2";

    fn u(s: &str) -> Uuid {
        s.parse().unwrap()
    }

    #[test]
    fn the_table_loads_and_every_level_costs_gold() {
        if let Err(e) = serde_json::from_str::<Corpus>(TEMPERING_INPUTS_RAW) {
            panic!("tempering_inputs.json failed to parse: {e}");
        }
        assert_eq!(len(), 571, "the client ships 571 Tempering recipes");
        for (rid, r) in table() {
            assert_eq!(r.levels.len(), 10, "{rid}");
            for (i, l) in r.levels.iter().enumerate() {
                assert!(
                    l.inputs.contains_key(&u(GOLD)),
                    "{rid} level {} has no gold",
                    i + 1
                );
                assert!(l.inputs.len() >= 2, "{rid} level {} has no material", i + 1);
            }
        }
    }

    /// The table and `recipe_durations.json` were extracted separately (AssetRipper
    /// export vs UnityPy over the APK); equal durations at every level say they are
    /// the same recipes.
    #[test]
    fn durations_match_the_apk_extraction() {
        for (rid, r) in table() {
            for (i, l) in r.levels.iter().enumerate() {
                let level = (i + 1) as u64;
                assert_eq!(
                    crate::features::recipe_durations::duration_ms(rid, level, 1),
                    Some(l.duration_secs as i64 * 1000),
                    "{rid} level {level}"
                );
            }
        }
    }

    #[test]
    fn level_is_one_based_and_bounded() {
        let (rid, r) = table().iter().next().unwrap();
        assert_eq!(
            inputs_for(rid, 0),
            None,
            "level 0 is an enchant, not a temper"
        );
        assert_eq!(inputs_for(rid, 11), None);
        let l1: HashMap<Uuid, u64> = inputs_for(rid, 1).unwrap().into_iter().collect();
        assert_eq!(l1, r.levels[0].inputs);
        assert_eq!(inputs_for(&Uuid::nil(), 1), None);
    }
}
