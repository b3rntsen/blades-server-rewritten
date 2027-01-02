//! Supporter agents — chests (board 45, HauDrauf): the AI agent opens the
//! player's own chests, or buys today's one-Gem store chests and opens them,
//! with a persistent "dismantle automatically" tick per category.
//!
//! > "Die Funktion mit den Truhen öffnen können wir auch gleich hier
//! > integrieren. Allerdings dürfen die zerlegten Sachen kein Gold, sondern
//! > Materialien bringen. Eine Kategorie: Truhen im Shop öffnen für einen
//! > Edelstein, und eine Kategorie: eigene Truhen öffnen. Beides mit der
//! > Möglichkeit, fest einen Haken zum automatischen Zerlegen zu setzen."
//!
//! Nothing here rolls, prices or grants anything itself:
//!
//! - **Own chests** are opened with the very roll `POST /chests/{id}/collect`
//!   uses ([`crate::chests::roll_treasury_chest`]) and granted with the same
//!   [`crate::chests::settle_opened_chest`], so the loot, the ids, the
//!   treasury counters and the player's in-game "auto-sell gear from chests"
//!   switch (#882) behave exactly as when the player taps the chest. Treasury
//!   chests only; the overflow chest is the game's to resolve.
//! - **Store chests** are the store's Golden, Epic and Legendary chests in
//!   their one-Gem window ([`store_bundles::store_chest_tier`]), bought through
//!   the game's own purchase core ([`global_shop::purchase_terms`] +
//!   [`global_shop::apply_purchase`]): same price, caps, counters and roll.
//!   Retail opened a store chest at purchase, so it does too.
//! - **Dismantling** uses the game's salvage table, seeded exactly as the
//!   salvage agent seeds it, so it yields precisely what salvaging each piece
//!   at the smithy would — materials, never gold (board 45: "Alles bringt nur
//!   Materialien"). An own chest is dismantled as the collect route does it
//!   with the player's #882 switch on ([`crate::chest_autosell`], which now
//!   dismantles too), so the tick and the switch are the same rule; a store
//!   chest's gear is taken apart right after the purchase core put it in the
//!   backpack ([`agents::dismantle_received`]). A piece the game cannot
//!   salvage (an artifact) is kept.
//!
//! **A full backpack does not stop it** (HauDrauf, board 45: players open
//! chests with a full backpack to sell in town). Gear that does not fit goes
//! into the backpack exactly as `POST /chests/{id}/collect` and the store put
//! it there: neither checks space (see [`gift_capacity`]). Only a safety
//! ceiling does ([`backpack_ceiling`]): a run stops before a chest would take
//! the backpack above it, because a backpack far over its limit stops the
//! character loading at all.
//!
//! Opening a chest cannot be undone (the game has no way back either), so the
//! action is only remembered ([`AgentActionKind::ChestOpen`]) and a retried
//! request replays instead of opening twice. The page confirms first.

use std::collections::{BTreeMap, HashMap, HashSet};

use actix_web::{HttpRequest, HttpResponse, get, post, web};
use blades_lib::economy::{GEMS, GOLD, Price};
use blades_lib::features::gift_capacity;
use blades_lib::features::store_bundles;
use blades_lib::features::supporter_agents::{
    self as agents, AgentActionKind, AgentActionSummary, ChestSettings, Mismatch,
};
use blades_lib::static_data::StaticData;
use blades_lib::user_data::InventoryChangeTracker;
use diesel_async::{AsyncPgConnection, scoped_futures::ScopedFutureExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    AgentError, Home, ReceivedWire, UserQuery, bad_body, game_open, in_tx, load_for, now_ms,
    require_closed, respond, template_name, write_for,
};
use crate::{ServerGlobal, admin::check_import_token, global_shop, models::CharacterDbEntryShop};

/// Most chests one request may open (the treasury holds 100).
pub(crate) const MAX_CHESTS_PER_REQUEST: u64 = 100;

/// How far past its capacity a run may fill the backpack: room to open a
/// handful of chests with a full backpack and sell the gear in town.
pub(crate) const OVERFILL_SLOTS: u64 = 50;

/// The most backpack items a character is known to load with. A backpack far
/// over its limit stops the character loading at all: 387 items loaded, 397
/// did not (`blades_lib::features::gift_capacity`, module doc lines 8-10;
/// measured 2026-09-24, client error `0-10001-1`). The agent never takes a
/// backpack past the last count known to load.
pub(crate) const LOAD_SAFE_BACKPACK_ITEMS: u64 = 387;

/// The backpack fill a run stops at: capacity plus [`OVERFILL_SLOTS`], never
/// above [`LOAD_SAFE_BACKPACK_ITEMS`].
pub(crate) fn backpack_ceiling(capacity: u64) -> u64 {
    (capacity + OVERFILL_SLOTS).min(LOAD_SAFE_BACKPACK_ITEMS)
}

/// Whether a chest that took the backpack from `before` to `after` items went
/// over `ceiling`. A chest that adds no gear (all dismantled) never does, so a
/// dismantling run still works on a backpack that is already over.
fn over_ceiling(before: u64, after: u64, ceiling: u64) -> bool {
    after > ceiling && after > before
}

// ---------------------------------------------------------------------------
// Today's store chests
// ---------------------------------------------------------------------------

/// A store chest on sale for one Gem today.
pub(crate) struct ShopChest {
    pub tier: u64,
    pub price: Price,
    pub ends_at: i64,
    pub terms: global_shop::PurchaseTerms,
}

/// The store chests on sale for exactly one Gem to a character of `level` at
/// `now`: live, active, inside the level gate and accepted by the game's own
/// purchase check. Lowest tier first.
pub(crate) fn shop_chests(static_data: &StaticData, now: i64, level: u64) -> Vec<ShopChest> {
    let catalog = global_shop::current_catalog(static_data, now);
    let Some(map) = catalog
        .get("globalShopOverrides")
        .and_then(Value::as_object)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (id, entry) in map {
        let Ok(product_id) = Uuid::parse_str(id) else {
            continue;
        };
        let Some(tier) = store_bundles::store_chest_tier(&product_id) else {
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
        let Some(prices) =
            global_shop::authoritative_prices_in(static_data, &catalog, product_id, now)
        else {
            continue;
        };
        let [price] = prices.as_slice() else {
            continue;
        };
        if price.currency_id != GEMS || price.quantity != 1 {
            continue;
        }
        if !global_shop::level_gate_admits(global_shop::offer_level_gate(id), level) {
            continue;
        }
        let Ok(terms) =
            global_shop::purchase_terms(static_data, &catalog, product_id, &prices, now)
        else {
            continue;
        };
        out.push(ShopChest {
            tier,
            price: price.clone(),
            ends_at: ends,
            terms,
        });
    }
    out.sort_by_key(|c| (c.tier, c.terms.product_id));
    out
}

// ---------------------------------------------------------------------------
// GET chests
// ---------------------------------------------------------------------------

#[derive(Serialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OwnChestGroup {
    /// 1 Wooden, 2 Silver, 3 Gold, 4 Elder, 5 Legendary (-1: the tutorial's).
    pub tier: i64,
    pub count: u64,
    pub min_level: u64,
    pub max_level: u64,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ShopChestWire {
    pub product_id: Uuid,
    pub tier: u64,
    pub currency_id: Uuid,
    pub price: u64,
    pub limit: Option<u64>,
    pub remaining: Option<u64>,
    pub ends_at_ms: i64,
}

#[derive(Serialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BackpackWire {
    pub used: u64,
    pub capacity: u64,
    /// The fill a run stops at ([`backpack_ceiling`]).
    pub ceiling: u64,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ChestsView {
    pub character_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alt_uuid: Option<Uuid>,
    pub level: u64,
    pub gems: u64,
    pub game_open: Option<String>,
    pub backpack: BackpackWire,
    pub settings: ChestSettings,
    /// The account's in-game "dismantle gear from chests" switch (#882): with
    /// it on, own chests are dismantled whatever the tick says.
    pub in_game_dismantle: bool,
    pub own: Vec<OwnChestGroup>,
    pub shop: Vec<ShopChestWire>,
}

fn backpack_of(entry: &CharacterDbEntryShop, now: i64) -> BackpackWire {
    let capacity = gift_capacity::backpack_capacity(&entry.character.0, now);
    BackpackWire {
        used: gift_capacity::backpack_used(&entry.inventory.0),
        capacity,
        ceiling: backpack_ceiling(capacity),
    }
}

/// The treasury's chests by tier.
pub(crate) fn own_groups(inv: &blades_lib::user_data::CompleteInventory) -> Vec<OwnChestGroup> {
    let mut by_tier: BTreeMap<i64, OwnChestGroup> = BTreeMap::new();
    for c in inv.treasury.chests() {
        let g = by_tier.entry(c.tier).or_insert(OwnChestGroup {
            tier: c.tier,
            count: 0,
            min_level: c.level,
            max_level: c.level,
        });
        g.count += 1;
        g.min_level = g.min_level.min(c.level);
        g.max_level = g.max_level.max(c.level);
    }
    by_tier.into_values().collect()
}

pub(crate) fn chests_view(
    globals: &ServerGlobal,
    entry: &CharacterDbEntryShop,
    home: &Home,
    open: Option<String>,
    in_game_dismantle: bool,
    now: i64,
) -> ChestsView {
    let level = u64::from(entry.character.0.level);
    let state = &entry.server_state.0;
    ChestsView {
        character_id: entry.id,
        alt_uuid: home.parked_alt(),
        level,
        gems: entry.wallet.0.balance(GEMS),
        game_open: open,
        backpack: backpack_of(entry, now),
        settings: state.supporter_agents.chest_settings,
        in_game_dismantle,
        own: own_groups(&entry.inventory.0),
        shop: shop_chests(&globals.static_data, now, level)
            .into_iter()
            .map(|c| ShopChestWire {
                product_id: c.terms.product_id,
                tier: c.tier,
                currency_id: c.price.currency_id,
                price: c.price.quantity,
                limit: c.terms.limit(),
                remaining: c.terms.remaining(state),
                ends_at_ms: c.ends_at * 1000,
            })
            .collect(),
    }
}

/// `GET /dev/v1/supporter-agents/chests?userId=` — the treasury by tier, today's
/// one-Gem store chests, the backpack's room and the two dismantle ticks.
#[get("/blades.bgs.services/api/dev/v1/supporter-agents/chests")]
pub async fn get_chests(
    req: HttpRequest,
    app_state: web::Data<std::sync::Arc<ServerGlobal>>,
    query: web::Query<UserQuery>,
) -> HttpResponse {
    if let Err(e) = check_import_token(&app_state, &req) {
        return actix_web::ResponseError::error_response(&e);
    }
    let globals = app_state.get_ref().clone();
    let open = game_open(&globals.session_store, query.user_id).await;
    // Outside the load, as the open route reads it.
    let in_game = crate::chest_autosell::enabled_for(&globals.db_pool, query.user_id).await;
    let r = async {
        let mut conn = globals
            .db_pool
            .get()
            .await
            .map_err(|_| AgentError::NotFound("db"))?;
        let (entry, home) = load_for(&mut conn, query.user_id, None, query.alt_uuid, false).await?;
        Ok::<_, AgentError>(chests_view(
            &globals,
            &entry,
            &home,
            open,
            in_game,
            now_ms() / 1000,
        ))
    }
    .await;
    respond(r)
}

// ---------------------------------------------------------------------------
// POST chests/settings
// ---------------------------------------------------------------------------

#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ChestSettingsRequest {
    pub user_id: Uuid,
    pub character_id: Uuid,
    #[serde(default)]
    pub alt_uuid: Option<Uuid>,
    #[serde(default)]
    pub dismantle_shop_chests: Option<bool>,
    #[serde(default)]
    pub dismantle_own_chests: Option<bool>,
    #[serde(default)]
    pub discard_jewellery_shop_chests: Option<bool>,
    #[serde(default)]
    pub discard_jewellery_own_chests: Option<bool>,
}

/// Store the ticks given; the others stay. Changes nothing in the inventory,
/// so it is allowed while the game is open.
pub(crate) async fn settings_core(
    conn: &mut AsyncPgConnection,
    req: &ChestSettingsRequest,
) -> Result<ChestSettings, AgentError> {
    if req.dismantle_shop_chests.is_none()
        && req.dismantle_own_chests.is_none()
        && req.discard_jewellery_shop_chests.is_none()
        && req.discard_jewellery_own_chests.is_none()
    {
        return Err(AgentError::BadRequest("no setting given"));
    }
    let (mut entry, home) = load_for(
        conn,
        req.user_id,
        Some(req.character_id),
        req.alt_uuid,
        true,
    )
    .await?;
    let s = &mut entry.server_state.0.supporter_agents.chest_settings;
    if let Some(v) = req.dismantle_shop_chests {
        s.dismantle_shop_chests = v;
    }
    if let Some(v) = req.dismantle_own_chests {
        s.dismantle_own_chests = v;
    }
    if let Some(v) = req.discard_jewellery_shop_chests {
        s.discard_jewellery_shop_chests = v;
    }
    if let Some(v) = req.discard_jewellery_own_chests {
        s.discard_jewellery_own_chests = v;
    }
    let out = *s;
    write_for(conn, entry, home).await?;
    Ok(out)
}

/// `POST /dev/v1/supporter-agents/chests/settings` — the persistent ticks.
#[post("/blades.bgs.services/api/dev/v1/supporter-agents/chests/settings")]
pub async fn post_chest_settings(
    req: HttpRequest,
    app_state: web::Data<std::sync::Arc<ServerGlobal>>,
    body: Result<web::Json<ChestSettingsRequest>, actix_web::Error>,
) -> HttpResponse {
    if let Err(e) = check_import_token(&app_state, &req) {
        return actix_web::ResponseError::error_response(&e);
    }
    let body = match body {
        Ok(b) => b.into_inner(),
        Err(e) => return bad_body(e),
    };
    let globals = app_state.get_ref().clone();
    respond(
        in_tx(&globals, move |conn| {
            async move { settings_core(conn, &body).await }.scope_boxed()
        })
        .await,
    )
}

// ---------------------------------------------------------------------------
// Opening: shared bookkeeping
// ---------------------------------------------------------------------------

#[derive(Serialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ChestLine {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tier: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub product_id: Option<Uuid>,
    pub asked: u64,
    pub opened: u64,
    /// Why the line stopped short: `none` (no more chests of that tier),
    /// `limit` (the store's cap), `currency`, or `backpack` (the next chest
    /// would have taken the backpack over [`backpack_ceiling`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stopped: Option<&'static str>,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct KeptItemWire {
    pub id: Uuid,
    pub template_id: Uuid,
    pub name: Option<String>,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ChestRunResponse {
    /// The request was already applied; nothing was opened this time.
    pub replayed: bool,
    pub opened: u64,
    pub lines: Vec<ChestLine>,
    pub dismantle: bool,
    /// Gear pieces taken apart.
    pub dismantled: u64,
    /// The "Schmuck wegwerfen" tick this run was applied with.
    pub discard_jewellery: bool,
    /// Rings and necklaces thrown away.
    pub discarded: u64,
    /// Gear that reached the backpack.
    pub items: Vec<KeptItemWire>,
    /// Stackables received (materials, soul gems, potions ...).
    pub received: Vec<ReceivedWire>,
    pub gold_received: u64,
    pub gems_spent: u64,
    pub gold: u64,
    pub gems: u64,
    pub backpack: BackpackWire,
}

/// What a run changed, measured on the row before and after.
struct Tally {
    stacks_before: HashMap<Uuid, u64>,
    gold_before: u64,
    gems_before: u64,
    items_before: HashSet<Uuid>,
    dismantled: u64,
    discarded: u64,
}

impl Tally {
    fn start(entry: &CharacterDbEntryShop) -> Self {
        Tally {
            stacks_before: entry
                .inventory
                .0
                .backpack
                .stackable_items
                .counts()
                .collect(),
            gold_before: entry.wallet.0.balance(GOLD),
            gems_before: entry.wallet.0.balance(GEMS),
            items_before: entry.inventory.0.backpack.items.0.keys().copied().collect(),
            dismantled: 0,
            discarded: 0,
        }
    }

    fn finish(
        self,
        globals: &ServerGlobal,
        entry: &CharacterDbEntryShop,
        lines: Vec<ChestLine>,
        dismantle: bool,
        discard_jewellery: bool,
        now: i64,
    ) -> ChestRunResponse {
        let mut received = Vec::new();
        for (t, n) in entry.inventory.0.backpack.stackable_items.counts() {
            let before = self.stacks_before.get(&t).copied().unwrap_or(0);
            if n > before {
                received.push(ReceivedWire {
                    template_id: t,
                    name: template_name(globals, t),
                    count: n - before,
                });
            }
        }
        received.sort_by(|a, b| a.name.cmp(&b.name).then(a.template_id.cmp(&b.template_id)));
        let mut items: Vec<KeptItemWire> = entry
            .inventory
            .0
            .backpack
            .items
            .0
            .iter()
            .filter(|(id, _)| !self.items_before.contains(id))
            .map(|(id, it)| KeptItemWire {
                id: *id,
                template_id: it.item_template_id,
                name: template_name(globals, it.item_template_id),
            })
            .collect();
        items.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
        let gold = entry.wallet.0.balance(GOLD);
        let gems = entry.wallet.0.balance(GEMS);
        ChestRunResponse {
            replayed: false,
            opened: lines.iter().map(|l| l.opened).sum(),
            lines,
            dismantle,
            dismantled: self.dismantled,
            discard_jewellery,
            discarded: self.discarded,
            items,
            received,
            gold_received: gold.saturating_sub(self.gold_before),
            gems_spent: self.gems_before.saturating_sub(gems),
            gold,
            gems,
            backpack: backpack_of(entry, now),
        }
    }
}

fn replayed_run(
    entry: &CharacterDbEntryShop,
    request_id: Uuid,
    dismantle: bool,
    discard_jewellery: bool,
    now: i64,
) -> Option<ChestRunResponse> {
    let done = entry.server_state.0.supporter_agents.replay(request_id)?;
    Some(ChestRunResponse {
        replayed: true,
        opened: done.items,
        lines: Vec::new(),
        // The retried request carries the tick it was applied with. The Gems
        // it spent are not in the action record, so none are echoed.
        dismantle,
        dismantled: 0,
        discard_jewellery,
        discarded: done.discarded,
        items: Vec::new(),
        received: Vec::new(),
        gold_received: done.gold_received,
        gems_spent: 0,
        gold: entry.wallet.0.balance(GOLD),
        gems: entry.wallet.0.balance(GEMS),
        backpack: backpack_of(entry, now),
    })
}

/// The parts of the row one chest changes, to put back when that chest would
/// have gone over the backpack's safety ceiling.
struct Snapshot {
    character: blades_lib::user_data::CompleteCharacter,
    wallet: blades_lib::user_data::CompleteWallet,
    inventory: blades_lib::user_data::CompleteInventory,
    town: Option<Value>,
    server_state: blades_lib::server_state::ServerState,
}

impl Snapshot {
    fn take(entry: &CharacterDbEntryShop) -> Self {
        Snapshot {
            character: entry.character.0.clone(),
            wallet: entry.wallet.0.clone(),
            inventory: entry.inventory.0.clone(),
            town: entry.town.as_ref().map(|t| t.0.clone()),
            server_state: entry.server_state.0.clone(),
        }
    }

    fn restore(self, entry: &mut CharacterDbEntryShop) {
        entry.character.0 = self.character;
        entry.wallet.0 = self.wallet;
        entry.inventory.0 = self.inventory;
        entry.town = self.town.map(crate::json_db::JsonDbWrapper);
        entry.server_state.0 = self.server_state;
    }
}

/// The refusal for a run that could not open a single chest because the first
/// one would already have gone over the ceiling.
fn backpack_refusal(entry: &CharacterDbEntryShop, now: i64) -> AgentError {
    let b = backpack_of(entry, now);
    AgentError::Refused(json!({
        "reason": "backpackCeiling",
        "used": b.used,
        "ceiling": b.ceiling,
    }))
}

/// Dismantle what one chest just put in the backpack, seeded exactly as the
/// salvage agent seeds a salvage of the same item.
fn dismantle(
    globals: &ServerGlobal,
    entry: &mut CharacterDbEntryShop,
    received: &[Uuid],
    tracker: &mut InventoryChangeTracker,
) -> agents::Dismantled {
    agents::dismantle_received(
        &mut entry.inventory.0,
        received,
        &globals.static_data.salvage_recipes,
        &mut crate::chest_autosell::salvage_pick,
        tracker,
    )
}

fn remember(entry: &mut CharacterDbEntryShop, request_id: Uuid, now: i64, r: &ChestRunResponse) {
    entry
        .server_state
        .0
        .supporter_agents
        .remember(AgentActionSummary {
            id: Uuid::new_v4(),
            request_id,
            kind: AgentActionKind::ChestOpen,
            at_ms: now * 1000,
            items: r.opened,
            stackable_units: 0,
            gold_received: r.gold_received,
            gold_spent: 0,
            units_received: r.received.iter().map(|x| x.count).sum(),
            undone: false,
            discarded: r.discarded,
        });
}

// ---------------------------------------------------------------------------
// POST chests/open — the player's own chests
// ---------------------------------------------------------------------------

#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct OpenTierLine {
    pub tier: i64,
    pub count: u64,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct OpenOwnRequest {
    pub user_id: Uuid,
    pub character_id: Uuid,
    #[serde(default)]
    pub alt_uuid: Option<Uuid>,
    pub request_id: Uuid,
    pub tiers: Vec<OpenTierLine>,
    /// The tick the player saw: dismantle the gear of these chests.
    pub dismantle: bool,
    /// The "Schmuck wegwerfen" tick the player saw: throw away the rings and
    /// necklaces of these chests. Absent = keep them.
    #[serde(default)]
    pub discard_jewellery: bool,
}

fn check_counts(counts: impl Iterator<Item = u64> + Clone) -> Result<(), AgentError> {
    if counts.clone().next().is_none() || counts.clone().any(|c| c == 0) {
        return Err(Mismatch::Empty.into());
    }
    if counts.fold(0u64, |a, c| a.saturating_add(c)) > MAX_CHESTS_PER_REQUEST {
        return Err(AgentError::BadRequest("too many chests in one request"));
    }
    Ok(())
}

pub(crate) async fn open_own_core(
    conn: &mut AsyncPgConnection,
    globals: &ServerGlobal,
    req: &OpenOwnRequest,
    autosell: bool,
    now: i64,
) -> Result<ChestRunResponse, AgentError> {
    check_counts(req.tiers.iter().map(|l| l.count))?;
    let mut seen = HashSet::new();
    if req.tiers.iter().any(|l| !seen.insert(l.tier)) {
        return Err(AgentError::BadRequest("a tier is named twice"));
    }
    let (mut entry, home) = load_for(
        conn,
        req.user_id,
        Some(req.character_id),
        req.alt_uuid,
        true,
    )
    .await?;
    if let Some(r) = replayed_run(
        &entry,
        req.request_id,
        req.dismantle,
        req.discard_jewellery,
        now,
    ) {
        return Ok(r);
    }
    let roll_alt = match home.parked_alt() {
        Some(alt) => crate::alt_roll::for_parked(conn, entry.id, alt).await,
        None => crate::alt_roll::for_character(conn, entry.id).await,
    };
    // The tick, or the player's #882 switch: both dismantle, as the collect
    // route does with the switch on.
    let seller = crate::chest_autosell::seller(globals, req.dismantle || autosell);
    let opener_level = i64::from(entry.character.0.level);
    let ceiling = backpack_ceiling(gift_capacity::backpack_capacity(&entry.character.0, now));
    let mut tally = Tally::start(&entry);
    let mut lines = Vec::with_capacity(req.tiers.len());
    for want in &req.tiers {
        let mut line = ChestLine {
            tier: Some(want.tier),
            product_id: None,
            asked: want.count,
            opened: 0,
            stopped: None,
        };
        while line.opened < want.count {
            // Oldest first, as the treasury lists them.
            let Some(chest) = entry
                .inventory
                .0
                .treasury
                .chests()
                .iter()
                .find(|c| c.tier == want.tier)
                .cloned()
            else {
                line.stopped = Some("none");
                break;
            };
            // `settle_opened_chest` removes by id (treasury first, then the
            // overflow treasury). Only open a chest whose id names exactly
            // this chest, so the one removed is the one rolled.
            let same_id: Vec<_> = entry
                .inventory
                .0
                .treasury
                .chests()
                .iter()
                .filter(|c| c.id == chest.id)
                .collect();
            if same_id.len() != 1
                || same_id[0].tier != chest.tier
                || same_id[0].level != chest.level
            {
                log::warn!(
                    "[supporter-agents] character {}: chest id {} is not unique in the treasury; line stopped",
                    entry.id,
                    chest.id
                );
                line.stopped = Some("none");
                break;
            }
            let before = Snapshot::take(&entry);
            let used_before = gift_capacity::backpack_used(&entry.inventory.0);
            let mut reward = crate::chests::roll_treasury_chest(
                globals,
                crate::chests::TreasuryRoll {
                    character_id: entry.id,
                    chest_id: &chest.id,
                    tier: chest.tier,
                    level: chest.level,
                    roll_alt,
                },
                &entry.inventory.0,
                &entry.server_state.0,
                opener_level,
            );
            let what = format!("agent: chest {} of {}", chest.id, entry.id);
            // "Schmuck wegwerfen": the rings and necklaces never reach the
            // backpack, so they yield nothing and do not count toward the
            // ceiling. Before the dismantle step, as the player asked.
            let mut discarded = 0;
            if req.discard_jewellery {
                let n = reward.items.len();
                reward.items.retain(|ri| {
                    !agents::is_discardable_jewellery(
                        ri.item.item_template_id,
                        &globals.game_data.items_template,
                    )
                });
                discarded = (n - reward.items.len()) as u64;
            }
            let rolled = reward.items.len();
            crate::chests::settle_opened_chest(
                &mut reward,
                seller.as_ref(),
                &what,
                &mut entry.wallet.0,
                &mut entry.inventory.0,
                &mut entry.character.0,
                &chest.id,
            );
            let used_after = gift_capacity::backpack_used(&entry.inventory.0);
            if over_ceiling(used_before, used_after, ceiling) {
                before.restore(&mut entry);
                line.stopped = Some("backpack");
                break;
            }
            tally.dismantled += (rolled - reward.items.len()) as u64;
            tally.discarded += discarded;
            line.opened += 1;
        }
        lines.push(line);
    }
    if lines.iter().all(|l| l.opened == 0) {
        if lines.iter().any(|l| l.stopped == Some("backpack")) {
            return Err(backpack_refusal(&entry, now));
        }
        return Err(AgentError::Refused(json!({"reason": "noChests"})));
    }
    let r = tally.finish(
        globals,
        &entry,
        lines,
        req.dismantle,
        req.discard_jewellery,
        now,
    );
    remember(&mut entry, req.request_id, now, &r);
    log::info!(
        "[supporter-agents] character {} opened {} own chest(s), dismantled {} piece(s), discarded {} jewellery",
        entry.id,
        r.opened,
        r.dismantled,
        r.discarded
    );
    write_for(conn, entry, home).await?;
    Ok(r)
}

/// `POST /dev/v1/supporter-agents/chests/open` — open the player's own chests.
#[post("/blades.bgs.services/api/dev/v1/supporter-agents/chests/open")]
pub async fn post_chests_open(
    req: HttpRequest,
    app_state: web::Data<std::sync::Arc<ServerGlobal>>,
    body: Result<web::Json<OpenOwnRequest>, actix_web::Error>,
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
    // The in-game switch is read outside the transaction, as the game reads it.
    let autosell = crate::chest_autosell::enabled_for(&globals.db_pool, body.user_id).await;
    let g = globals.clone();
    respond(
        in_tx(&globals, move |conn| {
            async move { open_own_core(conn, &g, &body, autosell, now_ms() / 1000).await }
                .scope_boxed()
        })
        .await,
    )
}

// ---------------------------------------------------------------------------
// POST chests/buy — store chests for one Gem, opened at once
// ---------------------------------------------------------------------------

#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct BuyChestLine {
    pub product_id: Uuid,
    pub quantity: u64,
    /// The price per chest the player was shown (in Gems).
    pub unit_price: u64,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct BuyChestsRequest {
    pub user_id: Uuid,
    pub character_id: Uuid,
    #[serde(default)]
    pub alt_uuid: Option<Uuid>,
    pub request_id: Uuid,
    pub lines: Vec<BuyChestLine>,
    /// The tick the player saw: dismantle the gear of these chests.
    pub dismantle: bool,
    /// The "Schmuck wegwerfen" tick the player saw. Absent = keep them.
    #[serde(default)]
    pub discard_jewellery: bool,
}

pub(crate) async fn buy_chests_core(
    conn: &mut AsyncPgConnection,
    globals: &ServerGlobal,
    req: &BuyChestsRequest,
    now: i64,
) -> Result<ChestRunResponse, AgentError> {
    check_counts(req.lines.iter().map(|l| l.quantity))?;
    let mut seen = HashSet::new();
    for l in &req.lines {
        if !seen.insert(l.product_id) {
            return Err(Mismatch::Duplicate { id: l.product_id }.into());
        }
    }
    let (mut entry, home) = load_for(
        conn,
        req.user_id,
        Some(req.character_id),
        req.alt_uuid,
        true,
    )
    .await?;
    if let Some(r) = replayed_run(
        &entry,
        req.request_id,
        req.dismantle,
        req.discard_jewellery,
        now,
    ) {
        return Ok(r);
    }
    let level = u64::from(entry.character.0.level);
    let mut listed: HashMap<Uuid, ShopChest> = shop_chests(&globals.static_data, now, level)
        .into_iter()
        .map(|c| (c.terms.product_id, c))
        .collect();
    for l in &req.lines {
        let Some(offer) = listed.get(&l.product_id) else {
            return Err(AgentError::Refused(
                json!({"reason": "notOnSale", "productId": l.product_id}),
            ));
        };
        if offer.price.quantity != l.unit_price {
            return Err(AgentError::Refused(json!({
                "reason": "priceChanged", "productId": l.product_id, "price": offer.price.quantity
            })));
        }
    }
    let roll_alt = match home.parked_alt() {
        Some(alt) => crate::alt_roll::for_parked(conn, entry.id, alt).await,
        None => crate::alt_roll::for_character(conn, entry.id).await,
    };
    let ceiling = backpack_ceiling(gift_capacity::backpack_capacity(&entry.character.0, now));
    let mut tally = Tally::start(&entry);
    let mut tracker = InventoryChangeTracker::default();
    let mut lines = Vec::with_capacity(req.lines.len());
    let mut short_of: Option<u64> = None;
    for l in &req.lines {
        let Some(offer) = listed.remove(&l.product_id) else {
            continue;
        };
        let mut line = ChestLine {
            tier: Some(offer.tier as i64),
            product_id: Some(l.product_id),
            asked: l.quantity,
            opened: 0,
            stopped: None,
        };
        while line.opened < l.quantity {
            if offer.terms.remaining(&entry.server_state.0) == Some(0) {
                line.stopped = Some("limit");
                break;
            }
            if entry.wallet.0.balance(offer.price.currency_id) < offer.price.quantity {
                line.stopped = Some("currency");
                short_of.get_or_insert(offer.price.quantity);
                break;
            }
            let before = Snapshot::take(&entry);
            let tracker_before = tracker.clone();
            let used_before = gift_capacity::backpack_used(&entry.inventory.0);
            let (reward, _town) = global_shop::apply_purchase(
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
            let mut ids: Vec<Uuid> = reward.items.iter().map(|ri| ri.id).collect();
            let mut discarded = 0;
            if req.discard_jewellery {
                let (gone, left) = agents::discard_received_jewellery(
                    &mut entry.inventory.0,
                    &ids,
                    &globals.game_data.items_template,
                    &mut tracker,
                );
                discarded = gone;
                ids = left;
            }
            let mut dismantled = 0;
            if req.dismantle {
                dismantled = dismantle(globals, &mut entry, &ids, &mut tracker).items;
            }
            let used_after = gift_capacity::backpack_used(&entry.inventory.0);
            if over_ceiling(used_before, used_after, ceiling) {
                // Put the purchase back whole: the Gem, the store counters
                // and the loot.
                before.restore(&mut entry);
                tracker = tracker_before;
                line.stopped = Some("backpack");
                break;
            }
            tally.dismantled += dismantled;
            tally.discarded += discarded;
            line.opened += 1;
        }
        lines.push(line);
    }
    if lines.iter().all(|l| l.opened == 0) {
        let stopped = lines.iter().find_map(|l| l.stopped);
        return Err(AgentError::Refused(match (stopped, short_of) {
            (Some("backpack"), _) => return Err(backpack_refusal(&entry, now)),
            (Some("currency"), Some(need)) => json!({
                "reason": "notEnoughCurrency",
                "currencyId": GEMS,
                "need": need,
                "have": entry.wallet.0.balance(GEMS),
            }),
            _ => json!({"reason": "shopLimit"}),
        }));
    }
    if tally.dismantled > 0 || tally.discarded > 0 {
        entry.inventory.0.backpack_version += 1;
    }
    let r = tally.finish(
        globals,
        &entry,
        lines,
        req.dismantle,
        req.discard_jewellery,
        now,
    );
    remember(&mut entry, req.request_id, now, &r);
    log::info!(
        "[supporter-agents] character {} bought and opened {} store chest(s), dismantled {} piece(s), discarded {} jewellery",
        entry.id,
        r.opened,
        r.dismantled,
        r.discarded
    );
    write_for(conn, entry, home).await?;
    Ok(r)
}

/// `POST /dev/v1/supporter-agents/chests/buy` — buy today's one-Gem store
/// chests through the game's purchase core and open them.
#[post("/blades.bgs.services/api/dev/v1/supporter-agents/chests/buy")]
pub async fn post_chests_buy(
    req: HttpRequest,
    app_state: web::Data<std::sync::Arc<ServerGlobal>>,
    body: Result<web::Json<BuyChestsRequest>, actix_web::Error>,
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
            async move { buy_chests_core(conn, &g, &body, now_ms() / 1000).await }.scope_boxed()
        })
        .await,
    )
}

#[cfg(test)]
#[path = "chests_tests.rs"]
mod tests;
