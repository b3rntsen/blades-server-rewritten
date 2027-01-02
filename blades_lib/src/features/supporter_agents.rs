//! Supporter "AI agents" — time savers for community supporters (web: Supporter →
//! AI Agents).
//!
//! # The rule every function here keeps
//!
//! An agent does **exactly** what the player could do by hand in the game, through
//! the server's own code for that action, at the same prices, stock, merchant gold,
//! restock timing and salvage yields. It never pays more, never finds more stock,
//! never rolls better. What it saves is the walking and tapping.
//!
//! * Selling goes through [`merchant::apply_sell`], the function behind
//!   `POST /shops/{id}/sell`, one line at a time against the character's OWN town
//!   merchants (retail had no sell route in someone else's town). A merchant pays
//!   `min(asking, its remaining gold)`, exactly as in the game.
//! * Salvaging goes through [`salvage::salvage_reward`], the function behind
//!   `POST /salvages`, with the same per-tempering-level yield table.
//! * "Sell slowly at full price" waits for the merchants' own 10-hour restock: the
//!   queue only sells a line when a merchant can pay its whole asking price, which
//!   is what a patient player does by coming back after each restock.
//!
//! # Never lose an item
//!
//! Every write records what it removed (the whole item, verbatim) and what it
//! paid into the character, so the most recent action can be undone for
//! [`UNDO_WINDOW_MS`] (a salvage for [`SALVAGE_UNDO_WINDOW_MS`]). Undo is all-or-nothing and is refused rather than guessed
//! when the character no longer holds what the action gave it (gold or materials
//! already spent, an item already bought back in the game).
//!
//! Requests name what the player SAW (template, tempering level, stack count); a
//! request that no longer matches the character is refused whole, never applied
//! in part.
//!
//! Pure: no DB, no HTTP, no RNG of its own — the server wires these to the row.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::economy::GOLD;
use crate::features::merchant::{self, MerchantWindow, SellPrices};
use crate::features::salvage;
use crate::user_data::{CompleteInventory, CompleteWallet, InventoryChangeTracker, Item};

/// How long the most recent agent sale or purchase stays undoable.
///
/// The game's own buyback lasts 5 minutes ([`merchant::BUYBACK_MS`]); an agent
/// works on many items at once from a web page, so the safety net is longer. Undo
/// gives back exactly what the action took and takes back exactly what it gave, so
/// it cannot make anything.
pub const UNDO_WINDOW_MS: i64 = 60 * 60 * 1000;

/// How long an agent SALVAGE stays undoable: the game's own buyback window
/// (owner decision d205). Salvage yields are random; a long undo would let a
/// player undo and salvage the same item again in the game for a second roll.
/// Five minutes, as for the merchant's buyback, keeps that to what the game
/// itself allows.
pub const SALVAGE_UNDO_WINDOW_MS: i64 = merchant::BUYBACK_MS;

/// The undo window for an action of this kind.
pub fn undo_window_ms(kind: AgentActionKind) -> i64 {
    match kind {
        AgentActionKind::Salvage => SALVAGE_UNDO_WINDOW_MS,
        _ => UNDO_WINDOW_MS,
    }
}

/// Request ids remembered for idempotency (a retried POST returns the first
/// answer instead of acting twice).
pub const MAX_REMEMBERED_REQUESTS: usize = 64;

/// Summaries kept for the "recent actions" list.
pub const MAX_HISTORY: usize = 25;

/// Most lines one queue may hold.
pub const MAX_QUEUE_LINES: usize = 400;

/// Most lines one request may name.
pub const MAX_REQUEST_LINES: usize = 400;

// ---------------------------------------------------------------------------
// Persisted state (`server_state.supporterAgents`)
// ---------------------------------------------------------------------------

/// Everything the agents remember about one character. Server-only.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct SupporterAgentsState {
    /// The most recent write, in full, so it can be undone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_action: Option<AgentAction>,
    /// Short summaries of recent writes, newest first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<AgentActionSummary>,
    /// The slow-sell queue, in the order the player queued it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub queue: Vec<QueuedSale>,
    /// The chest agents' "dismantle automatically" ticks (board 45).
    #[serde(skip_serializing_if = "ChestSettings::is_default")]
    pub chest_settings: ChestSettings,
}

/// The chest agents' persistent ticks (board 45, HauDrauf): one per category.
/// Both default OFF, so a chest opened by an agent gives its gear exactly as in
/// the game until the player ticks the box.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct ChestSettings {
    /// Dismantle the gear of store chests the agent buys and opens.
    pub dismantle_shop_chests: bool,
    /// Dismantle the gear of the player's own (treasury) chests the agent opens.
    pub dismantle_own_chests: bool,
    /// Throw away the rings and necklaces of store chests the agent opens
    /// (board 45, HauDrauf: "Schmuck wegwerfen"). Artifacts are kept.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub discard_jewellery_shop_chests: bool,
    /// The same for the player's own chests.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub discard_jewellery_own_chests: bool,
}

impl ChestSettings {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

impl SupporterAgentsState {
    pub fn is_empty(&self) -> bool {
        self.last_action.is_none()
            && self.history.is_empty()
            && self.queue.is_empty()
            && self.chest_settings.is_default()
    }

    /// The summary of an earlier request with this id, if it was already applied.
    pub fn replay(&self, request_id: Uuid) -> Option<&AgentActionSummary> {
        self.history.iter().find(|h| h.request_id == request_id)
    }

    /// File a finished action that cannot be undone (a store purchase): its
    /// summary heads the history, so a retried request replays, and the
    /// undoable action stays what it was.
    pub fn remember(&mut self, summary: AgentActionSummary) {
        self.history.insert(0, summary);
        self.history
            .truncate(MAX_HISTORY.max(MAX_REMEMBERED_REQUESTS));
    }

    /// File a finished action: it becomes the undoable one, and its summary
    /// heads the history.
    pub fn record(&mut self, action: AgentAction) {
        self.history.insert(0, action.summary());
        self.history
            .truncate(MAX_HISTORY.max(MAX_REMEMBERED_REQUESTS));
        self.last_action = Some(action);
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum AgentActionKind {
    /// Sold now, at whatever the merchants could pay.
    Sell,
    /// Sold by the slow queue, each line at its full asking price.
    QueuedSell,
    /// Salvaged at the smithy.
    Salvage,
    /// Bought from a guildmate's merchant.
    Buy,
    /// Bought in the game's store (board 45). Never undoable: only
    /// remembered, so a retried request is not bought twice.
    ShopBuy,
    /// Opened chests — the player's own, or store chests bought for them
    /// (board 45). Never undoable (a chest cannot be closed again): only
    /// remembered, like [`AgentActionKind::ShopBuy`].
    ChestOpen,
}

/// An instanced item an action took out of the backpack, verbatim.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RemovedItem {
    pub id: Uuid,
    #[serde(flatten)]
    pub item: Item,
}

/// What one action did to one merchant, so undo can put it back.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct MerchantEffect {
    pub shop_id: Uuid,
    pub catalog_id: Uuid,
    /// Gold the merchant paid out (its `revenue` moved down by this much).
    pub paid_out: u64,
    /// The game's own 5-minute buyback slots the sale opened. Undo closes them,
    /// or the player could take the item back twice.
    pub buyback_ids: Vec<Uuid>,
    /// A purchase in someone else's town: the visitor's ledger key in
    /// `server_state.visitedShops`, what was bought (bundle -> units) and the
    /// gold paid in, so undo can give the stock back to the same catalog.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visited_key: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub bought: BTreeMap<Uuid, u64>,
    pub paid_in: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentAction {
    pub id: Uuid,
    pub request_id: Uuid,
    pub kind: AgentActionKind,
    pub at_ms: i64,
    /// Instanced items removed from the backpack.
    #[serde(default)]
    pub items: Vec<RemovedItem>,
    /// Stackables removed, template -> count.
    #[serde(default)]
    pub stackables: BTreeMap<Uuid, u64>,
    /// Gold paid into the wallet.
    #[serde(default)]
    pub gold_received: u64,
    /// Gold taken out of the wallet (a purchase).
    #[serde(default)]
    pub gold_spent: u64,
    /// Stackables paid into the backpack (salvage materials, bought goods).
    #[serde(default)]
    pub stackables_received: BTreeMap<Uuid, u64>,
    /// Instanced items paid into the backpack (bought gear).
    #[serde(default)]
    pub items_received: Vec<Uuid>,
    #[serde(default)]
    pub merchants: Vec<MerchantEffect>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undone_at_ms: Option<i64>,
}

impl AgentAction {
    pub fn summary(&self) -> AgentActionSummary {
        AgentActionSummary {
            id: self.id,
            request_id: self.request_id,
            kind: self.kind,
            at_ms: self.at_ms,
            items: self.items.len() as u64,
            stackable_units: self.stackables.values().sum(),
            gold_received: self.gold_received,
            gold_spent: self.gold_spent,
            units_received: self.stackables_received.values().sum::<u64>()
                + self.items_received.len() as u64,
            undone: self.undone_at_ms.is_some(),
            discarded: 0,
        }
    }

    pub fn undoable_until(&self) -> i64 {
        self.at_ms + undo_window_ms(self.kind)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentActionSummary {
    pub id: Uuid,
    pub request_id: Uuid,
    pub kind: AgentActionKind,
    pub at_ms: i64,
    pub items: u64,
    pub stackable_units: u64,
    pub gold_received: u64,
    pub gold_spent: u64,
    pub units_received: u64,
    pub undone: bool,
    /// Rings and necklaces a chest run threw away ("Schmuck wegwerfen").
    /// A field, not a new action kind, so an older server still reads the
    /// record.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub discarded: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// One line of the slow-sell queue.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct QueuedSale {
    pub line_id: Uuid,
    pub queued_at_ms: i64,
    /// Set for an instanced item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<ItemExpectation>,
    /// Set for a stack: the template and how many units are still to sell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack: Option<StackLine>,
    /// Units already sold (1 for a sold item).
    #[serde(default)]
    pub sold_units: u64,
    #[serde(default)]
    pub gold_received: u64,
    /// Why the line stopped, when it did without selling (the player sold or
    /// equipped it in the game, …). A stopped line is never retried.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped: Option<String>,
}

impl QueuedSale {
    pub fn is_open(&self) -> bool {
        self.stopped.is_none()
            && match (&self.item, &self.stack) {
                (Some(_), _) => self.sold_units == 0,
                (None, Some(s)) => s.count > 0,
                (None, None) => false,
            }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "camelCase")]
pub struct StackLine {
    pub template_id: Uuid,
    pub count: u64,
}

// ---------------------------------------------------------------------------
// Requests and the "does the character still match what the player saw" check
// ---------------------------------------------------------------------------

/// An instanced item as the player saw it on the page. The id alone is not
/// enough: a request is refused if the item was re-tempered (or replaced) since.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "camelCase")]
pub struct ItemExpectation {
    pub id: Uuid,
    pub template_id: Uuid,
    #[serde(default)]
    pub tempering_level: u64,
}

/// A stack as the player saw it: sell `count` of `held`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StackExpectation {
    pub template_id: Uuid,
    pub count: u64,
    pub held: u64,
}

/// Why a request was refused. Each names the line so the page can say which.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", tag = "reason")]
pub enum Mismatch {
    /// Nothing to do.
    Empty,
    /// More lines than one request may carry.
    TooMany { max: usize },
    /// The same item or stack named twice.
    Duplicate { id: Uuid },
    /// The item is worn. Agents never touch equipped gear.
    Equipped { id: Uuid },
    /// The potion is on the potion bar.
    EquippedConsumable { template_id: Uuid },
    /// The character does not hold this item (sold, salvaged or gone since).
    NotHeld { id: Uuid },
    /// The item is there but is not what the player saw.
    Changed { id: Uuid },
    /// The stack count is not what the player saw.
    StackChanged {
        template_id: Uuid,
        expected: u64,
        held: u64,
    },
    /// Asked to sell 0 units, or more than are held.
    BadCount { template_id: Uuid },
    /// Salvage: no recipe breaks this item down.
    NoSalvageRecipe { id: Uuid },
    /// The merchants would now pay less than the player was shown.
    PriceDropped { quoted: u64, now: u64 },
}

fn is_equipped(inv: &CompleteInventory, id: Uuid) -> bool {
    inv.loadout.equipped_items.0.values().any(|e| e.id == id)
}

/// Check every named item against the backpack. Equipped is refused even if the
/// same id somehow also sits in the backpack.
pub fn check_items(inv: &CompleteInventory, items: &[ItemExpectation]) -> Result<(), Mismatch> {
    let mut seen = HashSet::new();
    for want in items {
        if !seen.insert(want.id) {
            return Err(Mismatch::Duplicate { id: want.id });
        }
        if is_equipped(inv, want.id) {
            return Err(Mismatch::Equipped { id: want.id });
        }
        let Some(have) = inv.backpack.items.0.get(&want.id) else {
            return Err(Mismatch::NotHeld { id: want.id });
        };
        if have.item_template_id != want.template_id || have.tempering_level != want.tempering_level
        {
            return Err(Mismatch::Changed { id: want.id });
        }
    }
    Ok(())
}

/// Check every named stack: held count exactly as seen, a count within it, and
/// never a potion on the potion bar.
pub fn check_stacks(inv: &CompleteInventory, stacks: &[StackExpectation]) -> Result<(), Mismatch> {
    let mut seen = HashSet::new();
    for s in stacks {
        if !seen.insert(s.template_id) {
            return Err(Mismatch::Duplicate { id: s.template_id });
        }
        if inv.loadout.equipped_consumables.contains(&s.template_id) {
            return Err(Mismatch::EquippedConsumable {
                template_id: s.template_id,
            });
        }
        let held = inv.backpack.stackable_items.count(s.template_id);
        if held != s.held {
            return Err(Mismatch::StackChanged {
                template_id: s.template_id,
                expected: s.held,
                held,
            });
        }
        if s.count == 0 || s.count > held {
            return Err(Mismatch::BadCount {
                template_id: s.template_id,
            });
        }
    }
    Ok(())
}

pub fn check_request(
    inv: &CompleteInventory,
    items: &[ItemExpectation],
    stacks: &[StackExpectation],
) -> Result<(), Mismatch> {
    if items.is_empty() && stacks.is_empty() {
        return Err(Mismatch::Empty);
    }
    if items.len() + stacks.len() > MAX_REQUEST_LINES {
        return Err(Mismatch::TooMany {
            max: MAX_REQUEST_LINES,
        });
    }
    check_items(inv, items)?;
    check_stacks(inv, stacks)
}

// ---------------------------------------------------------------------------
// Selling now
// ---------------------------------------------------------------------------

/// One thing to sell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum SellLine {
    Item { id: Uuid },
    Stack { template_id: Uuid, count: u64 },
}

/// Where one line goes and what it fetches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedSale {
    pub line: SellLine,
    pub shop_id: Uuid,
    /// The game's own price for it ([`SellPrices::item_price`] /
    /// [`SellPrices::stackable_price`]).
    pub asking: u64,
    /// What that merchant pays: `min(asking, its gold left)`.
    pub paid: u64,
}

pub fn asking_price(prices: &SellPrices, inv: &CompleteInventory, line: SellLine) -> u64 {
    match line {
        SellLine::Item { id } => inv
            .backpack
            .items
            .0
            .get(&id)
            .map(|i| prices.item_price(i))
            .unwrap_or(0),
        SellLine::Stack { template_id, count } => prices.stackable_price(template_id, count),
    }
}

/// The merchant that should take a line of `asking` gold: the one with the least
/// gold that can still pay it in full (keeping the deep purses for dear items),
/// else the one with the most gold. Ties go to the lower shop id so a plan is
/// reproducible.
fn pick_merchant(budgets: &[(Uuid, u64)], asking: u64) -> Option<usize> {
    let full = budgets
        .iter()
        .enumerate()
        .filter(|(_, (_, b))| *b >= asking)
        .min_by_key(|(_, (id, b))| (*b, *id))
        .map(|(i, _)| i);
    full.or_else(|| {
        budgets
            .iter()
            .enumerate()
            .max_by_key(|(_, (id, b))| (*b, std::cmp::Reverse(*id)))
            .map(|(i, _)| i)
    })
}

/// Plan an immediate sale across the character's merchants (`budgets` = each
/// merchant's remaining gold). Dearest lines first. Pure: nothing is moved.
pub fn plan_sell_now(
    prices: &SellPrices,
    inv: &CompleteInventory,
    budgets: &[(Uuid, u64)],
    lines: &[SellLine],
) -> Vec<PlannedSale> {
    let mut budgets: Vec<(Uuid, u64)> = budgets.to_vec();
    let mut priced: Vec<(SellLine, u64)> = lines
        .iter()
        .map(|l| (*l, asking_price(prices, inv, *l)))
        .collect();
    priced.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| line_key(&a.0).cmp(&line_key(&b.0)))
    });
    let mut out = Vec::with_capacity(priced.len());
    for (line, asking) in priced {
        let Some(i) = pick_merchant(&budgets, asking) else {
            break; // no merchant at all
        };
        let paid = asking.min(budgets[i].1);
        budgets[i].1 -= paid;
        out.push(PlannedSale {
            line,
            shop_id: budgets[i].0,
            asking,
            paid,
        });
    }
    out
}

fn line_key(l: &SellLine) -> Uuid {
    match l {
        SellLine::Item { id } => *id,
        SellLine::Stack { template_id, .. } => *template_id,
    }
}

/// Execute planned sales through the game's own sell function, one line at a
/// time, recording everything undo needs into `action`.
///
/// Returns `Err(paid_now)` without having changed anything the caller keeps if
/// the merchants would now pay less than `min_total` — but the caller must run
/// this inside the transaction and drop all state on error anyway.
#[allow(clippy::too_many_arguments)]
pub fn execute_sales(
    prices: &SellPrices,
    windows: &mut HashMap<Uuid, MerchantWindow>,
    plan: &[PlannedSale],
    inv: &mut CompleteInventory,
    wallet: &mut CompleteWallet,
    tracker: &mut InventoryChangeTracker,
    action: &mut AgentAction,
    now_ms: i64,
) -> u64 {
    let mut total = 0u64;
    for p in plan {
        let Some(window) = windows.get_mut(&p.shop_id) else {
            continue;
        };
        let (items, stacks): (Vec<Uuid>, HashMap<Uuid, u64>) = match p.line {
            SellLine::Item { id } => (vec![id], HashMap::new()),
            SellLine::Stack { template_id, count } => {
                (Vec::new(), HashMap::from([(template_id, count)]))
            }
        };
        // Keep the item verbatim BEFORE the sale removes it.
        let kept = match p.line {
            SellLine::Item { id } => inv
                .backpack
                .items
                .0
                .get(&id)
                .cloned()
                .map(|item| RemovedItem { id, item }),
            SellLine::Stack { .. } => None,
        };
        let outcome = merchant::apply_sell(
            prices, window, p.shop_id, &items, &stacks, inv, wallet, tracker, now_ms,
        );
        if !outcome.unknown.is_empty() {
            // Checked before planning, inside the same locked transaction: cannot
            // happen. Nothing was sold for that line, so nothing to record.
            continue;
        }
        let paid = outcome.gold_paid;
        total += paid;
        action.gold_received += paid;
        if let Some(k) = kept {
            action.items.push(k);
        }
        if let SellLine::Stack { template_id, count } = p.line {
            *action.stackables.entry(template_id).or_insert(0) += count;
        }
        let catalog_id = window.catalog_id;
        let effect = match action
            .merchants
            .iter_mut()
            .find(|m| m.shop_id == p.shop_id && m.catalog_id == catalog_id)
        {
            Some(e) => e,
            None => {
                action.merchants.push(MerchantEffect {
                    shop_id: p.shop_id,
                    catalog_id,
                    ..Default::default()
                });
                action.merchants.last_mut().expect("just pushed")
            }
        };
        effect.paid_out += paid;
        effect
            .buyback_ids
            .extend(outcome.buybacks.iter().map(|b| b.id));
    }
    total
}

// ---------------------------------------------------------------------------
// Selling slowly, at full price
// ---------------------------------------------------------------------------

/// Sell what the queue can sell at FULL price right now. A line is sold only when
/// one merchant can pay its whole asking price; a stack sells as many whole units
/// as a merchant can pay in full. Lines whose item is gone, worn or changed stop
/// (they are never retried). Returns the plan executed (possibly empty).
pub fn plan_queue_step(
    prices: &SellPrices,
    inv: &CompleteInventory,
    budgets: &[(Uuid, u64)],
    queue: &mut [QueuedSale],
) -> Vec<(usize, PlannedSale)> {
    let mut budgets: Vec<(Uuid, u64)> = budgets.to_vec();
    // Stop lines that no longer match, first.
    for line in queue.iter_mut().filter(|l| l.is_open()) {
        if let Some(want) = &line.item {
            if is_equipped(inv, want.id) {
                line.stopped = Some("equipped in the game".into());
            } else if let Err(m) = check_items(inv, std::slice::from_ref(want)) {
                line.stopped = Some(match m {
                    Mismatch::NotHeld { .. } => "no longer in the backpack".into(),
                    _ => "changed since it was queued".into(),
                });
            }
        } else if let Some(s) = &mut line.stack {
            if inv.loadout.equipped_consumables.contains(&s.template_id) {
                line.stopped = Some("put on the potion bar".into());
            } else {
                // Never sell more than is held now; the player may have used some.
                let held = inv.backpack.stackable_items.count(s.template_id);
                if held == 0 {
                    line.stopped = Some("none left in the backpack".into());
                }
                s.count = s.count.min(held);
            }
        }
    }

    // Dearest first, like the immediate plan.
    let mut order: Vec<(usize, u64)> = queue
        .iter()
        .enumerate()
        .filter(|(_, l)| l.is_open())
        .map(|(i, l)| {
            let unit = match (&l.item, &l.stack) {
                (Some(it), _) => inv
                    .backpack
                    .items
                    .0
                    .get(&it.id)
                    .map(|x| prices.item_price(x))
                    .unwrap_or(0),
                (None, Some(s)) => prices.stackable_price(s.template_id, 1),
                _ => 0,
            };
            (i, unit)
        })
        .collect();
    order.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));

    let mut out = Vec::new();
    for (i, unit) in order {
        let line = &queue[i];
        if let Some(it) = &line.item {
            // Full price or not at all.
            let full: Option<usize> = budgets
                .iter()
                .enumerate()
                .filter(|(_, (_, b))| *b >= unit)
                .min_by_key(|(_, (id, b))| (*b, *id))
                .map(|(j, _)| j);
            if let Some(j) = full {
                budgets[j].1 -= unit;
                out.push((
                    i,
                    PlannedSale {
                        line: SellLine::Item { id: it.id },
                        shop_id: budgets[j].0,
                        asking: unit,
                        paid: unit,
                    },
                ));
            }
        } else if let Some(s) = &line.stack {
            let mut left = s.count;
            // Spread whole units over the merchants, richest first.
            let mut idx: Vec<usize> = (0..budgets.len()).collect();
            idx.sort_by(|a, b| {
                budgets[*b]
                    .1
                    .cmp(&budgets[*a].1)
                    .then(budgets[*a].0.cmp(&budgets[*b].0))
            });
            for j in idx {
                if left == 0 {
                    break;
                }
                let units = if unit == 0 {
                    left
                } else {
                    (budgets[j].1 / unit).min(left)
                };
                if units == 0 {
                    continue;
                }
                let gold = unit * units;
                budgets[j].1 -= gold;
                left -= units;
                out.push((
                    i,
                    PlannedSale {
                        line: SellLine::Stack {
                            template_id: s.template_id,
                            count: units,
                        },
                        shop_id: budgets[j].0,
                        asking: gold,
                        paid: gold,
                    },
                ));
            }
        }
    }
    out
}

/// Book what a queue step sold onto its lines.
pub fn book_queue_step(queue: &mut [QueuedSale], executed: &[(usize, PlannedSale)]) {
    for (i, p) in executed {
        let Some(line) = queue.get_mut(*i) else {
            continue;
        };
        line.gold_received += p.paid;
        match p.line {
            SellLine::Item { .. } => line.sold_units = 1,
            SellLine::Stack { count, .. } => {
                line.sold_units += count;
                if let Some(s) = &mut line.stack {
                    s.count = s.count.saturating_sub(count);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Salvage
// ---------------------------------------------------------------------------

/// Salvage the named items (already checked with [`check_items`]) through the
/// game's yield table, recording the removed items and the materials into
/// `action`. `pick(lo, hi)` is the uniform roll, injected like the game's own.
pub fn execute_salvage(
    inv: &mut CompleteInventory,
    items: &[ItemExpectation],
    captured: &HashMap<Uuid, HashMap<Uuid, u64>>,
    pick: &mut impl FnMut(Uuid, u64, u64) -> u64,
    tracker: &mut InventoryChangeTracker,
    action: &mut AgentAction,
) -> Result<BTreeMap<Uuid, u64>, Mismatch> {
    // Every item must have a recipe, or none is salvaged (the game would hand
    // back nothing for it — an item destroyed for no materials).
    for want in items {
        if salvage::recipe_for_item(&want.template_id).is_none() {
            return Err(Mismatch::NoSalvageRecipe { id: want.id });
        }
    }
    let mut total: BTreeMap<Uuid, u64> = BTreeMap::new();
    for want in items {
        let Some(item) = inv.backpack.items.0.remove(&want.id) else {
            return Err(Mismatch::NotHeld { id: want.id });
        };
        tracker.modified_backpack.items.insert(want.id);
        let one = salvage::SalvagedItem {
            // Nil: the item's own recipe, exactly what the client names.
            recipe_id: Uuid::nil(),
            item_template_id: item.item_template_id,
            tempering_level: item.tempering_level,
        };
        let id = want.id;
        let reward = salvage::salvage_reward(&[one], captured, &mut |lo, hi| pick(id, lo, hi));
        for (t, n) in reward.stackable_items {
            *total.entry(t).or_insert(0) += n;
        }
        action.items.push(RemovedItem { id, item });
    }
    for (t, n) in &total {
        inv.backpack.stackable_items.add(*t, *n);
        tracker.modified_backpack.stackable_items.insert(*t);
        *action.stackables_received.entry(*t).or_insert(0) += *n;
    }
    Ok(total)
}

/// Whether "Schmuck wegwerfen" throws this template away: a ring (type 10) or
/// a necklace (type 11) that is not an artifact. Artifacts (two of them are
/// rings) are kept, and a template the game data cannot name is kept.
pub fn is_discardable_jewellery(
    template: Uuid,
    items: &HashMap<Uuid, crate::game_data::GameDataItem>,
) -> bool {
    let base = crate::game_data::newblades_content::base_template(template);
    if crate::features::store_bundles::is_artifact(&template)
        || crate::features::store_bundles::is_artifact(&base)
    {
        return false;
    }
    items
        .get(&template)
        .or_else(|| items.get(&base))
        .is_some_and(|i| i.r#type == 10 || i.r#type == 11)
}

/// Throw away the rings and necklaces among `received` (ids a chest just put
/// in the backpack). They yield nothing. Returns how many went and the ids
/// that are left.
pub fn discard_received_jewellery(
    inv: &mut CompleteInventory,
    received: &[Uuid],
    items: &HashMap<Uuid, crate::game_data::GameDataItem>,
    tracker: &mut InventoryChangeTracker,
) -> (u64, Vec<Uuid>) {
    let mut gone = 0;
    let mut left = Vec::with_capacity(received.len());
    for id in received {
        let Some(template) = inv.backpack.items.0.get(id).map(|i| i.item_template_id) else {
            continue;
        };
        if is_discardable_jewellery(template, items) {
            inv.backpack.items.0.remove(id);
            tracker.modified_backpack.items.insert(*id);
            gone += 1;
        } else {
            left.push(*id);
        }
    }
    (gone, left)
}

/// What [`dismantle_received`] did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Dismantled {
    /// Items taken apart.
    pub items: u64,
    /// Items left in the backpack because the game has no salvage recipe for
    /// them (artifacts): dismantling them would destroy them for nothing.
    pub kept: Vec<Uuid>,
    /// Materials received, template -> units.
    pub materials: BTreeMap<Uuid, u64>,
}

/// Dismantle the gear a chest just put in the backpack (`received`, the
/// reward's freshly minted instance ids) through the game's salvage table —
/// exactly what salvaging each piece at the smithy right after opening would
/// give (board 45: "die zerlegten Sachen dürfen kein Gold, sondern Materialien
/// bringen"). An id no longer in the backpack is skipped; an item without a
/// salvage recipe is kept. `pick(item, lo, hi)` is the uniform roll, seeded
/// by the caller like [`execute_salvage`]'s.
pub fn dismantle_received(
    inv: &mut CompleteInventory,
    received: &[Uuid],
    captured: &HashMap<Uuid, HashMap<Uuid, u64>>,
    pick: &mut impl FnMut(Uuid, u64, u64) -> u64,
    tracker: &mut InventoryChangeTracker,
) -> Dismantled {
    let mut out = Dismantled::default();
    for id in received {
        let Some(template) = inv.backpack.items.0.get(id).map(|i| i.item_template_id) else {
            continue;
        };
        if salvage::recipe_for_item(&template).is_none() {
            out.kept.push(*id);
            continue;
        }
        let Some(item) = inv.backpack.items.0.remove(id) else {
            continue;
        };
        tracker.modified_backpack.items.insert(*id);
        let one = salvage::SalvagedItem {
            recipe_id: Uuid::nil(),
            item_template_id: item.item_template_id,
            tempering_level: item.tempering_level,
        };
        let id = *id;
        let reward = salvage::salvage_reward(&[one], captured, &mut |lo, hi| pick(id, lo, hi));
        for (t, n) in reward.stackable_items {
            *out.materials.entry(t).or_insert(0) += n;
        }
        out.items += 1;
    }
    for (t, n) in &out.materials {
        inv.backpack.stackable_items.add(*t, *n);
        tracker.modified_backpack.stackable_items.insert(*t);
    }
    out
}

// ---------------------------------------------------------------------------
// Undo
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", tag = "reason")]
pub enum UndoRefusal {
    NothingToUndo,
    /// Not the most recent action (only that one can be undone).
    NotTheLatest,
    AlreadyUndone,
    TooOld {
        until_ms: i64,
    },
    /// The gold the action paid has been spent since.
    GoldSpent {
        need: u64,
        have: u64,
    },
    /// Materials/goods the action paid have been used since.
    StackSpent {
        template_id: Uuid,
        need: u64,
        have: u64,
    },
    /// An item it paid in is gone (sold, salvaged…).
    ItemGone {
        id: Uuid,
    },
    /// An item it took is back already (bought back in the game).
    AlreadyBack {
        id: Uuid,
    },
}

/// Undo `action` onto the character, all or nothing. `shops` are the
/// character's own merchant windows (`server_state.shops`), `visited` its
/// ledgers in other towns (`server_state.visitedShops`).
pub fn undo(
    action: &mut AgentAction,
    inv: &mut CompleteInventory,
    wallet: &mut CompleteWallet,
    shops: &mut HashMap<Uuid, MerchantWindow>,
    visited: &mut HashMap<String, MerchantWindow>,
    tracker: &mut InventoryChangeTracker,
    now_ms: i64,
) -> Result<(), UndoRefusal> {
    if action.undone_at_ms.is_some() {
        return Err(UndoRefusal::AlreadyUndone);
    }
    if now_ms > action.undoable_until() {
        return Err(UndoRefusal::TooOld {
            until_ms: action.undoable_until(),
        });
    }
    // Check everything first.
    let have = wallet.balance(GOLD);
    if have < action.gold_received {
        return Err(UndoRefusal::GoldSpent {
            need: action.gold_received,
            have,
        });
    }
    for (t, n) in &action.stackables_received {
        let have = inv.backpack.stackable_items.count(*t);
        if have < *n {
            return Err(UndoRefusal::StackSpent {
                template_id: *t,
                need: *n,
                have,
            });
        }
    }
    for id in &action.items_received {
        if !inv.backpack.items.0.contains_key(id) {
            return Err(UndoRefusal::ItemGone { id: *id });
        }
    }
    for r in &action.items {
        if inv.backpack.items.0.contains_key(&r.id) || is_equipped(inv, r.id) {
            return Err(UndoRefusal::AlreadyBack { id: r.id });
        }
    }

    // Apply.
    if action.gold_received > 0 {
        wallet
            .debit(GOLD, action.gold_received)
            .map_err(|_| UndoRefusal::GoldSpent {
                need: action.gold_received,
                have,
            })?;
    }
    if action.gold_spent > 0 {
        wallet.credit(GOLD, action.gold_spent);
    }
    for (t, n) in &action.stackables_received {
        // Checked above.
        let _ = inv.backpack.stackable_items.remove(*t, *n);
        tracker.modified_backpack.stackable_items.insert(*t);
    }
    for id in &action.items_received {
        inv.backpack.items.0.remove(id);
        tracker.modified_backpack.items.insert(*id);
    }
    for r in &action.items {
        inv.backpack.items.0.insert(r.id, r.item.clone());
        tracker.modified_backpack.items.insert(r.id);
    }
    for (t, n) in &action.stackables {
        inv.backpack.stackable_items.add(*t, *n);
        tracker.modified_backpack.stackable_items.insert(*t);
    }
    // The merchants: the game's own buyback slots for these sales close (they
    // outlive a restock, so look in every window), and a merchant still on the
    // same catalog gets its gold back, exactly as a buyback would.
    for m in &action.merchants {
        for w in shops.values_mut() {
            w.buybacks.retain(|b| !m.buyback_ids.contains(&b.id));
        }
        if let Some(key) = &m.visited_key {
            // A purchase: the units go back on the same catalog's shelf.
            if let Some(w) = visited.get_mut(key) {
                if w.catalog_id == m.catalog_id {
                    for (b, n) in &m.bought {
                        if let Some(sold) = w.sales.get_mut(b) {
                            *sold = sold.saturating_sub(*n);
                        }
                    }
                    w.revenue_gold -= m.paid_in as i64;
                }
            }
        } else if let Some(w) = shops.get_mut(&m.shop_id) {
            if w.catalog_id == m.catalog_id {
                w.revenue_gold += m.paid_out as i64;
            }
        }
    }
    action.undone_at_ms = Some(now_ms);
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::user_data::{Backpack, ItemPropertiesAll, Loadout, SingleEquippedItem, Treasury};
    use serde_json::json;

    const TPL: Uuid = Uuid::from_u128(0x11);
    const POTION: Uuid = Uuid::from_u128(0x22);
    const SHOP_A: Uuid = Uuid::from_u128(0xA);
    const SHOP_B: Uuid = Uuid::from_u128(0xB);

    fn prices() -> SellPrices {
        SellPrices::from_json(
            &json!({
                TPL.to_string(): {"sellValue": 100},
                POTION.to_string(): {"sellValue": 10},
            }),
            &json!({}),
        )
    }

    fn item() -> Item {
        Item {
            item_template_id: TPL,
            grade: None,
            tempering_level: 0,
            durability: 50.0,
            properties: ItemPropertiesAll::default(),
            arcane_tier: None,
        }
    }

    fn inv(n: u128, potions: u64) -> CompleteInventory {
        let mut i = CompleteInventory {
            backpack: Backpack::default(),
            loadout: Loadout::default(),
            treasury: Treasury::default(),
            overflow_treasury: Treasury::default(),
            backpack_version: 1,
            treasury_version: 0,
        };
        for k in 0..n {
            i.backpack
                .items
                .0
                .insert(Uuid::from_u128(0x100 + k), item());
        }
        if potions > 0 {
            i.backpack.stackable_items.add(POTION, potions);
        }
        i
    }

    fn window(gold: u64) -> MerchantWindow {
        MerchantWindow {
            catalog_id: Uuid::from_u128(0xC0 + gold as u128),
            start_ms: 0,
            expiration_ms: i64::MAX,
            wallet_gold: gold,
            ..Default::default()
        }
    }

    fn exp(k: u128) -> ItemExpectation {
        ItemExpectation {
            id: Uuid::from_u128(0x100 + k),
            template_id: TPL,
            tempering_level: 0,
        }
    }

    fn action() -> AgentAction {
        AgentAction {
            id: Uuid::from_u128(1),
            request_id: Uuid::from_u128(2),
            kind: AgentActionKind::Sell,
            at_ms: 1_000,
            items: vec![],
            stackables: BTreeMap::new(),
            gold_received: 0,
            gold_spent: 0,
            stackables_received: BTreeMap::new(),
            items_received: vec![],
            merchants: vec![],
            undone_at_ms: None,
        }
    }

    fn equip(i: &mut CompleteInventory, k: u128) {
        let id = Uuid::from_u128(0x100 + k);
        let it = i.backpack.items.0.remove(&id).unwrap();
        let slot = Uuid::from_u128(0x5107);
        i.loadout
            .equipped_items
            .0
            .insert(slot, SingleEquippedItem { id, slot, item: it });
    }

    #[test]
    fn never_sells_an_equipped_item() {
        let mut i = inv(2, 0);
        equip(&mut i, 0);
        assert_eq!(
            check_request(&i, &[exp(0)], &[]),
            Err(Mismatch::Equipped { id: exp(0).id })
        );
        assert!(check_request(&i, &[exp(1)], &[]).is_ok());
    }

    #[test]
    fn refuses_a_request_that_no_longer_matches() {
        let mut i = inv(1, 5);
        let mut changed = exp(0);
        changed.tempering_level = 3;
        assert_eq!(
            check_request(&i, &[changed], &[]),
            Err(Mismatch::Changed { id: exp(0).id })
        );
        assert_eq!(
            check_request(&i, &[exp(7)], &[]),
            Err(Mismatch::NotHeld { id: exp(7).id })
        );
        let seen = StackExpectation {
            template_id: POTION,
            count: 2,
            held: 4,
        };
        assert_eq!(
            check_request(&i, &[], &[seen]),
            Err(Mismatch::StackChanged {
                template_id: POTION,
                expected: 4,
                held: 5
            })
        );
        let too_many = StackExpectation {
            template_id: POTION,
            count: 6,
            held: 5,
        };
        assert_eq!(
            check_request(&i, &[], &[too_many]),
            Err(Mismatch::BadCount {
                template_id: POTION
            })
        );
        assert_eq!(check_request(&i, &[], &[]), Err(Mismatch::Empty));
        assert_eq!(
            check_request(&i, &[exp(0), exp(0)], &[]),
            Err(Mismatch::Duplicate { id: exp(0).id })
        );
        i.loadout.equipped_consumables.push(POTION);
        let ok_count = StackExpectation {
            template_id: POTION,
            count: 1,
            held: 5,
        };
        assert_eq!(
            check_request(&i, &[], &[ok_count]),
            Err(Mismatch::EquippedConsumable {
                template_id: POTION
            })
        );
    }

    #[test]
    fn selling_now_pays_exactly_what_the_game_pays_and_never_overdraws_a_merchant() {
        let p = prices();
        let mut i = inv(3, 4);
        let mut wallet = CompleteWallet::default();
        let mut shops = HashMap::from([(SHOP_A, window(150)), (SHOP_B, window(60))]);
        let budgets: Vec<(Uuid, u64)> = shops
            .iter()
            .map(|(k, w)| (*k, w.remaining_budget()))
            .collect();
        let lines = vec![
            SellLine::Item { id: exp(0).id },
            SellLine::Item { id: exp(1).id },
            SellLine::Item { id: exp(2).id },
            SellLine::Stack {
                template_id: POTION,
                count: 4,
            },
        ];
        let plan = plan_sell_now(&p, &i, &budgets, &lines);
        assert_eq!(plan.len(), 4);
        let planned: u64 = plan.iter().map(|x| x.paid).sum();
        // 210 gold across both merchants; asking 340. Never more than they hold.
        assert_eq!(planned, 210);

        let mut tracker = InventoryChangeTracker::default();
        let mut a = action();
        let paid = execute_sales(
            &p,
            &mut shops,
            &plan,
            &mut i,
            &mut wallet,
            &mut tracker,
            &mut a,
            5,
        );
        assert_eq!(paid, planned, "the game's own sell paid what was planned");
        assert_eq!(wallet.balance(GOLD), 210);
        for w in shops.values() {
            assert_eq!(w.remaining_budget(), 0);
            assert!(
                w.wallet_gold as i64 + w.revenue_gold >= 0,
                "never below zero"
            );
        }
        assert!(i.backpack.items.0.is_empty());
        assert_eq!(i.backpack.stackable_items.count(POTION), 0);
        assert_eq!(a.items.len(), 3);
        assert_eq!(a.stackables.get(&POTION), Some(&4));
        assert_eq!(a.gold_received, 210);
    }

    #[test]
    fn a_dear_item_goes_to_a_merchant_that_can_pay_it_in_full() {
        let p = prices();
        let i = inv(1, 0);
        // 100 asking: the 120 merchant pays in full, the 500 one is kept free.
        let plan = plan_sell_now(
            &p,
            &i,
            &[(SHOP_A, 500), (SHOP_B, 120)],
            &[SellLine::Item { id: exp(0).id }],
        );
        assert_eq!(plan[0].shop_id, SHOP_B);
        assert_eq!(plan[0].paid, 100);
    }

    #[test]
    fn undo_restores_a_sale_and_closes_its_buybacks() {
        let p = prices();
        let mut i = inv(2, 3);
        let before_items = i.backpack.items.0.clone();
        let mut wallet = CompleteWallet::default();
        wallet.credit(GOLD, 7);
        let mut shops = HashMap::from([(SHOP_A, window(1_000))]);
        let lines = vec![
            SellLine::Item { id: exp(0).id },
            SellLine::Item { id: exp(1).id },
            SellLine::Stack {
                template_id: POTION,
                count: 3,
            },
        ];
        let plan = plan_sell_now(&p, &i, &[(SHOP_A, 1_000)], &lines);
        let mut tracker = InventoryChangeTracker::default();
        let mut a = action();
        execute_sales(
            &p,
            &mut shops,
            &plan,
            &mut i,
            &mut wallet,
            &mut tracker,
            &mut a,
            5,
        );
        assert_eq!(wallet.balance(GOLD), 237);
        assert_eq!(shops[&SHOP_A].buybacks.len(), 3);

        undo(
            &mut a,
            &mut i,
            &mut wallet,
            &mut shops,
            &mut HashMap::new(),
            &mut tracker,
            10,
        )
        .unwrap();
        assert_eq!(wallet.balance(GOLD), 7);
        assert_eq!(i.backpack.items.0, before_items);
        assert_eq!(i.backpack.stackable_items.count(POTION), 3);
        assert!(shops[&SHOP_A].buybacks.is_empty(), "no second way back");
        assert_eq!(shops[&SHOP_A].remaining_budget(), 1_000);
        assert_eq!(
            undo(
                &mut a,
                &mut i,
                &mut wallet,
                &mut shops,
                &mut HashMap::new(),
                &mut tracker,
                11
            ),
            Err(UndoRefusal::AlreadyUndone)
        );
    }

    #[test]
    fn undo_is_refused_rather_than_guessed() {
        let p = prices();
        let mut i = inv(1, 0);
        let mut wallet = CompleteWallet::default();
        let mut shops = HashMap::from([(SHOP_A, window(1_000))]);
        let plan = plan_sell_now(
            &p,
            &i,
            &[(SHOP_A, 1_000)],
            &[SellLine::Item { id: exp(0).id }],
        );
        let mut tracker = InventoryChangeTracker::default();
        let mut a = action();
        execute_sales(
            &p,
            &mut shops,
            &plan,
            &mut i,
            &mut wallet,
            &mut tracker,
            &mut a,
            5,
        );

        // Gold spent since: refused, nothing moved.
        wallet.debit(GOLD, 50).unwrap();
        let r = undo(
            &mut a,
            &mut i,
            &mut wallet,
            &mut shops,
            &mut HashMap::new(),
            &mut tracker,
            10,
        );
        assert_eq!(
            r,
            Err(UndoRefusal::GoldSpent {
                need: 100,
                have: 50
            })
        );
        assert!(i.backpack.items.0.is_empty());
        assert_eq!(wallet.balance(GOLD), 50);

        // Bought back in the game already: refused.
        wallet.credit(GOLD, 50);
        i.backpack.items.0.insert(exp(0).id, item());
        let r = undo(
            &mut a,
            &mut i,
            &mut wallet,
            &mut shops,
            &mut HashMap::new(),
            &mut tracker,
            10,
        );
        assert_eq!(r, Err(UndoRefusal::AlreadyBack { id: exp(0).id }));

        // Too old.
        i.backpack.items.0.clear();
        let r = undo(
            &mut a,
            &mut i,
            &mut wallet,
            &mut shops,
            &mut HashMap::new(),
            &mut tracker,
            1_000 + UNDO_WINDOW_MS + 1,
        );
        assert!(matches!(r, Err(UndoRefusal::TooOld { .. })));
    }

    /// Board 45: a chest's gear is dismantled into the game's salvage yield
    /// (materials, never gold), an artifact without a recipe is kept, and an
    /// id the chest did not leave in the backpack is skipped.
    #[test]
    fn dismantling_chest_gear_gives_the_salvage_materials_and_keeps_the_unsalvageable() {
        // A real APK template with a recipe (Captain Kordan's Saber).
        let saber = uuid::uuid!("ebea463a-8084-400c-b583-6fab3fab0258");
        let chillrend = crate::features::store_bundles::ARTIFACT_TEMPLATES[0];
        assert!(salvage::recipe_for_item(&saber).is_some());
        assert!(salvage::recipe_for_item(&chillrend).is_none());
        let mut i = inv(0, 0);
        let (a, b, art) = (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3));
        for (id, t) in [(a, saber), (b, saber), (art, chillrend)] {
            let mut it = item();
            it.item_template_id = t;
            i.backpack.items.0.insert(id, it);
        }
        let mut tracker = InventoryChangeTracker::default();
        let mut pick = |_: Uuid, lo: u64, _hi: u64| lo;
        let d = dismantle_received(
            &mut i,
            &[a, b, art, Uuid::from_u128(99)],
            &HashMap::new(),
            &mut pick,
            &mut tracker,
        );
        assert_eq!(d.items, 2);
        assert_eq!(d.kept, vec![art]);
        // The expected yield: the recipe's level-0 row at its minimum, twice.
        let mut want: BTreeMap<Uuid, u64> = BTreeMap::new();
        for o in &salvage::recipe_for_item(&saber).unwrap().levels[0] {
            *want.entry(o.item_template_id).or_insert(0) += 2 * o.min;
        }
        want.retain(|_, n| *n > 0);
        assert_eq!(d.materials, want);
        assert!(!d.materials.contains_key(&GOLD), "never gold");
        assert_eq!(i.backpack.items.0.len(), 1);
        assert!(i.backpack.items.0.contains_key(&art));
        for (t, n) in &want {
            assert_eq!(i.backpack.stackable_items.count(*t), *n);
        }
    }

    /// The ticks persist in `server_state`, default off, and an untouched
    /// state still serialises to nothing.
    #[test]
    fn chest_settings_default_off_and_round_trip() {
        let mut st = SupporterAgentsState::default();
        assert!(st.is_empty());
        assert_eq!(serde_json::to_value(&st).unwrap(), json!({}));
        st.chest_settings.dismantle_own_chests = true;
        assert!(!st.is_empty());
        let v = serde_json::to_value(&st).unwrap();
        assert_eq!(
            v,
            json!({"chestSettings": {"dismantleShopChests": false, "dismantleOwnChests": true}})
        );
        let back: SupporterAgentsState = serde_json::from_value(v).unwrap();
        assert_eq!(back, st);
        // An older row without the key reads as both off.
        let old: SupporterAgentsState = serde_json::from_value(json!({"history": []})).unwrap();
        assert!(old.chest_settings.is_default());
    }

    #[test]
    fn a_salvage_is_undoable_only_for_the_games_buyback_window() {
        let mut i = inv(0, 0);
        let mut wallet = CompleteWallet::default();
        let mut shops = HashMap::new();
        let mut tracker = InventoryChangeTracker::default();
        let mut a = action();
        a.kind = AgentActionKind::Salvage;
        assert_eq!(SALVAGE_UNDO_WINDOW_MS, 5 * 60 * 1000);
        assert_eq!(a.undoable_until(), 1_000 + SALVAGE_UNDO_WINDOW_MS);
        let late = undo(&mut a, &mut i, &mut wallet, &mut shops, &mut HashMap::new(), &mut tracker, 1_000 + SALVAGE_UNDO_WINDOW_MS + 1);
        assert_eq!(late, Err(UndoRefusal::TooOld { until_ms: 1_000 + SALVAGE_UNDO_WINDOW_MS }));
        assert!(undo(&mut a, &mut i, &mut wallet, &mut shops, &mut HashMap::new(), &mut tracker, 1_000 + SALVAGE_UNDO_WINDOW_MS).is_ok());
        // A sale keeps the hour.
        let sale = action();
        assert_eq!(sale.undoable_until(), 1_000 + UNDO_WINDOW_MS);
    }

    #[test]
    fn the_queue_only_sells_at_full_price() {
        let p = prices();
        let i = inv(2, 25);
        let mut q = vec![
            QueuedSale {
                line_id: Uuid::from_u128(1),
                queued_at_ms: 0,
                item: Some(exp(0)),
                stack: None,
                sold_units: 0,
                gold_received: 0,
                stopped: None,
            },
            QueuedSale {
                line_id: Uuid::from_u128(2),
                queued_at_ms: 0,
                item: None,
                stack: Some(StackLine {
                    template_id: POTION,
                    count: 25,
                }),
                sold_units: 0,
                gold_received: 0,
                stopped: None,
            },
        ];
        // 95 gold: not enough for the 100-gold item; 9 potions at 10 each.
        let step = plan_queue_step(&p, &i, &[(SHOP_A, 95)], &mut q);
        assert_eq!(step.len(), 1);
        assert_eq!(
            step[0].1.line,
            SellLine::Stack {
                template_id: POTION,
                count: 9
            }
        );
        assert_eq!(step[0].1.paid, 90);
        book_queue_step(&mut q, &step);
        assert_eq!(q[1].stack.unwrap().count, 16);
        assert!(q[0].is_open());

        // A restock with 1,000: the item at its full 100, the rest of the potions.
        let step = plan_queue_step(&p, &i, &[(SHOP_A, 1_000)], &mut q);
        let item_sale = step.iter().find(|(k, _)| *k == 0).unwrap();
        assert_eq!(item_sale.1.paid, 100);
        assert!(
            step.iter().all(|(_, s)| s.paid == s.asking),
            "never below full price"
        );
    }

    #[test]
    fn a_queued_item_the_player_equipped_or_sold_stops_for_good() {
        let p = prices();
        let mut i = inv(2, 0);
        equip(&mut i, 0);
        i.backpack.items.0.remove(&exp(1).id);
        let line = |k| QueuedSale {
            line_id: Uuid::from_u128(k),
            queued_at_ms: 0,
            item: Some(exp(k)),
            stack: None,
            sold_units: 0,
            gold_received: 0,
            stopped: None,
        };
        let mut q = vec![line(0), line(1)];
        let step = plan_queue_step(&p, &i, &[(SHOP_A, 10_000)], &mut q);
        assert!(step.is_empty());
        assert_eq!(q[0].stopped.as_deref(), Some("equipped in the game"));
        assert_eq!(q[1].stopped.as_deref(), Some("no longer in the backpack"));
        assert!(!q[0].is_open() && !q[1].is_open());
    }

    #[test]
    fn state_round_trips_and_an_empty_row_loads() {
        let empty: SupporterAgentsState = serde_json::from_str("{}").unwrap();
        assert!(empty.is_empty());
        let mut s = SupporterAgentsState::default();
        let mut a = action();
        a.items.push(RemovedItem {
            id: exp(0).id,
            item: item(),
        });
        s.record(a.clone());
        let back: SupporterAgentsState =
            serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back, s);
        assert_eq!(back.replay(a.request_id).map(|h| h.id), Some(a.id));
    }
}
