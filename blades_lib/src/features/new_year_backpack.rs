//! The New Year's gift of 2027: every backpack holds 500 items until the end
//! of season 5, *Nyold: Annus Primus* (owner, 2026-12-26: "temporarily extend
//! load max to 500 for all users … so hoarders can temper their new gear").
//!
//! # How a backpack grows without a database write
//!
//! The backpack limit is the client's (`InventoryData` in the `common`
//! bundle): `40 + _capacity` of the highest row whose `_level` is at or below
//! the character's `inventoryLevel`. Production's pack has rows 1-11 (10..110,
//! so 150 at the top). The New Year pack adds one row,
//! [`NEW_YEAR_INVENTORY_LEVEL`] = 12 with `_capacity` 460, priced at two billion
//! gems so it can never be bought. That row is inert for every character below
//! level 12, so the pack can stay installed after the window.
//!
//! During [`WINDOW_FROM_SECS`, `WINDOW_UNTIL_SECS`) the server SERVES every
//! character's `inventoryLevel` as 12 ([`served_inventory_level`]). It never
//! stores it: the rewrite happens on the response bytes on their way out
//! (`server/src/new_year_backpack.rs`), so no handler, save path or admin tool
//! can write the 12 back, and a bought tier survives the window untouched.
//!
//! Outside the window nothing is rewritten: the response bytes are exactly
//! what they were before this feature, and the rewrite costs nothing.
//!
//! # Gift payouts agree with the client
//!
//! [`crate::features::gift_capacity::backpack_capacity`] takes the same clock
//! and gives the same number, so gift gear held back "down to 3 free slots" is
//! measured against 500 during the window, not 150.

use crate::features::character_ops::MAX_INVENTORY_LEVEL;

/// The window opens at New Year: 2027-01-01 00:00:00 UTC.
pub const WINDOW_FROM_SECS: i64 = 1_798_761_600;

/// …and closes when season 5, *Nyold: Annus Primus*, ends: 2027-02-01
/// 07:00:00 UTC (`arena_seasons.ends_at` of season
/// `0c9cca63-a088-4df0-98f8-c178d3c15f8c`). Exclusive.
pub const WINDOW_UNTIL_SECS: i64 = 1_801_465_200;

/// From here the banner warns that the window is about to close: three days
/// before the end, 2027-01-29 07:00 UTC.
pub const LAST_DAYS_FROM_SECS: i64 = WINDOW_UNTIL_SECS - 3 * 86_400;

/// The inventory level the New Year pack adds and every character is served
/// during the window. One above the top purchasable tier.
pub const NEW_YEAR_INVENTORY_LEVEL: u16 = 12;

/// The New Year row's `_capacity`: extra slots on top of the 40 base.
pub const NEW_YEAR_LEVEL_CAPACITY: u64 = 460;

/// What the backpack holds during the window, before the Load Bearer perk
/// (which the client adds on top, so a perk holder gets 500 + its bonus).
pub const NEW_YEAR_BACKPACK_SLOTS: u64 = 500;

const _: () = assert!(NEW_YEAR_INVENTORY_LEVEL > MAX_INVENTORY_LEVEL);
const _: () = assert!(
    crate::features::gift_capacity::BASE_BACKPACK_SLOTS + NEW_YEAR_LEVEL_CAPACITY
        == NEW_YEAR_BACKPACK_SLOTS
);

/// Whether the New Year backpack is in force at `now` (unix seconds).
pub fn in_window(now: i64) -> bool {
    (WINDOW_FROM_SECS..WINDOW_UNTIL_SECS).contains(&now)
}

/// The `inventoryLevel` a client is shown for a character whose stored level
/// is `stored`, at `now`.
///
/// In the window: the New Year level, or the stored one if that is ever higher
/// (the overlay never lowers anybody). Outside: the stored level, untouched.
pub fn served_inventory_level(stored: u16, now: i64) -> u16 {
    if in_window(now) {
        stored.max(NEW_YEAR_INVENTORY_LEVEL)
    } else {
        stored
    }
}

/// Extra backpack slots (on top of the 40 base) of a SERVED inventory level, as
/// the client's `InventoryData` rows give them: 10 a tier up to the top
/// purchasable one, 460 for the New Year row.
pub fn level_capacity(served_level: u16) -> u64 {
    if served_level >= NEW_YEAR_INVENTORY_LEVEL {
        NEW_YEAR_LEVEL_CAPACITY
    } else {
        crate::features::gift_capacity::SLOTS_PER_BACKPACK_TIER
            * u64::from(served_level.min(MAX_INVENTORY_LEVEL))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_is_new_year_to_the_end_of_season_five() {
        assert!(!in_window(WINDOW_FROM_SECS - 1), "31 Dec 23:59:59");
        assert!(in_window(WINDOW_FROM_SECS), "1 Jan 00:00:00");
        assert!(in_window(WINDOW_UNTIL_SECS - 1), "1 Feb 06:59:59");
        assert!(
            !in_window(WINDOW_UNTIL_SECS),
            "1 Feb 07:00:00, season 5 over"
        );
        assert_eq!(LAST_DAYS_FROM_SECS, 1_801_206_000, "29 Jan 07:00 UTC");
    }

    #[test]
    fn everybody_is_served_the_new_year_level_in_the_window() {
        let now = WINDOW_FROM_SECS + 86_400;
        for stored in 0..=MAX_INVENTORY_LEVEL {
            assert_eq!(
                served_inventory_level(stored, now),
                NEW_YEAR_INVENTORY_LEVEL
            );
        }
        // never lowers: a level above the New Year one is kept
        assert_eq!(served_inventory_level(40, now), 40);
    }

    #[test]
    fn outside_the_window_the_stored_level_is_served() {
        for now in [WINDOW_FROM_SECS - 1, WINDOW_UNTIL_SECS, 0] {
            for stored in 0..=40 {
                assert_eq!(served_inventory_level(stored, now), stored);
            }
        }
    }

    #[test]
    fn the_new_year_row_makes_five_hundred() {
        assert_eq!(40 + level_capacity(NEW_YEAR_INVENTORY_LEVEL), 500);
        assert_eq!(40 + level_capacity(11), 150);
        assert_eq!(40 + level_capacity(8), 120);
        assert_eq!(level_capacity(0), 0);
    }
}
