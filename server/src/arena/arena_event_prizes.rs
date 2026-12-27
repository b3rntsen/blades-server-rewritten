//! The Saturday Free for All's leaderboard and prizes (tracker #731).
//!
//! Arwald's rules (2026-12-15 19:38 and 20:04), approved by HauDrauf; the prize
//! items by the owner (d206/d221, fork #835):
//!
//! * **Ranking:** the number of counted fights ([`super::arena_event`] counts
//!   them: human opponents only, started in the window). "You don't need to be
//!   good to win, you need to be active."
//! * **Ties share the prize.** Places are competition ranks on the fight count
//!   alone (two players tied first both get 1st; the next player is 3rd), so a
//!   tie never takes a prize from someone and never invents an extra place.
//! * **Display order** for tied players: higher win % in the event, then
//!   alphabetical ([`rank`]).
//! * **Prizes:** 1st Champion's Breastplate + The Hero's Helm + a weapon of
//!   choice + 150 Sigils; 2nd The Hero's Helm + a weapon of choice + 100
//!   Sigils; 3rd a weapon of choice + 50 Sigils ([`PRIZES`]).
//! * **The Champion's Breastplate needs 5 counted fights** (Arwald, 20:55);
//!   a 1st place below that gets the rest of its prize. No other place has a
//!   minimum ([`BREASTPLATE_MIN_FIGHTS`], [`Prize::for_fights`]).
//! * **Weapon of choice:** The Hero's Knife, Blade or Claymore, chosen on the
//!   website within [`CHOICE_WINDOW_SECS`] of the end of the event; without a
//!   choice, the class the player fought with most in the event
//!   ([`default_weapon`]).
//!
//! # Delivery: one pack a day
//!
//! Day 0 (the end of the window): the participation weapons and Gems (minted
//! by the fights, held until the window closes) and the prize Sigils (minted
//! here at finalisation) — all pending together, so the bundle claim
//! ([`super::arena_gift_bundle`]) pays them as ONE pack of at most 3 pieces.
//!
//! Day 1 or later: the Hero's items, one pack of 1-3 pieces. They are minted
//! only when all of these hold ([`hero_due`]): a day has passed since the end
//! of the window; the weapon is chosen or the choice deadline has passed; and
//! `HAPPY_HOUR_HERO_ITEMS_LIVE` is on — the items are item clones the client
//! can only show once the asset pack teaching it their names ships (#835).
//! Until then the prize waits in `arena_event_prizes`: held, never dropped.
//!
//! Every gift here is an `arena_fight_gifts` row in the event's negative
//! milestone space, so it is claimed like the other event gifts and carries the
//! event's backpack rule (3 slots kept free).

use std::sync::Arc;

use actix_web::{HttpRequest, get, http::StatusCode, post, web};
use anyhow::Result;
use blades_lib::game_data::newblades_content::happy_hour_trophies as hh;
use blades_lib::static_data::GiftItem;
use diesel::OptionalExtension;
use diesel_async::{
    AsyncConnection, AsyncPgConnection, RunQueryDsl, scoped_futures::ScopedFutureExt,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::arena_event::{self, ArenaEvent};
use crate::{BladeApiError, ServerGlobal, admin::check_import_token};

/// Milestone sequence of a prize's Sigils within its event.
pub const PRIZE_SIGIL_SEQ: i64 = 100;
/// Milestone sequence of a prize's Hero's items within its event.
pub const PRIZE_HERO_SEQ: i64 = 101;
/// How long a winner has to choose the weapon: three days from the end of the
/// event.
pub const CHOICE_WINDOW_SECS: i64 = 3 * DAY_SECS;
/// One pack a day: the Hero's items wait at least this long after the window.
pub const DAY_SECS: i64 = 86_400;
/// Fewest counted fights that can hold a prize place.
pub const PRIZE_MIN_FIGHTS: i64 = 1;
/// Fewest counted fights for the Champion's Breastplate (1st place): Arwald,
/// #731 2026-12-15 20:55. Below it, 1st place gets the rest of its prize.
pub const BREASTPLATE_MIN_FIGHTS: i64 = 5;

/// The three weapons a winner chooses from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HeroWeapon {
    /// The Hero's Knife (Light).
    Knife,
    /// The Hero's Blade (Versatile).
    Blade,
    /// The Hero's Claymore (Heavy).
    Claymore,
}

impl HeroWeapon {
    pub const ALL: [HeroWeapon; 3] = [HeroWeapon::Knife, HeroWeapon::Blade, HeroWeapon::Claymore];

    pub fn as_str(self) -> &'static str {
        match self {
            HeroWeapon::Knife => "knife",
            HeroWeapon::Blade => "blade",
            HeroWeapon::Claymore => "claymore",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|w| w.as_str() == s.trim())
    }

    /// The item clone's template (#835).
    pub fn template(self) -> Uuid {
        let id = match self {
            HeroWeapon::Knife => hh::HEROS_KNIFE,
            HeroWeapon::Blade => hh::HEROS_BLADE,
            HeroWeapon::Claymore => hh::HEROS_CLAYMORE,
        };
        Uuid::parse_str(id).expect("happy_hour_trophies ids are uuids")
    }
}

/// One prize place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Prize {
    pub place: u8,
    pub breastplate: bool,
    pub helm: bool,
    pub weapon: bool,
    pub sigils: u64,
}

/// Arwald's prizes (#731, 2026-12-15 19:38).
pub const PRIZES: [Prize; 3] = [
    Prize {
        place: 1,
        breastplate: true,
        helm: true,
        weapon: true,
        sigils: 150,
    },
    Prize {
        place: 2,
        breastplate: false,
        helm: true,
        weapon: true,
        sigils: 100,
    },
    Prize {
        place: 3,
        breastplate: false,
        helm: false,
        weapon: true,
        sigils: 50,
    },
];

pub fn prize(place: u8) -> Option<&'static Prize> {
    PRIZES.iter().find(|p| p.place == place)
}

impl Prize {
    /// The prize as `fights` counted fights earn it: the Champion's
    /// Breastplate only from [`BREASTPLATE_MIN_FIGHTS`].
    pub fn for_fights(&self, fights: i64) -> Prize {
        Prize {
            breastplate: self.breastplate && fights >= BREASTPLATE_MIN_FIGHTS,
            ..*self
        }
    }
}

fn line(template: Uuid, quantity: u64, arcane_tier: Option<u64>) -> GiftItem {
    GiftItem {
        item_template_id: template,
        quantity,
        arcane_tier,
        enchanting: Vec::new(),
        jewel_grade: None,
    }
}

/// The prize's Hero's items: 1-3 pieces, blank at Arcane II ("2 guaranteed
/// bonus enchantments"), exactly the line #835 documents.
pub fn hero_lines(prize: &Prize, weapon: HeroWeapon) -> Vec<GiftItem> {
    let tier = Some(hh::ARCANE_TIER);
    let parse = |id: &str| Uuid::parse_str(id).expect("happy_hour_trophies ids are uuids");
    let mut lines = Vec::new();
    if prize.breastplate {
        lines.push(line(parse(hh::CHAMPIONS_BREASTPLATE), 1, tier));
    }
    if prize.helm {
        lines.push(line(parse(hh::HEROS_HELM), 1, tier));
    }
    if prize.weapon {
        lines.push(line(weapon.template(), 1, tier));
    }
    lines
}

/// The prize's Sigils, as a gift line.
pub fn sigil_lines(prize: &Prize) -> Vec<GiftItem> {
    vec![line(blades_lib::economy::SIGIL, prize.sigils, None)]
}

/// One account's result in an event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Standing {
    pub user_id: Uuid,
    pub name: String,
    pub fights: i64,
    pub wins: i64,
}

/// A standing in display order, with its prize place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ranked {
    /// 1-based display position (unique).
    pub position: u32,
    /// The prize place (1-3) — shared by tied players — or `None`.
    pub place: Option<u8>,
    pub standing: Standing,
}

/// Win % with one decimal.
pub fn win_pct(wins: i64, fights: i64) -> f64 {
    if fights <= 0 {
        return 0.0;
    }
    (wins as f64 * 1000.0 / fights as f64).round() / 10.0
}

/// Order the standings for display (fights, then win %, then name
/// alphabetically, case-insensitive) and give each its prize place: a
/// competition rank on the fight count alone, so tied players share it.
pub fn rank(mut standings: Vec<Standing>) -> Vec<Ranked> {
    standings.retain(|s| s.fights > 0);
    standings.sort_by(|a, b| {
        b.fights
            .cmp(&a.fights)
            // a.wins / a.fights vs b.wins / b.fights without division.
            .then_with(|| (b.wins * a.fights).cmp(&(a.wins * b.fights)))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.user_id.cmp(&b.user_id))
    });
    let fights: Vec<i64> = standings.iter().map(|s| s.fights).collect();
    standings
        .into_iter()
        .enumerate()
        .map(|(i, s)| {
            let competition = 1 + fights.iter().filter(|f| **f > s.fights).count();
            let place = (competition <= PRIZES.len() && s.fights >= PRIZE_MIN_FIGHTS)
                .then_some(competition as u8);
            Ranked {
                position: i as u32 + 1,
                place,
                standing: s,
            }
        })
        .collect()
}

/// The participation weapons `fights` counted fights earn in `event`.
pub fn participation_weapons(event: &ArenaEvent, fights: i64) -> i64 {
    (1..=fights)
        .filter(|n| event.weapon_due(*n).is_some())
        .count() as i64
}

/// The participation Gems `fights` counted fights earn in `event`.
pub fn participation_gems(event: &ArenaEvent, fights: i64) -> u64 {
    if fights >= event.min_fights {
        event.participation_gems
    } else {
        0
    }
}

/// The weapon of the class fought with most (`counts` = fights with Light,
/// Versatile, Heavy). A tie, or no class known, gives the Blade (Versatile);
/// between Light and Heavy alone, the Knife.
pub fn default_weapon(counts: [i64; 3]) -> HeroWeapon {
    let [light, versatile, heavy] = counts;
    if versatile >= light && versatile >= heavy {
        HeroWeapon::Blade
    } else if light >= heavy {
        HeroWeapon::Knife
    } else {
        HeroWeapon::Claymore
    }
}

/// Whether the Hero's items may go out: `HAPPY_HOUR_HERO_ITEMS_LIVE`
/// (`1`/`true`/`on`/`yes`), read once. Off until the client asset pack with the
/// items ships (#835); until then the prizes are held.
///
/// Also off while the server has not loaded the five clone templates from
/// `newblades_content.json` ([`hh::registered`]): a Hero's item minted then is
/// paid as a stackable the client cannot enchant, repair or fight with
/// (#940/#941). The flag alone is not enough — the registry is game data on the
/// box, shipped by `arena.sh static`, not by a merge.
pub fn hero_items_live() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let flag = *ON.get_or_init(|| {
        std::env::var("HAPPY_HOUR_HERO_ITEMS_LIVE")
            .map(|v| matches!(v.trim(), "1" | "true" | "on" | "yes"))
            .unwrap_or(false)
    });
    hero_items_live_with(flag, hh::registered())
}

/// [`hero_items_live`] from its two inputs. Warns (once) when the flag is on
/// but the registry is missing, so the hold shows up in the journal.
pub fn hero_items_live_with(flag: bool, registered: bool) -> bool {
    if flag && !registered {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            log::error!(
                "[free-for-all] HAPPY_HOUR_HERO_ITEMS_LIVE is on but the Hero's-item clones \
                 are not in the loaded newblades_content.json; holding the prizes \
                 (run arena.sh static, then restart)"
            )
        });
    }
    flag && registered
}

/// Whether a prize's Hero's items are due at `now`: the flag is on, a day has
/// passed since the window closed (one pack a day), and the weapon is chosen or
/// the choice deadline has passed.
pub fn hero_due(now: i64, closes_at: i64, chosen: bool, deadline: i64, live: bool) -> bool {
    live && now >= closes_at + DAY_SECS && (chosen || now >= deadline)
}

/// Whether a winner may still (re)choose the weapon.
pub fn choice_open(now: i64, deadline: i64, minted: bool) -> bool {
    !minted && now < deadline
}

// --- database ----------------------------------------------------------------

/// The Free for All's tables, for a binary that lands before the hand-applied
/// migration: [`arena_fight_gift::pending_for_live_alt`] names
/// `available_from`, so every arena gift needs it.
pub const TABLE_DDL: [&str; 2] = [
    include_str!("../../../migrations/2026-11-25-000000-0000_arena_event_fights/up.sql"),
    include_str!("../../../migrations/2026-12-16-201900-0000_free_for_all_event/up.sql"),
];

pub async fn ensure_tables(pool: &crate::DbPool) {
    let Ok(mut conn) = pool.get().await else {
        log::warn!("[free-for-all] no connection to ensure the event tables");
        return;
    };
    for ddl in TABLE_DDL {
        if let Err(e) = diesel_async::SimpleAsyncConnection::batch_execute(&mut conn, ddl).await {
            log::warn!("[free-for-all] could not ensure the event tables: {e}");
        }
    }
}

#[derive(diesel::QueryableByName)]
struct StandingRow {
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    user_id: Uuid,
    #[diesel(sql_type = diesel::sql_types::Text)]
    name: String,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    fights: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    wins: i64,
}

/// Every account's counted fights and wins in `event`, as recorded. The name is
/// the one the account last fought under.
pub async fn standings(conn: &mut AsyncPgConnection, event: &ArenaEvent) -> Result<Vec<Standing>> {
    let rows: Vec<StandingRow> = diesel::sql_query(
        "SELECT user_id, \
                COALESCE((array_agg(character_name ORDER BY recorded_at DESC) \
                          FILTER (WHERE character_name IS NOT NULL))[1], '?') AS name, \
                count(*) AS fights, \
                count(*) FILTER (WHERE won) AS wins \
         FROM arena_event_fights WHERE event_id = $1 GROUP BY user_id",
    )
    .bind::<diesel::sql_types::Text, _>(event.id)
    .load(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| Standing {
            user_id: r.user_id,
            name: r.name,
            fights: r.fights,
            wins: r.wins,
        })
        .collect())
}

/// Where an account's prize goes and its default weapon: the (character, alt)
/// it fought most counted fights with, and the class it fought with most.
async fn prize_target(
    conn: &mut AsyncPgConnection,
    event: &ArenaEvent,
    user_id: Uuid,
) -> Result<(Uuid, Option<Uuid>, HeroWeapon)> {
    #[derive(diesel::QueryableByName)]
    struct Target {
        #[diesel(sql_type = diesel::sql_types::Uuid)]
        character_id: Uuid,
        #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
        source_alt_uuid: Option<Uuid>,
    }
    #[derive(diesel::QueryableByName)]
    struct Classes {
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        light: i64,
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        versatile: i64,
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        heavy: i64,
    }
    let target: Target = diesel::sql_query(
        "SELECT character_id, source_alt_uuid FROM arena_event_fights \
         WHERE event_id = $1 AND user_id = $2 \
         GROUP BY character_id, source_alt_uuid \
         ORDER BY count(*) DESC, max(recorded_at) DESC LIMIT 1",
    )
    .bind::<diesel::sql_types::Text, _>(event.id)
    .bind::<diesel::sql_types::Uuid, _>(user_id)
    .get_result(conn)
    .await?;
    let c: Classes = diesel::sql_query(
        "SELECT count(*) FILTER (WHERE weapon_class = 1) AS light, \
                count(*) FILTER (WHERE weapon_class = 2) AS versatile, \
                count(*) FILTER (WHERE weapon_class = 3) AS heavy \
         FROM arena_event_fights WHERE event_id = $1 AND user_id = $2",
    )
    .bind::<diesel::sql_types::Text, _>(event.id)
    .bind::<diesel::sql_types::Uuid, _>(user_id)
    .get_result(conn)
    .await?;
    Ok((
        target.character_id,
        target.source_alt_uuid,
        default_weapon([c.light, c.versatile, c.heavy]),
    ))
}

#[allow(clippy::too_many_arguments)]
async fn insert_gift(
    conn: &mut AsyncPgConnection,
    event: &ArenaEvent,
    seq: i64,
    user_id: Uuid,
    character_id: Uuid,
    alt: Option<Uuid>,
    lines: &[GiftItem],
    now: i64,
    available_from: Option<i64>,
) -> Result<Option<Uuid>> {
    let id = Uuid::new_v4();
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
    .bind::<diesel::sql_types::BigInt, _>(event.milestone(seq))
    .bind::<diesel::sql_types::Jsonb, _>(serde_json::to_value(lines)?)
    .bind::<diesel::sql_types::BigInt, _>(now)
    .bind::<diesel::sql_types::Nullable<diesel::sql_types::BigInt>, _>(available_from)
    .execute(conn)
    .await?;
    Ok((inserted == 1).then_some(id))
}

/// Finalise `event` once its window has closed: write the leaderboard, file the
/// top three's prizes and mint their Sigils. Idempotent (the `arena_event_finals`
/// row); `false` when it was finalised already, is still open, or has no prizes.
/// One transaction: a failure leaves the event unfinalised for the next tick.
pub async fn finalize(
    conn: &mut AsyncPgConnection,
    event: &'static ArenaEvent,
    now: i64,
) -> Result<bool> {
    if !event.prizes || now < event.closes_at_secs {
        return Ok(false);
    }
    conn.transaction::<_, anyhow::Error, _>(|conn| {
        async move {
            let claimed = diesel::sql_query(
                "INSERT INTO arena_event_finals (event_id, finalized_at) VALUES ($1, $2) \
                 ON CONFLICT DO NOTHING",
            )
            .bind::<diesel::sql_types::Text, _>(event.id)
            .bind::<diesel::sql_types::BigInt, _>(now)
            .execute(conn)
            .await?;
            if claimed != 1 {
                return Ok(false);
            }
            let ranked = rank(standings(conn, event).await?);
            for r in &ranked {
                diesel::sql_query(
                    "INSERT INTO arena_event_results \
                     (event_id, user_id, position, place, name, fights, wins) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT DO NOTHING",
                )
                .bind::<diesel::sql_types::Text, _>(event.id)
                .bind::<diesel::sql_types::Uuid, _>(r.standing.user_id)
                .bind::<diesel::sql_types::Integer, _>(r.position as i32)
                .bind::<diesel::sql_types::Nullable<diesel::sql_types::SmallInt>, _>(
                    r.place.map(i16::from),
                )
                .bind::<diesel::sql_types::Text, _>(&r.standing.name)
                .bind::<diesel::sql_types::BigInt, _>(r.standing.fights)
                .bind::<diesel::sql_types::BigInt, _>(r.standing.wins)
                .execute(conn)
                .await?;
                let Some(prize) = r.place.and_then(prize) else {
                    continue;
                };
                let user_id = r.standing.user_id;
                let (character_id, alt, default) = prize_target(conn, event, user_id).await?;
                let sigil_gift = insert_gift(
                    conn,
                    event,
                    PRIZE_SIGIL_SEQ,
                    user_id,
                    character_id,
                    alt,
                    &sigil_lines(prize),
                    now,
                    event.gift_available_from(),
                )
                .await?;
                diesel::sql_query(
                    "INSERT INTO arena_event_prizes \
                     (event_id, user_id, place, character_id, source_alt_uuid, default_weapon, \
                      choice_deadline, sigil_gift_id, fights) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) ON CONFLICT DO NOTHING",
                )
                .bind::<diesel::sql_types::Text, _>(event.id)
                .bind::<diesel::sql_types::Uuid, _>(user_id)
                .bind::<diesel::sql_types::SmallInt, _>(i16::from(prize.place))
                .bind::<diesel::sql_types::Uuid, _>(character_id)
                .bind::<diesel::sql_types::Nullable<diesel::sql_types::Uuid>, _>(alt)
                .bind::<diesel::sql_types::Text, _>(default.as_str())
                .bind::<diesel::sql_types::BigInt, _>(event.closes_at_secs + CHOICE_WINDOW_SECS)
                .bind::<diesel::sql_types::Nullable<diesel::sql_types::Uuid>, _>(sigil_gift)
                .bind::<diesel::sql_types::BigInt, _>(r.standing.fights)
                .execute(conn)
                .await?;
            }
            log::info!(
                "[free-for-all] {} finalised: {} players, {} prize(s)",
                event.id,
                ranked.len(),
                ranked.iter().filter(|r| r.place.is_some()).count()
            );
            Ok(true)
        }
        .scope_boxed()
    })
    .await
}

/// One filed prize.
#[derive(Debug, Clone, diesel::QueryableByName)]
pub struct PrizeRow {
    #[diesel(sql_type = diesel::sql_types::Text)]
    pub event_id: String,
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    pub user_id: Uuid,
    #[diesel(sql_type = diesel::sql_types::SmallInt)]
    pub place: i16,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    pub fights: i64,
    #[diesel(sql_type = diesel::sql_types::Uuid)]
    pub character_id: Uuid,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
    pub source_alt_uuid: Option<Uuid>,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    pub weapon_choice: Option<String>,
    #[diesel(sql_type = diesel::sql_types::Text)]
    pub default_weapon: String,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    pub choice_deadline: i64,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
    pub hero_gift_id: Option<Uuid>,
}

const PRIZE_COLUMNS: &str = "event_id, user_id, place, fights, character_id, source_alt_uuid, \
                             weapon_choice, default_weapon, choice_deadline, hero_gift_id";

impl PrizeRow {
    /// The weapon the prize pays: the choice, else the default.
    pub fn weapon(&self) -> HeroWeapon {
        self.weapon_choice
            .as_deref()
            .and_then(HeroWeapon::parse)
            .or_else(|| HeroWeapon::parse(&self.default_weapon))
            .unwrap_or(HeroWeapon::Blade)
    }
}

/// Mint every held Hero's-items prize that is due at `now` ([`hero_due`]).
/// Returns how many were minted.
pub async fn mint_due_hero_items(
    conn: &mut AsyncPgConnection,
    now: i64,
    live: bool,
) -> Result<usize> {
    if !live {
        return Ok(0);
    }
    let held: Vec<PrizeRow> = diesel::sql_query(format!(
        "SELECT {PRIZE_COLUMNS} FROM arena_event_prizes WHERE hero_gift_id IS NULL"
    ))
    .load(conn)
    .await?;
    let mut minted = 0;
    for p in held {
        let Some(event) = arena_event::event_by_id(&p.event_id) else {
            continue;
        };
        let Some(prize) = u8::try_from(p.place).ok().and_then(prize) else {
            continue;
        };
        if !hero_due(
            now,
            event.closes_at_secs,
            p.weapon_choice.is_some(),
            p.choice_deadline,
            live,
        ) {
            continue;
        }
        let lines = hero_lines(&prize.for_fights(p.fights), p.weapon());
        let done = conn
            .transaction::<_, anyhow::Error, _>(|conn| {
                async move {
                    let gift = insert_gift(
                        conn,
                        event,
                        PRIZE_HERO_SEQ,
                        p.user_id,
                        p.character_id,
                        p.source_alt_uuid,
                        &lines,
                        now,
                        None,
                    )
                    .await?;
                    let updated = diesel::sql_query(
                        "UPDATE arena_event_prizes SET hero_gift_id = $3, hero_minted_at = $4, \
                             weapon_choice = COALESCE(weapon_choice, default_weapon) \
                         WHERE event_id = $1 AND user_id = $2 AND hero_gift_id IS NULL",
                    )
                    .bind::<diesel::sql_types::Text, _>(&p.event_id)
                    .bind::<diesel::sql_types::Uuid, _>(p.user_id)
                    .bind::<diesel::sql_types::Nullable<diesel::sql_types::Uuid>, _>(gift)
                    .bind::<diesel::sql_types::BigInt, _>(now)
                    .execute(conn)
                    .await?;
                    Ok(updated == 1 && gift.is_some())
                }
                .scope_boxed()
            })
            .await?;
        minted += usize::from(done);
    }
    Ok(minted)
}

/// What a weapon choice came to.
#[derive(Debug, PartialEq, Eq)]
pub enum ChoiceOutcome {
    Chosen(Box<PrizeRow>),
    NoPrize,
    Locked,
}

/// Record `user_id`'s weapon for its prize in `event_id`, while the choice is
/// open ([`choice_open`]); a second choice replaces the first.
pub async fn choose_weapon(
    conn: &mut AsyncPgConnection,
    event_id: &str,
    user_id: Uuid,
    weapon: HeroWeapon,
    now: i64,
) -> Result<ChoiceOutcome> {
    let row: Option<PrizeRow> = diesel::sql_query(format!(
        "SELECT {PRIZE_COLUMNS} FROM arena_event_prizes \
         WHERE event_id = $1 AND user_id = $2 FOR UPDATE"
    ))
    .bind::<diesel::sql_types::Text, _>(event_id)
    .bind::<diesel::sql_types::Uuid, _>(user_id)
    .get_result(conn)
    .await
    .optional()?;
    let Some(mut row) = row else {
        return Ok(ChoiceOutcome::NoPrize);
    };
    if !choice_open(now, row.choice_deadline, row.hero_gift_id.is_some()) {
        return Ok(ChoiceOutcome::Locked);
    }
    diesel::sql_query(
        "UPDATE arena_event_prizes SET weapon_choice = $3, chosen_at = $4 \
         WHERE event_id = $1 AND user_id = $2 AND hero_gift_id IS NULL",
    )
    .bind::<diesel::sql_types::Text, _>(event_id)
    .bind::<diesel::sql_types::Uuid, _>(user_id)
    .bind::<diesel::sql_types::Text, _>(weapon.as_str())
    .bind::<diesel::sql_types::BigInt, _>(now)
    .execute(conn)
    .await?;
    row.weapon_choice = Some(weapon.as_str().to_string());
    Ok(ChoiceOutcome::Chosen(Box::new(row)))
}

impl PartialEq for PrizeRow {
    fn eq(&self, other: &Self) -> bool {
        self.event_id == other.event_id
            && self.user_id == other.user_id
            && self.weapon_choice == other.weapon_choice
    }
}
impl Eq for PrizeRow {}

/// The prizes of one account, newest event first.
pub async fn prizes_of(conn: &mut AsyncPgConnection, user_id: Uuid) -> Result<Vec<PrizeRow>> {
    Ok(diesel::sql_query(format!(
        "SELECT {PRIZE_COLUMNS} FROM arena_event_prizes WHERE user_id = $1 \
         ORDER BY choice_deadline DESC"
    ))
    .bind::<diesel::sql_types::Uuid, _>(user_id)
    .load(conn)
    .await?)
}

async fn is_final(conn: &mut AsyncPgConnection, event: &ArenaEvent) -> Result<bool> {
    #[derive(diesel::QueryableByName)]
    struct One {
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        n: i64,
    }
    let One { n } =
        diesel::sql_query("SELECT count(*) AS n FROM arena_event_finals WHERE event_id = $1")
            .bind::<diesel::sql_types::Text, _>(event.id)
            .get_result(conn)
            .await?;
    Ok(n > 0)
}

/// The event's leaderboard: the stored final one once finalised, else live
/// from the counted fights.
pub async fn leaderboard(
    conn: &mut AsyncPgConnection,
    event: &ArenaEvent,
) -> Result<(bool, Vec<Ranked>)> {
    if is_final(conn, event).await? {
        #[derive(diesel::QueryableByName)]
        struct Row {
            #[diesel(sql_type = diesel::sql_types::Uuid)]
            user_id: Uuid,
            #[diesel(sql_type = diesel::sql_types::Integer)]
            position: i32,
            #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::SmallInt>)]
            place: Option<i16>,
            #[diesel(sql_type = diesel::sql_types::Text)]
            name: String,
            #[diesel(sql_type = diesel::sql_types::BigInt)]
            fights: i64,
            #[diesel(sql_type = diesel::sql_types::BigInt)]
            wins: i64,
        }
        let rows: Vec<Row> = diesel::sql_query(
            "SELECT user_id, position, place, name, fights, wins FROM arena_event_results \
             WHERE event_id = $1 ORDER BY position",
        )
        .bind::<diesel::sql_types::Text, _>(event.id)
        .load(conn)
        .await?;
        let ranked = rows
            .into_iter()
            .map(|r| Ranked {
                position: r.position as u32,
                place: r.place.and_then(|p| u8::try_from(p).ok()),
                standing: Standing {
                    user_id: r.user_id,
                    name: r.name,
                    fights: r.fights,
                    wins: r.wins,
                },
            })
            .collect();
        return Ok((true, ranked));
    }
    Ok((false, rank(standings(conn, event).await?)))
}

/// Finalised Free for All events whose results ticket is not posted yet.
pub async fn unposted_results(conn: &mut AsyncPgConnection) -> Result<Vec<&'static ArenaEvent>> {
    #[derive(diesel::QueryableByName)]
    struct Id {
        #[diesel(sql_type = diesel::sql_types::Text)]
        event_id: String,
    }
    let ids: Vec<Id> = diesel::sql_query(
        "SELECT event_id FROM arena_event_finals WHERE results_posted_at IS NULL \
         ORDER BY finalized_at",
    )
    .load(conn)
    .await?;
    Ok(ids
        .iter()
        .filter_map(|i| arena_event::event_by_id(&i.event_id))
        .collect())
}

/// Record that the results of `event_id` were posted as tracker report
/// `report_id`. Idempotent: the first post wins.
pub async fn mark_posted(
    conn: &mut AsyncPgConnection,
    event_id: &str,
    report_id: i64,
    now: i64,
) -> Result<bool> {
    let n = diesel::sql_query(
        "UPDATE arena_event_finals SET results_posted_at = $2, results_report_id = $3 \
         WHERE event_id = $1 AND results_posted_at IS NULL",
    )
    .bind::<diesel::sql_types::Text, _>(event_id)
    .bind::<diesel::sql_types::BigInt, _>(now)
    .bind::<diesel::sql_types::BigInt, _>(report_id)
    .execute(conn)
    .await?;
    Ok(n == 1)
}

/// One pass of the background work: finalise every closed prize event not
/// finalised yet, then mint the Hero's items that are due.
pub async fn tick(conn: &mut AsyncPgConnection, now: i64, live: bool) -> Result<()> {
    for event in arena_event::events()
        .iter()
        .filter(|e| e.prizes && e.closes_at_secs <= now)
    {
        if let Err(e) = finalize(conn, event, now).await {
            log::warn!("[free-for-all] could not finalise {}: {e}", event.id);
        }
    }
    let minted = mint_due_hero_items(conn, now, live).await?;
    if minted > 0 {
        log::info!("[free-for-all] minted {minted} Hero's-items prize(s)");
    }
    Ok(())
}

/// Ensure the tables, then run [`tick`] every minute.
pub fn spawn_tick_task(pool: crate::DbPool) {
    actix_web::rt::spawn(async move {
        let mut every = tokio::time::interval(std::time::Duration::from_secs(60));
        loop {
            every.tick().await;
            let Ok(mut conn) = pool.get().await else {
                continue;
            };
            if let Err(e) = tick(&mut conn, arena_event::now_secs(), hero_items_live()).await {
                log::warn!("[free-for-all] tick failed: {e}");
            }
        }
    });
}

// --- HTTP (website, X-Import-Token) --------------------------------------------

const SERVICE_ID: u64 = 9005;

fn bad(code: u64, status: StatusCode) -> BladeApiError {
    BladeApiError::new(status, SERVICE_ID, code)
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EventView {
    pub id: &'static str,
    pub opens_at: i64,
    pub closes_at: i64,
    /// "upcoming" | "live" | "closed" | "final"
    pub status: &'static str,
}

pub fn event_view(event: &'static ArenaEvent, now: i64, finalised: bool) -> EventView {
    let status = if finalised {
        "final"
    } else if now < event.opens_at_secs {
        "upcoming"
    } else if now < event.closes_at_secs {
        "live"
    } else {
        "closed"
    };
    EventView {
        id: event.id,
        opens_at: event.opens_at_secs,
        closes_at: event.closes_at_secs,
        status,
    }
}

/// The Free for All windows to list at `now`: the last `past` that opened, and
/// the next one, newest first.
pub fn listed_events(now: i64, past: usize) -> Vec<&'static ArenaEvent> {
    let prize_events: Vec<&'static ArenaEvent> =
        arena_event::events().iter().filter(|e| e.prizes).collect();
    let opened: Vec<_> = prize_events
        .iter()
        .copied()
        .filter(|e| e.opens_at_secs <= now)
        .collect();
    let mut out: Vec<_> = prize_events
        .iter()
        .copied()
        .find(|e| e.opens_at_secs > now)
        .into_iter()
        .collect();
    out.extend(opened.into_iter().rev().take(past));
    out
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PrizeView {
    pub place: u8,
    pub breastplate: bool,
    pub helm: bool,
    pub weapon: bool,
    pub sigils: u64,
    pub weapon_choice: Option<&'static str>,
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RowView {
    pub position: u32,
    pub place: Option<u8>,
    pub name: String,
    pub fights: i64,
    pub wins: i64,
    pub win_pct: f64,
    pub participation_weapons: i64,
    pub gems: u64,
    pub prize: Option<PrizeView>,
}

/// The public rows of a leaderboard. No account ids: the page is public.
pub fn row_views(
    event: &ArenaEvent,
    ranked: &[Ranked],
    choices: &std::collections::HashMap<Uuid, HeroWeapon>,
) -> Vec<RowView> {
    ranked
        .iter()
        .map(|r| {
            let s = &r.standing;
            RowView {
                position: r.position,
                place: r.place,
                name: s.name.clone(),
                fights: s.fights,
                wins: s.wins,
                win_pct: win_pct(s.wins, s.fights),
                participation_weapons: participation_weapons(event, s.fights),
                gems: participation_gems(event, s.fights),
                prize: r
                    .place
                    .and_then(prize)
                    .map(|p| p.for_fights(s.fights))
                    .map(|p| PrizeView {
                        place: p.place,
                        breastplate: p.breastplate,
                        helm: p.helm,
                        weapon: p.weapon,
                        sigils: p.sigils,
                        weapon_choice: choices.get(&s.user_id).map(|w| w.as_str()),
                    }),
            }
        })
        .collect()
}

async fn conn_of(
    app: &web::Data<Arc<ServerGlobal>>,
) -> Result<
    bb8::PooledConnection<
        '_,
        diesel_async::pooled_connection::AsyncDieselConnectionManager<AsyncPgConnection>,
    >,
    BladeApiError,
> {
    app.db_pool
        .get()
        .await
        .map_err(|_| bad(5, StatusCode::SERVICE_UNAVAILABLE))
}

fn store_err(e: anyhow::Error) -> BladeApiError {
    log::error!("[free-for-all] {e}");
    bad(4, StatusCode::INTERNAL_SERVER_ERROR)
}

/// The weapons chosen so far in an event (the choice, or the paid default once
/// minted).
async fn choices_of(
    conn: &mut AsyncPgConnection,
    event: &ArenaEvent,
) -> Result<std::collections::HashMap<Uuid, HeroWeapon>> {
    #[derive(diesel::QueryableByName)]
    struct Choice {
        #[diesel(sql_type = diesel::sql_types::Uuid)]
        user_id: Uuid,
        #[diesel(sql_type = diesel::sql_types::Text)]
        weapon_choice: String,
    }
    let rows: Vec<Choice> = diesel::sql_query(
        "SELECT user_id, weapon_choice FROM arena_event_prizes \
         WHERE event_id = $1 AND weapon_choice IS NOT NULL",
    )
    .bind::<diesel::sql_types::Text, _>(event.id)
    .load(conn)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|c| Some((c.user_id, HeroWeapon::parse(&c.weapon_choice)?)))
        .collect())
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EventsResponse {
    pub events: Vec<EventView>,
}

/// `GET /…/api/dev/v1/happy-hour/events`
#[get("/blades.bgs.services/api/dev/v1/happy-hour/events")]
pub async fn happy_hour_events(
    req: HttpRequest,
    app: web::Data<Arc<ServerGlobal>>,
) -> Result<web::Json<EventsResponse>, BladeApiError> {
    check_import_token(&app, &req)?;
    let mut conn = conn_of(&app).await?;
    let now = arena_event::now_secs();
    let mut events = Vec::new();
    for e in listed_events(now, 8) {
        let finalised = is_final(&mut conn, e).await.map_err(store_err)?;
        events.push(event_view(e, now, finalised));
    }
    Ok(web::Json(EventsResponse { events }))
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BoardResponse {
    pub event: EventView,
    #[serde(rename = "final")]
    pub is_final: bool,
    pub hero_items_live: bool,
    pub rows: Vec<RowView>,
}

async fn board(
    conn: &mut AsyncPgConnection,
    event: &'static ArenaEvent,
    now: i64,
) -> Result<BoardResponse> {
    let (is_final, ranked) = leaderboard(conn, event).await?;
    let choices = choices_of(conn, event).await?;
    Ok(BoardResponse {
        event: event_view(event, now, is_final),
        is_final,
        hero_items_live: hero_items_live(),
        rows: row_views(event, &ranked, &choices),
    })
}

/// `GET /…/api/dev/v1/happy-hour/{eventId}/leaderboard`
#[get("/blades.bgs.services/api/dev/v1/happy-hour/{event_id}/leaderboard")]
pub async fn happy_hour_leaderboard(
    req: HttpRequest,
    app: web::Data<Arc<ServerGlobal>>,
    path: web::Path<String>,
) -> Result<web::Json<BoardResponse>, BladeApiError> {
    check_import_token(&app, &req)?;
    let event = arena_event::event_by_id(&path)
        .filter(|e| e.prizes)
        .ok_or_else(|| bad(1, StatusCode::NOT_FOUND))?;
    let mut conn = conn_of(&app).await?;
    let out = board(&mut conn, event, arena_event::now_secs())
        .await
        .map_err(store_err)?;
    Ok(web::Json(out))
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChoiceView {
    pub event_id: String,
    pub place: i16,
    pub weapon_choice: Option<String>,
    pub default_weapon: String,
    pub deadline: i64,
    pub locked: bool,
}

fn choice_view(p: &PrizeRow, now: i64) -> ChoiceView {
    ChoiceView {
        event_id: p.event_id.clone(),
        place: p.place,
        weapon_choice: p.weapon_choice.clone(),
        default_weapon: p.default_weapon.clone(),
        deadline: p.choice_deadline,
        locked: !choice_open(now, p.choice_deadline, p.hero_gift_id.is_some()),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChoicesQuery {
    pub user_id: Uuid,
}

#[derive(Debug, Serialize)]
pub struct ChoicesResponse {
    pub prizes: Vec<ChoiceView>,
}

/// `GET /…/api/dev/v1/happy-hour/choices?userId=`
#[get("/blades.bgs.services/api/dev/v1/happy-hour/choices")]
pub async fn happy_hour_choices(
    req: HttpRequest,
    app: web::Data<Arc<ServerGlobal>>,
    query: web::Query<ChoicesQuery>,
) -> Result<web::Json<ChoicesResponse>, BladeApiError> {
    check_import_token(&app, &req)?;
    let mut conn = conn_of(&app).await?;
    let now = arena_event::now_secs();
    let prizes = prizes_of(&mut conn, query.user_id)
        .await
        .map_err(store_err)?;
    Ok(web::Json(ChoicesResponse {
        prizes: prizes.iter().map(|p| choice_view(p, now)).collect(),
    }))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChooseBody {
    pub user_id: Uuid,
    pub event_id: String,
    pub weapon: String,
}

#[derive(Debug, Serialize)]
pub struct ChooseResponse {
    pub prize: ChoiceView,
}

/// `POST /…/api/dev/v1/happy-hour/choices`
#[post("/blades.bgs.services/api/dev/v1/happy-hour/choices")]
pub async fn happy_hour_choose(
    req: HttpRequest,
    app: web::Data<Arc<ServerGlobal>>,
    body: web::Json<ChooseBody>,
) -> Result<web::Json<ChooseResponse>, BladeApiError> {
    check_import_token(&app, &req)?;
    let weapon = HeroWeapon::parse(&body.weapon).ok_or_else(|| bad(2, StatusCode::BAD_REQUEST))?;
    let mut conn = conn_of(&app).await?;
    let now = arena_event::now_secs();
    let (event_id, user_id) = (body.event_id.clone(), body.user_id);
    let outcome = conn
        .transaction::<_, anyhow::Error, _>(|conn| {
            async move { choose_weapon(conn, &event_id, user_id, weapon, now).await }.scope_boxed()
        })
        .await
        .map_err(store_err)?;
    match outcome {
        ChoiceOutcome::Chosen(row) => {
            log::info!(
                "[free-for-all] {} chose {} for {}",
                row.user_id,
                weapon.as_str(),
                row.event_id
            );
            Ok(web::Json(ChooseResponse {
                prize: choice_view(&row, now),
            }))
        }
        ChoiceOutcome::NoPrize => Err(bad(1, StatusCode::NOT_FOUND)),
        ChoiceOutcome::Locked => Err(bad(3, StatusCode::CONFLICT)),
    }
}

#[derive(Debug, Serialize)]
pub struct PendingResultsResponse {
    pub results: Vec<BoardResponse>,
}

/// `GET /…/api/dev/v1/happy-hour/results/pending`
#[get("/blades.bgs.services/api/dev/v1/happy-hour/results/pending")]
pub async fn happy_hour_pending_results(
    req: HttpRequest,
    app: web::Data<Arc<ServerGlobal>>,
) -> Result<web::Json<PendingResultsResponse>, BladeApiError> {
    check_import_token(&app, &req)?;
    let mut conn = conn_of(&app).await?;
    let now = arena_event::now_secs();
    let mut results = Vec::new();
    for e in unposted_results(&mut conn).await.map_err(store_err)? {
        results.push(board(&mut conn, e, now).await.map_err(store_err)?);
    }
    Ok(web::Json(PendingResultsResponse { results }))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PostedBody {
    pub report_id: i64,
}

#[derive(Debug, Serialize)]
pub struct PostedResponse {
    pub marked: bool,
}

/// `POST /…/api/dev/v1/happy-hour/results/{eventId}/posted`
#[post("/blades.bgs.services/api/dev/v1/happy-hour/results/{event_id}/posted")]
pub async fn happy_hour_results_posted(
    req: HttpRequest,
    app: web::Data<Arc<ServerGlobal>>,
    path: web::Path<String>,
    body: web::Json<PostedBody>,
) -> Result<web::Json<PostedResponse>, BladeApiError> {
    check_import_token(&app, &req)?;
    let mut conn = conn_of(&app).await?;
    let marked = mark_posted(&mut conn, &path, body.report_id, arena_event::now_secs())
        .await
        .map_err(store_err)?;
    Ok(web::Json(PostedResponse { marked }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arena::arena_event::{CountedFight, record_event_fight};

    /// #940/#941: the flag alone never mints; the clone registry must be loaded.
    #[test]
    fn report_940_hero_items_need_the_flag_and_the_registry() {
        assert!(hero_items_live_with(true, true));
        assert!(!hero_items_live_with(true, false));
        assert!(!hero_items_live_with(false, true));
        assert!(!hero_items_live_with(false, false));
        // With the committed registry loaded (as the server loads it), all five
        // are registered, so prizes pay as real gear.
        crate::arena::combat::clone_registry_fixture::install();
        assert!(hh::registered());
    }

    /// #940: a pending row holding a Hero's item is held, not paid as a stack,
    /// while the registry is missing; every other gift is unaffected.
    #[test]
    fn report_940_hero_lines_are_held_without_the_registry() {
        use crate::arena::arena_fight_gift::lines_payable;
        for w in HeroWeapon::ALL {
            for p in &PRIZES {
                let lines = hero_lines(p, w);
                assert!(!lines_payable(&lines, false), "{w:?} {}", p.place);
                assert!(lines_payable(&lines, true));
            }
        }
        let sigils = sigil_lines(prize(1).unwrap());
        assert!(lines_payable(&sigils, false));
    }

    fn s(name: &str, fights: i64, wins: i64) -> Standing {
        Standing {
            user_id: Uuid::from_u128(name.bytes().fold(0u128, |a, b| a * 131 + u128::from(b))),
            name: name.into(),
            fights,
            wins,
        }
    }

    fn order(ranked: &[Ranked]) -> Vec<(&str, Option<u8>)> {
        ranked
            .iter()
            .map(|r| (r.standing.name.as_str(), r.place))
            .collect()
    }

    fn first() -> &'static ArenaEvent {
        arena_event::events().iter().find(|e| e.prizes).unwrap()
    }

    /// Most fights wins; places 1-3; nobody past 3rd gets a prize.
    #[test]
    fn the_most_fights_win() {
        let r = rank(vec![
            s("Dee", 4, 4),
            s("Ann", 20, 1),
            s("Bob", 12, 12),
            s("Cid", 9, 0),
        ]);
        assert_eq!(
            order(&r),
            [
                ("Ann", Some(1)),
                ("Bob", Some(2)),
                ("Cid", Some(3)),
                ("Dee", None)
            ]
        );
        assert_eq!(
            r.iter().map(|r| r.position).collect::<Vec<_>>(),
            [1, 2, 3, 4]
        );
    }

    /// Tied players share the prize: two tied first both get 1st and the next
    /// is 3rd (competition rank), nobody gets 2nd.
    #[test]
    fn a_tie_for_first_shares_it_and_the_next_is_third() {
        let r = rank(vec![
            s("Ann", 10, 5),
            s("Bob", 10, 5),
            s("Cid", 8, 8),
            s("Dee", 7, 7),
        ]);
        assert_eq!(
            order(&r),
            [
                ("Ann", Some(1)),
                ("Bob", Some(1)),
                ("Cid", Some(3)),
                ("Dee", None)
            ]
        );
    }

    /// A tie for 3rd: every tied player gets 3rd, however many.
    #[test]
    fn a_tie_for_third_gives_everyone_in_it_third() {
        let r = rank(vec![
            s("Ann", 30, 0),
            s("Bob", 20, 0),
            s("Cid", 15, 0),
            s("Dee", 15, 0),
            s("Eve", 15, 0),
            s("Fay", 14, 14),
        ]);
        let places: Vec<_> = r.iter().map(|r| r.place).collect();
        assert_eq!(places, [Some(1), Some(2), Some(3), Some(3), Some(3), None]);
    }

    /// A tie for 2nd: both 2nd, nobody 3rd.
    #[test]
    fn a_tie_for_second_leaves_no_third() {
        let r = rank(vec![
            s("Ann", 9, 0),
            s("Bob", 8, 0),
            s("Cid", 8, 0),
            s("Dee", 7, 0),
        ]);
        let places: Vec<_> = r.iter().map(|r| r.place).collect();
        assert_eq!(places, [Some(1), Some(2), Some(2), None]);
    }

    /// Display order inside a tie: higher win % first, then alphabetical
    /// (case-insensitive) — the place stays shared either way.
    #[test]
    fn ties_are_shown_by_win_percentage_then_alphabetically() {
        let r = rank(vec![
            s("zed", 10, 3),
            s("Amy", 10, 3),
            s("bea", 10, 7),
            s("Carl", 10, 3),
        ]);
        assert_eq!(
            order(&r),
            [
                ("bea", Some(1)),
                ("Amy", Some(1)),
                ("Carl", Some(1)),
                ("zed", Some(1))
            ]
        );
        // Win % compares exactly (2/3 > 6/10), not by rounded percentages.
        let r = rank(vec![s("Ann", 6, 4), s("Bob", 6, 4), s("Cid", 6, 3)]);
        assert_eq!(r[2].standing.name, "Cid");
        assert_eq!(win_pct(2, 3), 66.7);
        assert_eq!(win_pct(0, 0), 0.0);
        assert_eq!(win_pct(7, 7), 100.0);
    }

    /// Nobody with no counted fight is on the board.
    #[test]
    fn no_counted_fight_no_place() {
        let r = rank(vec![s("Ann", 0, 0), s("Bob", 1, 0)]);
        assert_eq!(order(&r), [("Bob", Some(1))]);
    }

    /// Arwald's prizes, line by line, all blank at Arcane II.
    #[test]
    fn the_prizes_are_arwalds() {
        let t = |id: &str| Uuid::parse_str(id).unwrap();
        let first = hero_lines(prize(1).unwrap(), HeroWeapon::Claymore);
        assert_eq!(
            first.iter().map(|l| l.item_template_id).collect::<Vec<_>>(),
            [
                t(hh::CHAMPIONS_BREASTPLATE),
                t(hh::HEROS_HELM),
                t(hh::HEROS_CLAYMORE)
            ]
        );
        let second = hero_lines(prize(2).unwrap(), HeroWeapon::Knife);
        assert_eq!(
            second
                .iter()
                .map(|l| l.item_template_id)
                .collect::<Vec<_>>(),
            [t(hh::HEROS_HELM), t(hh::HEROS_KNIFE)]
        );
        let third = hero_lines(prize(3).unwrap(), HeroWeapon::Blade);
        assert_eq!(
            third.iter().map(|l| l.item_template_id).collect::<Vec<_>>(),
            [t(hh::HEROS_BLADE)]
        );
        for l in first.iter().chain(&second).chain(&third) {
            assert_eq!((l.quantity, l.arcane_tier), (1, Some(2)));
            assert!(l.enchanting.is_empty());
        }
        let sig: Vec<u64> = PRIZES.iter().map(|p| sigil_lines(p)[0].quantity).collect();
        assert_eq!(sig, [150, 100, 50]);
        assert_eq!(
            sigil_lines(&PRIZES[0])[0].item_template_id,
            blades_lib::economy::SIGIL
        );
        assert!(prize(4).is_none() && prize(0).is_none());
        // Packs of 1-3 pieces.
        for p in &PRIZES {
            for w in HeroWeapon::ALL {
                assert!((1..=3).contains(&hero_lines(p, w).len()));
            }
        }
    }

    /// Without a choice: the class used most; a tie is the Blade.
    #[test]
    fn the_default_weapon_is_the_class_used_most() {
        assert_eq!(default_weapon([5, 1, 0]), HeroWeapon::Knife);
        assert_eq!(default_weapon([0, 3, 1]), HeroWeapon::Blade);
        assert_eq!(default_weapon([1, 1, 4]), HeroWeapon::Claymore);
        assert_eq!(default_weapon([2, 2, 2]), HeroWeapon::Blade);
        assert_eq!(default_weapon([0, 0, 0]), HeroWeapon::Blade);
        assert_eq!(default_weapon([3, 0, 3]), HeroWeapon::Knife);
        for w in HeroWeapon::ALL {
            assert_eq!(HeroWeapon::parse(w.as_str()), Some(w));
        }
        assert_eq!(HeroWeapon::parse("sword"), None);
    }

    /// The Hero's items wait for the flag, for their day, and for the choice
    /// or its deadline.
    #[test]
    fn hero_items_are_held_until_flag_day_and_choice() {
        let close = 1_000_000;
        let deadline = close + CHOICE_WINDOW_SECS;
        let day = close + DAY_SECS;
        assert!(
            !hero_due(day, close, true, deadline, false),
            "flag off: held"
        );
        assert!(
            !hero_due(deadline + 99, close, false, deadline, false),
            "held, however late"
        );
        assert!(
            !hero_due(day - 1, close, true, deadline, true),
            "one pack a day"
        );
        assert!(hero_due(day, close, true, deadline, true));
        assert!(
            !hero_due(day, close, false, deadline, true),
            "waits for the choice"
        );
        assert!(
            hero_due(deadline, close, false, deadline, true),
            "default after 3 days"
        );
        assert!(choice_open(deadline - 1, deadline, false));
        assert!(!choice_open(deadline, deadline, false));
        assert!(!choice_open(close, deadline, true), "minted: locked");
    }

    /// Participation: a weapon per 5 counted fights, at most 3; 500 Gems from 5.
    #[test]
    fn participation_is_capped_at_three_weapons() {
        let e = first();
        let w: Vec<i64> = [0, 4, 5, 9, 10, 14, 15, 16, 40]
            .iter()
            .map(|f| participation_weapons(e, *f))
            .collect();
        assert_eq!(w, [0, 0, 1, 1, 2, 2, 3, 3, 3]);
        assert_eq!(participation_gems(e, 4), 0);
        assert_eq!(participation_gems(e, 5), 500);
        assert_eq!(participation_gems(e, 50), 500);
    }

    /// The listing: the next window and the last ones, newest first.
    #[test]
    fn the_listing_is_the_next_window_then_the_last_ones() {
        let e = first();
        let before = listed_events(e.opens_at_secs - 1, 8);
        assert_eq!(before.iter().map(|e| e.id).collect::<Vec<_>>(), [e.id]);
        let later = listed_events(e.opens_at_secs + 15 * 86_400, 8);
        // The first four windows, newest first.
        let mut first4: Vec<_> = arena_event::events()
            .iter()
            .filter(|e| e.prizes)
            .take(4)
            .map(|e| e.id)
            .collect();
        first4.reverse();
        assert_eq!(later.iter().map(|e| e.id).collect::<Vec<_>>(), first4);
        assert_eq!(event_view(e, e.opens_at_secs, false).status, "live");
        assert_eq!(event_view(e, e.closes_at_secs, false).status, "closed");
        assert_eq!(event_view(e, e.closes_at_secs, true).status, "final");
        assert_eq!(event_view(e, e.opens_at_secs - 1, false).status, "upcoming");
    }

    /// The public rows carry the prize, the choice and participation, and no
    /// account id.
    #[test]
    fn public_rows() {
        let e = first();
        let ranked = rank(vec![s("Ann", 16, 8), s("Bob", 4, 1)]);
        let mut choices = std::collections::HashMap::new();
        choices.insert(ranked[0].standing.user_id, HeroWeapon::Knife);
        let rows = row_views(e, &ranked, &choices);
        assert_eq!(rows[0].prize.as_ref().unwrap().weapon_choice, Some("knife"));
        assert_eq!(rows[0].participation_weapons, 3);
        assert_eq!(rows[0].gems, 500);
        assert_eq!(rows[0].win_pct, 50.0);
        assert_eq!(rows[1].prize.as_ref().unwrap().place, 2);
        assert_eq!(rows[1].participation_weapons, 0);
        let json = serde_json::to_string(&rows).unwrap();
        assert!(!json.contains(&ranked[0].standing.user_id.to_string()));
        assert!(json.contains("\"winPct\""));
    }

    async fn setup(conn: &mut AsyncPgConnection) {
        use diesel_async::SimpleAsyncConnection;
        conn.batch_execute(
            "CREATE TABLE users (id UUID PRIMARY KEY); \
             CREATE TABLE characters (id UUID PRIMARY KEY, user_id UUID NOT NULL, \
                 source_alt_uuid UUID);",
        )
        .await
        .unwrap();
        conn.batch_execute(include_str!(
            "../../../migrations/2026-10-16-000000-0000_add_arena_fight_gifts/up.sql"
        ))
        .await
        .unwrap();
        for ddl in TABLE_DDL {
            conn.batch_execute(ddl).await.unwrap();
        }
    }

    async fn exec(conn: &mut AsyncPgConnection, sql: &str) {
        diesel::sql_query(sql).execute(conn).await.unwrap();
    }

    #[derive(diesel::QueryableByName, Debug)]
    struct GiftRow {
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        milestone: i64,
        #[diesel(sql_type = diesel::sql_types::Jsonb)]
        item: serde_json::Value,
        #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::BigInt>)]
        available_from: Option<i64>,
        #[diesel(sql_type = diesel::sql_types::Uuid)]
        character_id: Uuid,
    }

    async fn gifts(conn: &mut AsyncPgConnection, user: Uuid) -> Vec<GiftRow> {
        diesel::sql_query(
            "SELECT milestone, item, available_from, character_id FROM arena_fight_gifts \
             WHERE user_id = $1 ORDER BY milestone DESC",
        )
        .bind::<diesel::sql_types::Uuid, _>(user)
        .load(conn)
        .await
        .unwrap()
    }

    /// Against Postgres: one whole Free for All — counting, the day-0 pack, the
    /// final board with a shared 2nd place, the Sigils, weapon choices, the
    /// held Hero's items and their release, the results bookkeeping.
    #[tokio::test]
    async fn a_free_for_all_against_postgres() {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
            eprintln!("SKIP: TEST_DATABASE_URL unset");
            return;
        };
        let mut conn = AsyncPgConnection::establish(&url).await.unwrap();
        conn.begin_test_transaction().await.unwrap();
        setup(&mut conn).await;
        let e = first();
        let mid = e.opens_at_secs + 600;

        // Players 1..=5 with characters 11..=15 and alts 21..=25; opponents
        // are 100 accounts (characters 1000+n -> users 500+n), so the
        // three-per-opponent cap never bites here.
        let u = |n: u128| Uuid::from_u128(n);
        for n in 1..=5u128 {
            exec(&mut conn, &format!("INSERT INTO users VALUES ('{}')", u(n))).await;
            exec(
                &mut conn,
                &format!(
                    "INSERT INTO characters VALUES ('{}', '{}', '{}')",
                    u(10 + n),
                    u(n),
                    u(20 + n)
                ),
            )
            .await;
        }
        for n in 0..100u128 {
            exec(
                &mut conn,
                &format!("INSERT INTO users VALUES ('{}')", u(500 + n)),
            )
            .await;
            exec(
                &mut conn,
                &format!(
                    "INSERT INTO characters VALUES ('{}', '{}', NULL)",
                    u(1000 + n),
                    u(500 + n)
                ),
            )
            .await;
        }
        // (player, name, fights, wins, weapon class)
        let plan: [(u128, &str, i64, i64, i16); 5] = [
            (1, "Ann", 16, 8, 3),
            (2, "Bob", 10, 6, 1),
            (3, "Cid", 10, 3, 2),
            (4, "Dee", 7, 7, 2),
            (5, "Eve", 3, 0, 1),
        ];
        let mut session = 0u128;
        let mut sigil = std::collections::HashMap::new();
        for (p, name, fights, wins, class) in plan {
            for i in 0..fights {
                session += 1;
                let fight = CountedFight {
                    user_id: u(p),
                    character_id: u(10 + p),
                    alt: Some(u(20 + p)),
                    opponent_character_id: Some(u(1000 + (session % 100))),
                    game_session_id: Some(u(90_000 + session)),
                    now_secs: mid,
                    won: i < wins,
                    weapon_class: Some(class),
                    name: name.into(),
                };
                let t = record_event_fight(&mut conn, e, &fight)
                    .await
                    .unwrap()
                    .unwrap();
                *sigil.entry(p).or_insert(0) += t.sigil;
            }
        }
        // Every counted fight paid the event Sigils from the first: 2 in
        // December (3 with December's own per-fight Sigil), 1 from January.
        let per = e.sigils_per_fight;
        assert_eq!(sigil[&1], 16 * per);
        assert_eq!(sigil[&5], 3 * per);

        // Ann: participation (500 Gems) + 3 weapons (the cap), all waiting for
        // the end of the window; Eve (3 fights): nothing.
        let ann = gifts(&mut conn, u(1)).await;
        assert_eq!(
            ann.iter().map(|g| g.milestone).collect::<Vec<_>>(),
            [
                e.milestone(0),
                e.milestone(1),
                e.milestone(2),
                e.milestone(3)
            ]
        );
        assert!(
            ann.iter()
                .all(|g| g.available_from == Some(e.closes_at_secs))
        );
        let lines = arena_event::gift_lines(&ann[0].item).unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(
            (lines[0].item_template_id, lines[0].quantity),
            (blades_lib::economy::GEMS, 500)
        );
        assert!(gifts(&mut conn, u(5)).await.is_empty());
        // Not offered before the window closed (the DB clock is before it).
        let pending = crate::arena::arena_fight_gift::pending_for_live_alt(&mut conn, u(11))
            .await
            .unwrap();
        assert!(pending.is_empty(), "held until the window closes");

        // Live board while open; no finalisation before the close.
        let (fin, live) = leaderboard(&mut conn, e).await.unwrap();
        assert!(!fin);
        assert_eq!(live[0].standing.name, "Ann");
        assert!(!finalize(&mut conn, e, e.closes_at_secs - 1).await.unwrap());

        let close = e.closes_at_secs;
        assert!(finalize(&mut conn, e, close + 30).await.unwrap());
        assert!(!finalize(&mut conn, e, close + 90).await.unwrap(), "once");
        let (fin, board) = leaderboard(&mut conn, e).await.unwrap();
        assert!(fin);
        assert_eq!(
            order(&board),
            [
                ("Ann", Some(1)),
                ("Bob", Some(2)),
                ("Cid", Some(2)),
                ("Dee", None),
                ("Eve", None)
            ]
        );
        assert_eq!(board[1].standing.wins, 6);

        // Sigil prizes minted at once (day 0, with the participation pack).
        let sig = |rows: &[GiftRow]| {
            rows.iter()
                .find(|g| g.milestone == e.milestone(PRIZE_SIGIL_SEQ))
                .map(|g| arena_event::gift_lines(&g.item).unwrap()[0].quantity)
        };
        assert_eq!(sig(&gifts(&mut conn, u(1)).await), Some(150));
        assert_eq!(sig(&gifts(&mut conn, u(2)).await), Some(100));
        assert_eq!(sig(&gifts(&mut conn, u(3)).await), Some(100), "shared 2nd");
        assert_eq!(sig(&gifts(&mut conn, u(4)).await), None);

        // Defaults: Ann fought Heavy, Bob Light.
        let prizes = prizes_of(&mut conn, u(1)).await.unwrap();
        assert_eq!(prizes[0].default_weapon, "claymore");
        assert_eq!(prizes[0].fights, 16);
        assert_eq!(prizes[0].character_id, u(11));
        assert_eq!(prizes[0].source_alt_uuid, Some(u(21)));
        assert_eq!(
            prizes_of(&mut conn, u(2)).await.unwrap()[0].default_weapon,
            "knife"
        );

        // Choices: Cid picks the Knife; Dee has no prize.
        let o = choose_weapon(&mut conn, e.id, u(3), HeroWeapon::Claymore, close + 60)
            .await
            .unwrap();
        assert!(matches!(o, ChoiceOutcome::Chosen(_)));
        let o = choose_weapon(&mut conn, e.id, u(3), HeroWeapon::Knife, close + 120)
            .await
            .unwrap();
        assert!(
            matches!(o, ChoiceOutcome::Chosen(_)),
            "a second choice replaces it"
        );
        assert_eq!(
            choose_weapon(&mut conn, e.id, u(4), HeroWeapon::Knife, close + 60)
                .await
                .unwrap(),
            ChoiceOutcome::NoPrize
        );

        // Held: the flag is off, or it is not yet a day.
        assert_eq!(
            mint_due_hero_items(&mut conn, close + DAY_SECS, false)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            mint_due_hero_items(&mut conn, close + 3600, true)
                .await
                .unwrap(),
            0
        );
        // Day 1, flag on: only Cid (who chose) gets his pack.
        assert_eq!(
            mint_due_hero_items(&mut conn, close + DAY_SECS, true)
                .await
                .unwrap(),
            1
        );
        let hero = |rows: Vec<GiftRow>| {
            rows.into_iter()
                .find(|g| g.milestone == e.milestone(PRIZE_HERO_SEQ))
                .map(|g| {
                    (
                        g.character_id,
                        arena_event::gift_lines(&g.item)
                            .unwrap()
                            .iter()
                            .map(|l| l.item_template_id)
                            .collect::<Vec<_>>(),
                    )
                })
        };
        let t = |id: &str| Uuid::parse_str(id).unwrap();
        assert_eq!(
            hero(gifts(&mut conn, u(3)).await),
            Some((u(13), vec![t(hh::HEROS_HELM), t(hh::HEROS_KNIFE)]))
        );
        assert_eq!(
            hero(gifts(&mut conn, u(1)).await),
            None,
            "Ann waits for the deadline"
        );
        // A minted prize cannot be re-chosen.
        assert_eq!(
            choose_weapon(
                &mut conn,
                e.id,
                u(3),
                HeroWeapon::Blade,
                close + DAY_SECS + 5
            )
            .await
            .unwrap(),
            ChoiceOutcome::Locked
        );
        // After the deadline: nobody can choose; the defaults go out.
        let deadline = close + CHOICE_WINDOW_SECS;
        assert_eq!(
            choose_weapon(&mut conn, e.id, u(1), HeroWeapon::Knife, deadline)
                .await
                .unwrap(),
            ChoiceOutcome::Locked
        );
        assert_eq!(
            mint_due_hero_items(&mut conn, deadline, true)
                .await
                .unwrap(),
            2
        );
        assert_eq!(
            mint_due_hero_items(&mut conn, deadline + 60, true)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            hero(gifts(&mut conn, u(1)).await),
            Some((
                u(11),
                vec![
                    t(hh::CHAMPIONS_BREASTPLATE),
                    t(hh::HEROS_HELM),
                    t(hh::HEROS_CLAYMORE)
                ]
            ))
        );
        assert_eq!(
            hero(gifts(&mut conn, u(2)).await).unwrap().1,
            vec![t(hh::HEROS_HELM), t(hh::HEROS_KNIFE)]
        );
        assert_eq!(
            prizes_of(&mut conn, u(1)).await.unwrap()[0]
                .weapon_choice
                .as_deref(),
            Some("claymore"),
            "the paid default is recorded"
        );

        // Results bookkeeping for the web's ticket.
        let unposted = unposted_results(&mut conn).await.unwrap();
        assert_eq!(unposted.iter().map(|e| e.id).collect::<Vec<_>>(), [e.id]);
        assert!(
            mark_posted(&mut conn, e.id, 999, close + 100)
                .await
                .unwrap()
        );
        assert!(
            !mark_posted(&mut conn, e.id, 1000, close + 200)
                .await
                .unwrap()
        );
        assert!(unposted_results(&mut conn).await.unwrap().is_empty());

        // tick() is idempotent over all of it.
        tick(&mut conn, deadline + 120, true).await.unwrap();
        assert_eq!(gifts(&mut conn, u(1)).await.len(), 6);
    }

    /// Against Postgres: a gift with `available_from` in the past is offered,
    /// one in the future is not.
    #[tokio::test]
    async fn available_from_gates_the_offer() {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
            eprintln!("SKIP: TEST_DATABASE_URL unset");
            return;
        };
        let mut conn = AsyncPgConnection::establish(&url).await.unwrap();
        conn.begin_test_transaction().await.unwrap();
        setup(&mut conn).await;
        let (user, ch) = (Uuid::from_u128(1), Uuid::from_u128(2));
        exec(&mut conn, &format!("INSERT INTO users VALUES ('{user}')")).await;
        exec(
            &mut conn,
            &format!("INSERT INTO characters VALUES ('{ch}', '{user}', NULL)"),
        )
        .await;
        let e = first();
        let now = arena_event::now_secs();
        for (seq, from) in [(1, Some(now - 10)), (2, Some(now + 86_400)), (3, None)] {
            insert_gift(
                &mut conn,
                e,
                seq,
                user,
                ch,
                None,
                &sigil_lines(&PRIZES[2]),
                now,
                from,
            )
            .await
            .unwrap()
            .unwrap();
        }
        let pending = crate::arena::arena_fight_gift::pending_for_live_alt(&mut conn, ch)
            .await
            .unwrap();
        let mut seqs: Vec<i64> = pending.iter().map(|g| g.event().unwrap().1).collect();
        seqs.sort();
        assert_eq!(seqs, [1, 3]);
    }

    /// Arwald (#731, 2026-12-15 20:55): the Champion's Breastplate needs at
    /// least 5 counted fights; the rest of 1st place, and 2nd and 3rd, have no
    /// minimum.
    #[test]
    fn the_breastplate_needs_five_counted_fights() {
        let first = prize(1).unwrap();
        assert!(!first.for_fights(4).breastplate);
        assert!(first.for_fights(5).breastplate);
        let short = first.for_fights(1);
        assert_eq!((short.helm, short.weapon, short.sigils), (true, true, 150));
        let t = |id: &str| Uuid::parse_str(id).unwrap();
        assert_eq!(
            hero_lines(&short, HeroWeapon::Blade)
                .iter()
                .map(|l| l.item_template_id)
                .collect::<Vec<_>>(),
            [t(hh::HEROS_HELM), t(hh::HEROS_BLADE)]
        );
        for place in [2, 3] {
            let p = prize(place).unwrap();
            assert_eq!(p.for_fights(1), *p, "no minimum for place {place}");
        }
        // The public row says what the prize really is.
        let e = first_event();
        let rows = row_views(e, &rank(vec![s("Ann", 3, 1)]), &Default::default());
        let pz = rows[0].prize.as_ref().unwrap();
        assert_eq!(
            (pz.place, pz.breastplate, pz.helm, pz.sigils),
            (1, false, true, 150)
        );
        let rows = row_views(e, &rank(vec![s("Ann", 5, 1)]), &Default::default());
        assert!(rows[0].prize.as_ref().unwrap().breastplate);
    }

    fn first_event() -> &'static ArenaEvent {
        first()
    }

    /// Against Postgres: a winner on 3 counted fights gets 1st place's Helm,
    /// weapon and 150 Sigils, but no Breastplate.
    #[tokio::test]
    async fn a_short_winner_gets_no_breastplate_against_postgres() {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
            eprintln!("SKIP: TEST_DATABASE_URL unset");
            return;
        };
        let mut conn = AsyncPgConnection::establish(&url).await.unwrap();
        conn.begin_test_transaction().await.unwrap();
        setup(&mut conn).await;
        let e = arena_event::events()
            .iter()
            .filter(|e| e.prizes)
            .nth(1)
            .unwrap();
        let u = |n: u128| Uuid::from_u128(n);
        for (id, user) in [(11u128, 1u128), (1001, 501), (1002, 502), (1003, 503)] {
            exec(
                &mut conn,
                &format!(
                    "INSERT INTO users VALUES ('{}') ON CONFLICT DO NOTHING",
                    u(user)
                ),
            )
            .await;
            exec(
                &mut conn,
                &format!(
                    "INSERT INTO characters VALUES ('{}', '{}', NULL)",
                    u(id),
                    u(user)
                ),
            )
            .await;
        }
        for i in 1..=3u128 {
            let fight = CountedFight {
                user_id: u(1),
                character_id: u(11),
                opponent_character_id: Some(u(1000 + i)),
                game_session_id: Some(u(70_000 + i)),
                now_secs: e.opens_at_secs + 60,
                won: true,
                weapon_class: Some(3),
                name: "Ann".into(),
                ..CountedFight::default()
            };
            record_event_fight(&mut conn, e, &fight)
                .await
                .unwrap()
                .unwrap();
        }
        assert!(finalize(&mut conn, e, e.closes_at_secs).await.unwrap());
        let p = &prizes_of(&mut conn, u(1)).await.unwrap()[0];
        assert_eq!((p.place, p.fights), (1, 3));
        let deadline = e.closes_at_secs + CHOICE_WINDOW_SECS;
        assert_eq!(
            mint_due_hero_items(&mut conn, deadline, true)
                .await
                .unwrap(),
            1
        );
        let rows = gifts(&mut conn, u(1)).await;
        let lines = |seq: i64| {
            rows.iter()
                .find(|g| g.milestone == e.milestone(seq))
                .map(|g| arena_event::gift_lines(&g.item).unwrap())
                .unwrap()
        };
        let t = |id: &str| Uuid::parse_str(id).unwrap();
        assert_eq!(
            lines(PRIZE_HERO_SEQ)
                .iter()
                .map(|l| l.item_template_id)
                .collect::<Vec<_>>(),
            [t(hh::HEROS_HELM), t(hh::HEROS_CLAYMORE)]
        );
        assert_eq!(lines(PRIZE_SIGIL_SEQ)[0].quantity, 150);
    }
}
