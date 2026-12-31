//! Hidden items against a real Postgres (skipped without `TEST_DATABASE_URL`).
//! Reuses the supporter agents' fixture: a private schema per test inside a
//! test transaction, the player USER/CHAR with three swords, two sabers and a
//! worn sword (`sword(99)`).

use super::*;
use crate::supporter_agents::tests::{
    CHAR, LIVE_ALT, NEWEST, NOW, PARKED_ALT, SABER, SWORD, USER, alt_fixture, exp, fixture,
    refusal, row, saber, sell_req, sword, version,
};
use crate::supporter_agents::{salvage_core, sell_core};
use blades_lib::user_data::CompleteInventory;

fn choose(hide: Vec<Uuid>, show: Vec<Uuid>) -> ChooseRequest {
    ChooseRequest {
        user_id: USER,
        alt_uuid: None,
        hide,
        show,
    }
}

const CLOSED: Option<String> = None;

fn open() -> Option<String> {
    Some("the game is connected to the server right now".into())
}

async fn fetch(conn: &mut AsyncPgConnection, feature_on: bool) -> CompleteInventory {
    let mut inv = row(conn, USER, CHAR).await.inventory.0;
    reconcile_on_fetch_with(conn, CHAR, &mut inv, feature_on)
        .await
        .unwrap();
    inv
}

#[actix_web::test]
async fn hidden_items_leave_the_inventory_and_come_back() {
    let Some((g, mut conn)) = fixture().await else {
        return;
    };
    let state = choose_core(&mut conn, &g, &choose(vec![sword(0)], vec![]), CLOSED, true)
        .await
        .unwrap();
    assert_eq!(state.hidden_count, 1);
    let me = row(&mut conn, USER, CHAR).await;
    assert!(!me.inventory.0.backpack.items.0.contains_key(&sword(0)));
    assert_eq!(
        me.inventory.0.backpack_version, 8,
        "the client reloads its backpack"
    );
    assert!(
        me.server_state
            .0
            .hidden_items
            .stored
            .contains_key(&sword(0))
    );
    // What the game fetches: no trace of it.
    let inv = fetch(&mut conn, true).await;
    assert!(
        !serde_json::to_string(&inv)
            .unwrap()
            .contains(&sword(0).to_string())
    );
    // The page still lists it, as hidden.
    let item = state.items.iter().find(|i| i.id == sword(0)).unwrap();
    assert!(item.hidden && item.wanted && !item.pending);

    choose_core(&mut conn, &g, &choose(vec![], vec![sword(0)]), CLOSED, true)
        .await
        .unwrap();
    let me = row(&mut conn, USER, CHAR).await;
    assert!(me.inventory.0.backpack.items.0.contains_key(&sword(0)));
    assert!(me.server_state.0.hidden_items.is_empty());
}

#[actix_web::test]
async fn equipped_and_loadout_items_are_refused() {
    let Some((g, mut conn)) = fixture().await else {
        return;
    };
    // sword(1) in a saved loadout profile.
    diesel::sql_query(
        "UPDATE characters SET character = jsonb_set(character, '{loadoutProfiles}', $2) WHERE id = $1",
    )
    .bind::<SqlUuid, _>(CHAR)
    .bind::<diesel::sql_types::Jsonb, _>(json!([{"name": "pvp", "equippedItems": [
        {"slot": "417e79de-c810-42f8-8273-f9759df6ae25", "itemId": sword(1).to_string()}
    ]}]))
    .execute(&mut conn)
    .await
    .unwrap();
    let e = choose_core(
        &mut conn,
        &g,
        &choose(vec![sword(0), sword(99), sword(1)], vec![]),
        CLOSED,
        true,
    )
    .await
    .err()
    .unwrap();
    let r = refusal(e);
    assert_eq!(r["reason"], "notHideable");
    assert_eq!(r["items"][0]["why"], "equipped");
    assert_eq!(r["items"][1]["why"], "inLoadout");
    let me = row(&mut conn, USER, CHAR).await;
    assert_eq!(me.inventory.0.backpack.items.0.len(), 5, "nothing moved");
    assert!(me.server_state.0.hidden_items.is_empty());
}

#[actix_web::test]
async fn with_the_game_open_the_choice_waits_for_the_next_fetch() {
    let Some((g, mut conn)) = fixture().await else {
        return;
    };
    let state = choose_core(&mut conn, &g, &choose(vec![saber(0)], vec![]), open(), true)
        .await
        .unwrap();
    let item = state.items.iter().find(|i| i.id == saber(0)).unwrap();
    assert!(item.wanted && !item.hidden && item.pending);
    let me = row(&mut conn, USER, CHAR).await;
    assert!(
        me.inventory.0.backpack.items.0.contains_key(&saber(0)),
        "still in the client's copy"
    );

    // Pending, the agents must not touch it either.
    let e = salvage_core(
        &mut conn,
        &g,
        &sell_req(vec![exp(saber(0), SABER)], vec![]),
        NOW,
    )
    .await
    .unwrap_err();
    assert_eq!(refusal(e)["reason"], "hidden");

    // The game's next full fetch moves it.
    let inv = fetch(&mut conn, true).await;
    assert!(!inv.backpack.items.0.contains_key(&saber(0)));
    let me = row(&mut conn, USER, CHAR).await;
    assert!(
        !me.inventory.0.backpack.items.0.contains_key(&saber(0)),
        "written back"
    );
    assert!(
        me.server_state
            .0
            .hidden_items
            .stored
            .contains_key(&saber(0))
    );
}

#[actix_web::test]
async fn sell_and_salvage_on_a_hidden_item_are_refused() {
    let Some((g, mut conn)) = fixture().await else {
        return;
    };
    choose_core(
        &mut conn,
        &g,
        &choose(vec![sword(0), saber(0)], vec![]),
        CLOSED,
        true,
    )
    .await
    .unwrap();
    let e = sell_core(
        &mut conn,
        &g,
        &sell_req(vec![exp(sword(0), SWORD)], vec![]),
        NOW,
    )
    .await
    .unwrap_err();
    assert!(matches!(e, AgentError::Refused(_)), "{e:?}");
    let e = salvage_core(
        &mut conn,
        &g,
        &sell_req(vec![exp(saber(0), SABER)], vec![]),
        NOW,
    )
    .await
    .unwrap_err();
    assert!(matches!(e, AgentError::Refused(_)), "{e:?}");
    let me = row(&mut conn, USER, CHAR).await;
    assert_eq!(
        me.server_state.0.hidden_items.stored.len(),
        2,
        "both still kept"
    );
}

#[actix_web::test]
async fn flag_off_shows_everything_at_the_next_fetch() {
    let Some((g, mut conn)) = fixture().await else {
        return;
    };
    choose_core(
        &mut conn,
        &g,
        &choose(vec![sword(0), sword(2)], vec![]),
        CLOSED,
        true,
    )
    .await
    .unwrap();
    // Off: hiding is refused, and the next fetch returns everything.
    let e = choose_core(
        &mut conn,
        &g,
        &choose(vec![sword(1)], vec![]),
        CLOSED,
        false,
    )
    .await
    .err()
    .unwrap();
    assert_eq!(refusal(e)["reason"], "disabled");
    let inv = fetch(&mut conn, false).await;
    assert_eq!(inv.backpack.items.0.len(), 5);
    let me = row(&mut conn, USER, CHAR).await;
    assert_eq!(me.inventory.0.backpack.items.0.len(), 5);
    assert!(me.server_state.0.hidden_items.stored.is_empty());
    assert_eq!(
        me.server_state.0.hidden_items.wanted.len(),
        2,
        "choices kept"
    );
    // On again: hidden again.
    let inv = fetch(&mut conn, true).await;
    assert_eq!(inv.backpack.items.0.len(), 3);
}

#[actix_web::test]
async fn a_parked_alt_hides_on_its_own_version_and_the_live_alt_is_untouched() {
    let Some((g, mut conn)) = alt_fixture().await else {
        return;
    };
    let mut req = choose(vec![sword(0)], vec![]);
    req.alt_uuid = Some(PARKED_ALT);
    // The game is open, but it is playing LIVE_ALT: the parked alt moves now.
    let state = choose_core(&mut conn, &g, &req, open(), true)
        .await
        .unwrap();
    assert_eq!(state.alt_uuid, Some(PARKED_ALT));
    let (_, _, st) = version(&mut conn, NEWEST).await;
    assert!(
        st["hiddenItems"]["stored"]
            .to_string()
            .contains(&sword(0).to_string())
    );
    assert_eq!(
        st["parkedQuests"][0]["id"], "q1",
        "keys a switch restores are kept"
    );
    let me = row(&mut conn, USER, CHAR).await;
    assert!(
        me.inventory.0.backpack.items.0.contains_key(&sword(0)),
        "live alt keeps its own"
    );
    assert!(me.server_state.0.hidden_items.is_empty());
    let _ = LIVE_ALT;
}

#[actix_web::test]
async fn a_snapshot_for_a_transfer_or_switch_keeps_the_hidden_items() {
    let Some((g, mut conn)) = fixture().await else {
        return;
    };
    for stmt in [
        "ALTER TABLE character_versions ALTER COLUMN saved_at SET DEFAULT 0",
        "CREATE TABLE arena_match_results (character_id UUID, source_alt_uuid UUID)",
    ] {
        diesel::sql_query(stmt).execute(&mut conn).await.unwrap();
    }
    choose_core(&mut conn, &g, &choose(vec![sword(0)], vec![]), CLOSED, true)
        .await
        .unwrap();
    let v = crate::admin::snapshot_character(&mut conn, CHAR, USER, Some(LIVE_ALT), "test", false)
        .await
        .unwrap();
    let (_, _, st) = version(&mut conn, v).await;
    let kept: HiddenItems = serde_json::from_value(st["hiddenItems"].clone()).unwrap();
    assert_eq!(kept.stored[&sword(0)].item_template_id, SWORD);
}
