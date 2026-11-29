#!/usr/bin/env python3
"""Emit blades_lib/src/item_required_levels.json: the APK's `requiredLevel` for
every GEAR item template (weapons, armour, shields, rings, necklaces).

WHY (#339/#354/#366). A Legendary chest pays two gear slots, and retail chose
each slot's material tier from the buyer's level: slot 1 the tier unlocked at
that level, slot 0 the tier below (or the same tier once the buyer is a few
levels past the unlock). The corpus groups buyers into wide level bands, so the
composer needs each part's tier to pick parts at the buyer's own level rather
than anywhere in the band. `requiredLevel` IS that tier's unlock level (1, 8, 13,
18, 23, 28, 33, 39, 45) -- the number the gear UI shows.

WHY EVERY GEAR TEMPLATE (#675). Retail never dropped gear above the CHARACTER's
level: 1,135 retail enemy-drop gear items, none above the character's level. Our
enemy, treasury-chest and store-band draws are capped the same way
(`loot_level::gear_cap`), which needs the required level of every template any
corpus pays, not only the store chests'.

Source: reference/game-defs/items.json in blades-capture (extracted from the APK
ItemTemplate lists by reference/game-defs/extract/x_items.py). Nothing authored.

usage: extract_item_required_levels.py <items.json> <out.json> [<corpus.json> ...]

Every `itemTemplateId` named in a corpus file (enemy_loot.json, chest_loots.json,
store_bundle_loot.json, ...) must be covered, or the script fails. As shipped:

  script/extract_item_required_levels.py <capture>/reference/game-defs/items.json \
    blades_lib/src/item_required_levels.json blades_lib/src/enemy_loot.json \
    deploy/static/chest_loots.json blades_lib/src/store_bundle_loot.json
"""
import json, re, sys

# ItemTemplate `type`: 2 weapon, 3 armour, 9 shield, 10 ring, 11 necklace.
GEAR_TYPES = {2, 3, 9, 10, 11}


def main(items_path, out_path, *corpus_paths):
    items = json.load(open(items_path))
    gear = {t: v for t, v in items.items() if v.get("type") in GEAR_TYPES}
    named = set()
    for path in corpus_paths:
        named |= set(re.findall(r'"itemTemplateId":\s*"([0-9a-f-]{36})"', open(path).read()))
    missing = sorted(t for t in named if t not in gear or "requiredLevel" not in gear[t])
    if missing:
        sys.exit(f"{len(missing)} corpus templates have no APK gear requiredLevel: {missing[:5]}")
    out = {
        "_meta": {
            "description": "APK ItemTemplate.requiredLevel for every gear template "
            "(weapon, armour, shield, ring, necklace).",
            "source": "blades-capture reference/game-defs/items.json (APK ItemTemplate lists)",
            "generator": "script/extract_item_required_levels.py",
        },
        "requiredLevel": {t: gear[t]["requiredLevel"] for t in sorted(gear)},
    }
    with open(out_path, "w") as f:
        json.dump(out, f, indent=1, sort_keys=False)
        f.write("\n")
    print(f"wrote {len(gear)} templates to {out_path} ({len(named)} corpus templates covered)")


if __name__ == "__main__":
    main(*sys.argv[1:])
