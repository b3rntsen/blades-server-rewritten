//! One-off arena events — HauDrauf's "Arena Happy Hour" (tracker #526).
//!
//! An event is a fixed window, compiled in like the December 2026 calendar, in
//! which the arena runs on different rules. Outside every window nothing here
//! changes anything: no fight is counted, no Sigil is paid and the matchmaker
//! hands out AI opponents exactly as before.
//!
//! # The rules inside a window (HauDrauf, #526, messages 3898 and 3960)
//!
//! * **No AI opponents.** Nobody is handed a bot while the window is open; a
//!   search waits for a human ([`ai_off_at`], read by the matchmaker).
//! * **Only human fights count.** A fight counts when it was PAIRED inside the
//!   window (the promise in message 3408: "the server counts every fight that
//!   begins in the window"), was finished (won or lost — the arena Gems' rule,
//!   [`super::arena_bonus_rewards::MatchFinish`]: the side that conceded or left
//!   does not count) and was against a human.
//! * **Counted per arena account** (`users.id`), like the every-25th-fight
//!   weapon: a player's alts share one count, so switching alts gains nothing.
//! * **Minimum 5 fights.** Nothing is paid before an account's 5th counted fight.
//! * **1 Sigil per fight.** The four Sigils of fights 1–4 are paid with the 5th
//!   (5 at once), then 1 for every further fight ([`ArenaEvent::sigils_for_fight`]).
//! * **A weapon after every 5th fight**, won or lost: a Divine Nordic Steel
//!   weapon (May's monthly material), blank at Arcane II — "zwei garantierte
//!   Verzauberungen", exactly as the monthly arena weapon is gifted
//!   ([`super::arena_fight_gift`]). Each account walks its own shuffled order of
//!   the nine weapon types, so its first nine weapons are nine different ones and
//!   the tenth is the first repeat ([`ArenaEvent::weapon_for`]). A player who
//!   unticked weapon classes on the website gets only the ticked classes' types,
//!   walked the same way (tracker #907, [`ArenaEvent::weapon_for_classes`]); an
//!   unclaimed weapon follows a later change of the choice
//!   ([`super::arena_fight_gift::resolve_event_weapons`]).
//! * **A participation gift** at the 5th fight: 2 × decoration no. 93 of his
//!   list (Beacon / Leuchtfeuer) and 2 × the Divine Dark Seducer armour set
//!   (the December set), Arcane II.
//! * **"All levels get the highest level":** every item is tier 10, required
//!   level 45 (the Divine sets), whatever the player's level.
//! * **Inventory 95 %:** gear in these gifts fills the backpack only up to 95 %
//!   of its capacity; the rest is filed and paid from the end of the window on,
//!   as soon as there is room ([`blades_lib::features::gift_capacity`]).
//!   Decorations are stackables and always arrive.
//!
//! # Delivery
//!
//! Weapons and the participation gift are claimable gifts, one banner each,
//! claimed by the alt that fought the fight that earned them — stored as rows of
//! `arena_fight_gifts` with a NEGATIVE milestone ([`ArenaEvent::milestone`]), so
//! the banner, the gift view and the claim reuse the weapon gift's paths and can
//! never collide with its positive every-25th milestones. The Sigils ride the
//! fight's result card like the December Sigil does.

use anyhow::Result;
use blades_lib::features::gift_capacity::{GearCapRule, GearLimit};
use blades_lib::static_data::GiftItem;
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

use super::arena_fight_gift::{
    GiftWeapon, MONTHLY_WEAPON_SETS, SET_SLOT_CLASSES, WEAPON_GIFT_ARCANE_TIER,
};
use super::weapon_gift_classes::WeaponGiftClasses;

/// One compiled-in arena event.
#[derive(Debug, PartialEq, Eq)]
pub struct ArenaEvent {
    /// Stable key, stored with every counted fight.
    pub id: &'static str,
    /// The event's number in the gift milestone space (see [`Self::milestone`]).
    pub ordinal: i64,
    /// First second of the window (unix, UTC).
    pub opens_at_secs: i64,
    /// First second after the window (unix, UTC).
    pub closes_at_secs: i64,
    /// Counted fights per weapon.
    pub fights_per_weapon: i64,
    /// Counted fights before anything is paid.
    pub min_fights: i64,
    /// Index into [`MONTHLY_WEAPON_SETS`].
    pub weapon_set: usize,
    /// Copies of each piece of [`PARTICIPATION_ARMOR_SET`] in the participation gift.
    pub armor_sets: u64,
    /// Decoration lines of the participation gift: (template, quantity).
    pub decorations: &'static [(Uuid, u64)],
    /// How far gifted gear may fill the backpack.
    pub gear_limit: GearLimit,
    /// The counted fight from which the Sigil is paid (the backlog of the fights
    /// before it is paid with it): 5 for HauDrauf's Happy Hour, 1 for the Free
    /// for All ("every fight pays 1 Sigil").
    pub sigils_from_fight: i64,
    /// Sigils each counted fight pays (on top of any other per-fight Sigil):
    /// 1, but 2 for the Free for All in December 2026, so its fights pay 3 in
    /// all with December's own (Arwald, #731 2026-12-15 20:55).
    pub sigils_per_fight: u64,
    /// Most weapons one account can earn in the event (`None`: no limit).
    pub max_weapons: Option<i64>,
    /// Gems in the participation gift.
    pub participation_gems: u64,
    /// Whether the event's gifts wait for the end of the window, so everything
    /// earned in it arrives together as one pack (the Free for All), instead of
    /// one banner per milestone mid-fight.
    pub gifts_after_close: bool,
    /// Whether the event has a leaderboard with prizes for the top three
    /// ([`super::arena_event_prizes`]).
    pub prizes: bool,
}

/// [`MONTHLY_WEAPON_SETS`] index of Divine Nordic Steel (May's monthly material).
pub const NORDIC_STEEL_SET: usize = 7;

/// Decoration no. 93 of HauDrauf's numbered list (#499, message 3172):
/// "Leuchtfeuer (das blaue) / Beacon", `Items.Name.Small_Beacon`.
pub const BEACON_DECORATION: Uuid = Uuid::from_u128(0x3bed_ef8a_2a4b_4953_81fa_0d38_a8b9_7634);

/// The Divine (tier 10, level 45) Dark Seducer set — the December 2026 armour
/// set (#499): armour, boots, gauntlets, helmet. The Divine set has no shield.
pub const PARTICIPATION_ARMOR_SET: [(Uuid, &str); 4] = [
    (
        Uuid::from_u128(0x1063_c3f9_1bbf_4962_b80d_fb98_3207_5c1c),
        "Divine Dark Seducer Armor",
    ),
    (
        Uuid::from_u128(0x2c9a_c3da_4a90_4fcb_bb59_4202_fdec_ffe0),
        "Divine Dark Seducer Boots",
    ),
    (
        Uuid::from_u128(0x15f9_963e_059c_464c_86ad_3a7e_aa7c_ea9d),
        "Divine Dark Seducer Gauntlets",
    ),
    (
        Uuid::from_u128(0x0c28_69fb_3a95_45c6_8dcc_706d_43f0_fab0),
        "Divine Dark Seducer Helmet 03",
    ),
];

/// HauDrauf's first Arena Happy Hour (#526, message 3960): Saturday
/// 28 November 2026, 20:00–21:00 German time = 19:00–20:00 UTC. One hour: the
/// event was planned as a "Happy Hour" ("in dieser einen Stunde", the report itself).
pub const HAPPY_HOUR_2026_11_28: ArenaEvent = ArenaEvent {
    id: "happy-hour-2026-11-28",
    ordinal: 20_261_128,
    opens_at_secs: 1_795_892_400,
    closes_at_secs: 1_795_896_000,
    fights_per_weapon: 5,
    min_fights: 5,
    weapon_set: NORDIC_STEEL_SET,
    armor_sets: 2,
    decorations: &[(BEACON_DECORATION, 2)],
    gear_limit: GearLimit::FillPercent(95),
    sigils_from_fight: 5,
    sigils_per_fight: 1,
    max_weapons: None,
    participation_gems: 0,
    gifts_after_close: false,
    prizes: false,
};

/// Arwald's Saturday Free for All (tracker #731; approved by HauDrauf, prizes by
/// the owner, d206/d221): every Saturday 15:00–17:00 UTC — the original Free for
/// All window (Arwald, #731 2026-12-16 11:02; was 20:00–22:00) — from
/// 26 December 2026, a week later than planned so the Hero's rewards are ready
/// (Arwald, #731 2026-12-16 11:55).
///
/// The only line to change to move the start: it must be a Saturday 15:00 UTC.
/// Tests, ids and the 104 windows all follow it; December's 2-Sigil rate keys
/// on the date ([`free_for_all_sigils_per_fight`]), not on this constant.
pub const FREE_FOR_ALL_FIRST_OPEN_SECS: i64 = 1_798_297_200;
/// The Free for All's window: two hours.
pub const FREE_FOR_ALL_WINDOW_SECS: i64 = 2 * 3_600;
/// Weekly windows compiled in: two years of Saturdays.
pub const FREE_FOR_ALL_WEEKS: i64 = 104;
const WEEK_SECS: i64 = 7 * 86_400;

/// The Free for All opening at `opens_at_secs` (a Saturday 15:00 UTC).
///
/// HauDrauf's conditions carry over (#731, 2026-12-10): no AI opponents in the
/// window, gear keeps 3 backpack slots free. The per-opponent cap
/// ([`MAX_COUNTED_FIGHTS_PER_OPPONENT`]) is off since HauDrauf dropped it
/// (#857, 2026-12-17). Arwald's rules
/// (2026-12-15 19:38, 20:55): event Sigils on every counted fight (2 in
/// December 2026, then 1; [`free_for_all_sigils_per_fight`]); 1 weapon per 5 counted
/// fights, at most 3; 500 Gems for taking part. The weapons are HauDrauf's
/// "weapons from the last event" (#857): the Divine Nordic Steel set of the
/// 28 November Happy Hour, which is event-only from now on.
pub fn free_for_all(opens_at_secs: i64) -> ArenaEvent {
    let date = chrono::DateTime::from_timestamp(opens_at_secs, 0)
        .map(|t| t.date_naive())
        .unwrap_or_default();
    let ymd: i64 = date.format("%Y%m%d").to_string().parse().unwrap_or(0);
    ArenaEvent {
        id: Box::leak(format!("free-for-all-{}", date.format("%Y-%m-%d")).into_boxed_str()),
        ordinal: ymd,
        opens_at_secs,
        closes_at_secs: opens_at_secs + FREE_FOR_ALL_WINDOW_SECS,
        fights_per_weapon: 5,
        min_fights: 5,
        weapon_set: NORDIC_STEEL_SET,
        armor_sets: 0,
        decorations: &[],
        gear_limit: GearLimit::KeepFree(3),
        sigils_from_fight: 1,
        sigils_per_fight: free_for_all_sigils_per_fight(opens_at_secs),
        max_weapons: Some(3),
        participation_gems: 500,
        gifts_after_close: true,
        prizes: true,
    }
}

/// The Free for All's event Sigils per counted fight: 2 in December 2026 —
/// with December's own 1 Sigil per fight (#499) a fight pays 3 in all — and 1
/// from January 2027 (Arwald, #731 2026-12-15 20:55).
pub fn free_for_all_sigils_per_fight(opens_at_secs: i64) -> u64 {
    if opens_at_secs < DECEMBER_2026_END_SECS {
        2
    } else {
        1
    }
}

/// 2027-01-01 00:00 UTC: where December's own per-fight Sigil (#499) ends.
const DECEMBER_2026_END_SECS: i64 = super::arena_bonus_rewards::FIGHT_SIGIL_UNTIL_SECS;

static EVENTS: std::sync::LazyLock<Vec<ArenaEvent>> = std::sync::LazyLock::new(|| {
    let mut all = vec![HAPPY_HOUR_2026_11_28];
    all.extend(
        (0..FREE_FOR_ALL_WEEKS).map(|w| free_for_all(FREE_FOR_ALL_FIRST_OPEN_SECS + w * WEEK_SECS)),
    );
    all
});

/// Every event, in time order.
pub fn events() -> &'static [ArenaEvent] {
    &EVENTS
}

/// The event with this id.
pub fn event_by_id(id: &str) -> Option<&'static ArenaEvent> {
    events().iter().find(|e| e.id == id)
}

/// Anti-farming (#526 review): at most this many fights against the same
/// opponent ACCOUNT count toward one event per account, so two accounts of one
/// person cannot farm each other for the whole hour.
///
/// HauDrauf's rule, kept for the Free for All too (#731, Arwald 2026-12-15:
/// "keep it for now"), then dropped by HauDrauf (#857, 2026-12-17): every
/// fight against a real player counts, however often the same opponent comes
/// up. `None` = no cap; set `Some(n)` to bring one back.
pub const MAX_COUNTED_FIGHTS_PER_OPPONENT: Option<i64> = None;

/// Milestones of one event occupy `-(ordinal * MILESTONE_STRIDE + seq)`.
const MILESTONE_STRIDE: i64 = 1_000_000;

#[cfg(test)]
thread_local! {
    /// A test's pinned event clock, for the matchmaker actor tests: a
    /// current-thread tokio test runs its actor on this same thread.
    pub static TEST_CLOCK: std::cell::Cell<Option<i64>> = const { std::cell::Cell::new(None) };
}

/// The clock event windows are read against: the wall clock (a test may pin it).
pub fn now_secs() -> i64 {
    #[cfg(test)]
    if let Some(t) = TEST_CLOCK.with(|c| c.get()) {
        return t;
    }
    super::arena_fight_gift::unix_now()
}

/// The event whose window contains `unix_secs`.
pub fn event_at(unix_secs: i64) -> Option<&'static ArenaEvent> {
    events()
        .iter()
        .find(|e| (e.opens_at_secs..e.closes_at_secs).contains(&unix_secs))
}

/// Whether AI opponents are switched off at `unix_secs`: inside any event window.
pub fn ai_off_at(unix_secs: i64) -> bool {
    event_at(unix_secs).is_some()
}

/// Whether an event window is open or close enough (an hour either side) that
/// a queueing player's event count is worth reading for the result card.
pub fn event_near(unix_secs: i64) -> Option<&'static ArenaEvent> {
    events()
        .iter()
        .find(|e| (e.opens_at_secs - 3_600..e.closes_at_secs + 3_600).contains(&unix_secs))
}

/// The event a fight counts toward: paired inside its window, finished (won or
/// lost), against a human. `None` for every other fight.
pub fn counted_event(
    paired_at_secs: i64,
    finished: bool,
    versus_human: bool,
) -> Option<&'static ArenaEvent> {
    if !finished || !versus_human {
        return None;
    }
    event_at(paired_at_secs)
}

/// The event (and the sequence number within it) a gift milestone belongs to.
/// Every positive milestone is the every-25th-fight weapon's.
pub fn event_of_milestone(milestone: i64) -> Option<(&'static ArenaEvent, i64)> {
    if milestone >= 0 {
        return None;
    }
    let m = milestone.checked_neg()?;
    let (ordinal, seq) = (m / MILESTONE_STRIDE, m % MILESTONE_STRIDE);
    events()
        .iter()
        .find(|e| e.ordinal == ordinal)
        .map(|e| (e, seq))
}

/// A splitmix64 step: the deterministic stream the weapon order is drawn from.
fn splitmix(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

impl ArenaEvent {
    /// The Sigil paid for an account's `n`th counted fight (1-based): nothing
    /// before the minimum, the backlog of every fight so far on the fight that
    /// reaches it, then one a fight.
    pub fn sigils_for_fight(&self, n: i64) -> u64 {
        let from = self.sigils_from_fight.max(1);
        let each = self.sigils_per_fight;
        if n < from {
            0
        } else if n == from {
            from as u64 * each
        } else {
            each
        }
    }

    /// The weapon number (1-based) the account's `n`th counted fight earns.
    pub fn weapon_due(&self, n: i64) -> Option<i64> {
        (n >= self.min_fights && n > 0 && n % self.fights_per_weapon == 0)
            .then(|| n / self.fights_per_weapon)
            .filter(|k| self.max_weapons.is_none_or(|max| *k <= max))
    }

    /// Whether the `n`th counted fight earns the participation gift.
    pub fn participation_due(&self, n: i64) -> bool {
        n == self.min_fights
    }

    /// This account's order of the weapon set's nine weapon types: a shuffle
    /// seeded by the account and the event, so it is fixed for the account and
    /// differs between accounts.
    pub fn weapon_order(&self, user_id: Uuid) -> [usize; 9] {
        let mut order = [0, 1, 2, 3, 4, 5, 6, 7, 8];
        let mut state =
            crate::jewelry_roll::seed(&[user_id.as_bytes(), self.id.as_bytes()], 0x0526);
        for i in (1..order.len()).rev() {
            let j = (splitmix(&mut state) % (i as u64 + 1)) as usize;
            order.swap(i, j);
        }
        order
    }

    /// The account's weapon slots for the website's weapon-class choice
    /// (`classes`, #660/#907): its shuffled [`Self::weapon_order`] with the
    /// types of unticked classes left out. With all three ticked (no choice)
    /// that is the whole shuffled order, unchanged.
    pub fn weapon_slots(&self, user_id: Uuid, classes: WeaponGiftClasses) -> Vec<usize> {
        let classes = classes.or_all();
        self.weapon_order(user_id)
            .into_iter()
            .filter(|&slot| classes.allows(SET_SLOT_CLASSES[slot]))
            .collect()
    }

    /// The account's `k`th weapon (1-based) with no class choice: its shuffled
    /// order walked in turn, so weapons 1–9 are the nine types once each and
    /// the 10th is the first repeat.
    pub fn weapon_for(&self, user_id: Uuid, k: i64) -> GiftWeapon {
        self.weapon_for_classes(user_id, k, WeaponGiftClasses::ALL)
    }

    /// The account's `k`th weapon (1-based) for its weapon-class choice
    /// (tracker #907, promised 2026-12-21): its order within the ticked
    /// classes walked in turn, so every type of those classes comes once
    /// before the first repeat (Heavy alone: three types, then again).
    pub fn weapon_for_classes(
        &self,
        user_id: Uuid,
        k: i64,
        classes: WeaponGiftClasses,
    ) -> GiftWeapon {
        let slots = self.weapon_slots(user_id, classes);
        let slot = (k.max(1) - 1) as usize % slots.len();
        MONTHLY_WEAPON_SETS[self.weapon_set].1[slots[slot]]
    }

    /// The gift line for the account's `k`th weapon with no class choice:
    /// blank, Arcane II.
    pub fn weapon_gift(&self, user_id: Uuid, k: i64) -> GiftItem {
        self.weapon_gift_for_classes(user_id, k, WeaponGiftClasses::ALL)
    }

    /// The gift line for the account's `k`th weapon for its class choice:
    /// blank, Arcane II.
    pub fn weapon_gift_for_classes(
        &self,
        user_id: Uuid,
        k: i64,
        classes: WeaponGiftClasses,
    ) -> GiftItem {
        GiftItem {
            item_template_id: self.weapon_for_classes(user_id, k, classes).0,
            quantity: 1,
            arcane_tier: Some(WEAPON_GIFT_ARCANE_TIER),
            enchanting: Vec::new(),
            jewel_grade: None,
        }
    }

    /// Whether gift sequence number `seq` is one of the event's weapons (not
    /// the participation gift, 0, nor a prize, [`PRIZE_SIGIL_SEQ`] and up).
    ///
    /// [`PRIZE_SIGIL_SEQ`]: super::arena_event_prizes::PRIZE_SIGIL_SEQ
    pub fn is_weapon_seq(&self, seq: i64) -> bool {
        (1..super::arena_event_prizes::PRIZE_SIGIL_SEQ).contains(&seq)
    }

    /// The stored `item` of an UNCLAIMED weapon gift (`seq`) re-resolved for
    /// the account's current class choice (#907): `Some(new item)` when it
    /// should now pay another weapon type, `None` when it stays as stored —
    /// already right, not one of this event's weapons, or not one weapon line.
    pub fn resolved_weapon_item(
        &self,
        user_id: Uuid,
        seq: i64,
        item: &serde_json::Value,
        classes: WeaponGiftClasses,
    ) -> Option<serde_json::Value> {
        if !self.is_weapon_seq(seq) || item.is_array() {
            return None;
        }
        let stored: GiftItem = serde_json::from_value(item.clone()).ok()?;
        let set = &MONTHLY_WEAPON_SETS[self.weapon_set].1;
        if !set.iter().any(|w| w.0 == stored.item_template_id) {
            return None;
        }
        let line = self.weapon_gift_for_classes(user_id, seq, classes);
        (line.item_template_id != stored.item_template_id)
            .then(|| serde_json::to_value(line).ok())
            .flatten()
    }

    /// The participation gift's lines: the decorations, then the armour set
    /// (Arcane II, `armor_sets` copies of each piece).
    pub fn participation_gift(&self) -> Vec<GiftItem> {
        let decorations = self.decorations.iter().map(|(t, q)| GiftItem {
            item_template_id: *t,
            quantity: *q,
            arcane_tier: None,
            enchanting: Vec::new(),
            jewel_grade: None,
        });
        let armour = PARTICIPATION_ARMOR_SET
            .iter()
            .filter(|_| self.armor_sets > 0)
            .map(|(t, _)| GiftItem {
                item_template_id: *t,
                quantity: self.armor_sets,
                arcane_tier: Some(WEAPON_GIFT_ARCANE_TIER),
                enchanting: Vec::new(),
                jewel_grade: None,
            });
        let gems = (self.participation_gems > 0).then(|| GiftItem {
            item_template_id: blades_lib::economy::GEMS,
            quantity: self.participation_gems,
            arcane_tier: None,
            enchanting: Vec::new(),
            jewel_grade: None,
        });
        decorations.chain(armour).chain(gems).collect()
    }

    /// The gift milestone of sequence number `seq` (0 = the participation gift,
    /// `k` = the `k`th weapon): negative, so it never meets a weapon-gift one.
    pub fn milestone(&self, seq: i64) -> i64 {
        -(self.ordinal * MILESTONE_STRIDE + seq)
    }

    /// The backpack rule the event's gifts carry: gear fills at most
    /// `gear_fill_percent` of the backpack; the rest is paid from the end of
    /// the window.
    pub fn gear_rule(&self) -> GearCapRule {
        GearCapRule {
            limit: self.gear_limit,
            payable_from_secs: self.closes_at_secs,
        }
    }

    /// When a gift minted in this event becomes claimable: the end of the
    /// window for an event that delivers after close, else at once (`None`).
    pub fn gift_available_from(&self) -> Option<i64> {
        self.gifts_after_close.then_some(self.closes_at_secs)
    }

    /// The server-side description of the gift at `seq`.
    pub fn gift_description(&self, seq: i64) -> String {
        match seq {
            0 => format!("Arena event {}: participation gift", self.id),
            super::arena_event_prizes::PRIZE_SIGIL_SEQ => {
                format!("Arena event {}: prize Sigils", self.id)
            }
            super::arena_event_prizes::PRIZE_HERO_SEQ => {
                format!("Arena event {}: prize items", self.id)
            }
            _ => format!("Arena event {}: weapon {seq}", self.id),
        }
    }
}

/// What one counted fight did for its account in an event.
#[derive(Debug, Clone, PartialEq)]
pub struct EventTally {
    /// The account's counted fights in the event after this one.
    pub fights: i64,
    /// Sigil this fight pays.
    pub sigil: u64,
    /// Gifts minted by this fight: (gift id, milestone).
    pub gifts: Vec<(Uuid, i64)>,
}

/// The account's counted fights in `event` so far (0 before its first). Read at
/// queue time so the result card can show the Sigil.
pub async fn account_event_fights(
    conn: &mut AsyncPgConnection,
    event: &ArenaEvent,
    user_id: Uuid,
) -> Result<i64> {
    #[derive(diesel::QueryableByName)]
    struct Count {
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        fights: i64,
    }
    let rows: Vec<Count> = diesel::sql_query(
        "SELECT fights FROM arena_event_counts WHERE event_id = $1 AND user_id = $2",
    )
    .bind::<diesel::sql_types::Text, _>(event.id)
    .bind::<diesel::sql_types::Uuid, _>(user_id)
    .load(conn)
    .await?;
    Ok(rows.into_iter().next().map_or(0, |r| r.fights))
}

/// One fight to count toward an event, as the match-reward writer knows it.
#[derive(Debug, Clone, Default)]
pub struct CountedFight {
    pub user_id: Uuid,
    pub character_id: Uuid,
    /// The alt that fought it (claims the gifts it earns).
    pub alt: Option<Uuid>,
    pub opponent_character_id: Option<Uuid>,
    pub game_session_id: Option<Uuid>,
    pub now_secs: i64,
    /// Whether this side won (the leaderboard's win %).
    pub won: bool,
    /// The fighter's weapon class (1 Light, 2 Versatile, 3 Heavy), for the
    /// Free for All's default weapon of choice.
    pub weapon_class: Option<i16>,
    /// The character's name, for the leaderboard.
    pub name: String,
}

/// Count one fight toward `event` and mint what it earned.
///
/// Idempotent per fight: the fight is logged under its `gameSessionId`, and a
/// fight already logged counts nothing and pays nothing (`None`). A match with
/// no session id (a dev match) is logged under a fresh id. A fight whose
/// opponent account is unknown, or against an opponent account already met
/// [`MAX_COUNTED_FIGHTS_PER_OPPONENT`] times in this event (when that cap is
/// set), counts nothing either. Run it inside the match-reward transaction, as a savepoint.
pub async fn record_event_fight(
    conn: &mut AsyncPgConnection,
    event: &ArenaEvent,
    fight: &CountedFight,
) -> Result<Option<EventTally>> {
    #[derive(diesel::QueryableByName)]
    struct Count {
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        fights: i64,
    }
    #[derive(diesel::QueryableByName)]
    struct Owner {
        #[diesel(sql_type = diesel::sql_types::Uuid)]
        user_id: Uuid,
    }
    let CountedFight {
        user_id,
        character_id,
        alt,
        opponent_character_id,
        game_session_id,
        now_secs,
        ..
    } = fight.clone();
    let Some(opponent_character_id) = opponent_character_id else {
        return Ok(None);
    };
    let owner: Vec<Owner> = diesel::sql_query("SELECT user_id FROM characters WHERE id = $1")
        .bind::<diesel::sql_types::Uuid, _>(opponent_character_id)
        .load(conn)
        .await?;
    let Some(opponent_user_id) = owner.into_iter().next().map(|o| o.user_id) else {
        return Ok(None);
    };
    if opponent_user_id == user_id {
        return Ok(None);
    }
    if let Some(cap) = MAX_COUNTED_FIGHTS_PER_OPPONENT {
        let Count { fights: met } = diesel::sql_query(
            "SELECT count(*) AS fights FROM arena_event_fights \
             WHERE event_id = $1 AND user_id = $2 AND opponent_user_id = $3",
        )
        .bind::<diesel::sql_types::Text, _>(event.id)
        .bind::<diesel::sql_types::Uuid, _>(user_id)
        .bind::<diesel::sql_types::Uuid, _>(opponent_user_id)
        .get_result(conn)
        .await?;
        if met >= cap {
            return Ok(None);
        }
    }
    let session = game_session_id.unwrap_or_else(Uuid::new_v4);
    let logged = diesel::sql_query(
        "INSERT INTO arena_event_fights \
         (event_id, user_id, game_session_id, character_id, opponent_user_id, recorded_at, \
          won, weapon_class, character_name, source_alt_uuid) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) ON CONFLICT DO NOTHING",
    )
    .bind::<diesel::sql_types::Text, _>(event.id)
    .bind::<diesel::sql_types::Uuid, _>(user_id)
    .bind::<diesel::sql_types::Uuid, _>(session)
    .bind::<diesel::sql_types::Uuid, _>(character_id)
    .bind::<diesel::sql_types::Uuid, _>(opponent_user_id)
    .bind::<diesel::sql_types::BigInt, _>(now_secs)
    .bind::<diesel::sql_types::Bool, _>(fight.won)
    .bind::<diesel::sql_types::Nullable<diesel::sql_types::SmallInt>, _>(fight.weapon_class)
    .bind::<diesel::sql_types::Text, _>(&fight.name)
    .bind::<diesel::sql_types::Nullable<diesel::sql_types::Uuid>, _>(alt)
    .execute(conn)
    .await?;
    if logged != 1 {
        return Ok(None);
    }
    let Count { fights } = diesel::sql_query(
        "INSERT INTO arena_event_counts (event_id, user_id, fights, updated_at) \
         VALUES ($1, $2, 1, $3) \
         ON CONFLICT (event_id, user_id) DO UPDATE SET \
             fights = arena_event_counts.fights + 1, updated_at = EXCLUDED.updated_at \
         RETURNING fights",
    )
    .bind::<diesel::sql_types::Text, _>(event.id)
    .bind::<diesel::sql_types::Uuid, _>(user_id)
    .bind::<diesel::sql_types::BigInt, _>(now_secs)
    .get_result(conn)
    .await?;

    let mut due: Vec<(i64, serde_json::Value)> = Vec::new();
    if event.participation_due(fights) {
        due.push((0, serde_json::to_value(event.participation_gift())?));
    }
    if let Some(k) = event.weapon_due(fights) {
        // #907: the weapon type follows the account's class choice on the
        // website, as the every-25th-fight weapon does (#660).
        let classes = super::weapon_gift_classes::classes_in_savepoint(conn, user_id).await;
        due.push((
            k,
            serde_json::to_value(event.weapon_gift_for_classes(user_id, k, classes))?,
        ));
    }
    let mut gifts = Vec::new();
    for (seq, item) in due {
        let id = Uuid::new_v4();
        let milestone = event.milestone(seq);
        let inserted = diesel::sql_query(
            "INSERT INTO arena_fight_gifts \
             (id, user_id, character_id, source_alt_uuid, milestone, item, created_at, granted_at, \
              available_from) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, NULL, $8) \
             ON CONFLICT (user_id, milestone) DO NOTHING",
        )
        .bind::<diesel::sql_types::Uuid, _>(id)
        .bind::<diesel::sql_types::Uuid, _>(user_id)
        .bind::<diesel::sql_types::Uuid, _>(character_id)
        .bind::<diesel::sql_types::Nullable<diesel::sql_types::Uuid>, _>(alt)
        .bind::<diesel::sql_types::BigInt, _>(milestone)
        .bind::<diesel::sql_types::Jsonb, _>(item)
        .bind::<diesel::sql_types::BigInt, _>(now_secs)
        .bind::<diesel::sql_types::Nullable<diesel::sql_types::BigInt>, _>(
            event.gift_available_from(),
        )
        .execute(conn)
        .await?;
        if inserted == 1 {
            gifts.push((id, milestone));
        }
    }
    Ok(Some(EventTally {
        fights,
        sigil: event.sigils_for_fight(fights),
        gifts,
    }))
}

/// The gift lines stored in an `arena_fight_gifts.item`: one line (the weapon
/// gifts) or a list (the participation gift).
pub fn gift_lines(item: &serde_json::Value) -> Option<Vec<GiftItem>> {
    if item.is_array() {
        serde_json::from_value(item.clone()).ok()
    } else {
        serde_json::from_value::<GiftItem>(item.clone())
            .ok()
            .map(|line| vec![line])
    }
}

/// Whether `template` is one of the weapons any event can gift.
pub fn is_event_weapon(template: Uuid) -> bool {
    events().iter().any(|e| {
        MONTHLY_WEAPON_SETS[e.weapon_set]
            .1
            .iter()
            .any(|w| w.0 == template)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arena::arena_bonus_rewards::MatchFinish;
    use std::collections::BTreeSet;

    fn utc(y: i32, m: u32, d: u32, h: u32, min: u32) -> i64 {
        chrono::NaiveDate::from_ymd_opt(y, m, d)
            .unwrap()
            .and_hms_opt(h, min, 0)
            .unwrap()
            .and_utc()
            .timestamp()
    }

    const E: &ArenaEvent = &HAPPY_HOUR_2026_11_28;

    /// The pre-#731 call shape, for the Happy Hour tests.
    #[allow(clippy::too_many_arguments)]
    async fn rec(
        conn: &mut AsyncPgConnection,
        event: &ArenaEvent,
        user_id: Uuid,
        character_id: Uuid,
        alt: Option<Uuid>,
        opponent_character_id: Option<Uuid>,
        game_session_id: Option<Uuid>,
        now_secs: i64,
    ) -> Result<Option<EventTally>> {
        let fight = CountedFight {
            user_id,
            character_id,
            alt,
            opponent_character_id,
            game_session_id,
            now_secs,
            ..CountedFight::default()
        };
        record_event_fight(conn, event, &fight).await
    }

    /// Saturday 28.11.2026, 20:00 German time (CET, UTC+1) = 19:00 UTC, one hour.
    #[test]
    fn the_happy_hour_is_saturday_28_november_19_to_20_utc() {
        assert_eq!(E.opens_at_secs, utc(2026, 11, 28, 19, 0));
        assert_eq!(E.closes_at_secs, utc(2026, 11, 28, 20, 0));
        use chrono::Datelike;
        let open = chrono::DateTime::from_timestamp(E.opens_at_secs, 0).unwrap();
        assert_eq!(open.weekday(), chrono::Weekday::Sat);
        assert_eq!(MONTHLY_WEAPON_SETS[E.weapon_set].0, "Nordic Steel");
    }

    /// AI is off exactly inside the window, to the second, and nowhere else.
    #[test]
    fn ai_is_off_only_inside_the_window() {
        assert!(!ai_off_at(E.opens_at_secs - 1));
        assert!(ai_off_at(E.opens_at_secs));
        assert!(ai_off_at(E.closes_at_secs - 1));
        assert!(!ai_off_at(E.closes_at_secs));
        assert!(!ai_off_at(utc(2026, 11, 25, 12, 0)), "today");
        assert!(!ai_off_at(utc(2026, 12, 5, 19, 30)), "next Saturday");
    }

    /// Only finished fights against a human, paired inside the window, count.
    #[test]
    fn only_finished_human_fights_paired_in_the_window_count() {
        let mid = E.opens_at_secs + 1_800;
        let finished = |f: MatchFinish| f.is_finished();
        assert_eq!(
            counted_event(mid, finished(MatchFinish::Won), true),
            Some(E)
        );
        assert_eq!(
            counted_event(mid, finished(MatchFinish::Lost), true),
            Some(E)
        );
        assert_eq!(
            counted_event(mid, finished(MatchFinish::Abandoned), true),
            None
        );
        assert_eq!(counted_event(mid, true, false), None, "versus the AI");
        assert_eq!(counted_event(E.opens_at_secs - 1, true, true), None);
        assert_eq!(counted_event(E.closes_at_secs - 1, true, true), Some(E));
        assert_eq!(counted_event(E.closes_at_secs, true, true), None);
    }

    /// Minimum 5: fights 1–4 pay nothing, the 5th pays all five Sigils, then one
    /// a fight — 1 Sigil per fight for anyone who reaches five.
    #[test]
    fn sigils_wait_for_the_fifth_fight_then_one_a_fight() {
        let paid: Vec<u64> = (1..=12).map(|n| E.sigils_for_fight(n)).collect();
        assert_eq!(paid, [0, 0, 0, 0, 5, 1, 1, 1, 1, 1, 1, 1]);
        for n in 5..=60 {
            let total: u64 = (1..=n).map(|i| E.sigils_for_fight(i)).sum();
            assert_eq!(total, n as u64, "after {n} fights, {n} Sigil");
        }
        for n in 1..=4 {
            let total: u64 = (1..=n).map(|i| E.sigils_for_fight(i)).sum();
            assert_eq!(total, 0, "below the minimum nothing");
        }
    }

    /// A weapon after every 5th fight and only then; the participation gift once,
    /// at the 5th.
    #[test]
    fn a_weapon_every_fifth_fight_and_the_gift_at_the_fifth() {
        let weapons: Vec<(i64, i64)> = (1..=50)
            .filter_map(|n| E.weapon_due(n).map(|k| (n, k)))
            .collect();
        assert_eq!(
            weapons,
            (1..=10).map(|k| (5 * k, k)).collect::<Vec<_>>(),
            "fights 5, 10, … 50 earn weapons 1 … 10"
        );
        let gifts: Vec<i64> = (1..=50).filter(|n| E.participation_due(*n)).collect();
        assert_eq!(gifts, [5]);
    }

    /// The first nine weapons of an account are nine different types; the 10th
    /// repeats the 1st; and the order is fixed per account but not the same for
    /// everyone.
    #[test]
    fn no_repeat_until_the_tenth_weapon() {
        let mut orders = BTreeSet::new();
        for n in 0..200u128 {
            let user = Uuid::from_u128(0x5eed_0000 + n);
            let first_nine: BTreeSet<Uuid> = (1..=9).map(|k| E.weapon_for(user, k).0).collect();
            assert_eq!(first_nine.len(), 9, "user {n}: nine different weapons");
            for k in 1..=9 {
                assert_eq!(
                    E.weapon_for(user, k + 9),
                    E.weapon_for(user, k),
                    "user {n} k {k}"
                );
            }
            assert_eq!(E.weapon_order(user), E.weapon_order(user), "deterministic");
            orders.insert(E.weapon_order(user));
        }
        assert!(
            orders.len() > 150,
            "orders differ between accounts: {}",
            orders.len()
        );
        // Every first weapon is common: no type is starved.
        let firsts: BTreeSet<Uuid> = (0..200u128)
            .map(|n| E.weapon_for(Uuid::from_u128(0x5eed_0000 + n), 1).0)
            .collect();
        assert_eq!(firsts.len(), 9);
    }

    /// The weapon line: a Divine Nordic Steel weapon, blank, Arcane II — the
    /// monthly gift's "two guaranteed enchantments".
    #[test]
    fn the_weapon_is_divine_nordic_steel_blank_arcane_two() {
        let user = Uuid::from_u128(42);
        for k in 1..=9 {
            let line = E.weapon_gift(user, k);
            let (template, _, name) = E.weapon_for(user, k);
            assert_eq!(line.item_template_id, template);
            assert!(name.starts_with("Divine Nordic Steel "), "{name}");
            assert_eq!(line.quantity, 1);
            assert_eq!(line.arcane_tier, Some(2));
            assert!(line.enchanting.is_empty());
            assert!(is_event_weapon(template));
        }
    }

    /// The participation gift: 2 × Beacon (no. 93) and 2 × the four Divine Dark
    /// Seducer pieces, each at Arcane II.
    #[test]
    fn the_participation_gift_is_two_beacons_and_two_divine_dark_seducer_sets() {
        let lines = E.participation_gift();
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[0].item_template_id, BEACON_DECORATION);
        assert_eq!(lines[0].quantity, 2);
        assert_eq!(lines[0].arcane_tier, None);
        for (line, (template, _)) in lines[1..].iter().zip(PARTICIPATION_ARMOR_SET) {
            assert_eq!(line.item_template_id, template);
            assert_eq!(line.quantity, 2);
            assert_eq!(line.arcane_tier, Some(2));
        }
        assert_eq!(
            E.gear_rule(),
            GearCapRule {
                limit: GearLimit::FillPercent(95),
                payable_from_secs: E.closes_at_secs
            }
        );
    }

    /// Event milestones are negative, decode back to their event and sequence,
    /// and every positive milestone stays the monthly weapon's.
    #[test]
    fn event_milestones_never_meet_the_monthly_weapon() {
        for seq in [0, 1, 9, 10, 999] {
            let m = E.milestone(seq);
            assert!(m < 0);
            assert_eq!(event_of_milestone(m), Some((E, seq)));
        }
        for m in [0, 25, 50, 1_000_000] {
            assert_eq!(event_of_milestone(m), None);
        }
        assert_eq!(event_of_milestone(-25), None, "no such event ordinal");
    }

    /// The stored item reads back as one line (weapons) or a list (the gift).
    #[test]
    fn stored_items_read_back_as_lines() {
        let one = serde_json::to_value(E.weapon_gift(Uuid::nil(), 1)).unwrap();
        assert_eq!(gift_lines(&one).unwrap().len(), 1);
        let many = serde_json::to_value(E.participation_gift()).unwrap();
        assert_eq!(gift_lines(&many).unwrap().len(), 5);
    }

    /// Against Postgres: a full hour for one account — 12 human fights — pays
    /// 12 Sigil from the 5th on, the participation gift once at the 5th, weapons
    /// at the 5th and 10th, nothing for a replayed fight, and nothing at all for
    /// an account that stops at 4; every fight against the same opponent account
    /// counts (no per-opponent cap since #857).
    #[tokio::test]
    async fn an_hour_of_fights_against_postgres() {
        use diesel_async::AsyncConnection;
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
            eprintln!("SKIP: TEST_DATABASE_URL unset");
            return;
        };
        let mut conn = AsyncPgConnection::establish(&url).await.unwrap();
        conn.begin_test_transaction().await.unwrap();
        for sql in [
            "CREATE TEMP TABLE users (id UUID PRIMARY KEY)",
            "CREATE TEMP TABLE characters (id UUID PRIMARY KEY, user_id UUID, source_alt_uuid UUID)",
            "CREATE TEMP TABLE arena_fight_gifts (id UUID PRIMARY KEY, user_id UUID NOT NULL, \
             character_id UUID NOT NULL, source_alt_uuid UUID, milestone BIGINT NOT NULL, \
             item JSONB NOT NULL, created_at BIGINT NOT NULL, granted_at BIGINT, \
             available_from BIGINT, UNIQUE (user_id, milestone))",
            "CREATE TEMP TABLE arena_event_fights (event_id TEXT NOT NULL, user_id UUID NOT NULL, \
             game_session_id UUID NOT NULL, character_id UUID NOT NULL, \
             opponent_user_id UUID NOT NULL, recorded_at BIGINT NOT NULL, \
             won BOOLEAN, weapon_class SMALLINT, character_name TEXT, source_alt_uuid UUID, \
             PRIMARY KEY (event_id, user_id, game_session_id))",
            "CREATE TEMP TABLE arena_event_counts (event_id TEXT NOT NULL, user_id UUID NOT NULL, \
             fights BIGINT NOT NULL DEFAULT 0, updated_at BIGINT NOT NULL, \
             PRIMARY KEY (event_id, user_id))",
        ] {
            diesel::sql_query(sql).execute(&mut conn).await.unwrap();
        }
        // Opponent characters 100..=139 belong to accounts 200..=239 (one each).
        for n in 0..40u128 {
            diesel::sql_query("INSERT INTO characters (id, user_id) VALUES ($1, $2)")
                .bind::<diesel::sql_types::Uuid, _>(Uuid::from_u128(100 + n))
                .bind::<diesel::sql_types::Uuid, _>(Uuid::from_u128(200 + n))
                .execute(&mut conn)
                .await
                .unwrap();
        }
        let foe = |n: u128| Some(Uuid::from_u128(100 + n));
        let (user, character) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let now = E.opens_at_secs + 60;
        let mut sigil = 0;
        let mut gifts = Vec::new();
        for n in 1..=12u128 {
            let session = Some(Uuid::from_u128(1000 + n));
            let t = rec(&mut conn, E, user, character, None, foe(n), session, now)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(t.fights, n as i64);
            sigil += t.sigil;
            gifts.extend(t.gifts.iter().map(|(_, m)| *m));
            // The same fight again counts nothing and pays nothing.
            assert_eq!(
                rec(&mut conn, E, user, character, None, foe(n), session, now)
                    .await
                    .unwrap(),
                None
            );
        }
        assert_eq!(sigil, 12);
        assert_eq!(gifts, [E.milestone(0), E.milestone(1), E.milestone(2)]);
        assert_eq!(account_event_fights(&mut conn, E, user).await.unwrap(), 12);

        let stopper = Uuid::from_u128(3);
        for n in 1..=4u128 {
            let t = rec(
                &mut conn,
                E,
                stopper,
                Uuid::from_u128(4),
                None,
                foe(20 + n),
                Some(Uuid::from_u128(2000 + n)),
                now,
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(t.sigil, 0);
            assert!(t.gifts.is_empty(), "nothing below five fights");
        }
        // NO PER-OPPONENT CAP (HauDrauf #857): every fight against ONE opponent
        // account counts, the 4th and later included (a second character of the
        // same account is the same account).
        let farmer = Uuid::from_u128(5);
        diesel::sql_query("INSERT INTO characters (id, user_id) VALUES ($1, $2)")
            .bind::<diesel::sql_types::Uuid, _>(Uuid::from_u128(150))
            .bind::<diesel::sql_types::Uuid, _>(Uuid::from_u128(230))
            .execute(&mut conn)
            .await
            .unwrap();
        let mut counted = 0;
        for n in 1..=8u128 {
            let opponent = if n % 2 == 0 {
                foe(30)
            } else {
                Some(Uuid::from_u128(150))
            };
            let t = rec(
                &mut conn,
                E,
                farmer,
                Uuid::from_u128(6),
                None,
                opponent,
                Some(Uuid::from_u128(3000 + n)),
                now,
            )
            .await
            .unwrap();
            counted += u32::from(t.is_some());
        }
        assert_eq!(MAX_COUNTED_FIGHTS_PER_OPPONENT, None);
        assert_eq!(counted, 8, "the 4th to 8th fight vs one account count too");
        assert_eq!(account_event_fights(&mut conn, E, farmer).await.unwrap(), 8);
        // A new opponent still counts; an unknown or own-account opponent never.
        assert!(
            rec(
                &mut conn,
                E,
                farmer,
                Uuid::from_u128(6),
                None,
                foe(31),
                None,
                now
            )
            .await
            .unwrap()
            .is_some()
        );
        assert!(
            rec(
                &mut conn,
                E,
                farmer,
                Uuid::from_u128(6),
                None,
                None,
                None,
                now
            )
            .await
            .unwrap()
            .is_none()
        );
        assert!(
            rec(
                &mut conn,
                E,
                Uuid::from_u128(230),
                Uuid::from_u128(7),
                None,
                Some(Uuid::from_u128(150)),
                None,
                now
            )
            .await
            .unwrap()
            .is_none(),
            "own account"
        );

        // The stored participation gift is the 5-line list.
        #[derive(diesel::QueryableByName)]
        struct Item {
            #[diesel(sql_type = diesel::sql_types::Jsonb)]
            item: serde_json::Value,
        }
        let row: Item = diesel::sql_query(
            "SELECT item FROM arena_fight_gifts WHERE user_id = $1 AND milestone = $2",
        )
        .bind::<diesel::sql_types::Uuid, _>(user)
        .bind::<diesel::sql_types::BigInt, _>(E.milestone(0))
        .get_result(&mut conn)
        .await
        .unwrap();
        assert_eq!(gift_lines(&row.item).unwrap().len(), 5);
    }

    /// The first Free for All, whatever [`FREE_FOR_ALL_FIRST_OPEN_SECS`] says.
    fn ffa() -> &'static ArenaEvent {
        let e = events().iter().find(|e| e.prizes).unwrap();
        assert_eq!(e.opens_at_secs, FREE_FOR_ALL_FIRST_OPEN_SECS);
        e
    }

    /// Midnight UTC of the day `secs` falls in.
    fn day_of(secs: i64) -> i64 {
        secs - secs.rem_euclid(86_400)
    }

    /// #731: every Saturday 15:00–17:00 UTC from the first window, weekly; the
    /// Happy Hour of 28 November is still known; ids and ordinals unique.
    #[test]
    fn the_free_for_all_is_every_saturday_15_to_17_utc() {
        use chrono::{Datelike, Timelike};
        let e = ffa();
        let day = day_of(e.opens_at_secs);
        assert_eq!(e.opens_at_secs, day + 15 * 3_600);
        assert_eq!(e.closes_at_secs, day + 17 * 3_600);
        // Nothing before the first window (the 2026-12-19 date was dropped).
        assert_eq!(event_by_id("free-for-all-2026-12-19"), None);
        let all: Vec<_> = events().iter().filter(|e| e.prizes).collect();
        assert_eq!(all.len() as i64, FREE_FOR_ALL_WEEKS);
        for (i, e) in all.iter().enumerate() {
            let open = chrono::DateTime::from_timestamp(e.opens_at_secs, 0).unwrap();
            assert_eq!(open.weekday(), chrono::Weekday::Sat, "{}", e.id);
            assert_eq!((open.hour(), open.minute()), (15, 0), "{}", e.id);
            assert_eq!(e.closes_at_secs - e.opens_at_secs, 7_200);
            assert_eq!(e.id, format!("free-for-all-{}", open.format("%Y-%m-%d")));
            if i > 0 {
                assert_eq!(e.opens_at_secs - all[i - 1].opens_at_secs, 7 * 86_400);
            }
        }
        let second = all[1];
        assert_eq!(second.opens_at_secs, day + 7 * 86_400 + 15 * 3_600);
        assert_eq!(event_by_id(second.id), Some(second));
        assert_eq!(event_by_id(E.id), Some(&events()[0]));
        let ids: BTreeSet<_> = events().iter().map(|e| e.id).collect();
        let ordinals: BTreeSet<_> = events().iter().map(|e| e.ordinal).collect();
        assert_eq!(ids.len(), events().len());
        assert_eq!(ordinals.len(), events().len());
    }

    /// Window edges: a fight paired at 15:00:00 counts, at 17:00:00 not; one
    /// against the AI never; AI is switched off exactly inside the window.
    #[test]
    fn free_for_all_window_edges_and_no_ai() {
        let e = ffa();
        assert_eq!(counted_event(e.opens_at_secs - 1, true, true), None);
        assert_eq!(counted_event(e.opens_at_secs, true, true), Some(e));
        assert_eq!(counted_event(e.closes_at_secs - 1, true, true), Some(e));
        assert_eq!(counted_event(e.closes_at_secs, true, true), None);
        assert_eq!(
            counted_event(e.opens_at_secs + 60, true, false),
            None,
            "AI never counts"
        );
        assert_eq!(
            counted_event(e.opens_at_secs + 60, false, true),
            None,
            "unfinished"
        );
        assert!(!ai_off_at(e.opens_at_secs - 1));
        assert!(ai_off_at(e.opens_at_secs));
        assert!(ai_off_at(e.closes_at_secs - 1));
        assert!(!ai_off_at(e.closes_at_secs));
        // The same edges on the wall clock (Arwald, 2026-12-16: 15:00–17:00 UTC).
        let day = day_of(e.opens_at_secs);
        let (h15, h17) = (day + 15 * 3_600, day + 17 * 3_600);
        assert_eq!(counted_event(h15, true, true), Some(e));
        assert_eq!(counted_event(h15 - 1, true, true), None);
        assert_eq!(counted_event(h17 - 1, true, true), Some(e));
        assert_eq!(counted_event(h17, true, true), None);
        // The old 20:00–22:00 window is an ordinary Saturday evening now.
        assert_eq!(counted_event(h15 + 5 * 3_600 + 1_800, true, true), None);
        assert!(!ai_off_at(h15 + 5 * 3_600 + 1_800), "old window");
        assert!(ai_off_at(utc(2027, 3, 6, 16, 59)), "a later Saturday");
        assert!(ai_off_at(utc(2027, 3, 6, 15, 0)));
        assert!(!ai_off_at(utc(2027, 3, 6, 14, 59)));
        assert!(!ai_off_at(utc(2027, 3, 6, 17, 0)));
        assert!(!ai_off_at(utc(2027, 3, 7, 15, 30)), "a Sunday");
    }

    /// 1 Sigil per counted fight from the first; a weapon at 5, 10 and 15 and
    /// never again; the participation gift (500 Gems, nothing else) at 5.
    #[test]
    fn free_for_all_rewards_per_fight() {
        let e = ffa();
        // December 2026: 2 event Sigils a fight (3 with December's own 1) —
        // the 26 December window included (Arwald, #731 2026-12-16 11:55).
        let dec = free_for_all(utc(2026, 12, 26, 15, 0));
        let paid: Vec<u64> = (1..=20).map(|n| dec.sigils_for_fight(n)).collect();
        assert_eq!(paid, [2; 20]);
        assert_eq!(free_for_all(utc(2026, 12, 19, 15, 0)).sigils_per_fight, 2);
        if let Some(listed) = event_by_id("free-for-all-2026-12-26") {
            assert_eq!(listed.sigils_per_fight, 2);
        }
        // From January 2027: 1 a fight.
        let jan = free_for_all(utc(2027, 1, 2, 15, 0));
        assert_eq!(
            (1..=20)
                .map(|n| jan.sigils_for_fight(n))
                .collect::<Vec<_>>(),
            [1; 20]
        );
        assert_eq!(DECEMBER_2026_END_SECS, utc(2027, 1, 1, 0, 0));
        // December's own Sigil is still paid during the December windows, so
        // the card shows 3 a fight; January has neither the calendar Sigil nor
        // the bonus beyond 1.
        use crate::arena::arena_bonus_rewards::{MatchFinish, match_sigil};
        assert_eq!(
            match_sigil(MatchFinish::Won, dec.opens_at_secs + 60) + paid[0],
            3
        );
        assert_eq!(
            match_sigil(MatchFinish::Won, jan.opens_at_secs + 60) + jan.sigils_for_fight(1),
            1
        );
        let weapons: Vec<(i64, i64)> = (1..=60)
            .filter_map(|n| e.weapon_due(n).map(|k| (n, k)))
            .collect();
        assert_eq!(weapons, [(5, 1), (10, 2), (15, 3)]);
        let gifts: Vec<i64> = (1..=60).filter(|n| e.participation_due(*n)).collect();
        assert_eq!(gifts, [5]);
        let lines = e.participation_gift();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].item_template_id, blades_lib::economy::GEMS);
        assert_eq!(lines[0].quantity, 500);
        // The weapons of the last event (HauDrauf #857): Divine Nordic Steel,
        // three different ones for a player who earns all three.
        let user = Uuid::from_u128(7);
        let three: BTreeSet<Uuid> = (1..=3).map(|k| e.weapon_for(user, k).0).collect();
        assert_eq!(three.len(), 3);
        for k in 1..=3 {
            assert!(e.weapon_for(user, k).2.starts_with("Divine Nordic Steel "));
            assert_eq!(e.weapon_gift(user, k).arcane_tier, Some(2));
        }
        // 3 backpack slots kept free; everything waits for the end of the window.
        assert_eq!(e.gear_rule().limit, GearLimit::KeepFree(3));
        assert_eq!(e.gift_available_from(), Some(e.closes_at_secs));
        assert_eq!(E.gift_available_from(), None, "the Happy Hour paid at once");
        // The Happy Hour's rules are untouched.
        assert_eq!(E.gear_rule().limit, GearLimit::FillPercent(95));
        assert_eq!(E.participation_gift().len(), 5);
    }

    /// Milestones of the Free for All decode back to their own week.
    #[test]
    fn free_for_all_milestones_decode_to_their_week() {
        for e in events().iter().filter(|e| e.prizes).take(10) {
            for seq in [0, 1, 3, 100, 101] {
                assert_eq!(event_of_milestone(e.milestone(seq)), Some((e, seq)));
            }
        }
    }

    fn classes(light: bool, versatile: bool, heavy: bool) -> WeaponGiftClasses {
        WeaponGiftClasses {
            light,
            versatile,
            heavy,
        }
    }

    /// #907: with all three classes ticked (no choice) the weapon is exactly
    /// the shuffled order walked in turn, as before.
    #[test]
    fn no_class_choice_keeps_the_shuffled_order() {
        for n in 0..100u128 {
            let user = Uuid::from_u128(0x5eed_0000 + n);
            let order = E.weapon_order(user);
            for k in 1..=18i64 {
                let old = MONTHLY_WEAPON_SETS[E.weapon_set].1[order[(k as usize - 1) % 9]];
                assert_eq!(E.weapon_for(user, k), old, "user {n} k {k}");
                assert_eq!(
                    E.weapon_for_classes(user, k, WeaponGiftClasses::ALL),
                    old,
                    "user {n} k {k}"
                );
            }
        }
    }

    /// #938: script/regrant_ffa_weapons_938.py ports the weapon order and the
    /// class filter to Python; these golden vectors are asserted on both sides
    /// (script/regrant_ffa_weapons_938_test.py), so a change here that the
    /// script does not follow fails a test.
    #[test]
    fn the_regrant_script_mirrors_the_weapon_order() {
        let e = event_by_id("free-for-all-2026-12-26").unwrap();
        for (user, order, heavy, light_versatile) in [
            (
                Uuid::nil(),
                [4, 6, 2, 5, 7, 0, 3, 8, 1],
                vec![2, 0, 8],
                vec![4, 6, 5, 7, 3, 1],
            ),
            (
                Uuid::from_u128(0x2a6a_506c_9978_51c8_a91a_13c6_4a9e_eea9),
                [7, 1, 6, 3, 2, 0, 8, 5, 4],
                vec![2, 0, 8],
                vec![7, 1, 6, 3, 5, 4],
            ),
        ] {
            assert_eq!(e.weapon_order(user), order, "{user}");
            assert_eq!(
                e.weapon_slots(user, classes(false, false, true)),
                heavy,
                "{user}"
            );
            assert_eq!(
                e.weapon_slots(user, classes(true, true, false)),
                light_versatile,
                "{user}"
            );
        }
    }

    /// #907: a class choice is honoured — only the ticked classes' types, each
    /// once before the first repeat, in an order fixed per account.
    #[test]
    fn the_class_choice_is_honoured() {
        let set = &MONTHLY_WEAPON_SETS[E.weapon_set].1;
        let class_of = |t: Uuid| SET_SLOT_CLASSES[set.iter().position(|w| w.0 == t).unwrap()];
        for choice in [
            classes(false, false, true),
            classes(true, false, false),
            classes(false, true, false),
            classes(true, false, true),
        ] {
            let width = SET_SLOT_CLASSES
                .iter()
                .filter(|c| choice.allows(**c))
                .count();
            let mut firsts = BTreeSet::new();
            for n in 0..100u128 {
                let user = Uuid::from_u128(0x5eed_0000 + n);
                let walk: Vec<Uuid> = (1..=(2 * width as i64))
                    .map(|k| E.weapon_for_classes(user, k, choice).0)
                    .collect();
                for t in &walk {
                    assert!(choice.allows(class_of(*t)), "{choice:?}: {t}");
                }
                let first: BTreeSet<Uuid> = walk[..width].iter().copied().collect();
                assert_eq!(first.len(), width, "{choice:?}: no repeat before {width}");
                assert_eq!(
                    walk[..width],
                    walk[width..],
                    "{choice:?}: then the cycle again"
                );
                firsts.insert(walk[0]);
            }
            assert_eq!(
                firsts.len(),
                width,
                "{choice:?}: every type comes first for someone"
            );
        }
        // Heavy = Battleaxe, Greatsword, Warhammer.
        let heavy: BTreeSet<&str> = (1..=3)
            .map(|k| {
                E.weapon_for_classes(Uuid::from_u128(7), k, classes(false, false, true))
                    .2
            })
            .collect();
        assert_eq!(heavy.len(), 3);
        for name in heavy {
            assert!(
                ["Battleaxe", "Greatsword", "Warhammer"]
                    .iter()
                    .any(|t| name.ends_with(t)),
                "{name}"
            );
        }
    }

    /// #907: an unclaimed weapon is re-resolved for the choice; the
    /// participation gift, prizes and a weapon already right are left alone.
    #[test]
    fn a_pending_weapon_is_resolved_for_the_choice() {
        let heavy = classes(false, false, true);
        // A user whose first shuffled weapon is not heavy.
        let user = (0..100u128)
            .map(|n| Uuid::from_u128(0xa11 + n))
            .find(|u| !heavy.allows(SET_SLOT_CLASSES[E.weapon_order(*u)[0]]))
            .unwrap();
        let minted = serde_json::to_value(E.weapon_gift(user, 1)).unwrap();
        let resolved = E.resolved_weapon_item(user, 1, &minted, heavy).unwrap();
        assert_eq!(
            resolved,
            serde_json::to_value(E.weapon_gift_for_classes(user, 1, heavy)).unwrap()
        );
        assert_eq!(
            E.resolved_weapon_item(user, 1, &resolved, heavy),
            None,
            "already right"
        );
        assert_eq!(
            E.resolved_weapon_item(user, 1, &minted, WeaponGiftClasses::ALL),
            None,
            "no choice: as minted"
        );
        let participation = serde_json::to_value(E.participation_gift()).unwrap();
        assert_eq!(E.resolved_weapon_item(user, 0, &participation, heavy), None);
        let prize = super::super::arena_event_prizes::PRIZE_HERO_SEQ;
        assert_eq!(E.resolved_weapon_item(user, prize, &minted, heavy), None);
        // A line that is not one of this event's weapons stays.
        let mut other = E.weapon_gift(user, 1);
        other.item_template_id = Uuid::from_u128(1);
        let other = serde_json::to_value(other).unwrap();
        assert_eq!(E.resolved_weapon_item(user, 1, &other, heavy), None);
    }
}
