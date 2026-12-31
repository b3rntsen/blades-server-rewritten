//! Hidden items — `/dev/v1/hidden-items*`, called by the website's Supporter →
//! Storage page (decision td-board19; community supporters only, the web gates
//! that). The rules are [`blades_lib::features::hidden_items`]; this file loads
//! the character, applies them and writes back.
//!
//! * `GET  /dev/v1/hidden-items/state?userId=&altUuid=` — every gear item of the
//!   live character or a parked alt, worn, in the backpack or hidden.
//! * `POST /dev/v1/hidden-items` `{userId, altUuid?, hide: [id], show: [id]}` —
//!   record the choice; move the items now when the client cannot be holding
//!   them (a parked alt, or the game closed), else at the game's next full
//!   inventory fetch ([`reconcile_on_fetch`]).
//!
//! `X-Import-Token` gated, and every query filters by the web-derived `userId`,
//! as the supporter agents do (same [`load_for`] / [`write_for`]).
//!
//! REVERT SWITCH: `HIDDEN_ITEMS=0` in the arena env. Every hidden item then
//! returns to the backpack at the character's next full inventory fetch; the
//! choices are kept, so switching it back on hides the same items again.

use std::{collections::HashSet, sync::Arc};

use actix_web::{HttpRequest, HttpResponse, get, post, web};
use blades_lib::features::{
    gift_capacity,
    hidden_items::{self as rules, HiddenItems, MAX_REQUEST_ITEMS},
};
use blades_lib::user_data::{CompleteInventory, Item};
use diesel::{QueryableByName, sql_types::Uuid as SqlUuid};
use diesel_async::{AsyncPgConnection, RunQueryDsl, scoped_futures::ScopedFutureExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    ServerGlobal,
    admin::check_import_token,
    models::CharacterDbEntryShop,
    supporter_agents::{
        AgentError, game_open, in_tx, load_for, respond, template_name, template_type, write_for,
    },
};

/// Is the feature on? `HIDDEN_ITEMS` = `0`, `false` or `off` turns it off.
/// Read on every call, so a restart with the env changed is all it takes.
pub fn enabled() -> bool {
    enabled_from(std::env::var("HIDDEN_ITEMS").ok().as_deref())
}

fn enabled_from(v: Option<&str>) -> bool {
    !matches!(
        v.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("0" | "false" | "off" | "no")
    )
}

// ---------------------------------------------------------------------------
// The game's own full inventory fetch
// ---------------------------------------------------------------------------

#[derive(QueryableByName)]
struct HiddenRow {
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Jsonb>)]
    hidden: Option<Value>,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Jsonb>)]
    profiles: Option<Value>,
}

const READ_SQL: &str = "SELECT server_state->'hiddenItems' AS hidden, \
     \"character\"->'loadoutProfiles' AS profiles FROM characters WHERE id = $1";

/// Bring the live row's hidden items in line with the player's choice, inside
/// `get_inventory`'s transaction (the row is already locked), before the
/// inventory is served. A character that never used the feature costs one
/// indexed read. Only the `hiddenItems` key of `server_state` is written.
///
/// Never fails the fetch over this: an unreadable value is logged and the
/// inventory served as it stands.
pub(crate) async fn reconcile_on_fetch(
    conn: &mut AsyncPgConnection,
    character_id: Uuid,
    inventory: &mut CompleteInventory,
) -> Result<(), diesel::result::Error> {
    reconcile_on_fetch_with(conn, character_id, inventory, enabled()).await
}

async fn reconcile_on_fetch_with(
    conn: &mut AsyncPgConnection,
    character_id: Uuid,
    inventory: &mut CompleteInventory,
    feature_on: bool,
) -> Result<(), diesel::result::Error> {
    let row: Option<HiddenRow> = diesel::sql_query(READ_SQL)
        .bind::<SqlUuid, _>(character_id)
        .load(conn)
        .await?
        .into_iter()
        .next();
    let Some(HiddenRow {
        hidden: Some(raw),
        profiles,
    }) = row
    else {
        return Ok(());
    };
    let mut hidden: HiddenItems = match serde_json::from_value(raw) {
        Ok(h) => h,
        Err(e) => {
            log::warn!("[hidden-items] character {character_id}: unreadable hiddenItems ({e})");
            return Ok(());
        }
    };
    let profile_ids = rules::profile_item_ids(&profiles.unwrap_or(Value::Null));
    let moved = rules::reconcile(inventory, &mut hidden, &profile_ids, feature_on);
    if !moved.changed_state() {
        return Ok(());
    }
    write_hidden(conn, character_id, &hidden).await?;
    if moved.changed_inventory() {
        use crate::schema::characters;
        use diesel::{ExpressionMethods, QueryDsl};
        let wrapped = crate::json_db::JsonDbWrapper(inventory.clone());
        diesel::update(characters::table.filter(characters::id.eq(character_id)))
            .set(characters::inventory.eq(&wrapped))
            .execute(conn)
            .await?;
    }
    log::info!(
        "[hidden-items] character {character_id}: hid {}, returned {}, dropped {} choice(s), {} duplicate(s)",
        moved.hidden.len(),
        moved.shown.len(),
        moved.dropped.len(),
        moved.duplicates.len()
    );
    Ok(())
}

async fn write_hidden(
    conn: &mut AsyncPgConnection,
    character_id: Uuid,
    hidden: &HiddenItems,
) -> Result<(), diesel::result::Error> {
    if hidden.is_empty() {
        diesel::sql_query(
            "UPDATE characters SET server_state = server_state - 'hiddenItems' WHERE id = $1",
        )
        .bind::<SqlUuid, _>(character_id)
        .execute(conn)
        .await?;
    } else {
        let v = serde_json::to_value(hidden).expect("HiddenItems serialises");
        diesel::sql_query(
            "UPDATE characters SET server_state = jsonb_set(server_state, '{hiddenItems}', $2) \
             WHERE id = $1",
        )
        .bind::<SqlUuid, _>(character_id)
        .bind::<diesel::sql_types::Jsonb, _>(v)
        .execute(conn)
        .await?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// The website's view
// ---------------------------------------------------------------------------

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct PropWire {
    id: Uuid,
    tier: u64,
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
    /// Worn: cannot be hidden.
    equipped: bool,
    /// Named in a saved loadout profile: cannot be hidden.
    in_loadout: bool,
    /// Taken out of the client's inventory right now.
    hidden: bool,
    /// The player's choice: hidden.
    wanted: bool,
    /// Choice and state differ: it moves at the next login.
    pending: bool,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct CharacterWire {
    id: Uuid,
    name: String,
    level: u64,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StateResponse {
    enabled: bool,
    alt_uuid: Option<Uuid>,
    character: CharacterWire,
    /// `Some(reason)` while the game may be running: choices then wait for the
    /// next login.
    game_open: Option<String>,
    items: Vec<ItemWire>,
    /// Gear the client counts against the backpack now.
    backpack_used: u64,
    backpack_capacity: u64,
    hidden_count: usize,
}

fn item_wire(
    globals: &ServerGlobal,
    id: Uuid,
    item: &Item,
    equipped: bool,
    in_loadout: bool,
    hidden: &HiddenItems,
) -> ItemWire {
    let is_hidden = hidden.stored.contains_key(&id);
    let wanted = hidden.wanted.contains(&id);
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
        equipped,
        in_loadout,
        hidden: is_hidden,
        wanted,
        pending: is_hidden != wanted,
    }
}

fn now_secs() -> i64 {
    crate::supporter_agents::now_ms() / 1000
}

fn build_state(
    globals: &ServerGlobal,
    entry: &CharacterDbEntryShop,
    alt_uuid: Option<Uuid>,
    game_open: Option<String>,
) -> StateResponse {
    let inv = &entry.inventory.0;
    let hidden = &entry.server_state.0.hidden_items;
    let profiles: HashSet<Uuid> = rules::profile_item_ids(&entry.character.0.loadout_profiles);
    let mut items: Vec<ItemWire> = inv
        .loadout
        .equipped_items
        .0
        .values()
        .map(|e| {
            item_wire(
                globals,
                e.id,
                &e.item,
                true,
                profiles.contains(&e.id),
                hidden,
            )
        })
        .collect();
    items.extend(
        inv.backpack
            .items
            .0
            .iter()
            .map(|(id, it)| item_wire(globals, *id, it, false, profiles.contains(id), hidden)),
    );
    items.extend(
        hidden
            .stored
            .iter()
            .map(|(id, it)| item_wire(globals, *id, it, false, profiles.contains(id), hidden)),
    );
    items.sort_by(|a, b| {
        b.equipped
            .cmp(&a.equipped)
            .then_with(|| a.name.cmp(&b.name))
            .then(a.id.cmp(&b.id))
    });
    StateResponse {
        enabled: enabled(),
        alt_uuid,
        character: CharacterWire {
            id: entry.id,
            name: entry.character.0.name.clone(),
            level: entry.character.0.level as u64,
        },
        game_open,
        hidden_count: hidden.stored.len(),
        backpack_used: gift_capacity::backpack_used(inv),
        backpack_capacity: gift_capacity::backpack_capacity(&entry.character.0, now_secs()),
        items,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StateQuery {
    pub user_id: Uuid,
    #[serde(default)]
    pub alt_uuid: Option<Uuid>,
}

/// `GET /dev/v1/hidden-items/state` — read-only.
#[get("/blades.bgs.services/api/dev/v1/hidden-items/state")]
pub async fn get_hidden_items_state(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    query: web::Query<StateQuery>,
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
        Ok::<_, AgentError>(build_state(&globals, &entry, home.parked_alt(), open))
    }
    .await;
    respond(r)
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ChooseRequest {
    pub user_id: Uuid,
    #[serde(default)]
    pub alt_uuid: Option<Uuid>,
    #[serde(default)]
    pub hide: Vec<Uuid>,
    #[serde(default)]
    pub show: Vec<Uuid>,
}

/// The choice, inside the caller's transaction. `game_is_open` decides whether
/// the live character's items move now or at its next full inventory fetch; a
/// parked alt is not loaded in any client, so it always moves now.
pub(crate) async fn choose_core(
    conn: &mut AsyncPgConnection,
    globals: &ServerGlobal,
    req: &ChooseRequest,
    game_is_open: Option<String>,
    feature_on: bool,
) -> Result<StateResponse, AgentError> {
    if req.hide.len() + req.show.len() > MAX_REQUEST_ITEMS {
        return Err(AgentError::BadRequest("too many items"));
    }
    if !feature_on && !req.hide.is_empty() {
        return Err(AgentError::Refused(json!({"reason": "disabled"})));
    }
    let (mut entry, home) = load_for(conn, req.user_id, None, req.alt_uuid, true).await?;
    let profiles = rules::profile_item_ids(&entry.character.0.loadout_profiles);
    let inv = entry.inventory.0.clone();
    if let Err(refused) = rules::choose(
        &inv,
        &mut entry.server_state.0.hidden_items,
        &profiles,
        &req.hide,
        &req.show,
    ) {
        let items: Vec<Value> = refused
            .iter()
            .map(|(id, why)| json!({"id": id, "why": why}))
            .collect();
        return Err(AgentError::Refused(
            json!({"reason": "notHideable", "items": items}),
        ));
    }
    let move_now = home.parked_alt().is_some() || game_is_open.is_none();
    if move_now {
        let moved = rules::reconcile(
            &mut entry.inventory.0,
            &mut entry.server_state.0.hidden_items,
            &profiles,
            feature_on,
        );
        log::info!(
            "[hidden-items] user {} alt {:?}: hid {}, returned {}",
            req.user_id,
            home.parked_alt(),
            moved.hidden.len(),
            moved.shown.len()
        );
    }
    let alt = home.parked_alt();
    let state = build_state(
        globals,
        &entry,
        alt,
        if alt.is_some() { None } else { game_is_open },
    );
    write_for(conn, entry, home).await?;
    Ok(state)
}

/// `POST /dev/v1/hidden-items` — hide and/or show items.
#[post("/blades.bgs.services/api/dev/v1/hidden-items")]
pub async fn post_hidden_items(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    body: Result<web::Json<ChooseRequest>, actix_web::Error>,
) -> HttpResponse {
    if let Err(e) = check_import_token(&app_state, &req) {
        return actix_web::ResponseError::error_response(&e);
    }
    let body = match body {
        Ok(b) => b.into_inner(),
        Err(e) => {
            return HttpResponse::BadRequest()
                .json(json!({"error": "bad-request", "detail": e.to_string()}));
        }
    };
    let globals = app_state.get_ref().clone();
    let open = game_open(&globals.session_store, body.user_id).await;
    let g = globals.clone();
    respond(
        in_tx(&globals, move |conn| {
            async move { choose_core(conn, &g, &body, open, enabled()).await }.scope_boxed()
        })
        .await,
    )
}

#[cfg(test)]
mod tests;
