#!/usr/bin/env python3
"""Give an enchanted Hero's item the two bonus enchantments Arcane II guarantees
(tracker #728), for review, and (only with --apply) write them.

What went wrong. On 2026-12-27 the arena ran a server older than #890 for a few
minutes after the clone registry was loaded. Its legacy-stack promotion turned
Dagmar's Hero's items into instances WITHOUT `arcaneTier` (21:01 UTC). She
enchanted all three at 21:05, before the #940 repair stamped Arcane II (~21:07)
and kept the enchantments she already had. A tierless item rolls the plain
secondary odds: the Blade and the Breastplate happened to draw two bonus
enchantments, the Helm drew none (Fortify Health only), so it is the one item on
prod that is Arcane II with a single enchantment. The server now restores the
tier before an enchant rolls; this script finishes the items rolled before that.

For every live character row (or only --character), every Hero's item instance
(backpack or equipped) that is enchanted but has fewer than 1 + 2 enchantments:

  * keeps its primary (and any secondary it has), at their tiers;
  * draws the missing secondaries the way the server does
    (`roll_enchant`): without replacement from the item's secondary table (its
    base template's, `enchanting.json`), never the primary or one it already
    has, each at the primary's tier, weights from the APK table or 1 each when
    an `enchant_tuning.json` `uniformSecondaryPools` rule covers the table;
  * sets `arcaneTier` 2 if it is missing.

The draw is seeded by the item id, so the plan you read is exactly what --apply
writes. An unenchanted Hero's item is left alone: its next enchant rolls two.
Saved alt versions (`character_versions`) are reported, never changed.

Read-only unless --apply. --apply writes every changed row in ONE transaction,
each guarded by the md5 of the inventory it planned against: if a row changed
since (the player was playing), nothing is written and it says so; run again.
The player should restart the game afterwards so the client reloads the backpack.

Runs ON the arena box (psql through the arena-db container by default):

    python3 complete_hero_enchants_728.py --static ~/blades-server/deploy/static
    python3 complete_hero_enchants_728.py --static ... --apply

Python 3.9, standard library only.
"""

import argparse
import copy
import json
import os
import random
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

from repair_hero_items_940 import (  # noqa: E402  (same directory)
    ARCANE_TIER,
    HERO_TEMPLATES,
    NAMES,
    Db,
    q,
    update_script,
)

SECONDARIES = ARCANE_TIER  # Arcane II: exactly two bonus enchantments


def load_static(static_dir):
    def read(name, required=True):
        path = os.path.join(static_dir, name)
        if not required and not os.path.exists(path):
            return {}
        with open(path) as fh:
            return json.load(fh)

    content = read("newblades_content.json")
    bases = {}
    for entry in content.get("content", []):
        for c in entry.get("itemClones", []):
            bases[c["templateId"]] = c["baseTemplateId"]
    missing = [t for t in HERO_TEMPLATES if t not in bases]
    if missing:
        sys.exit("newblades_content.json in %s lacks %s: wrong --static dir?" % (static_dir, missing))
    enchanting = read("enchanting.json")
    tuning = read("enchant_tuning.json", required=False)
    tables = {}
    for t in HERO_TEMPLATES:
        idx = enchanting.get("templates", {}).get(bases[t])
        if idx is None:
            sys.exit("enchanting.json has no secondary table for %s (base of %s)" % (bases[t], NAMES[t]))
        tables[t] = enchanting["secondaryTables"][idx]
    return {"tables": tables, "uniform": tuning.get("uniformSecondaryPools") or []}


def rule_matches(rule, table):
    """enchant_tuning TableMatch::matches."""
    if table.get("itemType") != rule.get("itemType"):
        return False
    for key in ("weaponType", "equipmentSlot"):
        if rule.get(key) is not None and table.get(key) != rule[key]:
            return False
    return True


def secondary_pool(static, template, exclude):
    table = static["tables"][template]
    uniform = any(rule_matches(r, table) for r in static["uniform"])
    return [(p["id"], 1.0 if uniform else float(p["weight"]))
            for p in table.get("properties", [])
            if float(p.get("weight", 0)) > 0 and p["id"] not in exclude]


def weighted_pick(rng, pool):
    total = sum(w for _, w in pool)
    if total <= 0:
        return None
    x = rng.random() * total
    for i, (_, w) in enumerate(pool):
        x -= w
        if x < 0:
            return i
    return len(pool) - 1


def complete_item(static, item, where, actions):
    """Add the missing secondaries to one Hero's item instance, in place."""
    t = item.get("itemTemplateId")
    if t not in HERO_TEMPLATES:
        return
    props = item.get("properties")
    ench = (props or {}).get("ENCHANTING") or []
    if not ench or len(ench) >= 1 + SECONDARIES:
        return
    primary = ench[0]
    tier = primary.get("tier")
    rng = random.Random("728:" + str(item.get("id")))
    pool = secondary_pool(static, t, {p.get("id") for p in ench})
    added = []
    while len(ench) + len(added) < 1 + SECONDARIES:
        i = weighted_pick(rng, pool)
        if i is None:
            break
        pid, _ = pool.pop(i)
        added.append({"id": pid, "tier": tier})
    if not added:
        actions.append("%s %s %s: no secondary left to draw (table exhausted)" % (
            where, NAMES[t], item.get("id")))
        return
    props["ENCHANTING"] = list(ench) + added
    actions.append("%s %s %s: ENCHANTING %s -> %s" % (
        where, NAMES[t], item.get("id"),
        [p.get("id") for p in ench], [p["id"] for p in props["ENCHANTING"]]))
    if item.get("arcaneTier") is None:
        item["arcaneTier"] = ARCANE_TIER
        actions.append("%s %s %s: arcaneTier None -> %d" % (where, NAMES[t], item.get("id"), ARCANE_TIER))


def plan_row(static, inv):
    new = copy.deepcopy(inv)
    actions = []
    for it in ((new.get("backpack") or {}).get("items") or []):
        complete_item(static, it, "backpack", actions)
    eq = (new.get("loadout") or {}).get("equippedItems")
    for it in (eq.values() if isinstance(eq, dict) else eq or []):
        complete_item(static, it, "equipped", actions)
    return new, actions


def hero_filter_sql():
    return " OR ".join("inventory::text LIKE %s" % q("%" + t + "%") for t in HERO_TEMPLATES)


def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    p.add_argument("--psql", default="docker exec -i arena-db psql -U blades -d blades")
    p.add_argument("--static", default=os.path.join(HERE, "..", "deploy", "static"),
                   help="dir with newblades_content.json, enchanting.json, enchant_tuning.json")
    p.add_argument("--character", action="append", default=[],
                   help="only this character id (repeatable); default every row holding a Hero's item")
    p.add_argument("--apply", action="store_true", help="write the change (default: plan only)")
    args = p.parse_args(argv)

    static = load_static(args.static)
    db = Db(args.psql)
    where = "(%s)" % hero_filter_sql()
    if args.character:
        where += " AND id IN (%s)" % ", ".join(q(c) for c in args.character)
    rows = db.rows("SELECT id, user_id, md5(inventory::text), inventory::text FROM characters "
                   "WHERE %s ORDER BY id" % where)
    changes = []
    for cid, user, md5, inv_text in rows:
        new_inv, actions = plan_row(static, json.loads(inv_text))
        if actions:
            print("character %s (account %s):" % (cid, user))
            for a in actions:
                print("  - %s" % a)
            changes.append({"id": cid, "md5": md5, "inventory": new_inv})
    vwhere = "(%s)" % hero_filter_sql()
    for vid, vchar, vname, vinv in db.rows(
            "SELECT id, character_id, name, inventory::text FROM character_versions WHERE %s" % vwhere):
        _, actions = plan_row(static, json.loads(vinv))
        if actions:
            print("note: saved version %s (%s, %s) has a short Hero's enchant: not changed" % (
                vid, vname, vchar))

    if not changes:
        print("nothing to complete (%d row(s) holding a Hero's item checked)" % len(rows))
        return 0
    if not args.apply:
        print("\n%d character row(s) would change. Re-run with --apply to write." % len(changes))
        return 0
    db.execute(update_script(changes))
    print("\napplied: %d character row(s). Ask the player(s) to restart the game." % len(changes))
    return 0


if __name__ == "__main__":
    sys.exit(main())
