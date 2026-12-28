#!/usr/bin/env python3
"""Give a Hero's item enchanted BEFORE it was Arcane II its missing bonus
enchantments (tracker #941/#942), for review, and (only with --apply) write it.

What happened. On 2026-12-27 Dagmar (Lil Dag) enchanted her Hero's Helm,
Champion's Breastplate and Hero's Blade at 21:05 UTC, after the server had made
them instances (promote_legacy_gift_gear, 21:01) but while they still carried
no `arcaneTier`. The arena's own log of those rolls says so:

    template=8e5de5ea… (Helm)      arcane_tier=none count=0 secondaries=[]
    template=18624068… (Champion)  arcane_tier=none count=2 secondaries=[…]
    template=81ad6e0a… (Blade)     arcane_tier=none count=2 secondaries=[…]

so each drew its bonus-enchantment COUNT from the plain item odds instead of
Arcane II's "exactly 2". repair_hero_items_940.py then stamped `arcaneTier: 2`
and kept the enchantments. The Breastplate and Blade happened to roll two; the
Helm has its primary only. An enchanted Arcane item no longer shows "of Assured
Imbuement", so she sees no assured secondaries at all (#941). Every Hero's
item enchanted after the fix rolled `arcane_tier=2 count=2` (Óðinn 22:07,
Ravena 01:32), so this is a one-off.

What this does. Every Hero's item instance (backpack or equipped, every
character) with `arcaneTier` 2 and 1 or 2 ENCHANTING entries gets the
secondaries it is short of (an Arcane II enchant has exactly 1 + 2), drawn the
way the arena draws them: from the item's secondary table in
`deploy/static/enchanting.json` (the base template's table), weight > 0, not
the primary and not one it already has, at the primary's tier. The draw is
seeded by the item id, so a re-run plans the same result. Unenchanted Hero's
items (Meryl Andra's Blade) are left alone: Arcane II unenchanted is exactly
retail ("The Hero's Blade of Assured Imbuement"); she gets her two when she
enchants it.

Read-only unless --apply; --apply writes every change in ONE transaction, each
row guarded by the md5 of the inventory it planned against (see
repair_hero_items_940.py). The player should fully restart the game afterwards.

Runs ON the arena box (psql through the arena-db container by default):

    python3 repair_hero_items_942.py            # plan, changes nothing
    python3 repair_hero_items_942.py --apply    # write it

Python 3.9, standard library only.
"""

import argparse
import json
import os
import random
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

import repair_hero_items_940 as r940  # noqa: E402  (Db, update_script, names)

HEROES = {
    "a9481642-c956-5ceb-acc8-ed4a750a77e3": ("The Hero's Knife", "03b1e366-3d2a-48b8-99f2-f06be005e207"),
    "b3d0592d-7fd6-5f2f-9a80-7756e5d450de": ("The Hero's Claymore", "dad106ff-62e9-4d23-b7a7-e897b554bd5d"),
    "81ad6e0a-19e6-5939-8f14-2e7068c45471": ("The Hero's Blade", "c4e077d7-2a55-4b4d-a5b8-bcec9121d3d6"),
    "8e5de5ea-6a95-5055-a849-56c885770ab8": ("The Hero's Helm", "a7630f30-40c4-4485-afee-eeeb95fb397d"),
    "18624068-5e2e-5ee1-b7cb-04bf4aac4827": ("Champion's Breastplate", "b0af182d-d15f-4fed-8be5-b09a3ee02eb2"),
}
ARCANE_TIER = 2
SECONDARIES = 2  # Arcane II: "guaranteed to receive exactly 2 bonus enchantments"


def instances(inv):
    """(where, item dict) for every gear instance in a stored inventory."""
    items = ((inv.get("backpack") or {}).get("items")) or []
    if isinstance(items, dict):
        items = list(items.values())
    for it in items:
        yield "backpack", it
    eq = ((inv.get("loadout") or {}).get("equippedItems")) or {}
    for slot, it in eq.items():
        yield "equipped " + slot, it


def table_for(enchanting, template):
    base = HEROES[template][1]
    i = enchanting["templates"].get(base)
    return None if i is None else enchanting["secondaryTables"][i]


def complete(item, enchanting):
    """The secondaries to add to `item`, or [] when it needs none."""
    t = item.get("itemTemplateId")
    if t not in HEROES or item.get("arcaneTier") != ARCANE_TIER:
        return []
    ench = ((item.get("properties") or {}).get("ENCHANTING")) or []
    if not 1 <= len(ench) <= SECONDARIES:
        return []
    table = table_for(enchanting, t)
    if table is None:
        sys.exit("%s: no secondary table for its base %s" % (HEROES[t][0], HEROES[t][1]))
    have = {e["id"] for e in ench}
    pool = [(p["id"], p["weight"]) for p in table["properties"]
            if p["weight"] > 0 and p["id"] not in have]
    rng = random.Random(item["id"])
    out = []
    for _ in range(SECONDARIES + 1 - len(ench)):
        if not pool:
            break
        total = sum(w for _, w in pool)
        x, acc = rng.random() * total, 0.0
        for i, (pid, w) in enumerate(pool):
            acc += w
            if x < acc:
                break
        out.append({"id": pool.pop(i)[0], "tier": ench[0]["tier"]})
    return out


def plan(rows, enchanting):
    changes, lines = [], []
    for cid, name, md5, inv_text in rows:
        inv = json.loads(inv_text)
        touched = False
        for where, it in instances(inv):
            add = complete(it, enchanting)
            if not add:
                continue
            ench = it["properties"]["ENCHANTING"]
            lines.append("%s (%s) %s %s %s: %d enchant(s) -> + %s" % (
                name, cid, where, HEROES[it["itemTemplateId"]][0], it["id"], len(ench),
                ", ".join("%s T%d" % (e["id"], e["tier"]) for e in add)))
            ench.extend(add)
            touched = True
        if touched:
            changes.append({"id": cid, "md5": md5, "inventory": inv})
    return changes, lines


SQL = """
SELECT id, COALESCE(character->>'name', ''), md5(inventory::text), inventory::text
  FROM characters
 WHERE inventory::text ~ '(%s)'
 ORDER BY id
""" % "|".join(HEROES)


def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    p.add_argument("--psql", default="docker exec -i arena-db psql -U blades -d blades")
    p.add_argument("--static", default=os.path.join(HERE, "..", "deploy", "static"))
    p.add_argument("--apply", action="store_true", help="write the plan (default: dry run)")
    a = p.parse_args(argv)
    with open(os.path.join(a.static, "enchanting.json")) as fh:
        enchanting = json.load(fh)
    db = r940.Db(a.psql)
    changes, lines = plan(db.rows(SQL), enchanting)
    for line in lines:
        print(line)
    if not changes:
        print("nothing to repair")
        return 0
    if not a.apply:
        print("dry run: %d character(s) would change; --apply to write" % len(changes))
        return 0
    db.execute(r940.update_script(changes))
    print("applied: %d character(s); ask them to fully restart the game" % len(changes))
    return 0


if __name__ == "__main__":
    sys.exit(main())
