//! Supporter agents against a real Postgres (skipped without `TEST_DATABASE_URL`;
//! CI sets it). Every test runs in its own private schema inside a test
//! transaction, so nothing is left behind.
//!
//! The properties checked are the owner's principles: the agents only ever touch
//! the requesting player's own character, never sell an equipped item, never let
//! a merchant or the player go below zero, refuse rather than guess when the
//! character no longer matches what the page showed, never act twice for one
//! request, and can always undo the last action.

use super::*;
use bb8::Pool;
use blades_lib::economy::RewardGrant;
use blades_lib::features::merchant::SellPrices;
use blades_lib::server_state::ServerState;
use blades_lib::static_data::{ShopBundle, StaticData};
use blades_lib::user_data::{
    Backpack, CompleteCharacter, CompleteInventory, CompleteWallet, ItemPropertiesAll, Loadout,
    SingleEquippedItem, Treasury,
};
use diesel_async::pooled_connection::AsyncDieselConnectionManager;

pub(crate) const USER: Uuid = Uuid::from_u128(0xA11CE);
pub(crate) const CHAR: Uuid = Uuid::from_u128(0xA11CE_C);
pub(crate) const OTHER_USER: Uuid = Uuid::from_u128(0xB0B);
const OTHER_CHAR: Uuid = Uuid::from_u128(0xB0B_C);
const MATE_USER: Uuid = Uuid::from_u128(0xCA7);
const MATE_CHAR: Uuid = Uuid::from_u128(0xCA7_C);

/// An ordinary sellable sword (100 gold to a merchant with the gold).
pub(crate) const SWORD: Uuid = Uuid::from_u128(0x5_0000);
/// A real APK template with a salvage recipe (Captain Kordan's Saber: level 0
/// yields 2-3 and 1-2 of two materials).
pub(crate) const SABER: Uuid = uuid::uuid!("ebea463a-8084-400c-b583-6fab3fab0258");
const POTION: Uuid = Uuid::from_u128(0x6_0000);
const SALT: Uuid = Uuid::from_u128(0x7_0000);

const MY_FORGE: Uuid = Uuid::from_u128(0xF0);
const MY_ALCH: Uuid = Uuid::from_u128(0xF1);
const MATE_ENCH: Uuid = Uuid::from_u128(0xF2);
const SALT_BUNDLE: Uuid = Uuid::from_u128(0xB_0001);
const MATE_CATALOG: Uuid = Uuid::from_u128(0xCA7A);

pub(crate) const NOW: i64 = 1_800_000_000_000;

pub(crate) fn sword(n: u128) -> Uuid {
    Uuid::from_u128(0x1_0000 + n)
}
pub(crate) fn saber(n: u128) -> Uuid {
    Uuid::from_u128(0x2_0000 + n)
}

fn item(t: Uuid, temper: u64) -> Item {
    Item {
        item_template_id: t,
        grade: None,
        tempering_level: temper,
        durability: 100.0,
        properties: ItemPropertiesAll::default(),
        arcane_tier: None,
    }
}

pub(crate) fn exp(id: Uuid, t: Uuid) -> ItemExpectation {
    ItemExpectation {
        id,
        template_id: t,
        tempering_level: 0,
    }
}

fn town(vendors: &[(Uuid, Uuid)]) -> Value {
    let buildings: serde_json::Map<String, Value> = vendors
        .iter()
        .map(|(id, t)| {
            (
                id.to_string(),
                json!({"id": id, "typeId": t, "level": 5, "state": "NORMAL"}),
            )
        })
        .collect();
    json!({"districts": [{"segments": {"s1": {"buildings": buildings}}}]})
}

fn live_window(catalog: Uuid, gold: u64, bundles: Vec<(Uuid, u64)>) -> MerchantWindow {
    MerchantWindow {
        catalog_id: catalog,
        template_id: Uuid::nil(),
        start_ms: NOW - 1_000,
        expiration_ms: NOW + 3_600_000,
        bundles,
        wallet_gold: gold,
        ..Default::default()
    }
}

async fn globals(
    mut static_data: StaticData,
    game_data: Option<blades_lib::game_data::GameData>,
) -> Option<Arc<ServerGlobal>> {
    let url = std::env::var("TEST_DATABASE_URL").ok()?;
    let db_pool = Pool::builder()
        .max_size(2)
        .build(AsyncDieselConnectionManager::<AsyncPgConnection>::new(url))
        .await
        .ok()?;
    let db_pool: crate::DbPool = db_pool.into();
    let null = Value::Null;
    let mut grant = RewardGrant::default();
    grant.stackable_items.insert(SALT, 5);
    static_data.shop_bundles.insert(
        SALT_BUNDLE,
        ShopBundle {
            currency_id: None,
            price: 300,
            grant,
        },
    );
    let g = Arc::new(ServerGlobal {
        db_pool: db_pool.clone(),
        session_store: crate::session::SessionStore::new(std::time::Duration::from_secs(3600)),
        static_data_path: std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../deploy/static"),
        game_data: game_data.unwrap_or_else(|| {
            serde_json::from_value(json!({
                "items_template": {}, "interactables": {}, "quests": {}, "dungeons": {}
            }))
            .unwrap()
        }),
        static_data,
        repair_data: blades_lib::features::repair::RepairData::from_json(&null, &null),
        building_upgrades: null.clone(),
        style_prestige: null.clone(),
        skip_time_costs: None,
        job_pools: null.clone(),
        appearance_change_cost: null.clone(),
        shop_stock: Default::default(),
        sell_prices: SellPrices::from_json(
            &json!({
                SWORD.to_string(): {"sellValue": 100},
                SABER.to_string(): {"sellValue": 40},
                POTION.to_string(): {"sellValue": 10},
            }),
            &json!({}),
        ),
        level_up_data: blades_lib::features::level_up::LevelUpData::from_json(&null),
        event_quests: crate::event_quests::EventQuestData::from_json(&null),
        arena: crate::arena::matchmaker::ArenaGlobal::start(
            crate::arena::config::ArenaConfig::from_env(),
            db_pool,
        ),
        arena_import_token: None,
        arena_debug_token: None,
        dev_login_user_id: None,
    });
    // The matchmaker ends the process when the last ServerGlobal drops.
    std::mem::forget(g.clone());
    Some(g)
}

#[allow(clippy::too_many_arguments)]
async fn insert_character(
    conn: &mut AsyncPgConnection,
    user: Uuid,
    id: Uuid,
    gold: u64,
    inventory: CompleteInventory,
    town: Value,
    shops: HashMap<Uuid, MerchantWindow>,
) {
    let character = CompleteCharacter {
        name: format!("char-{}", id.simple()),
        level: 30,
        ..CompleteCharacter::default()
    };
    let mut wallet = CompleteWallet::default();
    wallet.credit(GOLD, gold);
    let state = ServerState {
        shops,
        ..ServerState::default()
    };
    diesel::sql_query("INSERT INTO users (id) VALUES ($1) ON CONFLICT DO NOTHING")
        .bind::<diesel::sql_types::Uuid, _>(user)
        .execute(conn)
        .await
        .unwrap();
    diesel::sql_query(
        "INSERT INTO characters (id, user_id, character, wallet, inventory, town, server_state) \
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind::<diesel::sql_types::Uuid, _>(id)
    .bind::<diesel::sql_types::Uuid, _>(user)
    .bind::<diesel::sql_types::Jsonb, _>(serde_json::to_value(character).unwrap())
    .bind::<diesel::sql_types::Jsonb, _>(serde_json::to_value(wallet).unwrap())
    .bind::<diesel::sql_types::Jsonb, _>(serde_json::to_value(inventory).unwrap())
    .bind::<diesel::sql_types::Jsonb, _>(town)
    .bind::<diesel::sql_types::Jsonb, _>(serde_json::to_value(state).unwrap())
    .execute(conn)
    .await
    .unwrap();
}

pub(crate) fn inventory() -> CompleteInventory {
    let mut inv = CompleteInventory {
        backpack: Backpack::default(),
        loadout: Loadout::default(),
        treasury: Treasury::default(),
        overflow_treasury: Treasury::default(),
        backpack_version: 7,
        treasury_version: 0,
    };
    for n in 0..3 {
        inv.backpack.items.0.insert(sword(n), item(SWORD, 0));
    }
    for n in 0..2 {
        inv.backpack.items.0.insert(saber(n), item(SABER, 0));
    }
    inv.backpack.stackable_items.add(POTION, 20);
    // The worn sword.
    let slot = Uuid::from_u128(0x5107);
    inv.loadout.equipped_items.0.insert(
        slot,
        SingleEquippedItem {
            id: sword(99),
            slot,
            item: item(SWORD, 0),
        },
    );
    inv
}

/// A private schema with the tables the agents read, the player (two
/// merchants: 150 + 60 gold), another player, and a guildmate whose Enchanter
/// stocks salts.
pub(crate) async fn fixture() -> Option<(Arc<ServerGlobal>, AsyncPgConnection)> {
    fixture_with(StaticData::default(), None).await
}

/// [`fixture`] with the server's static data set to `static_data` (the store
/// tests load the shipped catalogue).
pub(crate) async fn fixture_with(
    static_data: StaticData,
    game_data: Option<blades_lib::game_data::GameData>,
) -> Option<(Arc<ServerGlobal>, AsyncPgConnection)> {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("SKIP: TEST_DATABASE_URL unset — supporter agents NOT verified");
        return None;
    };
    let g = globals(static_data, game_data).await?;
    let mut conn = AsyncPgConnection::establish(&url)
        .await
        .expect("TEST_DATABASE_URL is set but unreachable");
    conn.begin_test_transaction().await.unwrap();
    let schema = format!("t{}", Uuid::new_v4().simple());
    for stmt in [
        format!("CREATE SCHEMA {schema}"),
        format!("SET LOCAL search_path TO {schema}"),
        "CREATE TABLE users (id UUID PRIMARY KEY)".into(),
        "CREATE TABLE characters (id UUID PRIMARY KEY, user_id UUID NOT NULL, \
         character JSONB NOT NULL, data JSONB NOT NULL DEFAULT '{}', \
         inventory JSONB NOT NULL, wallet JSONB NOT NULL, town JSONB, \
         server_state JSONB NOT NULL, source_alt_uuid UUID)"
            .into(),
        "CREATE TABLE guild_members (guild_id TEXT NOT NULL, user_id UUID NOT NULL, \
         character_id UUID NOT NULL, rank TEXT NOT NULL, join_date BIGINT NOT NULL, \
         PRIMARY KEY (guild_id, user_id))"
            .into(),
        "CREATE TABLE guild_alt_seats (guild_id TEXT, user_id UUID, member_id UUID, \
         rank TEXT, join_date BIGINT, alt_key TEXT)"
            .into(),
        "CREATE TABLE character_versions (id UUID PRIMARY KEY, character_id UUID NOT NULL, \
         user_id UUID NOT NULL, source_alt_uuid UUID, name TEXT NOT NULL DEFAULT '', \
         level INT NOT NULL DEFAULT 0, character JSONB NOT NULL, data JSONB NOT NULL DEFAULT '{}', \
         inventory JSONB NOT NULL, wallet JSONB NOT NULL, town JSONB, \
         server_state JSONB NOT NULL, reason TEXT NOT NULL DEFAULT '', saved_at BIGINT NOT NULL)"
            .into(),
        "CREATE TABLE alt_member_ids (member_id UUID PRIMARY KEY, user_id UUID NOT NULL, \
         alt_key UUID NOT NULL, character_id UUID)"
            .into(),
    ] {
        diesel::sql_query(stmt).execute(&mut conn).await.unwrap();
    }
    insert_character(
        &mut conn,
        USER,
        CHAR,
        1_000,
        inventory(),
        town(&[(MY_FORGE, FORGE), (MY_ALCH, ALCHEMIST)]),
        HashMap::from([
            (MY_FORGE, live_window(Uuid::from_u128(0xC1), 150, vec![])),
            (MY_ALCH, live_window(Uuid::from_u128(0xC2), 60, vec![])),
        ]),
    )
    .await;
    insert_character(
        &mut conn,
        OTHER_USER,
        OTHER_CHAR,
        5,
        inventory(),
        town(&[]),
        HashMap::new(),
    )
    .await;
    insert_character(
        &mut conn,
        MATE_USER,
        MATE_CHAR,
        0,
        inventory(),
        town(&[(MATE_ENCH, ENCHANTER)]),
        HashMap::from([(
            MATE_ENCH,
            live_window(MATE_CATALOG, 500, vec![(SALT_BUNDLE, 3)]),
        )]),
    )
    .await;
    for (u, c) in [(USER, CHAR), (MATE_USER, MATE_CHAR)] {
        diesel::sql_query(
            "INSERT INTO guild_members (guild_id, user_id, character_id, rank, join_date) \
             VALUES ('g1', $1, $2, 'MEMBER', 0)",
        )
        .bind::<diesel::sql_types::Uuid, _>(u)
        .bind::<diesel::sql_types::Uuid, _>(c)
        .execute(&mut conn)
        .await
        .unwrap();
    }
    Some((g, conn))
}

pub(crate) async fn row(
    conn: &mut AsyncPgConnection,
    user: Uuid,
    id: Uuid,
) -> CharacterDbEntryShop {
    load_row(conn, user, Some(id), false).await.unwrap()
}

pub(crate) fn sell_req(items: Vec<ItemExpectation>, stacks: Vec<StackExpectation>) -> LinesRequest {
    LinesRequest {
        user_id: USER,
        character_id: CHAR,
        alt_uuid: None,
        request_id: Some(Uuid::new_v4()),
        items,
        stackables: stacks,
        quoted_total: None,
    }
}

pub(crate) fn refusal(e: AgentError) -> Value {
    match e {
        AgentError::Refused(v) => v,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[actix_web::test]
async fn supporter_agents_sell_now_pays_what_the_game_pays_once_and_undoes() {
    let Some((g, mut conn)) = fixture().await else {
        return;
    };
    let mut req = sell_req(
        vec![exp(sword(0), SWORD), exp(sword(1), SWORD)],
        vec![StackExpectation {
            template_id: POTION,
            count: 5,
            held: 20,
        }],
    );
    let quote = quote_core(&mut conn, &g, &req, NOW).await.unwrap();
    assert_eq!(quote.asking_total, 250);
    assert_eq!(
        quote.total, 210,
        "150 + 60 gold is all the two merchants hold"
    );
    req.quoted_total = Some(quote.total);

    let sold = sell_core(&mut conn, &g, &req, NOW).await.unwrap();
    assert!(!sold.replayed);
    assert_eq!(sold.action.gold_received, 210);
    let after = row(&mut conn, USER, CHAR).await;
    assert_eq!(after.wallet.0.balance(GOLD), 1_210);
    assert!(!after.inventory.0.backpack.items.0.contains_key(&sword(0)));
    assert_eq!(after.inventory.0.backpack.stackable_items.count(POTION), 15);
    assert_eq!(
        after.inventory.0.backpack_version, 8,
        "the game's backpack counter moved"
    );
    for w in after.server_state.0.shops.values() {
        assert_eq!(
            w.remaining_budget(),
            0,
            "a merchant never pays more than it holds"
        );
    }

    // The same request again: the first answer, nothing sold twice.
    let again = sell_core(&mut conn, &g, &req, NOW + 10).await.unwrap();
    assert!(again.replayed);
    assert_eq!(
        row(&mut conn, USER, CHAR).await.wallet.0.balance(GOLD),
        1_210
    );

    // Undo puts everything back and closes the game's buyback slots.
    let undo = UndoRequest {
        user_id: USER,
        character_id: CHAR,
        alt_uuid: None,
        action_id: sold.action.id,
    };
    undo_core(&mut conn, &undo, NOW + 20).await.unwrap();
    let back = row(&mut conn, USER, CHAR).await;
    assert_eq!(back.wallet.0.balance(GOLD), 1_000);
    assert!(back.inventory.0.backpack.items.0.contains_key(&sword(0)));
    assert!(back.inventory.0.backpack.items.0.contains_key(&sword(1)));
    assert_eq!(back.inventory.0.backpack.stackable_items.count(POTION), 20);
    assert!(
        back.server_state
            .0
            .shops
            .values()
            .all(|w| w.buybacks.is_empty())
    );
    assert_eq!(back.server_state.0.shops[&MY_FORGE].remaining_budget(), 150);
    let twice = undo_core(&mut conn, &undo, NOW + 30).await.unwrap_err();
    assert_eq!(refusal(twice)["reason"], "alreadyUndone");
}

#[actix_web::test]
async fn supporter_agents_refuse_rather_than_guess() {
    let Some((g, mut conn)) = fixture().await else {
        return;
    };
    // Never an equipped item.
    let e = sell_core(
        &mut conn,
        &g,
        &sell_req(vec![exp(sword(99), SWORD)], vec![]),
        NOW,
    )
    .await
    .unwrap_err();
    assert_eq!(refusal(e)["reason"], "equipped");
    // Not what the page showed (re-tempered since).
    let mut changed = exp(sword(0), SWORD);
    changed.tempering_level = 2;
    let e = sell_core(&mut conn, &g, &sell_req(vec![changed], vec![]), NOW)
        .await
        .unwrap_err();
    assert_eq!(refusal(e)["reason"], "changed");
    // A stack whose count moved.
    let e = sell_core(
        &mut conn,
        &g,
        &sell_req(
            vec![],
            vec![StackExpectation {
                template_id: POTION,
                count: 1,
                held: 19,
            }],
        ),
        NOW,
    )
    .await
    .unwrap_err();
    assert_eq!(refusal(e)["reason"], "stackChanged");
    // The merchants would now pay less than quoted.
    let mut req = sell_req(vec![exp(sword(0), SWORD)], vec![]);
    req.quoted_total = Some(101);
    let e = sell_core(&mut conn, &g, &req, NOW).await.unwrap_err();
    assert_eq!(refusal(e)["reason"], "priceDropped");
    // A write without a request id cannot be made idempotent: refused.
    let mut req = sell_req(vec![exp(sword(0), SWORD)], vec![]);
    req.request_id = None;
    assert!(matches!(
        sell_core(&mut conn, &g, &req, NOW).await,
        Err(AgentError::BadRequest(_))
    ));

    let untouched = row(&mut conn, USER, CHAR).await;
    assert_eq!(untouched.wallet.0.balance(GOLD), 1_000);
    assert_eq!(untouched.inventory.0.backpack.items.0.len(), 5);
    assert!(untouched.server_state.0.supporter_agents.is_empty());
}

#[actix_web::test]
async fn supporter_agents_only_ever_touch_the_players_own_character() {
    let Some((g, mut conn)) = fixture().await else {
        return;
    };
    // Someone else's character id under my user: not found, nothing read.
    let mut req = sell_req(vec![exp(sword(0), SWORD)], vec![]);
    req.character_id = OTHER_CHAR;
    assert!(matches!(
        sell_core(&mut conn, &g, &req, NOW).await,
        Err(AgentError::NotFound(_))
    ));
    // My character id under another user: not found either.
    let mut req = sell_req(vec![exp(sword(0), SWORD)], vec![]);
    req.user_id = OTHER_USER;
    assert!(matches!(
        sell_core(&mut conn, &g, &req, NOW).await,
        Err(AgentError::NotFound(_))
    ));
    let undo = UndoRequest {
        user_id: OTHER_USER,
        character_id: CHAR,
        alt_uuid: None,
        action_id: Uuid::nil(),
    };
    assert!(matches!(
        undo_core(&mut conn, &undo, NOW).await,
        Err(AgentError::NotFound(_))
    ));
    // The state read is the requesting user's own row.
    let mut mine = load_row(&mut conn, USER, None, false).await.unwrap();
    let state = build_state(&g, &mut mine, None, NOW);
    assert_eq!(state.character.id, CHAR);
    assert_eq!(
        row(&mut conn, OTHER_USER, OTHER_CHAR)
            .await
            .wallet
            .0
            .balance(GOLD),
        5
    );
}

#[actix_web::test]
async fn supporter_agents_salvage_uses_the_game_table_and_undo_cannot_reroll() {
    let Some((g, mut conn)) = fixture().await else {
        return;
    };
    let req = sell_req(vec![exp(saber(0), SABER), exp(saber(1), SABER)], vec![]);
    let first = salvage_core(&mut conn, &g, &req, NOW).await.unwrap();
    let got: Vec<(Uuid, u64)> = first
        .received
        .as_ref()
        .unwrap()
        .iter()
        .map(|r| (r.template_id, r.count))
        .collect();
    assert_eq!(got.len(), 2);
    let total: u64 = got.iter().map(|(_, n)| n).sum();
    // Two sabers at tempering 0: each 2-3 + 1-2 → 6..=10 in all.
    assert!((6..=10).contains(&total), "{total}");
    let after = row(&mut conn, USER, CHAR).await;
    assert!(!after.inventory.0.backpack.items.0.contains_key(&saber(0)));

    undo_core(
        &mut conn,
        &UndoRequest {
            user_id: USER,
            character_id: CHAR,
            alt_uuid: None,
            action_id: first.action.id,
        },
        NOW + 1,
    )
    .await
    .unwrap();
    let back = row(&mut conn, USER, CHAR).await;
    assert!(back.inventory.0.backpack.items.0.contains_key(&saber(0)));
    for (t, _) in &got {
        assert_eq!(back.inventory.0.backpack.stackable_items.count(*t), 0);
    }

    // Salvaging the same items again yields exactly the same.
    let req2 = sell_req(vec![exp(saber(0), SABER), exp(saber(1), SABER)], vec![]);
    let second = salvage_core(&mut conn, &g, &req2, NOW + 2).await.unwrap();
    assert_eq!(
        second.undoable_until_ms,
        NOW + 2 + agents::SALVAGE_UNDO_WINDOW_MS,
        "a salvage is undoable for the game's 5-minute buyback window only"
    );
    let late = undo_core(
        &mut conn,
        &UndoRequest {
            user_id: USER,
            character_id: CHAR,
            alt_uuid: None,
            action_id: second.action.id,
        },
        NOW + 2 + agents::SALVAGE_UNDO_WINDOW_MS + 1,
    )
    .await
    .unwrap_err();
    assert_eq!(refusal(late)["reason"], "tooOld");
    let got2: Vec<(Uuid, u64)> = second
        .received
        .unwrap()
        .iter()
        .map(|r| (r.template_id, r.count))
        .collect();
    assert_eq!(got, got2);

    // An equipped item is never salvaged; a template with no recipe is refused.
    let e = salvage_core(
        &mut conn,
        &g,
        &sell_req(vec![exp(sword(99), SWORD)], vec![]),
        NOW,
    )
    .await
    .unwrap_err();
    assert_eq!(refusal(e)["reason"], "equipped");
    let e = salvage_core(
        &mut conn,
        &g,
        &sell_req(vec![exp(sword(0), SWORD)], vec![]),
        NOW,
    )
    .await
    .unwrap_err();
    assert_eq!(refusal(e)["reason"], "noSalvageRecipe");
}

#[actix_web::test]
async fn supporter_agents_undo_refuses_when_the_gold_is_spent() {
    let Some((g, mut conn)) = fixture().await else {
        return;
    };
    let sold = sell_core(
        &mut conn,
        &g,
        &sell_req(vec![exp(sword(0), SWORD)], vec![]),
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(sold.action.gold_received, 100);
    // The player spends everything in the game.
    let mut spent = row(&mut conn, USER, CHAR).await;
    spent.wallet.0 = CompleteWallet::default();
    spent.wallet.0.credit(GOLD, 40);
    shop::write_back(&mut conn, spent).await.unwrap();

    let e = undo_core(
        &mut conn,
        &UndoRequest {
            user_id: USER,
            character_id: CHAR,
            alt_uuid: None,
            action_id: sold.action.id,
        },
        NOW + 5,
    )
    .await
    .unwrap_err();
    assert_eq!(refusal(e)["reason"], "goldSpent");
    let still = row(&mut conn, USER, CHAR).await;
    assert!(!still.inventory.0.backpack.items.0.contains_key(&sword(0)));
    assert_eq!(still.wallet.0.balance(GOLD), 40, "never below zero");
}

#[actix_web::test]
async fn supporter_agents_queue_waits_for_full_price_and_can_be_cancelled() {
    let Some((g, mut conn)) = fixture().await else {
        return;
    };
    // Drain both merchants first so nothing can go at full price.
    let mut me = row(&mut conn, USER, CHAR).await;
    for w in me.server_state.0.shops.values_mut() {
        w.revenue_gold = -(w.wallet_gold as i64) + 50;
    }
    shop::write_back(&mut conn, me).await.unwrap();

    let req = sell_req(
        vec![exp(sword(0), SWORD), exp(sword(1), SWORD)],
        vec![StackExpectation {
            template_id: POTION,
            count: 20,
            held: 20,
        }],
    );
    let q = queue_core(&mut conn, &g, &req, false, NOW).await.unwrap();
    assert_eq!(q.queued, 3);
    // 50 + 50 gold left: no 100-gold sword can go at full price; potions can (10 each).
    let first = q.first_pass.expect("potions sold at full price");
    assert_eq!(first.items, 0);
    assert_eq!(first.stackable_units, 10);
    assert_eq!(first.gold_received, 100);

    // Queueing the same sword again is refused, not doubled.
    let e = queue_core(
        &mut conn,
        &g,
        &sell_req(vec![exp(sword(0), SWORD)], vec![]),
        false,
        NOW,
    )
    .await
    .unwrap_err();
    assert_eq!(refusal(e)["reason"], "duplicate");
    // A retried request is recognised.
    let again = queue_core(&mut conn, &g, &req, false, NOW).await.unwrap();
    assert!(again.replayed);

    // The merchants restock (a new window with 1,000 gold): the next pass sells
    // the swords at their full 100 and the remaining potions.
    let mut me = row(&mut conn, USER, CHAR).await;
    me.server_state
        .0
        .shops
        .insert(MY_FORGE, live_window(Uuid::from_u128(0xC3), 1_000, vec![]));
    shop::write_back(&mut conn, me).await.unwrap();
    let pass = queue_pass_core(&mut conn, &g, USER, CHAR, NOW + 1)
        .await
        .unwrap()
        .expect("sold after the restock");
    assert_eq!(pass.items, 2);
    assert_eq!(pass.gold_received, 2 * 100 + 10 * 10);
    let after = row(&mut conn, USER, CHAR).await;
    assert!(
        after
            .server_state
            .0
            .supporter_agents
            .queue
            .iter()
            .all(|l| !l.is_open())
    );
    assert_eq!(after.inventory.0.backpack.stackable_items.count(POTION), 0);

    // Cancel: queue a saber, cancel, a rich pass sells nothing.
    queue_core(
        &mut conn,
        &g,
        &sell_req(vec![exp(saber(0), SABER)], vec![]),
        true,
        NOW + 2,
    )
    .await
    .unwrap();
    cancel_core(
        &mut conn,
        &CancelRequest {
            user_id: USER,
            character_id: CHAR,
            alt_uuid: None,
            line_ids: vec![],
            clear_finished: false,
        },
    )
    .await
    .unwrap();
    assert!(
        queue_pass_core(&mut conn, &g, USER, CHAR, NOW + 3)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        row(&mut conn, USER, CHAR)
            .await
            .inventory
            .0
            .backpack
            .items
            .0
            .contains_key(&saber(0))
    );
}

fn buy_req(qty: u64, catalog: Uuid) -> BuyRequest {
    BuyRequest {
        user_id: USER,
        character_id: CHAR,
        alt_uuid: None,
        request_id: Uuid::new_v4(),
        owner_user_id: MATE_USER,
        owner_character_id: MATE_CHAR,
        shop_id: MATE_ENCH,
        catalog_id: catalog,
        bundles: vec![BuyLine {
            bundle_id: SALT_BUNDLE,
            quantity: qty,
            unit_price: 300,
        }],
    }
}

#[actix_web::test]
async fn supporter_agents_guild_shopping_follows_the_merchants_rules() {
    let Some((g, mut conn)) = fixture().await else {
        return;
    };
    let stock = guild_stock_core(&mut conn, &g, USER, None, NOW)
        .await
        .unwrap();
    assert!(stock.in_guild);
    assert_eq!(stock.towns.len(), 1);
    let offer = &stock.towns[0].merchants[0].offers[0];
    assert_eq!((offer.price, offer.remaining), (Some(300), 3));

    // Not more than the shelf holds; not with gold the player does not have.
    let e = buy_core(&mut conn, &g, &buy_req(4, MATE_CATALOG), NOW)
        .await
        .unwrap_err();
    assert_eq!(refusal(e)["reason"], "notEnoughStock");
    let e = buy_core(&mut conn, &g, &buy_req(3, Uuid::from_u128(1)), NOW)
        .await
        .unwrap_err();
    assert_eq!(refusal(e)["reason"], "restocked");

    let bought = buy_core(&mut conn, &g, &buy_req(2, MATE_CATALOG), NOW)
        .await
        .unwrap();
    assert_eq!(bought.action.gold_spent, 600);
    let me = row(&mut conn, USER, CHAR).await;
    assert_eq!(me.wallet.0.balance(GOLD), 400);
    assert_eq!(me.inventory.0.backpack.stackable_items.count(SALT), 10);
    // 400 gold left, 1 on the shelf: asking for 2 is refused whole.
    let e = buy_core(&mut conn, &g, &buy_req(2, MATE_CATALOG), NOW)
        .await
        .unwrap_err();
    assert_eq!(refusal(e)["reason"], "notEnoughStock");
    // The guildmate's own row: only its catalog is ever written; no gold moved.
    assert_eq!(
        row(&mut conn, MATE_USER, MATE_CHAR)
            .await
            .wallet
            .0
            .balance(GOLD),
        0
    );

    // Undo gives the gold and the stock back.
    undo_core(
        &mut conn,
        &UndoRequest {
            user_id: USER,
            character_id: CHAR,
            alt_uuid: None,
            action_id: bought.action.id,
        },
        NOW + 1,
    )
    .await
    .unwrap();
    let me = row(&mut conn, USER, CHAR).await;
    assert_eq!(me.wallet.0.balance(GOLD), 1_000);
    assert_eq!(me.inventory.0.backpack.stackable_items.count(SALT), 0);
    let stock = guild_stock_core(&mut conn, &g, USER, None, NOW + 2)
        .await
        .unwrap();
    assert_eq!(stock.towns[0].merchants[0].offers[0].remaining, 3);

    // Never below zero: with 100 gold a 300-gold offer is refused.
    let mut poor = row(&mut conn, USER, CHAR).await;
    poor.wallet.0 = CompleteWallet::default();
    poor.wallet.0.credit(GOLD, 100);
    shop::write_back(&mut conn, poor).await.unwrap();
    let e = buy_core(&mut conn, &g, &buy_req(1, MATE_CATALOG), NOW)
        .await
        .unwrap_err();
    assert_eq!(refusal(e)["reason"], "notEnoughGold");
    assert_eq!(row(&mut conn, USER, CHAR).await.wallet.0.balance(GOLD), 100);

    // Someone outside the guild cannot use it to shop in the guild's towns.
    let mut stranger = buy_req(1, MATE_CATALOG);
    stranger.user_id = OTHER_USER;
    stranger.character_id = OTHER_CHAR;
    let e = buy_core(&mut conn, &g, &stranger, NOW).await.unwrap_err();
    assert_eq!(refusal(e)["reason"], "notAGuildmate");
}

#[actix_web::test]
async fn supporter_agents_wait_while_the_game_is_open() {
    let store = crate::session::SessionStore::new(std::time::Duration::from_secs(3600));
    assert_eq!(game_open(&store, USER).await, None, "no session: closed");
    let s = Arc::new(crate::session::Session::new(
        USER,
        Uuid::new_v4(),
        std::time::Duration::from_secs(3600),
    ));
    store.insert_existing(Uuid::new_v4(), s.clone());
    assert!(
        game_open(&store, USER).await.is_some(),
        "a request just now: open"
    );
    s.last_request_unix.store(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            - GAME_OPEN_GRACE_SECS
            - 5,
        std::sync::atomic::Ordering::Relaxed,
    );
    assert_eq!(
        game_open(&store, USER).await,
        None,
        "quiet for ten minutes: closed"
    );
    assert_eq!(game_open(&store, OTHER_USER).await, None);
}

#[test]
fn vendor_buildings_finds_only_trading_merchants() {
    let mut t = town(&[(MY_FORGE, FORGE), (MY_ALCH, ALCHEMIST)]);
    t["districts"][0]["segments"]["s1"]["buildings"]["x"] =
        json!({"id": Uuid::from_u128(9), "typeId": Uuid::from_u128(77), "level": 1});
    t["districts"][0]["segments"]["s1"]["buildings"][MY_ALCH.to_string()]["state"] =
        json!("UPGRADING");
    let v = vendor_buildings(&t);
    assert_eq!(v.len(), 2, "the non-merchant building is not listed");
    assert_eq!(v.iter().filter(|v| v.state == "NORMAL").count(), 1);
}

// ---------------------------------------------------------------------------
// Parked alts (board item 45: "Meine Alts erscheinen nicht in der Liste")
// ---------------------------------------------------------------------------

pub(crate) const LIVE_ALT: Uuid = Uuid::from_u128(0xA17_0001);
pub(crate) const PARKED_ALT: Uuid = Uuid::from_u128(0xA17_0002);
const OTHER_ALT: Uuid = Uuid::from_u128(0xA17_0003);
pub(crate) const NEWEST: Uuid = Uuid::from_u128(0x7E5_0002);
const OLDER: Uuid = Uuid::from_u128(0x7E5_0001);

/// A kept version of an alt, with `server_state` carrying keys the typed
/// struct does not model (what a switch restores).
pub(crate) async fn insert_version(
    conn: &mut AsyncPgConnection,
    id: Uuid,
    user: Uuid,
    character_id: Uuid,
    alt: Uuid,
    gold: u64,
    saved_at: i64,
) {
    let character = CompleteCharacter {
        name: format!("alt-{}", alt.simple()),
        level: 12,
        ..CompleteCharacter::default()
    };
    let mut wallet = CompleteWallet::default();
    wallet.credit(GOLD, gold);
    let mut state = serde_json::to_value(ServerState::default()).unwrap();
    state["parkedQuests"] = json!([{"id": "q1"}]);
    state["parkedGuildRemovals"] = json!(["g-old"]);
    diesel::sql_query(
        "INSERT INTO character_versions (id, character_id, user_id, source_alt_uuid, character, \
         inventory, wallet, town, server_state, saved_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)",
    )
    .bind::<diesel::sql_types::Uuid, _>(id)
    .bind::<diesel::sql_types::Uuid, _>(character_id)
    .bind::<diesel::sql_types::Uuid, _>(user)
    .bind::<diesel::sql_types::Uuid, _>(alt)
    .bind::<diesel::sql_types::Jsonb, _>(serde_json::to_value(character).unwrap())
    .bind::<diesel::sql_types::Jsonb, _>(serde_json::to_value(inventory()).unwrap())
    .bind::<diesel::sql_types::Jsonb, _>(serde_json::to_value(wallet).unwrap())
    .bind::<diesel::sql_types::Jsonb, _>(town(&[]))
    .bind::<diesel::sql_types::Jsonb, _>(state)
    .bind::<diesel::sql_types::BigInt, _>(saved_at)
    .execute(conn)
    .await
    .unwrap();
}

pub(crate) async fn version(conn: &mut AsyncPgConnection, id: Uuid) -> (u64, u64, Value) {
    #[derive(QueryableByName)]
    struct V {
        #[diesel(sql_type = diesel::sql_types::Jsonb)]
        wallet: Value,
        #[diesel(sql_type = diesel::sql_types::Jsonb)]
        inventory: Value,
        #[diesel(sql_type = diesel::sql_types::Jsonb)]
        server_state: Value,
    }
    let v: V = diesel::sql_query(
        "SELECT wallet, inventory, server_state FROM character_versions WHERE id = $1",
    )
    .bind::<diesel::sql_types::Uuid, _>(id)
    .get_result(conn)
    .await
    .unwrap();
    let wallet: CompleteWallet = serde_json::from_value(v.wallet).unwrap();
    let inv: CompleteInventory = serde_json::from_value(v.inventory).unwrap();
    (
        wallet.balance(GOLD),
        inv.backpack.stackable_items.count(SALT),
        v.server_state,
    )
}

/// The player plays LIVE_ALT; PARKED_ALT has two kept versions (the newest is
/// what a switch restores) and a seat in the guild; another account has an alt.
pub(crate) async fn alt_fixture() -> Option<(Arc<ServerGlobal>, AsyncPgConnection)> {
    let (g, mut conn) = fixture().await?;
    diesel::sql_query("UPDATE characters SET source_alt_uuid = $1 WHERE id = $2")
        .bind::<diesel::sql_types::Uuid, _>(LIVE_ALT)
        .bind::<diesel::sql_types::Uuid, _>(CHAR)
        .execute(&mut conn)
        .await
        .unwrap();
    insert_version(&mut conn, OLDER, USER, CHAR, PARKED_ALT, 5, NOW - 2_000).await;
    insert_version(
        &mut conn,
        NEWEST,
        USER,
        CHAR,
        PARKED_ALT,
        2_000,
        NOW - 1_000,
    )
    .await;
    insert_version(
        &mut conn,
        Uuid::from_u128(0x7E5_0009),
        OTHER_USER,
        OTHER_CHAR,
        OTHER_ALT,
        9_999,
        NOW,
    )
    .await;
    diesel::sql_query(
        "INSERT INTO guild_alt_seats (guild_id, user_id, member_id, rank, join_date, alt_key) \
         VALUES ('g1', $1, $2, 'MEMBER', 0, $3)",
    )
    .bind::<diesel::sql_types::Uuid, _>(USER)
    .bind::<diesel::sql_types::Uuid, _>(Uuid::from_u128(0x5EA7))
    .bind::<diesel::sql_types::Text, _>(PARKED_ALT.to_string())
    .execute(&mut conn)
    .await
    .unwrap();
    member_id(&mut conn, Uuid::from_u128(0x5EA7), USER, PARKED_ALT, CHAR).await;
    Some((g, conn))
}

fn alt_buy(qty: u64) -> BuyRequest {
    BuyRequest {
        alt_uuid: Some(PARKED_ALT),
        ..buy_req(qty, MATE_CATALOG)
    }
}

#[actix_web::test]
async fn supporter_agents_find_a_parked_alt_only_among_the_players_own() {
    let Some((_g, mut conn)) = alt_fixture().await else {
        return;
    };
    // The newest kept version, never an older one.
    let (entry, home) = load_for(&mut conn, USER, Some(CHAR), Some(PARKED_ALT), false)
        .await
        .unwrap();
    assert_eq!(home.parked_alt(), Some(PARKED_ALT));
    assert_eq!(entry.wallet.0.balance(GOLD), 2_000);
    assert_eq!(entry.id, CHAR);
    // Naming the alt that is being played is the live row.
    let (entry, home) = load_for(&mut conn, USER, Some(CHAR), Some(LIVE_ALT), false)
        .await
        .unwrap();
    assert_eq!(home.parked_alt(), None);
    assert_eq!(entry.wallet.0.balance(GOLD), 1_000);
    // Another account's alt, or another account's character, is not found.
    assert!(matches!(
        load_for(&mut conn, USER, Some(CHAR), Some(OTHER_ALT), true).await,
        Err(AgentError::NotFound(_))
    ));
    assert!(matches!(
        load_for(&mut conn, USER, Some(OTHER_CHAR), Some(OTHER_ALT), true).await,
        Err(AgentError::NotFound(_))
    ));
    assert!(matches!(
        load_for(
            &mut conn,
            OTHER_USER,
            Some(OTHER_CHAR),
            Some(PARKED_ALT),
            true
        )
        .await,
        Err(AgentError::NotFound(_))
    ));
}

#[actix_web::test]
async fn supporter_agents_shop_for_a_parked_alt_in_its_version_and_keep_what_a_switch_restores() {
    let Some((g, mut conn)) = alt_fixture().await else {
        return;
    };
    let stock = guild_stock_core(&mut conn, &g, USER, Some(PARKED_ALT), NOW)
        .await
        .unwrap();
    assert!(stock.in_guild);
    assert_eq!(stock.gold, 2_000);
    assert_eq!(stock.towns.len(), 1);

    let bought = buy_core(&mut conn, &g, &alt_buy(2), NOW).await.unwrap();
    assert_eq!(bought.action.gold_spent, 600);
    assert_eq!(bought.gold, 1_400);
    let (gold, salts, state) = version(&mut conn, NEWEST).await;
    assert_eq!((gold, salts), (1_400, 10));
    // What the typed state does not model is still there for the next switch.
    assert_eq!(state["parkedQuests"], json!([{"id": "q1"}]));
    assert_eq!(state["parkedGuildRemovals"], json!(["g-old"]));
    // The live character and the older version are untouched.
    let me = row(&mut conn, USER, CHAR).await;
    assert_eq!(me.wallet.0.balance(GOLD), 1_000);
    assert_eq!(me.inventory.0.backpack.stackable_items.count(SALT), 0);
    assert_eq!(version(&mut conn, OLDER).await.0, 5);
    // Its own ledger: the parked alt's purchase used up the shelf for it, not
    // for the live character.
    let stock = guild_stock_core(&mut conn, &g, USER, Some(PARKED_ALT), NOW)
        .await
        .unwrap();
    assert_eq!(stock.towns[0].merchants[0].offers[0].remaining, 1);
    let stock = guild_stock_core(&mut conn, &g, USER, None, NOW)
        .await
        .unwrap();
    assert_eq!(
        town_of(&stock, MATE_CHAR).merchants[0].offers[0].remaining,
        3
    );

    // Undo on the alt gives its gold and stock back.
    undo_core(
        &mut conn,
        &UndoRequest {
            user_id: USER,
            character_id: CHAR,
            alt_uuid: Some(PARKED_ALT),
            action_id: bought.action.id,
        },
        NOW + 1,
    )
    .await
    .unwrap();
    assert_eq!(version(&mut conn, NEWEST).await.0, 2_000);
}

#[actix_web::test]
async fn supporter_agents_refuse_a_parked_alts_queue_and_an_alt_without_a_guild_seat() {
    let Some((g, mut conn)) = alt_fixture().await else {
        return;
    };
    let mut q = sell_req(vec![exp(sword(0), SWORD)], vec![]);
    q.alt_uuid = Some(PARKED_ALT);
    let e = queue_core(&mut conn, &g, &q, false, NOW).await.unwrap_err();
    assert_eq!(refusal(e)["reason"], "parkedAlt");

    // Without a seat the alt is in no guild, whatever the live character is in.
    diesel::sql_query("DELETE FROM guild_alt_seats")
        .execute(&mut conn)
        .await
        .unwrap();
    let stock = guild_stock_core(&mut conn, &g, USER, Some(PARKED_ALT), NOW)
        .await
        .unwrap();
    assert!(!stock.in_guild);
    assert!(stock.towns.is_empty());
    let e = buy_core(&mut conn, &g, &alt_buy(1), NOW).await.unwrap_err();
    assert_eq!(refusal(e)["reason"], "notAGuildmate");
    assert_eq!(version(&mut conn, NEWEST).await.0, 2_000);
}

// ---------------------------------------------------------------------------
// Parked alts as guild sources (board item 45: "Ich habe gestern alle alts in
// meine Gilde aufgenommen und sie stehen nicht zum Einkaufen bereit.")
// ---------------------------------------------------------------------------

const ALT_OWNER: Uuid = Uuid::from_u128(0xD0D0);
const ALT_OWNER_CHAR: Uuid = Uuid::from_u128(0xD0D0_C);
const ALT_OWNER_PLAYING: Uuid = Uuid::from_u128(0xD0D0_A1);
const ALT_OWNER_PARKED: Uuid = Uuid::from_u128(0xD0D0_A2);
const ALT_OWNER_VERSION: Uuid = Uuid::from_u128(0xD0D0_7E5);
/// The parked alt's seat: the id the roster shows it under.
const ALT_MEMBER: Uuid = Uuid::from_u128(0xD0D0_5EA7);
const ALT_ENCH: Uuid = Uuid::from_u128(0xF3);
const ALT_CATALOG: Uuid = Uuid::from_u128(0xD0D0_CA7A);

fn town_of(stock: &GuildStockResponse, owner_character: Uuid) -> &TownWire {
    stock
        .towns
        .iter()
        .find(|t| t.owner_character_id == owner_character)
        .unwrap_or_else(|| panic!("no town of {owner_character} in {:?}", stock.towns))
}

async fn member_id(conn: &mut AsyncPgConnection, member: Uuid, user: Uuid, alt: Uuid, char: Uuid) {
    diesel::sql_query(
        "INSERT INTO alt_member_ids (member_id, user_id, alt_key, character_id) VALUES ($1,$2,$3,$4)",
    )
    .bind::<diesel::sql_types::Uuid, _>(member)
    .bind::<diesel::sql_types::Uuid, _>(user)
    .bind::<diesel::sql_types::Uuid, _>(alt)
    .bind::<diesel::sql_types::Uuid, _>(char)
    .execute(conn)
    .await
    .unwrap();
}

async fn seat(conn: &mut AsyncPgConnection, user: Uuid, member: Uuid, alt: Uuid) {
    diesel::sql_query(
        "INSERT INTO guild_alt_seats (guild_id, user_id, member_id, rank, join_date, alt_key) \
         VALUES ('g1', $1, $2, 'MEMBER', 0, $3)",
    )
    .bind::<diesel::sql_types::Uuid, _>(user)
    .bind::<diesel::sql_types::Uuid, _>(member)
    .bind::<diesel::sql_types::Text, _>(alt.to_string())
    .execute(conn)
    .await
    .unwrap();
}

async fn version_bytes(conn: &mut AsyncPgConnection, id: Uuid) -> String {
    #[derive(QueryableByName)]
    struct B {
        #[diesel(sql_type = diesel::sql_types::Text)]
        b: String,
    }
    diesel::sql_query(
        "SELECT (\"character\"::text || wallet::text || inventory::text || \
         coalesce(town::text, '') || server_state::text) AS b FROM character_versions WHERE id = $1",
    )
    .bind::<diesel::sql_types::Uuid, _>(id)
    .get_result::<B>(conn)
    .await
    .unwrap()
    .b
}

/// Another account in the guild plays one alt and has a second, parked, with
/// its own seat and an Enchanter in its town.
async fn parked_source_fixture() -> Option<(Arc<ServerGlobal>, AsyncPgConnection)> {
    let (g, mut conn) = alt_fixture().await?;
    insert_character(
        &mut conn,
        ALT_OWNER,
        ALT_OWNER_CHAR,
        0,
        inventory(),
        town(&[]),
        HashMap::new(),
    )
    .await;
    diesel::sql_query("UPDATE characters SET source_alt_uuid = $1 WHERE id = $2")
        .bind::<diesel::sql_types::Uuid, _>(ALT_OWNER_PLAYING)
        .bind::<diesel::sql_types::Uuid, _>(ALT_OWNER_CHAR)
        .execute(&mut conn)
        .await
        .unwrap();
    insert_version(
        &mut conn,
        ALT_OWNER_VERSION,
        ALT_OWNER,
        ALT_OWNER_CHAR,
        ALT_OWNER_PARKED,
        77,
        NOW - 5_000,
    )
    .await;
    // Parked with a catalog that is still live, which a visit then uses as is.
    let shops = HashMap::from([(
        ALT_ENCH,
        live_window(ALT_CATALOG, 500, vec![(SALT_BUNDLE, 3)]),
    )]);
    diesel::sql_query(
        "UPDATE character_versions SET town = $1, \
         server_state = jsonb_set(server_state, '{shops}', $3) WHERE id = $2",
    )
    .bind::<diesel::sql_types::Jsonb, _>(town(&[(ALT_ENCH, ENCHANTER)]))
    .bind::<diesel::sql_types::Uuid, _>(ALT_OWNER_VERSION)
    .bind::<diesel::sql_types::Jsonb, _>(serde_json::to_value(shops).unwrap())
    .execute(&mut conn)
    .await
    .unwrap();
    seat(&mut conn, ALT_OWNER, ALT_MEMBER, ALT_OWNER_PARKED).await;
    member_id(
        &mut conn,
        ALT_MEMBER,
        ALT_OWNER,
        ALT_OWNER_PARKED,
        ALT_OWNER_CHAR,
    )
    .await;
    // Plenty of gold, so whatever the Enchanter rolled is affordable.
    let mut me = row(&mut conn, USER, CHAR).await;
    me.wallet.0.credit(GOLD, 10_000_000);
    shop::write_back(&mut conn, me).await.unwrap();
    Some((g, conn))
}

#[actix_web::test]
async fn supporter_agents_list_guildmates_parked_alts_as_sources() {
    let Some((g, mut conn)) = parked_source_fixture().await else {
        return;
    };
    let stock = guild_stock_core(&mut conn, &g, USER, None, NOW)
        .await
        .unwrap();
    // The other account's parked alt, under its seat's member id, with the
    // merchant a visit would see (always computed for a parked alt).
    let t = town_of(&stock, ALT_MEMBER);
    assert_eq!(t.owner_user_id, ALT_MEMBER);
    assert_eq!(t.owner_name, format!("alt-{}", ALT_OWNER_PARKED.simple()));
    assert_eq!(t.merchants.len(), 1);
    assert!(t.merchants[0].live);
    assert!(!t.merchants[0].offers.is_empty());
    // The player's own parked alt is a source too, as the game lets them visit it.
    town_of(&stock, Uuid::from_u128(0x5EA7));
    // The other account's played character has no seat in g1 and is not listed;
    // nor is the player's own played character.
    assert!(
        stock
            .towns
            .iter()
            .all(|t| t.owner_character_id != ALT_OWNER_CHAR)
    );
    assert!(stock.towns.iter().all(|t| t.owner_character_id != CHAR));

    // Acting for the player's parked alt, that alt is not its own guildmate.
    let as_alt = guild_stock_core(&mut conn, &g, USER, Some(PARKED_ALT), NOW)
        .await
        .unwrap();
    assert!(
        as_alt
            .towns
            .iter()
            .all(|t| t.owner_character_id != Uuid::from_u128(0x5EA7))
    );
    town_of(&as_alt, ALT_MEMBER);

    // A seat whose alt is now the one being played is not listed as parked.
    diesel::sql_query("UPDATE characters SET source_alt_uuid = $1 WHERE id = $2")
        .bind::<diesel::sql_types::Uuid, _>(ALT_OWNER_PARKED)
        .bind::<diesel::sql_types::Uuid, _>(ALT_OWNER_CHAR)
        .execute(&mut conn)
        .await
        .unwrap();
    let stock = guild_stock_core(&mut conn, &g, USER, None, NOW)
        .await
        .unwrap();
    assert!(
        stock
            .towns
            .iter()
            .all(|t| t.owner_character_id != ALT_MEMBER)
    );
}

#[actix_web::test]
async fn supporter_agents_buy_from_a_parked_alt_without_touching_it() {
    let Some((g, mut conn)) = parked_source_fixture().await else {
        return;
    };
    let stock = guild_stock_core(&mut conn, &g, USER, None, NOW)
        .await
        .unwrap();
    let m = &town_of(&stock, ALT_MEMBER).merchants[0];
    let offer = m
        .offers
        .iter()
        .find(|o| o.price.is_some() && o.remaining > 0)
        .expect("a gold offer");
    let (price, bundle, catalog) = (offer.price.unwrap(), offer.bundle_id, m.catalog_id.unwrap());
    let before = version_bytes(&mut conn, ALT_OWNER_VERSION).await;
    let gold_before = row(&mut conn, USER, CHAR).await.wallet.0.balance(GOLD);
    let req = BuyRequest {
        user_id: USER,
        character_id: CHAR,
        alt_uuid: None,
        request_id: Uuid::new_v4(),
        owner_user_id: ALT_MEMBER,
        owner_character_id: ALT_MEMBER,
        shop_id: ALT_ENCH,
        catalog_id: catalog,
        bundles: vec![BuyLine {
            bundle_id: bundle,
            quantity: 1,
            unit_price: price,
        }],
    };
    let bought = buy_core(&mut conn, &g, &req, NOW).await.unwrap();
    assert_eq!(bought.action.gold_spent, price);
    assert_eq!(
        row(&mut conn, USER, CHAR).await.wallet.0.balance(GOLD),
        gold_before - price
    );
    // The parked alt is read, never written: a switch restores it exactly.
    assert_eq!(version_bytes(&mut conn, ALT_OWNER_VERSION).await, before);
    // The visitor's own ledger on that catalog counts the purchase.
    let stock = guild_stock_core(&mut conn, &g, USER, None, NOW)
        .await
        .unwrap();
    let after = town_of(&stock, ALT_MEMBER).merchants[0]
        .offers
        .iter()
        .find(|o| o.bundle_id == bundle)
        .unwrap()
        .remaining;
    assert_eq!(after, offer.remaining - 1);

    // A seat in another guild is not a guildmate's: refused, nothing written.
    diesel::sql_query("UPDATE guild_alt_seats SET guild_id = 'g2' WHERE member_id = $1")
        .bind::<diesel::sql_types::Uuid, _>(ALT_MEMBER)
        .execute(&mut conn)
        .await
        .unwrap();
    let again = BuyRequest {
        request_id: Uuid::new_v4(),
        ..req
    };
    let e = buy_core(&mut conn, &g, &again, NOW).await.unwrap_err();
    assert_eq!(refusal(e)["reason"], "notAGuildmate");
    assert_eq!(version_bytes(&mut conn, ALT_OWNER_VERSION).await, before);
}
