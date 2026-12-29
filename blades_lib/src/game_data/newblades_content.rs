//! Newblades content: the registry of everything we add that retail never had.
//!
//! The owner's rule (requests #197/#198) is that new content must always be
//! recognisable as new: its own dungeon, a visible `Newblades:` prefix on its
//! name, and never mistaken for a measurement of retail. This module is the one
//! place the server answers "is this ours?".
//!
//! Two properties keep retail fidelity the default:
//!
//! * `parsed.json` stays pure APK output. Spawn groups a Newblades dungeon adds
//!   live in `newblades_content.json` and are merged in at load by [`apply`];
//!   regenerating `parsed.json` from the APK can therefore never drop them, and
//!   every test that compares `parsed.json` or the capture corpus with retail
//!   keeps comparing retail with retail.
//! * Code that asserts a retail shape (event calendars, quest lists, reward
//!   curves) excludes content by meaning with [`NewbladesContent::is_newblades_quest`]
//!   instead of by name.
//!
//! * An item clone (a season-champion trophy: a retail armour piece under its
//!   own template uid, drawn by its own client bundles) is listed under
//!   `itemClones` and behaves exactly like its base: [`apply`] adds it to the
//!   item table, and every stat lookup keyed by template resolves it to the base
//!   through [`base_template`].
//!
//! [`apply`]: NewbladesContent::apply

use std::collections::HashMap;
use std::sync::OnceLock;

use serde::Deserialize;
use uuid::Uuid;

use super::{GameData, GameDataEnemySpawnGroup, GameDataItem};

/// The label every piece of new content carries in its player-facing name.
pub const PREFIX: &str = "Newblades:";

#[derive(Deserialize, Default, Debug)]
#[serde(rename_all = "camelCase")]
pub struct NewbladesContent {
    #[serde(default)]
    pub prefix: String,
    #[serde(default)]
    pub content: Vec<ContentEntry>,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ContentEntry {
    pub id: String,
    pub status: String,
    #[serde(default)]
    pub quest_ids: Vec<Uuid>,
    #[serde(default)]
    pub dungeon_ids: Vec<Uuid>,
    #[serde(default)]
    pub enemy_data_ids: Vec<Uuid>,
    /// Loc key -> text as shipped in the client pack (`{retail}` = the stock text).
    #[serde(default)]
    pub loc: HashMap<String, String>,
    /// dungeon id -> (new spawn-group id -> quantity). Groups the client-side
    /// dungeon definition gains; the server must know them to send their
    /// `enemyGeneratedData`.
    #[serde(default)]
    pub extra_spawn_groups: HashMap<Uuid, HashMap<Uuid, u64>>,
    /// New item templates that are copies of a retail one (trophy armour).
    #[serde(default)]
    pub item_clones: Vec<ItemClone>,
}

/// A new item template that is a copy of a retail template: same type, same
/// stats, its own uid and name. The client learns it from a pack (template row,
/// `PrefabsData`, localization); the server learns it here.
#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ItemClone {
    pub template_id: Uuid,
    pub base_template_id: Uuid,
    /// The display name the client pack gives it. A trophy is named after its
    /// champion, so the `Newblades:` prefix rule for content names does not
    /// apply: the name is the player's, and the item is ours by its uid.
    pub name: String,
    /// Safety net while a new clone's asset packs roll out: when true, every OTHER
    /// player's client (arena opponent profile, guild loadout view) is sent the
    /// retail base instead of the clone, so a client whose pack lacks the clone
    /// still builds the avatar. Default false: everyone sees the real clone. Turn
    /// it on when a clone ships ahead of a platform's pack, off once every pack
    /// teaches it. The owner always sees the clone; combat stats are the base's
    /// either way. (2026-12-10, match 453b9faa: an Android client without the
    /// Flappety cuirass never left Spawning.)
    #[serde(default)]
    pub show_to_others_as_base: bool,
    /// The retail item whose LOOK the client pack gives the clone (its mesh /
    /// icon asset pointer), when that is not the base. Client-side only: the
    /// server never sends it and every stat still comes from the base. Recorded
    /// here so the pack build and the server read one definition; validated to be
    /// a client template of the base's item type.
    #[serde(default)]
    pub look_template_id: Option<Uuid>,
    /// The description the client pack's localization gives the clone.
    /// Client-side only, like `name`.
    #[serde(default)]
    pub description: Option<String>,
    /// The `_requiredLevel` of the clone's client template row, when it differs
    /// from the base's. Client-side only: the server enforces no equip level, and
    /// a clone's stats are its base's whatever this says.
    #[serde(default)]
    pub required_level: Option<u16>,
}

/// The Saturday Free-for-All / Happy Hour prizes (tracker #731, decisions d206 +
/// d221, owner-approved 2026-12-15): clones of Dragonbone-tier templates in the
/// committed `nb-happy-hour-trophies` entry. Event-only, so nothing grants them
/// yet. A Happy Hour gift grants one with a gift line
/// `{"itemTemplateId": HEROS_KNIFE, "quantity": 1, "arcaneTier": 2}`
/// (`arcaneTier` 2 = the two guaranteed bonus enchantments; see
/// `server/src/arena/arena_fight_gift.rs`). Never grant one before the client
/// pack that teaches the template is live for that player.
pub mod happy_hour_trophies {
    /// The Hero's Knife: Dragonbone Dagger stats, Witsplinter look.
    pub const HEROS_KNIFE: &str = "a9481642-c956-5ceb-acc8-ed4a750a77e3";
    /// The Hero's Claymore: Dragonbone Greatsword stats, Chrysamere look.
    pub const HEROS_CLAYMORE: &str = "b3d0592d-7fd6-5f2f-9a80-7756e5d450de";
    /// The Hero's Blade: Dragonbone Longsword stats, Watcher's Blade look.
    pub const HEROS_BLADE: &str = "81ad6e0a-19e6-5939-8f14-2e7068c45471";
    /// The Hero's Helm: Dragonplate Helmet stats, Watcher's Helm look.
    pub const HEROS_HELM: &str = "8e5de5ea-6a95-5055-a849-56c885770ab8";
    /// Champion's Breastplate: Dragonplate Armor stats, Enforcer's Breastplate look.
    pub const CHAMPIONS_BREASTPLATE: &str = "18624068-5e2e-5ee1-b7cb-04bf4aac4827";
    /// All five, in the order above.
    pub const ALL: [&str; 5] = [
        HEROS_KNIFE,
        HEROS_CLAYMORE,
        HEROS_BLADE,
        HEROS_HELM,
        CHAMPIONS_BREASTPLATE,
    ];
    /// The Arcane tier a Happy Hour gift line stamps on each of them.
    pub const ARCANE_TIER: u64 = 2;

    /// Whether `template` is one of the five.
    pub fn is_trophy(template: uuid::Uuid) -> bool {
        ALL.iter()
            .any(|id| uuid::Uuid::parse_str(id).is_ok_and(|t| t == template))
    }

    /// Give a Hero's item its authored Arcane tier when it has none; returns
    /// whether it changed. Anything else is left alone.
    ///
    /// Arcane II is a property of the prize ("dual assured": an enchant always
    /// gets two bonus enchantments), not something a later step may forget. A
    /// server older than #890 promoted Hero's stacks to instances WITHOUT a tier
    /// (tracker #728, 2026-12-27): Dagmar enchanted all three in the minutes
    /// before the repair stamped Arcane II, so they rolled the plain-item
    /// secondary odds and the Helm drew none. An instance like that can still
    /// sit in a saved alt, so the enchant path heals it before it rolls.
    pub fn ensure_arcane_tier(item: &mut crate::user_data::Item) -> bool {
        if item.arcane_tier.is_none() && is_trophy(item.item_template_id) {
            item.arcane_tier = Some(ARCANE_TIER);
            true
        } else {
            false
        }
    }

    /// Whether this process loaded all five from `newblades_content.json`.
    ///
    /// Without the registry the server does not know the templates at all: a
    /// gift line of one becomes a counted STACKABLE (the #194 shape: no
    /// instance id, no durability, no arcane tier), which the client draws
    /// with the right name and look but cannot enchant, repair or fight with.
    /// An enchant of such a "stack" reaches `POST /crafts` with no `itemId`
    /// and minted the captured retail result of the recipe instead — an Iron
    /// Helmet or a Dragonbone Dagger (tracker #940/#941, 2026-12-27). So
    /// nothing may mint or pay these while this is false.
    pub fn registered() -> bool {
        ALL.iter()
            .all(|id| uuid::Uuid::parse_str(id).is_ok_and(|t| super::is_registered_clone(t)))
    }
}

/// Whether `template` is an item clone this process loaded from the registry.
pub fn is_registered_clone(template: Uuid) -> bool {
    base_template(template) != template
}

static CLONE_BASES: OnceLock<HashMap<Uuid, Uuid>> = OnceLock::new();
static CLONE_BASES_STR: OnceLock<HashMap<String, String>> = OnceLock::new();
/// The clones flagged `showToOthersAsBase`, clone -> base, as uuid strings.
static SHOWN_AS_BASE: OnceLock<HashMap<String, String>> = OnceLock::new();

/// The retail template an item clone copies, or `template` itself. Every lookup
/// of a per-template stat (durability, armour rating, sell value, enchant
/// table…) goes through this, so a clone behaves exactly like its base.
pub fn base_template(template: Uuid) -> Uuid {
    CLONE_BASES
        .get()
        .and_then(|m| m.get(&template).copied())
        .unwrap_or(template)
}

/// [`base_template`] for the arena tables, which are keyed by uuid string.
pub fn base_template_str(template: &str) -> &str {
    match CLONE_BASES_STR.get().and_then(|m| m.get(template)) {
        Some(base) => base.as_str(),
        None => template,
    }
}

/// `json` (gear JSON) as ANOTHER player's client is sent it: the template id of
/// every clone flagged `showToOthersAsBase` replaced by its retail base. With no
/// flagged clone (the normal state) this borrows `json` unchanged.
///
/// String-level on purpose: the replacement is the same length and touches
/// nothing else, so the frame stays byte-identical apart from the id (no key
/// reordering from a `Value` round-trip). Ids are compared as whole quoted
/// strings, so only a value that IS a flagged clone's template id changes.
pub fn clones_as_base_in_json(json: &str) -> std::borrow::Cow<'_, str> {
    match SHOWN_AS_BASE.get() {
        Some(map) => clones_as_base_in_json_with(json, map),
        None => std::borrow::Cow::Borrowed(json),
    }
}

/// [`clones_as_base_in_json`] against an explicit clone -> base map.
pub fn clones_as_base_in_json_with<'a>(
    json: &'a str,
    shown_as_base: &HashMap<String, String>,
) -> std::borrow::Cow<'a, str> {
    let mut out = std::borrow::Cow::Borrowed(json);
    for (clone, base) in shown_as_base {
        let needle = format!("\"{clone}\"");
        if out.contains(&needle) {
            out = std::borrow::Cow::Owned(out.replace(&needle, &format!("\"{base}\"")));
        }
    }
    out
}

/// The template id ANOTHER player's client is sent for `template`: its base if it
/// is a clone flagged `showToOthersAsBase`, else `template` itself.
pub fn template_seen_by_others(template: Uuid) -> Uuid {
    match SHOWN_AS_BASE.get() {
        Some(map) => template_seen_by_others_with(template, map),
        None => template,
    }
}

/// [`template_seen_by_others`] against an explicit clone -> base map.
pub fn template_seen_by_others_with(
    template: Uuid,
    shown_as_base: &HashMap<String, String>,
) -> Uuid {
    shown_as_base
        .get(&template.to_string())
        .and_then(|b| Uuid::parse_str(b).ok())
        .unwrap_or(template)
}

/// Install the `showToOthersAsBase` map process-wide. First call wins.
pub fn install_shown_as_base(map: HashMap<String, String>) -> bool {
    SHOWN_AS_BASE.set(map).is_ok()
}

/// Install the clone map process-wide. First call wins; returns false if a map
/// was already installed (a second registry load is a no-op, not a swap).
pub fn install_clone_bases(map: HashMap<Uuid, Uuid>) -> bool {
    let strs = map
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let first = CLONE_BASES.set(map).is_ok();
    let _ = CLONE_BASES_STR.set(strs);
    first
}

impl NewbladesContent {
    pub fn is_newblades_quest(&self, quest_id: &Uuid) -> bool {
        self.content.iter().any(|c| c.quest_ids.contains(quest_id))
    }

    pub fn is_newblades_dungeon(&self, dungeon_id: &Uuid) -> bool {
        self.content
            .iter()
            .any(|c| c.dungeon_ids.contains(dungeon_id))
    }

    /// Every rule the registry must satisfy against the retail data it extends.
    pub fn validate(&self, game_data: &GameData) -> Result<(), String> {
        if self.prefix != PREFIX {
            return Err(format!("prefix is {:?}, must be {PREFIX:?}", self.prefix));
        }
        let mut seen = std::collections::HashSet::new();
        let mut seen_clones = std::collections::HashSet::new();
        for c in &self.content {
            if !c.id.starts_with("nb-") {
                return Err(format!("content id {:?} must start with \"nb-\"", c.id));
            }
            if !seen.insert(c.id.as_str()) {
                return Err(format!("content id {:?} is listed twice", c.id));
            }
            if c.quest_ids.is_empty()
                && c.dungeon_ids.is_empty()
                && c.enemy_data_ids.is_empty()
                && c.item_clones.is_empty()
            {
                return Err(format!("{}: names nothing", c.id));
            }
            if !c.quest_ids.is_empty() && c.loc.is_empty() {
                return Err(format!("{}: a quest with no {PREFIX} name", c.id));
            }
            for (key, text) in &c.loc {
                if !text.starts_with(PREFIX) {
                    return Err(format!(
                        "{}: loc {key} = {text:?} lacks the {PREFIX} prefix",
                        c.id
                    ));
                }
            }
            for q in &c.quest_ids {
                // The client can only offer a quest whose template it knows, and
                // parsed.json is the server's copy of that template list.
                if !game_data.quests.contains_key(q) {
                    return Err(format!(
                        "{}: quest {q} is not a client quest template",
                        c.id
                    ));
                }
            }
            for d in &c.dungeon_ids {
                if !game_data.dungeons.contains_key(d) {
                    return Err(format!("{}: dungeon {d} is not a client dungeon", c.id));
                }
            }
            for clone in &c.item_clones {
                if !game_data
                    .items_template
                    .contains_key(&clone.base_template_id)
                {
                    return Err(format!(
                        "{}: clone base {} is not a client item template",
                        c.id, clone.base_template_id
                    ));
                }
                if game_data.items_template.contains_key(&clone.template_id) {
                    return Err(format!(
                        "{}: clone {} collides with a retail item template",
                        c.id, clone.template_id
                    ));
                }
                if !seen_clones.insert(clone.template_id) {
                    return Err(format!(
                        "{}: clone {} is listed twice",
                        c.id, clone.template_id
                    ));
                }
                if clone.name.trim().is_empty() {
                    return Err(format!("{}: clone {} has no name", c.id, clone.template_id));
                }
                if let Some(look) = clone.look_template_id {
                    let Some(look_item) = game_data.items_template.get(&look) else {
                        return Err(format!(
                            "{}: clone {} look {look} is not a client item template",
                            c.id, clone.template_id
                        ));
                    };
                    let base_type = game_data.items_template[&clone.base_template_id].r#type;
                    if look_item.r#type != base_type {
                        return Err(format!(
                            "{}: clone {} look {look} is item type {}, its base is {base_type}",
                            c.id, clone.template_id, look_item.r#type
                        ));
                    }
                }
            }
            for (d, groups) in &c.extra_spawn_groups {
                if !c.dungeon_ids.contains(d) {
                    return Err(format!(
                        "{}: adds groups to {d}, which it does not own",
                        c.id
                    ));
                }
                let Some(dungeon) = game_data.dungeons.get(d) else {
                    return Err(format!("{}: dungeon {d} is not a client dungeon", c.id));
                };
                for g in groups.keys() {
                    if dungeon.spawn_info.enemy_spawn_groups.contains_key(g) {
                        return Err(format!(
                            "{}: group {g} is already a retail group of {d}",
                            c.id
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// Every item clone, clone uid -> base uid.
    pub fn clone_bases(&self) -> HashMap<Uuid, Uuid> {
        self.content
            .iter()
            .flat_map(|c| c.item_clones.iter())
            .map(|k| (k.template_id, k.base_template_id))
            .collect()
    }

    /// The clones flagged `showToOthersAsBase`, clone uid -> base uid as strings.
    pub fn shown_as_base(&self) -> HashMap<String, String> {
        self.content
            .iter()
            .flat_map(|c| c.item_clones.iter())
            .filter(|k| k.show_to_others_as_base)
            .map(|k| (k.template_id.to_string(), k.base_template_id.to_string()))
            .collect()
    }

    /// Merge the added spawn groups and item clones into `game_data`. Validates
    /// first and changes nothing on failure. Returns how many groups and clones
    /// were added.
    pub fn apply(&self, game_data: &mut GameData) -> Result<usize, String> {
        self.validate(game_data)?;
        let mut added = 0;
        for c in &self.content {
            for clone in &c.item_clones {
                let base_type = game_data.items_template[&clone.base_template_id].r#type;
                game_data.items_template.insert(
                    clone.template_id,
                    GameDataItem {
                        name: clone.name.clone(),
                        r#type: base_type,
                    },
                );
                added += 1;
            }
            for (d, groups) in &c.extra_spawn_groups {
                let dungeon = game_data.dungeons.get_mut(d).expect("validated");
                for (g, quantity) in groups {
                    dungeon.spawn_info.enemy_spawn_groups.insert(
                        *g,
                        GameDataEnemySpawnGroup {
                            quantity: *quantity,
                        },
                    );
                    added += 1;
                }
            }
        }
        Ok(added)
    }
}

/// Read `path` (optional) and merge its spawn groups into `game_data`.
///
/// `Ok(None)` when the file is absent ("no new content"). An unreadable or
/// invalid file is an `Err` and changes nothing, so the caller can log it and
/// carry on with pure retail data: a bad edit can never fail a start.
pub fn load(
    path: &std::path::Path,
    game_data: &mut GameData,
) -> Result<Option<(NewbladesContent, usize)>, String> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Ok(None);
    };
    let reg: NewbladesContent =
        serde_json::from_str(&raw).map_err(|e| format!("{path:?} is not valid: {e}"))?;
    let added = reg
        .apply(game_data)
        .map_err(|e| format!("{path:?} refused: {e}"))?;
    install_clone_bases(reg.clone_bases());
    install_shown_as_base(reg.shown_as_base());
    Ok(Some((reg, added)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn committed() -> NewbladesContent {
        serde_json::from_str(include_str!(
            "../../../deploy/static/newblades_content.json"
        ))
        .expect("newblades_content.json parses")
    }

    fn parsed() -> GameData {
        let p = concat!(env!("CARGO_MANIFEST_DIR"), "/../deploy/static/parsed.json");
        serde_json::from_str(&std::fs::read_to_string(p).expect("read parsed.json"))
            .expect("parse parsed.json")
    }

    #[test]
    fn the_committed_registry_is_valid_against_the_client_data() {
        let reg = committed();
        assert!(!reg.content.is_empty());
        reg.validate(&parsed()).expect("registry valid");
    }

    fn item_json(template: &str, arcane: &str) -> crate::user_data::Item {
        serde_json::from_str(&format!(
            r#"{{"itemTemplateId":"{template}","durability":325.0,"properties":{{}}{arcane}}}"#
        ))
        .unwrap()
    }

    #[test]
    fn a_heros_item_without_a_tier_gets_arcane_ii_and_nothing_else_changes() {
        use happy_hour_trophies::{ARCANE_TIER, HEROS_HELM, ensure_arcane_tier};
        // Dagmar's Helm on 2026-12-27 21:05: an instance with no arcaneTier.
        let mut helm = item_json(HEROS_HELM, "");
        assert!(ensure_arcane_tier(&mut helm));
        assert_eq!(helm.arcane_tier, Some(ARCANE_TIER));
        // Already tiered: untouched, even at a tier other than the authored one.
        let mut tiered = item_json(HEROS_HELM, r#","arcaneTier":1"#);
        assert!(!ensure_arcane_tier(&mut tiered));
        assert_eq!(tiered.arcane_tier, Some(1));
        // CONTROL: its base, a retail Dragonplate Helmet, stays without a tier.
        let mut retail = item_json("a7630f30-40c4-4485-afee-eeeb95fb397d", "");
        assert!(!ensure_arcane_tier(&mut retail));
        assert_eq!(retail.arcane_tier, None);
    }

    #[test]
    fn the_proof_quest_is_flagged_and_a_retail_quest_is_not() {
        let reg = committed();
        let eq15: Uuid = "e8f3614c-8672-4f77-9dad-4b400676f4b6".parse().unwrap();
        // CONTROL: EQ14, the other event open alongside it, is retail.
        let eq14: Uuid = "61f7a386-dd0c-4119-acf6-7f41a9c5b62b".parse().unwrap();
        assert!(reg.is_newblades_quest(&eq15));
        assert!(!reg.is_newblades_quest(&eq14));
    }

    fn entry(json: &str) -> NewbladesContent {
        serde_json::from_str(&format!(r#"{{"prefix":"Newblades:","content":[{json}]}}"#)).unwrap()
    }

    // EQ18 is the never-released placeholder event: a client quest and dungeon
    // with zero enemy groups, the slot the doc proposes for real new content.
    const EQ18_QUEST: &str = "1a38ac88-2b00-47a4-a626-cb2e8af2ab1f";
    const EQ18_DUNGEON: &str = "57da57d2-4ca4-43a1-ac87-26801fe602d0";

    #[test]
    fn apply_adds_groups_to_the_owned_dungeon_only() {
        let mut gd = parsed();
        let d: Uuid = EQ18_DUNGEON.parse().unwrap();
        let before = gd.dungeons[&d].spawn_info.enemy_spawn_groups.len();
        let total_before: usize = gd
            .dungeons
            .values()
            .map(|x| x.spawn_info.enemy_spawn_groups.len())
            .sum();
        let reg = entry(&format!(
            r#"{{"id":"nb-t","status":"test","dungeonIds":["{EQ18_DUNGEON}"],
                "extraSpawnGroups":{{"{EQ18_DUNGEON}":{{"00000000-0000-4000-8000-00000000d001":2}}}}}}"#
        ));
        assert_eq!(reg.apply(&mut gd), Ok(1));
        assert_eq!(
            gd.dungeons[&d].spawn_info.enemy_spawn_groups.len(),
            before + 1
        );
        let total_after: usize = gd
            .dungeons
            .values()
            .map(|x| x.spawn_info.enemy_spawn_groups.len())
            .sum();
        assert_eq!(total_after, total_before + 1, "no other dungeon changed");
    }

    #[test]
    fn a_retail_group_id_cannot_be_redefined() {
        let mut gd = parsed();
        // EQ15's own 'Skeletons' group: retail, so the registry may not claim it.
        let reg = entry(
            r#"{"id":"nb-t","status":"test","dungeonIds":["924f1147-fd7f-4736-9e2d-f33fa942dbdd"],
                "extraSpawnGroups":{"924f1147-fd7f-4736-9e2d-f33fa942dbdd":{"b98ac1b1-ab3d-4455-bf03-77a5be53a358":9}}}"#,
        );
        let err = reg.apply(&mut gd).unwrap_err();
        assert!(err.contains("already a retail group"), "{err}");
        let d: Uuid = "924f1147-fd7f-4736-9e2d-f33fa942dbdd".parse().unwrap();
        let g: Uuid = "b98ac1b1-ab3d-4455-bf03-77a5be53a358".parse().unwrap();
        assert_eq!(
            gd.dungeons[&d].spawn_info.enemy_spawn_groups[&g].quantity, 2,
            "unchanged"
        );
    }

    #[test]
    fn a_quest_name_without_the_prefix_is_refused() {
        let gd = parsed();
        let reg = entry(&format!(
            r#"{{"id":"nb-t","status":"test","questIds":["{EQ18_QUEST}"],"loc":{{"EQ18_Title":"The Draugr Barrow"}}}}"#
        ));
        assert!(reg.validate(&gd).unwrap_err().contains("prefix"));
        // CONTROL: the same entry with the prefix passes.
        let ok = entry(&format!(
            r#"{{"id":"nb-t","status":"test","questIds":["{EQ18_QUEST}"],"loc":{{"EQ18_Title":"Newblades: The Draugr Barrow"}}}}"#
        ));
        ok.validate(&gd).expect("prefixed entry is valid");
    }

    #[test]
    fn ids_must_carry_the_nb_prefix_and_quests_must_be_client_templates() {
        let gd = parsed();
        let bad_id = entry(
            r#"{"id":"draugr","status":"t","enemyDataIds":["67d9e5a6-191c-4c8f-863e-4c608d7cf3d3"]}"#,
        );
        assert!(bad_id.validate(&gd).unwrap_err().contains("nb-"));
        let unknown = entry(
            r#"{"id":"nb-t","status":"t","questIds":["00000000-0000-4000-8000-000000000001"],"loc":{"X":"Newblades: x"}}"#,
        );
        assert!(
            unknown
                .validate(&gd)
                .unwrap_err()
                .contains("not a client quest template")
        );
    }

    #[test]
    fn an_absent_file_means_no_content() {
        let reg = NewbladesContent::default();
        assert!(!reg.is_newblades_quest(&Uuid::nil()));
    }
    #[test]
    fn load_is_optional_and_a_bad_file_changes_nothing() {
        let dir = std::env::temp_dir().join(format!("nbc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut gd = parsed();
        assert_eq!(
            load(&dir.join("absent.json"), &mut gd).map(|r| r.is_none()),
            Ok(true)
        );
        let bad = dir.join("bad.json");
        // Valid JSON, invalid content: adds to EQ18 but the id lacks "nb-".
        std::fs::write(&bad, format!(
            r#"{{"prefix":"Newblades:","content":[{{"id":"x","status":"t","dungeonIds":["{EQ18_DUNGEON}"],
                "extraSpawnGroups":{{"{EQ18_DUNGEON}":{{"00000000-0000-4000-8000-00000000d001":2}}}}}}]}}"#
        )).unwrap();
        assert!(load(&bad, &mut gd).is_err());
        let d: Uuid = EQ18_DUNGEON.parse().unwrap();
        assert!(
            gd.dungeons[&d].spawn_info.enemy_spawn_groups.is_empty(),
            "nothing merged"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- item clones (season-champion trophies) ----

    const DRAGONPLATE_ARMOR: &str = "b0af182d-d15f-4fed-8be5-b09a3ee02eb2";
    const FLAPPETY_CUIRASS: &str = "d63185ce-5616-4eec-aa56-e9be159ca82a";

    fn clone_registry(template: &str, base: &str) -> NewbladesContent {
        serde_json::from_str(&format!(
            r#"{{"prefix":"Newblades:","content":[{{"id":"nb-t","status":"t",
                "itemClones":[{{"templateId":"{template}","baseTemplateId":"{base}","name":"T's Armor"}}]}}]}}"#
        ))
        .unwrap()
    }

    #[test]
    fn the_committed_trophy_clone_becomes_gear_like_its_base() {
        let mut gd = parsed();
        let clone: Uuid = FLAPPETY_CUIRASS.parse().unwrap();
        let base: Uuid = DRAGONPLATE_ARMOR.parse().unwrap();
        // CONTROL: before the registry is applied the clone is unknown, and an
        // unknown template in a gift line is granted as a (broken) stackable.
        assert!(!crate::features::gifts::is_gear_line(
            clone,
            &gd.items_template
        ));
        committed()
            .apply(&mut gd)
            .expect("committed registry applies");
        assert!(crate::features::gifts::is_gear_line(
            clone,
            &gd.items_template
        ));
        assert_eq!(
            gd.items_template[&clone].r#type,
            gd.items_template[&base].r#type
        );
        assert_eq!(
            gd.items_template[&clone].name,
            "Flappety's Dragonbone Cuirass"
        );
        assert_eq!(committed().clone_bases().get(&clone), Some(&base));
    }

    #[test]
    fn a_clone_of_an_unknown_base_is_refused() {
        let reg = clone_registry(FLAPPETY_CUIRASS, "00000000-0000-4000-8000-0000000000aa");
        let mut gd = parsed();
        assert!(
            reg.apply(&mut gd)
                .unwrap_err()
                .contains("not a client item template")
        );
        assert!(
            !gd.items_template
                .contains_key(&FLAPPETY_CUIRASS.parse().unwrap())
        );
    }

    #[test]
    fn a_clone_reusing_a_retail_uid_is_refused() {
        // Dragonplate Boots: a real template, so the "clone" would overwrite it.
        let reg = clone_registry("01d19d80-cd29-4afc-80d1-0d8ff4a0219f", DRAGONPLATE_ARMOR);
        assert!(reg.validate(&parsed()).unwrap_err().contains("collides"));
    }

    #[test]
    fn the_resolver_maps_a_clone_to_its_base_and_nothing_else() {
        install_clone_bases(committed().clone_bases());
        let clone: Uuid = FLAPPETY_CUIRASS.parse().unwrap();
        let base: Uuid = DRAGONPLATE_ARMOR.parse().unwrap();
        assert_eq!(base_template(clone), base);
        assert_eq!(base_template(base), base);
        assert_eq!(base_template_str(FLAPPETY_CUIRASS), DRAGONPLATE_ARMOR);
        assert_eq!(base_template_str("not-a-clone"), "not-a-clone");
        // and a durability lookup through it reads the base's real row
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../deploy/static/");
        let repair = crate::features::repair::RepairData::from_json(
            &serde_json::from_str(
                &std::fs::read_to_string(format!("{dir}item_durability.json")).unwrap(),
            )
            .unwrap(),
            &serde_json::from_str(
                &std::fs::read_to_string(format!("{dir}repair_costs.json")).unwrap(),
            )
            .unwrap(),
        );
        assert_eq!(repair.max_durability(base, 0), Some(325.0));
        assert_eq!(
            repair.max_durability(clone, 0),
            repair.max_durability(base, 0)
        );
        assert_eq!(
            repair.max_durability(clone, 10),
            repair.max_durability(base, 10)
        );
    }

    // ---- Happy Hour trophies (#731, d206 + d221) ----

    use super::happy_hour_trophies as hh;

    /// (clone, Dragonbone-tier base, look, name) as the owner approved them.
    const HAPPY_HOUR: [(&str, &str, &str, &str); 5] = [
        (
            hh::HEROS_KNIFE,
            "03b1e366-3d2a-48b8-99f2-f06be005e207",
            "3d9627f1-81db-496e-8769-6e545d779fa3",
            "The Hero's Knife",
        ),
        (
            hh::HEROS_CLAYMORE,
            "dad106ff-62e9-4d23-b7a7-e897b554bd5d",
            "be1484e6-c156-47db-bdab-3cf5b75096a0",
            "The Hero's Claymore",
        ),
        (
            hh::HEROS_BLADE,
            "c4e077d7-2a55-4b4d-a5b8-bcec9121d3d6",
            "17760bf8-03a8-44a0-b2a8-73732fe60c3f",
            "The Hero's Blade",
        ),
        (
            hh::HEROS_HELM,
            "a7630f30-40c4-4485-afee-eeeb95fb397d",
            "caba5e87-aac0-4745-b941-3b039fc19822",
            "The Hero's Helm",
        ),
        (
            hh::CHAMPIONS_BREASTPLATE,
            DRAGONPLATE_ARMOR,
            "9a92d6dc-4167-4f65-9541-37abdcdccaa3",
            "Champion's Breastplate",
        ),
    ];

    fn happy_hour_entry() -> ContentEntry {
        let reg = committed();
        let mut entries = reg.content.into_iter();
        entries
            .find(|c| c.id == "nb-happy-hour-trophies")
            .expect("the Happy Hour entry is committed")
    }

    fn u(s: &str) -> Uuid {
        s.parse().unwrap()
    }

    #[test]
    fn the_five_happy_hour_trophies_load_from_the_static_file() {
        let entry = happy_hour_entry();
        assert_eq!(entry.item_clones.len(), 5);
        let mut gd = parsed();
        // CONTROL: none of them is a client template before the registry applies.
        for (clone, ..) in HAPPY_HOUR {
            assert!(!gd.items_template.contains_key(&u(clone)), "{clone}");
        }
        committed()
            .apply(&mut gd)
            .expect("committed registry applies");
        let bases = committed().clone_bases();
        for (clone, base, look, name) in HAPPY_HOUR {
            let def = entry
                .item_clones
                .iter()
                .find(|k| k.template_id == u(clone))
                .unwrap_or_else(|| panic!("{name} ({clone}) is in the file"));
            assert_eq!(def.base_template_id, u(base), "{name}");
            assert_eq!(def.look_template_id, Some(u(look)), "{name}");
            assert_eq!(def.name, name);
            assert_eq!(def.required_level, Some(10), "{name}: level 10");
            assert!(
                def.description.as_deref().is_some_and(|d| d.len() > 40),
                "{name}"
            );
            assert_eq!(bases.get(&u(clone)), Some(&u(base)), "{name}");
            assert_eq!(gd.items_template[&u(clone)].name, name);
            assert_eq!(
                gd.items_template[&u(clone)].r#type,
                gd.items_template[&u(base)].r#type,
                "{name} has its base's item type"
            );
            assert!(crate::features::gifts::is_gear_line(
                u(clone),
                &gd.items_template
            ));
        }
        assert_eq!(hh::ALL, HAPPY_HOUR.map(|(c, ..)| c));
    }

    /// Every look is a retail item of the same item type as the base, so the pack
    /// only re-points a copied row at art every client already has.
    #[test]
    fn a_look_of_another_item_type_is_refused() {
        // Watcher's Helm (armour) as the look of a Dragonbone Dagger (weapon).
        let reg: NewbladesContent = serde_json::from_str(&format!(
            r#"{{"prefix":"Newblades:","content":[{{"id":"nb-t","status":"t","itemClones":[{{
                "templateId":"c10e5e70-0000-4000-8000-0000000000b1",
                "baseTemplateId":"03b1e366-3d2a-48b8-99f2-f06be005e207",
                "lookTemplateId":"caba5e87-aac0-4745-b941-3b039fc19822","name":"x"}}]}}]}}"#
        ))
        .unwrap();
        assert!(reg.validate(&parsed()).unwrap_err().contains("item type"));
        // CONTROL: Witsplinter (a weapon) as the look passes.
        let ok: NewbladesContent = serde_json::from_str(
            r#"{"prefix":"Newblades:","content":[{"id":"nb-t","status":"t","itemClones":[{
                "templateId":"c10e5e70-0000-4000-8000-0000000000b1",
                "baseTemplateId":"03b1e366-3d2a-48b8-99f2-f06be005e207",
                "lookTemplateId":"3d9627f1-81db-496e-8769-6e545d779fa3","name":"x"}]}]}"#,
        )
        .unwrap();
        ok.validate(&parsed()).expect("same-type look is valid");
        let unknown: NewbladesContent = serde_json::from_str(
            r#"{"prefix":"Newblades:","content":[{"id":"nb-t","status":"t","itemClones":[{
                "templateId":"c10e5e70-0000-4000-8000-0000000000b1",
                "baseTemplateId":"03b1e366-3d2a-48b8-99f2-f06be005e207",
                "lookTemplateId":"00000000-0000-4000-8000-0000000000ff","name":"x"}]}]}"#,
        )
        .unwrap();
        assert!(unknown.validate(&parsed()).unwrap_err().contains("look"));
    }

    /// Event-only: no file the server draws loot, shop stock, chest contents,
    /// rewards or gifts from names any of the five. The registry is the one file
    /// allowed to. CONTROL: the scan does find the bases (retail gear that drops).
    #[test]
    fn no_loot_shop_chest_or_reward_source_lists_a_happy_hour_trophy() {
        let roots = [
            concat!(env!("CARGO_MANIFEST_DIR"), "/../deploy/static"),
            concat!(env!("CARGO_MANIFEST_DIR"), "/src"),
            concat!(env!("CARGO_MANIFEST_DIR"), "/../server/src"),
        ];
        let mut scanned = 0;
        let mut base_hits = 0;
        let mut stack: Vec<std::path::PathBuf> = roots.iter().map(Into::into).collect();
        while let Some(dir) = stack.pop() {
            for e in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = e.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                if path.extension().and_then(|x| x.to_str()) != Some("json")
                    || path.file_name().and_then(|x| x.to_str()) == Some("newblades_content.json")
                {
                    continue;
                }
                let Ok(text) = std::fs::read_to_string(&path) else {
                    continue;
                };
                scanned += 1;
                for (clone, base, _, name) in HAPPY_HOUR {
                    assert!(
                        !text.contains(clone),
                        "{name} ({clone}) is listed in {path:?}"
                    );
                    if text.contains(base) {
                        base_hits += 1;
                    }
                }
            }
        }
        assert!(scanned > 50, "scanned {scanned} json files");
        assert!(base_hits > 0, "CONTROL: the scan finds the retail bases");
    }

    fn repair() -> crate::features::repair::RepairData {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../deploy/static/");
        crate::features::repair::RepairData::from_json(
            &serde_json::from_str(
                &std::fs::read_to_string(format!("{dir}item_durability.json")).unwrap(),
            )
            .unwrap(),
            &serde_json::from_str(
                &std::fs::read_to_string(format!("{dir}repair_costs.json")).unwrap(),
            )
            .unwrap(),
        )
    }

    /// Improvable to Mythical (tempering level 10): the base's retail Tempering
    /// recipe has all ten levels (the client row copies the base's recipe pointer,
    /// and `craft.rs` charges by recipe id), and the clone's condition after every
    /// temper is its base's.
    #[test]
    fn every_happy_hour_trophy_tempers_to_mythical_like_its_base() {
        install_clone_bases(committed().clone_bases());
        let repair = repair();
        let raw: serde_json::Value =
            serde_json::from_str(include_str!("../tempering_inputs.json")).unwrap();
        for (clone, base, _, name) in HAPPY_HOUR {
            let (recipe_id, _) = raw["recipes"]
                .as_object()
                .unwrap()
                .iter()
                .find(|(_, r)| r["inputItemType"] == base)
                .unwrap_or_else(|| panic!("{name}: its base has a Tempering recipe"));
            let recipe_id = u(recipe_id);
            assert!(
                crate::features::tempering_inputs::inputs_for(&recipe_id, 10).is_some(),
                "{name}"
            );
            assert!(
                crate::features::tempering_inputs::inputs_for(&recipe_id, 11).is_none(),
                "{name}"
            );
            for level in 0..=10 {
                let b = repair.max_durability(u(base), level);
                assert!(b.is_some(), "{name}: base durability at {level}");
                assert_eq!(
                    repair.max_durability(u(clone), level),
                    b,
                    "{name} at {level}"
                );
            }
        }
        // Dragonbone tier: the cuirass is Dragonplate's 325 new.
        assert_eq!(
            repair.max_durability(u(hh::CHAMPIONS_BREASTPLATE), 0),
            Some(325.0)
        );
    }

    /// Enchantable with two guaranteed bonus enchantments: each clone draws from
    /// its base's secondary table, and Arcane II (what a Happy Hour gift line
    /// stamps) is exactly two secondaries.
    #[test]
    fn every_happy_hour_trophy_is_enchantable_at_arcane_two() {
        install_clone_bases(committed().clone_bases());
        let e: crate::static_data::EnchantingData =
            serde_json::from_str(include_str!("../../../deploy/static/enchanting.json")).unwrap();
        assert_eq!(hh::ARCANE_TIER, 2);
        assert_eq!(
            e.arcane_tier_count_odds[&hh::ARCANE_TIER],
            vec![0.0, 0.0, 1.0]
        );
        for (clone, base, _, name) in HAPPY_HOUR {
            let t = e
                .table_for(&u(clone))
                .unwrap_or_else(|| panic!("{name} has a table"));
            assert!(
                std::ptr::eq(t, e.table_for(&u(base)).unwrap()),
                "{name}: the base's table"
            );
            assert!(
                t.properties.len() >= 2,
                "{name}: room for two distinct secondaries"
            );
        }
        // CONTROL: an unregistered uid has no table.
        assert!(
            e.table_for(&u("c10e5e70-0000-4000-8000-0000000000ee"))
                .is_none()
        );
    }

    /// The grant a Happy Hour gift will make: one gear instance per line, new, at
    /// the base's full durability, carrying Arcane II and no enchantment.
    #[test]
    fn a_happy_hour_gift_line_grants_a_blank_arcane_two_instance() {
        install_clone_bases(committed().clone_bases());
        let repair = repair();
        for (clone, base, _, name) in HAPPY_HOUR {
            let line: crate::static_data::GiftItem = serde_json::from_value(serde_json::json!({
                "itemTemplateId": clone, "quantity": 1, "arcaneTier": hh::ARCANE_TIER
            }))
            .unwrap();
            let got = crate::features::gifts::gear_instance(&line, &repair);
            assert_eq!(got.item.item_template_id, u(clone), "{name}");
            assert_eq!(got.item.arcane_tier, Some(2), "{name}");
            assert_eq!(got.item.tempering_level, 0);
            assert!(got.item.properties.enchanting.is_empty());
            assert_eq!(
                Some(got.item.durability),
                repair.max_durability(u(base), 0),
                "{name}"
            );
        }
    }
}
