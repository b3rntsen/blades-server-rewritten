//! Reviving after death inside a dungeon or an Abyss run.
//!
//! The client reports only *that* the player revived; the server charges for it.
//! Every one of the 94 captured `revive` actions (80 in `/dungeons/current/update`,
//! 14 in `/abysses/current/update`) comes back with exactly one stackable in the
//! inventory diff — the Scroll of Revival — at its new count. The client never sends
//! an `item_consumed` for the scroll.
//!
//! The price rises with the number of revives already used in the same run. Two
//! independent sources agree on the ladder:
//!
//! * **The APK.** `MiscGameplayConstants._consecutiveRevive` is a list of ten
//!   entries, each with a `_reviveItemCostList` naming the scroll and a quantity:
//!   1, 2, 4, 4, 4, 4, 4, 4, 4, 4.
//! * **The captures.** Scroll-count deltas across consecutive revives in one run:
//!   13 observations of 1 at the first revive, 17 of 2 at the second, and 7, 2 and 1
//!   of 4 at the third, fourth and fifth.
//!
//! Each entry also carries `_playerStats` of 1.0/1.0/1.0 — a revive restores full
//! health, stamina and magicka. The server tracks none of those mid-dungeon, so that
//! half of the constant is the client's to apply.
//!
//! ## Short of scrolls: gems, or a refusal
//!
//! The client prices a revive in `GameOverController.GetRevivalCost` (RVA 0x1B17F98):
//! the rung's scroll cost, and if the player holds fewer scrolls than that, every
//! scroll they DO hold plus `IngredientValueTable.GetGemCostForIngredient(scroll,
//! missing)` gems (25 per scroll). `TryRevive` (0x1B18194) then sends `DoRevive(
//! gemsPayment = gemsCost > 0)` — so `gemsPayment: true` means exactly "short of
//! scrolls, the rest in gems", and the client never sends a revive it cannot afford.
//! [`pay_revive`] charges the same split, through the same table crafting and town
//! upgrades already use ([`crate::economy::missing_resources`]).
//!
//! Every captured revive (94 of 94) was `gemsPayment: false` and affordable, so what
//! retail ANSWERED a revive it could not charge is not in the captures. The refusals
//! below are the closest rows of the client's `HttpErrorsHandling` table, all
//! `ShowMessage` + `SoftResync` — inferred, not observed:
//!
//! * past the tenth revive → `110_1001 REACHED_MAX_REVIVES`, the DUNGEON row written
//!   for exactly this;
//! * not enough scrolls (no gems offered) → `112_102 INVALID_RESULTING_COUNT`
//!   ("Resulting item count would be invalid") — the inventory service's refusal,
//!   which retail did pass straight through a game route (`112_900` on `/quest`,
//!   2026-06-07 snapshot);
//! * not enough gems for the shortfall → `6_101 INVALID_RESULTING_WALLET_BALANCE`.
//!
//! In every case nothing is charged and the revive does not count.

use uuid::Uuid;

use crate::economy::{self, EconomyError, GEMS};
use crate::user_data::{CompleteInventory, CompleteWallet, InventoryChangeTracker};

/// `05a7d501-f096-41e9-8443-fd6a090d8425` — "Scroll of Revival"
/// (`Items.Name.ReviveScroll`), the only tender in every `_reviveItemCostList`.
pub const REVIVE_SCROLL_TEMPLATE: Uuid = Uuid::from_u128(0x05a7_d501_f096_41e9_8443_fd6a_090d_8425);

/// Scrolls charged for the 1st, 2nd, … revive of a run, from
/// `MiscGameplayConstants._consecutiveRevive`.
const CONSECUTIVE_REVIVE_SCROLL_COST: [u64; 10] = [1, 2, 4, 4, 4, 4, 4, 4, 4, 4];

/// Scrolls owed for the revive that follows `revives_already_used` in this run.
///
/// Past the tenth the APK has no entry — `MiscGameplayConstants.REVIVE_UNAVAILABLE`
/// is what the client resolves, and it stops offering the button. [`pay_revive`]
/// refuses an 11th revive outright (`110_1001`); this still prices the last rung
/// rather than zero, so no caller can read "free" off it.
pub fn scroll_cost(revives_already_used: u64) -> u64 {
    let index = usize::try_from(revives_already_used).unwrap_or(usize::MAX);
    CONSECUTIVE_REVIVE_SCROLL_COST
        .get(index)
        .copied()
        .unwrap_or(CONSECUTIVE_REVIVE_SCROLL_COST[CONSECUTIVE_REVIVE_SCROLL_COST.len() - 1])
}

/// Revives a run allows: the length of `_consecutiveRevive`. The client resolves
/// `REVIVE_UNAVAILABLE` past it and stops offering the button.
pub const MAX_REVIVES: u64 = CONSECUTIVE_REVIVE_SCROLL_COST.len() as u64;

/// What one revive took.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RevivePaid {
    pub scrolls: u64,
    pub gems: u64,
}

/// Why a revive was refused. Nothing was charged. See the module doc for the
/// retail error row each maps to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviveRefusal {
    /// The run has already used [`MAX_REVIVES`] — `110_1001`.
    ReachedMaxRevives,
    /// `gemsPayment: false` and fewer scrolls than the rung costs — `112_102`.
    NotEnoughScrolls { needed: u64, have: u64 },
    /// `gemsPayment: true` and fewer gems than the missing scrolls cost — `6_101`.
    NotEnoughGems { needed: u64, have: u64 },
}

/// Charge the revive that follows `revives_already_used` in this run, ALL OR NOTHING.
///
/// `gems_payment: false` takes the rung's scrolls; `true` takes the scrolls held (up
/// to the rung) and bills the rest at the client's gem price. On a refusal the
/// wallet, backpack and `tracker` are exactly as they were. Does not bump
/// `backpackVersion` — the handlers bump once per request.
pub fn pay_revive(
    revives_already_used: u64,
    gems_payment: bool,
    wallet: &mut CompleteWallet,
    inventory: &mut CompleteInventory,
    tracker: &mut InventoryChangeTracker,
) -> Result<RevivePaid, ReviveRefusal> {
    if revives_already_used >= MAX_REVIVES {
        return Err(ReviveRefusal::ReachedMaxRevives);
    }
    let cost = scroll_cost(revives_already_used);
    let have = inventory
        .backpack
        .stackable_items
        .count(REVIVE_SCROLL_TEMPLATE);
    if !gems_payment {
        economy::consume_stackable(inventory, REVIVE_SCROLL_TEMPLATE, cost, tracker)
            .map_err(|_| ReviveRefusal::NotEnoughScrolls { needed: cost, have })?;
        return Ok(RevivePaid {
            scrolls: cost,
            gems: 0,
        });
    }
    let gems = economy::missing_resources::pay_inputs_with_gems(
        &[(REVIVE_SCROLL_TEMPLATE, cost)],
        wallet,
        inventory,
        tracker,
    )
    .map_err(|error| match error {
        EconomyError::InsufficientFunds {
            currency: GEMS,
            needed,
            have,
        } => ReviveRefusal::NotEnoughGems { needed, have },
        // The scroll has a gem price, so the only other failure is a table that
        // lost it: the player is then simply short of scrolls.
        _ => ReviveRefusal::NotEnoughScrolls { needed: cost, have },
    })?;
    Ok(RevivePaid {
        scrolls: have.min(cost),
        gems,
    })
}

/// Charge a batch of revives in order — the first follows `revives_already_used`,
/// each next one a rung higher — ALL OR NOTHING across the batch: if any is
/// refused, none is charged. Returns the total taken.
pub fn pay_revives(
    revives_already_used: u64,
    gems_payments: &[bool],
    wallet: &mut CompleteWallet,
    inventory: &mut CompleteInventory,
    tracker: &mut InventoryChangeTracker,
) -> Result<RevivePaid, ReviveRefusal> {
    if gems_payments.is_empty() {
        return Ok(RevivePaid::default());
    }
    let (mut w, mut inv, mut t) = (wallet.clone(), inventory.clone(), tracker.clone());
    let mut total = RevivePaid::default();
    for (i, &gems_payment) in gems_payments.iter().enumerate() {
        let paid = pay_revive(
            revives_already_used + i as u64,
            gems_payment,
            &mut w,
            &mut inv,
            &mut t,
        )?;
        total.scrolls += paid.scrolls;
        total.gems += paid.gems;
    }
    (*wallet, *inventory, *tracker) = (w, inv, t);
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::user_data::{Backpack, Loadout, Treasury};

    fn holding(scrolls: u64, gems: u64) -> (CompleteWallet, CompleteInventory) {
        let mut inv = CompleteInventory {
            backpack: Backpack::default(),
            loadout: Loadout::default(),
            treasury: Treasury::default(),
            overflow_treasury: Treasury::default(),
            backpack_version: 1,
            treasury_version: 0,
        };
        if scrolls > 0 {
            inv.backpack
                .stackable_items
                .add(REVIVE_SCROLL_TEMPLATE, scrolls);
        }
        let mut wallet = CompleteWallet::default();
        wallet.credit(GEMS, gems);
        (wallet, inv)
    }

    fn scrolls(inv: &CompleteInventory) -> u64 {
        inv.backpack.stackable_items.count(REVIVE_SCROLL_TEMPLATE)
    }

    /// Control: enough scrolls → each rung takes its price, no gems.
    #[test]
    fn enough_scrolls_pays_each_rung_in_scrolls() {
        let (mut w, mut inv) = holding(10, 500);
        let mut t = InventoryChangeTracker::default();
        let paid: Vec<RevivePaid> = (0..3)
            .map(|n| pay_revive(n, false, &mut w, &mut inv, &mut t).unwrap())
            .collect();
        assert_eq!(
            paid.iter().map(|p| p.scrolls).collect::<Vec<_>>(),
            vec![1, 2, 4]
        );
        assert_eq!(scrolls(&inv), 3);
        assert_eq!(w.balance(GEMS), 500, "a scroll revive costs no gems");
    }

    /// Short of scrolls without gems: refused, nothing taken.
    #[test]
    fn short_of_scrolls_is_refused_and_takes_nothing() {
        let (mut w, mut inv) = holding(3, 500);
        let mut t = InventoryChangeTracker::default();
        assert_eq!(
            pay_revive(2, false, &mut w, &mut inv, &mut t),
            Err(ReviveRefusal::NotEnoughScrolls { needed: 4, have: 3 })
        );
        assert_eq!(scrolls(&inv), 3);
        assert_eq!(w.balance(GEMS), 500);
        assert!(t.modified_backpack.stackable_items.is_empty());
    }

    /// `gemsPayment: true` is the client's split: the scrolls held, plus 25 gems per
    /// missing scroll (`IngredientValueTable`).
    #[test]
    fn gems_buy_only_the_missing_scrolls() {
        let (mut w, mut inv) = holding(1, 500);
        let mut t = InventoryChangeTracker::default();
        assert_eq!(
            pay_revive(2, true, &mut w, &mut inv, &mut t),
            Ok(RevivePaid {
                scrolls: 1,
                gems: 75
            })
        );
        assert_eq!(scrolls(&inv), 0);
        assert_eq!(w.balance(GEMS), 425);

        // No scrolls at all: the whole rung in gems.
        let (mut w, mut inv) = holding(0, 500);
        assert_eq!(
            pay_revive(0, true, &mut w, &mut inv, &mut t),
            Ok(RevivePaid {
                scrolls: 0,
                gems: 25
            })
        );
        assert_eq!(w.balance(GEMS), 475);
    }

    /// Not enough gems for the shortfall: refused, the held scrolls stay too.
    #[test]
    fn short_of_gems_is_refused_and_takes_nothing() {
        let (mut w, mut inv) = holding(1, 74);
        let mut t = InventoryChangeTracker::default();
        assert_eq!(
            pay_revive(2, true, &mut w, &mut inv, &mut t),
            Err(ReviveRefusal::NotEnoughGems {
                needed: 75,
                have: 74
            })
        );
        assert_eq!(scrolls(&inv), 1);
        assert_eq!(w.balance(GEMS), 74);
    }

    /// The eleventh revive is refused even when it could be paid.
    #[test]
    fn past_the_tenth_revive_is_refused() {
        let (mut w, mut inv) = holding(100, 1000);
        let mut t = InventoryChangeTracker::default();
        assert!(pay_revive(MAX_REVIVES - 1, false, &mut w, &mut inv, &mut t).is_ok());
        assert_eq!(
            pay_revive(MAX_REVIVES, false, &mut w, &mut inv, &mut t),
            Err(ReviveRefusal::ReachedMaxRevives)
        );
        assert_eq!(scrolls(&inv), 96);
    }

    /// A batch is all or nothing: the second revive's refusal un-charges the first.
    #[test]
    fn a_batch_refused_anywhere_charges_nothing() {
        let (mut w, mut inv) = holding(2, 0);
        let mut t = InventoryChangeTracker::default();
        assert_eq!(
            pay_revives(0, &[false, false], &mut w, &mut inv, &mut t),
            Err(ReviveRefusal::NotEnoughScrolls { needed: 2, have: 1 })
        );
        assert_eq!(scrolls(&inv), 2);
        assert!(t.modified_backpack.stackable_items.is_empty());
        // Control: three scrolls pay both rungs.
        let (mut w, mut inv) = holding(3, 0);
        assert_eq!(
            pay_revives(0, &[false, false], &mut w, &mut inv, &mut t),
            Ok(RevivePaid {
                scrolls: 3,
                gems: 0
            })
        );
        assert_eq!(scrolls(&inv), 0);
    }

    /// The ladder as the APK stores it, and as the capture deltas measured it.
    #[test]
    fn ladder_matches_the_apk() {
        let charged: Vec<u64> = (0..10).map(scroll_cost).collect();
        assert_eq!(charged, vec![1, 2, 4, 4, 4, 4, 4, 4, 4, 4]);
    }

    /// An 11th revive is not free just because the constant ran out.
    #[test]
    fn past_the_last_rung_keeps_charging() {
        assert_eq!(scroll_cost(10), 4);
        assert_eq!(scroll_cost(9_999), 4);
        assert_eq!(scroll_cost(u64::MAX), 4);
    }

    /// Guards the template id against a typo: it is the one the captures show being
    /// decremented, and a wrong one would silently charge nothing.
    #[test]
    fn scroll_template_is_the_captured_one() {
        assert_eq!(
            REVIVE_SCROLL_TEMPLATE.to_string(),
            "05a7d501-f096-41e9-8443-fd6a090d8425"
        );
    }
}
