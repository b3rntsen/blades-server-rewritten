//! The chest agents (board 45). The Postgres tests skip without
//! `TEST_DATABASE_URL`, like the other agent tests.

use super::*;
use crate::supporter_agents::tests::{CHAR, OTHER_USER, USER, fixture_with, row};
use blades_lib::features::salvage;

/// 2027-01-01, a day the shipped catalogue is served for.
const DAY0: i64 = 1_798_750_000;

fn sd() -> StaticData {
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../deploy/static");
    crate::static_loader::load(&dir)
}

fn game_data() -> Option<blades_lib::game_data::GameData> {
    let parsed =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../deploy/static/parsed.json");
    std::fs::read_to_string(parsed)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
}

/// The store's Golden, Epic and Legendary chests in their one-Gem window, every
/// day for two weeks, at three levels — and nothing else (not the gold bundle,
/// not a chest at its full price).
#[test]
fn the_shop_category_is_the_three_store_chests_for_one_gem() {
    let sd = sd();
    for d in 0..14 {
        let now = DAY0 + d * 86_400;
        for level in [12u64, 30, 60] {
            let listed = shop_chests(&sd, now, level);
            let tiers: Vec<u64> = listed.iter().map(|c| c.tier).collect();
            assert_eq!(tiers, vec![3, 4, 5], "day {d} level {level}");
            for c in &listed {
                assert_eq!(c.price, Price::new(GEMS, 1));
                assert!(
                    store_bundles::is_randomised_bundle(&c.terms.product_id),
                    "rolled per purchase"
                );
                assert_eq!(
                    store_bundles::store_chest_tier(&c.terms.product_id),
                    Some(c.tier)
                );
                assert!(c.ends_at >= now);
            }
        }
    }
}

#[test]
fn own_chests_are_grouped_by_tier() {
    let mut inv = crate::supporter_agents::tests::inventory();
    inv.add_treasury_chest(3, 30);
    inv.add_treasury_chest(1, 12);
    inv.add_treasury_chest(3, 41);
    assert_eq!(
        own_groups(&inv),
        vec![
            OwnChestGroup {
                tier: 1,
                count: 1,
                min_level: 12,
                max_level: 12
            },
            OwnChestGroup {
                tier: 3,
                count: 2,
                min_level: 30,
                max_level: 41
            },
        ]
    );
}

#[test]
fn a_request_is_checked_before_anything_is_opened() {
    assert!(check_counts([].into_iter()).is_err());
    assert!(check_counts([1, 0].into_iter()).is_err());
    assert!(check_counts([MAX_CHESTS_PER_REQUEST, 1].into_iter()).is_err());
    assert!(check_counts([MAX_CHESTS_PER_REQUEST].into_iter()).is_ok());
}

async fn give_chests(conn: &mut AsyncPgConnection, chests: &[(i64, u64)], gems: u64) {
    let mut me = row(conn, USER, CHAR).await;
    for (tier, level) in chests {
        me.inventory.0.add_treasury_chest(*tier, *level);
    }
    if gems > 0 {
        me.wallet.0.credit(GEMS, gems);
    }
    crate::shop::write_back(conn, me).await.unwrap();
}

fn open_req(tiers: &[(i64, u64)], dismantle: bool) -> OpenOwnRequest {
    OpenOwnRequest {
        user_id: USER,
        character_id: CHAR,
        alt_uuid: None,
        request_id: Uuid::new_v4(),
        tiers: tiers
            .iter()
            .map(|(tier, count)| OpenTierLine {
                tier: *tier,
                count: *count,
            })
            .collect(),
        dismantle,
        discard_jewellery: false,
    }
}

const CHESTS: [(i64, u64); 6] = [(5, 30), (5, 30), (5, 30), (3, 30), (3, 30), (1, 30)];

/// Own chests, no tick: the very loot `POST /chests/{id}/collect` rolls, the
/// chests leave the treasury, a retry opens nothing, and nobody else's
/// character is reachable.
#[actix_web::test]
async fn own_chests_open_as_the_game_opens_them() {
    let Some((g, mut conn)) = fixture_with(sd(), game_data()).await else {
        return;
    };
    give_chests(&mut conn, &CHESTS, 0).await;
    let before = row(&mut conn, USER, CHAR).await;

    // The loot the game's route would roll for the first Legendary chest.
    let first = before
        .inventory
        .0
        .treasury
        .chests()
        .iter()
        .find(|c| c.tier == 5)
        .unwrap()
        .clone();
    let expected = crate::chests::roll_treasury_chest(
        &g,
        crate::chests::TreasuryRoll {
            character_id: CHAR,
            chest_id: &first.id,
            tier: 5,
            level: 30,
            roll_alt: None,
        },
        &before.inventory.0,
        &before.server_state.0,
        30,
    );

    // Someone else's character: not found, nothing opened.
    let mut other = open_req(&[(5, 1)], false);
    other.user_id = OTHER_USER;
    assert!(
        open_own_core(&mut conn, &g, &other, false, DAY0)
            .await
            .is_err()
    );

    let req = open_req(&[(5, 1)], false);
    let r = open_own_core(&mut conn, &g, &req, false, DAY0)
        .await
        .expect("opened");
    assert_eq!(r.opened, 1);
    assert_eq!(r.dismantled, 0);
    let mut got: Vec<Uuid> = r.items.iter().map(|i| i.template_id).collect();
    let mut want: Vec<Uuid> = expected
        .items
        .iter()
        .map(|i| i.item.item_template_id)
        .collect();
    got.sort();
    want.sort();
    assert_eq!(got, want, "the same gear the game rolls");
    assert_eq!(
        r.gold_received,
        expected.currencies.get(&GOLD).copied().unwrap_or(0)
    );
    for (t, n) in &expected.stackable_items {
        let rx = r.received.iter().find(|x| x.template_id == *t);
        assert_eq!(rx.map(|x| x.count), Some(*n), "stackable {t}");
    }
    let after = row(&mut conn, USER, CHAR).await;
    assert!(after.inventory.0.treasury.get_chest(&first.id).is_none());
    assert_eq!(after.inventory.0.treasury.chests().len(), CHESTS.len() - 1);
    assert!(after.inventory.0.treasury_version > before.inventory.0.treasury_version);

    // A retry of the same request opens nothing.
    let again = open_own_core(&mut conn, &g, &req, false, DAY0)
        .await
        .expect("replayed");
    assert!(again.replayed);
    assert_eq!(again.opened, 1);
    assert_eq!(
        row(&mut conn, USER, CHAR)
            .await
            .inventory
            .0
            .treasury
            .chests()
            .len(),
        CHESTS.len() - 1
    );
    let st = &row(&mut conn, USER, CHAR)
        .await
        .server_state
        .0
        .supporter_agents;
    assert_eq!(st.history[0].kind, AgentActionKind::ChestOpen);
    assert!(st.last_action.is_none(), "not undoable");

    // Asking for more than there are opens what there is, and says so.
    let r = open_own_core(&mut conn, &g, &open_req(&[(3, 5)], false), false, DAY0)
        .await
        .unwrap();
    assert_eq!(r.lines[0].opened, 2);
    assert_eq!(r.lines[0].stopped, Some("none"));
    let r = open_own_core(&mut conn, &g, &open_req(&[(3, 1)], false), false, DAY0).await;
    assert!(matches!(r, Err(AgentError::Refused(ref v)) if v["reason"] == "noChests"));
}

/// The sum of a recipe's outputs at `temper`: (min, max) per material.
fn salvage_bounds(template: Uuid, temper: u64, into: &mut HashMap<Uuid, (u64, u64)>) {
    let r = salvage::recipe_for_item(&template).expect("a recipe");
    let row = &r.levels[(temper as usize).min(r.levels.len() - 1)];
    for o in row {
        let e = into.entry(o.item_template_id).or_insert((0, 0));
        e.0 += o.min;
        e.1 += o.max;
    }
}

/// Own chests with the tick: the same chests, the same gold and stackables,
/// but every salvageable piece comes back as its salvage materials (within the
/// recipe's range) instead of reaching the backpack — never as gold.
#[actix_web::test]
async fn own_chests_dismantled_yield_materials_not_gold() {
    // Run A: the tick off, for the reference loot.
    let Some((g, mut a)) = fixture_with(sd(), game_data()).await else {
        return;
    };
    give_chests(&mut a, &CHESTS, 0).await;
    let all = [(5, 3), (3, 2), (1, 1)];
    let plain = open_own_core(&mut a, &g, &open_req(&all, false), false, DAY0)
        .await
        .unwrap();
    assert_eq!(plain.opened, 6);
    assert!(!plain.items.is_empty(), "the chests paid gear");
    let plain_items: Vec<_> = {
        let me = row(&mut a, USER, CHAR).await;
        plain
            .items
            .iter()
            .map(|i| me.inventory.0.backpack.items.0[&i.id].clone())
            .collect()
    };
    drop(a);

    // Run B: the same character and chests, the tick on.
    let (g, mut b) = fixture_with(sd(), game_data()).await.unwrap();
    give_chests(&mut b, &CHESTS, 0).await;
    let r = open_own_core(&mut b, &g, &open_req(&all, true), false, DAY0)
        .await
        .unwrap();
    assert_eq!(r.opened, 6);
    assert!(r.dismantle);
    assert_eq!(
        r.gold_received, plain.gold_received,
        "no gold for dismantled gear"
    );

    let (salvageable, kept): (Vec<_>, Vec<_>) = plain_items
        .iter()
        .partition(|it| salvage::recipe_for_item(&it.item_template_id).is_some());
    assert!(!salvageable.is_empty(), "some gear to dismantle");
    assert_eq!(r.dismantled, salvageable.len() as u64);
    let mut kept_t: Vec<Uuid> = kept.iter().map(|i| i.item_template_id).collect();
    let mut got_t: Vec<Uuid> = r.items.iter().map(|i| i.template_id).collect();
    kept_t.sort();
    got_t.sort();
    assert_eq!(
        got_t, kept_t,
        "only what cannot be salvaged reaches the backpack"
    );

    // Stackables = the chests' own + the salvage yield, inside its range.
    let mut bounds: HashMap<Uuid, (u64, u64)> = HashMap::new();
    for it in &salvageable {
        salvage_bounds(it.item_template_id, it.tempering_level, &mut bounds);
    }
    let count =
        |v: &[ReceivedWire], t: Uuid| v.iter().find(|x| x.template_id == t).map_or(0, |x| x.count);
    for (t, (lo, hi)) in &bounds {
        let extra = count(&r.received, *t).saturating_sub(count(&plain.received, *t));
        assert!(
            (*lo..=*hi).contains(&extra),
            "material {t}: {extra} not in {lo}..={hi}"
        );
    }
    for x in &plain.received {
        if !bounds.contains_key(&x.template_id) {
            assert_eq!(
                count(&r.received, x.template_id),
                x.count,
                "{}",
                x.template_id
            );
        }
    }
}

/// Fill the backpack with copies of its first item up to `to(capacity)`
/// items. Returns the capacity.
async fn fill_backpack(conn: &mut AsyncPgConnection, to: impl Fn(u64) -> u64) -> u64 {
    let mut me = row(conn, USER, CHAR).await;
    let capacity = gift_capacity::backpack_capacity(&me.character.0, DAY0);
    let proto = me
        .inventory
        .0
        .backpack
        .items
        .0
        .values()
        .next()
        .unwrap()
        .clone();
    while gift_capacity::backpack_used(&me.inventory.0) < to(capacity) {
        me.inventory
            .0
            .backpack
            .items
            .0
            .insert(Uuid::new_v4(), proto.clone());
    }
    crate::shop::write_back(conn, me).await.unwrap();
    capacity
}

/// The safety ceiling: capacity plus 50, never past the 387 items a
/// character is known to load with (gift_capacity's module doc).
#[test]
fn the_ceiling_is_capacity_plus_fifty_never_past_the_load_safe_count() {
    assert_eq!(backpack_ceiling(40), 90);
    assert_eq!(backpack_ceiling(140), 190);
    assert_eq!(backpack_ceiling(336), 386);
    assert_eq!(backpack_ceiling(337), LOAD_SAFE_BACKPACK_ITEMS);
    // The New Year backpack (500) is capped at the load-safe count.
    assert_eq!(backpack_ceiling(500), 387);
    assert!(!over_ceiling(100, 190, 190), "reaching it is fine");
    assert!(over_ceiling(189, 191, 190));
    assert!(
        !over_ceiling(200, 200, 190),
        "a chest that adds no gear may open on an over-full backpack"
    );
}

/// A backpack at the safety ceiling: the chest that would take it over is
/// not opened (it stays in the treasury), and a run that cannot open even
/// one is refused with the ceiling, changing nothing.
#[actix_web::test]
async fn own_chests_stop_at_the_safety_ceiling() {
    let Some((g, mut conn)) = fixture_with(sd(), game_data()).await else {
        return;
    };
    give_chests(&mut conn, &[(5, 30), (5, 30), (5, 30)], 0).await;
    let capacity = fill_backpack(&mut conn, backpack_ceiling).await;
    let ceiling = backpack_ceiling(capacity);
    let before = row(&mut conn, USER, CHAR).await;
    let r = open_own_core(&mut conn, &g, &open_req(&[(5, 3)], false), false, DAY0).await;
    let after = row(&mut conn, USER, CHAR).await;
    let opened = match r {
        Err(AgentError::Refused(v)) => {
            assert_eq!(v["reason"], "backpackCeiling");
            assert_eq!(v["ceiling"], ceiling);
            let ids = |r: &CharacterDbEntryShop| -> HashSet<Uuid> {
                r.inventory.0.backpack.items.0.keys().copied().collect()
            };
            let stacks = |r: &CharacterDbEntryShop| -> HashMap<Uuid, u64> {
                r.inventory.0.backpack.stackable_items.counts().collect()
            };
            assert_eq!(ids(&after), ids(&before), "nothing changed");
            assert_eq!(stacks(&after), stacks(&before));
            assert_eq!(after.wallet.0.balance(GOLD), before.wallet.0.balance(GOLD));
            0
        }
        Ok(r) => {
            // Only chests that rolled no gear can have opened.
            assert_eq!(r.lines[0].stopped, Some("backpack"));
            assert!(r.items.is_empty());
            r.opened
        }
        Err(e) => panic!("unexpected {e:?}"),
    };
    assert!(opened < 3, "Legendary chests carry gear");
    assert_eq!(after.inventory.0.treasury.chests().len() as u64, 3 - opened);
    assert!(gift_capacity::backpack_used(&after.inventory.0) <= ceiling);

    // Just under the ceiling: chests open until the next would pass it.
    drop(conn);
    let (g, mut conn) = fixture_with(sd(), game_data()).await.unwrap();
    give_chests(&mut conn, &[(5, 30); 20], 0).await;
    let capacity = fill_backpack(&mut conn, |c| backpack_ceiling(c) - 4).await;
    let r = open_own_core(&mut conn, &g, &open_req(&[(5, 20)], false), false, DAY0)
        .await
        .expect("some fit");
    assert!(r.opened >= 1 && r.opened < 20);
    assert_eq!(r.lines[0].stopped, Some("backpack"));
    let after = row(&mut conn, USER, CHAR).await;
    assert!(gift_capacity::backpack_used(&after.inventory.0) <= backpack_ceiling(capacity));
    assert_eq!(
        after.inventory.0.treasury.chests().len() as u64,
        20 - r.opened
    );
}

/// A store chest that would take the backpack over the ceiling is not bought:
/// the Gem, the store's counter and the loot are all put back.
#[actix_web::test]
async fn store_chests_stop_at_the_safety_ceiling() {
    let Some((g, mut conn)) = fixture_with(sd(), game_data()).await else {
        return;
    };
    give_chests(&mut conn, &[], 5).await;
    fill_backpack(&mut conn, backpack_ceiling).await;
    let product = shop_chests(&g.static_data, DAY0, 30)
        .into_iter()
        .find(|c| c.tier == 5)
        .unwrap()
        .terms
        .product_id;
    let before = row(&mut conn, USER, CHAR).await;
    let req = BuyChestsRequest {
        user_id: USER,
        character_id: CHAR,
        alt_uuid: None,
        request_id: Uuid::new_v4(),
        lines: vec![BuyChestLine {
            product_id: product,
            quantity: 3,
            unit_price: 1,
        }],
        dismantle: false,
        discard_jewellery: false,
    };
    let r = buy_chests_core(&mut conn, &g, &req, DAY0).await;
    let after = row(&mut conn, USER, CHAR).await;
    let opened = match r {
        Err(AgentError::Refused(v)) => {
            assert_eq!(v["reason"], "backpackCeiling");
            0
        }
        Ok(r) => {
            assert_eq!(r.lines[0].stopped, Some("backpack"));
            assert!(r.items.is_empty());
            r.opened
        }
        Err(e) => panic!("unexpected {e:?}"),
    };
    assert!(opened < 3, "Legendary chests carry gear");
    assert_eq!(
        after.wallet.0.balance(GEMS),
        5 - opened,
        "the Gem is put back"
    );
    assert_eq!(
        after
            .server_state
            .0
            .global_shop_purchases
            .get(&product)
            .copied()
            .unwrap_or(0),
        before
            .server_state
            .0
            .global_shop_purchases
            .get(&product)
            .copied()
            .unwrap_or(0)
            + opened,
        "the store's counter is put back"
    );
    assert_eq!(
        gift_capacity::backpack_used(&after.inventory.0),
        gift_capacity::backpack_used(&before.inventory.0)
    );
}

/// A full backpack does not stop the agent (HauDrauf, board 45): the chests
/// open and their gear goes into the backpack exactly as the collect route
/// puts it there, with the same roll — up to the safety ceiling.
#[actix_web::test]
async fn own_chests_open_with_a_full_backpack_like_collect() {
    let Some((g, mut conn)) = fixture_with(sd(), game_data()).await else {
        return;
    };
    give_chests(&mut conn, &[(5, 30), (5, 30)], 0).await;
    let capacity = fill_backpack(&mut conn, |capacity| capacity).await;
    let before = row(&mut conn, USER, CHAR).await;
    let first = before.inventory.0.treasury.chests()[0].clone();
    let expected = crate::chests::roll_treasury_chest(
        &g,
        crate::chests::TreasuryRoll {
            character_id: CHAR,
            chest_id: &first.id,
            tier: first.tier,
            level: first.level,
            roll_alt: None,
        },
        &before.inventory.0,
        &before.server_state.0,
        30,
    );
    let r = open_own_core(&mut conn, &g, &open_req(&[(5, 2)], false), false, DAY0)
        .await
        .expect("opened anyway");
    assert_eq!(r.opened, 2);
    assert!(r.lines[0].stopped.is_none());
    assert!(
        expected.items.len() <= r.items.len(),
        "the first chest's gear arrived"
    );
    let after = row(&mut conn, USER, CHAR).await;
    assert!(after.inventory.0.treasury.chests().is_empty());
    assert_eq!(
        gift_capacity::backpack_used(&after.inventory.0),
        capacity + r.items.len() as u64,
        "over capacity, as collect leaves it"
    );
}

/// The player's #882 switch ("Dismantle gear from chests") now dismantles too:
/// with it on and the agent's tick off, own chests still give materials and
/// no gear gold.
#[actix_web::test]
async fn the_in_game_switch_dismantles_own_chests_too() {
    let Some((g, mut a)) = fixture_with(sd(), game_data()).await else {
        return;
    };
    give_chests(&mut a, &CHESTS, 0).await;
    let all = [(5, 3), (3, 2), (1, 1)];
    let ticked = open_own_core(&mut a, &g, &open_req(&all, true), false, DAY0)
        .await
        .unwrap();
    drop(a);
    let (g, mut b) = fixture_with(sd(), game_data()).await.unwrap();
    give_chests(&mut b, &CHESTS, 0).await;
    let switch = open_own_core(&mut b, &g, &open_req(&all, false), true, DAY0)
        .await
        .unwrap();
    assert_eq!(switch.dismantled, ticked.dismantled);
    assert!(switch.dismantled > 0);
    assert_eq!(
        switch.gold_received, ticked.gold_received,
        "no gold for the gear"
    );
    assert_eq!(switch.items.len(), ticked.items.len());
}

/// Store chests: bought through the game's purchase core for one Gem each,
/// opened at once, the counters are the game's, a retry buys nothing, and with
/// the tick the salvageable gear arrives as materials.
#[actix_web::test]
async fn store_chests_are_bought_for_one_gem_and_opened() {
    let Some((g, mut conn)) = fixture_with(sd(), game_data()).await else {
        return;
    };
    give_chests(&mut conn, &[], 10).await;
    let listed = shop_chests(&g.static_data, DAY0, 30);
    let legendary = listed.iter().find(|c| c.tier == 5).unwrap();
    let product = legendary.terms.product_id;
    let cap = legendary
        .terms
        .remaining(&row(&mut conn, USER, CHAR).await.server_state.0);
    let req = |quantity, unit_price, dismantle| BuyChestsRequest {
        user_id: USER,
        character_id: CHAR,
        alt_uuid: None,
        request_id: Uuid::new_v4(),
        lines: vec![BuyChestLine {
            product_id: product,
            quantity,
            unit_price,
        }],
        dismantle,
        discard_jewellery: false,
    };

    // A price the player was not shown: refused, nothing bought.
    let r = buy_chests_core(&mut conn, &g, &req(1, 2, false), DAY0).await;
    assert!(matches!(r, Err(AgentError::Refused(ref v)) if v["reason"] == "priceChanged"));
    // Not a one-Gem store chest (a random product): not on sale here.
    let mut odd = req(1, 1, false);
    odd.lines[0].product_id = Uuid::from_u128(0x45);
    let r = buy_chests_core(&mut conn, &g, &odd, DAY0).await;
    assert!(matches!(r, Err(AgentError::Refused(ref v)) if v["reason"] == "notOnSale"));
    assert_eq!(row(&mut conn, USER, CHAR).await.wallet.0.balance(GEMS), 10);

    let n = cap.unwrap_or(3).min(3);
    let first = req(n, 1, false);
    let r = buy_chests_core(&mut conn, &g, &first, DAY0)
        .await
        .expect("bought");
    assert_eq!(r.opened, n);
    assert_eq!(r.gems_spent, n);
    assert_eq!(r.gems, 10 - n);
    assert!(
        !r.items.is_empty() || !r.received.is_empty(),
        "the chests paid out"
    );
    let after = row(&mut conn, USER, CHAR).await;
    assert_eq!(
        after.server_state.0.global_shop_purchases.get(&product),
        Some(&n)
    );
    assert!(
        after.inventory.0.treasury.chests().is_empty(),
        "opened, not stored"
    );
    // A retry buys nothing.
    let again = buy_chests_core(&mut conn, &g, &first, DAY0).await.unwrap();
    assert!(again.replayed);
    assert_eq!(
        row(&mut conn, USER, CHAR).await.wallet.0.balance(GEMS),
        10 - n
    );

    // With the tick: the salvageable pieces never reach the backpack.
    let left = 10 - n;
    let r = buy_chests_core(&mut conn, &g, &req(left + 5, 1, true), DAY0)
        .await
        .unwrap();
    let me = row(&mut conn, USER, CHAR).await;
    for it in &r.items {
        let item = &me.inventory.0.backpack.items.0[&it.id];
        assert!(
            salvage::recipe_for_item(&item.item_template_id).is_none(),
            "{} should have been dismantled",
            it.template_id
        );
    }
    assert!(r.dismantled > 0, "Legendary chests carry gear");
    assert!(r.gold_received > 0, "the chests' own gold still comes");
    match cap {
        Some(c) if c < 10 => assert_eq!(r.lines[0].stopped, Some("limit")),
        _ => {
            assert_eq!(r.opened, left);
            assert_eq!(r.lines[0].stopped, Some("currency"));
            assert_eq!(me.wallet.0.balance(GEMS), 0);
        }
    }
    // Out of Gems: refused with what is missing.
    let r = buy_chests_core(&mut conn, &g, &req(1, 1, true), DAY0).await;
    assert!(
        matches!(r, Err(AgentError::Refused(ref v)) if v["reason"] == "notEnoughCurrency" || v["reason"] == "shopLimit")
    );
}

/// The ticks persist per character, default off, and only for the player's
/// own character.
#[actix_web::test]
async fn the_dismantle_ticks_persist() {
    let Some((g, mut conn)) = fixture_with(sd(), game_data()).await else {
        return;
    };
    let me = row(&mut conn, USER, CHAR).await;
    let view = chests_view(&g, &me, &Home::Live, None, false, DAY0);
    assert!(view.settings.is_default());
    assert!(!view.in_game_dismantle);
    let wire = serde_json::to_value(&view).unwrap();
    assert_eq!(wire["inGameDismantle"], false);
    assert_eq!(
        wire["backpack"]["ceiling"],
        backpack_ceiling(view.backpack.capacity)
    );
    let on = chests_view(&g, &me, &Home::Live, None, true, DAY0);
    assert_eq!(serde_json::to_value(&on).unwrap()["inGameDismantle"], true);
    assert_eq!(view.shop.len(), 3);
    let set = |own: Option<bool>, shop: Option<bool>| ChestSettingsRequest {
        user_id: USER,
        character_id: CHAR,
        alt_uuid: None,
        dismantle_shop_chests: shop,
        dismantle_own_chests: own,
        discard_jewellery_shop_chests: None,
        discard_jewellery_own_chests: None,
    };
    assert!(settings_core(&mut conn, &set(None, None)).await.is_err());
    let s = settings_core(&mut conn, &set(Some(true), None))
        .await
        .unwrap();
    assert!(s.dismantle_own_chests && !s.dismantle_shop_chests);
    let s = settings_core(&mut conn, &set(None, Some(true)))
        .await
        .unwrap();
    assert!(s.dismantle_own_chests && s.dismantle_shop_chests);
    let me = row(&mut conn, USER, CHAR).await;
    assert_eq!(me.server_state.0.supporter_agents.chest_settings, s);
    let view = chests_view(&g, &me, &Home::Live, None, false, DAY0);
    assert_eq!(view.settings, s);
    let wire = serde_json::to_value(&view).unwrap();
    assert_eq!(wire["settings"]["dismantleOwnChests"], true);
    // "Schmuck wegwerfen": its own ticks, off by default, stored beside the
    // dismantle ticks and leaving them alone.
    assert!(!s.discard_jewellery_own_chests && !s.discard_jewellery_shop_chests);
    let mut discard = set(None, None);
    discard.discard_jewellery_own_chests = Some(true);
    let s = settings_core(&mut conn, &discard).await.unwrap();
    assert!(s.discard_jewellery_own_chests && !s.discard_jewellery_shop_chests);
    assert!(s.dismantle_own_chests && s.dismantle_shop_chests);
    let mut discard = set(None, None);
    discard.discard_jewellery_shop_chests = Some(true);
    settings_core(&mut conn, &discard).await.unwrap();
    let me = row(&mut conn, USER, CHAR).await;
    let wire = serde_json::to_value(chests_view(&g, &me, &Home::Live, None, false, DAY0)).unwrap();
    assert_eq!(wire["settings"]["discardJewelleryOwnChests"], true);
    assert_eq!(wire["settings"]["discardJewelleryShopChests"], true);
    // Another player cannot set mine.
    let mut other = set(Some(false), None);
    other.user_id = OTHER_USER;
    assert!(settings_core(&mut conn, &other).await.is_err());
    assert!(
        row(&mut conn, USER, CHAR)
            .await
            .server_state
            .0
            .supporter_agents
            .chest_settings
            .dismantle_own_chests
    );
}

fn is_jewel(g: &ServerGlobal, template: Uuid) -> bool {
    agents::is_discardable_jewellery(template, &g.game_data.items_template)
}

/// Rings and necklaces are jewellery; artifacts (two of them rings) and
/// weapons are not.
#[actix_web::test]
async fn only_rings_and_necklaces_that_are_not_artifacts_are_jewellery() {
    let Some((g, _conn)) = fixture_with(sd(), game_data()).await else {
        return;
    };
    let items = &g.game_data.items_template;
    let of_type = |t: u64| {
        items
            .iter()
            .find(|(id, i)| i.r#type == t && !store_bundles::is_artifact(id))
            .map(|(id, _)| *id)
            .unwrap()
    };
    assert!(is_jewel(&g, of_type(10)), "a ring");
    assert!(is_jewel(&g, of_type(11)), "a necklace");
    assert!(!is_jewel(&g, of_type(2)), "a weapon");
    let ring_artifact = Uuid::from_u128(0x05862206_b6db_4cd4_9f7a_ed2e03fc90af); // Ring of Namira
    assert_eq!(items[&ring_artifact].r#type, 10);
    assert!(!is_jewel(&g, ring_artifact), "an artifact ring is kept");
    for a in store_bundles::ARTIFACT_TEMPLATES {
        assert!(!is_jewel(&g, a), "artifact {a} is kept");
    }
}

/// "Schmuck wegwerfen" on own chests: the same roll, minus the rings and
/// necklaces, which never reach the backpack and yield nothing; everything
/// else (artifacts included) arrives as before. Counted in the result and
/// the history.
#[actix_web::test]
async fn own_chests_throw_away_jewellery_and_keep_the_rest() {
    let Some((g, mut a)) = fixture_with(sd(), game_data()).await else {
        return;
    };
    let chests = [(5, 30); 20];
    give_chests(&mut a, &chests, 0).await;
    let kept = open_own_core(&mut a, &g, &open_req(&[(5, 20)], false), false, DAY0)
        .await
        .unwrap();
    drop(a);
    let (g, mut b) = fixture_with(sd(), game_data()).await.unwrap();
    give_chests(&mut b, &chests, 0).await;
    let mut req = open_req(&[(5, 20)], false);
    req.discard_jewellery = true;
    let thrown = open_own_core(&mut b, &g, &req, false, DAY0).await.unwrap();
    let jewels = kept
        .items
        .iter()
        .filter(|i| is_jewel(&g, i.template_id))
        .count() as u64;
    assert!(jewels > 0, "20 Legendary chests carry some jewellery");
    assert_eq!(thrown.discarded, jewels);
    assert!(thrown.discard_jewellery);
    assert!(thrown.items.iter().all(|i| !is_jewel(&g, i.template_id)));
    let mut rest: Vec<Uuid> = kept
        .items
        .iter()
        .filter(|i| !is_jewel(&g, i.template_id))
        .map(|i| i.template_id)
        .collect();
    let mut got: Vec<Uuid> = thrown.items.iter().map(|i| i.template_id).collect();
    rest.sort();
    got.sort();
    assert_eq!(
        got, rest,
        "everything that is not jewellery (artifacts too) arrives"
    );
    assert_eq!(
        thrown.gold_received, kept.gold_received,
        "no gold for jewellery"
    );
    let units = |r: &ChestRunResponse| -> Vec<(Uuid, u64)> {
        r.received
            .iter()
            .map(|x| (x.template_id, x.count))
            .collect()
    };
    assert_eq!(units(&thrown), units(&kept), "and no materials");
    let me = row(&mut b, USER, CHAR).await;
    assert!(
        me.inventory
            .0
            .backpack
            .items
            .0
            .values()
            .all(|i| !is_jewel(&g, i.item_template_id) || !got.contains(&i.item_template_id))
    );
    let h = me
        .server_state
        .0
        .supporter_agents
        .replay(req.request_id)
        .unwrap();
    assert_eq!(h.discarded, jewels);
    // A retry echoes the count.
    let again = open_own_core(&mut b, &g, &req, false, DAY0).await.unwrap();
    assert!(again.replayed);
    assert_eq!(again.discarded, jewels);
}

/// Thrown-away jewellery takes no backpack slot, so it never counts toward
/// the safety ceiling: with both ticks a backpack at the ceiling still opens
/// chests (only an artifact could stop it).
#[actix_web::test]
async fn the_ceiling_ignores_thrown_away_jewellery() {
    let Some((g, mut conn)) = fixture_with(sd(), game_data()).await else {
        return;
    };
    give_chests(&mut conn, &[(5, 30); 5], 0).await;
    let capacity = fill_backpack(&mut conn, backpack_ceiling).await;
    let mut req = open_req(&[(5, 5)], true);
    req.discard_jewellery = true;
    let r = open_own_core(&mut conn, &g, &req, false, DAY0)
        .await
        .unwrap();
    if r.items.is_empty() {
        assert_eq!(r.opened, 5);
        assert!(r.lines[0].stopped.is_none());
    } else {
        assert!(
            r.items
                .iter()
                .all(|i| store_bundles::is_artifact(&i.template_id))
        );
    }
    assert!(r.opened > 0);
    let after = row(&mut conn, USER, CHAR).await;
    assert!(gift_capacity::backpack_used(&after.inventory.0) <= backpack_ceiling(capacity));
}

/// Store chests with "Schmuck wegwerfen": bought and opened as before, the
/// rings and necklaces leave the backpack again at once.
#[actix_web::test]
async fn store_chests_throw_away_jewellery() {
    let Some((g, mut conn)) = fixture_with(sd(), game_data()).await else {
        return;
    };
    give_chests(&mut conn, &[], 10).await;
    let product = shop_chests(&g.static_data, DAY0, 30)
        .into_iter()
        .find(|c| c.tier == 5)
        .unwrap()
        .terms
        .product_id;
    let before = row(&mut conn, USER, CHAR).await;
    let ids_before: HashSet<Uuid> = before
        .inventory
        .0
        .backpack
        .items
        .0
        .keys()
        .copied()
        .collect();
    let req = BuyChestsRequest {
        user_id: USER,
        character_id: CHAR,
        alt_uuid: None,
        request_id: Uuid::new_v4(),
        lines: vec![BuyChestLine {
            product_id: product,
            quantity: 10,
            unit_price: 1,
        }],
        dismantle: false,
        discard_jewellery: true,
    };
    let r = buy_chests_core(&mut conn, &g, &req, DAY0).await.unwrap();
    assert!(r.opened > 0);
    assert_eq!(r.gems_spent, r.opened);
    assert!(r.items.iter().all(|i| !is_jewel(&g, i.template_id)));
    let after = row(&mut conn, USER, CHAR).await;
    for (id, it) in &after.inventory.0.backpack.items.0 {
        if !ids_before.contains(id) {
            assert!(!is_jewel(&g, it.item_template_id), "{id} should be gone");
        }
    }
    assert_eq!(
        after.inventory.0.backpack.items.0.len() - ids_before.len(),
        r.items.len()
    );
}
