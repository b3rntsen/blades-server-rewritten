//! The arena trophy track **above 2500, up to 20000** — a HauDrauf rule for the
//! common good (tracker #625, 2026-11-25), shipped under the owner's standing
//! pre-approval for his reversible rules. NOT RETAIL: retail's ladder ends at
//! arena 6 level 1 (2500 cups) and paid nothing beyond it.
//!
//! His request: "Übernehme dabei die Belohnungen von 2000 bis 2500. Einmal alle 50
//! Punkte die gleichen Belohnungen und alle 500 Punkte die legendäre Truhe.
//! Edelsteine und Rüstungsteile nicht mehr bei den 500er Stufen, sondern als
//! Geschenk wenn man in die Stadt geht 3x das höchste Donnerstagspaket mit
//! Zutaten. Das ganze bitte bis 10000 einrichten."
//!
//! # The table
//!
//! For every 50-cup step `t` in `2550..=20000` (raised from 10000 by HauDrauf,
//! #625, 2026-12-10: "Bitte bis 20000 einrichten, da die 10000 diesen Monat
//! wohl nicht reichen."):
//!
//! * `t` a multiple of 500 (3000, 3500, ... 20000): one **Legendary chest**
//!   (rarity 5, what 2500 pays), and a **town gift** of 3x the Heroic Enchanter
//!   pack — the highest of the Enchanter's Thursday packs, ingredients only
//!   ([`HEROIC_ENCHANTER_PACK`], contents from `global_shop_grants.json`). No
//!   Gems and no Blades armour piece at these steps.
//! * otherwise: exactly what the rung `2000 + t % 500` pays — its
//!   `rewards_once_reached` chest and its fixed loot-table stackables at the
//!   character's level ([`template_rung`]). Retail has no rung at 2450; its
//!   copies (2950, 3450, ... 9950) pay what 2400 pays (HauDrauf, #625,
//!   2026-11-25 21:15).
//!
//! The steps ride the existing promotion path (`arena_ladder::promotion_rewards_in_season`):
//! a step pays once, when the season's high-water mark first crosses it, on the
//! match-end card and durably in the same transaction. The arena/level the card
//! reports stays arena 6 level 1 — the client's own ladder (`loot.json` in the
//! APK) has no rungs past 2500, so no new tier is invented for it.
//!
//! # From which season
//!
//! "Für den nächsten Monat": from the season after the one live when this was
//! written. The seasons it does NOT apply to are named ([`SEASONS_BEFORE_TRACK`]),
//! so a match is judged by the season its character is stamped with — never by
//! the wall clock, which would switch it on mid-season.
//!
//! # Season 5 (January 2027): milestone gifts instead of Thursday packs
//!
//! HauDrauf, moderator board item 34 (2026-12-23 06:01 and 08:22): "Bitte für
//! Januar die Sigel und die Donnerstagstruhen aus der Arena entfernen. Dafür gibt
//! es [ab 3000], alle 500 Punkte 20 Siegel, 100 GSG und je 500 von den 7
//! Zutaten [aus den Donnerstagstruhen]." In the seasons named in
//! [`MILESTONE_GIFT_SEASONS`] (Season 5, "Nyold: Annus Primus", only):
//!
//! * the 500-cup town gift is the **milestone gift** ([`milestone_gift_items`]):
//!   20 Sigils, 100 Grand Soul Gems and 500 each of the seven enchanting
//!   ingredients the Heroic Enchanter (Thursday) pack carries — **no** Heroic
//!   Enchanter packs;
//! * the milestones do not stop at [`TRACK_CEILING`]: past 20000 every 500 cups
//!   still mints the milestone gift (no chest — the track's chests end at
//!   20000), up to the loop guard [`MILESTONE_GUARD`];
//! * everything else on the track (the 50-cup copies, the Legendary chest at
//!   each 500-cup step up to 20000) is unchanged.
//!
//! The fight Sigil (`arena_bonus_rewards::match_sigil`) already ends on
//! 2027-01-01 00:00 UTC, before Season 5 opens, so nothing pays a Sigil per
//! ordinary arena fight in January. A gift minted in an earlier season keeps
//! its own contents when claimed later: the contents follow the season stored
//! with the gift, never the season live at claim time.
//!
//! # Revert
//!
//! `ARENA_TROPHY_TRACK_10K=0` in the arena env turns the whole track off without
//! a rebuild (gifts already earned stay claimable).

use std::collections::HashMap;
use std::sync::OnceLock;

use blades_lib::economy::RewardGrant;
use blades_lib::server_state::{ArenaTrophyGift, ServerState};
use blades_lib::static_data::{GiftDef, GiftItem};
use uuid::{Uuid, uuid};

use super::arena_ladder::{ARENA_LADDER, ArenaTier};

/// The track starts above this many cups (exclusive): retail's last rung.
pub const TRACK_FLOOR: i64 = 2500;
/// The last step paid (inclusive).
pub const TRACK_CEILING: i64 = 20_000;
/// A step every this many cups.
pub const TRACK_STEP: i64 = 50;
/// Every this many cups, the Legendary chest and the town gift.
pub const GIFT_STEP: i64 = 500;
/// The chest a 500-cup step pays: Legendary, as at 2500.
pub const GIFT_STEP_CHEST_RARITY: u8 = 5;
/// The 500-cup band whose rungs the other steps copy (2000..2500).
pub const TEMPLATE_BAND_START: i64 = 2000;
/// `IAP_GemPack05_d_HeroicEnchanter` — the highest of the Enchanter's Thursday
/// window packs (Apprentice 350 / Journeyman 350 / Expert 480 / Heroic 674 items).
pub const HEROIC_ENCHANTER_PACK: Uuid = uuid!("6ec8f67f-2cef-41aa-a7fc-f46237ae809c");
/// Packs per town gift.
pub const PACKS_PER_GIFT: u64 = 3;
/// The most trophy-track chests one match-end card lists. A climb across many
/// steps at once (a season recompute leaving the high-water mark below the cups)
/// still pays every chest durably; the card shows the first few and the durable
/// write moves `treasuryVersion` one further, so the client refetches the rest.
pub const CARD_TRACK_CHESTS: usize = 3;

/// `(ladder chests, track chests)` the card lists out of `promo.chests`.
pub fn card_chest_counts(promo: &super::arena_ladder::PromotionRewards) -> (usize, usize) {
    let ladder = promo.chests.len() - promo.track_chests;
    (ladder, promo.track_chests.min(CARD_TRACK_CHESTS))
}

/// Whether the card hides track chests the durable write grants.
pub fn card_hides_track_chests(promo: &super::arena_ladder::PromotionRewards) -> bool {
    promo.track_chests > CARD_TRACK_CHESTS
}

/// Server-side description of the gift (the client shows the generic gift copy).
pub const GIFT_DESCRIPTION: &str = "Arena: 3x Heroic Enchanter pack for a 500-cup step";

/// Season 5, "Nyold: Annus Primus" (production `arena_seasons` number 5,
/// 2027-01-01 07:00 UTC to 2027-02-01 07:00 UTC).
pub const SEASON_5: Uuid = uuid!("0c9cca63-a088-4df0-98f8-c178d3c15f8c");

/// Seasons whose 500-cup town gift is the milestone gift (HauDrauf, board item
/// 34) instead of 3x the Heroic Enchanter pack. Add a season id here to carry
/// the rule into another month; remove it to go back to the packs.
pub const MILESTONE_GIFT_SEASONS: [Uuid; 1] = [SEASON_5];

/// The first milestone: "ab 3000" (HauDrauf, board item 34, 2026-12-23 08:22).
pub const MILESTONE_FLOOR: i64 = 3000;

/// Where milestone-only steps above [`TRACK_CEILING`] stop. Not a rule — a loop
/// guard so a corrupt high-water mark cannot mint thousands of gifts; Season 4's
/// best was 16960.
pub const MILESTONE_GUARD: i64 = 100_000;

/// Sigils in one milestone gift.
pub const MILESTONE_SIGILS: u64 = 20;
/// `SoulGem8`, the Grand Soul Gem.
pub const GRAND_SOUL_GEM: Uuid = uuid!("68d7941e-8c8d-47bf-9f66-becb058f1817");
/// Grand Soul Gems in one milestone gift ("100 GSG").
pub const MILESTONE_GRAND_SOUL_GEMS: u64 = 100;
/// Each ingredient in one milestone gift.
pub const MILESTONE_INGREDIENT_EACH: u64 = 500;
/// The seven enchanting ingredients of the Heroic Enchanter (Thursday) pack —
/// the pack's non-soul-gem lines (its other four are Petty, Elevated, Grand and
/// Glorious soul gems).
pub const THURSDAY_PACK_INGREDIENTS: [(Uuid, &str); 7] = [
    (uuid!("05b4dd6b-796f-4088-a772-0e33ea3db976"), "Frost Salts"),
    (uuid!("f1c5c03c-5297-48fb-a9d2-5f32bffb467c"), "Fire Salts"),
    (uuid!("10c54e43-a2a1-4833-9491-4c19149f43b5"), "Void Salts"),
    (uuid!("9687d83c-aa7b-4cf3-a69f-0bba8204fa61"), "Glow Dust"),
    (uuid!("07f380dd-f123-4ef7-9b12-8b9fdb03c3e1"), "Imp Stool"),
    (uuid!("7116a2a8-ac2d-4cd9-8b7c-b80c397d3f50"), "Honeycomb"),
    (uuid!("8b7d0044-3a38-4ee0-af45-d2892b0f508d"), "Deathbell"),
];
/// Server-side description of the milestone gift.
pub const MILESTONE_GIFT_DESCRIPTION: &str =
    "Arena: 20 Sigils, 100 Grand Soul Gems and 500 of each ingredient for a 500-cup milestone";

/// Whether the 500-cup town gift in `season_id` is the milestone gift.
pub fn milestone_gift_season(season_id: Uuid) -> bool {
    MILESTONE_GIFT_SEASONS.contains(&season_id)
}

/// Seasons the track does not apply to: everything up to and including the one
/// live on 2026-11-25 (season 3, ends 2026-11-28). From season 4 on, it applies.
pub const SEASONS_BEFORE_TRACK: [Uuid; 4] = [
    // The compile-time season `arena_season::SEASON_2026_09`.
    uuid!("9b3f1c74-5a20-4f8e-9d61-2c07ab54e319"),
    // Production `arena_seasons` 1, 2 and 3.
    uuid!("6d26822b-ef37-4c54-9572-29344096464a"),
    uuid!("caee78e3-1bca-4a5c-9f77-d91761f15155"),
    uuid!("f1f9ee77-023d-4abf-ba1a-8873980e9900"),
];

/// The kill switch: `ARENA_TROPHY_TRACK_10K=0|false|off|no` turns the track off.
/// Unset = on (the season gate still applies).
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("ARENA_TROPHY_TRACK_10K")
            .map(|v| !matches!(v.trim(), "0" | "false" | "off" | "no"))
            .unwrap_or(true)
    })
}

/// Whether the track applies in the season a character is stamped with. An
/// unstamped character (nil) is not in a season and gets nothing past 2500.
pub fn applies_to_season(season_id: Uuid) -> bool {
    !season_id.is_nil() && !SEASONS_BEFORE_TRACK.contains(&season_id)
}

/// [`enabled`] and [`applies_to_season`].
pub fn active_for(season_id: Uuid) -> bool {
    enabled() && applies_to_season(season_id)
}

/// What one step above 2500 pays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepReward {
    /// A copy of a rung in `2050..=2400`.
    Copy(&'static ArenaTier),
    /// A 500-cup step: Legendary chest + town gift.
    GiftStep,
    /// A 500-cup milestone past [`TRACK_CEILING`] in a milestone-gift season:
    /// the town gift only.
    MilestoneOnly,
}

/// Offset 450 has no retail rung; its copies pay the 2400 rung (#625).
const RUNGLESS_OFFSET: i64 = 450;
const RUNGLESS_OFFSET_PAYS_AS: i64 = 400;

/// The 2000-2500 rung a step copies: `2000 + t % 500`, with offset 450 (no
/// retail rung) paying as 2400. `None` at a 500-cup step.
pub fn template_rung(threshold: i64) -> Option<&'static ArenaTier> {
    let mut offset = threshold.rem_euclid(GIFT_STEP);
    if offset == 0 {
        return None;
    }
    if offset == RUNGLESS_OFFSET {
        offset = RUNGLESS_OFFSET_PAYS_AS;
    }
    ARENA_LADDER
        .iter()
        .find(|t| t.required_trophies == TEMPLATE_BAND_START + offset)
}

/// What the step at `threshold` pays, or `None` when it is not a step of the
/// track.
pub fn step_reward(threshold: i64) -> Option<StepReward> {
    if threshold <= TRACK_FLOOR || threshold > TRACK_CEILING || threshold % TRACK_STEP != 0 {
        return None;
    }
    if threshold % GIFT_STEP == 0 {
        return Some(StepReward::GiftStep);
    }
    template_rung(threshold).map(StepReward::Copy)
}

/// Every paying step crossed when the high-water mark moves `old -> new`
/// (exclusive of `old`, inclusive of `new`), ascending.
pub fn steps_crossed(old_high_water: i64, new_high_water: i64) -> Vec<(i64, StepReward)> {
    steps_crossed_in(old_high_water, new_high_water, false)
}

/// [`steps_crossed`], plus — when `milestones_past_ceiling` (a milestone-gift
/// season) — a [`StepReward::MilestoneOnly`] every 500 cups above
/// [`TRACK_CEILING`], up to [`MILESTONE_GUARD`].
pub fn steps_crossed_in(
    old_high_water: i64,
    new_high_water: i64,
    milestones_past_ceiling: bool,
) -> Vec<(i64, StepReward)> {
    let lo = old_high_water.max(TRACK_FLOOR);
    let hi = new_high_water.min(TRACK_CEILING);
    let mut out: Vec<(i64, StepReward)> = if hi <= lo {
        Vec::new()
    } else {
        let first = (lo / TRACK_STEP + 1) * TRACK_STEP;
        (first..=hi)
            .step_by(TRACK_STEP as usize)
            .filter_map(|t| step_reward(t).map(|r| (t, r)))
            .collect()
    };
    if milestones_past_ceiling {
        let lo = old_high_water.max(TRACK_CEILING);
        let hi = new_high_water.min(MILESTONE_GUARD);
        if hi > lo {
            let first = (lo / GIFT_STEP + 1) * GIFT_STEP;
            out.extend(
                (first..=hi)
                    .step_by(GIFT_STEP as usize)
                    .map(|t| (t, StepReward::MilestoneOnly)),
            );
        }
    }
    out
}

/// The town gift's `globalGiftId`: deterministic per (character, season, step),
/// so a step can only ever mint one gift however often it is recorded.
pub fn gift_id(character_id: Uuid, season_id: Uuid, threshold: i64) -> Uuid {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(b"arena-trophy-track-gift\0");
    h.update(character_id.as_bytes());
    h.update(season_id.as_bytes());
    h.update(threshold.to_be_bytes());
    let digest = h.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    Uuid::new_v8(bytes)
}

/// Record the town gift for a 500-cup step. `false` when it already exists.
pub fn record_gift(
    state: &mut ServerState,
    character_id: Uuid,
    season_id: Uuid,
    threshold: i64,
    now_secs: i64,
) -> bool {
    let id = gift_id(character_id, season_id, threshold);
    if state.arena_trophy_gifts.contains_key(&id) {
        return false;
    }
    state.arena_trophy_gifts.insert(
        id,
        ArenaTrophyGift {
            threshold,
            season_id,
            created_at: now_secs,
        },
    );
    true
}

/// Whether `gift_id` is one of this state's trophy gifts, and claimed.
pub fn is_claimed(state: &ServerState, gift_id: &Uuid) -> bool {
    state.gift_claims.get(gift_id).copied().unwrap_or(0) > 0
}

/// Unclaimed trophy gifts, oldest first.
pub fn pending(state: &ServerState) -> Vec<(Uuid, ArenaTrophyGift)> {
    let mut out: Vec<_> = state
        .arena_trophy_gifts
        .iter()
        .filter(|(id, _)| !is_claimed(state, id))
        .map(|(id, g)| (*id, g.clone()))
        .collect();
    out.sort_by_key(|(id, g)| (g.created_at, g.threshold, *id));
    out
}

/// The milestone gift's lines (board item 34): 20 Sigils, 100 Grand Soul Gems
/// and 500 of each of the seven Thursday-pack ingredients, sorted by template.
/// All stackables or currency, so a full backpack never holds any of it back.
pub fn milestone_gift_items() -> Vec<GiftItem> {
    let line = |item_template_id: Uuid, quantity: u64| GiftItem {
        item_template_id,
        quantity,
        arcane_tier: None,
        enchanting: Vec::new(),
        jewel_grade: None,
    };
    let mut items = vec![
        line(blades_lib::economy::SIGIL, MILESTONE_SIGILS),
        line(GRAND_SOUL_GEM, MILESTONE_GRAND_SOUL_GEMS),
    ];
    items.extend(
        THURSDAY_PACK_INGREDIENTS
            .iter()
            .map(|(id, _)| line(*id, MILESTONE_INGREDIENT_EACH)),
    );
    items.sort_by_key(|i| i.item_template_id);
    items
}

/// The gift as a `globalGiftOverride`, by the season the gift was minted in
/// (`ArenaTrophyGift::season_id`): the milestone gift in a
/// [`MILESTONE_GIFT_SEASONS`] season, otherwise the Heroic Enchanter pack's
/// stackables times [`PACKS_PER_GIFT`]. Claimable once, no window. `None` when
/// the pack is needed but missing from the shop grants (the static data failed
/// to load).
pub fn gift_def(
    gift_id: Uuid,
    season_id: Uuid,
    shop_grants: &HashMap<Uuid, RewardGrant>,
) -> Option<GiftDef> {
    if milestone_gift_season(season_id) {
        return Some(GiftDef {
            global_gift_id: gift_id,
            items: milestone_gift_items(),
            chests: Vec::new(),
            start_time: 0,
            end_time: 0,
            claim_count_limit: 1,
            description: Some(MILESTONE_GIFT_DESCRIPTION.into()),
        });
    }
    let pack = shop_grants.get(&HEROIC_ENCHANTER_PACK)?;
    if pack.stackable_items.is_empty() && pack.currencies.is_empty() {
        return None;
    }
    let mut items: Vec<GiftItem> = pack
        .stackable_items
        .iter()
        .chain(pack.currencies.iter())
        .map(|(template, quantity)| GiftItem {
            item_template_id: *template,
            quantity: quantity.saturating_mul(PACKS_PER_GIFT),
            arcane_tier: None,
            enchanting: Vec::new(),
            jewel_grade: None,
        })
        .collect();
    items.sort_by_key(|i| i.item_template_id);
    Some(GiftDef {
        global_gift_id: gift_id,
        items,
        chests: Vec::new(),
        start_time: 0,
        end_time: 0,
        claim_count_limit: 1,
        description: Some(GIFT_DESCRIPTION.into()),
    })
}

/// The live alt's unclaimed trophy gifts, read from its `server_state`. What
/// `/announcements` advertises.
pub async fn pending_for_character(
    conn: &mut diesel_async::AsyncPgConnection,
    character_id: Uuid,
) -> anyhow::Result<Vec<(Uuid, ArenaTrophyGift)>> {
    use diesel::{ExpressionMethods, OptionalExtension, QueryDsl};
    use diesel_async::RunQueryDsl;
    let state: Option<serde_json::Value> = {
        use crate::schema::characters::dsl as c;
        c::characters
            .filter(c::id.eq(character_id))
            .select(c::server_state)
            .first(conn)
            .await
            .optional()?
    };
    let Some(state) = state else {
        return Ok(Vec::new());
    };
    let state: ServerState = serde_json::from_value(state)?;
    Ok(pending(&state))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arena::arena_ladder;

    const SEASON_4: Uuid = uuid!("3ee6c4e6-8f46-4a17-bba6-9c30b36bd179");
    const SEASON_3: Uuid = uuid!("f1f9ee77-023d-4abf-ba1a-8873980e9900");

    fn shop_grants() -> HashMap<Uuid, RewardGrant> {
        serde_json::from_str(include_str!(
            "../../../deploy/static/global_shop_grants.json"
        ))
        .expect("global_shop_grants.json parses")
    }

    /// 2550..=20000 in steps of 50 is 350 steps; 35 are 500-cup steps
    /// (3000..=20000); the 35 copies of the rung-less 2450 pay as 2400.
    #[test]
    fn the_track_has_a_step_every_50_cups_to_20000() {
        let steps = steps_crossed(0, 1_000_000);
        assert_eq!(steps.first().map(|s| s.0), Some(2550));
        assert_eq!(steps.last().map(|s| s.0), Some(20_000));
        let gifts: Vec<i64> = steps
            .iter()
            .filter(|(_, r)| *r == StepReward::GiftStep)
            .map(|(t, _)| *t)
            .collect();
        assert_eq!(gifts, (3000..=20_000).step_by(500).collect::<Vec<_>>());
        assert_eq!(steps.len(), 350);
        for t in (2950..=19950).step_by(500) {
            let Some(StepReward::Copy(rung)) = step_reward(t) else {
                panic!("{t} should pay");
            };
            assert_eq!(rung.required_trophies, 2400, "{t} pays as 2400");
        }
        assert_eq!(
            arena_ladder::promotion_rewards_with_track(2940, 2960, 86, true).stackable_items,
            arena_ladder::promotion_rewards(2390, 2410, 86).stackable_items,
            "2950 pays 2400's gemstones"
        );
        assert_eq!(step_reward(20_050), None, "nothing past 20000");
        assert!(step_reward(10_050).is_some(), "10000-20000 now pays");
        assert_eq!(step_reward(2500), None, "2500 stays retail's own rung");
        assert_eq!(step_reward(2525), None, "not a 50-cup step");
    }

    /// Every non-500 step pays exactly what its 2000-2500 rung pays.
    #[test]
    fn a_50_cup_step_copies_its_2000_to_2500_rung() {
        for (t, want) in [
            (2550, 2050),
            (2600, 2100),
            (3200, 2200),
            (5400, 2400),
            (9850, 2350),
        ] {
            let Some(StepReward::Copy(rung)) = step_reward(t) else {
                panic!("{t} should copy a rung");
            };
            assert_eq!(rung.required_trophies, want);
        }
        // Copied chests: 2050 Gold, 2200 Silver.
        assert_eq!(template_rung(2550).unwrap().chests_once_reached, &[3]);
        assert_eq!(template_rung(3200).unwrap().chests_once_reached, &[2]);
    }

    #[test]
    fn crossing_is_exclusive_of_old_and_inclusive_of_new() {
        let at = |o, n| {
            steps_crossed(o, n)
                .into_iter()
                .map(|s| s.0)
                .collect::<Vec<_>>()
        };
        assert_eq!(at(2549, 2550), vec![2550]);
        assert_eq!(at(2550, 2599), Vec::<i64>::new());
        assert_eq!(at(2990, 3010), vec![3000]);
        assert_eq!(at(2400, 2600), vec![2550, 2600], "2500 is the ladder's");
        assert_eq!(at(19_990, 22_000), vec![20_000]);
        assert_eq!(at(3000, 2000), Vec::<i64>::new(), "a drop crosses nothing");
    }

    #[test]
    fn the_track_starts_with_the_season_after_season_3() {
        assert!(applies_to_season(SEASON_4));
        assert!(applies_to_season(Uuid::new_v4()), "any later season");
        assert!(!applies_to_season(SEASON_3));
        assert!(!applies_to_season(arena_season_2026_09()));
        assert!(!applies_to_season(Uuid::nil()));
    }

    fn arena_season_2026_09() -> Uuid {
        crate::arena::arena_season::SEASON_2026_09.id
    }

    /// The gift is 3x the Heroic Enchanter pack: 674 items a pack, 2022 a gift,
    /// ingredients only.
    #[test]
    fn the_town_gift_is_three_heroic_enchanter_packs() {
        let grants = shop_grants();
        let def = gift_def(Uuid::nil(), SEASON_4, &grants).expect("pack present");
        let total: u64 = def.items.iter().map(|i| i.quantity).sum();
        assert_eq!(total, 3 * 674);
        assert_eq!(def.items.len(), 11);
        assert_eq!(def.claim_count_limit, 1);
        assert!(
            def.items
                .iter()
                .all(|i| !blades_lib::economy::is_currency(i.item_template_id)),
            "no Gems in the gift"
        );
        // The pack is bigger than the Journeyman and Expert ones (Apprentice is
        // not in the recorded grants).
        for tier in [
            uuid!("ef234f68-8ee2-4fdd-8fbe-a8f9bf70fc21"),
            uuid!("69ab6e05-8968-41a2-b45e-997c8534e166"),
        ] {
            let n: u64 = grants[&tier].stackable_items.values().sum();
            assert!(n < 674, "{tier} has {n}");
        }
        assert!(gift_def(Uuid::nil(), SEASON_4, &HashMap::new()).is_none());
    }

    /// One gift per (character, season, step), however often it is recorded; a
    /// claimed gift is no longer pending; the next season mints a fresh one.
    #[test]
    fn a_step_mints_its_town_gift_once() {
        let ch = Uuid::from_u128(7);
        let mut state = ServerState::default();
        assert!(record_gift(&mut state, ch, SEASON_4, 3000, 10));
        assert!(!record_gift(&mut state, ch, SEASON_4, 3000, 20));
        assert!(record_gift(&mut state, ch, SEASON_4, 3500, 30));
        assert_eq!(state.arena_trophy_gifts.len(), 2);
        let pending_ids: Vec<i64> = pending(&state).iter().map(|(_, g)| g.threshold).collect();
        assert_eq!(pending_ids, vec![3000, 3500]);

        let first = gift_id(ch, SEASON_4, 3000);
        state.gift_claims.insert(first, 1);
        assert_eq!(pending(&state).len(), 1);
        assert!(is_claimed(&state, &first));

        let next_season = Uuid::from_u128(99);
        assert_ne!(gift_id(ch, next_season, 3000), first);
        assert_ne!(gift_id(Uuid::from_u128(8), SEASON_4, 3000), first);
    }

    /// The new field round-trips and an old row (without it) still loads.
    #[test]
    fn server_state_keeps_trophy_gifts() {
        let mut state = ServerState::default();
        record_gift(&mut state, Uuid::from_u128(1), SEASON_4, 4000, 5);
        let json = serde_json::to_value(&state).unwrap();
        // The exact path the claim route probes (`global_gift::trophy_gift_probe`).
        let id = gift_id(Uuid::from_u128(1), SEASON_4, 4000);
        assert!(json["arenaTrophyGifts"].get(id.to_string()).is_some());
        let back: ServerState = serde_json::from_value(json).unwrap();
        assert_eq!(back.arena_trophy_gifts, state.arena_trophy_gifts);
        let old: ServerState = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(old.arena_trophy_gifts.is_empty());
        assert!(
            serde_json::to_value(&ServerState::default())
                .unwrap()
                .get("arenaTrophyGifts")
                .is_none()
        );
    }

    /// The match path's promotion: a 500-cup step pays the Legendary chest and
    /// a town gift — no Gems, no Blades piece; a 50-cup step pays its copied
    /// rung's chest and fixed loot.
    #[test]
    fn promotion_rewards_pay_the_track_above_2500() {
        let gift = arena_ladder::promotion_rewards_with_track(2990, 3010, 86, true);
        assert_eq!(gift.chests, vec![(5, 86)]);
        assert!(gift.currencies.is_empty(), "no Gems at a 500-cup step");
        assert!(gift.items.is_empty(), "no Blades piece at a 500-cup step");
        assert!(gift.stackable_items.is_empty());
        assert_eq!(gift.town_gift_thresholds, vec![3000]);
        assert_eq!(gift.new_tier, None, "the ladder tier does not move");

        // 2600 copies 2100: Arena5 level 3's fixed loot at level 86, no chest.
        let copy = arena_ladder::promotion_rewards_with_track(2560, 2610, 86, true);
        let rung_2100 = arena_ladder::promotion_rewards(2090, 2110, 86);
        assert_eq!(copy.chests, rung_2100.chests);
        assert_eq!(copy.stackable_items, rung_2100.stackable_items);
        assert!(!copy.stackable_items.is_empty());
        assert_eq!(copy.loot_thresholds, vec![2600]);
        assert!(copy.town_gift_thresholds.is_empty());

        // Across 2500: the retail rung untouched (Legendary, 600 Gems, Sword +
        // Helmet), then 2550 (Gold, as 2050) and 2600.
        let across = arena_ladder::promotion_rewards_with_track(2490, 2600, 50, true);
        let retail = arena_ladder::promotion_rewards(2490, 2510, 50);
        assert_eq!(across.chests, vec![(5, 50), (3, 50)]);
        assert_eq!(across.currencies, retail.currencies);
        assert_eq!(across.items, retail.items);
        assert_eq!(across.loot_thresholds, vec![2500, 2600]);

        // A long climb pays every step once: 2501 -> 20000 is 35 Legendary
        // chests and gifts, plus the copied Gold/Silver chests.
        let all = arena_ladder::promotion_rewards_with_track(2501, 30_000, 86, true);
        assert_eq!(all.town_gift_thresholds.len(), 35);
        assert_eq!(all.chests.iter().filter(|c| c.0 == 5).count(), 35);
        assert_eq!(all.chests.iter().filter(|c| c.0 == 3).count(), 35 * 4);
        assert_eq!(all.chests.iter().filter(|c| c.0 == 2).count(), 35 * 3);
    }

    /// Off for the current season, on for the next; and nothing changes below
    /// 2500 either way.
    #[test]
    fn promotion_rewards_are_gated_on_the_season() {
        let off = arena_ladder::promotion_rewards_in_season(2990, 3010, 86, SEASON_3);
        assert!(off.is_empty());
        assert!(off.town_gift_thresholds.is_empty());
        let on = arena_ladder::promotion_rewards_in_season(2990, 3010, 86, SEASON_4);
        assert_eq!(on.town_gift_thresholds, vec![3000]);
        assert_eq!(
            arena_ladder::promotion_rewards_in_season(180, 2400, 86, SEASON_4),
            arena_ladder::promotion_rewards(180, 2400, 86)
        );
        assert!(
            arena_ladder::promotion_rewards_with_track(2990, 3010, 86, false).is_empty(),
            "without the track nothing is paid past 2500"
        );
    }

    /// `pending_for_character` reads the live row's `server_state` as written.
    #[tokio::test]
    async fn pending_gifts_are_read_from_the_character_row() {
        use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
        let Some(url) = std::env::var("TEST_DATABASE_URL").ok() else {
            eprintln!("SKIP: TEST_DATABASE_URL unset — trophy gift read not verified");
            return;
        };
        let mut conn = AsyncPgConnection::establish(&url).await.unwrap();
        conn.begin_test_transaction().await.unwrap();
        let schema = format!("t{}", Uuid::new_v4().simple());
        let ch = Uuid::from_u128(0x625);
        let mut state = ServerState::default();
        record_gift(&mut state, ch, SEASON_4, 3000, 1);
        record_gift(&mut state, ch, SEASON_4, 3500, 2);
        state.gift_claims.insert(gift_id(ch, SEASON_4, 3000), 1);
        for stmt in [
            format!("CREATE SCHEMA {schema}"),
            format!("SET LOCAL search_path TO {schema}"),
            "CREATE TABLE characters (id UUID PRIMARY KEY, server_state JSONB NOT NULL)".into(),
        ] {
            diesel::sql_query(stmt).execute(&mut conn).await.unwrap();
        }
        diesel::sql_query("INSERT INTO characters VALUES ($1, $2)")
            .bind::<diesel::sql_types::Uuid, _>(ch)
            .bind::<diesel::sql_types::Jsonb, _>(serde_json::to_value(&state).unwrap())
            .execute(&mut conn)
            .await
            .unwrap();
        let pending = pending_for_character(&mut conn, ch).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].1.threshold, 3500);
        assert!(
            pending_for_character(&mut conn, Uuid::from_u128(1))
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// The card lists the ladder's chests and at most `CARD_TRACK_CHESTS` of the
    /// track's; the durable write knows when it hid some.
    #[test]
    fn the_card_caps_track_chests() {
        let few = arena_ladder::promotion_rewards_with_track(2490, 2600, 86, true);
        assert_eq!(few.track_chests, 1, "2550's Gold; 2500 is the ladder's");
        assert_eq!(card_chest_counts(&few), (1, 1));
        assert!(!card_hides_track_chests(&few));
        // The ladder alone (what rewardNewLevelArena is built from) has no track part.
        let only_track = arena_ladder::promotion_rewards(2990, 3010, 86);
        assert!(only_track.is_empty(), "a track-only crossing sends `{{}}`");

        let many = arena_ladder::promotion_rewards_with_track(2501, 10_000, 86, true);
        assert_eq!(card_chest_counts(&many), (0, CARD_TRACK_CHESTS));
        assert!(card_hides_track_chests(&many));
        assert_eq!(many.track_chests, many.chests.len());
    }

    // ---- Season 5 milestone gifts (HauDrauf, board item 34) ----

    /// Production `arena_seasons` number 5 opens 2027-01-01 07:00 UTC and closes
    /// 2027-02-01 07:00 UTC.
    const SEASON_5_OPENS: i64 = 1_798_786_800;
    const SEASON_5_CLOSES: i64 = 1_801_465_200;

    fn quantity(def: &GiftDef, id: Uuid) -> u64 {
        def.items
            .iter()
            .filter(|i| i.item_template_id == id)
            .map(|i| i.quantity)
            .sum()
    }

    /// The Season 5 gift is exactly 20 Sigils, 100 Grand Soul Gems and 500 of
    /// each of the seven Thursday-pack ingredients — and no Heroic pack line
    /// beyond those (no Petty, Elevated or Glorious soul gems).
    #[test]
    fn the_season_5_gift_is_sigils_grand_soul_gems_and_500_of_each_ingredient() {
        let def = gift_def(Uuid::nil(), SEASON_5, &shop_grants()).expect("season 5 gift");
        assert_eq!(def.items.len(), 9);
        assert_eq!(quantity(&def, blades_lib::economy::SIGIL), 20);
        assert_eq!(quantity(&def, GRAND_SOUL_GEM), 100);
        for (id, name) in THURSDAY_PACK_INGREDIENTS {
            assert_eq!(quantity(&def, id), 500, "{name}");
        }
        assert_eq!(def.claim_count_limit, 1);
        assert!(def.chests.is_empty());
        assert_eq!(def.description.as_deref(), Some(MILESTONE_GIFT_DESCRIPTION));
        // Built without the shop grants: it does not depend on the pack.
        let lines = |d: &GiftDef| {
            d.items
                .iter()
                .map(|i| (i.item_template_id, i.quantity))
                .collect::<Vec<_>>()
        };
        let bare = gift_def(Uuid::nil(), SEASON_5, &HashMap::new()).expect("no pack needed");
        assert_eq!(lines(&bare), lines(&def));
    }

    /// The seven ingredients are the Heroic Enchanter (Thursday) pack's
    /// non-soul-gem lines; Grand Soul Gem is one of its soul gems.
    #[test]
    fn the_seven_ingredients_are_the_thursday_packs_non_soul_gem_lines() {
        let grants = shop_grants();
        let pack = &grants[&HEROIC_ENCHANTER_PACK];
        let soul_gems = [
            uuid!("19ce1a65-057f-4f34-a0ed-27de7c085662"), // Petty
            uuid!("a3351353-f613-4368-bac7-05783f857b07"), // Elevated
            GRAND_SOUL_GEM,
            uuid!("bafe6ed5-6473-4a4c-aef5-421d3af5c8cb"), // Glorious
        ];
        let mut ingredients: Vec<Uuid> = pack
            .stackable_items
            .keys()
            .copied()
            .filter(|id| !soul_gems.contains(id))
            .collect();
        ingredients.sort();
        let mut ours: Vec<Uuid> = THURSDAY_PACK_INGREDIENTS
            .iter()
            .map(|(id, _)| *id)
            .collect();
        ours.sort();
        assert_eq!(ingredients, ours);
        assert!(pack.stackable_items.contains_key(&GRAND_SOUL_GEM));
    }

    /// Claimed, the gift credits the Sigils to the wallet and the rest to the
    /// backpack as stackables — nothing is gear, so a full backpack defers nothing.
    #[test]
    fn the_season_5_gift_claims_as_wallet_sigils_and_stackables() {
        let def = gift_def(Uuid::nil(), SEASON_5, &HashMap::new()).unwrap();
        let reward = blades_lib::features::gifts::build_gift_reward(
            &def,
            &HashMap::new(),
            &blades_lib::features::repair::RepairData::default(),
        );
        assert_eq!(
            reward.currencies.get(&blades_lib::economy::SIGIL),
            Some(&20)
        );
        assert_eq!(reward.currencies.len(), 1);
        assert_eq!(reward.stackable_items.get(&GRAND_SOUL_GEM), Some(&100));
        assert_eq!(reward.stackable_items.len(), 8);
        assert!(reward.items.is_empty(), "no gear");
        assert!(reward.chests.is_empty());
    }

    /// Other seasons keep 3x the Heroic Enchanter pack: Season 4 (whose gifts
    /// may still be claimed in January) and any later, unnamed season.
    #[test]
    fn other_seasons_keep_the_heroic_enchanter_packs() {
        let grants = shop_grants();
        for season in [SEASON_4, Uuid::from_u128(0x6)] {
            let def = gift_def(Uuid::nil(), season, &grants).unwrap();
            assert_eq!(def.items.len(), 11, "{season}");
            assert_eq!(def.items.iter().map(|i| i.quantity).sum::<u64>(), 3 * 674);
            assert_eq!(quantity(&def, blades_lib::economy::SIGIL), 0);
            assert_eq!(def.description.as_deref(), Some(GIFT_DESCRIPTION));
            assert!(!milestone_gift_season(season));
        }
        assert!(milestone_gift_season(SEASON_5));
    }

    /// Crossing 3000 in Season 5 mints one milestone (with 3000's Legendary
    /// chest, as before); nothing below 3000 is a milestone.
    #[test]
    fn season_5_pays_the_first_milestone_at_3000() {
        let at = |o, n| arena_ladder::promotion_rewards_in_season(o, n, 86, SEASON_5);
        let first = at(2990, 3010);
        assert_eq!(first.town_gift_thresholds, vec![MILESTONE_FLOOR]);
        assert_eq!(first.chests, vec![(5, 86)]);
        assert!(
            at(2500, 2999).town_gift_thresholds.is_empty(),
            "2500 is not one"
        );
        assert!(at(0, 2999).town_gift_thresholds.is_empty());
    }

    /// One fight that lifts the high-water mark across several milestones mints
    /// every one of them, in order.
    #[test]
    fn season_5_pays_every_milestone_crossed_in_one_fight() {
        let promo = arena_ladder::promotion_rewards_in_season(2900, 4100, 86, SEASON_5);
        assert_eq!(promo.town_gift_thresholds, vec![3000, 3500, 4000]);
        let mut state = ServerState::default();
        let ch = Uuid::from_u128(0x34);
        for &t in &promo.town_gift_thresholds {
            assert!(record_gift(
                &mut state,
                ch,
                SEASON_5,
                t,
                SEASON_5_OPENS + 60
            ));
        }
        let pending_thresholds: Vec<i64> =
            pending(&state).iter().map(|(_, g)| g.threshold).collect();
        assert_eq!(pending_thresholds, vec![3000, 3500, 4000]);
    }

    /// No double pay: the high-water mark only crosses a milestone once, and a
    /// milestone recorded again (a replayed fight) mints nothing; a claimed
    /// milestone stays claimed.
    #[test]
    fn season_5_never_pays_a_milestone_twice() {
        let at = |o, n| arena_ladder::promotion_rewards_in_season(o, n, 86, SEASON_5);
        assert_eq!(at(2990, 3010).town_gift_thresholds, vec![3000]);
        // The next fight starts from the raised high-water mark.
        assert!(at(3010, 3490).town_gift_thresholds.is_empty());
        // Dropping below and climbing back does not move the high-water mark.
        assert!(at(3010, 3010).town_gift_thresholds.is_empty());

        let ch = Uuid::from_u128(0x35);
        let mut state = ServerState::default();
        assert!(record_gift(&mut state, ch, SEASON_5, 3000, 1));
        assert!(!record_gift(&mut state, ch, SEASON_5, 3000, 2));
        assert_eq!(state.arena_trophy_gifts.len(), 1);
        state.gift_claims.insert(gift_id(ch, SEASON_5, 3000), 1);
        assert!(!record_gift(&mut state, ch, SEASON_5, 3000, 3));
        assert!(pending(&state).is_empty());
        // Alts are separate players: another character has its own milestone.
        assert_ne!(
            gift_id(Uuid::from_u128(0x36), SEASON_5, 3000),
            gift_id(ch, SEASON_5, 3000)
        );
    }

    /// In Season 5 the milestones go on past 20000 (town gift only, no chest);
    /// in other seasons the track still ends at 20000.
    #[test]
    fn season_5_milestones_continue_past_20000() {
        let s5 = arena_ladder::promotion_rewards_in_season(19_900, 21_100, 86, SEASON_5);
        assert_eq!(s5.town_gift_thresholds, vec![20_000, 20_500, 21_000]);
        assert_eq!(
            s5.chests.iter().filter(|c| c.0 == 5).count(),
            1,
            "20000's chest only"
        );
        let s4 = arena_ladder::promotion_rewards_in_season(19_900, 21_100, 86, SEASON_4);
        assert_eq!(s4.town_gift_thresholds, vec![20_000]);
        assert_eq!(s5.chests, s4.chests, "the chests are unchanged");
        // Bounded by the loop guard, however wild the mark.
        let wild = steps_crossed_in(0, i64::MAX, true);
        assert_eq!(wild.last().map(|s| s.0), Some(MILESTONE_GUARD));
        // Starting above the ceiling crosses only the milestones past it.
        assert_eq!(
            steps_crossed_in(20_000, 20_999, true),
            vec![(20_500, StepReward::MilestoneOnly)]
        );
    }

    /// Other seasons' payouts are unchanged by the Season 5 rule.
    #[test]
    fn season_5_rule_leaves_other_seasons_unchanged() {
        for season in [SEASON_4, Uuid::from_u128(0x7)] {
            assert_eq!(
                arena_ladder::promotion_rewards_in_season(2501, 30_000, 86, season),
                arena_ladder::promotion_rewards_with_track(2501, 30_000, 86, true),
            );
        }
        assert!(arena_ladder::promotion_rewards_in_season(2990, 3010, 86, SEASON_3).is_empty());
        // Below 2500 Season 5 pays the retail ladder, as every season does.
        assert_eq!(
            arena_ladder::promotion_rewards_in_season(180, 2400, 86, SEASON_5),
            arena_ladder::promotion_rewards(180, 2400, 86)
        );
    }

    /// No Sigil is paid per ordinary arena fight anywhere in Season 5: the
    /// December fight Sigil ends before the season opens.
    #[test]
    fn no_fight_sigil_in_season_5() {
        use crate::arena::arena_bonus_rewards::{MatchFinish, match_sigil};
        for t in [
            SEASON_5_OPENS,
            SEASON_5_OPENS + 86_400 * 15,
            SEASON_5_CLOSES - 1,
        ] {
            assert_eq!(match_sigil(MatchFinish::Won, t), 0);
            assert_eq!(match_sigil(MatchFinish::Lost, t), 0);
        }
    }

    /// The card's arena/level never moves past arena 6 level 1.
    #[test]
    fn the_ladder_tier_stays_arena_6_level_1() {
        let t = arena_ladder::tier_for_trophies(9_000);
        assert_eq!((t.arena, t.level), (6, 1));
    }
}
