#!/usr/bin/env python3
"""Emit server/src/arena/combat/grade_bonus_inputs.json: the two inputs of the
client's jewellery bonus-rank formula that `loadout::grade_bonus_ranks` used to
pin at a measured constant (report #705).

`AbilityBonusRanksBonusInstance$$InitializeData@0x1E827CC` computes

    bonusRanks = FloorToInt((item._template._tier - ability._bonusRanksOffset)
                            / BONUS_RANKS_DIVISOR) + (int) xValueByTier[tier]

with BONUS_RANKS_DIVISOR = 3. `_tier` is `ItemTemplate._tier` (dump 0x70) and
`_bonusRanksOffset` is `LearnableAbility._bonusRanksOffset` (dump 0x3C). Both are
shipped data, so this script carries them instead of a constant.

Source: blades-capture reference/game-defs/items.json (APK ItemTemplate lists,
x_items.py, field `tier` = `_tier`) and abilities_full.json (field
`bonus_ranks_offset`). Nothing authored.

usage: extract_grade_bonus_inputs.py <items.json> <abilities_full.json> <out.json>
"""
import json, sys

# ItemTemplate `type`: 10 ring, 11 necklace -- the two grade-property lists
# (RingGradePropertyList, NecklaceGradePropertyList).
JEWELLERY_TYPES = {10, 11}


def main(items_path, abilities_path, out_path):
    items = json.load(open(items_path))
    abilities = json.load(open(abilities_path))
    tiers = {t: v["tier"] for t, v in sorted(items.items())
             if v.get("type") in JEWELLERY_TYPES and isinstance(v.get("tier"), int)}
    offsets = {u: v["bonus_ranks_offset"] for u, v in sorted(abilities.items())
               if isinstance(v.get("bonus_ranks_offset"), int)}
    if len(tiers) < 30 or len(offsets) < 60:
        sys.exit(f"suspiciously few rows: {len(tiers)} jewellery tiers, {len(offsets)} offsets")
    out = {
        "_meta": {
            "description": "Inputs of the jewellery bonus-rank formula "
            "FloorToInt((template _tier - ability _bonusRanksOffset) / 3) + xValueByTier[tier] "
            "(AbilityBonusRanksBonusInstance.InitializeData@0x1E827CC).",
            "source": "blades-capture reference/game-defs/items.json (tier) and "
            "abilities_full.json (bonus_ranks_offset), both from the APK",
            "generator": "script/extract_grade_bonus_inputs.py",
        },
        "jewelleryTemplateTier": tiers,
        "abilityBonusRanksOffset": offsets,
    }
    with open(out_path, "w") as f:
        json.dump(out, f, indent=1)
        f.write("\n")
    print(f"wrote {len(tiers)} jewellery tiers and {len(offsets)} ability offsets to {out_path}")


if __name__ == "__main__":
    main(*sys.argv[1:])
