//! Per-character **server-managed** state that the captured character JSON does not
//! model: which gifts a player has claimed, when they last collected the daily
//! reward, active craft jobs, the current abyss run, generated challenge sets, etc.
//!
//! Persisted in the `characters.server_state` JSONB column (added by the
//! `add_server_state` migration) and never sent to the client — it backs the
//! server's own bookkeeping so flows stay economically coherent (e.g. the daily
//! reward can't be re-collected for infinite gold). Every field is `#[serde(default)]`
//! so an empty `{}` (or a row that predates a new field) deserializes cleanly.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::features::challenges::ChallengeState;
use crate::features::daily_reward::DailyRewardState;
use crate::features::merchant::MerchantWindow;
use crate::user_data::{EnemyIndex, EnemyStatus};

/// One floor entry in an active abyss run. Mirrors the client wire shape exactly so
/// the server can reconstruct the full `abyss.slices` list on `/current` and `/start`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AbyssSliceEntry {
    pub dungeon_settings_id: Uuid,
    pub difficulty_level: u32,
    pub hardcore: bool,
    pub slice_index: u32,
    pub floor_index: u32,
    pub completed: bool,
    pub enemy_killed: bool,
}

/// Server-tracked state for an in-progress abyss run. Stored in
/// `server_state.abyss`; cleared on `/end`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AbyssRun {
    /// The full pre-generated slice list (floors 1–N), faithfully matching prod.
    pub slices: Vec<AbyssSliceEntry>,
    /// Number of revives used so far.
    pub revive_count: u32,
    /// Player level at run start (used for difficulty/XP scaling).
    pub initial_player_level: u32,
    /// The CHARACTER level at run start: the band the run's bonus corpse
    /// materials are drawn from (#383). Fixed for the run, so the floor data
    /// served and the loot paid at `/update` agree. 0 on a run started before
    /// #383; `/update` fills it in.
    #[serde(default)]
    pub character_level: u32,
    /// Pseudo-random seed for client-side generation.
    pub seed: i64,
    /// Cumulative score (enemy kills count toward future reward thresholds).
    pub score: f64,
    pub algorithm_version: u32,
    pub version: u32,
    /// Index of the current active floor (0-based into `slices`).
    pub current_floor_index: usize,
    /// Server-validated enemies killed during this run, keyed by floor and the
    /// three-part generated-enemy identity. Kept out of the client wire shape;
    /// this is only the replay/ownership proof for corpse loot.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub killed_enemies: BTreeSet<String>,
    /// Corpse-loot identities already paid during this run. Taking the entry
    /// before granting makes a retried update idempotent.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub collected_enemy_loot: BTreeSet<String>,
    /// Score-gauge rungs (`abyssFutureRewards` scores) already paid this run.
    /// Recorded before the grant so a retried `/update` cannot pay a rung twice;
    /// a new run starts empty, as retail's gauge restarts at rung 35 every run.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub granted_future_rewards: BTreeSet<u32>,
    /// `initial_player_level` is the Effective Player Level the client's own
    /// analytics reported (`gear_rating`), not the server's estimate. The server
    /// then scores kills exactly as the client does instead of trailing it by a
    /// safety margin (#8). False on a run started before this field existed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub client_epl_reported: bool,
    /// The CURRENT floor's server-validated kills, in retail's `enemyStatus` shape
    /// (`"<spawnGroupId>-<spawnerIndex>-<enemyIndex>": {spawnGroupId, xpReward, killed,
    /// time, loot}`), served by `abysses/current` for a live run. Retail sent it in 10
    /// of 22 captured live runs: exactly those whose current floor had a kill. Cleared
    /// when the floor advances. A run stored before this field has none; `/current`
    /// rebuilds what it can from `killed_enemies`.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub enemy_status: HashMap<EnemyIndex, EnemyStatus>,
}

/// One drawn double-Ravage pity point (tracker #645): the pair is forced on enchant
/// number `at` in a row without it, and `draws` is how many points this class has
/// drawn so far (the seed's nonce, so each re-draw is a fresh, reproducible value).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EnchantPityDraw {
    pub at: u32,
    pub draws: u32,
}

/// An in-progress craft job, persisted in `server_state.craft_jobs`. Created by
/// `POST /crafts`, consumed (and results granted) by `POST /crafts/{id}/finish`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CraftJob {
    pub id: Uuid,
    pub recipe_id: Uuid,
    pub building_id: Uuid,
    pub crafting_type_id: Uuid,
    /// Unix milliseconds when the job completes (now + durationMs at creation time).
    pub completed_at_ms: i64,
    /// Verbatim `results` from the recipe (items or stackableItems) — re-expanded on finish.
    pub results: Value,
    /// The `batchSize` the client asked for, when it differs from what `results`
    /// implies (tracker #645: a brew of 5 potions yields 20, and the client must still
    /// be told the batch of 5 it started). Absent = derive it from `results`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_size: Option<u32>,
}

impl CraftJob {
    /// The item templates this job hands back on collect: its instanced
    /// `results.items[].itemTemplateId`. A temper or enchant holds the player's own
    /// item here while it is in the smithy, so for the artifact rule (#705) the item
    /// is still theirs and still held.
    pub fn item_templates(&self) -> impl Iterator<Item = Uuid> + '_ {
        self.results
            .get("items")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|item| item.get("itemTemplateId")?.as_str()?.parse().ok())
    }
}

impl ServerState {
    /// Every item template sitting in one of this character's craft jobs.
    pub fn crafting_item_templates(&self) -> std::collections::HashSet<Uuid> {
        self.craft_jobs.iter().flat_map(CraftJob::item_templates).collect()
    }
}

/// Reversible audit trail for support-initiated current-character renames.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CharacterRenameAuditEntry {
    pub previous_name: String,
    pub new_name: String,
    pub renamed_at_secs: i64,
    /// Set by a rename the player's limit does not apply to (an admin's, or the
    /// website re-applying a name already chosen). Such an entry does not start
    /// the player's rename cooldown. Entries written before the field load as
    /// `false`, so renames from before the limit count (tracker #527).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub exempt: bool,
}

/// One arena trophy-track town gift (HauDrauf, #625): earned by reaching a
/// 500-cup step above 2500 in a season.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArenaTrophyGift {
    /// The 500-cup step that earned it (3000, 3500, ... 10000).
    pub threshold: i64,
    /// The arena season it was earned in.
    pub season_id: Uuid,
    /// Unix seconds when it was earned.
    pub created_at: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ServerState {
    /// How many times each global gift has been claimed (`globalGiftId` -> count).
    pub gift_claims: HashMap<Uuid, u64>,
    /// How many times each global-shop product has been bought
    /// (`globalShopProductId` -> count), surfaced by `GET /globalshops/current`.
    pub global_shop_purchases: HashMap<Uuid, u64>,
    /// How many times each global-shop offer tracking id has been bought, keyed by
    /// the offer's full `purchaseTrackingId`.
    ///
    /// Separate from [`Self::global_shop_purchases`] because the two count
    /// different things and cannot share a key. That one is a LIFETIME total per
    /// product and backs `maxPurchases`; this one backs the `maxPurchaseLimits`
    /// entries the client checks for sold-out display. Retail returned both the
    /// bare override tracking id and the timestamped window tracking id when an
    /// offer had both.
    ///
    /// For timestamped keys, keying by the whole tracking id is what makes the
    /// reset free: the rotation shifts that embedded timestamp, so a new window is
    /// a new key and the count starts at zero without any expiry logic. Enforcing
    /// a per-window cap against the lifetime counter instead would bar the offer
    /// for ever after its first window — the bug that locked a player out of an
    /// event permanently.
    #[serde(default)]
    pub global_shop_window_purchases: HashMap<String, u64>,
    /// Active challenge set + rotation cursor + season points.
    pub challenges: ChallengeState,
    /// Last 24h period the daily login reward was collected.
    pub daily_reward: DailyRewardState,
    /// Active craft jobs (smithy/alchemy). Created by `POST /crafts`, finished by
    /// `POST /crafts/{id}/finish`. `#[serde(default)]` ensures old rows without this
    /// field deserialize cleanly as an empty list.
    #[serde(default)]
    pub craft_jobs: Vec<CraftJob>,
    /// Active abyss run, if any. `None` means no run in progress. Set by `/start`,
    /// updated by `/update`, cleared by `/end`.
    #[serde(default)]
    pub abyss: Option<AbyssRun>,
    /// Town-merchant state per shop (building instance) id: the rolled 10-hour
    /// catalog, the merchant's gold budget for that window, what the player has
    /// bought from it, and live buyback slots. Without this a merchant had no money
    /// at all and its stock re-rolled off the wall clock instead of from the
    /// player's first visit (tracker #30). `#[serde(default)]` so rows written
    /// before this field deserialize as an empty map.
    ///
    /// Only this character's OWN merchants live here. A visitor to this town reads
    /// the catalog from here (and rolls it here when it has expired, report #364),
    /// but books their sales in their own [`Self::visited_shops`], never here.
    #[serde(default)]
    pub shops: HashMap<Uuid, MerchantWindow>,
    /// This character's own window on a merchant in SOMEONE ELSE's town, keyed by
    /// `"{ownerCharacterId}:{shopId}"` (see `shop::visited_shop_key` in the server).
    ///
    /// The catalog in it is a copy of the owner's current one, so every visitor sees
    /// the same wares (report #364); the sales and revenue are this visitor's own
    /// (report #316): of 498 captured first opens of a visited shop by 9 visitors
    /// across 67 owners, none showed any sale or revenue but the visitor's own.
    /// Keeping the ledger on the owner's row let one guildmate buy the shop empty
    /// for everyone. The ledger is dropped once the owner's catalog moves on. Rows
    /// written before this field load empty.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub visited_shops: HashMap<String, MerchantWindow>,
    /// How many times each event-quest INSTANCE has been completed, keyed by the
    /// per-character instance quest id.
    ///
    /// RETIRED — no longer read or written. It was a second event-completion counter
    /// beside the server's `event_completions` table, advanced by `/complete` while
    /// the dungeon exit advanced the table, so a first completion paid twice. The
    /// table is the one counter now. Kept only so stored rows that carry it still
    /// deserialize (`#[serde(default)]` covers rows written before it existed).
    #[serde(default)]
    pub event_quest_completions: HashMap<Uuid, u32>,
    /// Arena trophy thresholds whose fixed promotion-loot entries have been
    /// granted. This is server-only idempotency state: the client-visible high-
    /// water mark says a rung was crossed, but cannot prove its loot persisted.
    /// Existing rows deserialize to an empty set.
    #[serde(default)]
    pub arena_promotion_loot_grants: BTreeSet<i64>,
    /// Individually repaired promotion items, keyed by
    /// `seasonUuid:trophyThreshold:itemTemplateUuid`. Normal match persistence
    /// grants a whole rung atomically and records the threshold above; this finer
    /// key lets an operator repair every member of a multi-item bundle without
    /// the first item suppressing the rest.
    #[serde(default)]
    pub arena_promotion_item_repairs: BTreeSet<String>,
    /// Town gifts earned on the arena trophy track above 2500 (HauDrauf, #625):
    /// one per 500-cup step, keyed by its `globalGiftId`. A gift is claimed when
    /// its id is in `gift_claims`. Not cleared at a season rollover, so a gift
    /// earned late in a season can still be claimed in the next.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub arena_trophy_gifts: BTreeMap<Uuid, ArenaTrophyGift>,
    /// Number of chests already emitted by the Arena's eight-round-win meter.
    /// This is deliberately season-independent: the shipped PvP chest cycle keeps
    /// its position when a season rolls over. Existing rows default to the start of
    /// the cycle and are backfilled from the bounded `arena_match_results` audit.
    #[serde(default)]
    pub arena_chests_earned: u64,
    /// Last time each exact `AdditionalChestRule` from the shipped PvP cycle fired.
    /// The two Elder rules have distinct UIDs and therefore distinct one-day repeat
    /// limits; merging them would incorrectly suppress the second Elder in a fast
    /// cycle. The Legendary rule repeats after one week.
    #[serde(default)]
    pub arena_last_elder_one_chest_at_secs: i64,
    #[serde(default)]
    pub arena_last_elder_two_chest_at_secs: i64,
    #[serde(default)]
    pub arena_last_legendary_chest_at_secs: i64,
    /// The `gameSessionId` of the last arena fight this character was credited
    /// the December 2026 Sigil-per-fight for (tracker #499). Server-only
    /// idempotency state: the same fight reaching the writer again credits
    /// nothing. Rows written before the field load `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arena_last_sigil_fight: Option<Uuid>,
    /// Previous names for support-driven live-character renames.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub current_character_renames: Vec<CharacterRenameAuditEntry>,
    /// Set once the town has had the one-time building-site backfill (tracker
    /// #287): towns built before the server cleared sites and paid their town
    /// XP are credited for the sites their standing buildings cover, exactly
    /// once. Rows written before the field load as `false`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub town_sites_backfilled: bool,
    /// Set once the town has been paid the prestige its past global-store
    /// purchases owed (tracker #353): until then a decoration bought from the
    /// store paid no town XP although its offer carries `townXp`. Rows written
    /// before the field load as `false`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub store_town_xp_backfilled: bool,
    /// The double-Ravage pity timer (tracker #415, owner decision d17): weapon
    /// enchants in a row without both Ravage Magicka and Ravage Stamina, per odds
    /// class (`"normal"`, `"arcane2"`). A class leaves the map when the pair appears,
    /// naturally or forced. Server-only, like the rest of this struct.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub enchant_pity_misses: BTreeMap<String, u32>,
    /// Tracker #645 (HauDrauf, 2026-11-28): for an odds class with a
    /// `doubleRavagePity.pityAtRange`, the enchant number the pair is due on, drawn
    /// from that range and re-drawn every time the class's counter restarts. Absent
    /// = not drawn yet (drawn on the class's next counted enchant).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub enchant_pity_draws: BTreeMap<String, EnchantPityDraw>,
    /// The player's own arena hide-helmet toggle, as their client last reported it in
    /// a match (c2s op61, tracker #568). The setting itself is a client-local
    /// PlayerPref; retail's client also sent it on connect in op20 `PlayerInfo`, but
    /// only once the server had spawned its Control net object, which this server
    /// cannot yet do (tracker #35). Without this, nothing tells the server the value
    /// before the round-1 profile goes out. Rows written before the field load `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arena_hide_helmet: Option<bool>,
    /// Gifted gear this character is still owed because it did not fit under
    /// the gift's backpack limit when claimed (tracker #499); paid out through
    /// [`crate::features::gift_capacity`]. Rows written before the field load
    /// with nothing owed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deferred_gift_gear: Vec<crate::features::gift_capacity::DeferredGiftGear>,
    /// HauDrauf's Abyss artifact chance (board item 30): how many Abyss floors at
    /// or above floor 100 this character has completed, over ALL runs. Raised only
    /// when a slice turns completed, so a replayed completion is not counted again.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub abyss_floors_from_100: u64,
    /// How many of the every-10 milestones of [`Self::abyss_floors_from_100`]
    /// have been rolled. Raised before each roll, so no milestone rolls twice.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub abyss_artifact_rolls: u64,
    /// The supporter agents' memory for this character (web: Supporter → AI
    /// Agents): the last write in full so it can be undone, a short history, and
    /// the slow-sell queue. Server-only; rows written before the field load empty.
    #[serde(
        default,
        skip_serializing_if = "crate::features::supporter_agents::SupporterAgentsState::is_empty"
    )]
    pub supporter_agents: crate::features::supporter_agents::SupporterAgentsState,
    /// Gear the player hid from the client on the website (td-board19, a
    /// supporter feature): the choice and the items taken out of the backpack.
    /// Here, not in a table, so it travels with the alt (see
    /// [`crate::features::hidden_items`]). MUST stay modelled: a handler that
    /// writes this struct back would otherwise drop the stored items.
    #[serde(
        default,
        skip_serializing_if = "crate::features::hidden_items::HiddenItems::is_empty"
    )]
    pub hidden_items: crate::features::hidden_items::HiddenItems,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #568: the remembered arena hide-helmet survives a round trip, and rows
    /// written before the field load as "never reported".
    #[test]
    fn arena_hide_helmet_round_trips_and_defaults_to_none() {
        let old: ServerState = serde_json::from_str("{}").unwrap();
        assert_eq!(old.arena_hide_helmet, None);
        assert!(
            !serde_json::to_string(&old)
                .unwrap()
                .contains("arenaHideHelmet")
        );
        let mut st = ServerState::default();
        st.arena_hide_helmet = Some(true);
        let back: ServerState = serde_json::from_str(&serde_json::to_string(&st).unwrap()).unwrap();
        assert_eq!(back.arena_hide_helmet, Some(true));
    }

    #[test]
    fn an_in_flight_abyss_run_defaults_the_new_loot_ledger() {
        let run: AbyssRun = serde_json::from_value(serde_json::json!({
            "slices": [],
            "reviveCount": 0,
            "initialPlayerLevel": 1,
            "seed": 1,
            "score": 0.0,
            "algorithmVersion": 1,
            "version": 1,
            "currentFloorIndex": 0
        }))
        .expect("runs persisted before the loot ledger must still load");
        assert!(run.killed_enemies.is_empty());
        assert!(run.collected_enemy_loot.is_empty());

        let value = serde_json::to_value(run).unwrap();
        assert!(value.get("killedEnemies").is_none());
        assert!(value.get("collectedEnemyLoot").is_none());
    }

    #[test]
    fn old_server_state_defaults_the_promotion_ledger() {
        let state: ServerState = serde_json::from_str("{}").unwrap();
        assert!(state.arena_promotion_loot_grants.is_empty());
        assert_eq!(state.arena_chests_earned, 0);
        assert_eq!(state.arena_last_elder_one_chest_at_secs, 0);
        assert_eq!(state.arena_last_elder_two_chest_at_secs, 0);
        assert_eq!(state.arena_last_legendary_chest_at_secs, 0);
    }

    #[test]
    fn promotion_ledger_round_trips_as_server_only_json() {
        let mut state = ServerState::default();
        state.arena_promotion_loot_grants.extend([100, 200]);
        state
            .arena_promotion_item_repairs
            .insert("season:100:item".into());
        state.arena_chests_earned = 41;
        state.arena_last_elder_one_chest_at_secs = 1_725_000_000;
        let value = serde_json::to_value(&state).unwrap();
        assert_eq!(
            value["arenaPromotionLootGrants"],
            serde_json::json!([100, 200])
        );
        assert_eq!(
            value["arenaPromotionItemRepairs"],
            serde_json::json!(["season:100:item"])
        );
        assert_eq!(
            serde_json::from_value::<ServerState>(value.clone())
                .unwrap()
                .arena_promotion_loot_grants,
            state.arena_promotion_loot_grants
        );
        assert_eq!(value["arenaChestsEarned"], serde_json::json!(41));
        assert_eq!(
            value["arenaLastElderOneChestAtSecs"],
            serde_json::json!(1_725_000_000i64)
        );
    }

    #[test]
    fn current_character_rename_audit_round_trips() {
        let mut state = ServerState::default();
        state
            .current_character_renames
            .push(CharacterRenameAuditEntry {
                previous_name: "Old Hero".into(),
                new_name: "New Hero".into(),
                renamed_at_secs: 1_789_999_999,
                exempt: false,
            });
        let value = serde_json::to_value(&state).unwrap();
        assert_eq!(
            value["currentCharacterRenames"][0],
            serde_json::json!({
                "previousName": "Old Hero",
                "newName": "New Hero",
                "renamedAtSecs": 1_789_999_999i64
            })
        );
        let back: ServerState = serde_json::from_value(value).unwrap();
        assert_eq!(
            back.current_character_renames,
            state.current_character_renames
        );
    }
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}
