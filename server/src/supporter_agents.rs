//! Supporter "AI agents" — `/dev/v1/supporter-agents/*`, called by the web app's
//! Supporter → AI Agents page (community supporters only; the web gates that).
//!
//! # What they are
//!
//! Time savers. Each one does exactly what the player could do by hand in the
//! game, through the very function the game's own route runs, at the same prices,
//! stock, merchant gold, restock timing and salvage yields:
//!
//! | agent | the game's own path it reuses |
//! |---|---|
//! | sell now | `merchant::apply_sell` (`POST /shops/{id}/sell`), own town's merchants |
//! | sell slowly at full price | the same, only when a merchant can pay the whole price; expired merchant windows roll on the agent's visit exactly as on the player's (`shop::window_for`) |
//! | salvage | `salvage::salvage_reward` (`POST /salvages`) |
//! | guild-town shopping | `shop::visited_catalog` / `visited_window_mut` / `buy_bundles` (`POST …/social/…/shops/{s}/purchase`) |
//! | store | `global_shop::purchase_terms` + `apply_purchase` (`POST …/globalshops/current/purchase`), see [`store`] |
//! | chests | `chests::roll_treasury_chest` + `settle_opened_chest` (`POST /chests/{id}/collect`), the store chests through the purchase core, dismantling through `salvage::salvage_reward`; see [`chests`] |
//!
//! Pure rules live in [`blades_lib::features::supporter_agents`]; this file loads
//! the row, checks, calls them and writes back, inside one locked transaction.
//!
//! # Private per player
//!
//! `X-Import-Token` gated like every dev route: only the web server can call it.
//! Every request names the arena `userId` the web derived from the signed-in
//! session, and every query filters the character by BOTH that user and the
//! character id, so a request can only ever see or touch that player's own live
//! character. Guild shopping additionally checks the town's owner is in the
//! player's guild.
//!
//! # Parked alts
//!
//! A request may name `altUuid`, one of the account's own alts that is NOT the
//! one being played. The agent then works on that alt's newest kept version
//! (`character_versions`, the row a switch to it restores) instead of the live
//! row: [`load_for`] / [`write_for`]. The live row is locked first, as a switch
//! locks it, so an agent on a parked alt and a switch to it queue rather than
//! interleave, and a switch always restores the version with the agent's work
//! in it. Keys of `server_state` the typed [`ServerState`] does not model (the
//! quests, events, rows and guild removals a switch restores) are kept. An alt
//! locked to a developer's device is live on its child account, so it is
//! refused. Its guild is its own seat's (`guild_alt_seats`). The slow-sell queue
//! is worked off only for live characters, so queueing is refused for a parked
//! alt. The game-open rule stays per account: the game reports activity per
//! account, and a running game may switch alts at login.
//!
//! [`ServerState`]: blades_lib::server_state::ServerState
//!
//! # The game must be closed
//!
//! The server is authoritative per action — the client never uploads its whole
//! inventory — so a server-side change cannot be overwritten by the game. But a
//! running game keeps the inventory it loaded in memory and would show sold items
//! until it reloads, and nothing tells an open client to refetch. So every write
//! is refused while [`game_open`] sees the account active (a request in the last
//! [`GAME_OPEN_GRACE_SECS`], or the matchmaking socket the client holds while it
//! runs). The slow-sell queue waits the same way. Each write also bumps
//! `backpackVersion`, the game's own "the backpack changed" counter.

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use actix_web::{HttpRequest, HttpResponse, get, http::StatusCode, post, web};
use blades_lib::economy::GOLD;
use blades_lib::features::merchant::MerchantWindow;
use blades_lib::features::salvage;
use blades_lib::features::supporter_agents::{
    self as agents, AgentAction, AgentActionKind, ItemExpectation, MerchantEffect, Mismatch,
    QueuedSale, SellLine, StackExpectation, StackLine, UndoRefusal,
};
use blades_lib::user_data::{InventoryChangeTracker, Item};
use diesel::{OptionalExtension, QueryableByName};
use diesel_async::{
    AsyncConnection, AsyncPgConnection, RunQueryDsl, scoped_futures::ScopedFutureExt,
};
use rand::RngExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    BladeApiError, ServerGlobal, admin::check_import_token, json_db::JsonDbWrapper,
    models::CharacterDbEntryShop, shop,
};

/// How recently the account must have been active for its game to count as open.
/// The client talks to the server constantly while it runs (and reconnects its
/// matchmaking socket about once a minute), so ten quiet minutes means closed.
pub const GAME_OPEN_GRACE_SECS: u64 = 10 * 60;

/// How often the slow-sell queue is worked off.
pub const QUEUE_PASS_SECS: u64 = 10 * 60;

const FORGE: Uuid = uuid::uuid!("26fdb92f-a4df-4928-a97b-dee8699af605");
const ENCHANTER: Uuid = uuid::uuid!("82108d94-ebf7-434f-8623-ca66d7504f27");
const WORKSHOP: Uuid = uuid::uuid!("b6c023e6-3b81-497f-9c2c-f532ecff3bb2");
const ALCHEMIST: Uuid = uuid::uuid!("e1dd10fc-8b14-4288-9b23-99b0d58388de");

fn building_name(type_id: Uuid) -> &'static str {
    match type_id {
        FORGE => "Blacksmith",
        ENCHANTER => "Enchanter",
        WORKSHOP => "Carpenter",
        ALCHEMIST => "Alchemist",
        _ => "Merchant",
    }
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Errors: a refusal is an answer, not a failure
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum AgentError {
    Api(BladeApiError),
    Db(diesel::result::Error),
    /// The game is open: nothing was changed.
    GameOpen(String),
    /// The request no longer matches the character, or undo is not possible.
    Refused(Value),
    NotFound(&'static str),
    BadRequest(&'static str),
}

impl From<diesel::result::Error> for AgentError {
    fn from(e: diesel::result::Error) -> Self {
        AgentError::Db(e)
    }
}
impl From<BladeApiError> for AgentError {
    fn from(e: BladeApiError) -> Self {
        AgentError::Api(e)
    }
}
impl From<Mismatch> for AgentError {
    fn from(m: Mismatch) -> Self {
        AgentError::Refused(serde_json::to_value(m).unwrap_or(Value::Null))
    }
}
impl From<UndoRefusal> for AgentError {
    fn from(m: UndoRefusal) -> Self {
        AgentError::Refused(serde_json::to_value(m).unwrap_or(Value::Null))
    }
}

impl AgentError {
    pub(crate) fn response(self) -> HttpResponse {
        match self {
            AgentError::Api(e) => actix_web::ResponseError::error_response(&e),
            AgentError::Db(diesel::result::Error::NotFound) => {
                HttpResponse::NotFound().json(json!({"error": "not-found"}))
            }
            AgentError::NotFound(what) => {
                HttpResponse::NotFound().json(json!({"error": "not-found", "what": what}))
            }
            AgentError::Db(e) => {
                log::warn!("[supporter-agents] database error: {e}");
                HttpResponse::InternalServerError().json(json!({"error": "database"}))
            }
            AgentError::GameOpen(why) => HttpResponse::build(StatusCode::LOCKED)
                .json(json!({"error": "game-open", "detail": why})),
            AgentError::Refused(v) => {
                HttpResponse::Conflict().json(json!({"error": "refused", "refusal": v}))
            }
            AgentError::BadRequest(why) => {
                HttpResponse::BadRequest().json(json!({"error": "bad-request", "detail": why}))
            }
        }
    }
}

/// Refuse a request naming gear the player hid, or ticked to hide
/// (td-board19). A moved item already fails `check_request`; this catches the
/// one still waiting for the next inventory fetch.
fn refuse_hidden(
    entry: &CharacterDbEntryShop,
    items: &[ItemExpectation],
) -> Result<(), AgentError> {
    let hidden = &entry.server_state.0.hidden_items;
    let named: Vec<Uuid> = items
        .iter()
        .map(|i| i.id)
        .filter(|id| hidden.is_hidden_or_pending(id))
        .collect();
    if named.is_empty() {
        Ok(())
    } else {
        Err(AgentError::Refused(
            json!({"reason": "hidden", "items": named}),
        ))
    }
}

pub(crate) fn respond<T: Serialize>(r: Result<T, AgentError>) -> HttpResponse {
    match r {
        Ok(v) => HttpResponse::Ok().json(v),
        Err(e) => e.response(),
    }
}

// ---------------------------------------------------------------------------
// Is the game open?
// ---------------------------------------------------------------------------

/// `Some(reason)` while the account's game may be running.
pub async fn game_open(store: &crate::session::SessionStore, user_id: Uuid) -> Option<String> {
    let a = store.user_activity(user_id).await;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if a.rms_live {
        return Some("the game is connected to the server right now".into());
    }
    if let Some(ago) = a.rms_lost_secs_ago {
        if ago < GAME_OPEN_GRACE_SECS {
            return Some(format!("the game was connected {} min ago", ago / 60));
        }
    }
    if let Some(last) = a.last_request_unix {
        let ago = now.saturating_sub(last);
        if ago < GAME_OPEN_GRACE_SECS {
            return Some(format!(
                "the game talked to the server {} min ago",
                ago / 60
            ));
        }
    }
    None
}

async fn require_closed(globals: &ServerGlobal, user_id: Uuid) -> Result<(), AgentError> {
    match game_open(&globals.session_store, user_id).await {
        Some(why) => Err(AgentError::GameOpen(why)),
        None => Ok(()),
    }
}

// ---------------------------------------------------------------------------
// The character's own merchants
// ---------------------------------------------------------------------------

/// A merchant building in a town.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Vendor {
    pub shop_id: Uuid,
    pub type_id: Uuid,
    pub level: u64,
    /// `NORMAL`, `UPGRADING`, `BUILDING`.
    pub state: String,
}

/// Every merchant building in a stored town (`districts[].segments{}.buildings{}`),
/// in a stable order. Only a `NORMAL` one trades: one under construction or
/// being upgraded is left alone.
pub(crate) fn vendor_buildings(town: &Value) -> Vec<Vendor> {
    fn walk(node: &Value, out: &mut Vec<Vendor>) {
        match node {
            Value::Object(map) => {
                let type_id = map
                    .get("typeId")
                    .and_then(Value::as_str)
                    .and_then(|s| Uuid::parse_str(s).ok());
                let id = map
                    .get("id")
                    .and_then(Value::as_str)
                    .and_then(|s| Uuid::parse_str(s).ok());
                if let (Some(type_id), Some(shop_id)) = (type_id, id) {
                    if shop::is_vendor_building(type_id) {
                        out.push(Vendor {
                            shop_id,
                            type_id,
                            level: map.get("level").and_then(Value::as_u64).unwrap_or(0),
                            state: map
                                .get("state")
                                .and_then(Value::as_str)
                                .unwrap_or("NORMAL")
                                .to_string(),
                        });
                        return;
                    }
                }
                for v in map.values() {
                    walk(v, out);
                }
            }
            Value::Array(a) => a.iter().for_each(|v| walk(v, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(town, &mut out);
    out.sort_by_key(|v| v.shop_id);
    out.dedup_by_key(|v| v.shop_id);
    out
}

#[derive(Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct MerchantView {
    pub shop_id: Uuid,
    pub building_type_id: Uuid,
    pub building: &'static str,
    pub level: u64,
    /// Gold it can still pay the player this window.
    pub gold: u64,
    pub wallet_gold: u64,
    /// False when the window has run out: the shown gold is what a visit would
    /// roll now (a visit restocks it, in the game and for the agent alike).
    pub live: bool,
    pub restocks_at_ms: i64,
}

/// The character's trading merchants with their current windows. With
/// `persist`, an expired window is rolled onto the row exactly as the player
/// opening that shop would (the agent "walks in"); without, it is only
/// computed, for display.
fn own_merchants(
    globals: &ServerGlobal,
    entry: &mut CharacterDbEntryShop,
    now: i64,
    persist: bool,
) -> Vec<MerchantView> {
    let vendors = entry
        .town
        .as_ref()
        .map(|t| vendor_buildings(&t.0))
        .unwrap_or_default();
    let mut out = Vec::new();
    for v in vendors.into_iter().filter(|v| v.state == "NORMAL") {
        let existing = entry.server_state.0.shops.get(&v.shop_id);
        let live = existing.is_some_and(|w| w.is_live(now));
        let window = shop::window_for(
            globals,
            v.shop_id,
            Some((v.type_id, v.level)),
            existing,
            now,
            false,
        );
        out.push(MerchantView {
            shop_id: v.shop_id,
            building_type_id: v.type_id,
            building: building_name(v.type_id),
            level: v.level,
            gold: window.remaining_budget(),
            wallet_gold: window.wallet_gold,
            live,
            restocks_at_ms: window.expiration_ms,
        });
        if persist {
            entry.server_state.0.shops.insert(v.shop_id, window);
        }
    }
    if persist {
        shop::prune_stale_shops(&mut entry.server_state.0.shops, now);
    }
    out
}

fn budgets(merchants: &[MerchantView]) -> Vec<(Uuid, u64)> {
    merchants.iter().map(|m| (m.shop_id, m.gold)).collect()
}

// ---------------------------------------------------------------------------
// Reading the character
// ---------------------------------------------------------------------------

async fn load_row(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
    character_id: Option<Uuid>,
    lock: bool,
) -> Result<CharacterDbEntryShop, AgentError> {
    use crate::schema::characters;
    use diesel::{ExpressionMethods, QueryDsl, SelectableHelper};
    // A user has one live row; naming the character as well is the check that
    // the page is acting on the row it showed.
    let base = characters::table
        .filter(characters::user_id.eq(user_id))
        .select(CharacterDbEntryShop::as_select());
    let rows: Vec<CharacterDbEntryShop> = match (character_id, lock) {
        (Some(cid), true) => {
            base.filter(characters::id.eq(cid))
                .for_no_key_update()
                .load(conn)
                .await?
        }
        (Some(cid), false) => base.filter(characters::id.eq(cid)).load(conn).await?,
        (None, true) => base.for_no_key_update().load(conn).await?,
        (None, false) => base.load(conn).await?,
    };
    rows.into_iter()
        .next()
        .ok_or(AgentError::NotFound("character"))
}

// ---------------------------------------------------------------------------
// Which character: the live row, or a parked alt's newest kept version
// ---------------------------------------------------------------------------

/// Where the character an agent works on is kept.
pub(crate) enum Home {
    /// The account's live `characters` row.
    Live,
    /// A parked alt: its newest `character_versions` row. The raw JSON columns
    /// are kept so what the typed structs do not model survives the write.
    Parked {
        alt: Uuid,
        version_id: Uuid,
        raw: RawColumns,
    },
}

impl Home {
    /// The parked alt, if this is one.
    pub(crate) fn parked_alt(&self) -> Option<Uuid> {
        match self {
            Home::Live => None,
            Home::Parked { alt, .. } => Some(*alt),
        }
    }
}

pub(crate) struct RawColumns {
    character: Value,
    wallet: Value,
    inventory: Value,
    server_state: Value,
}

#[derive(QueryableByName)]
struct VersionRow {
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    id: Uuid,
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    character_id: Uuid,
    #[diesel(sql_type = diesel::sql_types::Jsonb)]
    character: Value,
    #[diesel(sql_type = diesel::sql_types::Jsonb)]
    wallet: Value,
    #[diesel(sql_type = diesel::sql_types::Jsonb)]
    inventory: Value,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Jsonb>)]
    town: Option<Value>,
    #[diesel(sql_type = diesel::sql_types::Jsonb)]
    server_state: Value,
}

/// The newest kept version of an alt: what a switch to it would restore
/// (`admin::apply_switch_alt` orders the same way).
const NEWEST_VERSION_SQL: &str = r#"
SELECT id, character_id, "character", wallet, inventory, town, server_state
  FROM character_versions
 WHERE user_id = $1 AND source_alt_uuid = $2
 ORDER BY saved_at DESC, id DESC
 LIMIT 1
"#;

#[derive(QueryableByName)]
struct LiveAlt {
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
    source_alt_uuid: Option<Uuid>,
}

fn unreadable(_: serde_json::Error) -> AgentError {
    AgentError::Refused(json!({"reason": "altUnreadable"}))
}

/// Load the character a request names: the live row, or, with `alt`, that
/// parked alt's newest kept version. `character_id` (when given) must be the
/// account's live row either way — an alt's versions hang off it — so a
/// request can still only reach the caller's own characters.
pub(crate) async fn load_for(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
    character_id: Option<Uuid>,
    alt: Option<Uuid>,
    lock: bool,
) -> Result<(CharacterDbEntryShop, Home), AgentError> {
    // The live row first, locked as a switch locks it.
    let live = load_row(conn, user_id, character_id, lock).await?;
    let Some(alt) = alt else {
        return Ok((live, Home::Live));
    };
    let playing: Option<Uuid> =
        diesel::sql_query("SELECT source_alt_uuid FROM characters WHERE id = $1")
            .bind::<diesel::sql_types::Uuid, _>(live.id)
            .get_result::<LiveAlt>(conn)
            .await?
            .source_alt_uuid;
    if playing == Some(alt) {
        return Ok((live, Home::Live));
    }
    // Locked to a developer's device: that alt is live on its child account.
    if let Err(e) = crate::dev_alt_lock::refuse_if_alt_locked(conn, user_id, Some(alt)).await {
        return Err(
            if actix_web::ResponseError::status_code(&e) == StatusCode::CONFLICT {
                AgentError::Refused(json!({"reason": "altLocked"}))
            } else {
                AgentError::Api(e)
            },
        );
    }
    let sql = if lock {
        format!("{NEWEST_VERSION_SQL} FOR UPDATE")
    } else {
        NEWEST_VERSION_SQL.to_string()
    };
    let v: VersionRow = diesel::sql_query(sql)
        .bind::<diesel::sql_types::Uuid, _>(user_id)
        .bind::<diesel::sql_types::Uuid, _>(alt)
        .get_result(conn)
        .await
        .optional()?
        .ok_or(AgentError::NotFound("alt"))?;
    if v.character_id != live.id {
        return Err(AgentError::NotFound("alt"));
    }
    let entry = CharacterDbEntryShop {
        id: live.id,
        user_id,
        character: JsonDbWrapper(serde_json::from_value(v.character.clone()).map_err(unreadable)?),
        wallet: JsonDbWrapper(serde_json::from_value(v.wallet.clone()).map_err(unreadable)?),
        inventory: JsonDbWrapper(serde_json::from_value(v.inventory.clone()).map_err(unreadable)?),
        town: v.town.map(JsonDbWrapper),
        server_state: JsonDbWrapper(
            serde_json::from_value(v.server_state.clone()).map_err(unreadable)?,
        ),
    };
    let raw = RawColumns {
        character: v.character,
        wallet: v.wallet,
        inventory: v.inventory,
        server_state: v.server_state,
    };
    Ok((
        entry,
        Home::Parked {
            alt,
            version_id: v.id,
            raw,
        },
    ))
}

/// `typed`'s top-level keys over `raw`: what the agent changed replaces the old
/// value, every key the typed struct does not know stays.
fn merge_into(mut raw: Value, typed: Value) -> Value {
    match (raw.as_object_mut(), typed) {
        (Some(obj), Value::Object(t)) => {
            for (k, v) in t {
                obj.insert(k, v);
            }
            raw
        }
        (_, typed) => typed,
    }
}

/// Write the character back where [`load_for`] found it.
pub(crate) async fn write_for(
    conn: &mut AsyncPgConnection,
    entry: CharacterDbEntryShop,
    home: Home,
) -> Result<(), AgentError> {
    let (version_id, raw) = match home {
        Home::Live => {
            shop::write_back(conn, entry).await?;
            return Ok(());
        }
        Home::Parked {
            version_id, raw, ..
        } => (version_id, raw),
    };
    let character = merge_into(raw.character, json_of(&entry.character.0)?);
    let wallet = merge_into(raw.wallet, json_of(&entry.wallet.0)?);
    let inventory = merge_into(raw.inventory, json_of(&entry.inventory.0)?);
    let server_state = merge_into(raw.server_state, json_of(&entry.server_state.0)?);
    use diesel::sql_types::{Jsonb, Nullable, Uuid as SqlUuid};
    diesel::sql_query(
        "UPDATE character_versions SET \"character\" = $2, wallet = $3, inventory = $4, \
         town = $5, server_state = $6 WHERE id = $1",
    )
    .bind::<SqlUuid, _>(version_id)
    .bind::<Jsonb, _>(character)
    .bind::<Jsonb, _>(wallet)
    .bind::<Jsonb, _>(inventory)
    .bind::<Nullable<Jsonb>, _>(entry.town.map(|t| t.0))
    .bind::<Jsonb, _>(server_state)
    .execute(conn)
    .await?;
    Ok(())
}

fn json_of<T: Serialize>(v: &T) -> Result<Value, AgentError> {
    serde_json::to_value(v).map_err(|_| AgentError::BadRequest("unserialisable character"))
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct PropWire {
    id: Uuid,
    tier: u64,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct YieldWire {
    template_id: Uuid,
    name: Option<String>,
    min: u64,
    max: u64,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct ItemWire {
    id: Uuid,
    template_id: Uuid,
    name: Option<String>,
    r#type: Option<u64>,
    tempering_level: u64,
    durability: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    grade: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    arcane_tier: Option<u64>,
    enchantments: Vec<PropWire>,
    grading: Vec<PropWire>,
    equipped: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    slot: Option<Uuid>,
    /// What a merchant with enough gold pays for it.
    sell_price: u64,
    /// What salvaging it yields (each component rolls in [min, max]); `None` when
    /// nothing salvages it.
    salvage: Option<Vec<YieldWire>>,
    /// An open line of the slow-sell queue holds it.
    queued: bool,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct StackWire {
    template_id: Uuid,
    name: Option<String>,
    r#type: Option<u64>,
    count: u64,
    unit_price: u64,
    on_potion_bar: bool,
    /// Units an open queue line still has to sell.
    queued: u64,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct LastActionWire {
    #[serde(flatten)]
    summary: agents::AgentActionSummary,
    undoable_until_ms: i64,
    can_undo: bool,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct QueueLineWire {
    #[serde(flatten)]
    line: QueuedSale,
    name: Option<String>,
    open: bool,
    /// Full price of one unit right now (what the queue waits to be paid).
    unit_price: u64,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct CharacterWire {
    id: Uuid,
    user_id: Uuid,
    name: String,
    level: u64,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct StateResponse {
    character: CharacterWire,
    /// The parked alt this state is of; absent for the live character.
    #[serde(skip_serializing_if = "Option::is_none")]
    alt_uuid: Option<Uuid>,
    game_open: Option<String>,
    gold: u64,
    items: Vec<ItemWire>,
    stackables: Vec<StackWire>,
    merchants: Vec<MerchantView>,
    queue: Vec<QueueLineWire>,
    last_action: Option<LastActionWire>,
    history: Vec<agents::AgentActionSummary>,
    undo_window_ms: i64,
    salvage_undo_window_ms: i64,
    game_open_grace_secs: u64,
}

pub(crate) fn template_name(globals: &ServerGlobal, t: Uuid) -> Option<String> {
    globals
        .game_data
        .items_template
        .get(&t)
        .map(|i| i.name.clone())
}

pub(crate) fn template_type(globals: &ServerGlobal, t: Uuid) -> Option<u64> {
    globals.game_data.items_template.get(&t).map(|i| i.r#type)
}

fn salvage_preview(globals: &ServerGlobal, item: &Item) -> Option<Vec<YieldWire>> {
    let r = salvage::recipe_for_item(&item.item_template_id)?;
    let last = r.levels.len().checked_sub(1)?;
    let row = &r.levels[(item.tempering_level.min(last as u64)) as usize];
    Some(
        row.iter()
            .map(|o| YieldWire {
                template_id: o.item_template_id,
                name: template_name(globals, o.item_template_id),
                min: o.min.min(o.max),
                max: o.min.max(o.max),
            })
            .collect(),
    )
}

fn item_wire(
    globals: &ServerGlobal,
    id: Uuid,
    item: &Item,
    slot: Option<Uuid>,
    queued: bool,
) -> ItemWire {
    ItemWire {
        id,
        template_id: item.item_template_id,
        name: template_name(globals, item.item_template_id),
        r#type: template_type(globals, item.item_template_id),
        tempering_level: item.tempering_level,
        durability: item.durability,
        grade: item.grade,
        arcane_tier: item.arcane_tier,
        enchantments: item
            .properties
            .enchanting
            .iter()
            .map(|p| PropWire {
                id: p.id,
                tier: p.tier,
            })
            .collect(),
        grading: item
            .properties
            .grading
            .iter()
            .map(|p| PropWire {
                id: p.id,
                tier: p.tier,
            })
            .collect(),
        equipped: slot.is_some(),
        slot,
        sell_price: globals.sell_prices.item_price(item),
        salvage: salvage_preview(globals, item),
        queued,
    }
}

fn build_state(
    globals: &ServerGlobal,
    entry: &mut CharacterDbEntryShop,
    game_open: Option<String>,
    now: i64,
) -> StateResponse {
    let merchants = own_merchants(globals, entry, now, false);
    let st = &entry.server_state.0.supporter_agents;
    let queued_items: std::collections::HashSet<Uuid> = st
        .queue
        .iter()
        .filter(|l| l.is_open())
        .filter_map(|l| l.item.as_ref().map(|i| i.id))
        .collect();
    let mut queued_units: HashMap<Uuid, u64> = HashMap::new();
    for l in st.queue.iter().filter(|l| l.is_open()) {
        if let Some(s) = &l.stack {
            *queued_units.entry(s.template_id).or_insert(0) += s.count;
        }
    }
    let inv = &entry.inventory.0;
    let mut items: Vec<ItemWire> = inv
        .loadout
        .equipped_items
        .0
        .values()
        .map(|e| item_wire(globals, e.id, &e.item, Some(e.slot), false))
        .collect();
    items.extend(
        inv.backpack
            .items
            .0
            .iter()
            .map(|(id, it)| item_wire(globals, *id, it, None, queued_items.contains(id))),
    );
    items.sort_by(|a, b| {
        b.equipped
            .cmp(&a.equipped)
            .then_with(|| a.name.cmp(&b.name))
            .then(a.id.cmp(&b.id))
    });
    let mut stackables: Vec<StackWire> = inv
        .backpack
        .stackable_items
        .counts()
        .filter(|(_, n)| *n > 0)
        .map(|(t, n)| StackWire {
            template_id: t,
            name: template_name(globals, t),
            r#type: template_type(globals, t),
            count: n,
            unit_price: globals.sell_prices.stackable_price(t, 1),
            on_potion_bar: inv.loadout.equipped_consumables.contains(&t),
            queued: queued_units.get(&t).copied().unwrap_or(0),
        })
        .collect();
    stackables.sort_by(|a, b| a.name.cmp(&b.name).then(a.template_id.cmp(&b.template_id)));

    let queue = st
        .queue
        .iter()
        .map(|l| {
            let (t, unit) = match (&l.item, &l.stack) {
                (Some(i), _) => (
                    i.template_id,
                    inv.backpack
                        .items
                        .0
                        .get(&i.id)
                        .map(|x| globals.sell_prices.item_price(x))
                        .unwrap_or(0),
                ),
                (None, Some(s)) => (
                    s.template_id,
                    globals.sell_prices.stackable_price(s.template_id, 1),
                ),
                _ => (Uuid::nil(), 0),
            };
            QueueLineWire {
                line: l.clone(),
                name: template_name(globals, t),
                open: l.is_open(),
                unit_price: unit,
            }
        })
        .collect();
    let last_action = st.last_action.as_ref().map(|a| LastActionWire {
        summary: a.summary(),
        undoable_until_ms: a.undoable_until(),
        can_undo: a.undone_at_ms.is_none() && now <= a.undoable_until(),
    });
    StateResponse {
        alt_uuid: None,
        character: CharacterWire {
            id: entry.id,
            user_id: entry.user_id,
            name: entry.character.0.name.clone(),
            level: entry.character.0.level as u64,
        },
        game_open,
        gold: entry.wallet.0.balance(GOLD),
        items,
        stackables,
        merchants,
        queue,
        last_action,
        history: st
            .history
            .iter()
            .take(agents::MAX_HISTORY)
            .cloned()
            .collect(),
        undo_window_ms: agents::UNDO_WINDOW_MS,
        salvage_undo_window_ms: agents::SALVAGE_UNDO_WINDOW_MS,
        game_open_grace_secs: GAME_OPEN_GRACE_SECS,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserQuery {
    pub user_id: Uuid,
    /// A parked alt of this account to look at instead of the live character.
    #[serde(default)]
    pub alt_uuid: Option<Uuid>,
}

/// `GET /dev/v1/supporter-agents/state?userId=` — the live character as the
/// agents see it. Read-only: nothing is rolled or written.
#[get("/blades.bgs.services/api/dev/v1/supporter-agents/state")]
pub async fn get_state(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    query: web::Query<UserQuery>,
) -> HttpResponse {
    if let Err(e) = check_import_token(&app_state, &req) {
        return actix_web::ResponseError::error_response(&e);
    }
    let user_id = query.user_id;
    let globals = app_state.get_ref().clone();
    let open = game_open(&globals.session_store, user_id).await;
    let r = async {
        let mut conn = globals
            .db_pool
            .get()
            .await
            .map_err(|_| AgentError::NotFound("db"))?;
        let (mut entry, home) = load_for(&mut conn, user_id, None, query.alt_uuid, false).await?;
        let mut state = build_state(&globals, &mut entry, open, now_ms());
        state.alt_uuid = home.parked_alt();
        Ok::<_, AgentError>(state)
    }
    .await;
    respond(r)
}

// ---------------------------------------------------------------------------
// Sell now: quote, then sell
// ---------------------------------------------------------------------------

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct LinesRequest {
    pub user_id: Uuid,
    pub character_id: Uuid,
    /// A parked alt of this account to act on instead of the live character
    /// ([`load_for`]).
    #[serde(default)]
    pub alt_uuid: Option<Uuid>,
    #[serde(default)]
    pub request_id: Option<Uuid>,
    #[serde(default)]
    pub items: Vec<ItemExpectation>,
    #[serde(default)]
    pub stackables: Vec<StackExpectation>,
    /// Sell now: the total the player was quoted. The sale is refused if the
    /// merchants would now pay less.
    #[serde(default)]
    pub quoted_total: Option<u64>,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct PlannedWire {
    #[serde(flatten)]
    pub sale: agents::PlannedSale,
    pub building: &'static str,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct QuoteResponse {
    pub lines: Vec<PlannedWire>,
    pub total: u64,
    pub asking_total: u64,
    pub merchants: Vec<MerchantView>,
}

fn lines_of(req: &LinesRequest) -> Vec<SellLine> {
    req.items
        .iter()
        .map(|i| SellLine::Item { id: i.id })
        .chain(req.stackables.iter().map(|s| SellLine::Stack {
            template_id: s.template_id,
            count: s.count,
        }))
        .collect()
}

fn quote_on(
    globals: &ServerGlobal,
    entry: &mut CharacterDbEntryShop,
    req: &LinesRequest,
    now: i64,
) -> Result<QuoteResponse, AgentError> {
    agents::check_request(&entry.inventory.0, &req.items, &req.stackables)?;
    refuse_hidden(&entry, &req.items)?;
    let merchants = own_merchants(globals, entry, now, true);
    if merchants.is_empty() {
        return Err(AgentError::Refused(json!({"reason": "noMerchants"})));
    }
    let plan = agents::plan_sell_now(
        &globals.sell_prices,
        &entry.inventory.0,
        &budgets(&merchants),
        &lines_of(req),
    );
    let names: HashMap<Uuid, &'static str> =
        merchants.iter().map(|m| (m.shop_id, m.building)).collect();
    Ok(QuoteResponse {
        total: plan.iter().map(|p| p.paid).sum(),
        asking_total: plan.iter().map(|p| p.asking).sum(),
        lines: plan
            .into_iter()
            .map(|sale| PlannedWire {
                building: names.get(&sale.shop_id).copied().unwrap_or("Merchant"),
                sale,
            })
            .collect(),
        merchants,
    })
}

/// The quote, inside the caller's transaction. Expired merchant windows are
/// rolled and kept (the agent walked into the shops), so the sale that follows
/// sees the same merchants.
pub(crate) async fn quote_core(
    conn: &mut AsyncPgConnection,
    globals: &ServerGlobal,
    req: &LinesRequest,
    now: i64,
) -> Result<QuoteResponse, AgentError> {
    let (mut entry, home) = load_for(
        conn,
        req.user_id,
        Some(req.character_id),
        req.alt_uuid,
        true,
    )
    .await?;
    let q = quote_on(globals, &mut entry, req, now)?;
    write_for(conn, entry, home).await?;
    Ok(q)
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ActionResponse {
    pub action: agents::AgentActionSummary,
    pub undoable_until_ms: i64,
    /// True when this request id had already been applied: nothing was done
    /// twice, this is the first answer.
    pub replayed: bool,
    pub gold: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lines: Option<Vec<PlannedWire>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub received: Option<Vec<ReceivedWire>>,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ReceivedWire {
    pub template_id: Uuid,
    pub name: Option<String>,
    pub count: u64,
}

fn new_action(kind: AgentActionKind, request_id: Uuid, now: i64) -> AgentAction {
    AgentAction {
        id: Uuid::new_v4(),
        request_id,
        kind,
        at_ms: now,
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

fn replayed(entry: &CharacterDbEntryShop, request_id: Uuid) -> Option<ActionResponse> {
    let st = &entry.server_state.0.supporter_agents;
    st.replay(request_id).map(|s| ActionResponse {
        action: s.clone(),
        undoable_until_ms: s.at_ms + agents::undo_window_ms(s.kind),
        replayed: true,
        gold: entry.wallet.0.balance(GOLD),
        lines: None,
        received: None,
    })
}

fn request_id(req: &LinesRequest) -> Result<Uuid, AgentError> {
    req.request_id
        .ok_or(AgentError::BadRequest("requestId is required for a write"))
}

/// Sell now, inside the caller's transaction.
pub(crate) async fn sell_core(
    conn: &mut AsyncPgConnection,
    globals: &ServerGlobal,
    req: &LinesRequest,
    now: i64,
) -> Result<ActionResponse, AgentError> {
    let rid = request_id(req)?;
    let (mut entry, home) = load_for(
        conn,
        req.user_id,
        Some(req.character_id),
        req.alt_uuid,
        true,
    )
    .await?;
    if let Some(r) = replayed(&entry, rid) {
        return Ok(r);
    }
    let quote = quote_on(globals, &mut entry, req, now)?;
    if let Some(quoted) = req.quoted_total {
        if quote.total < quoted {
            return Err(Mismatch::PriceDropped {
                quoted,
                now: quote.total,
            }
            .into());
        }
    }
    let plan: Vec<agents::PlannedSale> = quote.lines.iter().map(|l| l.sale).collect();
    let mut action = new_action(AgentActionKind::Sell, rid, now);
    let mut tracker = InventoryChangeTracker::default();
    let e = &mut entry;
    agents::execute_sales(
        &globals.sell_prices,
        &mut e.server_state.0.shops,
        &plan,
        &mut e.inventory.0,
        &mut e.wallet.0,
        &mut tracker,
        &mut action,
        now,
    );
    e.inventory.0.backpack_version += 1;
    let summary = action.summary();
    let until = action.undoable_until();
    e.server_state.0.supporter_agents.record(action);
    let gold = e.wallet.0.balance(GOLD);
    log::info!(
        "[supporter-agents] character {} sold {} item(s) + {} unit(s) for {} gold",
        e.id,
        summary.items,
        summary.stackable_units,
        summary.gold_received
    );
    write_for(conn, entry, home).await?;
    Ok(ActionResponse {
        action: summary,
        undoable_until_ms: until,
        replayed: false,
        gold,
        lines: Some(quote.lines),
        received: None,
    })
}

fn bad_body(e: actix_web::Error) -> HttpResponse {
    HttpResponse::BadRequest().json(json!({"error": "bad-request", "detail": e.to_string()}))
}

macro_rules! guarded {
    ($req:expr, $app:expr) => {
        if let Err(e) = check_import_token(&$app, &$req) {
            return actix_web::ResponseError::error_response(&e);
        }
    };
}

/// Run `f` in one transaction on a pooled connection.
pub(crate) async fn in_tx<T, F>(globals: &Arc<ServerGlobal>, f: F) -> Result<T, AgentError>
where
    T: Send + 'static,
    F: for<'c> FnOnce(
            &'c mut AsyncPgConnection,
        ) -> diesel_async::scoped_futures::ScopedBoxFuture<
            'static,
            'c,
            Result<T, AgentError>,
        > + Send
        + 'static,
{
    let mut conn = globals
        .db_pool
        .get()
        .await
        .map_err(|_| AgentError::NotFound("db"))?;
    let conn: &mut AsyncPgConnection = &mut conn;
    conn.transaction(f).await
}

/// `POST /dev/v1/supporter-agents/quote` — what selling these now would fetch.
#[post("/blades.bgs.services/api/dev/v1/supporter-agents/quote")]
pub async fn post_quote(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    body: Result<web::Json<LinesRequest>, actix_web::Error>,
) -> HttpResponse {
    guarded!(req, app_state);
    let body = match body {
        Ok(b) => b.into_inner(),
        Err(e) => return bad_body(e),
    };
    let globals = app_state.get_ref().clone();
    let g = globals.clone();
    respond(
        in_tx(&globals, move |conn| {
            async move { quote_core(conn, &g, &body, now_ms()).await }.scope_boxed()
        })
        .await,
    )
}

/// `POST /dev/v1/supporter-agents/sell` — sell now, at what the merchants pay.
#[post("/blades.bgs.services/api/dev/v1/supporter-agents/sell")]
pub async fn post_sell(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    body: Result<web::Json<LinesRequest>, actix_web::Error>,
) -> HttpResponse {
    guarded!(req, app_state);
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
            async move { sell_core(conn, &g, &body, now_ms()).await }.scope_boxed()
        })
        .await,
    )
}

// ---------------------------------------------------------------------------
// Salvage
// ---------------------------------------------------------------------------

/// Salvage, inside the caller's transaction. The roll for each item is seeded by
/// the item's id, so undoing a salvage and salvaging the same item again here
/// yields the same materials: undo cannot be used to re-roll.
pub(crate) async fn salvage_core(
    conn: &mut AsyncPgConnection,
    globals: &ServerGlobal,
    req: &LinesRequest,
    now: i64,
) -> Result<ActionResponse, AgentError> {
    let rid = request_id(req)?;
    if !req.stackables.is_empty() {
        return Err(AgentError::BadRequest("only gear can be salvaged"));
    }
    let (mut entry, home) = load_for(
        conn,
        req.user_id,
        Some(req.character_id),
        req.alt_uuid,
        true,
    )
    .await?;
    if let Some(r) = replayed(&entry, rid) {
        return Ok(r);
    }
    agents::check_request(&entry.inventory.0, &req.items, &[])?;
    refuse_hidden(&entry, &req.items)?;
    let mut action = new_action(AgentActionKind::Salvage, rid, now);
    let mut tracker = InventoryChangeTracker::default();
    let received = {
        let mut pick = |item: Uuid, lo: u64, hi: u64| {
            let mut rng = crate::jewelry_roll::seeded(
                &[b"newblades/agent-salvage", item.as_bytes()],
                lo ^ (hi << 32),
            );
            rng.random_range(lo..=hi)
        };
        agents::execute_salvage(
            &mut entry.inventory.0,
            &req.items,
            &globals.static_data.salvage_recipes,
            &mut pick,
            &mut tracker,
            &mut action,
        )?
    };
    entry.inventory.0.backpack_version += 1;
    let summary = action.summary();
    let until = action.undoable_until();
    entry.server_state.0.supporter_agents.record(action);
    let gold = entry.wallet.0.balance(GOLD);
    log::info!(
        "[supporter-agents] character {} salvaged {} item(s)",
        entry.id,
        summary.items
    );
    write_for(conn, entry, home).await?;
    Ok(ActionResponse {
        action: summary,
        undoable_until_ms: until,
        replayed: false,
        gold,
        lines: None,
        received: Some(
            received
                .into_iter()
                .map(|(t, n)| ReceivedWire {
                    template_id: t,
                    name: template_name(globals, t),
                    count: n,
                })
                .collect(),
        ),
    })
}

/// `POST /dev/v1/supporter-agents/salvage`.
#[post("/blades.bgs.services/api/dev/v1/supporter-agents/salvage")]
pub async fn post_salvage(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    body: Result<web::Json<LinesRequest>, actix_web::Error>,
) -> HttpResponse {
    guarded!(req, app_state);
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
            async move { salvage_core(conn, &g, &body, now_ms()).await }.scope_boxed()
        })
        .await,
    )
}

// ---------------------------------------------------------------------------
// Undo
// ---------------------------------------------------------------------------

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct UndoRequest {
    pub user_id: Uuid,
    pub character_id: Uuid,
    /// A parked alt of this account to act on instead of the live character
    /// ([`load_for`]).
    #[serde(default)]
    pub alt_uuid: Option<Uuid>,
    pub action_id: Uuid,
}

pub(crate) async fn undo_core(
    conn: &mut AsyncPgConnection,
    req: &UndoRequest,
    now: i64,
) -> Result<ActionResponse, AgentError> {
    let (mut entry, home) = load_for(
        conn,
        req.user_id,
        Some(req.character_id),
        req.alt_uuid,
        true,
    )
    .await?;
    let e = &mut entry;
    let st = &mut e.server_state.0;
    let Some(mut action) = st.supporter_agents.last_action.clone() else {
        return Err(UndoRefusal::NothingToUndo.into());
    };
    if action.id != req.action_id {
        return Err(UndoRefusal::NotTheLatest.into());
    }
    let mut tracker = InventoryChangeTracker::default();
    agents::undo(
        &mut action,
        &mut e.inventory.0,
        &mut e.wallet.0,
        &mut st.shops,
        &mut st.visited_shops,
        &mut tracker,
        now,
    )?;
    e.inventory.0.backpack_version += 1;
    let summary = action.summary();
    if let Some(h) = st
        .supporter_agents
        .history
        .iter_mut()
        .find(|h| h.id == action.id)
    {
        h.undone = true;
    }
    let until = action.undoable_until();
    st.supporter_agents.last_action = Some(action);
    let gold = e.wallet.0.balance(GOLD);
    log::info!(
        "[supporter-agents] character {} undid action {}",
        e.id,
        summary.id
    );
    write_for(conn, entry, home).await?;
    Ok(ActionResponse {
        action: summary,
        undoable_until_ms: until,
        replayed: false,
        gold,
        lines: None,
        received: None,
    })
}

/// `POST /dev/v1/supporter-agents/undo` — undo the most recent action.
#[post("/blades.bgs.services/api/dev/v1/supporter-agents/undo")]
pub async fn post_undo(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    body: Result<web::Json<UndoRequest>, actix_web::Error>,
) -> HttpResponse {
    guarded!(req, app_state);
    let body = match body {
        Ok(b) => b.into_inner(),
        Err(e) => return bad_body(e),
    };
    let globals = app_state.get_ref().clone();
    if let Err(e) = require_closed(&globals, body.user_id).await {
        return e.response();
    }
    respond(
        in_tx(&globals, move |conn| {
            async move { undo_core(conn, &body, now_ms()).await }.scope_boxed()
        })
        .await,
    )
}

// ---------------------------------------------------------------------------
// Slow sell queue
// ---------------------------------------------------------------------------

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct QueueResponse {
    pub queued: usize,
    pub open_lines: usize,
    pub replayed: bool,
    /// What the first pass sold straight away (the game was closed and a
    /// merchant could already pay full price).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_pass: Option<agents::AgentActionSummary>,
}

pub(crate) async fn queue_core(
    conn: &mut AsyncPgConnection,
    globals: &ServerGlobal,
    req: &LinesRequest,
    game_is_open: bool,
    now: i64,
) -> Result<QueueResponse, AgentError> {
    let rid = request_id(req)?;
    let (mut entry, home) = load_for(
        conn,
        req.user_id,
        Some(req.character_id),
        req.alt_uuid,
        true,
    )
    .await?;
    // The queue is worked off only on live rows (`run_queue_pass`): a line on a
    // parked alt would wait until it is played again, so it is refused.
    if home.parked_alt().is_some() {
        return Err(AgentError::Refused(json!({"reason": "parkedAlt"})));
    }
    let st = &entry.server_state.0.supporter_agents;
    if st.queue.iter().any(|l| l.line_id == rid) {
        return Ok(QueueResponse {
            queued: 0,
            open_lines: st.queue.iter().filter(|l| l.is_open()).count(),
            replayed: true,
            first_pass: None,
        });
    }
    agents::check_request(&entry.inventory.0, &req.items, &req.stackables)?;
    refuse_hidden(&entry, &req.items)?;
    // An item or stack already waiting in the queue is refused, not doubled.
    for l in st.queue.iter().filter(|l| l.is_open()) {
        if let Some(i) = &l.item {
            if req.items.iter().any(|x| x.id == i.id) {
                return Err(Mismatch::Duplicate { id: i.id }.into());
            }
        }
        if let Some(s) = &l.stack {
            if req
                .stackables
                .iter()
                .any(|x| x.template_id == s.template_id)
            {
                return Err(Mismatch::Duplicate { id: s.template_id }.into());
            }
        }
    }
    let open_now = st.queue.iter().filter(|l| l.is_open()).count();
    let adding = req.items.len() + req.stackables.len();
    if open_now + adding > agents::MAX_QUEUE_LINES {
        return Err(Mismatch::TooMany {
            max: agents::MAX_QUEUE_LINES,
        }
        .into());
    }
    let queue = &mut entry.server_state.0.supporter_agents.queue;
    // Finished lines beyond a reasonable tail are forgotten so the row stays small.
    let mut finished: Vec<usize> = queue
        .iter()
        .enumerate()
        .filter(|(_, l)| !l.is_open())
        .map(|(i, _)| i)
        .collect();
    let keep_finished = agents::MAX_QUEUE_LINES / 2;
    if finished.len() > keep_finished {
        finished.truncate(finished.len() - keep_finished);
        for i in finished.into_iter().rev() {
            queue.remove(i);
        }
    }
    let mut first = true;
    for i in &req.items {
        queue.push(QueuedSale {
            // The first line carries the request id, which is what makes a retried
            // request recognisable above.
            line_id: if std::mem::take(&mut first) {
                rid
            } else {
                Uuid::new_v4()
            },
            queued_at_ms: now,
            item: Some(i.clone()),
            stack: None,
            sold_units: 0,
            gold_received: 0,
            stopped: None,
        });
    }
    for s in &req.stackables {
        queue.push(QueuedSale {
            line_id: if std::mem::take(&mut first) {
                rid
            } else {
                Uuid::new_v4()
            },
            queued_at_ms: now,
            item: None,
            stack: Some(StackLine {
                template_id: s.template_id,
                count: s.count,
            }),
            sold_units: 0,
            gold_received: 0,
            stopped: None,
        });
    }
    let first_pass = if game_is_open {
        None
    } else {
        queue_pass_on(globals, &mut entry, Uuid::new_v4(), now)
    };
    let open_lines = entry
        .server_state
        .0
        .supporter_agents
        .queue
        .iter()
        .filter(|l| l.is_open())
        .count();
    write_for(conn, entry, home).await?;
    Ok(QueueResponse {
        queued: adding,
        open_lines,
        replayed: false,
        first_pass,
    })
}

/// One visit of the slow-sell agent to the character's merchants: roll the
/// windows that have restocked (as the player's visit would), sell what can go
/// at full price, record it as one undoable action. `None` when nothing sold.
fn queue_pass_on(
    globals: &ServerGlobal,
    entry: &mut CharacterDbEntryShop,
    request_id: Uuid,
    now: i64,
) -> Option<agents::AgentActionSummary> {
    if !entry
        .server_state
        .0
        .supporter_agents
        .queue
        .iter()
        .any(|l| l.is_open())
    {
        return None;
    }
    let merchants = own_merchants(globals, entry, now, true);
    let e = entry;
    let mut queue = std::mem::take(&mut e.server_state.0.supporter_agents.queue);
    // Plan against what the player has not hidden (td-board19): an item ticked
    // while the game was open is still in the backpack until the next fetch.
    let visible = blades_lib::features::hidden_items::visible_inventory(
        &e.inventory.0,
        &e.server_state.0.hidden_items,
    );
    let step = agents::plan_queue_step(
        &globals.sell_prices,
        &visible,
        &budgets(&merchants),
        &mut queue,
    );
    let result = if step.is_empty() {
        None
    } else {
        let plan: Vec<agents::PlannedSale> = step.iter().map(|(_, p)| *p).collect();
        let mut action = new_action(AgentActionKind::QueuedSell, request_id, now);
        let mut tracker = InventoryChangeTracker::default();
        agents::execute_sales(
            &globals.sell_prices,
            &mut e.server_state.0.shops,
            &plan,
            &mut e.inventory.0,
            &mut e.wallet.0,
            &mut tracker,
            &mut action,
            now,
        );
        agents::book_queue_step(&mut queue, &step);
        e.inventory.0.backpack_version += 1;
        let summary = action.summary();
        log::info!(
            "[supporter-agents] queue sold {} item(s) + {} unit(s) for character {} at full price ({} gold)",
            summary.items,
            summary.stackable_units,
            e.id,
            summary.gold_received
        );
        e.server_state.0.supporter_agents.record(action);
        Some(summary)
    };
    e.server_state.0.supporter_agents.queue = queue;
    result
}

/// `POST /dev/v1/supporter-agents/queue` — sell these slowly, each at full price.
#[post("/blades.bgs.services/api/dev/v1/supporter-agents/queue")]
pub async fn post_queue(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    body: Result<web::Json<LinesRequest>, actix_web::Error>,
) -> HttpResponse {
    guarded!(req, app_state);
    let body = match body {
        Ok(b) => b.into_inner(),
        Err(e) => return bad_body(e),
    };
    let globals = app_state.get_ref().clone();
    // Queueing changes nothing in the game; the first pass only runs when it is
    // closed.
    let open = game_open(&globals.session_store, body.user_id)
        .await
        .is_some();
    let g = globals.clone();
    respond(
        in_tx(&globals, move |conn| {
            async move { queue_core(conn, &g, &body, open, now_ms()).await }.scope_boxed()
        })
        .await,
    )
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct CancelRequest {
    pub user_id: Uuid,
    pub character_id: Uuid,
    /// A parked alt of this account to act on instead of the live character
    /// ([`load_for`]).
    #[serde(default)]
    pub alt_uuid: Option<Uuid>,
    /// Lines to cancel; empty = every open line.
    #[serde(default)]
    pub line_ids: Vec<Uuid>,
    /// Also forget finished lines.
    #[serde(default)]
    pub clear_finished: bool,
}

pub(crate) async fn cancel_core(
    conn: &mut AsyncPgConnection,
    req: &CancelRequest,
) -> Result<QueueResponse, AgentError> {
    let (mut entry, home) = load_for(
        conn,
        req.user_id,
        Some(req.character_id),
        req.alt_uuid,
        true,
    )
    .await?;
    let queue = &mut entry.server_state.0.supporter_agents.queue;
    let mut cancelled = 0;
    for l in queue.iter_mut().filter(|l| l.is_open()) {
        if req.line_ids.is_empty() || req.line_ids.contains(&l.line_id) {
            l.stopped = Some("cancelled".into());
            cancelled += 1;
        }
    }
    if req.clear_finished {
        queue.retain(|l| l.is_open());
    }
    let open_lines = queue.iter().filter(|l| l.is_open()).count();
    write_for(conn, entry, home).await?;
    Ok(QueueResponse {
        queued: cancelled,
        open_lines,
        replayed: false,
        first_pass: None,
    })
}

/// `POST /dev/v1/supporter-agents/queue/cancel`. Cancelling only stops future
/// sales; nothing already sold is touched (undo does that).
#[post("/blades.bgs.services/api/dev/v1/supporter-agents/queue/cancel")]
pub async fn post_queue_cancel(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    body: Result<web::Json<CancelRequest>, actix_web::Error>,
) -> HttpResponse {
    guarded!(req, app_state);
    let body = match body {
        Ok(b) => b.into_inner(),
        Err(e) => return bad_body(e),
    };
    let globals = app_state.get_ref().clone();
    respond(
        in_tx(&globals, move |conn| {
            async move { cancel_core(conn, &body).await }.scope_boxed()
        })
        .await,
    )
}

#[derive(QueryableByName)]
struct QueuedRow {
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    id: Uuid,
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    user_id: Uuid,
}

/// Characters with something in the slow-sell queue.
const QUEUED_CHARACTERS_SQL: &str = "SELECT id, user_id FROM characters \
     WHERE jsonb_array_length(COALESCE(server_state #> '{supporterAgents,queue}', '[]'::jsonb)) > 0";

/// Work off every queue once. Each character in its own short transaction; a
/// character whose game is open is skipped this pass.
pub async fn run_queue_pass(globals: &Arc<ServerGlobal>) -> usize {
    let rows: Vec<QueuedRow> = match globals.db_pool.get().await {
        Ok(mut conn) => diesel::sql_query(QUEUED_CHARACTERS_SQL)
            .load(&mut conn)
            .await
            .unwrap_or_default(),
        Err(_) => return 0,
    };
    let mut sold = 0;
    for r in rows {
        if game_open(&globals.session_store, r.user_id).await.is_some() {
            continue;
        }
        let g = globals.clone();
        let (cid, uid) = (r.id, r.user_id);
        let out = in_tx(globals, move |conn| {
            async move { queue_pass_core(conn, &g, uid, cid, now_ms()).await }.scope_boxed()
        })
        .await;
        match out {
            Ok(Some(_)) => sold += 1,
            Ok(None) => {}
            Err(e) => log::warn!("[supporter-agents] queue pass for {cid} failed: {e:?}"),
        }
    }
    sold
}

pub(crate) async fn queue_pass_core(
    conn: &mut AsyncPgConnection,
    globals: &ServerGlobal,
    user_id: Uuid,
    character_id: Uuid,
    now: i64,
) -> Result<Option<agents::AgentActionSummary>, AgentError> {
    let mut entry = load_row(conn, user_id, Some(character_id), true).await?;
    let before = serde_json::to_value(&entry.server_state.0).ok();
    let out = queue_pass_on(globals, &mut entry, Uuid::new_v4(), now);
    // Persist when anything moved: a sale, a window rolled by the visit, or a
    // line that stopped.
    if out.is_some() || serde_json::to_value(&entry.server_state.0).ok() != before {
        shop::write_back(conn, entry).await?;
    }
    Ok(out)
}

/// Start the background worker that visits the merchants for queued sales.
pub fn spawn_queue_worker(globals: Arc<ServerGlobal>) {
    actix_web::rt::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(QUEUE_PASS_SECS));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let n = run_queue_pass(&globals).await;
            if n > 0 {
                log::info!("[supporter-agents] queue pass sold for {n} character(s)");
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Guild towns: what their merchants stock, scouting, buying
// ---------------------------------------------------------------------------

#[derive(QueryableByName, Debug, Clone)]
pub(crate) struct Guildmate {
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    pub character_id: Uuid,
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    pub user_id: Uuid,
    #[diesel(sql_type = diesel::sql_types::Text)]
    pub name: String,
}

/// The player's guild as the guild routes resolve it (`guild::find_membership`).
const LIVE_ME_SQL: &str = r#"
    SELECT gm.guild_id
      FROM guild_members gm
      LEFT JOIN characters c ON c.id = gm.character_id
     WHERE gm.user_id = $1 OR c.user_id = $1
     ORDER BY CASE WHEN c.user_id = $1 THEN 0 ELSE 1 END, gm.join_date ASC
     LIMIT 1
"#;

/// A parked alt's guild: the one its own seat is in (`guild_alt_seats`; seats
/// stay with their alt across switches). `alt_key` is compared as text, as the
/// seat table's column type has differed between databases.
const ALT_ME_SQL: &str = r#"
    SELECT guild_id FROM guild_alt_seats
     WHERE user_id = $1 AND alt_key::text = $2
     LIMIT 1
"#;

/// Everyone in guild `me` whose merchants the agent can visit, as the game's
/// roster lists them:
///
/// - the characters being played, except the account's own;
/// - every PARKED alt with a seat (board item 45: HauDrauf took his alts into
///   his guild and the agents did not list them). The roster shows a parked
///   alt under its seat's member id, which the client then sends as both the
///   user and the character id, and the game's visit routes read its town and
///   merchants from its newest version without ever writing to it
///   (`shop::VisitedOwner::Parked`, report #661). The agents use the same pair
///   and the same routes, so they can do what a visit can and nothing more.
///   The account's own parked alts are included, as the game lets a player
///   visit them; only the alt the agent is acting for (`$2`) is not its own
///   guildmate. A seat whose alt is being played is skipped: its live row is
///   already listed (or is the player).
fn guildmates_sql(me: &str) -> String {
    format!(
        r#"
WITH me AS ({me})
SELECT c.id AS character_id, c.user_id, COALESCE(c."character"->>'name', '') AS name
  FROM guild_members gm
  JOIN me ON me.guild_id = gm.guild_id
  JOIN characters c ON c.id = gm.character_id
 WHERE c.user_id <> $1
UNION ALL
SELECT s.member_id AS character_id, s.member_id AS user_id,
       COALESCE(v."character"->>'name', '') AS name
  FROM guild_alt_seats s
  JOIN me ON me.guild_id = s.guild_id
  LEFT JOIN LATERAL (
        SELECT cv."character" FROM character_versions cv
         WHERE cv.user_id = s.user_id AND cv.source_alt_uuid = s.alt_key::uuid
         ORDER BY cv.saved_at DESC, cv.id DESC
         LIMIT 1) v ON TRUE
 WHERE NOT EXISTS (SELECT 1 FROM characters lc
                    WHERE lc.user_id = s.user_id
                      AND lc.source_alt_uuid = s.alt_key::uuid)
   AND NOT (s.user_id = $1 AND s.alt_key::text IS NOT DISTINCT FROM $2)
 ORDER BY name, character_id
"#
    )
}

/// Whether a guildmate is a parked alt (known by its seat's member id, which is
/// both its user and its character id) rather than a character being played.
pub(crate) fn is_parked_mate(m: &Guildmate) -> bool {
    m.user_id == m.character_id
}

/// The guildmates of the character an agent works on: the live character's, or
/// a parked alt's own guild's ([`guildmates_sql`]).
pub(crate) async fn guildmates_for(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
    parked_alt: Option<Uuid>,
) -> Result<Vec<Guildmate>, AgentError> {
    let sql = guildmates_sql(if parked_alt.is_some() {
        ALT_ME_SQL
    } else {
        LIVE_ME_SQL
    });
    Ok(diesel::sql_query(sql)
        .bind::<diesel::sql_types::Uuid, _>(user_id)
        .bind::<diesel::sql_types::Nullable<diesel::sql_types::Text>, _>(
            parked_alt.map(|a| a.to_string()),
        )
        .load(conn)
        .await?)
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct GoodsWire {
    template_id: Uuid,
    name: Option<String>,
    r#type: Option<u64>,
    count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    grade: Option<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    enchantments: Vec<PropWire>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    grading: Vec<PropWire>,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct OfferWire {
    bundle_id: Uuid,
    /// Gold per unit; `None` when the bundle is not sold for gold (the agent
    /// never spends anything else).
    price: Option<u64>,
    stocked: u64,
    /// What this player can still buy from this catalog.
    remaining: u64,
    goods: Vec<GoodsWire>,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct TownMerchantWire {
    shop_id: Uuid,
    building: &'static str,
    level: u64,
    /// False when the merchant has restocked since anyone looked: its new stock
    /// shows once the agent (or anyone) visits.
    live: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    catalog_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    restocks_at_ms: Option<i64>,
    offers: Vec<OfferWire>,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct TownWire {
    owner_user_id: Uuid,
    owner_character_id: Uuid,
    owner_name: String,
    merchants: Vec<TownMerchantWire>,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct GuildStockResponse {
    in_guild: bool,
    towns: Vec<TownWire>,
    gold: u64,
}

fn offers_of(
    globals: &ServerGlobal,
    shared: &MerchantWindow,
    visitor_window: Option<&MerchantWindow>,
) -> Vec<OfferWire> {
    let mut out = Vec::new();
    for (bundle, stocked) in &shared.bundles {
        let Some(def) = globals.static_data.shop_bundles.get(bundle) else {
            continue;
        };
        let grant = shared.generated_grants.get(bundle).unwrap_or(&def.grant);
        let bought = visitor_window
            .filter(|w| w.catalog_id == shared.catalog_id)
            .and_then(|w| w.sales.get(bundle).copied())
            .unwrap_or(0);
        let mut goods: Vec<GoodsWire> = grant
            .items
            .iter()
            .map(|ri| GoodsWire {
                template_id: ri.item.item_template_id,
                name: template_name(globals, ri.item.item_template_id),
                r#type: template_type(globals, ri.item.item_template_id),
                count: 1,
                grade: ri.item.grade,
                // A town merchant never sells enchanted gear (#321): the buy path
                // clears it, so it is not shown either.
                enchantments: vec![],
                grading: ri
                    .item
                    .properties
                    .grading
                    .iter()
                    .map(|p| PropWire {
                        id: p.id,
                        tier: p.tier,
                    })
                    .collect(),
            })
            .collect();
        goods.extend(grant.stackable_items.iter().map(|(t, n)| GoodsWire {
            template_id: *t,
            name: template_name(globals, *t),
            r#type: template_type(globals, *t),
            count: *n,
            grade: None,
            enchantments: vec![],
            grading: vec![],
        }));
        out.push(OfferWire {
            bundle_id: *bundle,
            price: (def.currency_id.unwrap_or(GOLD) == GOLD).then_some(def.price),
            stocked: *stocked,
            remaining: stocked.saturating_sub(bought),
            goods,
        });
    }
    out
}

/// `GET /dev/v1/supporter-agents/guild-stock?userId=` — what the guildmates'
/// merchants stock right now. Read-only: a merchant whose window ran out is
/// shown as restocked-but-unseen, not rolled.
#[get("/blades.bgs.services/api/dev/v1/supporter-agents/guild-stock")]
pub async fn get_guild_stock(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    query: web::Query<UserQuery>,
) -> HttpResponse {
    guarded!(req, app_state);
    let user_id = query.user_id;
    let globals = app_state.get_ref().clone();
    let r = async {
        let mut conn = globals
            .db_pool
            .get()
            .await
            .map_err(|_| AgentError::NotFound("db"))?;
        guild_stock_core(&mut conn, &globals, user_id, query.alt_uuid, now_ms()).await
    }
    .await;
    respond(r)
}

async fn guild_stock_core(
    conn: &mut AsyncPgConnection,
    globals: &ServerGlobal,
    user_id: Uuid,
    alt: Option<Uuid>,
    now: i64,
) -> Result<GuildStockResponse, AgentError> {
    let (me, home) = load_for(conn, user_id, None, alt, false).await?;
    let parked = home.parked_alt();
    let mates = guildmates_for(conn, user_id, parked).await?;
    let in_guild = !mates.is_empty() || in_any_guild(conn, user_id, parked).await?;
    let mut towns = Vec::new();
    for m in mates {
        // A parked alt's town is read the way a visit reads it (its newest
        // version, never written); a played character's from its row.
        let mut owner = if is_parked_mate(&m) {
            match shop::load_visited_owner(conn, m.character_id, m.user_id).await {
                Ok(o @ shop::VisitedOwner::Parked { .. }) => o,
                _ => continue,
            }
        } else {
            match load_row(conn, m.user_id, Some(m.character_id), false).await {
                Ok(row) => shop::VisitedOwner::Live(row),
                Err(_) => continue,
            }
        };
        let town = match &owner {
            shop::VisitedOwner::Live(row) => row.town.as_ref().map(|t| t.0.clone()),
            shop::VisitedOwner::Parked { town, .. } => town.clone(),
        };
        let mut merchants = Vec::new();
        for v in town
            .as_ref()
            .map(vendor_buildings)
            .unwrap_or_default()
            .into_iter()
            .filter(|v| v.state == "NORMAL")
        {
            // A played owner's catalog only while it is live (a visit or a
            // scout rolls the next one); a parked alt's is always computed,
            // as walking into it would (`shop::visited_catalog`).
            let live: Option<MerchantWindow> = match &owner {
                shop::VisitedOwner::Live(row) => row
                    .server_state
                    .0
                    .shops
                    .get(&v.shop_id)
                    .filter(|w| w.is_live(now))
                    .cloned(),
                shop::VisitedOwner::Parked { .. } => None,
            };
            let live = match live {
                Some(w) => Some(w),
                None if matches!(owner, shop::VisitedOwner::Parked { .. }) => {
                    Some(shop::visited_catalog(globals, &mut owner, v.shop_id, now).0)
                }
                None => None,
            };
            let live = live.as_ref();
            let key = shop::visited_shop_key(m.character_id, v.shop_id);
            let mine = me.server_state.0.visited_shops.get(&key);
            merchants.push(TownMerchantWire {
                shop_id: v.shop_id,
                building: building_name(v.type_id),
                level: v.level,
                live: live.is_some(),
                catalog_id: live.map(|w| w.catalog_id),
                restocks_at_ms: live.map(|w| w.expiration_ms),
                offers: live
                    .map(|w| offers_of(globals, w, mine))
                    .unwrap_or_default(),
            });
        }
        towns.push(TownWire {
            owner_user_id: m.user_id,
            owner_character_id: m.character_id,
            owner_name: m.name,
            merchants,
        });
    }
    Ok(GuildStockResponse {
        in_guild,
        towns,
        gold: me.wallet.0.balance(GOLD),
    })
}

async fn in_any_guild(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
    parked_alt: Option<Uuid>,
) -> Result<bool, AgentError> {
    #[derive(QueryableByName)]
    struct N {
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        n: i64,
    }
    if let Some(alt) = parked_alt {
        let r: N = diesel::sql_query(
            "SELECT count(*) AS n FROM guild_alt_seats WHERE user_id = $1 AND alt_key::text = $2",
        )
        .bind::<diesel::sql_types::Uuid, _>(user_id)
        .bind::<diesel::sql_types::Text, _>(alt.to_string())
        .get_result(conn)
        .await?;
        return Ok(r.n > 0);
    }
    let r: N = diesel::sql_query(
        "SELECT count(*) AS n FROM guild_members gm LEFT JOIN characters c ON c.id = gm.character_id \
         WHERE gm.user_id = $1 OR c.user_id = $1",
    )
    .bind::<diesel::sql_types::Uuid, _>(user_id)
    .get_result(conn)
    .await?;
    Ok(r.n > 0)
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ScoutRequest {
    pub user_id: Uuid,
    pub character_id: Uuid,
    /// A parked alt of this account to act on instead of the live character
    /// ([`load_for`]).
    #[serde(default)]
    pub alt_uuid: Option<Uuid>,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ScoutResponse {
    pub visited: usize,
    pub restocked: usize,
}

/// Visit one guildmate's merchants: exactly what walking into each of their
/// shops does (`open_social_shop`): an expired catalog rolls on the OWNER's
/// merchant, and the visitor's own ledger on it is kept on the visitor.
pub(crate) async fn scout_one(
    conn: &mut AsyncPgConnection,
    globals: &ServerGlobal,
    visitor_user: Uuid,
    visitor_char: Uuid,
    visitor_alt: Option<Uuid>,
    mate: &Guildmate,
    now: i64,
) -> Result<(usize, usize), AgentError> {
    let mut owner = shop::load_visited_owner(conn, mate.character_id, mate.user_id).await?;
    let (mut visitor, home) =
        load_for(conn, visitor_user, Some(visitor_char), visitor_alt, true).await?;
    let town = match &owner {
        shop::VisitedOwner::Live(row) => row.town.as_ref().map(|t| t.0.clone()),
        shop::VisitedOwner::Parked { town, .. } => town.clone(),
    };
    let vendors: Vec<Vendor> = town
        .as_ref()
        .map(vendor_buildings)
        .unwrap_or_default()
        .into_iter()
        .filter(|v| v.state == "NORMAL")
        .collect();
    let (mut visited, mut restocked, mut owner_dirty) = (0, 0, false);
    for v in &vendors {
        let (shared, rolled) = shop::visited_catalog(globals, &mut owner, v.shop_id, now);
        shop::visited_window_mut(mate.character_id, &shared, &mut visitor, v.shop_id, now);
        visited += 1;
        if rolled {
            restocked += 1;
            owner_dirty = true;
        }
    }
    if let (true, shop::VisitedOwner::Live(row)) = (owner_dirty, owner) {
        shop::write_server_state(conn, row.id, row.server_state).await?;
    }
    write_for(conn, visitor, home).await?;
    Ok((visited, restocked))
}

/// `POST /dev/v1/supporter-agents/guild/scout` — send the agent through every
/// guildmate's town so restocked merchants show their new wares.
#[post("/blades.bgs.services/api/dev/v1/supporter-agents/guild/scout")]
pub async fn post_guild_scout(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    body: Result<web::Json<ScoutRequest>, actix_web::Error>,
) -> HttpResponse {
    guarded!(req, app_state);
    let body = match body {
        Ok(b) => b.into_inner(),
        Err(e) => return bad_body(e),
    };
    let globals = app_state.get_ref().clone();
    let r = async {
        let mates = {
            let mut conn = globals
                .db_pool
                .get()
                .await
                .map_err(|_| AgentError::NotFound("db"))?;
            // The character must be the player's own, before anything else.
            let (_, home) = load_for(
                &mut conn,
                body.user_id,
                Some(body.character_id),
                body.alt_uuid,
                false,
            )
            .await?;
            guildmates_for(&mut conn, body.user_id, home.parked_alt()).await?
        };
        let (mut visited, mut restocked) = (0, 0);
        for m in mates {
            let g = globals.clone();
            let b = body.clone();
            let out = in_tx(&globals, move |conn| {
                async move {
                    scout_one(
                        conn,
                        &g,
                        b.user_id,
                        b.character_id,
                        b.alt_uuid,
                        &m,
                        now_ms(),
                    )
                    .await
                }
                .scope_boxed()
            })
            .await;
            match out {
                Ok((v, r)) => {
                    visited += v;
                    restocked += r;
                }
                Err(e) => log::warn!("[supporter-agents] scout failed: {e:?}"),
            }
        }
        Ok::<_, AgentError>(ScoutResponse { visited, restocked })
    }
    .await;
    respond(r)
}

#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct BuyLine {
    pub bundle_id: Uuid,
    pub quantity: u64,
    /// The gold price per unit the player was shown.
    pub unit_price: u64,
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct BuyRequest {
    pub user_id: Uuid,
    pub character_id: Uuid,
    /// A parked alt of this account to act on instead of the live character
    /// ([`load_for`]).
    #[serde(default)]
    pub alt_uuid: Option<Uuid>,
    pub request_id: Uuid,
    pub owner_user_id: Uuid,
    pub owner_character_id: Uuid,
    pub shop_id: Uuid,
    /// The catalog the player was shown. A merchant that has restocked since is
    /// a different offer: refused, not guessed.
    pub catalog_id: Uuid,
    pub bundles: Vec<BuyLine>,
}

pub(crate) async fn buy_core(
    conn: &mut AsyncPgConnection,
    globals: &ServerGlobal,
    req: &BuyRequest,
    now: i64,
) -> Result<ActionResponse, AgentError> {
    if req.bundles.is_empty() || req.bundles.iter().any(|b| b.quantity == 0) {
        return Err(Mismatch::Empty.into());
    }
    if req.bundles.len() > 50 {
        return Err(Mismatch::TooMany { max: 50 }.into());
    }
    // Which character is buying decides whose guild counts. Only the live row
    // is locked here; the alt's version is locked below, after the owner's row,
    // in the game's own lock order.
    let parked = load_for(
        conn,
        req.user_id,
        Some(req.character_id),
        req.alt_uuid,
        false,
    )
    .await?
    .1
    .parked_alt();
    // Only a guildmate's town.
    let mates = guildmates_for(conn, req.user_id, parked).await?;
    if !mates
        .iter()
        .any(|m| m.user_id == req.owner_user_id && m.character_id == req.owner_character_id)
    {
        return Err(AgentError::Refused(json!({"reason": "notAGuildmate"})));
    }
    if req.owner_character_id == req.character_id {
        return Err(AgentError::BadRequest("that is your own town"));
    }
    // Owner first, then visitor: the lock order the game's own route uses.
    let mut owner =
        shop::load_visited_owner(conn, req.owner_character_id, req.owner_user_id).await?;
    let (mut visitor, home) = load_for(
        conn,
        req.user_id,
        Some(req.character_id),
        req.alt_uuid,
        true,
    )
    .await?;
    if let Some(r) = replayed(&visitor, req.request_id) {
        return Ok(r);
    }
    let vendor_ok = match &owner {
        shop::VisitedOwner::Live(row) => row.town.as_ref().map(|t| t.0.clone()),
        shop::VisitedOwner::Parked { town, .. } => town.clone(),
    }
    .map(|t| {
        vendor_buildings(&t)
            .iter()
            .any(|v| v.shop_id == req.shop_id && v.state == "NORMAL")
    })
    .unwrap_or(false);
    if !vendor_ok {
        return Err(AgentError::NotFound("merchant"));
    }
    let (shared, rolled) = shop::visited_catalog(globals, &mut owner, req.shop_id, now);
    if shared.catalog_id != req.catalog_id {
        return Err(AgentError::Refused(json!({"reason": "restocked"})));
    }
    let key = shop::visited_shop_key(req.owner_character_id, req.shop_id);
    let mut window = shop::visited_window_mut(
        req.owner_character_id,
        &shared,
        &mut visitor,
        req.shop_id,
        now,
    )
    .clone();
    // Price, currency and stock exactly as shown, or refuse.
    let mut total = 0u64;
    for b in &req.bundles {
        let Some(def) = globals.static_data.shop_bundles.get(&b.bundle_id) else {
            return Err(AgentError::Refused(
                json!({"reason": "unknownOffer", "bundleId": b.bundle_id}),
            ));
        };
        if def.currency_id.unwrap_or(GOLD) != GOLD {
            return Err(AgentError::Refused(
                json!({"reason": "notForGold", "bundleId": b.bundle_id}),
            ));
        }
        if def.price != b.unit_price {
            return Err(AgentError::Refused(
                json!({"reason": "priceChanged", "bundleId": b.bundle_id, "price": def.price}),
            ));
        }
        if window.remaining_stock(b.bundle_id) < b.quantity {
            return Err(AgentError::Refused(
                json!({"reason": "notEnoughStock", "bundleId": b.bundle_id, "remaining": window.remaining_stock(b.bundle_id)}),
            ));
        }
        total = total.saturating_add(def.price.saturating_mul(b.quantity));
    }
    let have = visitor.wallet.0.balance(GOLD);
    if have < total {
        return Err(AgentError::Refused(
            json!({"reason": "notEnoughGold", "need": total, "have": have}),
        ));
    }
    if let (true, shop::VisitedOwner::Live(row)) = (rolled, owner) {
        shop::write_server_state(conn, row.id, row.server_state).await?;
    }

    let stacks_before: HashMap<Uuid, u64> = visitor
        .inventory
        .0
        .backpack
        .stackable_items
        .counts()
        .collect();
    let gold_before = visitor.wallet.0.balance(GOLD);
    let catalog_before = window.clone();
    let mut tracker = InventoryChangeTracker::default();
    let bundles: Vec<shop::BuyBundle> = req
        .bundles
        .iter()
        .map(|b| shop::BuyBundle {
            id: b.bundle_id,
            quantity: b.quantity,
        })
        .collect();
    let town_xp = shop::buy_bundles(globals, &mut window, &bundles, &mut visitor, &mut tracker)?;
    crate::town::credit_town_xp(
        &mut visitor.town,
        &mut visitor.server_state.0,
        &mut visitor.character.0,
        globals,
        town_xp,
    )?;

    let mut action = new_action(AgentActionKind::Buy, req.request_id, now);
    action.gold_spent = gold_before.saturating_sub(visitor.wallet.0.balance(GOLD));
    for (t, n) in visitor.inventory.0.backpack.stackable_items.counts() {
        let before = stacks_before.get(&t).copied().unwrap_or(0);
        if n > before {
            action.stackables_received.insert(t, n - before);
        }
    }
    action.items_received = tracker
        .modified_backpack
        .items
        .iter()
        .copied()
        .filter(|id| visitor.inventory.0.backpack.items.0.contains_key(id))
        .collect();
    let mut bought = BTreeMap::new();
    for (b, n) in &window.sales {
        let was = catalog_before.sales.get(b).copied().unwrap_or(0);
        if *n > was {
            bought.insert(*b, *n - was);
        }
    }
    action.merchants.push(MerchantEffect {
        shop_id: req.shop_id,
        catalog_id: window.catalog_id,
        paid_out: 0,
        buyback_ids: vec![],
        visited_key: Some(key.clone()),
        bought,
        paid_in: window
            .revenue_gold
            .saturating_sub(catalog_before.revenue_gold)
            .max(0) as u64,
    });
    visitor.server_state.0.visited_shops.insert(key, window);
    let summary = action.summary();
    let until = action.undoable_until();
    visitor.server_state.0.supporter_agents.record(action);
    let gold = visitor.wallet.0.balance(GOLD);
    log::info!(
        "[supporter-agents] character {} bought from {}'s merchant for {} gold",
        visitor.id,
        req.owner_character_id,
        summary.gold_spent
    );
    write_for(conn, visitor, home).await?;
    Ok(ActionResponse {
        action: summary,
        undoable_until_ms: until,
        replayed: false,
        gold,
        lines: None,
        received: None,
    })
}

/// `POST /dev/v1/supporter-agents/guild/buy` — buy from a guildmate's merchant.
#[post("/blades.bgs.services/api/dev/v1/supporter-agents/guild/buy")]
pub async fn post_guild_buy(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    body: Result<web::Json<BuyRequest>, actix_web::Error>,
) -> HttpResponse {
    guarded!(req, app_state);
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
            async move { buy_core(conn, &g, &body, now_ms()).await }.scope_boxed()
        })
        .await,
    )
}

pub(crate) mod chests;
pub(crate) mod store;

#[cfg(test)]
pub(crate) mod tests;
