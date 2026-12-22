//! Dialogue gifts — the items an NPC hands the player in a conversation
//! (`GiftItemNode` with `ItemReceiver` Player), claimed through the global-gift
//! endpoint (`POST /…/globalgifts/{id}`).
//!
//! Retail's `GiftItemNode.OnExecute@0x1a3b4cc` only calls `IInventory.TryAdd` on
//! the player's inventory and sends no request of its own; the one dungeon
//! request that adds items (`loot_collected`) is keyed on a spawned loot source
//! and is sent only by the loot handlers. With no traced server path, the gift is
//! a global gift the server defines, so a client cannot mint an arbitrary item.
//!
//! The gift id is derived, not stored: [`gift_id`] of the dialogue, the gifted
//! template and the quest the conversation runs in. The server recognises an id
//! only for a quest the claiming character holds, and each id claims once — so a
//! repeatable procedural quest pays its gift once per quest instance, never more.
//!
//! The client computes the same id: the three ids' 16 bytes XORed, then the
//! UUID version nibble set to 8 and the variant bits to `10` (RFC 9562 UUIDv8).

use uuid::Uuid;

use crate::static_data::{GiftDef, GiftItem};

/// One `GiftItemNode` with a Player receiver whose item is not a DungeonItem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DialogueGift {
    /// The dialogue's `_uid` (Dialogue.json).
    pub dialogue: Uuid,
    /// The gifted template (`Item._uid`).
    pub item_template: Uuid,
    /// The node's `Count`.
    pub count: u64,
}

/// Every such node in retail's 851 dialogues: one. `TrollHunterRescueDialogue`
/// (node 4) gives a potion in the procedural TrollHunter rescue job. The other
/// 14 gift nodes give the Door Key, a DungeonItem that never leaves the run.
pub const DIALOGUE_GIFTS: &[DialogueGift] = &[DialogueGift {
    dialogue: Uuid::from_u128(0x4bad315f_5f0d_4304_82b7_5dba2ed80a53),
    item_template: Uuid::from_u128(0xf9d2869a_a517_4080_abac_be6af47e5556),
    count: 1,
}];

/// The global-gift id of a dialogue's gift inside one quest.
pub fn gift_id(dialogue: Uuid, item_template: Uuid, quest: Uuid) -> Uuid {
    let (d, i, q) = (
        dialogue.as_bytes(),
        item_template.as_bytes(),
        quest.as_bytes(),
    );
    let mut b = [0u8; 16];
    for k in 0..16 {
        b[k] = d[k] ^ i[k] ^ q[k];
    }
    b[6] = (b[6] & 0x0f) | 0x80;
    b[8] = (b[8] & 0x3f) | 0x80;
    Uuid::from_bytes(b)
}

/// The dialogue gift `id` names among `quests` (the claiming character's own),
/// as a one-shot, always-open global gift. `None` for any other id.
pub fn resolve(id: Uuid, quests: &[Uuid]) -> Option<GiftDef> {
    for g in DIALOGUE_GIFTS {
        for &q in quests {
            if gift_id(g.dialogue, g.item_template, q) == id {
                return Some(GiftDef {
                    global_gift_id: id,
                    items: vec![GiftItem {
                        item_template_id: g.item_template,
                        quantity: g.count,
                        arcane_tier: None,
                        enchanting: Vec::new(),
                        jewel_grade: None,
                    }],
                    chests: Vec::new(),
                    start_time: 0,
                    end_time: 0,
                    claim_count_limit: 1,
                    description: None,
                });
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::gifts::{self, GiftError};

    const QUEST: Uuid = Uuid::from_u128(0x11111111_2222_4333_8444_555555555555);

    #[test]
    fn the_id_is_a_v8_uuid_and_matches_the_client_vector() {
        let g = DIALOGUE_GIFTS[0];
        let id = gift_id(g.dialogue, g.item_template, QUEST);
        assert_eq!(id.get_version_num(), 8);
        assert_eq!(id.get_variant(), uuid::Variant::RFC4122);
        // The same vector is checked by hand against client6's DialogueGiftId:
        // 4bad315f…^f9d2869a…^11111111… with the version and variant bits set.
        assert_eq!(id.to_string(), "a36ea6d4-d838-80b7-ad5f-b6858ff30a50");
    }

    #[test]
    fn a_gift_resolves_only_for_a_quest_the_character_holds() {
        let g = DIALOGUE_GIFTS[0];
        let id = gift_id(g.dialogue, g.item_template, QUEST);
        let def = resolve(id, &[Uuid::from_u128(7), QUEST]).expect("held quest");
        assert_eq!(def.global_gift_id, id);
        assert_eq!(def.items.len(), 1);
        assert_eq!(def.items[0].item_template_id, g.item_template);
        assert_eq!(def.items[0].quantity, 1);
        assert!(
            resolve(id, &[Uuid::from_u128(7)]).is_none(),
            "another quest"
        );
        assert!(resolve(id, &[]).is_none(), "no quests");
    }

    #[test]
    fn another_template_or_dialogue_is_not_a_gift() {
        let g = DIALOGUE_GIFTS[0];
        let gems = Uuid::from_u128(0xdeadbeef);
        assert!(resolve(gift_id(g.dialogue, gems, QUEST), &[QUEST]).is_none());
        assert!(resolve(gift_id(gems, g.item_template, QUEST), &[QUEST]).is_none());
    }

    #[test]
    fn each_quest_pays_once() {
        let g = DIALOGUE_GIFTS[0];
        let other = Uuid::from_u128(0x99);
        let a = gift_id(g.dialogue, g.item_template, QUEST);
        let b = gift_id(g.dialogue, g.item_template, other);
        assert_ne!(a, b, "a new job instance is a new gift");
        let def = resolve(a, &[QUEST]).unwrap();
        assert!(gifts::can_claim(&def, 0, 1_800_000_000).is_ok());
        assert_eq!(
            gifts::can_claim(&def, 1, 1_800_000_000),
            Err(GiftError::LimitReached)
        );
    }
}
