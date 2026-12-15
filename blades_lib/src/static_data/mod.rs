//! Capture-derived static game definitions — the catalogs/templates the retail
//! server held that `parsed.json` does not (it ships as a 67-byte stub). Each type
//! deserializes verbatim from a JSON file extracted from `api_captures` by
//! `blades-capture/scripts/extract-static-data.py` and loaded at server start into
//! [`StaticData`]. Everything here is pure data — no IO, no DB — so it round-trips
//! in tests against captured fixtures.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::economy::RewardGrant;
use crate::features::challenges::ChallengeTemplate;
use crate::features::chests::ChestLootTables;
use crate::features::daily_reward::DailyRewardDef;
use crate::features::game_events::{EventDef, EventTheme};
use crate::user_data::ItemSingleProperty;

/// One reward line of a global gift (`{itemTemplateId, quantity}`). The template
/// may be a currency UUID (Gold/Sigil/Gems), in which case claiming credits the
/// wallet rather than the backpack — see [`crate::features::gifts`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GiftItem {
    pub item_template_id: Uuid,
    pub quantity: u64,
    /// Arcane tier (1 or 2) stamped on each granted gear instance. Server-side
    /// only: [`GiftDef::for_client`] strips it from what the client is shown, so
    /// the gift screen keeps retail's `{itemTemplateId, quantity}` shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arcane_tier: Option<u64>,
    /// Enchant properties (`properties.ENCHANTING`) for each granted gear
    /// instance, primary first. Server-side only, like `arcane_tier`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub enchanting: Vec<ItemSingleProperty>,
    /// A ring or necklace's grade and GRADING properties, stamped on each
    /// granted instance (the d215 starter-pack necklace). Server-side only, like
    /// `arcane_tier`. `None` mints the piece ungraded, as every gift did before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jewel_grade: Option<JewelGrade>,
}

/// A jewel's `grade` and `properties.GRADING`, authored on a gift line.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct JewelGrade {
    pub grade: u64,
    pub grading: Vec<ItemSingleProperty>,
}

/// A chest in a global-gift override. Retail identifies these by rarity only;
/// season-gift claims open them immediately instead of putting them in treasury.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GiftChest {
    pub rarity: u64,
}

/// A global gift definition (the captured `globalGiftOverride` block). Time-windowed
/// and claim-count-limited; `startTime`/`endTime` of 0 mean "no bound".
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GiftDef {
    pub global_gift_id: Uuid,
    #[serde(default)]
    pub items: Vec<GiftItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chests: Vec<GiftChest>,
    pub start_time: i64,
    pub end_time: i64,
    pub claim_count_limit: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl GiftDef {
    /// The gift as the client sees it: retail's line shape, `{itemTemplateId,
    /// quantity}`. The enchant and arcane fields are applied at claim time and are
    /// not part of any captured `globalGiftOverride`, so they never go on the wire.
    pub fn for_client(&self) -> GiftDef {
        let mut def = self.clone();
        for item in &mut def.items {
            item.arcane_tier = None;
            item.enchanting.clear();
            item.jewel_grade = None;
        }
        def
    }
}

/// A news/announcement entry (`GET /announcements`). Server-authoritative list; the
/// `assetUrl` points at Bethesda's (now-defunct) CDN — harmless, the client just
/// fails to fetch the banner image. Carried verbatim from captures.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Announcement {
    pub id: String,
    pub r#type: String,
    pub start_time: i64,
    pub ttl: i64,
    pub asset_url: String,
}

/// One catalog bundle reference (`{id, quantity}`). The client renders the bundle's
/// item + price from its own asset data; the server only lists which are in stock.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShopBundleRef {
    pub id: Uuid,
    pub quantity: u64,
}

/// A shop's wallet line (its gold, e.g. for buybacks).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShopWalletEntry {
    pub currency_id: Uuid,
    pub balance: i64,
}

/// A representative catalog for a shop template (bundle list + the shop's wallet).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShopCatalogTemplate {
    #[serde(default)]
    pub bundles: Vec<ShopBundleRef>,
    #[serde(default)]
    pub wallet: Vec<ShopWalletEntry>,
}

/// Town vendor shop catalogs (capture-derived). `by_shop` routes a captured shopId to
/// its template; `by_template` holds a representative catalog per shop type; `default`
/// is the fallback template for an unseen shopId (so a shop is never empty/timing-out).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShopData {
    #[serde(default)]
    pub by_shop: HashMap<Uuid, Uuid>,
    #[serde(default)]
    pub by_template: HashMap<Uuid, ShopCatalogTemplate>,
    #[serde(default)]
    pub default: Option<Uuid>,
}

impl ShopData {
    /// The catalog template for a shop: its captured mapping, else the default.
    pub fn catalog_for(&self, shop_id: &Uuid) -> Option<&ShopCatalogTemplate> {
        let tid = self.by_shop.get(shop_id).or(self.default.as_ref())?;
        self.by_template.get(tid)
    }

    pub fn template_for(&self, shop_id: &Uuid) -> Option<Uuid> {
        self.by_shop.get(shop_id).copied().or(self.default)
    }
}

/// What buying one unit of a shop bundle costs + grants (capture-derived).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShopBundle {
    #[serde(default)]
    pub currency_id: Option<Uuid>,
    #[serde(default)]
    pub price: u64,
    #[serde(default)]
    pub grant: RewardGrant,
}

/// A craft recipe definition (capture-derived). Holds the `craftingTypeId` and the
/// verbatim `results` object (either `{"items":[...]}` or `{"stackableItems":{...}}`).
/// `duration_ms` is how long the job runs before `/finish` is needed (0 = instant).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Recipe {
    pub crafting_type_id: Uuid,
    /// Verbatim captured `results` object — kept as raw `Value` to avoid re-modelling
    /// the items/stackableItems union; the craft handlers deserialize it at use time.
    pub results: Value,
    #[serde(default)]
    pub duration_ms: i64,
}

/// One observed enchant outcome — the `ENCHANTING` property set a recipe applied to an
/// item (+ the item's resulting `arcaneTier`). Only the fallback for a recipe missing
/// from `enchanting.json`, which rolls the real thing; the server then picks one of
/// these uniformly at random.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnchantOutcome {
    #[serde(default)]
    pub enchanting: Vec<ItemSingleProperty>,
    /// Arcane tier the captured item carried. Informational: enchanting never changes
    /// an item's arcane tier (it READS it to fix the secondary count), so the server
    /// does not copy this onto the item.
    #[serde(default)]
    pub arcane_tier: Option<u64>,
}

/// A temper/enchant recipe — a `POST /crafts` request carrying an `itemId` that MODIFIES
/// an existing backpack item, rather than minting a new one (see [`Recipe`]).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemModRecipe {
    #[serde(default)]
    pub crafting_type_id: Uuid,
    #[serde(default)]
    pub duration_ms: i64,
    /// `"temper"` (the request's `temperingLevel` drives it) or `"enchant"` (one of
    /// `outcomes` is applied).
    #[serde(default)]
    pub kind: String,
    /// Observed enchant outcomes (enchant recipes only; empty for temper).
    #[serde(default)]
    pub outcomes: Vec<EnchantOutcome>,
}

/// Retail's enchanting tables, extracted from the APK into `enchanting.json` by
/// `script/extract_enchanting_data.py`. An enchant is the recipe's primary property
/// at the recipe's tier, plus 0–2 secondary properties: how many comes from the item's
/// arcane tier when it has one, from its type's [`SecondaryEnchantTable`] otherwise,
/// and each one is a weighted draw without replacement from that table's pool.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnchantingData {
    /// `EnchantingRecipeList` — all 202 enchant recipes the client offers.
    #[serde(default)]
    pub recipes: HashMap<Uuid, EnchantRecipe>,
    /// `SecondaryEnchantmentEffectDataList` — one table per item type/weapon type/slot.
    #[serde(default)]
    pub secondary_tables: Vec<SecondaryEnchantTable>,
    /// `ArcaneTier._oddsOfAdditionalEnchantment` by tier: P(0), P(1), P(2) secondaries.
    /// Replaces the table's odds for an arcane item (tier 1 = exactly 1, tier 2 = 2).
    #[serde(default)]
    pub arcane_tier_count_odds: HashMap<u64, Vec<f64>>,
    /// `itemTemplateId` -> index into `secondary_tables`, precomputed from the
    /// template's type, weapon type and equipment slot.
    #[serde(default)]
    pub templates: HashMap<Uuid, usize>,
    /// Newblades tuning laid over these retail tables (`enchant_tuning.json`, tracker
    /// #415). NOT APK data, so `enchanting.json` can never carry it: the loader fills
    /// it from its own file, and the default reproduces retail exactly (plus the
    /// owner-approved double-Ravage pity timer).
    #[serde(skip)]
    pub tuning: EnchantTuning,
}

impl EnchantingData {
    pub fn table_for(&self, item_template_id: &Uuid) -> Option<&SecondaryEnchantTable> {
        self.templates
            .get(&crate::game_data::newblades_content::base_template(
                *item_template_id,
            ))
            .and_then(|&i| self.secondary_tables.get(i))
    }

    /// P(0), P(1), P(2) secondaries for a NON-arcane item served by `table`: the first
    /// [`EnchantTuning::secondary_count_odds`] rule that matches the table, else the
    /// table's own retail odds.
    pub fn count_odds_for<'a>(&'a self, table: &'a SecondaryEnchantTable) -> &'a [f64] {
        self.tuning
            .secondary_count_odds
            .iter()
            .find(|r| r.matches(table))
            .map_or(table.count_odds.as_slice(), |r| r.odds.as_slice())
    }

    /// The count odds an enchant roll uses: the item's arcane tier's when the catalog
    /// has one (APK: tier 1 = exactly one, tier 2 = exactly two; the tuning's
    /// `arcaneTierCountOdds` replaces a tier's odds, tracker #485, and a matching
    /// `arcaneCountOdds` rule replaces them for one item type, tracker #493), else
    /// [`Self::count_odds_for`] the item's table.
    pub fn roll_count_odds<'a>(
        &'a self,
        table: &'a SecondaryEnchantTable,
        arcane_tier: Option<u64>,
    ) -> &'a [f64] {
        arcane_tier
            .and_then(|t| {
                self.tuning
                    .arcane_count_odds
                    .iter()
                    .find(|r| r.arcane_tier == t && r.rule.matches(table))
                    .map(|r| &r.rule.odds)
                    .or_else(|| self.tuning.arcane_tier_count_odds.get(&t))
                    .or_else(|| self.arcane_tier_count_odds.get(&t))
            })
            .map_or_else(|| self.count_odds_for(table), Vec::as_slice)
    }

    /// [`Self::roll_count_odds`] for one item: a top-tier ring or necklace
    /// ([`TopTierJewellery`], tracker #581/#646) takes the rule's odds when it is not
    /// arcane or its arcane tier is listed; everything else is unchanged.
    pub fn item_count_odds<'a>(
        &'a self,
        table: &'a SecondaryEnchantTable,
        item_template_id: Option<&Uuid>,
        arcane_tier: Option<u64>,
    ) -> &'a [f64] {
        let top = &self.tuning.top_tier_jewellery;
        let tier_covered = match arcane_tier {
            None | Some(0) => true,
            Some(t) => top.arcane_tiers.contains(&t),
        };
        match item_template_id {
            Some(id) if top.covers(id) && !top.count_odds.is_empty() && tier_covered => {
                &top.count_odds
            }
            _ => self.roll_count_odds(table, arcane_tier),
        }
    }

    /// The draw weight of a secondary property with APK weight `apk_weight` in
    /// `table`: 1 for every rollable property when a `uniformSecondaryPools` rule
    /// matches the table (#560), else the APK weight. A property the APK never
    /// rolls (weight 0) stays at 0 either way.
    pub fn secondary_weight(&self, table: &SecondaryEnchantTable, apk_weight: f64) -> f64 {
        if apk_weight > 0.0
            && self
                .tuning
                .uniform_secondary_pools
                .iter()
                .any(|r| r.matches(table))
        {
            1.0
        } else {
            apk_weight
        }
    }

    /// Which odds class an item's enchant is rolled in: `"arcane<N>"` when the catalog
    /// has count odds for its arcane tier, else `"normal"`. The double-Ravage pity
    /// timer keeps one counter per class, because the class is the only thing that
    /// changes the odds of the pair (the soul gem's grade sets the TIER, never the
    /// count or the pool).
    pub fn odds_class(&self, arcane_tier: Option<u64>) -> String {
        match arcane_tier {
            Some(t) if self.arcane_tier_count_odds.contains_key(&t) => format!("arcane{t}"),
            _ => "normal".to_string(),
        }
    }
}

/// Newblades enchant tuning (`deploy/static/enchant_tuning.json`, tracker #415). Every
/// field defaults to today's behaviour, so a missing or unreadable file changes
/// nothing and undoing a change is deleting it.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct EnchantTuning {
    /// Secondary-count odds per item type, replacing the retail table odds for the
    /// tables a rule matches (first match wins). Empty = retail's own odds for every
    /// table. Arcane tiers keep their fixed counts regardless.
    pub secondary_count_odds: Vec<CountOddsRule>,
    /// The double-Ravage (Magicka + Stamina) pity timer on weapon enchants.
    pub double_ravage_pity: DoubleRavagePity,
    /// P(0), P(1), P(2) secondaries per arcane tier, replacing the APK's
    /// `ArcaneTier._oddsOfAdditionalEnchantment` for the tiers it names (tracker #485:
    /// an Arcane I item may roll a second secondary). Empty = the APK's fixed counts.
    pub arcane_tier_count_odds: HashMap<u64, Vec<f64>>,
    /// Per-item-type odds for one arcane tier, ahead of `arcane_tier_count_odds`
    /// (first match wins; tracker #493: Arcane I weapons and shields roll two
    /// secondaries half the time). Empty = `arcane_tier_count_odds` for every type.
    pub arcane_count_odds: Vec<ArcaneCountOddsRule>,
    /// Tables whose secondary pool is drawn with EQUAL weights: every property the
    /// table can roll at all (APK weight > 0) gets the same chance, replacing the
    /// APK's per-property weights (tracker #560: every armour combination equally
    /// likely). Empty = the APK's weights for every table.
    pub uniform_secondary_pools: Vec<TableMatch>,
    /// Tracker #581/#646 (HauDrauf, 2026-11-28): one rule for top-tier jewellery,
    /// crafted or bought. Default (absent) = off.
    pub top_tier_jewellery: TopTierJewellery,
}

/// HauDrauf's top-tier jewellery rule (tracker #581, clarified on #646: "only
/// top-tier jewellery"). NOT retail. `templates` are the rings and necklaces it
/// covers (the tier-10 Smithing recipes' outputs: Ebony Faerite Ring and Necklace).
/// For those, enchanting rolls the secondary count from `count_odds` (0 / 1 / 2:
/// 0 / 0.2 / 0.8), and the shops (Sigil shop and town merchants) grade them by the
/// CRAFTED split (#560) instead of the every-source split (#393), so a bought one and
/// a forged one follow the same rule. Revert: `enabled: false` (or delete the entry).
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct TopTierJewellery {
    /// Free text for the reader of the file; never read.
    pub label: String,
    pub enabled: bool,
    pub templates: Vec<Uuid>,
    /// P(0), P(1), P(2) secondaries when one is enchanted. Empty = unchanged odds.
    pub count_odds: Vec<f64>,
    /// Arcane tiers `count_odds` also covers (a non-arcane item always is). Arcane II
    /// keeps its fixed two when absent here.
    pub arcane_tiers: Vec<u64>,
    /// Shop-sold ones (Sigil shop, town merchants) graded like crafted ones (#560).
    pub shop_grade_as_crafted: bool,
}

impl TopTierJewellery {
    /// Whether the rule is on and covers this template.
    pub fn covers(&self, item_template_id: &Uuid) -> bool {
        self.enabled && self.templates.contains(item_template_id)
    }

    /// Whether a shop-sold instance of this template is graded by the crafted split.
    pub fn shop_grades_as_crafted(&self, item_template_id: &Uuid) -> bool {
        self.shop_grade_as_crafted && self.covers(item_template_id)
    }
}

/// Which secondary tables a tuning rule covers, by the table's own keys.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TableMatch {
    /// Free text for the reader of the file; never matched.
    #[serde(default)]
    pub label: String,
    /// The table's `_itemType` (2 weapon, 3 armor, 9 shield, 10 ring, 11 necklace).
    pub item_type: i64,
    /// The table's `_weaponType`; absent = any.
    #[serde(default)]
    pub weapon_type: Option<i64>,
    /// The table's `_equipmentSlot`; absent = any.
    #[serde(default)]
    pub equipment_slot: Option<i64>,
}

impl TableMatch {
    pub fn matches(&self, table: &SecondaryEnchantTable) -> bool {
        table.item_type == Some(self.item_type)
            && self
                .weapon_type
                .is_none_or(|w| table.weapon_type == Some(w))
            && self
                .equipment_slot
                .is_none_or(|s| table.equipment_slot == Some(s))
    }
}

/// One `arcaneCountOdds` rule: a `secondaryCountOdds` rule for one arcane tier.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ArcaneCountOddsRule {
    pub arcane_tier: u64,
    #[serde(flatten)]
    pub rule: CountOddsRule,
}

/// One `secondaryCountOdds` rule: which secondary tables it covers and their odds.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CountOddsRule {
    /// Free text for the reader of the file ("weapons", "rings"); never matched.
    #[serde(default)]
    pub label: String,
    /// The table's `_itemType` (2 weapon, 3 armor, 9 shield, 10 ring, 11 necklace).
    pub item_type: i64,
    /// The table's `_weaponType`; absent = any.
    #[serde(default)]
    pub weapon_type: Option<i64>,
    /// The table's `_equipmentSlot` (1 head, 3 body, 4 hands, 7 feet, ...); absent = any.
    #[serde(default)]
    pub equipment_slot: Option<i64>,
    /// P(0), P(1), P(2) secondaries. Weights: they need not sum to 1.
    pub odds: Vec<f64>,
}

impl CountOddsRule {
    pub fn matches(&self, table: &SecondaryEnchantTable) -> bool {
        table.item_type == Some(self.item_type)
            && self
                .weapon_type
                .is_none_or(|w| table.weapon_type == Some(w))
            && self
                .equipment_slot
                .is_none_or(|s| table.equipment_slot == Some(s))
    }
}

/// Owner decision d17 (tracker #415): after `tries[class]` weapon enchants of one odds
/// class without both Ravage Magicka and Ravage Stamina, the next one in that class is
/// given both. Shields count the same way under `shield:<class>` keys with the shield
/// Ravage pair (tracker #463). Not retail; `enabled: false` turns it off.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct DoubleRavagePity {
    pub enabled: bool,
    /// Misses allowed per odds class ([`EnchantingData::odds_class`]) before the pair
    /// is forced: bare class names for weapons, `shield:<class>` for shields. A class
    /// that is absent, or set to 0, is never forced.
    pub tries: BTreeMap<String, u32>,
    /// Tracker #645 (HauDrauf, 2026-11-28): per odds class, `[lo, hi]` = the pair is
    /// due on enchant number N in a row without it, N drawn uniformly from `lo..=hi`
    /// per character and re-drawn every time the counter restarts (forced or natural
    /// pair). Overrides `tries` for its class (N = `tries` + 1). Absent = `tries`.
    pub pity_at_range: BTreeMap<String, [u32; 2]>,
}

impl Default for DoubleRavagePity {
    fn default() -> Self {
        Self {
            enabled: true,
            tries: BTreeMap::from([("normal".to_string(), 630), ("arcane2".to_string(), 95)]),
            pity_at_range: BTreeMap::new(),
        }
    }
}

/// One enchant recipe's single output: the primary property and its tier.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnchantRecipe {
    pub property: Uuid,
    pub tier: u64,
    /// `_duration`, which matches all 19 captured enchant recipes' timers to within 2s.
    #[serde(default)]
    pub duration_ms: i64,
    /// `_inputs` — what starting the enchant costs: gold plus the soul gem and
    /// materials. Every one of the 202 recipes names gold; the rest are stackables.
    /// Matches the captured retail deductions to the unit (29 back-to-back enchant
    /// starts in the 2026-06-07 snapshot, gold and every material).
    #[serde(default)]
    pub inputs: Vec<RecipeInput>,
}

/// One `RecipeInput`: a template (a currency or a stackable material) and a count.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RecipeInput {
    pub template_id: Uuid,
    pub quantity: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecondaryEnchantTable {
    /// `_itemType`, `_weaponType`, `_equipmentSlot` — which items the table serves.
    /// Read only to label logged rolls (tracker #415); the template -> table mapping
    /// is precomputed in [`EnchantingData::templates`].
    #[serde(default)]
    pub item_type: Option<i64>,
    #[serde(default)]
    pub weapon_type: Option<i64>,
    #[serde(default)]
    pub equipment_slot: Option<i64>,
    /// P(0), P(1), P(2) secondary properties for a non-arcane item.
    #[serde(default)]
    pub count_odds: Vec<f64>,
    #[serde(default)]
    pub properties: Vec<WeightedProperty>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WeightedProperty {
    pub id: Uuid,
    pub weight: f64,
}

/// Measured jewelry roll ranges from retail purchase responses. The property pools
/// still come from APK data; this table constrains count/tier choices to observed
/// jewelry outcomes and carries the provenance in `jewelry_roll_ranges.json`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JewelryRollRanges {
    #[serde(default)]
    pub by_item_tier: HashMap<String, JewelryTierRollRange>,
    #[serde(default)]
    pub template_tiers: HashMap<Uuid, u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JewelryTierRollRange {
    #[serde(default)]
    pub observations: u64,
    #[serde(default)]
    pub enchanting_count: HashMap<String, u64>,
    #[serde(default)]
    pub grade: HashMap<String, u64>,
}

impl JewelryRollRanges {
    pub fn template_tier(&self, template: &Uuid) -> Option<u64> {
        self.template_tiers.get(template).copied()
    }

    pub fn tier_range(&self, item_tier: u64) -> Option<&JewelryTierRollRange> {
        self.by_item_tier.get(&item_tier.to_string())
    }
}

/// One fixed floor entry for the abyss (floors 1–24, captured from prod).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AbyssFixedSlice {
    pub dungeon_settings_id: Uuid,
    pub difficulty_level: u32,
}

/// One future-reward threshold: reaching `score` grants these stackable items.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AbyssFutureRewardDef {
    pub score: u32,
    #[serde(default)]
    pub stackable_items: HashMap<Uuid, u64>,
}

/// One `difficultyCurve` row: the `difficulty_level` assigned to a 1-based `floor`.
/// Floors 1–24 are authoritative (the captured ladder); 25+ are an authored ramp.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AbyssDifficultyEntry {
    pub floor: u32,
    pub difficulty_level: u32,
}

/// A monster family's power tier (`1`=weak/shallow .. `9`=tough/deep). Keyed in the
/// file by a lowercased family token (e.g. `"goblin"`, `"dremora"`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AbyssMonsterTier {
    #[serde(default)]
    pub tier: u32,
}

/// A depth band: for floors `floor_min..=floor_max`, the eligible monster tiers and
/// their relative spawn weight (`tierWeights` keyed by the tier as a STRING). Deeper
/// bands weight higher tiers so weak monsters appear shallow, tough monsters deep.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AbyssDepthBand {
    pub floor_min: u32,
    pub floor_max: u32,
    /// `{ "<tier>": weight }` — the JSON keys the tier as a string.
    #[serde(default)]
    pub tier_weights: HashMap<String, u32>,
}

/// One `AbyssSlice` ScriptableObject (APK `AbyssData`): a dungeon the Abyss may serve
/// at any `difficultyLevel` in `minLevel..=maxLevel`, once `requiredQuestId` (if any)
/// is completed, with `randomWeight` (0 = never; the `Forest_*` slices).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AbyssSliceDef {
    #[serde(default)]
    pub name: String,
    pub dungeon_settings_id: Uuid,
    pub min_level: u32,
    pub max_level: u32,
    #[serde(default)]
    pub random_weight: f64,
    #[serde(default)]
    pub required_quest_id: Option<Uuid>,
}

/// One entry of the `dungeonPool`: an abyss dungeon-setting the client can render.
/// `monsters[0]` (a mixed-case family token) resolves to a tier via `monster_tiers`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AbyssDungeonDef {
    #[serde(default)]
    pub handle: String,
    #[serde(default)]
    pub environment: String,
    #[serde(default)]
    pub monsters: Vec<String>,
    #[serde(default)]
    pub is_boss: bool,
    #[serde(default)]
    pub enemy_count: u32,
}

/// Static abyss definitions loaded from `deploy/static/abyss.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AbyssStaticData {
    /// The 24 fixed floors served verbatim for every run (indices 0–23).
    #[serde(default)]
    pub fixed_slices: Vec<AbyssFixedSlice>,
    /// Pool of dungeon-settings UUIDs used to extend the run beyond floor 24
    /// (all at difficultyLevel 100, cycled via `(seed + floor) % pool.len()`).
    /// Fallback when `dungeon_pool`/`depth_bands` are absent.
    #[serde(default)]
    pub random_pool: Vec<Uuid>,
    /// Score thresholds that trigger in-run reward grants.
    #[serde(default)]
    pub future_rewards: Vec<AbyssFutureRewardDef>,
    /// Captured `algorithmVersion` baked into every generated run.
    #[serde(default)]
    pub algorithm_version: u32,
    /// How many floors the prod server pre-generated per run (informational).
    #[serde(default)]
    pub total_pregen_floors: u32,
    /// Per-floor difficulty ramp (`[{floor, difficultyLevel}]`, 150 rows). Deep
    /// floors read their difficulty from here; absent → the legacy hard-coded 100.
    #[serde(default)]
    pub difficulty_curve: Vec<AbyssDifficultyEntry>,
    /// `familyKey -> {tier}` — every monster family grouped to a power tier.
    #[serde(default)]
    pub monster_tiers: HashMap<String, AbyssMonsterTier>,
    /// Floor→eligible-tier weighting bands (weak shallow, tough deep).
    #[serde(default)]
    pub depth_bands: Vec<AbyssDepthBand>,
    /// Every abyss dungeon-setting the client can render, keyed by its UUID.
    #[serde(default)]
    pub dungeon_pool: HashMap<Uuid, AbyssDungeonDef>,
    /// The client's own `AbyssData` list of `AbyssSlice` assets — retail's generation
    /// table. Every one of the 3,900 slices in the 26 captured retail runs is a dungeon
    /// listed here at a `difficultyLevel` inside its `levelRange`. When present it
    /// replaces `dungeonPool` + `depthBands` + `randomPool` for floors past
    /// `fixedSlices` (see `server/src/abyss.rs`); absent → that older picker.
    #[serde(default)]
    pub abyss_slices: Vec<AbyssSliceDef>,
    /// `AbyssScaling_Backend` scalars. Only `slices_count` and
    /// `slices_count_above_player_level` are measured; the rest are still guessed.
    #[serde(default)]
    pub scaling_backend: AbyssScalingBackend,
    /// `AbyssScaling._abyssScalingCurve` — the gold/XP bonus step curve.
    #[serde(default)]
    pub scaling_curve: AbyssScalingCurve,
    /// `AbyssScaling._perFloorData` — the 150 per-floor base gold/XP rows.
    #[serde(default)]
    pub per_floor_rewards: AbyssPerFloorRewards,
    /// `AbyssScaling._sameLevelKillScore` / `_underLeveledKillScore` /
    /// `_overLeveledKillScore` — in-run score per kill.
    #[serde(default)]
    pub kill_scores: AbyssKillScores,
}

/// `AbyssScaling_Backend` scalars from `abyss.json`'s `scalingBackend`.
///
/// `slices_count_above_player_level` is `AbyssScaling._slicesCountAbovePlayerLevel`,
/// measured from the APK at **20**. The file shipped `2` for months. The other three
/// live in `AbyssScaling_Backend`, a server-only asset absent from the APK, and are
/// still guesses — nothing in this crate reads them yet.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AbyssScalingBackend {
    #[serde(default = "default_slices_count")]
    pub slices_count: u32,
    #[serde(default)]
    pub max_difficulty: u32,
    #[serde(default = "default_slices_above_player_level")]
    pub slices_count_above_player_level: u32,
    #[serde(default)]
    pub hardcore_slice_difficulty_offset: i32,
    #[serde(default)]
    pub minimum_success_rating: f64,
}

fn default_slices_count() -> u32 {
    150
}

/// The measured `_slicesCountAbovePlayerLevel`. Also the `Default`, so a stale
/// `abyss.json` cannot silently reinstate the old `2`.
fn default_slices_above_player_level() -> u32 {
    20
}

impl Default for AbyssScalingBackend {
    fn default() -> Self {
        Self {
            slices_count: default_slices_count(),
            max_difficulty: 400,
            slices_count_above_player_level: default_slices_above_player_level(),
            hardcore_slice_difficulty_offset: 10,
            minimum_success_rating: 0.0,
        }
    }
}

/// One `_abyssScalingCurve` breakpoint: at `difficulty_offset` and above (until the
/// next breakpoint), rewards are multiplied by these. Gold and XP are always equal in
/// the source data, but they are separate fields in the asset so they stay separate here.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AbyssScalingCurveEntry {
    pub difficulty_offset: i32,
    pub gold_bonus_multiplier: f64,
    #[serde(rename = "xpBonusMultiplier")]
    pub xp_bonus_multiplier: f64,
}

/// `AbyssScaling._abyssScalingCurve`, wrapped so the JSON can carry `_source`/`_note`
/// siblings next to `entries`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AbyssScalingCurve {
    #[serde(default)]
    pub entries: Vec<AbyssScalingCurveEntry>,
}

/// One `_perFloorData` row: the base gold/XP for clearing the floor at wire index
/// `floor`, before the scaling-curve multiplier.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AbyssPerFloorReward {
    pub floor: u32,
    pub base_gold_reward: u64,
    /// `baseXPReward` — the game's own capitalisation, which `rename_all = "camelCase"`
    /// would mangle to `baseXpReward`.
    #[serde(rename = "baseXPReward")]
    pub base_xp_reward: u64,
}

/// `AbyssScaling._perFloorData` (150 rows, indices 0–149).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AbyssPerFloorRewards {
    #[serde(default)]
    pub entries: Vec<AbyssPerFloorReward>,
}

/// `AbyssScaling`'s three kill-score fields.
///
/// Values and list lengths are read from the APK. The index alignment
/// (`levelDelta > 0 → under[delta-1]`, `levelDelta < 0 → over[-delta-1]`) is backed by
/// wire evidence: a captured floor-43 run at `initialPlayerLevel` 45 (`levelDelta` -2)
/// scored 16.0, which `over[1] = 8` reaches as `8 × 2` (a boss `killScoreMultiplier`)
/// while `over[2] = 5` cannot reach under any of the 0.33 / 1.0 / 2.0 multipliers.
/// See [`AbyssStaticData::kill_score`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AbyssKillScores {
    #[serde(default)]
    pub same_level_kill_score: i64,
    #[serde(default)]
    pub under_leveled_kill_score: Vec<i64>,
    #[serde(default)]
    pub over_leveled_kill_score: Vec<i64>,
}

// ── Built-in fallbacks ──────────────────────────────────────────────────────
//
// `deploy/static/` is a bind-mounted data directory on the box: merging this repo
// ships CODE but not DATA. Without these, a code-only deploy would read an
// `abyss.json` that has no `perFloorRewards.entries` and grant players ZERO gold and
// ZERO XP for a completed run. The fallbacks reproduce the shipped table exactly (a
// unit test asserts file == fallback across every floor, offset and level delta), so the
// only difference between "data deployed" and "not yet" is where the numbers came from.

/// `_perFloorData[i] = (10 + 8i, 10 + 2i)`, where `i` is the wire `floorIndex`. Exactly
/// linear over all 150 rows, and confirmed to the unit against five single-floor retail
/// `/end` captures (floorIndex 49 → 402/108, 90 → 730/190, 118 → 954/246, 147 →
/// 1186/304, 149 → 1202/308, before the multiplier). The rows are the game data; this is
/// the observation about them, used only when the file has no rows.
fn fallback_base_rewards(floor_index: u32) -> (u64, u64) {
    let i = floor_index.min(FALLBACK_LAST_FLOOR_INDEX) as u64;
    (10 + 8 * i, 10 + 2 * i)
}

/// `_perFloorData` has 150 rows, indices 0–149; past the end the last row repeats.
const FALLBACK_LAST_FLOOR_INDEX: u32 = 149;

/// `_abyssScalingCurve` breakpoints: `(difficultyOffset, multiplier)`. Gold == XP.
/// There is no negative-offset breakpoint — below offset 0 the multiplier is 1.0.
const FALLBACK_CURVE: [(i32, f64); 6] = [
    (0, 1.25),
    (2, 2.0),
    (4, 3.0),
    (6, 4.0),
    (10, 5.0),
    (14, 6.0),
];

const FALLBACK_SAME_LEVEL_KILL_SCORE: i64 = 10;
/// `_underLeveledKillScore` — 100 entries; the tail repeats the last value.
const FALLBACK_UNDER_LEVELED_HEAD: [i64; 6] = [12, 15, 19, 24, 30, 40];
const FALLBACK_UNDER_LEVELED_TAIL: i64 = 30;
const FALLBACK_UNDER_LEVELED_LEN: usize = 100;
/// `_overLeveledKillScore` — 60 entries; the tail repeats the last value.
const FALLBACK_OVER_LEVELED_HEAD: [i64; 6] = [10, 8, 5, 4, 3, 2];
const FALLBACK_OVER_LEVELED_TAIL: i64 = 1;
const FALLBACK_OVER_LEVELED_LEN: usize = 60;

/// The built-in `_underLeveledKillScore` list, materialised.
pub fn fallback_under_leveled_kill_score() -> Vec<i64> {
    let mut v = FALLBACK_UNDER_LEVELED_HEAD.to_vec();
    v.resize(FALLBACK_UNDER_LEVELED_LEN, FALLBACK_UNDER_LEVELED_TAIL);
    v
}

/// The built-in `_overLeveledKillScore` list, materialised.
pub fn fallback_over_leveled_kill_score() -> Vec<i64> {
    let mut v = FALLBACK_OVER_LEVELED_HEAD.to_vec();
    v.resize(FALLBACK_OVER_LEVELED_LEN, FALLBACK_OVER_LEVELED_TAIL);
    v
}

/// Index a kill-score list, repeating the last entry past its end (both lists end in a
/// long flat tail, so a delta beyond the table keeps that tail's value rather than
/// falling off to zero).
fn kill_score_at(list: &[i64], index: usize, fallback: &[i64]) -> Option<i64> {
    let list = if list.is_empty() { fallback } else { list };
    if list.is_empty() {
        return None;
    }
    Some(*list.get(index).unwrap_or_else(|| list.last().unwrap()))
}

impl AbyssStaticData {
    /// The difficulty level for a 1-based `floor`: `difficulty_curve[floor-1]` when the
    /// curve is present, else `fallback` (the legacy hard-coded deep-floor difficulty).
    pub fn difficulty_for_floor(&self, floor: u32, fallback: u32) -> u32 {
        self.difficulty_curve
            .iter()
            .find(|e| e.floor == floor)
            .map(|e| e.difficulty_level)
            .unwrap_or(fallback)
    }

    /// The power tier of a dungeon's primary monster family, via `monster_tiers`.
    /// The dungeon families are mixed-case (`"DragonAncientFire"`); the tier keys are
    /// lowercased (`"dragonancientfire"`). Exact lowercased match first, else the
    /// longest tier-key that PREFIXES the family (so composite families like
    /// `"GoblinSkeleton"` fall back to `"goblin"`). `None` if nothing matches.
    pub fn dungeon_tier(&self, dungeon: &AbyssDungeonDef) -> Option<u32> {
        let family = dungeon.monsters.first()?.to_ascii_lowercase();
        if let Some(t) = self.monster_tiers.get(&family) {
            return Some(t.tier);
        }
        self.monster_tiers
            .iter()
            .filter(|(k, _)| family.starts_with(k.as_str()))
            .max_by_key(|(k, _)| k.len())
            .map(|(_, t)| t.tier)
    }

    /// The depth band covering a 1-based `floor`, if any.
    pub fn band_for_floor(&self, floor: u32) -> Option<&AbyssDepthBand> {
        self.depth_bands
            .iter()
            .find(|b| floor >= b.floor_min && floor <= b.floor_max)
    }

    /// `(base_gold, base_xp)` for clearing the floor at wire `floor_index`, BEFORE the
    /// scaling-curve multiplier (`AbyssScaling.GetBaseGoldAndXPRewards`).
    ///
    /// Exact row first; past the last row (index 149) the last row repeats. With no
    /// table at all, [`fallback_base_rewards`].
    pub fn base_rewards_for_floor(&self, floor_index: u32) -> (u64, u64) {
        let rows = &self.per_floor_rewards.entries;
        if rows.is_empty() {
            return fallback_base_rewards(floor_index);
        }
        let row = rows
            .iter()
            .find(|r| r.floor == floor_index)
            .or_else(|| rows.iter().max_by_key(|r| r.floor));
        match row {
            Some(r) => (r.base_gold_reward, r.base_xp_reward),
            None => fallback_base_rewards(floor_index),
        }
    }

    /// `(gold_multiplier, xp_multiplier)` for a `difficulty_offset`, which is the
    /// SLICE'S generated `difficultyLevel` minus the run's `initialPlayerLevel` — not
    /// the floor index minus it. The two diverge as soon as a run starts below the
    /// player's level.
    ///
    /// A STEP function: the highest breakpoint whose offset is `<=` the argument. The
    /// asset has no negative-offset breakpoint, so a negative offset matches nothing and
    /// the multiplier is **1.0** — the unmultiplied base reward, measured (a single-floor
    /// run on floor 49 at `initialPlayerLevel` 59, offset -10, paid exactly 402/108).
    /// It is neither a penalty (the `{-5, 0.5, 0.5}` row this file used to carry was an
    /// invention) nor a clamp up to the offset-0 row's ×1.25. Above the last breakpoint
    /// the curve plateaus (×6).
    pub fn multiplier_for_offset(&self, difficulty_offset: i32) -> (f64, f64) {
        let entries = &self.scaling_curve.entries;
        if entries.is_empty() {
            let mut m = 1.0;
            for (off, mult) in FALLBACK_CURVE {
                if difficulty_offset >= off {
                    m = mult;
                }
            }
            return (m, m);
        }
        match entries
            .iter()
            .filter(|e| e.difficulty_offset <= difficulty_offset)
            .max_by_key(|e| e.difficulty_offset)
        {
            Some(e) => (e.gold_bonus_multiplier, e.xp_bonus_multiplier),
            // Below every breakpoint: no bonus, base reward only.
            None => (1.0, 1.0),
        }
    }

    /// The in-run score for ONE kill at `level_delta = enemyLevel - initialPlayerLevel`,
    /// before the enemy's own `killScoreMultiplier` (`AbyssScaling.GetKillScore`).
    /// Past the end of either list its last entry repeats. See [`AbyssKillScores`] for
    /// the evidence behind the index alignment.
    pub fn kill_score(&self, level_delta: i32) -> i64 {
        let k = &self.kill_scores;
        match level_delta.cmp(&0) {
            std::cmp::Ordering::Equal => {
                if k.same_level_kill_score != 0 {
                    k.same_level_kill_score
                } else {
                    FALLBACK_SAME_LEVEL_KILL_SCORE
                }
            }
            std::cmp::Ordering::Greater => kill_score_at(
                &k.under_leveled_kill_score,
                (level_delta - 1) as usize,
                &fallback_under_leveled_kill_score(),
            )
            .unwrap_or(FALLBACK_SAME_LEVEL_KILL_SCORE),
            std::cmp::Ordering::Less => kill_score_at(
                &k.over_leveled_kill_score,
                (-level_delta - 1) as usize,
                &fallback_over_leveled_kill_score(),
            )
            .unwrap_or(FALLBACK_SAME_LEVEL_KILL_SCORE),
        }
    }
}

/// The APK-extracted `recipeId -> CraftingType` table (`recipe_crafting_types.json`).
///
/// The client keys a `CraftingStation` by **CraftingType**, never by recipe. Echo
/// anything else in a craft job's `craftingTypeId` and `GetCraftingStation()` returns
/// null: the town-build coroutine never completes and the player is stuck on the
/// loading screen with no client-side way out (report #34).
///
/// Until this table existed there was no recipe→station mapping on the server at all
/// beyond the ~34 captured `recipes.json` rows, so an un-captured recipe could only be
/// guessed at. The table is walked out of the APK's own `RecipeData._recipeMap` (each
/// `RecipeActionMapping` pairs a `UidCraftingTypePointer` with the `RecipeList` whose
/// recipes belong to it), so it covers every recipe the client ships — 2,978 across the
/// 7 crafting types. Nothing in it is authored: a recipe absent here is absent from the
/// shipped client data, and the caller's existing fallback still applies.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecipeCraftingTypes {
    /// The 7 `CraftingType` definitions (Smithing, Alchemy, Enchanting, Tempering,
    /// DecorationCrafting, Salvaging, Repairing).
    #[serde(default)]
    pub crafting_types: Vec<CraftingTypeDef>,
    /// `recipeId -> {craftingTypeId, …}`.
    #[serde(default)]
    pub recipes: HashMap<Uuid, RecipeCraftingType>,
}

impl RecipeCraftingTypes {
    /// The `CraftingType` uuid a recipe belongs to, or `None` when the recipe is not in
    /// the shipped client data. Never returns the recipe id.
    pub fn crafting_type_of(&self, recipe_id: &Uuid) -> Option<Uuid> {
        self.recipes.get(recipe_id).map(|r| r.crafting_type_id)
    }

    /// The item template a recipe mints, or `None` when the shipped client data has no
    /// output for it (Enchanting / Tempering / Repairing / Salvaging — see
    /// [`RecipeCraftingType::output_item_template_id`]) or the recipe is not in the
    /// table at all. Never returns the recipe id: recipe uuids and item-template uuids
    /// are disjoint namespaces, and confusing the two is what put a recipe id in a
    /// `stackableItems` key and hung town load.
    pub fn output_template_of(&self, recipe_id: &Uuid) -> Option<Uuid> {
        self.recipes.get(recipe_id)?.output_item_template_id
    }

    /// The uuid of the crafting type with the given `editorName` (e.g. `"Smithing"`).
    pub fn type_by_name(&self, editor_name: &str) -> Option<Uuid> {
        self.crafting_types
            .iter()
            .find(|t| t.editor_name == editor_name)
            .map(|t| t.crafting_type_id)
    }

    /// The `results` shape retail pairs with this CraftingType, or `None` when the type
    /// is not in the loaded table (an unloaded/absent table therefore disables every
    /// check built on this, which is the safe direction).
    ///
    /// `craftingTypeId` and `results` are NOT independent fields: across all 482 craft
    /// records in the retail captures (`https://blades.bgs.services/.../crafts`) the
    /// pairing is total and without exception —
    ///
    /// | CraftingType       | `results` shape  | retail records |
    /// |--------------------|------------------|----------------|
    /// | Smithing           | `items`          | 26 / 26        |
    /// | Enchanting         | `items`          | 297 / 297      |
    /// | Tempering          | `items`          | 51 / 51        |
    /// | Alchemy            | `stackableItems` | 100 / 100      |
    /// | DecorationCrafting | `stackableItems` | 8 / 8          |
    ///
    /// which is the game's own division: the benches that mint or mutate a piece of
    /// GEAR hand back one instanced item, while the Alchemist and the Workshop hand
    /// back a count of a stackable template. Salvaging and Repairing are unobserved in
    /// the captures (neither ever created a *job*) but are item-input benches, so they
    /// classify with the instanced side.
    ///
    /// The two stackable types are exactly the non-item-input types other than
    /// Smithing; `is_item_input_crafting` alone cannot separate Smithing from Alchemy,
    /// so the split is by name, pinned by
    /// `every_crafting_type_classifies_as_the_captures_show_it`.
    pub fn result_shape_of_type(&self, crafting_type_id: &Uuid) -> Option<CraftResultShape> {
        let def = self
            .crafting_types
            .iter()
            .find(|t| t.crafting_type_id == *crafting_type_id)?;
        Some(match def.editor_name.as_str() {
            "Alchemy" | "DecorationCrafting" => CraftResultShape::Stackable,
            "" => return None,
            _ => CraftResultShape::Instanced,
        })
    }
}

/// What a completed craft hands back, per CraftingType. See
/// [`RecipeCraftingTypes::result_shape_of_type`] for the retail evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CraftResultShape {
    /// `{"items":[{id, itemTemplateId, temperingLevel, durability}]}` — one instanced
    /// piece of gear.
    Instanced,
    /// `{"stackableItems":{"<itemTemplateId>": n}}` — a count of a stackable template.
    Stackable,
}

/// One row of `recipe_crafting_types.json.craftingTypes`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CraftingTypeDef {
    pub crafting_type_id: Uuid,
    #[serde(default)]
    pub editor_name: String,
    #[serde(default)]
    pub is_item_input_crafting: bool,
    #[serde(default)]
    pub recipe_count: u32,
}

/// One row of `recipe_crafting_types.json.recipes`. `nameKey` / `name` are carried for
/// human debugging (the next "which bench is this?" report), not used by any logic.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecipeCraftingType {
    pub crafting_type_id: Uuid,
    #[serde(default)]
    pub crafting_type: String,
    #[serde(default)]
    pub name_key: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    /// The item template this recipe OUTPUTS, from the APK's
    /// `Recipe._outputs[]._itemTemplate` (`RecipeOutput` has no other serialized field,
    /// so the quantity is the constant 1).
    ///
    /// Present for exactly the three stations whose recipes mint a NEW item — Smithing
    /// (617/617), Alchemy (140/140), DecorationCrafting (141/141). `None` for
    /// Enchanting, whose outputs are item *properties* with a null template pointer, and
    /// for Tempering / Repairing / Salvaging, which mutate their input item and ship no
    /// `_outputs` at all. `None` therefore means "the shipped client data has no output
    /// for this recipe", never "we did not look", so a caller must read it as a reason to
    /// keep its existing fallback rather than to invent a result.
    #[serde(default)]
    pub output_item_template_id: Option<Uuid>,
}

/// One craftable the Forge's Smithing station can mint, from `smith_craftables.json`.
/// The craftable LIST is client-side (its RecipeManager, gated by forge level); the
/// server's job is to MINT the picked item at its `itemTemplateId` + `gradeIndex`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SmithCraftable {
    pub item_template_id: Uuid,
    #[serde(default)]
    pub grade_index: u32,
    /// The captured recipe id if this exact item was captured, else `None` (the client
    /// sends its own recipeId and the server mints from `itemTemplateId` + grade).
    #[serde(default)]
    pub recipe_id: Option<Uuid>,
    #[serde(default)]
    pub duration_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// The Forge / Smithy craftables catalog, resolved at load into fast lookups: a smith
/// craft `POST /crafts` resolves against these by its `recipeId` first, then (for the
/// common un-captured recipe, where the client sends its own id) by `itemTemplateId`.
/// The single `smithing_crafting_type_id` is always echoed for a forge craft — never
/// the recipe id (echoing recipe_id hangs the client, fix e5659c9).
#[derive(Debug, Clone, Default)]
pub struct SmithCraftables {
    /// The Smithing station's craftingTypeId (echoed for every forge craft).
    pub smithing_crafting_type_id: Option<Uuid>,
    /// The Forge building typeId (so a craft's `buildingId` can be recognised).
    pub forge_building_type_id: Option<Uuid>,
    /// Captured recipeId -> craftable (only the items that carry a real recipe id).
    pub by_recipe: HashMap<Uuid, SmithCraftable>,
    /// itemTemplateId -> craftable (every craftable; the un-captured-recipe path).
    pub by_template: HashMap<Uuid, SmithCraftable>,
}

impl SmithCraftables {
    /// Resolve a smith craftable for a `POST /crafts` request: by the captured recipe
    /// id first, else treat the request's `recipe_id` as an `itemTemplateId` (the
    /// client sends its own recipe/template id for the un-captured common case).
    pub fn resolve(&self, request_recipe_id: &Uuid) -> Option<&SmithCraftable> {
        self.by_recipe
            .get(request_recipe_id)
            .or_else(|| self.by_template.get(request_recipe_id))
    }

    /// Build the resolved lookups from the raw `smith_craftables.json` shape. A partial
    /// or empty file degrades to empty lookups (the smith craft then keeps the lenient
    /// placeholder path rather than failing).
    pub fn from_raw(raw: SmithCraftablesFile) -> Self {
        let mut by_recipe = HashMap::new();
        let mut by_template = HashMap::new();
        for level in raw.levels.values() {
            for item in &level.newly_unlocked_items {
                if let Some(rid) = item.recipe_id {
                    by_recipe.insert(rid, item.clone());
                }
                // Last-writer-wins per template is fine — a template appears once.
                by_template.insert(item.item_template_id, item.clone());
            }
        }
        SmithCraftables {
            smithing_crafting_type_id: raw.forge.smithing_crafting_type_id,
            forge_building_type_id: raw.forge.building_type_id,
            by_recipe,
            by_template,
        }
    }
}

/// Raw `smith_craftables.json` deserialization shape (the loader transforms it into the
/// resolved [`SmithCraftables`]). Only the fields the server needs are modelled; the
/// rich `_meta` / material-ladder blocks are ignored.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SmithCraftablesFile {
    #[serde(default)]
    pub forge: SmithForge,
    #[serde(default)]
    pub levels: HashMap<String, SmithLevel>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SmithForge {
    #[serde(default)]
    pub building_type_id: Option<Uuid>,
    #[serde(default)]
    pub smithing_crafting_type_id: Option<Uuid>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SmithLevel {
    #[serde(default)]
    pub newly_unlocked_items: Vec<SmithCraftable>,
}

/// One quest in the daily-rotation pool (`quests_daily.json.dailyQuestPool`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DailyQuestDef {
    pub quest_id: Uuid,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub dungeon_id: Option<Uuid>,
    #[serde(default)]
    pub objective_count: u32,
}

/// The per-skull enemy-level offset applied on top of the player level (`levelScaling`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnemyLevelScaling {
    /// `skull(as string) -> signed level offset`.
    #[serde(default)]
    pub offset_by_skull: HashMap<String, i64>,
    #[serde(default)]
    pub default_skull: u32,
}

/// The two capture-derived curves under `levelScaling._measured`.
///
/// Both files carry a prose `note` (and, for the enemy curve, a
/// `capsAreNotTheAnswer` note) alongside the numeric rows, so the map is read as
/// `String -> Value` and the non-numeric keys are dropped. That is deliberate:
/// the provenance lives next to the numbers where a reader will actually see it.
#[derive(Debug, Clone, Default)]
pub struct MeasuredLevelScaling {
    /// `enemyLevel -> XP per kill`. Retail's own table, levels 1–90.
    pub given_xp_by_enemy_level: BTreeMap<i64, u64>,
    /// `playerLevel -> the median enemy level retail served them`.
    pub enemy_level_by_player_level: BTreeMap<i64, i64>,
}

fn numeric_rows(value: Option<&HashMap<String, serde_json::Value>>) -> BTreeMap<i64, i64> {
    value
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| Some((k.parse::<i64>().ok()?, v.as_i64()?)))
        .collect()
}

impl<'de> Deserialize<'de> for MeasuredLevelScaling {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Raw {
            #[serde(default)]
            given_xp_by_enemy_level: Option<HashMap<String, serde_json::Value>>,
            #[serde(default)]
            enemy_level_by_player_level: Option<HashMap<String, serde_json::Value>>,
        }
        let raw = Raw::deserialize(d)?;
        Ok(MeasuredLevelScaling {
            given_xp_by_enemy_level: numeric_rows(raw.given_xp_by_enemy_level.as_ref())
                .into_iter()
                .map(|(k, v)| (k, v.max(0) as u64))
                .collect(),
            enemy_level_by_player_level: numeric_rows(raw.enemy_level_by_player_level.as_ref()),
        })
    }
}

impl Serialize for MeasuredLevelScaling {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut m = s.serialize_map(Some(2))?;
        m.serialize_entry(
            "givenXpByEnemyLevel",
            &self
                .given_xp_by_enemy_level
                .iter()
                .map(|(k, v)| (k.to_string(), *v))
                .collect::<BTreeMap<_, _>>(),
        )?;
        m.serialize_entry(
            "enemyLevelByPlayerLevel",
            &self
                .enemy_level_by_player_level
                .iter()
                .map(|(k, v)| (k.to_string(), *v))
                .collect::<BTreeMap<_, _>>(),
        )?;
        m.end()
    }
}

/// The `levelScaling` table: how enemy/difficulty level + XP scale with player level.
/// Fixes the `generate_quest_data` stub that hard-coded level 1 / 1000 XP.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuestLevelScaling {
    #[serde(default)]
    pub enemy_level_from_player_level: EnemyLevelScaling,
    #[serde(default, rename = "_measured")]
    pub measured: MeasuredLevelScaling,
}

impl QuestLevelScaling {
    /// The enemy level retail served a player of `player_level`.
    ///
    /// MEASURED, from 66,994 captured spawn entries across every captured player
    /// (`levelScaling._measured.enemyLevelByPlayerLevel`). Retail's enemies track
    /// the player to roughly level 45 and then fall behind — a median 22 levels
    /// below at player level 100.
    ///
    /// We served `playerLevel` flat, which reproduces 6.2 % of captured spawns
    /// exactly and 26.2 % within two levels; this curve gets 21.5 % and 61.4 %,
    /// against a `playerLevel - 10` control at 4.3 % / 15.4 %. It is a median over
    /// all spawn groups, so it is closer rather than right — the residual is
    /// per-group variation one curve cannot carry.
    ///
    /// Player levels the corpus never covered fall back to the nearest lower one
    /// it did, and an empty table degrades to the old skull-offset behaviour, so a
    /// server started without static data still spawns something sane.
    pub fn enemy_level(&self, player_level: i64) -> i64 {
        let table = &self.measured.enemy_level_by_player_level;
        if let Some((_, level)) = table.range(..=player_level.max(1)).next_back() {
            return (*level).clamp(1, 100);
        }
        if let Some((_, level)) = table.iter().next() {
            return (*level).clamp(1, 100);
        }
        let sk = &self.enemy_level_from_player_level;
        let offset = sk
            .offset_by_skull
            .get(&sk.default_skull.to_string())
            .copied()
            .unwrap_or(0);
        (player_level + offset).clamp(1, 100)
    }

    /// XP per kill for an enemy of `enemy_level`, from retail's own table
    /// (`levelScaling._measured.givenXpByEnemyLevel`, levels 1–90).
    ///
    /// This was `100 * enemy_level`, which pays **5000** at enemy level 50 where
    /// retail paid **220** — 23×. Quest XP is most of a character's progression, so
    /// that alone made levelling roughly an order of magnitude too fast, and it is
    /// the other half of the fix that makes spending experience at `/levelup` mean
    /// anything.
    ///
    /// Levels above the table's top take its last row rather than resuming the old
    /// formula: falling back to `100 * level` at 91 would pay 9,100 against 284 at
    /// level 90, a cliff far worse than a flat top.
    pub fn given_xp(&self, enemy_level: i64) -> u64 {
        let table = &self.measured.given_xp_by_enemy_level;
        if let Some((_, xp)) = table.range(..=enemy_level.max(1)).next_back() {
            return *xp;
        }
        if let Some((_, xp)) = table.iter().next() {
            return *xp;
        }
        (100 * enemy_level.max(1)) as u64
    }
}

/// One per-day selection rule (`selection.perDay[]`): pick `count` quests of `category`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DailySelectionRule {
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub count: u32,
}

/// The deterministic daily-selection config (`selection`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DailySelection {
    #[serde(default)]
    pub reset_hour_utc: u64,
    #[serde(default)]
    pub reset_minute_utc: u64,
    #[serde(default)]
    pub per_day: Vec<DailySelectionRule>,
}

/// Daily-rotation quest model (`deploy/static/quests_daily.json`). Adds a curated
/// rotation pool, a deterministic date-keyed selection, and the level-scaling table
/// the quest generator reads.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuestsDailyData {
    #[serde(default)]
    pub daily_quest_pool: Vec<DailyQuestDef>,
    #[serde(default)]
    pub level_scaling: QuestLevelScaling,
    #[serde(default)]
    pub selection: DailySelection,
    /// The nil-dungeon quests that MUST be excluded from any dungeon rotation (they
    /// would otherwise error in `generate_quest_data`).
    #[serde(default)]
    pub non_dungeon_quests: Vec<DailyQuestDef>,
}

impl QuestsDailyData {
    /// The set of nil-dungeon quest ids, for exclusion + graceful handling.
    pub fn non_dungeon_ids(&self) -> std::collections::HashSet<Uuid> {
        self.non_dungeon_quests.iter().map(|q| q.quest_id).collect()
    }
}

/// One milestone payout as retail's `/complete` body actually granted it.
///
/// The client is shown the tier under `rewards[]` with the gem currency listed as a
/// `stackableItems` entry; the `/complete` body moves that same gem count into
/// `currencies`. Rather than re-deriving which uuid is a currency, this is the
/// granting form taken verbatim from the captured responses.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PayableTier {
    #[serde(default)]
    pub reward: crate::economy::RewardGrant,
    #[serde(default)]
    pub observations: u64,
}

/// The character level from which an event instance is minted at its template's
/// top level band: the full Sigil ladder, with the gold, materials and final bonus
/// that come with it (report #385).
///
/// `event_quests.json` puts the top band at 46, a guess inside an unmeasured gap.
/// The capture corpus pins the boundary only to 44..=47: band 4 at level 43
/// (the highest level seen on it), band 5 at level 47 (the lowest). HauDrauf,
/// who played retail to the end, reports the full Sigil count from 45, which sits
/// inside that gap. Retail's bands are atomic — every captured instance carries
/// one band's whole ladder, never band-5 Sigils with band-4 gold — so the band
/// moves, not just its Sigils.
pub const EVENT_TOP_BAND_FROM_LEVEL: i64 = 45;

/// One event-quest TEMPLATE, keyed by `gldQuestId` (`event_quests.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventQuestTemplate {
    #[serde(default)]
    pub gld_quest_id: Uuid,
    #[serde(default)]
    pub version: u64,
    #[serde(default)]
    pub objective_ids: Vec<Uuid>,
    /// The five milestone rewards, in wire form (what the client displays).
    #[serde(default)]
    pub rewards: Vec<crate::economy::RewardGrant>,
    /// The bonus paid alongside the last milestone.
    #[serde(default)]
    pub final_reward: Option<crate::economy::RewardGrant>,
    /// The granting form of each milestone, keyed by completion index as a string
    /// (`"0".."4"`). Every one of the 39 committed templates has all five observed.
    #[serde(default)]
    pub payable_rewards: HashMap<String, PayableTier>,
    /// Retail's ladder per character LEVEL BAND, lowest band first (report #333).
    ///
    /// Retail minted every instance with the `rewards[]` + `finalReward` of the
    /// character's band at that moment, and the instance kept it: two captured
    /// instances minted at level 24 and finished at 26 paid band 2. Sigils, gold,
    /// materials and the final bonus all scale together. `rewards[]` above is one
    /// band picked by observation count, so without these a level-57 character was
    /// paid whatever band happened to be captured most.
    #[serde(default)]
    pub level_bands: Vec<EventLevelBand>,
}

/// One level band of an event template: what an instance minted for a character of
/// at least `min_level` (and below the next band's) shows and pays.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventLevelBand {
    #[serde(default)]
    pub min_level: i64,
    /// The five milestones in wire form, as retail's instance carried them.
    #[serde(default)]
    pub rewards: Vec<crate::economy::RewardGrant>,
    #[serde(default)]
    pub final_reward: Option<crate::economy::RewardGrant>,
    /// Provenance: `instancesObserved` + `alternatives` for a captured band,
    /// `derived` + `note` for one the corpus never showed for this template.
    #[serde(default, rename = "_meta", skip_serializing_if = "Value::is_null")]
    pub meta: Value,
}

impl EventQuestTemplate {
    /// What the `completion`-th completion of this quest pays.
    ///
    /// Prefers the observed `/complete` body for that index; falls back to the wire
    /// tier when a corpus is missing that index (none of the committed templates
    /// are, but a hand-edited file could be). Returns `None` past the last tier —
    /// retail's instances are exhausted after five completions.
    pub fn payout(&self, completion: usize) -> Option<crate::economy::RewardGrant> {
        if completion >= self.rewards.len().max(self.payable_rewards.len()) {
            return None;
        }
        if let Some(tier) = self.payable_rewards.get(&completion.to_string()) {
            return Some(tier.reward.clone());
        }
        self.rewards.get(completion).cloned()
    }

    /// How many times an instance of this quest can be completed.
    pub fn milestone_count(&self) -> usize {
        self.rewards.len().max(self.payable_rewards.len())
    }

    /// The `rewards[]` an instance minted for a character of `level` carries:
    /// [`Self::retail_rewards_for_level`] under the beginner economy (owner-approved
    /// deviation from retail, #388, 2026-10-16,
    /// [`crate::features::beginner_economy::event_rewards`]).
    pub fn rewards_for_level(&self, real_level: i64) -> Vec<crate::economy::RewardGrant> {
        let mut out = self.retail_rewards_for_level(real_level);
        crate::features::beginner_economy::event_rewards(&mut out, real_level, self.gld_quest_id);
        out
    }

    /// The `finalReward` an instance minted for a character of `level` carries:
    /// [`Self::retail_final_reward_for_level`] under the beginner economy
    /// (owner-approved deviation from retail, #388, 2026-10-16,
    /// [`crate::features::beginner_economy::event_final_reward`]).
    pub fn final_reward_for_level(&self, real_level: i64) -> Option<crate::economy::RewardGrant> {
        let mut out = self.retail_final_reward_for_level(real_level)?;
        // Its materials are drawn as the last milestone's (#388).
        let milestones = self
            .band_for_level(real_level)
            .map_or(self.rewards.len(), |b| b.rewards.len());
        crate::features::beginner_economy::event_final_reward(
            &mut out,
            real_level,
            self.gld_quest_id,
            milestones.saturating_sub(1),
        );
        Some(out)
    }

    /// The band a character of `level` is minted at: the highest band whose
    /// `min_level` it has reached, or the lowest band below every threshold.
    /// From [`EVENT_TOP_BAND_FROM_LEVEL`] on it is always the top band, whatever
    /// threshold the data carries for it. `None` for a template without bands.
    ///
    /// `level` is the level the character's fixed rewards are PAID as
    /// ([`crate::features::loot_level::effective_event_reward_level`], #398, #432).
    pub fn band_for_level(&self, level: i64) -> Option<&EventLevelBand> {
        let level = crate::features::loot_level::effective_event_reward_level(level);
        let bands = || self.level_bands.iter().filter(|b| !b.rewards.is_empty());
        let reached = if level >= EVENT_TOP_BAND_FROM_LEVEL {
            i64::MAX
        } else {
            level
        };
        bands()
            .filter(|b| b.min_level <= reached)
            .max_by_key(|b| b.min_level)
            .or_else(|| bands().min_by_key(|b| b.min_level))
    }

    /// The `rewards[]` an instance minted for a character of `level` carries: its
    /// band's ladder, with each crafting material at `level`'s own step (#362).
    /// From level 49 that is the level-100 character's ladder and step (#398), its
    /// soul gems Grand at 49-60
    /// ([`crate::features::loot_level::EVENT_GRAND_SOUL_GEM_LEVELS`]). Fixed rewards
    /// keep 49 when every other source moved to 45 (#432,
    /// [`crate::features::loot_level::EVENT_FIXED_REWARDS_TOP_FROM_LEVEL`]).
    fn retail_rewards_for_level(&self, real_level: i64) -> Vec<crate::economy::RewardGrant> {
        let level = crate::features::loot_level::effective_event_reward_level(real_level);
        let mut out = self
            .band_for_level(level)
            .map_or_else(|| self.rewards.clone(), |b| b.rewards.clone());
        let slot = self.slot_items(false);
        for tier in &mut out {
            crate::features::event_materials::scale_to_level(tier, level, &slot);
            crate::features::loot_level::cap_event_soul_gems(&mut tier.stackable_items, real_level);
        }
        out
    }

    /// The `finalReward` an instance minted for a character of `level` carries, its
    /// material at `level`'s own step like the milestones'. From level 49 that is
    /// the level-100 character's (#398), its soul gems Grand at 49-60
    /// ([`crate::features::loot_level::EVENT_GRAND_SOUL_GEM_LEVELS`]). Like the
    /// milestones it keeps 49 (#432).
    fn retail_final_reward_for_level(
        &self,
        real_level: i64,
    ) -> Option<crate::economy::RewardGrant> {
        let level = crate::features::loot_level::effective_event_reward_level(real_level);
        let mut out = match self.band_for_level(level) {
            Some(b) => b.final_reward.clone(),
            None => self.final_reward.clone(),
        }?;
        crate::features::event_materials::scale_to_level(&mut out, level, &self.slot_items(true));
        crate::features::loot_level::cap_event_soul_gems(&mut out.stackable_items, real_level);
        Some(out)
    }

    /// Every stackable this template pays in one slot — the milestones, or the
    /// final bonus — across all its bands. It tells a material shared by two lines
    /// (Ebony, Diamond, ...) which line this template is on.
    fn slot_items(&self, final_slot: bool) -> std::collections::HashSet<Uuid> {
        let mut grants: Vec<&crate::economy::RewardGrant> = Vec::new();
        if final_slot {
            grants.extend(self.final_reward.iter());
            grants.extend(
                self.level_bands
                    .iter()
                    .filter_map(|b| b.final_reward.as_ref()),
            );
        } else {
            grants.extend(self.rewards.iter());
            grants.extend(self.level_bands.iter().flat_map(|b| b.rewards.iter()));
        }
        grants
            .iter()
            .flat_map(|g| g.stackable_items.keys().copied())
            .collect()
    }
}

/// `event_quests.json` — the capture-derived event-quest template table.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventQuestsData {
    #[serde(default)]
    pub templates: HashMap<Uuid, EventQuestTemplate>,
}

/// `global_shop_free.json` — the offers retail gave away for nothing.
///
/// A wrapper struct rather than a bare `Vec`, so the file keeps a named key and
/// can grow fields (a per-offer daily cap, say) without changing its shape.
/// `Default` is an empty list, which is the safe direction: a missing file
/// means nothing is free, not everything.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FreeProductIds {
    #[serde(default)]
    pub free_product_ids: Vec<Uuid>,
}

impl FreeProductIds {
    pub fn contains(&self, id: &Uuid) -> bool {
        self.free_product_ids.contains(id)
    }
}

/// All capture-derived static definitions, loaded once at startup. Fields are added
/// per feature; each is independently optional (a missing/!invalid data file leaves
/// its field empty rather than failing startup).
#[derive(Debug, Clone, Default)]
pub struct StaticData {
    /// Global gifts, keyed by `globalGiftId`.
    pub gifts: HashMap<Uuid, GiftDef>,
    /// News entries served by `GET /announcements`.
    pub announcements: Vec<Announcement>,
    /// The global-shop override catalog (`{globalShopOverrides: {...}}`), served
    /// verbatim by `GET /catalogoverrides/globalshop`. Opaque JSON — special/limited
    /// offers with adjusted prices; the base catalog lives in the client's bundles.
    pub global_shop_overrides: Value,
    /// Admin-authored global-shop windows (`{globalShopOverrides: {...}}`), applied
    /// ON TOP of the replayed catalogue and never shifted.
    ///
    /// Separate from [`Self::global_shop_overrides`] on purpose. The replay shift
    /// anchors on the latest `activeEndDate` in the catalogue, so folding an
    /// authored future window into that file would make the anchor land past `now`
    /// and switch the shift off for all 547 retail offers at once — emptying the
    /// shop to author one entry. Kept apart, an authored window means exactly the
    /// dates someone typed.
    pub global_shop_authored: Value,
    /// Every global-shop window retail scheduled (`{globalShopWindows: {id: [entry…]}}`),
    /// the ~2750-window calendar that [`Self::global_shop_overrides`] collapses to one
    /// window per offer. The server replays THIS when it is present, because the
    /// collapsed file shows each daily offer once per replay cycle (tracker #238).
    /// Empty (the loader's default) keeps the older collapsed replay.
    pub global_shop_windows: Value,
    /// The IAP fulfillment overrides (`{fulfillmentOverrides: {...}}`), served
    /// verbatim by `GET /catalogoverrides/iap`. Real-money SKUs — priced placeholders
    /// only (all `isActive:false` in captures); we never run a purchase flow.
    pub iap: Value,
    /// What each global-shop product grants when bought (`globalShopProductId` ->
    /// reward), derived from purchase captures. Price validation is independent:
    /// it uses [`Self::global_shop_prices`] or a currently active override, so an
    /// unknown product can be priced but not fulfilled.
    pub global_shop_grants: HashMap<Uuid, RewardGrant>,
    /// Authoritative base prices from the APK's `GlobalShopProductsCatalog`.
    ///
    /// The captured override catalogue records Bethesda's shutdown promotion,
    /// where every price was reduced to one. It is authoritative only while a
    /// replayed/authored override is active; always-available products use this
    /// table instead of trusting the client's `expectedPrices` request field.
    pub global_shop_prices: HashMap<Uuid, Vec<crate::economy::Price>>,
    /// APK-derived contents for offers the purchase captures never covered.
    ///
    /// `global_shop_grants` above knows 159 of the storefront's 547 offers,
    /// because an offer's contents only ever appeared in a purchase RESPONSE —
    /// so we know exactly the offers somebody happened to buy while we were
    /// capturing. The other 388 `404`d on purchase.
    ///
    /// This is the fallback, joined from the APK
    /// (`GlobalShopProductsCatalog._itemBundleGenerationDataId` ->
    /// `ItemBundleGenerationDataList`) and identity-checked against the captures
    /// on the 146 offers where both exist: contents and `townXP` agreed 146/146.
    ///
    /// It carries TEMPLATE + QUANTITY only, because retail rolled per-purchase
    /// stats (`durability`, `grade`, `arcaneTier`, `properties`) at purchase
    /// time. That is why each offer carries a [`OfferContentsKind`]: only
    /// `Literal` can be granted from this file without inventing item stats.
    pub global_shop_offer_contents: HashMap<Uuid, OfferContents>,
    /// The global-shop offers retail gave away for nothing — the store's free
    /// daily item. Mined from captured purchases retail answered 200 to with an
    /// all-zero `expectedPrices` (`scripts/build-shop-static.py`).
    ///
    /// This has to be an allowlist rather than "permit a zero price", because
    /// the price is client-supplied: accepting any zero would hand out every
    /// paid offer for free.
    pub global_shop_free: FreeProductIds,
    /// Latest shipped per-level offer, keyed by the level just reached.
    ///
    /// Only products with both an authoritative APK price and a captured grant
    /// belong here. Advertising an offer we cannot fulfil would replace a price
    /// spinner with a charged-but-empty or reconnect failure.
    pub level_up_offers: HashMap<u16, Uuid>,
    /// Challenge templates (objective + reward) the active set is generated from.
    pub challenge_templates: Vec<ChallengeTemplate>,
    /// Daily login reward rotation pool.
    pub daily_rewards: Vec<DailyRewardDef>,
    /// Per-tier chest-loot pools derived from 741 retail chest openings. Retail's
    /// loot tables were never shipped in the APK, so each entry is a bundle
    /// Bethesda's server actually returned for a chest of that tier and level; the
    /// chest id picks one deterministically. See `docs/chest-loot-extraction.md`.
    pub chest_loots: ChestLootTables,
    /// Daily / Sigil quest event library (a rotating few are surfaced as active).
    pub game_events: Vec<EventDef>,
    /// An optional themed window over [`Self::game_events`] (e.g. Halloween), read
    /// from the optional `event_theme.json` at startup. `None` leaves the calendar
    /// untouched.
    /// Every reader of the calendar passes it through the `*_themed` functions so
    /// the feed, the quest rows and the completion reset agree.
    pub game_event_theme: Option<EventTheme>,
    /// Representative salvage yield per `recipeId` (`recipeId` -> {material -> count}),
    /// since the real yield is randomised.
    pub salvage_recipes: HashMap<Uuid, HashMap<Uuid, u64>>,
    /// Town vendor shop catalogs (open-shop), routed by shopId/template.
    pub shop_data: ShopData,
    /// What each shop bundle costs + grants when bought (`bundleId` -> price/grant).
    pub shop_bundles: HashMap<Uuid, ShopBundle>,
    /// Craft recipes keyed by `recipeId` (capture-derived from `POST /crafts`).
    pub recipes: HashMap<Uuid, Recipe>,
    /// Temper/enchant recipes keyed by `recipeId` — the `POST /crafts` requests that
    /// carry an `itemId` and modify an existing item (vs `recipes`, which mint a new one).
    pub item_mod_recipes: HashMap<Uuid, ItemModRecipe>,
    /// APK-extracted enchant recipes and secondary-enchantment odds (`enchanting.json`).
    pub enchanting: EnchantingData,
    /// Measured jewelry roll ranges (`jewelry_roll_ranges.json`) used when a shop
    /// or Sigil offer mints a fresh generated ring/necklace instance.
    pub jewelry_roll_ranges: JewelryRollRanges,
    /// APK-extracted `recipeId -> CraftingType` (`recipe_crafting_types.json`). The
    /// authoritative answer to "which bench does this recipe belong to", covering every
    /// recipe the client ships — not just the captured ones.
    pub recipe_crafting_types: RecipeCraftingTypes,
    /// Capture-derived quest completion rewards, keyed by quest/`gldQuestId` UUID.
    /// Used by `POST /quests/{id}/complete` to grant the reward without re-running the
    /// quest logic. Lenient: an unknown quest id returns an empty reward.
    pub quest_rewards: HashMap<Uuid, crate::economy::RewardGrant>,
    /// Abyss static definitions (floor list + random pool + future rewards).
    pub abyss: AbyssStaticData,
    /// Forge / Smithy craftables catalog (`smith_craftables.json`), resolved to
    /// by-recipe / by-template lookups. Lets a smith craft mint the REAL item at its
    /// grade instead of the lenient placeholder stackable.
    pub smith_craftables: SmithCraftables,
    /// Daily-rotation quest model + level-scaling table (`quests_daily.json`).
    pub quests_daily: QuestsDailyData,
    /// Event-quest ("Sigil") templates keyed by `gldQuestId` (`event_quests.json`):
    /// objective ids, wire version, and the five milestone rewards each instance
    /// pays. Without this an event quest can be advertised but not paid.
    pub event_quests: EventQuestsData,
}

/// How an offer's APK-derived contents may be granted.
///
/// The distinction is the whole reason this file is usable at all: 398 of the
/// offers contain gear whose stats retail rolled at purchase time, and writing
/// those down would ship invented stats that look authoritative.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OfferContentsKind {
    /// Currencies and stackables only — nothing to roll, so it can be granted
    /// verbatim. 92 of the 547 storefront offers.
    Literal,
    /// Contains gear or jewellery. The template is known; the instance is not.
    NeedsRoll,
    /// Contents come from a chest, which the server rolls (`chest_loots.json`).
    ChestRoll,
    /// Contains a template the extractor could not place in a bucket.
    Unclassified,
    /// A `kind` this build does not know. Deserialized rather than rejected so a
    /// newer data file cannot stop the server booting — and treated as
    /// ungrantable, which is the safe direction.
    #[serde(other)]
    Unknown,
}

/// One entry of an offer's contents.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PropertyRef {
    pub id: Uuid,
    pub tier: u64,
}

/// One template in an offer, with the enhancement the APK authors onto it.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OfferContentEntry {
    pub item_template_id: Uuid,
    pub quantity: u64,
    /// The authored item enhancement. Every field defaults, so the file that
    /// shipped before these existed still loads.
    ///
    /// These are what made 365 of 493 Sigil offers ungrantable: the extractor
    /// read the template and the quantity and dropped
    /// `ItemTemplateWithQuantity._itemEnhancementPointer`, which is the whole of
    /// what is ON the item. Identity-checked against the captured retail grants
    /// the APK did not produce: template, temperingLevel, arcaneTier and
    /// enchanting all 73/73; ignoring the pointer scores 41/73.
    #[serde(default)]
    pub tempering_level: u64,
    #[serde(default)]
    pub arcane_tier: u64,
    #[serde(default)]
    pub enchanting: Vec<PropertyRef>,
    /// Authored GRADING properties. **Empty does not mean none** when
    /// `arcane_tier > 0` — retail rolled the grade at purchase for those, which is
    /// the 3 of 73 the identity check misses. Those offers stay ungrantable rather
    /// than being handed over ungraded.
    #[serde(default)]
    pub grading: Vec<PropertyRef>,
    /// Which wire bucket this template lands in — `currencies`,
    /// `stackableItems`, `items`, or `unknown`. Determined by the extractor from
    /// the captured purchase responses (the bucket a template actually landed
    /// in IS its type) plus `item_durability.json` for gear never seen sold.
    pub bucket: String,
}

/// An offer's APK-derived contents.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OfferContents {
    pub kind: OfferContentsKind,
    #[serde(default)]
    pub contents: Vec<OfferContentEntry>,
    #[serde(default)]
    pub town_xp: u64,
    /// The APK `GlobalShopProduct._editorName` (`SigilShop_Ultimate_Witsplinter`).
    /// The #700 Sigil rotation reads it to tell the Ultimate highlights apart.
    #[serde(default)]
    pub editor_name: String,
}

/// The shape of `global_shop_offer_contents.json`.
#[derive(Debug, Clone, Default)]
pub struct OfferContentsFile {
    /// Keyed by product id.
    pub offers: HashMap<Uuid, OfferContents>,
    /// Ids in the file that are **not** UUIDs, kept verbatim so the loader can say
    /// which ones it dropped. Empty in the normal case.
    pub unparseable_ids: Vec<String>,
}

/// Deserialized leniently on purpose (report #93).
///
/// The shipped file carries one product id that is not a UUID —
/// `53c6f124-3603-4100-ba9a-e2fe23969f7p`, 36 characters with a `p` where the last
/// hex digit belongs. It arrives that way from the game data itself
/// (`global_shop_overrides.json` holds the identical string), so a regeneration will
/// not clean it up.
///
/// With `HashMap<Uuid, _>` that single key failed the whole map, serde aborted the
/// file, and `static_loader` fell back to `default()` — so **all 541 offers were
/// discarded** and every purchase was back to having no contents to grant. The
/// server did say so, once, in a startup WARN nobody was reading:
///
/// ```text
/// [static] invalid "/data/static/global_shop_offer_contents.json":
///   UUID parsing failed: invalid character: found `p` at 36 ...; using default
/// ```
///
/// One unusable key now costs us that key rather than the file: it lands in
/// [`Self::unparseable_ids`] and the other 540 load.
impl<'de> Deserialize<'de> for OfferContentsFile {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            #[serde(default)]
            offers: HashMap<String, OfferContents>,
        }
        let raw = Raw::deserialize(d)?;
        let mut offers = HashMap::with_capacity(raw.offers.len());
        let mut unparseable_ids = Vec::new();
        for (k, v) in raw.offers {
            match Uuid::parse_str(&k) {
                Ok(id) => {
                    offers.insert(id, v);
                }
                Err(_) => unparseable_ids.push(k),
            }
        }
        unparseable_ids.sort();
        Ok(OfferContentsFile {
            offers,
            unparseable_ids,
        })
    }
}
