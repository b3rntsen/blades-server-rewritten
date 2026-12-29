//! Items taken off sale everywhere the server builds a catalogue (tracker #966).
//!
//! NOT RETAIL. Yaskrava and HauDrauf, #966: "Alle drei aus dem Shop entfernen.
//! Noch nicht verteilen." The three Abyss decorations are kept back as trophies
//! for a later Abyss mode, so none of them is sold, crafted or handed out until
//! that mode exists. A character who already owns one keeps it: nothing here
//! touches an inventory, and salvaging or placing an owned one still works.
//!
//! The catalogues come from `deploy/static` JSON on the box (`shop_bundles.json`,
//! `global_shop_*.json`, `shop_stock.json`, `shops.json`), which is the source of
//! truth there and may differ from the repo copy. So the removal is a filter in
//! code, applied to what the server serves and refused at purchase, and holds
//! whatever the static files list.
//!
//! Where it applies:
//! * town merchants ([`crate::shop::window_for`]) — generated, captured-template
//!   and already-rolled windows, own town and visited towns alike;
//! * the store / rotating global shop ([`crate::global_shop`]) — the served
//!   calendar (incl. the Sigil rotation) and `purchase_global_shop`;
//! * the Workshop's DecorationCrafting recipes ([`crate::craft`]).
//!
//! REVERT: empty [`REMOVED_FROM_SHOP`] (or drop an id) and redeploy.

use std::collections::HashMap;

use blades_lib::economy::RewardGrant;
use blades_lib::static_data::{OfferContents, ShopBundle, StaticData};
use uuid::{uuid, Uuid};

/// Item template ids that no catalogue may sell (#966).
pub(crate) const REMOVED_FROM_SHOP: [Uuid; 3] = [
    // Abyssal Mound (`Items.Name.AbyssReward1`)
    uuid!("fb98ab30-5590-4077-9800-31b57245ebb6"),
    // Abyssal Hourglass (`Items.Name.AbyssReward2`)
    uuid!("b74639cf-8df4-45ec-9055-a37f88b7e321"),
    // Abyssal Altar (`Items.Name.AbyssReward3`)
    uuid!("9a239d75-a7be-4c34-8ab0-874101aff147"),
];

/// The Workshop (DecorationCrafting) recipes whose output is one of
/// [`REMOVED_FROM_SHOP`] — Mound, Hourglass, Altar. Refused at craft start (#966).
pub(crate) const REMOVED_CRAFT_RECIPES: [Uuid; 3] = [
    uuid!("e1277a96-c368-48a4-ab19-4d63de5afcb3"),
    uuid!("6317398f-f283-4c54-8ae0-0ca909f84fa8"),
    uuid!("d031b57f-1b48-4b51-bc47-b25345c90390"),
];

pub(crate) fn is_removed(template: &Uuid) -> bool {
    REMOVED_FROM_SHOP.contains(template)
}

pub(crate) fn is_removed_craft_recipe(recipe: &Uuid) -> bool {
    REMOVED_CRAFT_RECIPES.contains(recipe)
}

/// Whether a grant hands out any removed item.
pub(crate) fn grant_has_removed(grant: &RewardGrant) -> bool {
    grant.stackable_items.keys().any(is_removed)
        || grant
            .items
            .iter()
            .any(|i| is_removed(&i.item.item_template_id))
}

/// Whether a town-merchant bundle sells a removed item.
pub(crate) fn bundle_is_removed(bundle: &Uuid, bundles: &HashMap<Uuid, ShopBundle>) -> bool {
    bundles
        .get(bundle)
        .is_some_and(|b| grant_has_removed(&b.grant))
}

/// Take every removed bundle out of a merchant window's stock.
pub(crate) fn strip_window_bundles(
    stock: &mut Vec<(Uuid, u64)>,
    bundles: &HashMap<Uuid, ShopBundle>,
) {
    stock.retain(|(id, _)| !bundle_is_removed(id, bundles));
}

fn offer_has_removed(contents: &OfferContents) -> bool {
    contents
        .contents
        .iter()
        .any(|c| is_removed(&c.item_template_id))
}

/// Whether a store (global shop) product sells a removed item, by its captured
/// grant or by its APK contents.
pub(crate) fn global_product_is_removed(sd: &StaticData, product: &Uuid) -> bool {
    sd.global_shop_grants
        .get(product)
        .is_some_and(grant_has_removed)
        || sd
            .global_shop_offer_contents
            .get(product)
            .is_some_and(offer_has_removed)
}

/// Drop every removed product from a served store catalogue
/// (`{"globalShopOverrides": {<product>: …}}`).
pub(crate) fn strip_global_catalog(sd: &StaticData, catalog: &mut serde_json::Value) {
    if let Some(map) = catalog
        .get_mut("globalShopOverrides")
        .and_then(serde_json::Value::as_object_mut)
    {
        map.retain(|id, _| {
            Uuid::parse_str(id).map_or(true, |p| !global_product_is_removed(sd, &p))
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn static_data() -> &'static StaticData {
        static SD: std::sync::OnceLock<StaticData> = std::sync::OnceLock::new();
        SD.get_or_init(|| {
            crate::static_loader::load(std::path::Path::new(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../deploy/static"
            )))
        })
    }

    /// The ids really are the three Abyss decorations, and the recipes make them.
    #[test]
    fn the_list_names_the_three_abyss_decorations_and_their_recipes() {
        let raw = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../deploy/static/recipe_crafting_types.json"
        ))
        .unwrap();
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let recipes = v["recipes"].as_object().unwrap();
        let mut names = Vec::new();
        for (rid, r) in recipes {
            if r["craftingType"] == "DecorationCrafting" {
                let out = Uuid::parse_str(r["outputItemTemplateId"].as_str().unwrap()).unwrap();
                let rid = Uuid::parse_str(rid).unwrap();
                assert_eq!(is_removed(&out), is_removed_craft_recipe(&rid), "{rid}");
                if is_removed(&out) {
                    names.push(r["name"].as_str().unwrap().to_string());
                }
            }
        }
        names.sort();
        assert_eq!(
            names,
            ["Abyssal Altar", "Abyssal Hourglass", "Abyssal Mound"]
        );
    }

    /// The shipped static data does sell them — four merchant bundles and one
    /// store offer — so the filter below is load-bearing, not vacuous.
    #[test]
    fn the_static_data_does_sell_them() {
        let sd = static_data();
        let bundles = sd
            .shop_bundles
            .keys()
            .filter(|b| bundle_is_removed(b, &sd.shop_bundles))
            .count();
        assert_eq!(bundles, 4);
        let store = uuid!("f9a0fc50-4b23-4084-be00-8b8af92c1a8a");
        assert!(global_product_is_removed(sd, &store));
    }

    /// No store catalogue the server can serve, at any point of the replayed
    /// calendar, lists a product that sells one of them.
    #[test]
    fn no_store_catalogue_sells_them() {
        let sd = static_data();
        let store = "f9a0fc50-4b23-4084-be00-8b8af92c1a8a";
        // The raw calendar does list it (sanity: the probe can fail).
        assert!(sd.global_shop_overrides["globalShopOverrides"]
            .get(store)
            .is_some());
        let start = 1_767_225_600i64; // 2026-01-01
        for day in 0..120 {
            let now = start + day * 86_400 + 17 * 3600;
            let cat = crate::global_shop::current_catalog(sd, now);
            for (id, _) in cat["globalShopOverrides"].as_object().unwrap() {
                let p = Uuid::parse_str(id).unwrap();
                assert!(!global_product_is_removed(sd, &p), "{id} on day {day}");
            }
        }
    }

    /// A merchant window stocked with every bundle the static data knows —
    /// so also the four decoration bundles — keeps none of them once stripped,
    /// and keeps everything else.
    #[test]
    fn no_merchant_window_sells_them() {
        let sd = static_data();
        let mut stock: Vec<(Uuid, u64)> = sd.shop_bundles.keys().map(|b| (*b, 1)).collect();
        let total = stock.len();
        strip_window_bundles(&mut stock, &sd.shop_bundles);
        assert_eq!(stock.len(), total - 4);
        assert!(stock
            .iter()
            .all(|(b, _)| !grant_has_removed(&sd.shop_bundles[b].grant)));
    }

    /// Every way `window_for` hands out a window — reused live, generated,
    /// captured template — goes through the strip.
    #[test]
    fn every_window_path_is_stripped() {
        let src = include_str!("shop.rs");
        let start = src.find("pub(crate) fn window_for(").unwrap();
        let body = &src[start..start + src[start..].find("\n}\n").unwrap()];
        assert_eq!(body.matches("strip_window_bundles(").count(), 3);
    }
}
