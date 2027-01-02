//! Supporter agents — the store (board 45, HauDrauf): the AI agent buys the
//! global store's one-Gem packs and the Sigil shop's materials for the player.
//!
//! "Wir möchten noch den Shop in die Einkaufssektion übernehmen. Zwei neue
//! Kategorien, Siegelshop und Pakete. Dabei die Pakete aus dem Shop für einen
//! Edelstein aufnehmen, mit der gleichen Begrenzung der Anzahl … Siegelshop alle
//! Materialien, nur Anzahl. Täglich nach Shop Angebot aktualisieren."
//!
//! Nothing here prices, caps or grants anything itself. The offers are today's
//! store exactly as the game's `GET /catalogoverrides/globalshop` serves it
//! ([`global_shop::current_catalog`], live windows only), cut to what the
//! player's client would list at their level ([`global_shop::offer_level_gate`]),
//! and every purchase runs the game's own purchase core
//! ([`global_shop::purchase_terms`] + [`global_shop::apply_purchase`]): the
//! catalogue's price, the lifetime and per-window caps and counters, the same
//! reward, town prestige and instance ids. So the list turns over when the
//! store does (16:00 UTC), and an agent can never buy more than the player
//! could by hand.
//!
//! - **Packs**: offers priced exactly 1 Gem whose APK editor name is a pack
//!   (`IAP_HealingPack_04`, `IAP_ElementalPack_02`, `GemPack04_c_…`); rolled
//!   store chests are left out.
//! - **Sigil materials**: Sigil-priced offers in the material groups
//!   ([`SIGIL_MATERIAL_GROUPS`]); gear, jewellery, the Ultimate highlights and
//!   the gold bundles are not materials.
//!
//! Store purchases are not undoable (the game has no refund for them either):
//! each request is only remembered in the agents' history
//! ([`SupporterAgentsState::remember`]), so a retried request replays instead
//! of buying twice, and the undoable action stays what it was. The page
//! confirms first.
//!
//! [`SupporterAgentsState::remember`]: blades_lib::features::supporter_agents::SupporterAgentsState::remember

use std::collections::{BTreeMap, HashMap, HashSet};

use actix_web::{HttpRequest, HttpResponse, get, post, web};
use blades_lib::economy::{GEMS, Price, SIGIL};
use blades_lib::features::supporter_agents::{AgentActionKind, AgentActionSummary, Mismatch};
use blades_lib::static_data::{OfferContents, StaticData};
use blades_lib::user_data::InventoryChangeTracker;
use diesel_async::{AsyncPgConnection, scoped_futures::ScopedFutureExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    AgentError, Home, UserQuery, bad_body, game_open, in_tx, load_for, now_ms, require_closed,
    respond, template_name, write_for,
};
use crate::{ServerGlobal, admin::check_import_token, global_shop};

/// The Sigil shop groups ([`global_shop::sigil_category`]) that are materials:
/// gems, soul gems, smithing and town materials, alchemy ingredients.
pub(crate) const SIGIL_MATERIAL_GROUPS: &[&str] = &[
    "Jewel",
    "SoulGem",
    "Smithing",
    "TownMaterials",
    "EffectIngredients",
];

/// Most units of one offer a single request may buy (Sigil offers are uncapped).
pub(crate) const MAX_UNITS_PER_LINE: u64 = 1_000;

/// Most lines one request may carry.
pub(crate) const MAX_STORE_LINES: usize = 50;

/// Which of the two store sections an offer belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum StoreKind {
    Pack,
    Sigil,
}

/// The section an offer at `prices` with `contents` is listed in, if any.
pub(crate) fn store_kind(
    product_id: &Uuid,
    contents: &OfferContents,
    prices: &[Price],
) -> Option<StoreKind> {
    let [price] = prices else { return None };
    let name = contents.editor_name.as_str();
    if price.currency_id == GEMS
        && price.quantity == 1
        && name.contains("Pack")
        && !blades_lib::features::store_bundles::is_randomised_bundle(product_id)
    {
        return Some(StoreKind::Pack);
    }
    if price.currency_id == SIGIL
        && price.quantity >= 1
        && name.starts_with("SigilShop_")
        && SIGIL_MATERIAL_GROUPS.contains(&global_shop::sigil_category(name))
    {
        return Some(StoreKind::Sigil);
    }
    None
}

/// One offer the agents may buy for this character today.
pub(crate) struct Listed<'a> {
    pub kind: StoreKind,
    pub group: &'static str,
    pub price: Price,
    pub contents: &'a OfferContents,
    /// When today's window closes (unix seconds).
    pub ends_at: i64,
    pub terms: global_shop::PurchaseTerms,
}

/// The store offers the agents may buy for a character of `level` at `now`:
/// live, active, inside the character's level gate, priced by the catalogue
/// and accepted by the game's own purchase check. Packs first, then Sigil
/// materials by group; each by editor name.
pub(crate) fn listed_offers(static_data: &StaticData, now: i64, level: u64) -> Vec<Listed<'_>> {
    let catalog = global_shop::current_catalog(static_data, now);
    let Some(map) = catalog
        .get("globalShopOverrides")
        .and_then(Value::as_object)
    else {
        return Vec::new();
    };
    let mut out: Vec<Listed<'_>> = Vec::new();
    for (id, entry) in map {
        let Ok(product_id) = Uuid::parse_str(id) else {
            continue;
        };
        let Some((starts, ends)) = global_shop::window_of(entry) else {
            continue;
        };
        let active = entry
            .get("isActive")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !active || now < starts || ends < now {
            continue;
        }
        let Some(contents) = static_data.global_shop_offer_contents.get(&product_id) else {
            continue;
        };
        let Some(prices) =
            global_shop::authoritative_prices_in(static_data, &catalog, product_id, now)
        else {
            continue;
        };
        let Some(kind) = store_kind(&product_id, contents, &prices) else {
            continue;
        };
        if !global_shop::level_gate_admits(global_shop::offer_level_gate(id), level) {
            continue;
        }
        let Ok(terms) =
            global_shop::purchase_terms(static_data, &catalog, product_id, &prices, now)
        else {
            continue;
        };
        let group = match kind {
            StoreKind::Pack => "Pack",
            StoreKind::Sigil => SIGIL_MATERIAL_GROUPS
                .iter()
                .copied()
                .find(|g| *g == global_shop::sigil_category(&contents.editor_name))
                .unwrap_or("Other"),
        };
        out.push(Listed {
            kind,
            group,
            price: prices[0].clone(),
            contents,
            ends_at: ends,
            terms,
        });
    }
    let kind_order = |k: StoreKind| match k {
        StoreKind::Pack => 0,
        StoreKind::Sigil => 1,
    };
    let group_order = |g: &str| {
        SIGIL_MATERIAL_GROUPS
            .iter()
            .position(|x| *x == g)
            .unwrap_or(0)
    };
    out.sort_by(|a, b| {
        (
            kind_order(a.kind),
            group_order(a.group),
            &a.contents.editor_name,
        )
            .cmp(&(
                kind_order(b.kind),
                group_order(b.group),
                &b.contents.editor_name,
            ))
    });
    out
}

// ---------------------------------------------------------------------------
// GET store
// ---------------------------------------------------------------------------

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct StoreGood {
    pub template_id: Uuid,
    pub name: Option<String>,
    pub quantity: u64,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct StoreOffer {
    pub product_id: Uuid,
    pub kind: StoreKind,
    pub group: &'static str,
    /// The APK editor name (`IAP_HealingPack_04`); the page names the contents.
    pub editor_name: String,
    pub currency_id: Uuid,
    pub price: u64,
    pub contents: Vec<StoreGood>,
    /// The offer's cap (lifetime or this window), `None` when uncapped.
    pub limit: Option<u64>,
    /// Purchases left under that cap.
    pub remaining: Option<u64>,
    pub ends_at_ms: i64,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct StoreView {
    pub character_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alt_uuid: Option<Uuid>,
    pub level: u64,
    pub gems: u64,
    pub sigils: u64,
    pub game_open: Option<String>,
    pub offers: Vec<StoreOffer>,
}

pub(crate) fn store_view(
    globals: &ServerGlobal,
    entry: &crate::models::CharacterDbEntryShop,
    home: &Home,
    open: Option<String>,
    now: i64,
) -> StoreView {
    let level = u64::from(entry.character.0.level);
    let state = &entry.server_state.0;
    let offers = listed_offers(&globals.static_data, now, level)
        .into_iter()
        .map(|l| StoreOffer {
            product_id: l.terms.product_id,
            kind: l.kind,
            group: l.group,
            editor_name: l.contents.editor_name.clone(),
            currency_id: l.price.currency_id,
            price: l.price.quantity,
            contents: l
                .contents
                .contents
                .iter()
                .map(|c| StoreGood {
                    template_id: c.item_template_id,
                    name: template_name(globals, c.item_template_id),
                    quantity: c.quantity,
                })
                .collect(),
            limit: l.terms.limit(),
            remaining: l.terms.remaining(state),
            ends_at_ms: l.ends_at * 1000,
        })
        .collect();
    StoreView {
        character_id: entry.id,
        alt_uuid: home.parked_alt(),
        level,
        gems: entry.wallet.0.balance(GEMS),
        sigils: entry.wallet.0.balance(SIGIL),
        game_open: open,
        offers,
    }
}

/// `GET /dev/v1/supporter-agents/store?userId=` — today's packs and Sigil
/// materials for this character, with what is left under each cap.
#[get("/blades.bgs.services/api/dev/v1/supporter-agents/store")]
pub async fn get_store(
    req: HttpRequest,
    app_state: web::Data<std::sync::Arc<ServerGlobal>>,
    query: web::Query<UserQuery>,
) -> HttpResponse {
    if let Err(e) = check_import_token(&app_state, &req) {
        return actix_web::ResponseError::error_response(&e);
    }
    let globals = app_state.get_ref().clone();
    let open = game_open(&globals.session_store, query.user_id).await;
    let r = async {
        let mut conn = globals
            .db_pool
            .get()
            .await
            .map_err(|_| AgentError::NotFound("db"))?;
        let (entry, home) = load_for(&mut conn, query.user_id, None, query.alt_uuid, false).await?;
        Ok::<_, AgentError>(store_view(&globals, &entry, &home, open, now_ms() / 1000))
    }
    .await;
    respond(r)
}

// ---------------------------------------------------------------------------
// POST store/buy
// ---------------------------------------------------------------------------

#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct StoreBuyLine {
    pub product_id: Uuid,
    pub quantity: u64,
    /// The price per purchase the player was shown.
    pub unit_price: u64,
    /// The currency it was shown in; checked when given.
    #[serde(default)]
    pub currency_id: Option<Uuid>,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct StoreBuyRequest {
    pub user_id: Uuid,
    pub character_id: Uuid,
    #[serde(default)]
    pub alt_uuid: Option<Uuid>,
    /// Idempotency: a request already applied replays instead of buying again.
    pub request_id: Uuid,
    pub lines: Vec<StoreBuyLine>,
}

#[derive(Serialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StoreBought {
    pub product_id: Uuid,
    pub asked: u64,
    pub bought: u64,
    /// Why the line stopped short: `limit` (the offer's cap) or `currency`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stopped: Option<&'static str>,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct StoreBuyResponse {
    /// The request was already applied; nothing was bought this time and
    /// `lines` is empty.
    pub replayed: bool,
    /// Purchases made (by the first application, when replayed).
    pub purchases: u64,
    pub lines: Vec<StoreBought>,
    /// Currency id -> amount paid.
    pub spent: BTreeMap<Uuid, u64>,
    /// Stackable template -> units received.
    pub received: BTreeMap<Uuid, u64>,
    pub gems: u64,
    pub sigils: u64,
}

fn check_lines(lines: &[StoreBuyLine]) -> Result<(), AgentError> {
    if lines.is_empty() || lines.iter().any(|l| l.quantity == 0) {
        return Err(Mismatch::Empty.into());
    }
    if lines.len() > MAX_STORE_LINES {
        return Err(Mismatch::TooMany {
            max: MAX_STORE_LINES,
        }
        .into());
    }
    if lines.iter().any(|l| l.quantity > MAX_UNITS_PER_LINE) {
        return Err(AgentError::BadRequest("too many units in one line"));
    }
    let mut seen = HashSet::new();
    for l in lines {
        if !seen.insert(l.product_id) {
            return Err(Mismatch::Duplicate { id: l.product_id }.into());
        }
    }
    Ok(())
}

pub(crate) async fn store_buy_core(
    conn: &mut AsyncPgConnection,
    globals: &ServerGlobal,
    req: &StoreBuyRequest,
    now: i64,
) -> Result<StoreBuyResponse, AgentError> {
    check_lines(&req.lines)?;
    let (mut entry, home) = load_for(
        conn,
        req.user_id,
        Some(req.character_id),
        req.alt_uuid,
        true,
    )
    .await?;
    if let Some(done) = entry.server_state.0.supporter_agents.replay(req.request_id) {
        return Ok(StoreBuyResponse {
            replayed: true,
            purchases: done.items,
            lines: Vec::new(),
            spent: BTreeMap::new(),
            received: BTreeMap::new(),
            gems: entry.wallet.0.balance(GEMS),
            sigils: entry.wallet.0.balance(SIGIL),
        });
    }
    let level = u64::from(entry.character.0.level);
    let mut listed: HashMap<Uuid, Listed<'_>> = listed_offers(&globals.static_data, now, level)
        .into_iter()
        .map(|l| (l.terms.product_id, l))
        .collect();
    // Every line is on sale to this character today at the price shown, or
    // nothing is bought.
    for l in &req.lines {
        let Some(offer) = listed.get(&l.product_id) else {
            return Err(AgentError::Refused(
                json!({"reason": "notOnSale", "productId": l.product_id}),
            ));
        };
        if offer.price.quantity != l.unit_price
            || l.currency_id.is_some_and(|c| c != offer.price.currency_id)
        {
            return Err(AgentError::Refused(json!({
                "reason": "priceChanged", "productId": l.product_id, "price": offer.price.quantity
            })));
        }
    }
    // Read after the row lock, as the game's route reads it.
    let roll_alt = match home.parked_alt() {
        Some(alt) => crate::alt_roll::for_parked(conn, entry.id, alt).await,
        None => crate::alt_roll::for_character(conn, entry.id).await,
    };
    let stacks_before: HashMap<Uuid, u64> = entry
        .inventory
        .0
        .backpack
        .stackable_items
        .counts()
        .collect();
    let mut tracker = InventoryChangeTracker::default();
    let mut spent: BTreeMap<Uuid, u64> = BTreeMap::new();
    let mut lines = Vec::with_capacity(req.lines.len());
    let mut short_of: Option<(Uuid, u64)> = None;
    for l in &req.lines {
        let Some(offer) = listed.remove(&l.product_id) else {
            continue;
        };
        let mut bought = 0;
        let mut stopped = None;
        while bought < l.quantity {
            if offer.terms.remaining(&entry.server_state.0) == Some(0) {
                stopped = Some("limit");
                break;
            }
            if entry.wallet.0.balance(offer.price.currency_id) < offer.price.quantity {
                stopped = Some("currency");
                short_of.get_or_insert((offer.price.currency_id, offer.price.quantity));
                break;
            }
            global_shop::apply_purchase(
                globals,
                &offer.terms,
                roll_alt,
                global_shop::Buyer {
                    character_id: entry.id,
                    character: &mut entry.character.0,
                    wallet: &mut entry.wallet.0,
                    inventory: &mut entry.inventory.0,
                    town: &mut entry.town,
                    server_state: &mut entry.server_state.0,
                },
                &mut tracker,
            )?;
            *spent.entry(offer.price.currency_id).or_insert(0) += offer.price.quantity;
            bought += 1;
        }
        lines.push(StoreBought {
            product_id: l.product_id,
            asked: l.quantity,
            bought,
            stopped,
        });
    }
    if lines.iter().all(|l| l.bought == 0) {
        return Err(AgentError::Refused(match short_of {
            Some((currency, need)) => json!({
                "reason": "notEnoughCurrency",
                "currencyId": currency,
                "need": need,
                "have": entry.wallet.0.balance(currency),
            }),
            None => json!({"reason": "shopLimit"}),
        }));
    }
    let mut received = BTreeMap::new();
    for (t, n) in entry.inventory.0.backpack.stackable_items.counts() {
        let before = stacks_before.get(&t).copied().unwrap_or(0);
        if n > before {
            received.insert(t, n - before);
        }
    }
    let (gems, sigils) = (entry.wallet.0.balance(GEMS), entry.wallet.0.balance(SIGIL));
    let purchases: u64 = lines.iter().map(|l| l.bought).sum();
    entry
        .server_state
        .0
        .supporter_agents
        .remember(AgentActionSummary {
            id: Uuid::new_v4(),
            request_id: req.request_id,
            kind: AgentActionKind::ShopBuy,
            at_ms: now * 1000,
            items: purchases,
            stackable_units: 0,
            gold_received: 0,
            gold_spent: 0,
            units_received: received.values().sum(),
            undone: false,
            discarded: 0,
        });
    log::info!(
        "[supporter-agents] character {} bought {} store offers ({:?} spent)",
        entry.id,
        purchases,
        spent
    );
    write_for(conn, entry, home).await?;
    Ok(StoreBuyResponse {
        replayed: false,
        purchases,
        lines,
        spent,
        received,
        gems,
        sigils,
    })
}

/// `POST /dev/v1/supporter-agents/store/buy` — buy today's packs and Sigil
/// materials through the game's own purchase core, as far as the caps and the
/// wallet allow.
#[post("/blades.bgs.services/api/dev/v1/supporter-agents/store/buy")]
pub async fn post_store_buy(
    req: HttpRequest,
    app_state: web::Data<std::sync::Arc<ServerGlobal>>,
    body: Result<web::Json<StoreBuyRequest>, actix_web::Error>,
) -> HttpResponse {
    if let Err(e) = check_import_token(&app_state, &req) {
        return actix_web::ResponseError::error_response(&e);
    }
    let body = match body {
        Ok(b) => b.into_inner(),
        Err(e) => return bad_body(e),
    };
    let globals = app_state.get_ref().clone();
    if let Err(e) = require_closed(&globals, body.user_id).await {
        return e.response();
    }
    let g = globals.clone();
    respond(
        in_tx(&globals, move |conn| {
            async move { store_buy_core(conn, &g, &body, now_ms() / 1000).await }.scope_boxed()
        })
        .await,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sd() -> StaticData {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../deploy/static");
        crate::static_loader::load(&dir)
    }

    fn contents(name: &str) -> OfferContents {
        serde_json::from_value(json!({"kind": "literal", "contents": [], "editorName": name}))
            .expect("offer contents")
    }

    const SOME: Uuid = Uuid::from_u128(0x45);

    #[test]
    fn a_pack_costs_exactly_one_gem() {
        let pack = contents("IAP_HealingPack_04");
        assert_eq!(
            store_kind(&SOME, &pack, &[Price::new(GEMS, 1)]),
            Some(StoreKind::Pack)
        );
        // Retail's price, or any other price, is not a one-Gem pack.
        assert_eq!(store_kind(&SOME, &pack, &[Price::new(GEMS, 375)]), None);
        assert_eq!(store_kind(&SOME, &pack, &[Price::new(SIGIL, 1)]), None);
        assert_eq!(store_kind(&SOME, &pack, &[]), None);
        // A one-Gem decoration or emote is not a pack.
        assert_eq!(
            store_kind(
                &SOME,
                &contents("IAP_Deco_M_FullSpire"),
                &[Price::new(GEMS, 1)]
            ),
            None
        );
    }

    #[test]
    fn only_materials_come_from_the_sigil_shop() {
        for name in [
            "SigilShop_Jewel_Pearl",
            "SigilShop_SoulGem_Bundle_Common",
            "SigilShop_Smithing_T2-T5",
            "SigilShop_TownMaterials_Lumber_x60",
            "SigilShop_EffectIngredients_FrostSalts",
        ] {
            assert_eq!(
                store_kind(&SOME, &contents(name), &[Price::new(SIGIL, 1)]),
                Some(StoreKind::Sigil),
                "{name}"
            );
        }
        for name in [
            "SigilShop_Gold_45k",
            "SigilShop_Weapon_GlassLongsword_Temp06",
            "SigilShop_DivineElvenBoots",
            "SigilShop_Jewelry_GoldRubyRing_Arcane0",
            "SigilShop_Ultimate_RingOfCinders",
        ] {
            assert_eq!(
                store_kind(&SOME, &contents(name), &[Price::new(SIGIL, 1)]),
                None,
                "{name}"
            );
        }
        // A material priced in Gems is not a Sigil offer.
        assert_eq!(
            store_kind(
                &SOME,
                &contents("SigilShop_Jewel_Pearl"),
                &[Price::new(GEMS, 1)]
            ),
            None
        );
    }

    /// Every listed offer is live now, in the character's level gate, priced
    /// as the catalogue prices it, and passes the game's own purchase check.
    /// Over a whole week of store days, at three levels, so the daily turnover
    /// is covered and each day lists both sections.
    #[test]
    fn the_list_is_todays_store_as_the_game_sells_it() {
        let sd = sd();
        let day0 = 1_798_750_000; // 2027-01-01
        for d in 0..7 {
            let now = day0 + d * 86_400;
            let catalog = global_shop::current_catalog(&sd, now);
            for level in [12u64, 30, 60] {
                let listed = listed_offers(&sd, now, level);
                assert!(
                    listed.iter().any(|l| l.kind == StoreKind::Sigil),
                    "day {d} level {level}: Sigil materials listed"
                );
                for l in &listed {
                    let id = l.terms.product_id;
                    let e = &catalog["globalShopOverrides"][id.to_string()];
                    let (s, en) = global_shop::window_of(e).expect("a window");
                    assert!(s <= now && now <= en, "{id} live");
                    assert_eq!(l.ends_at, en);
                    assert!(global_shop::level_gate_admits(
                        global_shop::offer_level_gate(&id.to_string()),
                        level
                    ));
                    assert_eq!(
                        global_shop::authoritative_prices_in(&sd, &catalog, id, now),
                        Some(vec![l.price.clone()])
                    );
                    if l.kind == StoreKind::Pack {
                        assert_eq!(l.price, Price::new(GEMS, 1));
                        assert!(l.terms.limit().is_some(), "{id}: packs keep their cap");
                    }
                }
            }
        }
        // Packs are on sale on some day of the week at level 60.
        assert!((0..7).any(|d| {
            listed_offers(&sd, day0 + d * 86_400, 60)
                .iter()
                .any(|l| l.kind == StoreKind::Pack)
        }));
    }

    /// The list changes when the store turns over (16:00 UTC).
    #[test]
    fn the_list_turns_over_daily() {
        let sd = sd();
        let ids = |now: i64| -> HashSet<Uuid> {
            listed_offers(&sd, now, 60)
                .iter()
                .filter(|l| l.kind == StoreKind::Sigil)
                .map(|l| l.terms.product_id)
                .collect()
        };
        let day0 = 1_798_750_000;
        let days: Vec<_> = (0..7).map(|d| ids(day0 + d * 86_400)).collect();
        assert!(days.windows(2).any(|w| w[0] != w[1]), "the offer rotates");
    }

    /// `remaining` counts down with the game's own counters and stops at 0.
    #[test]
    fn remaining_follows_the_purchase_counters() {
        let sd = sd();
        let day0 = 1_798_750_000;
        let (now, pack) = (0..7)
            .flat_map(|d| {
                let now = day0 + d * 86_400;
                listed_offers(&sd, now, 60)
                    .into_iter()
                    .find(|l| l.kind == StoreKind::Pack)
                    .map(|l| (now, l.terms.product_id))
            })
            .next()
            .expect("a pack this week");
        let listed = listed_offers(&sd, now, 60);
        let terms = &listed
            .iter()
            .find(|l| l.terms.product_id == pack)
            .unwrap()
            .terms;
        let cap = terms.limit().unwrap();
        let mut state = blades_lib::server_state::ServerState::default();
        assert_eq!(terms.remaining(&state), Some(cap));
        let catalog = global_shop::current_catalog(&sd, now);
        let tracking: Vec<String> =
            catalog["globalShopOverrides"][pack.to_string()]["maxPurchaseLimits"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|l| l["purchaseTrackingId"].as_str().map(str::to_string))
                .filter(|t| *t != pack.to_string())
                .collect();
        for n in 1..=cap {
            *state.global_shop_purchases.entry(pack).or_insert(0) += 1;
            for t in &tracking {
                *state
                    .global_shop_window_purchases
                    .entry(t.clone())
                    .or_insert(0) += 1;
            }
            assert_eq!(terms.remaining(&state), Some(cap - n));
        }
    }

    /// The agent buys through the game's own purchase core against a real
    /// database: the cap stops it, the price and the counters are the game's,
    /// and a refused request changes nothing.
    #[actix_web::test]
    async fn buys_packs_and_sigil_materials_within_the_game_rules() {
        use crate::supporter_agents::tests::{CHAR, OTHER_USER, USER, fixture_with, row};
        let parsed = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../deploy/static/parsed.json");
        let game_data = std::fs::read_to_string(parsed)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok());
        let Some((g, mut conn)) = fixture_with(sd(), game_data).await else {
            return;
        };
        let day0 = 1_798_750_000;
        // The fixture character is level 30: a day on which both sections sell.
        let (now, pack, sigil) = (0..14)
            .find_map(|d| {
                let now = day0 + d * 86_400;
                let l = listed_offers(&g.static_data, now, 30);
                let pack = l.iter().find(|o| o.kind == StoreKind::Pack)?;
                let sigil = l.iter().find(|o| o.kind == StoreKind::Sigil)?;
                Some((now, pack.terms.product_id, sigil.terms.product_id))
            })
            .expect("a day with a pack and a Sigil material for level 30");
        let cap = listed_offers(&g.static_data, now, 30)
            .into_iter()
            .find(|o| o.terms.product_id == pack)
            .and_then(|o| o.terms.limit())
            .expect("packs are capped");
        let mut me = row(&mut conn, USER, CHAR).await;
        me.wallet.0.credit(GEMS, 100);
        me.wallet.0.credit(SIGIL, 10);
        crate::shop::write_back(&mut conn, me).await.unwrap();
        let before = row(&mut conn, USER, CHAR).await;
        let req = |lines: Vec<StoreBuyLine>| StoreBuyRequest {
            user_id: USER,
            character_id: CHAR,
            alt_uuid: None,
            request_id: Uuid::new_v4(),
            lines,
        };
        let line = |product_id, quantity, unit_price| StoreBuyLine {
            product_id,
            quantity,
            unit_price,
            currency_id: None,
        };

        // A price the player was not shown: refused, nothing bought.
        let r = store_buy_core(&mut conn, &g, &req(vec![line(pack, 1, 2)]), now).await;
        assert!(matches!(r, Err(AgentError::Refused(ref v)) if v["reason"] == "priceChanged"));
        // Not this player's character.
        let mut other = req(vec![line(pack, 1, 1)]);
        other.user_id = OTHER_USER;
        assert!(store_buy_core(&mut conn, &g, &other, now).await.is_err());
        assert_eq!(row(&mut conn, USER, CHAR).await.wallet.0.balance(GEMS), 100);

        // Shown in Sigils, sold for Gems: refused.
        let mut wrong = line(pack, 1, 1);
        wrong.currency_id = Some(SIGIL);
        let r = store_buy_core(&mut conn, &g, &req(vec![wrong]), now).await;
        assert!(matches!(r, Err(AgentError::Refused(ref v)) if v["reason"] == "priceChanged"));

        let first = req(vec![line(pack, cap + 2, 1), line(sigil, 3, 1)]);
        let r = store_buy_core(&mut conn, &g, &first, now)
            .await
            .expect("bought");
        assert!(!r.replayed);
        assert_eq!(r.purchases, cap + 3);
        assert_eq!(
            r.lines,
            vec![
                StoreBought {
                    product_id: pack,
                    asked: cap + 2,
                    bought: cap,
                    stopped: Some("limit")
                },
                StoreBought {
                    product_id: sigil,
                    asked: 3,
                    bought: 3,
                    stopped: None
                },
            ]
        );
        assert_eq!(r.gems, 100 - cap);
        assert_eq!(r.sigils, 7);
        // The same request again (a retry after a timeout) buys nothing.
        let again = store_buy_core(&mut conn, &g, &first, now)
            .await
            .expect("replayed");
        assert!(again.replayed);
        assert_eq!(again.purchases, cap + 3);
        assert!(again.lines.is_empty());
        assert_eq!(again.gems, 100 - cap);
        // Remembered only: the undoable action is untouched.
        let st = &row(&mut conn, USER, CHAR)
            .await
            .server_state
            .0
            .supporter_agents;
        assert!(st.last_action.is_none());
        assert_eq!(st.history[0].kind, AgentActionKind::ShopBuy);
        let after = row(&mut conn, USER, CHAR).await;
        assert_eq!(after.wallet.0.balance(GEMS), 100 - cap);
        assert_eq!(
            after.server_state.0.global_shop_purchases.get(&pack),
            Some(&cap)
        );
        assert_eq!(
            after.server_state.0.global_shop_purchases.get(&sigil),
            Some(&3)
        );
        // What the offer contains, once per purchase, landed in the backpack.
        let held = |e: &crate::models::CharacterDbEntryShop, t: Uuid| {
            e.inventory
                .0
                .backpack
                .stackable_items
                .counts()
                .find(|(x, _)| *x == t)
                .map_or(0, |(_, n)| n)
        };
        for c in &g.static_data.global_shop_offer_contents[&pack].contents {
            assert!(
                held(&after, c.item_template_id)
                    >= held(&before, c.item_template_id) + c.quantity * cap
            );
        }
        assert!(after.inventory.0.backpack_version > before.inventory.0.backpack_version);

        // At the cap: the next request is refused and changes nothing.
        let r = store_buy_core(&mut conn, &g, &req(vec![line(pack, 1, 1)]), now).await;
        assert!(matches!(r, Err(AgentError::Refused(ref v)) if v["reason"] == "shopLimit"));
        // Out of Sigils: refused with what is missing.
        let r = store_buy_core(&mut conn, &g, &req(vec![line(sigil, 8, 1)]), now).await;
        let bought = r.expect("7 of 8 bought").lines[0].bought;
        assert_eq!(bought, 7);
        let r = store_buy_core(&mut conn, &g, &req(vec![line(sigil, 1, 1)]), now).await;
        assert!(matches!(r, Err(AgentError::Refused(ref v)) if v["reason"] == "notEnoughCurrency"));
        assert_eq!(row(&mut conn, USER, CHAR).await.wallet.0.balance(SIGIL), 0);
    }

    #[test]
    fn a_request_is_checked_before_anything_is_bought() {
        let line = |q| StoreBuyLine {
            product_id: SOME,
            quantity: q,
            unit_price: 1,
            currency_id: None,
        };
        assert!(check_lines(&[]).is_err());
        assert!(check_lines(&[line(0)]).is_err());
        assert!(check_lines(&[line(MAX_UNITS_PER_LINE + 1)]).is_err());
        assert!(check_lines(&[line(1), line(2)]).is_err(), "duplicate");
        assert!(check_lines(&[line(MAX_UNITS_PER_LINE)]).is_ok());
    }
}
