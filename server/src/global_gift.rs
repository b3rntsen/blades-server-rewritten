//! Global gifts — `GET /…/globalgifts`, `GET /…/globalgifts/{id}`,
//! `POST /…/globalgifts/{id}` (claim).
//!
//! Bethesda hands out time-windowed gifts (e.g. the captured "Sunset Gift" =
//! 50000 Gems + 1000 Sigil, claim limit 1). The gift catalogue is capture-derived
//! ([`crate::static_loader`] → `gifts.json`); per-character claim counts live in
//! `server_state.gift_claims`. The reward/window/limit logic is the pure
//! [`blades_lib::features::gifts`] layer; this handler only does IO.

use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use actix_web::{
    get,
    http::StatusCode,
    post,
    web::{self, Json},
};
use blades_lib::economy::{RewardGrant, apply_reward, grant_chest};
use blades_lib::features::{
    chests, december_2026, gift_capacity,
    gifts::{self, GiftError},
};
use blades_lib::static_data::GiftDef;
use blades_lib::user_data::{CompleteInventoryUpdate, CompleteWallet, InventoryChangeTracker};
use diesel::{ExpressionMethods, OptionalExtension, QueryDsl, SelectableHelper};
use diesel_async::{AsyncConnection, RunQueryDsl, scoped_futures::ScopedFutureExt};
use serde::Serialize;
use uuid::Uuid;

use crate::{
    BladeApiError, ServerGlobal,
    arena::{arena_fight_gift, arena_gift_bundle, season_rewards, season_store},
    models::{CharacterDbEntryEconomy, CharacterDbEntryServerState},
    session::SessionLookedUpMaybe,
    util::get_only_single_character_and_check_permission,
};

/// Open the chests a season gift carries into `reward` itself, as retail did.
///
/// Report #335: season award rows build their chests with level 0, and this used
/// to roll them at that level — so a level-100 character's Gold chest paid what
/// retail paid for a level 1-3 Gold chest (1,716-4,655 gold and Iron gear instead
/// of 8,000-9,700 gold and Ebony). A level-0 chest takes the claimant's level.
fn open_season_chests(
    reward: &mut RewardGrant,
    tables: &chests::ChestLootTables,
    character_level: u64,
    owned: &std::collections::HashSet<Uuid>,
    key_prefix: &str,
    autosell: Option<&blades_lib::features::chest_autosell::ChestAutosell<'_>>,
) {
    let season_chests = std::mem::take(&mut reward.chests);
    let opener_level = i64::try_from(character_level).unwrap_or(i64::MAX);
    // From level 45, at the level-100 character's level (#398, #432).
    let character_level =
        blades_lib::features::loot_level::effective_loot_level_u64(character_level);
    for (index, chest) in season_chests.into_iter().enumerate() {
        let level = if chest.level == 0 {
            character_level
        } else {
            chest.level
        };
        let key = format!("{key_prefix}:{}:{index}", chest.tier);
        if let Some(mut loot) = chests::roll_loot(tables, chest.tier as i64, level, &key, owned) {
            // A Silver, Gold, Elder or Legendary chest's soul gems at 45-100
            // (owner-approved deviation from retail, #421, #429).
            blades_lib::features::chest_soul_gems::pay_chest_soul_gems(
                &mut loot.stackable_items,
                chest.tier as u64,
                opener_level,
                blades_lib::features::beginner_economy::key_seed(&key),
            );
            // Levels 45-100 (HauDrauf, #438).
            blades_lib::features::high_level_materials::pay_chest(
                &mut loot.stackable_items,
                chest.tier as u64,
                opener_level,
                blades_lib::features::beginner_economy::key_seed(&key) ^ 0x0438,
            );
            for item in &mut loot.items {
                item.id = Uuid::new_v4();
            }
            // "Auto-sell gear from chests" (#882): this chest's loot only, never
            // the gift's own items already in `reward`.
            crate::chest_autosell::apply(autosell, &mut loot, &format!("season chest {key}"));
            season_rewards::merge_reward(reward, loot);
        }
    }
}

/// The alt occupying a live character row (`None` for a row from before alts
/// were tracked, or no such row).
async fn live_alt(
    conn: &mut diesel_async::AsyncPgConnection,
    character_id: Uuid,
) -> Result<Option<Uuid>, BladeApiError> {
    use crate::schema::characters::dsl as c;
    Ok(c::characters
        .filter(c::id.eq(character_id))
        .select(c::source_alt_uuid)
        .first::<Option<Uuid>>(conn)
        .await
        .optional()?
        .flatten())
}

/// Out-of-band service id for gift error envelopes (not a real Blades id).
const GIFT_SERVICE_ID: u64 = 9003;

/// The arena weapon gift `gift_id` of this character, if it is one (owner-approved
/// #390/#391). A failed lookup — the table not yet migrated, say — reads as "not
/// one of these", so every other kind of gift keeps working.
async fn arena_weapon_gift(
    conn: &mut diesel_async::AsyncPgConnection,
    gift_id: Uuid,
    character_id: Uuid,
) -> Option<arena_fight_gift::FightGiftRow> {
    match arena_fight_gift::find(conn, gift_id, character_id, false).await {
        Ok(row) => row,
        Err(e) => {
            log::warn!("arena fight gift: lookup of {gift_id} failed; treating it as not one: {e}");
            None
        }
    }
}

/// Whether `gift_id` is an arena trophy-track gift of the alt playing
/// `character_id` now (HauDrauf #625). Routing only; a failed read is "no".
async fn trophy_gift_probe(
    conn: &mut diesel_async::AsyncPgConnection,
    character_id: Uuid,
    gift_id: Uuid,
) -> bool {
    use crate::schema::characters::dsl as c;
    let key = gift_id.to_string();
    let state: Option<serde_json::Value> = c::characters
        .filter(c::id.eq(character_id))
        .select(c::server_state)
        .first(conn)
        .await
        .optional()
        .unwrap_or(None);
    state
        .as_ref()
        .and_then(|s| s.get("arenaTrophyGifts"))
        .and_then(|g| g.get(&key))
        .is_some()
}

fn gift_store_err(e: anyhow::Error) -> BladeApiError {
    log::error!("arena fight gift: {e}");
    BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, GIFT_SERVICE_ID, 4)
}

fn map_gift_err(e: GiftError) -> BladeApiError {
    match e {
        GiftError::NotFound => BladeApiError::new(StatusCode::NOT_FOUND, GIFT_SERVICE_ID, 1),
        GiftError::NotActive => BladeApiError::new(StatusCode::BAD_REQUEST, GIFT_SERVICE_ID, 2),
        GiftError::LimitReached => BladeApiError::new(StatusCode::CONFLICT, GIFT_SERVICE_ID, 3),
    }
}

/// Hold back the gear of a claim that does not fit under the gift's backpack
/// rule, filing it on the character. A gift without a rule is untouched.
/// Returns how many pieces were held back.
fn cap_claimed_gear(
    reward: &mut RewardGrant,
    gift_id: Uuid,
    entry: &mut CharacterDbEntryEconomy,
    now: i64,
) -> u64 {
    let Some(rule) = gift_capacity::rule_for(gift_id) else {
        return 0;
    };
    gift_capacity::cap_gift_gear(
        reward,
        rule,
        gift_id,
        &entry.character.0,
        &entry.inventory.0,
        &mut entry.server_state.0.deferred_gift_gear,
        now,
    )
}

/// Hold back the gear of an arena event gift (tracker #526) that does not fit
/// under the event's backpack rule, filing it on the character to be paid from
/// the end of the event. The every-25th-fight weapon carries no rule and is
/// untouched. Returns how many pieces were held back.
fn cap_event_gear(
    reward: &mut RewardGrant,
    gift: &arena_fight_gift::FightGiftRow,
    entry: &mut CharacterDbEntryEconomy,
    now: i64,
) -> u64 {
    let Some(rule) = event_gear_rule(gift) else {
        return 0;
    };
    gift_capacity::cap_gift_gear(
        reward,
        rule,
        gift.id,
        &entry.character.0,
        &entry.inventory.0,
        &mut entry.server_state.0.deferred_gift_gear,
        now,
    )
}

/// An artifact is unique (#705): drop from `reward` every artifact the character
/// already holds (backpack, loadout, or in a craft job) and every second copy the
/// reward itself names, before it is applied and echoed. Each drop is logged, so an
/// "I claimed it and got nothing" report can be traced. A reward left with nothing
/// at all is refused rather than claimed as an empty `{}`.
fn strip_artifacts_logged(
    reward: &mut RewardGrant,
    inventory: &blades_lib::user_data::CompleteInventory,
    state: &blades_lib::server_state::ServerState,
    character_id: Uuid,
    source: &str,
) -> Result<(), BladeApiError> {
    let held = blades_lib::economy::held_item_templates(inventory, state);
    let removed = blades_lib::economy::strip_duplicate_artifacts(reward, &held);
    for template in &removed {
        log::info!(
            "[artifacts] character {character_id}: dropped a second copy of artifact {template} from the {source} (#705)"
        );
    }
    if !removed.is_empty() && reward.is_empty() {
        return Err(map_gift_err(GiftError::NotFound));
    }
    Ok(())
}

/// The backpack rule an arena gift carries: an event gift's (tracker #526), and
/// none for the every-25th-fight weapon. One lookup for the claim and the view.
fn event_gear_rule(gift: &arena_fight_gift::FightGiftRow) -> Option<gift_capacity::GearCapRule> {
    gift.event().map(|(event, _)| event.gear_rule())
}

/// The character's economy row (character, inventory, server state), unlocked:
/// for a view, never for a write.
async fn economy_entry(
    conn: &mut diesel_async::AsyncPgConnection,
    character_id: Uuid,
) -> Option<CharacterDbEntryEconomy> {
    use crate::schema::characters;
    characters::table
        .filter(characters::id.eq(character_id))
        .select(CharacterDbEntryEconomy::as_select())
        .first(conn)
        .await
        .optional()
        .ok()
        .flatten()
}

/// A gift with a backpack rule as its claim would pay it right now
/// ([`gift_capacity::claimable_view`]), or `None` when that lists nothing the
/// client would accept.
fn view_under_rule(
    def: &GiftDef,
    rule: gift_capacity::GearCapRule,
    entry: &CharacterDbEntryEconomy,
    globals: &ServerGlobal,
    now: i64,
) -> Option<GiftDef> {
    view_under_rule_with(
        def,
        rule,
        entry,
        &globals.game_data.items_template,
        &globals.repair_data,
        now,
    )
}

fn view_under_rule_with(
    def: &GiftDef,
    rule: gift_capacity::GearCapRule,
    entry: &CharacterDbEntryEconomy,
    items: &std::collections::HashMap<Uuid, blades_lib::game_data::GameDataItem>,
    repair_data: &blades_lib::features::repair::RepairData,
    now: i64,
) -> Option<GiftDef> {
    let view = gift_capacity::claimable_view(
        def,
        rule,
        &entry.character.0,
        &entry.inventory.0,
        items,
        repair_data,
        now,
    );
    gift_capacity::lists_anything(&view).then_some(view)
}

/// What the GET view of an unclaimed-or-claimed arena gift lists, or `None`
/// when it must not be offered at all.
///
/// The client's reward screen lists THIS, not the claim's response (tracker
/// #526/#651), so an event gift's view lists only the gear its claim would
/// hand over now; the rest is still filed by the claim and paid later by the
/// deferred-gear banner. An event gift with no room for any of it lists
/// nothing, which the client refuses — so it is `None`, and the announcements
/// feed does not advertise it until there is room.
///
/// A claimed gift, or the every-25th weapon (no rule), is the gift as it is.
/// `economy` is needed only for an unclaimed event gift; without it the gift
/// is shown whole, as before.
fn arena_gift_view(
    gift: &arena_fight_gift::FightGiftRow,
    economy: Option<&CharacterDbEntryEconomy>,
    globals: &ServerGlobal,
    now: i64,
) -> Option<GiftDef> {
    arena_gift_view_with(
        gift,
        economy,
        &globals.game_data.items_template,
        &globals.repair_data,
        now,
    )
}

fn arena_gift_view_with(
    gift: &arena_fight_gift::FightGiftRow,
    economy: Option<&CharacterDbEntryEconomy>,
    items: &std::collections::HashMap<Uuid, blades_lib::game_data::GameDataItem>,
    repair_data: &blades_lib::features::repair::RepairData,
    now: i64,
) -> Option<GiftDef> {
    let def = gift.gift_def()?;
    match (event_gear_rule(gift), economy) {
        (Some(rule), Some(entry)) if gift.granted_at.is_none() => {
            view_under_rule_with(&def, rule, entry, items, repair_data, now)
        }
        _ => Some(def),
    }
}

/// The economy row an arena gift view needs, read only when one of `gifts` is
/// an unclaimed event gift.
async fn economy_for_arena_gifts(
    conn: &mut diesel_async::AsyncPgConnection,
    character_id: Uuid,
    gifts: &[arena_fight_gift::FightGiftRow],
) -> Option<CharacterDbEntryEconomy> {
    if gifts
        .iter()
        .any(|g| g.granted_at.is_none() && event_gear_rule(g).is_some())
    {
        economy_entry(conn, character_id).await
    } else {
        None
    }
}

/// The pending arena gifts of the alt playing now as one claim of them would
/// pay them right now (tracker #658), computed on a copy of the character.
/// `None` only when the character row cannot be read.
pub(crate) async fn arena_bundle_preview(
    conn: &mut diesel_async::AsyncPgConnection,
    character_id: Uuid,
    pending: Vec<arena_fight_gift::FightGiftRow>,
    globals: &ServerGlobal,
) -> Option<arena_gift_bundle::Walk> {
    let entry = economy_entry(conn, character_id).await?;
    Some(arena_gift_bundle::preview(
        pending,
        &entry,
        &globals.game_data.items_template,
        &globals.repair_data,
        now_secs(),
    ))
}

/// The arena-gift bundle `gift_id` of this character (tracker #658), with its
/// claim count: the pending bundle it names now (0), or a claimed one (1).
/// `None` when `gift_id` is neither. A failed read is "neither", so every other
/// kind of gift keeps working. Claimed bundles are looked for only when
/// `maybe_claimed` (the id is in the character's claims, or that is unknown).
async fn arena_bundle_view(
    conn: &mut diesel_async::AsyncPgConnection,
    character_id: Uuid,
    gift_id: Uuid,
    maybe_claimed: bool,
    globals: &ServerGlobal,
) -> Option<(GiftDef, u64)> {
    let pending = arena_fight_gift::pending_for_live_alt(conn, character_id)
        .await
        .ok()?;
    if pending.len() > 1 {
        let walk = arena_bundle_preview(conn, character_id, pending, globals).await?;
        if walk.rows.len() > 1 && walk.advertised_id() == Some(gift_id) {
            return Some((walk.gift_def(gift_id), 0));
        }
    }
    if !maybe_claimed {
        return None;
    }
    let granted = arena_fight_gift::granted_in_bundles(conn, character_id)
        .await
        .ok()?;
    let alt = live_alt(conn, character_id).await.ok()?;
    let granted: Vec<_> = granted
        .into_iter()
        .filter(|g| season_store::award_belongs_to_alt(g.source_alt_uuid, alt))
        .collect();
    arena_gift_bundle::claimed_bundle(&granted, gift_id).map(|def| (def, 1))
}

/// Claim the arena-gift bundle `gift_id` (tracker #658), inside the caller's
/// transaction: grant every row it names, pay them together, and record the
/// claim under the bundle's id and each row's.
///
/// The rows are locked before the character, as the single claim locks its
/// row, and re-read: a row claimed meanwhile — singly, or by a racing claim of
/// this same bundle — has dropped out, so the set no longer hashes to
/// `gift_id` and nothing is paid. A bundle already claimed answers as a
/// claimed gift does.
async fn claim_arena_bundle(
    conn: &mut diesel_async::AsyncPgConnection,
    character_id: Uuid,
    user_id: Uuid,
    gift_id: Uuid,
    items: &std::collections::HashMap<Uuid, blades_lib::game_data::GameDataItem>,
    repair_data: &blades_lib::features::repair::RepairData,
    now: i64,
) -> Result<GiftClaimResponse, BladeApiError> {
    let pending = arena_fight_gift::pending_for_live_alt_locked(conn, character_id)
        .await
        .map_err(gift_store_err)?;
    let mut entry = {
        use crate::schema::characters;
        characters::table
            .filter(characters::id.eq(character_id))
            .filter(characters::user_id.eq(user_id))
            .select(CharacterDbEntryEconomy::as_select())
            .for_no_key_update()
            .first(conn)
            .await
            .map_err(|_| BladeApiError::new(StatusCode::NOT_FOUND, 20000, 2))?
    };
    if entry.server_state.0.gift_claims.contains_key(&gift_id) {
        return Err(map_gift_err(GiftError::LimitReached));
    }
    // Read with the character row locked, so it cannot change.
    let alt = live_alt(conn, character_id).await?;
    let pending: Vec<_> = pending
        .into_iter()
        .filter(|g| season_store::award_belongs_to_alt(g.source_alt_uuid, alt))
        .collect();
    let mut tracker = InventoryChangeTracker::default();
    let walk = arena_gift_bundle::walk(
        pending,
        &mut entry,
        items,
        repair_data,
        Uuid::new_v4,
        &mut tracker,
        now,
    );
    if walk.rows.len() < 2 || arena_gift_bundle::bundle_id(&walk.row_ids()) != gift_id {
        // Not (or no longer) this bundle. The walk only touched the row in
        // memory; returning an error rolls the transaction back.
        return Err(map_gift_err(GiftError::NotFound));
    }
    for row in &walk.rows {
        if !arena_fight_gift::mark_granted(conn, row.id, now)
            .await
            .map_err(gift_store_err)?
        {
            return Err(BladeApiError::new(StatusCode::CONFLICT, GIFT_SERVICE_ID, 5));
        }
        entry.server_state.0.gift_claims.insert(row.id, 1);
    }
    entry.server_state.0.gift_claims.insert(gift_id, 1);
    if !walk.reward.stackable_items.is_empty() || !walk.reward.items.is_empty() {
        entry.inventory.0.backpack_version += 1;
    }
    let inventory = entry.inventory.0.generate_client_update(&tracker);
    let wallet = entry.wallet.0.clone();
    {
        use crate::schema::characters;
        diesel::update(characters::table.filter(characters::id.eq(entry.id)))
            .set(entry)
            .execute(conn)
            .await?;
    }
    log::info!(
        "arena gift bundle: {gift_id} ({} gifts: {:?}) claimed by character {character_id}; \
         {} piece(s) of gear held back for later",
        walk.rows.len(),
        walk.row_ids(),
        walk.held_back
    );
    Ok(GiftClaimResponse {
        reward: walk.reward,
        global_gift: ClaimedGiftInfo {
            global_gift_id: gift_id,
            claim_count: 1,
        },
        inventory,
        wallet,
    })
}

/// Take the owed gear that is due and fits off the character's file, as a
/// reward with fresh instance ids. Returns it with the count still owed.
/// The caller applies the reward; an empty one means nothing changed.
fn pay_deferred_gear(
    entry: &mut CharacterDbEntryEconomy,
    now: i64,
    repair_data: &blades_lib::features::repair::RepairData,
    mut new_item_id: impl FnMut() -> Uuid,
) -> (RewardGrant, u64) {
    let mut reward = gift_capacity::pay_deferred(
        &mut entry.server_state.0.deferred_gift_gear,
        &entry.character.0,
        &entry.inventory.0,
        now,
        repair_data,
    );
    for item in &mut reward.items {
        item.id = new_item_id();
    }
    let still_owed = gift_capacity::owed(&entry.server_state.0.deferred_gift_gear);
    (reward, still_owed)
}

/// The deferred-gear payout as this character would see it now, with how many
/// pieces they are owed in all. `None` when nothing is due or nothing fits —
/// and for a character that is owed nothing, without reading its inventory.
pub(crate) async fn deferred_payout(
    conn: &mut diesel_async::AsyncPgConnection,
    character_id: Uuid,
    now: i64,
) -> Option<(GiftDef, u64)> {
    use crate::schema::characters;
    let entry: CharacterDbEntryEconomy = characters::table
        .filter(characters::id.eq(character_id))
        .select(CharacterDbEntryEconomy::as_select())
        .first(conn)
        .await
        .optional()
        .ok()
        .flatten()?;
    let owed = &entry.server_state.0.deferred_gift_gear;
    let def = gift_capacity::payout_gift_def(owed, &entry.character.0, &entry.inventory.0, now)?;
    Some((def, gift_capacity::owed(owed)))
}

async fn deferred_payout_def(
    conn: &mut diesel_async::AsyncPgConnection,
    character_id: Uuid,
    now: i64,
) -> Option<GiftDef> {
    deferred_payout(conn, character_id, now)
        .await
        .map(|(def, _)| def)
}

/// A dialogue gift (an NPC's `GiftItemNode`) of one of the character's quests,
/// or `None`: [`blades_lib::features::dialogue_gifts`]. Its id is derived from
/// the quest, so this reads the character's quest ids (the same filter the
/// quest list uses). Only reached for an id no other gift claims. A failed read
/// is "no such gift".
async fn dialogue_gift(
    conn: &mut diesel_async::AsyncPgConnection,
    character_id: Uuid,
    gift_id: Uuid,
) -> Option<GiftDef> {
    use crate::schema::quests::dsl as q;
    let quests: Vec<Uuid> = q::quests
        .filter(q::character_id.eq(character_id))
        .select(q::id)
        .load(conn)
        .await
        .unwrap_or_default();
    blades_lib::features::dialogue_gifts::resolve(gift_id, &quests)
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ClaimedGift {
    global_gift_id: Uuid,
    claim_count: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ClaimedGiftsResponse {
    claimed_global_gifts: Vec<ClaimedGift>,
}

/// List the gifts this character has already claimed (and how many times).
#[get("/blades.bgs.services/api/game/v1/public/characters/{character_id}/globalgifts")]
pub async fn get_global_gifts(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<Uuid>,
) -> Result<Json<ClaimedGiftsResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let character_id = path.into_inner();
    let mut conn = app_state.db_pool.get().await.unwrap();

    let rows = {
        use crate::schema::characters::dsl::*;
        characters
            .filter(id.eq(character_id))
            .select(CharacterDbEntryServerState::as_select())
            .load(&mut conn)
            .await
            .unwrap()
    };
    let entry = get_only_single_character_and_check_permission(rows, &session.session)?;

    let claimed_global_gifts = entry
        .server_state
        .0
        .gift_claims
        .iter()
        .map(|(global_gift_id, claim_count)| ClaimedGift {
            global_gift_id: *global_gift_id,
            claim_count: *claim_count,
        })
        .collect();
    Ok(Json(ClaimedGiftsResponse {
        claimed_global_gifts,
    }))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GiftView {
    global_gift_id: Uuid,
    claim_count: u64,
    global_gift_override: GiftDef,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GiftViewResponse {
    global_gift: GiftView,
}

/// View a single gift definition + this character's claim count.
///
/// An unclaimed gift never lists an artifact the character already holds (#705):
/// the client celebrates the GET view (`GetGiftItems` reads `_giftOverrides`), so
/// listing a copy the claim will not hand over shows a reward that never lands. A
/// gift left listing nothing is not offered at all, as a claim of it is refused.
#[get("/blades.bgs.services/api/game/v1/public/characters/{character_id}/globalgifts/{gift_id}")]
pub async fn get_global_gift(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<(Uuid, Uuid)>,
) -> Result<Json<GiftViewResponse>, BladeApiError> {
    let (character_id, gift_id) = path.into_inner();
    let mut view = global_gift_view(session, app_state.clone(), character_id, gift_id)
        .await?
        .into_inner();
    let def = &mut view.global_gift.global_gift_override;
    if view.global_gift.claim_count < def.claim_count_limit.max(1) {
        let mut conn = app_state.db_pool.get().await.unwrap();
        if let Some(entry) = economy_entry(&mut conn, character_id).await {
            if !strip_gift_view_artifacts(def, &entry) {
                return Err(map_gift_err(GiftError::NotFound));
            }
        }
    }
    Ok(Json(view))
}

/// Drop held artifacts (and a second copy) from an unclaimed gift's view (#705).
/// `false` when the gift then lists nothing it listed something before.
fn strip_gift_view_artifacts(def: &mut GiftDef, entry: &CharacterDbEntryEconomy) -> bool {
    let held = blades_lib::economy::held_item_templates(&entry.inventory.0, &entry.server_state.0);
    let removed = blades_lib::economy::strip_duplicate_artifacts_from_gift(def, &held);
    removed.is_empty() || gift_capacity::lists_anything(def)
}

async fn global_gift_view(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    character_id: Uuid,
    gift_id: Uuid,
) -> Result<Json<GiftViewResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;

    let mut conn = app_state.db_pool.get().await.unwrap();
    let rows = {
        use crate::schema::characters::dsl::*;
        characters
            .filter(id.eq(character_id))
            .select(CharacterDbEntryServerState::as_select())
            .load(&mut conn)
            .await
            .unwrap()
    };
    let entry = get_only_single_character_and_check_permission(rows, &session.session)?;

    // A closed Arena season is its own per-character global gift, exactly as
    // in retail. The award rows were frozen at close and the unique index makes
    // this a bounded lookup of at most three rows; no character-table scan and
    // no bulk grant is involved.
    use crate::schema::arena_seasons::dsl as s;
    let season: Option<season_store::SeasonRow> = s::arena_seasons
        .filter(s::id.eq(gift_id))
        .filter(s::status.eq("ended"))
        .select(season_store::SeasonRow::as_select())
        .first(&mut conn)
        .await
        .optional()?;
    if let Some(season) = season {
        use crate::schema::arena_season_awards::dsl as a;
        let alt = live_alt(&mut conn, character_id).await?;
        let awards: Vec<season_store::AwardClaimRow> = a::arena_season_awards
            .filter(a::season_id.eq(gift_id))
            .filter(a::character_id.eq(character_id))
            .select(season_store::AwardClaimRow::as_select())
            .load(&mut conn)
            .await?
            .into_iter()
            // Only the awards of the alt playing now (owner decision 2026-10-10).
            .filter(|award| season_store::award_belongs_to_alt(award.source_alt_uuid, alt))
            .collect();
        if awards.is_empty() {
            return Err(map_gift_err(GiftError::NotFound));
        }
        let claim_count = u64::from(awards.iter().all(|award| award.granted_at.is_some()));
        let def = season_rewards::gift_for_awards(
            gift_id,
            season.number,
            awards
                .iter()
                // A recovery batch may already have granted one row. Keep the
                // remaining gift honest instead of displaying that row twice.
                .filter(|award| award.granted_at.is_none())
                .map(|award| (award.kind.as_str(), award.tier.as_str(), &award.payload)),
        )
        .or_else(|| {
            // A claimed gift can still be queried directly by the client. It
            // expects the definition alongside claimCount=1 in that case.
            (claim_count == 1).then(|| {
                season_rewards::gift_for_awards(
                    gift_id,
                    season.number,
                    awards
                        .iter()
                        .map(|award| (award.kind.as_str(), award.tier.as_str(), &award.payload)),
                )
            })?
        })
        .ok_or_else(|| map_gift_err(GiftError::NotFound))?;
        return Ok(Json(GiftViewResponse {
            global_gift: GiftView {
                global_gift_id: gift_id,
                claim_count,
                global_gift_override: def.for_client(),
            },
        }));
    }

    // An arena trophy-track town gift (HauDrauf #625): held in the live alt's own
    // server state, so another alt never sees it.
    if let Some(trophy_gift) = entry.server_state.0.arena_trophy_gifts.get(&gift_id) {
        let def = crate::arena::trophy_track::gift_def(
            gift_id,
            trophy_gift.season_id,
            &app_state.static_data.global_shop_grants,
        )
        .ok_or_else(|| map_gift_err(GiftError::NotFound))?;
        return Ok(Json(GiftViewResponse {
            global_gift: GiftView {
                global_gift_id: gift_id,
                claim_count: u64::from(crate::arena::trophy_track::is_claimed(
                    &entry.server_state.0,
                    &gift_id,
                )),
                global_gift_override: def.for_client(),
            },
        }));
    }

    // An arena weapon gift (owner-approved #390/#391): one weapon, offered only
    // to the alt that fought the milestone fight, like a season award.
    if let Some(gift) = arena_weapon_gift(&mut conn, gift_id, character_id).await {
        let alt = live_alt(&mut conn, character_id).await?;
        if !season_store::award_belongs_to_alt(gift.source_alt_uuid, alt) {
            return Err(map_gift_err(GiftError::NotFound));
        }
        let economy =
            economy_for_arena_gifts(&mut conn, character_id, std::slice::from_ref(&gift)).await;
        let def = arena_gift_view(&gift, economy.as_ref(), &app_state, now_secs())
            .ok_or_else(|| map_gift_err(GiftError::NotFound))?;
        return Ok(Json(GiftViewResponse {
            global_gift: GiftView {
                global_gift_id: gift_id,
                claim_count: gift.claim_count(),
                global_gift_override: def.for_client(),
            },
        }));
    }

    // Every pending arena gift as one (tracker #658): the bundle the feed
    // advertises now, or one already claimed. Its list is what its claim pays.
    if gift_id != gift_capacity::DEFERRED_GEAR_GIFT_ID {
        if let Some((def, claim_count)) = arena_bundle_view(
            &mut conn,
            character_id,
            gift_id,
            entry.server_state.0.gift_claims.contains_key(&gift_id),
            &app_state,
        )
        .await
        {
            return Ok(Json(GiftViewResponse {
                global_gift: GiftView {
                    global_gift_id: gift_id,
                    claim_count,
                    global_gift_override: def.for_client(),
                },
            }));
        }
    }

    // The deferred-gear payout (tracker #499): one fixed id, its contents this
    // character's own — the owed pieces that are due and fit right now.
    if gift_id == gift_capacity::DEFERRED_GEAR_GIFT_ID {
        let now = crate::december::clock_for(&mut conn, character_id, now_secs()).await;
        let def = deferred_payout_def(&mut conn, character_id, now)
            .await
            .ok_or_else(|| map_gift_err(GiftError::NotFound))?;
        return Ok(Json(GiftViewResponse {
            global_gift: GiftView {
                global_gift_id: gift_id,
                // Never counted as claimed: a payout that left pieces owed must
                // stay claimable for the next time there is room.
                claim_count: 0,
                global_gift_override: def.for_client(),
            },
        }));
    }

    // A make-up door (tracker #499, owner 2026-12-26): the door's contents as
    // in force, minus the gear (filed for the held-back-gear payout by the
    // claim). Served to a character whose account is owed it, or that claimed it.
    if let Some(day) = december_2026::makeup_day(gift_id) {
        let claim_count = entry
            .server_state
            .0
            .gift_claims
            .get(&gift_id)
            .copied()
            .unwrap_or(0);
        if claim_count == 0 {
            let door_claimed = entry
                .server_state
                .0
                .gift_claims
                .contains_key(&december_2026::door_gift_id(day));
            if door_claimed
                || !crate::december::makeup_owed(&mut conn, character_id, day)
                    .await
                    .unwrap_or(false)
            {
                return Err(map_gift_err(GiftError::NotFound));
            }
        }
        let door = crate::free_for_all::effective_gift(
            &app_state,
            &mut conn,
            december_2026::door_gift_id(day),
        )
        .await
        .ok_or_else(|| map_gift_err(GiftError::NotFound))?;
        let def = december_2026::makeup_def(day, &door, &app_state.game_data.items_template);
        return Ok(Json(GiftViewResponse {
            global_gift: GiftView {
                global_gift_id: gift_id,
                claim_count,
                global_gift_override: def.for_client(),
            },
        }));
    }

    // Database first, static catalogue second. Reading `static_data.gifts`
    // directly would serve the payload this process booted with, and would miss
    // every gift created at runtime — a Free for All opened today would not
    // exist at all until the next restart.
    let def = match crate::free_for_all::effective_gift(&app_state, &mut conn, gift_id).await {
        Some(def) => def,
        None => dialogue_gift(&mut conn, character_id, gift_id)
            .await
            .ok_or_else(|| map_gift_err(GiftError::NotFound))?,
    };
    let claim_count = entry
        .server_state
        .0
        .gift_claims
        .get(&gift_id)
        .copied()
        .unwrap_or(0);

    // A gift outside its window is not a live gift, and is never served as one
    // to a character that has not claimed it (tracker #651). Retail's expired
    // Sunset Gift (50,000 gems, 1,000 sigils) was served here on every feed
    // refresh, and the client's single pending-gift field let that view land on
    // another gift's reward screen. Same answer as an unknown id. A claimed
    // gift keeps its view, as a claimed season gift does. Calendar doors run on
    // the calendar clock, as their claim does.
    let now = if blades_lib::features::december_2026::door(gift_id).is_some() {
        crate::december::clock_for(&mut conn, character_id, now_secs()).await
    } else {
        now_secs()
    };
    if claim_count == 0 && !gifts::is_open(&def, now) {
        return Err(map_gift_err(GiftError::NotFound));
    }

    // A gift with a backpack rule (the calendar's armour doors) lists only the
    // gear its claim would hand over now, for the same reason as an arena event
    // gift. Should that list nothing, the gift is shown whole rather than made
    // unclaimable: a door closes at midnight, and its claim still files every
    // piece for the later payout.
    let def = match gift_capacity::rule_for(gift_id) {
        Some(rule) if claim_count < def.claim_count_limit => {
            match economy_entry(&mut conn, character_id).await {
                Some(entry) => view_under_rule(&def, rule, &entry, &app_state, now_secs()).unwrap_or(def),
                None => def,
            }
        }
        _ => def,
    };

    Ok(Json(GiftViewResponse {
        global_gift: GiftView {
            global_gift_id: gift_id,
            claim_count,
            global_gift_override: def.for_client(),
        },
    }))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ClaimedGiftInfo {
    global_gift_id: Uuid,
    claim_count: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GiftClaimResponse {
    reward: RewardGrant,
    global_gift: ClaimedGiftInfo,
    inventory: CompleteInventoryUpdate,
    /// `CompleteWallet` serializes as the bare `wallet` array of `{currencyId, balance}`.
    wallet: CompleteWallet,
}

/// Claim a gift: validate the window + per-character claim limit, grant the reward
/// (currencies credit the wallet, other templates grant stackables), bump the claim
/// count, and return the uniform `{reward, globalGift, inventory, wallet}` shape.
#[post("/blades.bgs.services/api/game/v1/public/characters/{character_id}/globalgifts/{gift_id}")]
pub async fn claim_global_gift(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<(Uuid, Uuid)>,
) -> Result<Json<GiftClaimResponse>, BladeApiError> {
    let session = session.get_session_or_error()?;
    let user_id = session.session.user_id;
    let (character_id, gift_id) = path.into_inner();

    let mut conn = app_state.db_pool.get().await.unwrap();
    // The December calendar's doors and its armour payout run on the calendar
    // clock: the real one, except for a rehearsing test character
    // (`crate::december`). Every other gift is on the real clock always.
    let real_now = now_secs();
    let calendar_door = blades_lib::features::december_2026::door(gift_id);
    let now = if calendar_door.is_some() || gift_id == gift_capacity::DEFERRED_GEAR_GIFT_ID {
        crate::december::clock_for(&mut conn, character_id, real_now).await
    } else {
        real_now
    };

    use crate::schema::arena_seasons::dsl as s;
    let season: Option<season_store::SeasonRow> = s::arena_seasons
        .filter(s::id.eq(gift_id))
        .filter(s::status.eq("ended"))
        .select(season_store::SeasonRow::as_select())
        .first(&mut conn)
        .await
        .optional()?;

    if let Some(season) = season {
        let globals = app_state.get_ref().clone();
        // "Auto-sell gear from chests" (#882), read outside the transaction.
        let autosell = crate::chest_autosell::enabled_for(&app_state.db_pool, user_id).await;
        return conn
            .transaction(move |mut conn| {
                async move {
                    // Lock awards before the character, matching the admin fallback
                    // grant's lock order so the two claim paths cannot deadlock.
                    use crate::schema::arena_season_awards::dsl as a;
                    // The alt claiming. A user's alts share this character id,
                    // so without this the alt live at claim time took every
                    // alt's placing (#348). Read without a lock to keep the
                    // awards-then-character lock order; re-checked once the
                    // character row is locked below.
                    let alt = live_alt(&mut conn, character_id).await?;
                    let awards: Vec<season_store::AwardClaimRow> = a::arena_season_awards
                        .filter(a::season_id.eq(gift_id))
                        .filter(a::character_id.eq(character_id))
                        .select(season_store::AwardClaimRow::as_select())
                        .for_update()
                        .load(&mut conn)
                        .await?
                        .into_iter()
                        .filter(|award| {
                            season_store::award_belongs_to_alt(award.source_alt_uuid, alt)
                        })
                        .collect();
                    if awards.is_empty() {
                        return Err(map_gift_err(GiftError::NotFound));
                    }
                    if awards.iter().all(|award| award.granted_at.is_some()) {
                        return Err(map_gift_err(GiftError::LimitReached));
                    }

                    // A season claim is atomic: a partially admin-granted season
                    // claims only its remaining rows, never duplicates an item.
                    let pending: Vec<_> = awards
                        .into_iter()
                        .filter(|award| award.granted_at.is_none())
                        .collect();
                    let mut reward = RewardGrant::default();
                    let mut recorded = Vec::with_capacity(pending.len());
                    for award in pending {
                        let mut individual = season_rewards::reward_for_award(
                            season.number,
                            &award.kind,
                            &award.tier,
                            &award.payload,
                            &globals.repair_data,
                        )
                        .ok_or_else(|| map_gift_err(GiftError::NotFound))?;
                        for item in &mut individual.items {
                            item.id = Uuid::new_v4();
                        }
                        season_rewards::merge_reward(&mut reward, individual.clone());
                        recorded.push((award, individual));
                    }

                    let mut entry = {
                        use crate::schema::characters;
                        characters::table
                            .filter(characters::id.eq(character_id))
                            .filter(characters::user_id.eq(user_id))
                            .select(CharacterDbEntryEconomy::as_select())
                            .for_no_key_update()
                            .first(&mut conn)
                            .await
                            .map_err(|_| BladeApiError::new(StatusCode::NOT_FOUND, 20000, 2))?
                    };
                    // An alt switch committed between the alt read above and this
                    // lock would pay one alt's placing to the other. Now that the
                    // row is locked the alt cannot change; refuse if it did.
                    if live_alt(&mut conn, character_id).await? != alt {
                        return Err(BladeApiError::new(StatusCode::CONFLICT, GIFT_SERVICE_ID, 6));
                    }

                    // Retail's season gift opens its Gold/Elder chest during claim;
                    // it does not leave a treasury chest. The chest is opened at the
                    // claiming character's level (#335) — season rows carry level 0.
                    open_season_chests(
                        &mut reward,
                        &globals.static_data.chest_loots,
                        entry.character.0.level as u64,
                        &blades_lib::economy::held_item_templates(
                            &entry.inventory.0,
                            &entry.server_state.0,
                        ),
                        // Per alt: two alts claiming one season must not roll the same chest.
                        &match alt {
                            Some(alt) => format!("arena-season:{gift_id}:{character_id}:{alt}"),
                            None => format!("arena-season:{gift_id}:{character_id}"),
                        },
                        crate::chest_autosell::seller(&globals, autosell).as_ref(),
                    );

                    // An artifact is unique (#705): drop a copy the character already holds
                    // before the reward is applied and echoed.
                    strip_artifacts_logged(
                        &mut reward,
                        &entry.inventory.0,
                        &entry.server_state.0,
                        character_id,
                        "arena season gift",
                    )?;
                    let mut tracker = InventoryChangeTracker::default();
                    apply_reward(
                        &reward,
                        &mut entry.wallet.0,
                        &mut entry.inventory.0,
                        &mut entry.character.0,
                        &mut tracker,
                    );
                    if !reward.stackable_items.is_empty() || !reward.items.is_empty() {
                        entry.inventory.0.backpack_version += 1;
                    }
                    entry.server_state.0.gift_claims.insert(gift_id, 1);

                    let claimed_at = now_secs();
                    for (award, individual) in recorded {
                        let mut payload = award.payload;
                        payload["granted"] = serde_json::Value::Bool(true);
                        payload["claimedVia"] = serde_json::Value::String("globalGift".into());
                        payload["reward"] = serde_json::to_value(individual).map_err(|_| {
                            BladeApiError::new(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                GIFT_SERVICE_ID,
                                4,
                            )
                        })?;
                        let changed = diesel::update(
                            a::arena_season_awards
                                .filter(a::id.eq(award.id))
                                .filter(a::granted_at.is_null()),
                        )
                        .set((a::payload.eq(payload), a::granted_at.eq(Some(claimed_at))))
                        .execute(&mut conn)
                        .await?;
                        if changed != 1 {
                            return Err(BladeApiError::new(
                                StatusCode::CONFLICT,
                                GIFT_SERVICE_ID,
                                5,
                            ));
                        }
                    }

                    let inventory = entry.inventory.0.generate_client_update(&tracker);
                    let wallet = entry.wallet.0.clone();
                    {
                        use crate::schema::characters;
                        diesel::update(characters::table.filter(characters::id.eq(entry.id)))
                            .set(entry)
                            .execute(&mut conn)
                            .await?;
                    }

                    Ok::<_, BladeApiError>(Json(GiftClaimResponse {
                        reward,
                        global_gift: ClaimedGiftInfo {
                            global_gift_id: gift_id,
                            claim_count: 1,
                        },
                        inventory,
                        wallet,
                    }))
                }
                .scope_boxed()
            })
            .await;
    }

    // An arena trophy-track town gift (HauDrauf #625). The unlocked probe only
    // routes; the character row is re-read under lock inside the transaction.
    if trophy_gift_probe(&mut conn, character_id, gift_id).await {
        let globals = app_state.get_ref().clone();
        return conn
            .transaction(move |mut conn| {
                async move {
                    let mut entry = {
                        use crate::schema::characters;
                        characters::table
                            .filter(characters::id.eq(character_id))
                            .filter(characters::user_id.eq(user_id))
                            .select(CharacterDbEntryEconomy::as_select())
                            .for_no_key_update()
                            .first(&mut conn)
                            .await
                            .map_err(|_| BladeApiError::new(StatusCode::NOT_FOUND, 20000, 2))?
                    };
                    let state = &entry.server_state.0;
                    let Some(gift) = state.arena_trophy_gifts.get(&gift_id).cloned() else {
                        return Err(map_gift_err(GiftError::NotFound));
                    };
                    if crate::arena::trophy_track::is_claimed(state, &gift_id) {
                        return Err(map_gift_err(GiftError::LimitReached));
                    }
                    let def = crate::arena::trophy_track::gift_def(gift_id, gift.season_id, &globals.static_data.global_shop_grants)
                        .ok_or_else(|| map_gift_err(GiftError::NotFound))?;
                    let mut reward = gifts::build_gift_reward(
                        &def,
                        &globals.game_data.items_template,
                        &globals.repair_data,
                    );
                    // An artifact is unique (#705): drop a copy the character already holds
                    // before the reward is applied and echoed.
                    strip_artifacts_logged(&mut reward, &entry.inventory.0, &entry.server_state.0, character_id, "arena trophy gift")?;
                    let mut tracker = InventoryChangeTracker::default();
                    apply_reward(
                        &reward,
                        &mut entry.wallet.0,
                        &mut entry.inventory.0,
                        &mut entry.character.0,
                        &mut tracker,
                    );
                    if !reward.stackable_items.is_empty() || !reward.items.is_empty() {
                        entry.inventory.0.backpack_version += 1;
                    }
                    entry.server_state.0.gift_claims.insert(gift_id, 1);

                    let inventory = entry.inventory.0.generate_client_update(&tracker);
                    let wallet = entry.wallet.0.clone();
                    {
                        use crate::schema::characters;
                        diesel::update(characters::table.filter(characters::id.eq(entry.id)))
                            .set(entry)
                            .execute(&mut conn)
                            .await?;
                    }
                    log::info!(
                        "arena trophy track: gift {gift_id} ({} cups, season {}) claimed by character {character_id}",
                        gift.threshold,
                        gift.season_id
                    );
                    Ok::<_, BladeApiError>(Json(GiftClaimResponse {
                        reward,
                        global_gift: ClaimedGiftInfo {
                            global_gift_id: gift_id,
                            claim_count: 1,
                        },
                        inventory,
                        wallet,
                    }))
                }
                .scope_boxed()
            })
            .await;
    }

    // An arena weapon gift (owner-approved #390/#391): one weapon instance, once,
    // to the alt that fought the milestone fight. The unlocked probe only routes;
    // the row is re-read under lock inside the transaction.
    if arena_weapon_gift(&mut conn, gift_id, character_id)
        .await
        .is_some()
    {
        let globals = app_state.get_ref().clone();
        return conn
            .transaction(move |mut conn| {
                async move {
                    // Gift row before the character, as season awards lock theirs.
                    let gift = arena_fight_gift::find(&mut conn, gift_id, character_id, true)
                        .await
                        .map_err(gift_store_err)?
                        .ok_or_else(|| map_gift_err(GiftError::NotFound))?;
                    if gift.granted_at.is_some() {
                        return Err(map_gift_err(GiftError::LimitReached));
                    }
                    let mut entry = {
                        use crate::schema::characters;
                        characters::table
                            .filter(characters::id.eq(character_id))
                            .filter(characters::user_id.eq(user_id))
                            .select(CharacterDbEntryEconomy::as_select())
                            .for_no_key_update()
                            .first(&mut conn)
                            .await
                            .map_err(|_| BladeApiError::new(StatusCode::NOT_FOUND, 20000, 2))?
                    };
                    // Read with the character row locked, so it cannot change.
                    let alt = live_alt(&mut conn, character_id).await?;
                    if !season_store::award_belongs_to_alt(gift.source_alt_uuid, alt) {
                        return Err(map_gift_err(GiftError::NotFound));
                    }
                    let def = gift.gift_def().ok_or_else(|| map_gift_err(GiftError::NotFound))?;
                    let mut reward = gifts::build_gift_reward(
                        &def,
                        &globals.game_data.items_template,
                        &globals.repair_data,
                    );
                    for item in &mut reward.items {
                        item.id = Uuid::new_v4();
                    }
                    // An artifact is unique (#705): drop a copy the character already holds
                    // before the reward is applied and echoed.
                    strip_artifacts_logged(&mut reward, &entry.inventory.0, &entry.server_state.0, character_id, "arena gift")?;
                    // An arena event's gift (tracker #526) carries the event's
                    // backpack rule: gear fills at most 95 % of the backpack and
                    // the rest is paid from the end of the event, as room allows.
                    let held_back = cap_event_gear(&mut reward, &gift, &mut entry, now);
                    if held_back > 0 {
                        log::info!(
                            "arena event gift: {gift_id} held back {held_back} piece(s) of gear for \
                             character {character_id} (backpack rule); paid later"
                        );
                    }
                    let mut tracker = InventoryChangeTracker::default();
                    apply_reward(
                        &reward,
                        &mut entry.wallet.0,
                        &mut entry.inventory.0,
                        &mut entry.character.0,
                        &mut tracker,
                    );
                    if !reward.stackable_items.is_empty() || !reward.items.is_empty() {
                        entry.inventory.0.backpack_version += 1;
                    }
                    entry.server_state.0.gift_claims.insert(gift_id, 1);
                    if !arena_fight_gift::mark_granted(&mut conn, gift_id, now_secs())
                        .await
                        .map_err(gift_store_err)?
                    {
                        return Err(BladeApiError::new(StatusCode::CONFLICT, GIFT_SERVICE_ID, 5));
                    }

                    let inventory = entry.inventory.0.generate_client_update(&tracker);
                    let wallet = entry.wallet.0.clone();
                    {
                        use crate::schema::characters;
                        diesel::update(characters::table.filter(characters::id.eq(entry.id)))
                            .set(entry)
                            .execute(&mut conn)
                            .await?;
                    }
                    log::info!(
                        "arena fight gift: {gift_id} (account {} fight #{}) claimed by character {}",
                        gift.user_id,
                        gift.milestone,
                        gift.character_id
                    );
                    Ok::<_, BladeApiError>(Json(GiftClaimResponse {
                        reward,
                        global_gift: ClaimedGiftInfo {
                            global_gift_id: gift_id,
                            claim_count: 1,
                        },
                        inventory,
                        wallet,
                    }))
                }
                .scope_boxed()
            })
            .await;
    }

    // Every pending arena gift as one (tracker #658). The unlocked view only
    // routes; the rows and the character are re-read under lock inside the
    // transaction, and the set must still be this bundle.
    if gift_id != gift_capacity::DEFERRED_GEAR_GIFT_ID
        && arena_bundle_view(&mut conn, character_id, gift_id, true, &app_state)
            .await
            .is_some()
    {
        let globals = app_state.get_ref().clone();
        return conn
            .transaction(move |mut conn| {
                async move {
                    claim_arena_bundle(
                        &mut conn,
                        character_id,
                        user_id,
                        gift_id,
                        &globals.game_data.items_template,
                        &globals.repair_data,
                        now_secs(),
                    )
                    .await
                    .map(Json)
                }
                .scope_boxed()
            })
            .await;
    }

    // The deferred-gear payout (tracker #499): hand over the owed pieces that
    // are due and fit, keep the rest on file.
    if gift_id == gift_capacity::DEFERRED_GEAR_GIFT_ID {
        let globals = app_state.get_ref().clone();
        return conn
            .transaction(move |mut conn| {
                async move {
                    let mut entry = {
                        use crate::schema::characters;
                        characters::table
                            .filter(characters::id.eq(character_id))
                            .filter(characters::user_id.eq(user_id))
                            .select(CharacterDbEntryEconomy::as_select())
                            .for_no_key_update()
                            .first(&mut conn)
                            .await
                            .map_err(|_| BladeApiError::new(StatusCode::NOT_FOUND, 20000, 2))?
                    };
                    let (mut reward, still_owed) =
                        pay_deferred_gear(&mut entry, now, &globals.repair_data, Uuid::new_v4);
                    if reward.items.is_empty() {
                        // Nothing due yet, or no room: nothing changes.
                        return Err(map_gift_err(GiftError::NotActive));
                    }
                    // An artifact is unique (#705): drop a copy the character already holds
                    // before the reward is applied and echoed.
                    strip_artifacts_logged(&mut reward, &entry.inventory.0, &entry.server_state.0, character_id, "deferred gear payout")?;
                    let mut tracker = InventoryChangeTracker::default();
                    apply_reward(
                        &reward,
                        &mut entry.wallet.0,
                        &mut entry.inventory.0,
                        &mut entry.character.0,
                        &mut tracker,
                    );
                    entry.inventory.0.backpack_version += 1;

                    let inventory = entry.inventory.0.generate_client_update(&tracker);
                    let wallet = entry.wallet.0.clone();
                    {
                        use crate::schema::characters;
                        diesel::update(characters::table.filter(characters::id.eq(entry.id)))
                            .set(entry)
                            .execute(&mut conn)
                            .await?;
                    }
                    log::info!(
                        "[gifts] deferred gear: paid {} piece(s) to character {character_id}, {still_owed} still owed",
                        reward.items.len()
                    );
                    Ok::<_, BladeApiError>(Json(GiftClaimResponse {
                        reward,
                        global_gift: ClaimedGiftInfo {
                            global_gift_id: gift_id,
                            claim_count: 1,
                        },
                        inventory,
                        wallet,
                    }))
                }
                .scope_boxed()
            })
            .await;
    }

    // A make-up door (tracker #499, owner 2026-12-26): see `crate::december`.
    if let Some(day) = december_2026::makeup_day(gift_id) {
        let door = crate::free_for_all::effective_gift(
            &app_state,
            &mut conn,
            december_2026::door_gift_id(day),
        )
        .await
        .ok_or_else(|| map_gift_err(GiftError::NotFound))?;
        let globals = app_state.get_ref().clone();
        return conn
            .transaction(move |mut conn| {
                async move {
                    claim_makeup(
                        &mut conn,
                        &globals,
                        user_id,
                        character_id,
                        day,
                        &door,
                        real_now,
                    )
                    .await
                }
                .scope_boxed()
            })
            .await;
    }

    // Database first, static catalogue second. Reading `static_data.gifts`
    // directly would serve the payload this process booted with, and would miss
    // every gift created at runtime — a Free for All opened today would not
    // exist at all until the next restart.
    let def = match crate::free_for_all::effective_gift(&app_state, &mut conn, gift_id).await {
        Some(def) => def,
        None => dialogue_gift(&mut conn, character_id, gift_id)
            .await
            .ok_or_else(|| map_gift_err(GiftError::NotFound))?,
    };

    // Cloned before the transaction closure takes ownership: the gear branch of
    // the reward needs the item table and the durability table.
    let globals = app_state.get_ref().clone();
    conn.transaction(move |mut conn| {
        async move {
            let mut entry = {
                use crate::schema::characters;
                characters::table
                    .filter(characters::id.eq(character_id))
                    .filter(characters::user_id.eq(user_id))
                    .select(CharacterDbEntryEconomy::as_select())
                    .for_no_key_update()
                    .load(&mut conn)
                    .await?
                    .into_iter()
                    .next()
                    .ok_or_else(|| BladeApiError::new(StatusCode::NOT_FOUND, 20000, 2))?
            };

            let current = entry
                .server_state
                .0
                .gift_claims
                .get(&gift_id)
                .copied()
                .unwrap_or(0);
            gifts::can_claim(&def, current, now).map_err(map_gift_err)?;

            // One door a day per account (tracker #499, HauDrauf 2026-11-24):
            // only the account's first character of the day may open it. Bound
            // here too if `/announcements` has not bound it yet, inside the
            // transaction holding the row so the live alt cannot switch under
            // it. Another alt is answered as for a door that is not open.
            if let Some(door) = calendar_door {
                let rehearsal = now != real_now;
                if !crate::december::holds_door(&mut conn, character_id, door.day, rehearsal, real_now)
                    .await?
                {
                    log::info!(
                        "[december] door {}: character {character_id} is not its account's holder today",
                        door.day
                    );
                    return Err(map_gift_err(GiftError::NotActive));
                }
            }

            let mut reward = gifts::build_gift_reward(
                &def,
                &globals.game_data.items_template,
                &globals.repair_data,
            );
            // Gear arrives as an instance and every instance needs its own id —
            // two claims of the same gift must not share one.
            for item in &mut reward.items {
                item.id = Uuid::new_v4();
            }
            // An artifact is unique (#705): drop a copy the character already holds
            // before the reward is applied and echoed.
            strip_artifacts_logged(&mut reward, &entry.inventory.0, &entry.server_state.0, character_id, "global gift")?;
            // A gift with a backpack rule grants only the gear that fits and
            // files the rest on the character (tracker #499).
            let held = cap_claimed_gear(&mut reward, gift_id, &mut entry, now);
            if held > 0 {
                log::info!(
                    "[gifts] {gift_id}: {held} gear piece(s) held back for character {character_id} (backpack limit)"
                );
            }
            for chest in &mut reward.chests {
                if chest.level == 0 {
                    // The claimant's paid-as level: 100 from level 45 (#398, #432).
                    chest.level = blades_lib::features::loot_level::effective_loot_level_u64(
                        entry.character.0.level as u64,
                    );
                }
            }
            let mut tracker = InventoryChangeTracker::default();
            apply_reward(
                &reward,
                &mut entry.wallet.0,
                &mut entry.inventory.0,
                &mut entry.character.0,
                &mut tracker,
            );
            for chest in &reward.chests {
                grant_chest(
                    &mut entry.inventory.0,
                    chest.tier,
                    chest.level,
                    &mut tracker,
                );
            }
            if !reward.stackable_items.is_empty() || !reward.items.is_empty() {
                entry.inventory.0.backpack_version += 1;
            }
            if !reward.chests.is_empty() {
                entry.inventory.0.treasury_version += 1;
            }
            let new_count = current + 1;
            entry.server_state.0.gift_claims.insert(gift_id, new_count);

            let inventory = entry.inventory.0.generate_client_update(&tracker);
            let wallet = entry.wallet.0.clone();

            {
                use crate::schema::characters;
                diesel::update(characters::table)
                    .filter(characters::id.eq(entry.id))
                    .set(entry)
                    .execute(&mut conn)
                    .await?;
            }

            Ok::<_, BladeApiError>(Json(GiftClaimResponse {
                reward,
                global_gift: ClaimedGiftInfo {
                    global_gift_id: gift_id,
                    claim_count: new_count,
                },
                inventory,
                wallet,
            }))
        }
        .scope_boxed()
    })
    .await
}

/// The reward of a make-up door: the door's contents as in force, every gear
/// piece filed in `deferred` (to be paid by the held-back-gear gift as room
/// allows) instead of handed over — the client is never shown a dozen armour
/// pieces at once, which is what kept day-24 holders from claiming. Pure, so
/// the split is tested without a database. Returns how many pieces were filed.
pub(crate) fn makeup_reward(
    day: u32,
    door: &GiftDef,
    items: &std::collections::HashMap<Uuid, blades_lib::game_data::GameDataItem>,
    repair_data: &blades_lib::features::repair::RepairData,
    inventory: &blades_lib::user_data::CompleteInventory,
    state: &mut blades_lib::server_state::ServerState,
    character_id: Uuid,
) -> Result<(RewardGrant, u64), BladeApiError> {
    let mut reward = gifts::build_gift_reward(door, items, repair_data);
    for item in &mut reward.items {
        item.id = Uuid::new_v4();
    }
    strip_artifacts_logged(&mut reward, inventory, state, character_id, "make-up door")?;
    let filed = gift_capacity::withhold_gear(
        &mut reward,
        0,
        december_2026::door_gift_id(day),
        december_2026::DEFERRED_ARMOR_FROM_SECS,
        &mut state.deferred_gift_gear,
    );
    Ok((reward, filed))
}

/// Claim the make-up of door `day` for the character playing `character_id`,
/// inside the caller's transaction. Locks the character row, then the owed
/// row; pays at most once per account (see `crate::december`).
async fn claim_makeup(
    conn: &mut diesel_async::AsyncPgConnection,
    globals: &ServerGlobal,
    user_id: Uuid,
    character_id: Uuid,
    day: u32,
    door: &GiftDef,
    now: i64,
) -> Result<Json<GiftClaimResponse>, BladeApiError> {
    use crate::december::{MakeupTake, mark_makeup_paid, take_makeup};
    let gift_id = december_2026::makeup_gift_id(day);
    let mut entry = {
        use crate::schema::characters;
        characters::table
            .filter(characters::id.eq(character_id))
            .filter(characters::user_id.eq(user_id))
            .select(CharacterDbEntryEconomy::as_select())
            .for_no_key_update()
            .load(conn)
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| BladeApiError::new(StatusCode::NOT_FOUND, 20000, 2))?
    };
    let live = match take_makeup(conn, character_id, day).await? {
        MakeupTake::Owed(live) => live,
        MakeupTake::Paid => return Err(map_gift_err(GiftError::LimitReached)),
        MakeupTake::NotOwed => return Err(map_gift_err(GiftError::NotFound)),
    };
    if december_2026::day_is_claimed(day, &entry.server_state.0.gift_claims) {
        // This alt already has the day: settle the row, pay nothing.
        mark_makeup_paid(
            conn,
            live,
            day,
            character_id,
            now,
            Some("already claimed by this character"),
        )
        .await?;
        return Err(map_gift_err(GiftError::LimitReached));
    }

    let (mut reward, filed) = makeup_reward(
        day,
        door,
        &globals.game_data.items_template,
        &globals.repair_data,
        &entry.inventory.0,
        &mut entry.server_state.0,
        character_id,
    )?;
    for chest in &mut reward.chests {
        if chest.level == 0 {
            chest.level = blades_lib::features::loot_level::effective_loot_level_u64(
                entry.character.0.level as u64,
            );
        }
    }
    let mut tracker = InventoryChangeTracker::default();
    apply_reward(
        &reward,
        &mut entry.wallet.0,
        &mut entry.inventory.0,
        &mut entry.character.0,
        &mut tracker,
    );
    for chest in &reward.chests {
        grant_chest(
            &mut entry.inventory.0,
            chest.tier,
            chest.level,
            &mut tracker,
        );
    }
    if !reward.stackable_items.is_empty() || !reward.items.is_empty() {
        entry.inventory.0.backpack_version += 1;
    }
    if !reward.chests.is_empty() {
        entry.inventory.0.treasury_version += 1;
    }
    entry.server_state.0.gift_claims.insert(gift_id, 1);
    let inventory = entry.inventory.0.generate_client_update(&tracker);
    let wallet = entry.wallet.0.clone();
    {
        use crate::schema::characters;
        diesel::update(characters::table)
            .filter(characters::id.eq(entry.id))
            .set(entry)
            .execute(conn)
            .await?;
    }
    mark_makeup_paid(conn, live, day, character_id, now, None).await?;
    log::info!(
        "[december] make-up door {day} paid to character {character_id} (account {}); {filed} gear piece(s) filed for the backpack payout",
        live.account
    );
    Ok(Json(GiftClaimResponse {
        reward,
        global_gift: ClaimedGiftInfo {
            global_gift_id: gift_id,
            claim_count: 1,
        },
        inventory,
        wallet,
    }))
}

#[cfg(test)]
mod season_chest_tests {
    use super::*;
    use blades_lib::economy::{GOLD, RewardChest};
    use std::collections::HashSet;

    fn committed() -> chests::ChestLootTables {
        serde_json::from_str(include_str!("chest_loots.json")).expect("chest_loots.json parses")
    }

    /// Report #335, "gold chests only contain content from low levels". Season
    /// award rows carry their chest at level 0, and the claim used to open it at
    /// that level: a level-100 character's Gold chest paid a level 1-3 Gold
    /// chest's 1,716-4,655 gold. It opens at the claimant's level now, inside
    /// retail's level 81-100 Gold range (8,069-9,675).
    #[test]
    fn a_season_gold_chest_opens_at_the_claimants_level() {
        let tables = committed();
        let mut paid = HashSet::new();
        for i in 0..40 {
            let mut reward = RewardGrant {
                chests: vec![RewardChest {
                    id: None,
                    tier: 3,
                    level: 0,
                }],
                ..Default::default()
            };
            let prefix = format!("arena-season:{i}:489620db");
            open_season_chests(&mut reward, &tables, 100, &HashSet::new(), &prefix, None);
            assert!(
                reward.chests.is_empty(),
                "the season chest is opened, not granted"
            );
            assert_eq!(reward.items.len(), 2, "a Gold chest pays two items");
            let gold = reward.currencies[&GOLD];
            assert!(
                gold >= 8_069,
                "a level-100 season Gold chest paid {gold} gold"
            );
            let templates: Vec<Uuid> = reward
                .items
                .iter()
                .map(|i| i.item.item_template_id)
                .collect();
            paid.insert(format!("{gold}:{templates:?}"));
        }
        assert!(
            paid.len() > 30,
            "40 season chests paid only {} distinct rewards",
            paid.len()
        );

        // Control: what the level-0 roll paid.
        let low = chests::pick_loot(&tables, 3, 0, "arena-season:0:489620db:3:0").unwrap();
        assert!(
            low.currencies[&GOLD] <= 4_655,
            "control: level 0 is a level-1 Gold chest"
        );
    }

    /// #882: with "Auto-sell gear from chests" on, a season gift's chest pays its
    /// gear as gold, while the gift's OWN item (not chest loot) is still delivered.
    #[test]
    fn report_882_season_chest_gear_is_sold_but_the_gifts_own_item_is_kept() {
        let static_dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../deploy/static/");
        let read = |name: &str| -> serde_json::Value {
            serde_json::from_reader(std::io::BufReader::new(
                std::fs::File::open(format!("{static_dir}{name}")).unwrap(),
            ))
            .unwrap()
        };
        let prices = blades_lib::features::merchant::SellPrices::from_json(
            &read("item_sell_values.json"),
            &read("enchant_values.json"),
        );
        let game_data: blades_lib::game_data::GameData =
            serde_json::from_value(read("parsed.json")).unwrap();
        let seller = blades_lib::features::chest_autosell::ChestAutosell {
            prices: &prices,
            items: &game_data.items_template,
        };
        let tables = committed();
        let gift_item = blades_lib::economy::RewardItem {
            id: Uuid::from_u128(0x61F7),
            item: serde_json::from_value(serde_json::json!({
                "itemTemplateId": "00000000-0000-0000-0000-000000000882",
                "temperingLevel": 0, "durability": 100.0
            }))
            .unwrap(),
        };
        let with_chest = || RewardGrant {
            items: vec![gift_item.clone()],
            chests: vec![RewardChest {
                id: None,
                tier: 3,
                level: 0,
            }],
            ..Default::default()
        };
        let (mut off, mut on) = (with_chest(), with_chest());
        open_season_chests(&mut off, &tables, 100, &HashSet::new(), "k882", None);
        open_season_chests(
            &mut on,
            &tables,
            100,
            &HashSet::new(),
            "k882",
            Some(&seller),
        );

        assert_eq!(
            off.items.len(),
            3,
            "control: the gift's item and a Gold chest's two"
        );
        assert_eq!(on.items.len(), 1, "only the gift's own item is left");
        assert_eq!(on.items[0].id, gift_item.id);
        let price: u64 = off.items[1..]
            .iter()
            .map(|ri| prices.item_price(&ri.item))
            .sum();
        assert!(price > 0);
        assert_eq!(on.currencies[&GOLD], off.currencies[&GOLD] + price);
        assert_eq!(on.stackable_items, off.stackable_items);
    }

    /// A chest that already carries a level keeps it.
    #[test]
    fn a_season_chest_with_a_level_keeps_it() {
        let tables = committed();
        let mut reward = RewardGrant {
            chests: vec![RewardChest {
                id: None,
                tier: 3,
                level: 5,
            }],
            ..Default::default()
        };
        open_season_chests(&mut reward, &tables, 100, &HashSet::new(), "k", None);
        assert!(
            reward.currencies[&GOLD] < 8_069,
            "a level-5 chest pays level-5 gold"
        );
    }
}

#[cfg(test)]
mod deferred_gear_tests {
    use super::*;

    /// A clock outside the New Year backpack window: stock capacities.
    #[allow(dead_code)]
    const NOT_NEW_YEAR: i64 =
        blades_lib::features::new_year_backpack::WINDOW_FROM_SECS - 1;
    use crate::json_db::JsonDbWrapper;
    use blades_lib::features::gift_capacity::DeferredGiftGear;
    use blades_lib::features::repair::RepairData;
    use blades_lib::server_state::ServerState;
    use blades_lib::user_data::{
        Backpack, CompleteCharacter, CompleteInventory, Item, ItemPropertiesAll, Loadout, Treasury,
    };

    const ARMOR: Uuid = Uuid::from_u128(0x1063c3f9_1bbf_4962_b80d_fb9832075c1c);
    const DEC_25: i64 = 1_798_156_800;

    fn repair() -> RepairData {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../deploy/static");
        let read = |name: &str| -> serde_json::Value {
            serde_json::from_slice(&std::fs::read(dir.join(name)).expect(name)).expect(name)
        };
        RepairData::from_json(&read("item_durability.json"), &read("repair_costs.json"))
    }

    /// A character at backpack tier 8 (capacity 120, so 114 at 95 %) holding
    /// `gear` instanced items and owed `owed` armours from 25 December.
    fn entry(gear: u64, owed: u64) -> CharacterDbEntryEconomy {
        let mut inventory = CompleteInventory {
            backpack: Backpack::default(),
            loadout: Loadout::default(),
            treasury: Treasury::default(),
            overflow_treasury: Treasury::default(),
            backpack_version: 7,
            treasury_version: 0,
        };
        for n in 0..gear {
            inventory.backpack.items.0.insert(
                Uuid::from_u128(0x5000 + u128::from(n)),
                Item {
                    item_template_id: ARMOR,
                    grade: None,
                    tempering_level: 0,
                    durability: 325.0,
                    properties: ItemPropertiesAll::default(),
                    arcane_tier: None,
                },
            );
        }
        let mut state = ServerState::default();
        if owed > 0 {
            state.deferred_gift_gear.push(DeferredGiftGear {
                gift_id: Uuid::from_u128(6),
                item_template_id: ARMOR,
                quantity: owed,
                arcane_tier: None,
                enchanting: vec![],
                payable_from_secs: DEC_25,
            });
        }
        CharacterDbEntryEconomy {
            id: Uuid::from_u128(1),
            user_id: Uuid::from_u128(2),
            character: JsonDbWrapper(CompleteCharacter {
                inventory_level: 8,
                ..CompleteCharacter::default()
            }),
            wallet: JsonDbWrapper(Default::default()),
            inventory: JsonDbWrapper(inventory),
            server_state: JsonDbWrapper(state),
        }
    }

    fn counter() -> impl FnMut() -> Uuid {
        let mut next = 0x7000u128;
        move || {
            next += 1;
            Uuid::from_u128(next)
        }
    }

    /// A payout hands over what fits with an id of its own on every piece, at
    /// the committed durability table's value, and keeps the rest on file.
    #[test]
    fn a_payout_mints_distinct_instances_and_keeps_the_rest() {
        let mut e = entry(112, 5);
        let (reward, still_owed) = pay_deferred_gear(&mut e, DEC_25, &repair(), counter());
        assert_eq!(reward.items.len(), 2, "114 - 112");
        assert_eq!(still_owed, 3);
        assert_ne!(reward.items[0].id, reward.items[1].id);
        assert!(reward.items.iter().all(|p| !p.id.is_nil()));
        assert!(reward.items.iter().all(|p| p.item.durability == 325.0));
        assert!(reward.stackable_items.is_empty() && reward.currencies.is_empty());
    }

    /// Before the day, and with no room, a claim hands over nothing and the
    /// file is untouched — the handler answers "not active" on an empty reward.
    #[test]
    fn nothing_is_paid_early_or_into_a_full_backpack() {
        let mut early = entry(0, 5);
        let (reward, still_owed) = pay_deferred_gear(&mut early, DEC_25 - 1, &repair(), counter());
        assert!(reward.is_empty());
        assert_eq!(still_owed, 5);

        let mut full = entry(114, 5);
        let (reward, still_owed) = pay_deferred_gear(&mut full, DEC_25, &repair(), counter());
        assert!(reward.is_empty());
        assert_eq!(still_owed, 5);
    }

    /// The claim path on the real 24 December gift (tracker #499): built as the
    /// handler builds it, a backpack at 110 of 120 is handed seven of the twelve
    /// pieces — to exactly 3 free slots — with the Gems and every stackable in full,
    /// and the other five are on the character's file, paid as soon as they fit
    /// — the same day, not on 25 December (tracker #743).
    #[test]
    fn claiming_the_24th_into_a_nearly_full_backpack_defers_the_rest() {
        use blades_lib::features::december_2026::{DECEMBER_1_SECS, door_gift_id, gift};
        // 24 December, 12:00 UTC: the door is open and the 25th is hours away.
        let claimed_at = DECEMBER_1_SECS + 23 * 86_400 + 12 * 3_600;
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../deploy/static");
        let parsed: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join("parsed.json")).unwrap()).unwrap();
        let items = serde_json::from_value(parsed["items_template"].clone()).unwrap();

        let gift_id = door_gift_id(24);
        let def = gift(gift_id).unwrap();
        let mut e = entry(110, 0);
        let mut reward = gifts::build_gift_reward(def, &items, &repair());
        let mut next = counter();
        for item in &mut reward.items {
            item.id = next();
        }
        assert_eq!(reward.items.len(), 12);
        let stackables = reward.stackable_items.clone();

        let held = cap_claimed_gear(&mut reward, gift_id, &mut e, NOT_NEW_YEAR);
        assert_eq!(held, 5);
        assert_eq!(reward.items.len(), 7);
        assert_eq!(reward.currencies[&blades_lib::economy::GEMS], 1_200);
        assert_eq!(reward.stackable_items, stackables);

        let mut tracker = InventoryChangeTracker::default();
        apply_reward(
            &reward,
            &mut e.wallet.0,
            &mut e.inventory.0,
            &mut e.character.0,
            &mut tracker,
        );
        assert_eq!(
            e.inventory.0.backpack.items.0.len(),
            117,
            "3 slots free of 120"
        );
        assert_eq!(e.wallet.0.balance(blades_lib::economy::GEMS), 1_200);
        let filed = &e.server_state.0.deferred_gift_gear;
        assert_eq!(filed.iter().map(|d| d.quantity).sum::<u64>(), 5);
        assert!(
            filed
                .iter()
                .all(|d| d.gift_id == gift_id && d.payable_from_secs <= claimed_at)
        );

        // While the backpack stays at 3 free slots, nothing is paid…
        let (none, owed) = pay_deferred_gear(&mut e, claimed_at + 60, &repair(), counter());
        assert!(none.is_empty());
        assert_eq!(owed, 5);
        // …and once room is made, all five on the 24th itself.
        e.inventory.0.backpack.items.0.clear();
        let (paid, owed) = pay_deferred_gear(&mut e, claimed_at + 120, &repair(), counter());
        assert_eq!(paid.items.len(), 5);
        assert_eq!(owed, 0);
    }

    fn fight_gift_row(milestone: i64, item: serde_json::Value) -> arena_fight_gift::FightGiftRow {
        arena_fight_gift::FightGiftRow {
            id: Uuid::from_u128(0x0526),
            user_id: Uuid::from_u128(2),
            character_id: Uuid::from_u128(1),
            source_alt_uuid: None,
            milestone,
            item,
            created_at: 0,
            granted_at: None,
        }
    }

    /// The reward a claim of `def` builds: currencies, stackables and one
    /// instance per gear unit, as `gifts::build_gift_reward` does.
    fn claimed(def: &GiftDef) -> RewardGrant {
        let decoration = crate::arena::arena_event::BEACON_DECORATION;
        let mut reward = RewardGrant::default();
        let mut next = counter();
        for line in &def.items {
            if line.item_template_id == decoration {
                reward.stackable_items.insert(decoration, line.quantity);
                continue;
            }
            for _ in 0..line.quantity {
                let mut piece = gifts::gear_instance(line, &repair());
                piece.id = next();
                reward.items.push(piece);
            }
        }
        reward
    }

    /// ARENA EVENT (tracker #526): the participation gift — 2 Beacons and two
    /// Divine Dark Seducer sets at Arcane II — into a backpack at 109 of 120
    /// hands over one whole set and one piece (114 = 95 %), files the other
    /// three pieces payable from the end of the event, and always pays the
    /// Beacons.
    #[test]
    fn an_event_gift_fills_the_backpack_to_95_percent_and_files_the_rest() {
        use crate::arena::arena_event::{HAPPY_HOUR_2026_11_28 as E, PARTICIPATION_ARMOR_SET};
        let row = fight_gift_row(
            E.milestone(0),
            serde_json::to_value(E.participation_gift()).unwrap(),
        );
        let def = row.gift_def().unwrap();
        assert_eq!(def.items.len(), 5);
        let mut reward = claimed(&def);
        assert_eq!(reward.items.len(), 8);
        let mut e = entry(109, 0);
        let held = cap_event_gear(&mut reward, &row, &mut e, NOT_NEW_YEAR);
        assert_eq!(held, 3);
        assert_eq!(reward.items.len(), 5);
        let kept: std::collections::BTreeSet<Uuid> = reward.items[..4]
            .iter()
            .map(|p| p.item.item_template_id)
            .collect();
        assert_eq!(kept.len(), 4, "a whole set first");
        assert!(reward.items.iter().all(|p| p.item.arcane_tier == Some(2)));
        assert_eq!(
            reward
                .stackable_items
                .get(&crate::arena::arena_event::BEACON_DECORATION),
            Some(&2)
        );
        let owed = &e.server_state.0.deferred_gift_gear;
        assert_eq!(owed.iter().map(|d| d.quantity).sum::<u64>(), 3);
        assert!(owed.iter().all(|d| d.payable_from_secs == E.closes_at_secs));
        assert!(owed.iter().all(|d| d.arcane_tier == Some(2)));
        assert!(owed.iter().all(|d| {
            PARTICIPATION_ARMOR_SET
                .iter()
                .any(|(t, _)| *t == d.item_template_id)
        }));
        // Room for everything: nothing held back.
        let mut reward = claimed(&def);
        assert_eq!(cap_event_gear(&mut reward, &row, &mut entry(0, 0), NOT_NEW_YEAR), 0);
        assert_eq!(reward.items.len(), 8);
    }

    /// An event weapon gift is capped too; the every-25th-fight weapon (a
    /// positive milestone) never is, however full the backpack.
    #[test]
    fn an_event_weapon_is_capped_and_the_monthly_weapon_is_not() {
        use crate::arena::arena_event::HAPPY_HOUR_2026_11_28 as E;
        let line = E.weapon_gift(Uuid::from_u128(2), 1);
        let event_row = fight_gift_row(E.milestone(1), serde_json::to_value(&line).unwrap());
        let mut reward = claimed(&event_row.gift_def().unwrap());
        assert_eq!(
            cap_event_gear(&mut reward, &event_row, &mut entry(114, 0), NOT_NEW_YEAR),
            1
        );
        assert!(reward.items.is_empty());

        let monthly = fight_gift_row(25, serde_json::to_value(&line).unwrap());
        let mut reward = claimed(&monthly.gift_def().unwrap());
        assert_eq!(cap_event_gear(&mut reward, &monthly, &mut entry(400, 0), NOT_NEW_YEAR), 0);
        assert_eq!(reward.items.len(), 1);
    }

    /// CONTROL: a gift without a backpack rule — every gift there is today —
    /// is paid whole, into however full a backpack, exactly as before.
    #[test]
    fn a_gift_without_a_rule_is_never_capped() {
        let mut e = entry(400, 0);
        let mut reward = RewardGrant::default();
        for n in 0..3u128 {
            let mut piece = gifts::gear_instance(
                &blades_lib::static_data::GiftItem {
                    item_template_id: ARMOR,
                    quantity: 1,
                    arcane_tier: None,
                    enchanting: vec![],
                    jewel_grade: None,
                },
                &repair(),
            );
            piece.id = Uuid::from_u128(0x8000 + n);
            reward.items.push(piece);
        }
        let held = cap_claimed_gear(&mut reward, Uuid::from_u128(0x6f7c99c5), &mut e, NOT_NEW_YEAR);
        assert_eq!(held, 0);
        assert_eq!(reward.items.len(), 3);
        assert!(e.server_state.0.deferred_gift_gear.is_empty());
    }

    /// Gear for every template of `def` but the Beacon, which is a decoration.
    fn item_types(
        def: &GiftDef,
    ) -> std::collections::HashMap<Uuid, blades_lib::game_data::GameDataItem> {
        def.items
            .iter()
            .map(|l| {
                let kind = if l.item_template_id == crate::arena::arena_event::BEACON_DECORATION {
                    1
                } else {
                    3
                };
                (
                    l.item_template_id,
                    blades_lib::game_data::GameDataItem {
                        name: String::new(),
                        r#type: kind,
                    },
                )
            })
            .collect()
    }

    fn gear_count(def: &GiftDef) -> u64 {
        def.items
            .iter()
            .filter(|l| l.item_template_id != crate::arena::arena_event::BEACON_DECORATION)
            .map(|l| l.quantity)
            .sum()
    }

    /// THE BUG (tracker #526/#651): the reward screen lists the GET view, and
    /// the view listed all eight pieces of the participation gift while the
    /// claim handed over five. The view now lists what the claim pays, Beacons
    /// included, at every fill level.
    #[test]
    fn an_event_gift_view_lists_what_its_claim_pays() {
        use crate::arena::arena_event::{BEACON_DECORATION, HAPPY_HOUR_2026_11_28 as E};
        let row = fight_gift_row(
            E.milestone(0),
            serde_json::to_value(E.participation_gift()).unwrap(),
        );
        let def = row.gift_def().unwrap();
        let types = item_types(&def);
        for used in [0, 100, 106, 109, 113, 114, 200] {
            let e = entry(used, 0);
            let view = arena_gift_view_with(&row, Some(&e), &types, &repair(), NOT_NEW_YEAR)
                .expect("the Beacons always arrive, so it is always shown");
            let mut reward = claimed(&def);
            cap_event_gear(&mut reward, &row, &mut entry(used, 0), NOT_NEW_YEAR);
            assert_eq!(
                gear_count(&view),
                reward.items.len() as u64,
                "backpack at {used}"
            );
            assert_eq!(
                view.items
                    .iter()
                    .find(|l| l.item_template_id == BEACON_DECORATION)
                    .map(|l| l.quantity),
                Some(2)
            );
        }
        // Without the economy row it is shown whole, as before.
        let whole = arena_gift_view_with(&row, None, &types, &repair(), NOT_NEW_YEAR).unwrap();
        assert_eq!(gear_count(&whole), 8);
    }

    /// An event weapon with no room at all lists nothing the client would
    /// accept, so it is not offered — the feed skips it until there is room.
    /// A claimed one, and the every-25th-fight weapon, are shown as they are.
    #[test]
    fn an_event_weapon_with_no_room_is_not_offered() {
        use crate::arena::arena_event::HAPPY_HOUR_2026_11_28 as E;
        let line = E.weapon_gift(Uuid::from_u128(2), 1);
        let row = fight_gift_row(E.milestone(1), serde_json::to_value(&line).unwrap());
        let types = item_types(&row.gift_def().unwrap());
        assert!(arena_gift_view_with(&row, Some(&entry(114, 0)), &types, &repair(), NOT_NEW_YEAR).is_none());
        // CONTROL: one free slot, and it is offered with its weapon.
        let view = arena_gift_view_with(&row, Some(&entry(113, 0)), &types, &repair(), NOT_NEW_YEAR).unwrap();
        assert_eq!(gear_count(&view), 1);

        let mut claimed_row = fight_gift_row(E.milestone(1), serde_json::to_value(&line).unwrap());
        claimed_row.granted_at = Some(1);
        assert!(
            arena_gift_view_with(&claimed_row, Some(&entry(114, 0)), &types, &repair(), NOT_NEW_YEAR).is_some()
        );

        let monthly = fight_gift_row(25, serde_json::to_value(&line).unwrap());
        let view = arena_gift_view_with(&monthly, Some(&entry(400, 0)), &types, &repair(), NOT_NEW_YEAR).unwrap();
        assert_eq!(gear_count(&view), 1);
    }

    // ---- tracker #658: every pending arena gift as one -------------------

    fn row_with_id(
        id: u128,
        milestone: i64,
        item: serde_json::Value,
    ) -> arena_fight_gift::FightGiftRow {
        arena_fight_gift::FightGiftRow {
            id: Uuid::from_u128(id),
            ..fight_gift_row(milestone, item)
        }
    }

    /// The participation gift (2 Beacons + 8 armour pieces) and two event
    /// weapons of the 2026-11-28 Happy Hour.
    /// In the feed's order (`ORDER BY milestone`): newest weapon first.
    fn happy_hour_rows() -> Vec<arena_fight_gift::FightGiftRow> {
        use crate::arena::arena_event::HAPPY_HOUR_2026_11_28 as E;
        let mut rows = vec![
            row_with_id(
                0xa,
                E.milestone(0),
                serde_json::to_value(E.participation_gift()).unwrap(),
            ),
            row_with_id(
                0xb,
                E.milestone(1),
                serde_json::to_value(E.weapon_gift(Uuid::from_u128(2), 1)).unwrap(),
            ),
            row_with_id(
                0xc,
                E.milestone(2),
                serde_json::to_value(E.weapon_gift(Uuid::from_u128(2), 2)).unwrap(),
            ),
        ];
        rows.sort_by_key(|r| r.milestone);
        rows
    }

    fn types_of(
        rows: &[arena_fight_gift::FightGiftRow],
    ) -> std::collections::HashMap<Uuid, blades_lib::game_data::GameDataItem> {
        rows.iter()
            .flat_map(|r| item_types(&r.gift_def().unwrap()))
            .collect()
    }

    /// Room for everything: one gift under the bundle id, listing the union of
    /// the rows — and the claim (the same walk on the real row) pays exactly
    /// that list.
    #[test]
    fn pending_rows_are_one_gift_listing_their_union() {
        use crate::arena::arena_event::BEACON_DECORATION;
        let rows = happy_hour_rows();
        let types = types_of(&rows);
        let e = entry(0, 0);
        let walk = arena_gift_bundle::preview(rows.clone(), &e, &types, &repair(), NOT_NEW_YEAR);
        assert_eq!(
            walk.row_ids(),
            vec![
                Uuid::from_u128(0xc),
                Uuid::from_u128(0xb),
                Uuid::from_u128(0xa)
            ]
        );
        let id = walk.advertised_id().unwrap();
        assert_eq!(id, arena_gift_bundle::bundle_id(&walk.row_ids()));
        let def = walk.gift_def(id);
        assert_eq!(def.claim_count_limit, 1);
        assert_eq!(gear_count(&def), 10, "8 armour pieces + 2 weapons");
        assert_eq!(
            def.items
                .iter()
                .find(|l| l.item_template_id == BEACON_DECORATION)
                .map(|l| l.quantity),
            Some(2)
        );
        // A preview changes nothing.
        assert_eq!(e.inventory.0.backpack.items.0.len(), 0);
        assert!(e.server_state.0.deferred_gift_gear.is_empty());

        let mut real = entry(0, 0);
        let paid = arena_gift_bundle::walk(
            rows,
            &mut real,
            &types,
            &repair(),
            counter(),
            &mut InventoryChangeTracker::default(),
            NOT_NEW_YEAR,
        );
        assert_eq!(paid.reward.items.len() as u64, gear_count(&def));
        assert_eq!(real.inventory.0.backpack.items.0.len(), 10);
        assert_eq!(
            paid.reward.stackable_items.get(&BEACON_DECORATION),
            Some(&2)
        );
    }

    /// A nearly full backpack: the whole union is held to the event's 95 %
    /// rule (114 of 120). The weapons, first in the feed's order, take the 2
    /// free slots; the participation gift still pays its Beacons and files all
    /// 8 armour pieces for the deferred payout.
    #[test]
    fn the_backpack_rule_holds_for_the_whole_bundle() {
        let rows = happy_hour_rows();
        let types = types_of(&rows);
        let walk = arena_gift_bundle::preview(rows.clone(), &entry(112, 0), &types, &repair(), NOT_NEW_YEAR);
        assert_eq!(walk.rows.len(), 3);
        assert_eq!(gear_count(&walk.gift_def(Uuid::nil())), 2);

        let mut real = entry(112, 0);
        let paid = arena_gift_bundle::walk(
            rows.clone(),
            &mut real,
            &types,
            &repair(),
            counter(),
            &mut InventoryChangeTracker::default(),
            NOT_NEW_YEAR,
        );
        assert_eq!(paid.reward.items.len(), 2);
        assert_eq!(paid.held_back, 8);
        assert_eq!(real.inventory.0.backpack.items.0.len(), 114);
        let owed = &real.server_state.0.deferred_gift_gear;
        assert_eq!(owed.iter().map(|d| d.quantity).sum::<u64>(), 8);
        assert!(owed.iter().all(|d| d.gift_id == Uuid::from_u128(0xa)));

        // One slot: the newest weapon joins, the other is left out and nothing
        // of it is filed.
        let mut real = entry(113, 0);
        let paid = arena_gift_bundle::walk(
            rows.clone(),
            &mut real,
            &types,
            &repair(),
            counter(),
            &mut InventoryChangeTracker::default(),
            NOT_NEW_YEAR,
        );
        assert_eq!(
            paid.row_ids(),
            vec![Uuid::from_u128(0xc), Uuid::from_u128(0xa)]
        );
        assert!(
            real.server_state
                .0
                .deferred_gift_gear
                .iter()
                .all(|d| d.gift_id == Uuid::from_u128(0xa))
        );

        // No room at all: only the participation gift (its Beacons), under
        // its own id — a lone gift keeps the banner it always had.
        let walk = arena_gift_bundle::preview(rows, &entry(200, 0), &types, &repair(), NOT_NEW_YEAR);
        assert_eq!(walk.row_ids(), vec![Uuid::from_u128(0xa)]);
        assert_eq!(walk.advertised_id(), Some(Uuid::from_u128(0xa)));
        assert_eq!(gear_count(&walk.gift_def(Uuid::nil())), 0);
    }

    /// The every-25th-fight weapon carries no rule: it joins the bundle however
    /// full the backpack, as it was paid alone.
    #[test]
    fn the_monthly_weapon_joins_the_bundle() {
        use crate::arena::arena_event::HAPPY_HOUR_2026_11_28 as E;
        let line = serde_json::to_value(E.weapon_gift(Uuid::from_u128(2), 1)).unwrap();
        let mut rows = happy_hour_rows();
        rows.push(row_with_id(0xd, 25, line));
        let types = types_of(&rows);
        let walk = arena_gift_bundle::preview(rows, &entry(400, 0), &types, &repair(), NOT_NEW_YEAR);
        assert_eq!(
            walk.row_ids(),
            vec![Uuid::from_u128(0xa), Uuid::from_u128(0xd)]
        );
        assert_eq!(
            walk.reward.items.len(),
            1,
            "the monthly weapon; the armour is all filed"
        );
    }

    /// Only a set of rows that hand something over is a gift: none, no banner.
    #[test]
    fn rows_with_nothing_to_hand_over_are_no_gift() {
        let rows: Vec<_> = happy_hour_rows()
            .into_iter()
            .filter(|r| r.id != Uuid::from_u128(0xa))
            .collect();
        let types = types_of(&rows);
        let walk = arena_gift_bundle::preview(rows, &entry(114, 0), &types, &repair(), NOT_NEW_YEAR);
        assert!(walk.rows.is_empty());
        assert_eq!(walk.advertised_id(), None);
    }
}

/// The bundle claim against a real Postgres (tracker #658): the row locks, the
/// `granted_at IS NULL` guard and the one-timestamp grant are SQL, so they are
/// proved on SQL. Skips without `TEST_DATABASE_URL`.
#[cfg(test)]
mod arena_bundle_db_tests {
    use super::*;

    /// A clock outside the New Year backpack window: stock capacities.
    #[allow(dead_code)]
    const NOT_NEW_YEAR: i64 =
        blades_lib::features::new_year_backpack::WINDOW_FROM_SECS - 1;
    use crate::arena::arena_event::{BEACON_DECORATION, HAPPY_HOUR_2026_11_28 as E};
    use actix_web::ResponseError;
    use blades_lib::server_state::ServerState;
    use blades_lib::user_data::{
        Backpack, CompleteCharacter, CompleteInventory, Item, ItemPropertiesAll, Loadout, Treasury,
    };
    use diesel_async::{AsyncPgConnection, SimpleAsyncConnection};

    const CHAR: Uuid = Uuid::from_u128(0xc4a7);
    const USER: Uuid = Uuid::from_u128(0x05e7);
    const ARMOR: Uuid = Uuid::from_u128(0x1063c3f9_1bbf_4962_b80d_fb9832075c1c);
    const NOW: i64 = 1_795_900_000;

    fn repair() -> blades_lib::features::repair::RepairData {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../deploy/static");
        let read = |name: &str| -> serde_json::Value {
            serde_json::from_slice(&std::fs::read(dir.join(name)).expect(name)).expect(name)
        };
        blades_lib::features::repair::RepairData::from_json(
            &read("item_durability.json"),
            &read("repair_costs.json"),
        )
    }

    /// Every template the Happy Hour gifts as gear, the Beacon as a decoration.
    fn types() -> std::collections::HashMap<Uuid, blades_lib::game_data::GameDataItem> {
        let mut lines = E.participation_gift();
        // Every weapon type of the set: a class choice (#907) may pay any.
        for w in &crate::arena::arena_fight_gift::MONTHLY_WEAPON_SETS[E.weapon_set].1 {
            lines.push(blades_lib::static_data::GiftItem {
                item_template_id: w.0,
                ..E.weapon_gift(USER, 1)
            });
        }
        lines
            .iter()
            .map(|l| {
                let kind = if l.item_template_id == BEACON_DECORATION {
                    1
                } else {
                    3
                };
                (
                    l.item_template_id,
                    blades_lib::game_data::GameDataItem {
                        name: String::new(),
                        r#type: kind,
                    },
                )
            })
            .collect()
    }

    /// The schema the claim touches, in a fresh schema of its own: the real
    /// arena-gift migration, and the character columns it reads and writes.
    async fn schema(conn: &mut AsyncPgConnection, name: &str, local: bool) {
        let set = if local { "SET LOCAL" } else { "SET" };
        let mut stmts: Vec<String> = vec![
            format!("CREATE SCHEMA {name}"),
            format!("{set} search_path TO {name}"),
            "CREATE TABLE users (id UUID PRIMARY KEY)".into(),
            "CREATE TABLE characters (id UUID PRIMARY KEY, user_id UUID NOT NULL, \
             character JSONB NOT NULL, wallet JSONB NOT NULL, inventory JSONB NOT NULL, \
             server_state JSONB NOT NULL, source_alt_uuid UUID)"
                .into(),
        ];
        const UP: &str = concat!(
            include_str!("../../migrations/2026-10-16-000000-0000_add_arena_fight_gifts/up.sql"),
            // #731: when a gift becomes claimable.
            "\nALTER TABLE arena_fight_gifts ADD COLUMN IF NOT EXISTS available_from BIGINT;\n"
        );
        let sql: String = UP
            .lines()
            .filter(|l| !l.trim_start().starts_with("--"))
            .collect::<Vec<_>>()
            .join("\n");
        stmts.extend(
            sql.split(';')
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string),
        );
        for stmt in stmts {
            diesel::sql_query(stmt).execute(conn).await.unwrap();
        }
    }

    /// A tier-8 backpack (capacity 120, 114 at 95 %) holding `gear` items.
    async fn character(conn: &mut AsyncPgConnection, gear: u64) {
        let mut inventory = CompleteInventory {
            backpack: Backpack::default(),
            loadout: Loadout::default(),
            treasury: Treasury::default(),
            overflow_treasury: Treasury::default(),
            backpack_version: 7,
            treasury_version: 0,
        };
        for n in 0..gear {
            inventory.backpack.items.0.insert(
                Uuid::from_u128(0x5000 + u128::from(n)),
                Item {
                    item_template_id: ARMOR,
                    grade: None,
                    tempering_level: 0,
                    durability: 325.0,
                    properties: ItemPropertiesAll::default(),
                    arcane_tier: None,
                },
            );
        }
        let character = CompleteCharacter {
            inventory_level: 8,
            ..CompleteCharacter::default()
        };
        diesel::sql_query("INSERT INTO users (id) VALUES ($1)")
            .bind::<diesel::sql_types::Uuid, _>(USER)
            .execute(conn)
            .await
            .unwrap();
        diesel::sql_query(
            "INSERT INTO characters (id, user_id, character, wallet, inventory, server_state) \
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind::<diesel::sql_types::Uuid, _>(CHAR)
        .bind::<diesel::sql_types::Uuid, _>(USER)
        .bind::<diesel::sql_types::Jsonb, _>(serde_json::to_value(character).unwrap())
        .bind::<diesel::sql_types::Jsonb, _>(
            serde_json::to_value(CompleteWallet::default()).unwrap(),
        )
        .bind::<diesel::sql_types::Jsonb, _>(serde_json::to_value(inventory).unwrap())
        .bind::<diesel::sql_types::Jsonb, _>(serde_json::to_value(ServerState::default()).unwrap())
        .execute(conn)
        .await
        .unwrap();
    }

    /// Mint event gift `seq` (0 = participation, k = weapon k) as pending.
    async fn mint(conn: &mut AsyncPgConnection, seq: i64) -> Uuid {
        let id = Uuid::from_u128(0x6000 + seq as u128);
        let item = if seq == 0 {
            serde_json::to_value(E.participation_gift()).unwrap()
        } else {
            serde_json::to_value(E.weapon_gift(USER, seq)).unwrap()
        };
        diesel::sql_query(
            "INSERT INTO arena_fight_gifts (id, user_id, character_id, milestone, item, created_at) \
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind::<diesel::sql_types::Uuid, _>(id)
        .bind::<diesel::sql_types::Uuid, _>(USER)
        .bind::<diesel::sql_types::Uuid, _>(CHAR)
        .bind::<diesel::sql_types::BigInt, _>(E.milestone(seq))
        .bind::<diesel::sql_types::Jsonb, _>(item)
        .bind::<diesel::sql_types::BigInt, _>(NOW - 100)
        .execute(conn)
        .await
        .unwrap();
        id
    }

    async fn economy(conn: &mut AsyncPgConnection) -> CharacterDbEntryEconomy {
        economy_entry(conn, CHAR).await.unwrap()
    }

    async fn granted_at(conn: &mut AsyncPgConnection) -> Vec<Option<i64>> {
        #[derive(diesel::QueryableByName)]
        struct G {
            #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::BigInt>)]
            granted_at: Option<i64>,
        }
        diesel::sql_query("SELECT granted_at FROM arena_fight_gifts ORDER BY milestone")
            .load::<G>(conn)
            .await
            .unwrap()
            .into_iter()
            .map(|g| g.granted_at)
            .collect()
    }

    /// What the feed advertises for this character now.
    async fn advertised(conn: &mut AsyncPgConnection) -> Option<Uuid> {
        let pending = arena_fight_gift::pending_for_live_alt(conn, CHAR)
            .await
            .unwrap();
        let entry = economy(conn).await;
        arena_gift_bundle::preview(pending, &entry, &types(), &repair(), NOT_NEW_YEAR).advertised_id()
    }

    async fn claim(
        conn: &mut AsyncPgConnection,
        gift_id: Uuid,
    ) -> Result<GiftClaimResponse, BladeApiError> {
        claim_arena_bundle(conn, CHAR, USER, gift_id, &types(), &repair(), NOW).await
    }

    async fn fixture(gear: u64) -> Option<AsyncPgConnection> {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
            eprintln!("TEST_DATABASE_URL unset; skipping");
            return None;
        };
        let mut conn = AsyncPgConnection::establish(&url)
            .await
            .expect("TEST_DATABASE_URL unreachable");
        conn.begin_test_transaction().await.unwrap();
        schema(&mut conn, &format!("t{}", Uuid::new_v4().simple()), true).await;
        character(&mut conn, gear).await;
        Some(conn)
    }

    /// Two pending gifts are one gift under the bundle id; its claim grants
    /// both under one timestamp, pays both, and is recorded under the bundle
    /// id (and each row's). A second claim pays nothing.
    #[tokio::test]
    async fn one_claim_grants_every_row_of_the_bundle_once() {
        let Some(mut conn) = fixture(0).await else {
            return;
        };
        let a = mint(&mut conn, 0).await;
        let b = mint(&mut conn, 1).await;
        let id = advertised(&mut conn).await.unwrap();
        assert_eq!(id, arena_gift_bundle::bundle_id(&[a, b]));

        let paid = claim(&mut conn, id)
            .await
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(paid.global_gift.global_gift_id, id);
        assert_eq!(paid.reward.items.len(), 9, "8 armour pieces and the weapon");
        assert_eq!(
            paid.reward.stackable_items.get(&BEACON_DECORATION),
            Some(&2)
        );
        assert_eq!(granted_at(&mut conn).await, vec![Some(NOW), Some(NOW)]);
        let e = economy(&mut conn).await;
        assert_eq!(e.inventory.0.backpack.items.0.len(), 9);
        assert_eq!(e.inventory.0.backpack_version, 8);
        for g in [id, a, b] {
            assert_eq!(e.server_state.0.gift_claims.get(&g), Some(&1), "{g}");
        }
        assert_eq!(
            advertised(&mut conn).await,
            None,
            "nothing left to advertise"
        );

        // Claimed: the view stays (claim count 1), a second claim is refused.
        let granted = arena_fight_gift::granted_in_bundles(&mut conn, CHAR)
            .await
            .unwrap();
        let view = arena_gift_bundle::claimed_bundle(&granted, id).unwrap();
        assert_eq!(view.items.iter().map(|l| l.quantity).sum::<u64>(), 11);
        let again = claim(&mut conn, id).await.err().unwrap();
        assert_eq!(again.status_code(), StatusCode::CONFLICT);
        assert_eq!(
            economy(&mut conn).await.inventory.0.backpack.items.0.len(),
            9,
            "paid once"
        );
    }

    /// A new row is a new gift: the old id no longer names the pending set, so
    /// a client holding it is refused and nothing is paid.
    #[tokio::test]
    async fn a_third_row_changes_the_id() {
        let Some(mut conn) = fixture(0).await else {
            return;
        };
        let a = mint(&mut conn, 0).await;
        let b = mint(&mut conn, 1).await;
        let old = advertised(&mut conn).await.unwrap();
        let c = mint(&mut conn, 2).await;
        let new = advertised(&mut conn).await.unwrap();
        assert_ne!(old, new);
        assert_eq!(new, arena_gift_bundle::bundle_id(&[a, b, c]));
        let refused = claim(&mut conn, old).await.err().unwrap();
        assert_eq!(refused.status_code(), StatusCode::NOT_FOUND);
        assert_eq!(granted_at(&mut conn).await, vec![None, None, None]);
        claim(&mut conn, new).await.unwrap();
        assert_eq!(granted_at(&mut conn).await, vec![Some(NOW); 3]);
    }

    /// A nearly full backpack: the claim pays what the event's 95 % rule
    /// allows across the whole bundle and files the rest for the deferred
    /// payout. Rows come newest weapon first (the feed's milestone order), so
    /// the weapons take the free slots and the participation armour — always
    /// in, for its Beacons — is what is filed.
    #[tokio::test]
    async fn a_full_backpack_defers_the_remainder() {
        let Some(mut conn) = fixture(105).await else {
            return;
        };
        let a = mint(&mut conn, 0).await;
        let b = mint(&mut conn, 1).await;
        let c = mint(&mut conn, 2).await;
        let id = advertised(&mut conn).await.unwrap();
        assert_eq!(id, arena_gift_bundle::bundle_id(&[a, b, c]));
        let paid = claim(&mut conn, id).await.unwrap();
        assert_eq!(
            paid.reward.items.len(),
            9,
            "two weapons and 7 armour pieces, to 114"
        );
        assert_eq!(granted_at(&mut conn).await, vec![Some(NOW); 3]);
        let e = economy(&mut conn).await;
        assert_eq!(e.inventory.0.backpack.items.0.len(), 114);
        let owed = &e.server_state.0.deferred_gift_gear;
        assert_eq!(owed.iter().map(|d| d.quantity).sum::<u64>(), 1);
        assert!(owed.iter().all(|d| d.gift_id == a));
        assert_eq!(advertised(&mut conn).await, None);
    }

    /// A weapon with no room at all is left out of the bundle and stays
    /// pending, offered again once there is room.
    #[tokio::test]
    async fn a_weapon_with_no_room_stays_pending() {
        let Some(mut conn) = fixture(113).await else {
            return;
        };
        let a = mint(&mut conn, 0).await;
        let _b = mint(&mut conn, 1).await;
        let c = mint(&mut conn, 2).await;
        let id = advertised(&mut conn).await.unwrap();
        assert_eq!(
            id,
            arena_gift_bundle::bundle_id(&[a, c]),
            "one slot: the newest weapon"
        );
        claim(&mut conn, id).await.unwrap();
        // Ordered by milestone: weapon 2, weapon 1, participation.
        assert_eq!(
            granted_at(&mut conn).await,
            vec![Some(NOW), None, Some(NOW)]
        );
        let e = economy(&mut conn).await;
        assert_eq!(
            e.server_state
                .0
                .deferred_gift_gear
                .iter()
                .map(|d| d.quantity)
                .sum::<u64>(),
            8
        );
        assert_eq!(advertised(&mut conn).await, None, "no room: not offered");
    }

    /// Fewer free slots than the bundle's gear: the event armour fills the
    /// backpack to 95 % and files the rest for the deferred payout, under its
    /// own row; the every-25th-fight weapon (no rule) is paid regardless.
    #[tokio::test]
    async fn overflow_gear_is_filed_for_the_deferred_payout() {
        let Some(mut conn) = fixture(112).await else {
            return;
        };
        let a = mint(&mut conn, 0).await;
        let m = Uuid::from_u128(0x6025);
        diesel::sql_query(
            "INSERT INTO arena_fight_gifts (id, user_id, character_id, milestone, item, created_at) \
             VALUES ($1, $2, $3, 25, $4, $5)",
        )
        .bind::<diesel::sql_types::Uuid, _>(m)
        .bind::<diesel::sql_types::Uuid, _>(USER)
        .bind::<diesel::sql_types::Uuid, _>(CHAR)
        .bind::<diesel::sql_types::Jsonb, _>(serde_json::to_value(E.weapon_gift(USER, 1)).unwrap())
        .bind::<diesel::sql_types::BigInt, _>(NOW - 100)
        .execute(&mut conn)
        .await
        .unwrap();
        let id = advertised(&mut conn).await.unwrap();
        assert_eq!(id, arena_gift_bundle::bundle_id(&[a, m]));
        let paid = claim(&mut conn, id).await.unwrap();
        assert_eq!(
            paid.reward.items.len(),
            3,
            "2 armour pieces (to 114) and the weapon"
        );
        assert_eq!(
            paid.reward.stackable_items.get(&BEACON_DECORATION),
            Some(&2)
        );
        let e = economy(&mut conn).await;
        assert_eq!(e.inventory.0.backpack.items.0.len(), 115);
        let owed = &e.server_state.0.deferred_gift_gear;
        assert_eq!(owed.iter().map(|d| d.quantity).sum::<u64>(), 6);
        assert!(
            owed.iter()
                .all(|d| d.gift_id == a && d.payable_from_secs == E.closes_at_secs)
        );
        assert_eq!(granted_at(&mut conn).await, vec![Some(NOW), Some(NOW)]);
    }

    /// A row claimed singly (the legacy banner a client still caches) while a
    /// bundle naming it is out: the single claim stands, the bundle is refused
    /// without paying, and the row left over is offered under its own id.
    #[tokio::test]
    async fn a_row_claimed_singly_meanwhile_is_not_paid_twice() {
        let Some(mut conn) = fixture(0).await else {
            return;
        };
        let a = mint(&mut conn, 0).await;
        let b = mint(&mut conn, 1).await;
        let id = advertised(&mut conn).await.unwrap();
        assert!(
            arena_fight_gift::mark_granted(&mut conn, a, NOW - 5)
                .await
                .unwrap()
        );
        assert_eq!(
            claim(&mut conn, id).await.err().unwrap().status_code(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            economy(&mut conn).await.inventory.0.backpack.items.0.len(),
            0
        );
        assert_eq!(
            advertised(&mut conn).await,
            Some(b),
            "the lone row keeps its own id"
        );
        // A single grant is no bundle.
        let granted = arena_fight_gift::granted_in_bundles(&mut conn, CHAR)
            .await
            .unwrap();
        assert!(granted.is_empty());
    }

    /// Two claims of the same bundle at once, on two connections: the second
    /// waits on the row locks and, once the first commits, pays nothing.
    #[tokio::test]
    async fn racing_claims_pay_once() {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
            eprintln!("TEST_DATABASE_URL unset; skipping");
            return;
        };
        let name = format!("t{}", Uuid::new_v4().simple());
        let mut first = AsyncPgConnection::establish(&url).await.unwrap();
        schema(&mut first, &name, false).await;
        character(&mut first, 0).await;
        let a = mint(&mut first, 0).await;
        let b = mint(&mut first, 1).await;
        let id = arena_gift_bundle::bundle_id(&[a, b]);
        let mut second = AsyncPgConnection::establish(&url).await.unwrap();
        second
            .batch_execute(&format!("SET search_path TO {name}"))
            .await
            .unwrap();

        first.batch_execute("BEGIN").await.unwrap();
        claim(&mut first, id).await.unwrap();
        let racer = tokio::spawn(async move {
            second.batch_execute("BEGIN").await.unwrap();
            let result = claim(&mut second, id).await.map(|r| r.reward.items.len());
            second.batch_execute("COMMIT").await.unwrap();
            result.map_err(|e| e.status_code())
        });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(
            !racer.is_finished(),
            "the second claim waits on the row locks"
        );
        first.batch_execute("COMMIT").await.unwrap();
        let second_result = racer.await.unwrap();

        let paid = economy(&mut first).await.inventory.0.backpack.items.0.len();
        let rows = granted_at(&mut first).await;
        first
            .batch_execute(&format!("DROP SCHEMA {name} CASCADE"))
            .await
            .unwrap();
        assert_eq!(second_result, Err(StatusCode::CONFLICT));
        assert_eq!(paid, 9, "paid once");
        assert_eq!(rows, vec![Some(NOW), Some(NOW)]);
    }

    /// #907: the website's weapon-class table, and the account's choice.
    async fn choose(conn: &mut AsyncPgConnection, light: bool, versatile: bool, heavy: bool) {
        diesel::sql_query(include_str!(
            "../../migrations/2026-12-11-000001-0000_arena_weapon_gift_classes/up.sql"
        ))
        .execute(conn)
        .await
        .unwrap();
        crate::arena::weapon_gift_classes::set_classes(
            conn,
            USER,
            crate::arena::weapon_gift_classes::WeaponGiftClasses {
                light,
                versatile,
                heavy,
            },
        )
        .await
        .unwrap();
    }

    fn template_of(item: &serde_json::Value) -> Uuid {
        serde_json::from_value::<blades_lib::static_data::GiftItem>(item.clone())
            .unwrap()
            .item_template_id
    }

    fn is_heavy(template: Uuid) -> bool {
        let set = &crate::arena::arena_fight_gift::MONTHLY_WEAPON_SETS[E.weapon_set].1;
        let slot = set.iter().position(|w| w.0 == template).unwrap();
        crate::arena::arena_fight_gift::SET_SLOT_CLASSES[slot]
            == crate::arena::combat::gamedata::WeaponClass::Heavy
    }

    /// #907: weapons minted before the player chose Heavy (as HauDrauf's two
    /// from the 26 Dec Free for All) are viewed AND paid as heavy weapons — the
    /// same ones — with no manual write; the claimed rows then keep them, even
    /// after the choice changes again.
    #[tokio::test]
    async fn a_pending_event_weapon_follows_the_class_choice() {
        let Some(mut conn) = fixture(0).await else {
            return;
        };
        let light = crate::arena::weapon_gift_classes::WeaponGiftClasses {
            light: true,
            versatile: false,
            heavy: false,
        };
        // Minted as the old shuffled order: make sure at least one is not heavy.
        let a = mint(&mut conn, 1).await;
        let b = mint(&mut conn, 2).await;
        let c = mint(&mut conn, 3).await;
        let minted: Vec<Uuid> = (1..=3).map(|k| E.weapon_for(USER, k).0).collect();
        assert!(
            minted.iter().any(|t| !is_heavy(*t)),
            "fixture: a non-heavy weapon"
        );
        choose(&mut conn, false, false, true).await;

        // The view: the pending rows (feed + bundle view) and the single gift.
        let pending = arena_fight_gift::pending_for_live_alt(&mut conn, CHAR)
            .await
            .unwrap();
        // Newest weapon first (the feed's milestone order).
        let viewed: Vec<Uuid> = pending.iter().rev().map(|r| template_of(&r.item)).collect();
        assert_eq!(pending.iter().map(|r| r.id).collect::<Vec<_>>(), [c, b, a]);
        let want: Vec<Uuid> = (1..=3)
            .map(|k| {
                E.weapon_for_classes(
                    USER,
                    k,
                    crate::arena::weapon_gift_classes::WeaponGiftClasses {
                        light: false,
                        versatile: false,
                        heavy: true,
                    },
                )
                .0
            })
            .collect();
        assert_eq!(viewed, want);
        assert!(viewed.iter().all(|t| is_heavy(*t)), "all heavy");
        let single = arena_fight_gift::find(&mut conn, a, CHAR, false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            template_of(&single.item),
            viewed[0],
            "single view == bundle view"
        );

        // The claim pays exactly what was viewed.
        let id = advertised(&mut conn).await.unwrap();
        let paid = claim(&mut conn, id)
            .await
            .unwrap_or_else(|e| panic!("{e:?}"));
        let mut paid: Vec<Uuid> = paid
            .reward
            .items
            .iter()
            .map(|i| i.item.item_template_id)
            .collect();
        let mut seen = viewed.clone();
        paid.sort();
        seen.sort();
        assert_eq!(paid, seen, "claim == view");
        assert_eq!(granted_at(&mut conn).await, vec![Some(NOW); 3]);

        // Granted rows stay as paid, whatever the choice says now.
        choose(&mut conn, light.light, light.versatile, light.heavy).await;
        for (id, t) in [a, b, c].into_iter().zip(&viewed) {
            let row = arena_fight_gift::find(&mut conn, id, CHAR, false)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(template_of(&row.item), *t, "granted row untouched");
        }
        assert_eq!(
            arena_fight_gift::resolve_event_weapons_for_user(&mut conn, USER)
                .await
                .unwrap(),
            0,
            "nothing pending to re-resolve"
        );
    }

    /// #907: with no choice stored a pending weapon stays as minted, and the
    /// participation gift is never touched; a later choice re-resolves it,
    /// and so does changing it back.
    #[tokio::test]
    async fn no_choice_leaves_pending_weapons_as_minted() {
        let Some(mut conn) = fixture(0).await else {
            return;
        };
        let p = mint(&mut conn, 0).await;
        let w = mint(&mut conn, 1).await;
        let as_minted = serde_json::to_value(E.participation_gift()).unwrap();
        let rows = arena_fight_gift::pending_for_live_alt(&mut conn, CHAR)
            .await
            .unwrap();
        // Newest milestone first: the weapon, then the participation gift.
        assert_eq!((rows[0].id, rows[1].id), (w, p));
        assert_eq!(rows[1].item, as_minted);
        assert_eq!(template_of(&rows[0].item), E.weapon_for(USER, 1).0);

        // A choice made on the website rewrites the pending weapon at once.
        choose(&mut conn, true, false, false).await;
        let changed = arena_fight_gift::resolve_event_weapons_for_user(&mut conn, USER)
            .await
            .unwrap();
        let light = crate::arena::weapon_gift_classes::WeaponGiftClasses {
            light: true,
            versatile: false,
            heavy: false,
        };
        let row = arena_fight_gift::find(&mut conn, w, CHAR, false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            template_of(&row.item),
            E.weapon_for_classes(USER, 1, light).0
        );
        assert_eq!(
            changed,
            usize::from(E.weapon_for(USER, 1) != E.weapon_for_classes(USER, 1, light))
        );
        // All three again = the shuffled order, as minted.
        choose(&mut conn, true, true, true).await;
        let row = arena_fight_gift::find(&mut conn, w, CHAR, false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(template_of(&row.item), E.weapon_for(USER, 1).0);
        let rows = arena_fight_gift::pending_for_live_alt(&mut conn, CHAR)
            .await
            .unwrap();
        assert_eq!(rows[1].item, as_minted, "participation gift untouched");
    }
}

#[cfg(test)]
mod makeup_door_tests {
    use super::*;
    use blades_lib::features::repair::RepairData;
    use blades_lib::server_state::ServerState;
    use blades_lib::user_data::{Backpack, CompleteInventory, Loadout, Treasury};
    use std::collections::HashMap;

    fn static_json(name: &str) -> serde_json::Value {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../deploy/static");
        serde_json::from_slice(&std::fs::read(dir.join(name)).expect(name)).expect(name)
    }

    fn inventory() -> CompleteInventory {
        CompleteInventory {
            backpack: Backpack::default(),
            loadout: Loadout::default(),
            treasury: Treasury::default(),
            overflow_treasury: Treasury::default(),
            backpack_version: 0,
            treasury_version: 0,
        }
    }

    /// THE DAY-24 MAKE-UP: the claim hands over the gems and everything else
    /// of the door, and NONE of its 12 armour pieces — they are filed whole in
    /// `deferredGiftGear` under the door's id (so its 3-free-slots rule pays
    /// them out), whatever room the backpack has. The reward matches the view.
    #[test]
    fn the_day_24_makeup_files_every_armour_piece_for_the_payout() {
        let items: HashMap<Uuid, blades_lib::game_data::GameDataItem> =
            serde_json::from_value(static_json("parsed.json")["items_template"].clone()).unwrap();
        let repair = RepairData::from_json(
            &static_json("item_durability.json"),
            &static_json("repair_costs.json"),
        );
        let door = december_2026::gift(december_2026::door_gift_id(24)).unwrap();
        let gear_in_door: u64 = door
            .items
            .iter()
            .filter(|l| gifts::is_gear_line(l.item_template_id, &items))
            .map(|l| l.quantity)
            .sum();
        assert_eq!(gear_in_door, 12, "three Divine Dark Seducer sets");

        let mut state = ServerState::default();
        let (reward, filed) = makeup_reward(
            24,
            door,
            &items,
            &repair,
            &inventory(),
            &mut state,
            Uuid::nil(),
        )
        .unwrap();
        assert_eq!(filed, 12);
        assert!(reward.items.is_empty(), "no gear handed over by the claim");
        assert_eq!(reward.currencies[&blades_lib::economy::GEMS], 1_200);
        assert_eq!(gift_capacity::owed(&state.deferred_gift_gear), 12);
        assert!(
            state
                .deferred_gift_gear
                .iter()
                .all(|d| d.gift_id == december_2026::door_gift_id(24)
                    && d.payable_from_secs == december_2026::DEFERRED_ARMOR_FROM_SECS)
        );
        // The payout of the filed armour keeps to the door's own limit.
        assert_eq!(
            gift_capacity::rule_for(state.deferred_gift_gear[0].gift_id).map(|r| r.limit),
            Some(december_2026::ARMOR_GEAR_LIMIT)
        );

        // The view lists exactly what the claim hands over: no gear lines, the
        // rest of the door in full.
        let view = december_2026::makeup_def(24, door, &items);
        let listed_stack: u64 = view
            .items
            .iter()
            .filter(|l| !blades_lib::economy::is_currency(l.item_template_id))
            .map(|l| l.quantity)
            .sum();
        let paid_stack: u64 = reward.stackable_items.values().sum();
        assert_eq!(listed_stack, paid_stack);
    }

    /// A door without armour is made up whole and files nothing.
    #[test]
    fn a_door_without_armour_is_made_up_whole() {
        let items: HashMap<Uuid, blades_lib::game_data::GameDataItem> =
            serde_json::from_value(static_json("parsed.json")["items_template"].clone()).unwrap();
        let repair = RepairData::from_json(
            &static_json("item_durability.json"),
            &static_json("repair_costs.json"),
        );
        let door = december_2026::gift(december_2026::door_gift_id(13)).unwrap();
        let mut state = ServerState::default();
        let (reward, filed) = makeup_reward(
            13,
            door,
            &items,
            &repair,
            &inventory(),
            &mut state,
            Uuid::nil(),
        )
        .unwrap();
        assert_eq!(filed, 0);
        assert!(state.deferred_gift_gear.is_empty());
        assert!(!reward.is_empty());
    }
}
