#!/usr/bin/env python3
"""Repair the Free-for-All Hero's items (tracker #940/#941/#731), for review,
and (only with --apply) write the repaired inventories.

What went wrong. The first Free-for-All prizes (2026-12-27) were minted while
the server had not loaded the five clone templates from
`newblades_content.json` (game data on the box, shipped by `arena.sh static`,
not by a merge). An unknown template's gift line is paid as a counted
STACKABLE (`backpack.stackableItems`), the #194 shape: no instance id, no
durability, no `arcaneTier`. The client draws it with the right name and look,
but:

  * its stats and the two guaranteed bonus enchantments are missing (#731);
  * enchanting it sends `POST /crafts` with no `itemId`, and the server's
    plain-craft path minted the CAPTURED retail job of that enchant recipe
    instead — Fortify Health T10 = an Iron Helmet with Fortify Health + 1
    secondary, Frost Damage T10 = a Dragonbone Dagger with Frost + 2
    secondaries — for free, on every try, leaving the Hero's item where it was
    (#940);
  * the arena menu sees equipped gear it cannot repair (#941).

The server fix (fork PR for #940) holds Hero's items while the registry is
missing, refuses an enchant without an item, and promotes a Hero's stack to an
Arcane II instance on the next full inventory fetch once the registry loads.
This script does the same repair now, for every Free-for-All winner, plus what
the server cannot know:

  1. every Hero's item held as a stack becomes that many instances: Arcane II,
     temper 0, full durability of its base (Dragonplate/Dragonbone), no enchant;
  2. every Hero's item instance (backpack or equipped) gets Arcane II and, if it
     has none, full durability; enchantments it already carries are KEPT;
  3. a Hero's item the winner's granted gift paid but the account no longer
     holds (anywhere live: backpack, stack, equipped, owed in
     `deferredGiftGear`) is re-minted on the prize character;
  4. the captured-job copies the broken enchants minted (an item whose template
     AND exact enchant set equal one `recipes.json` enchant/temper job) are
     REMOVED from the backpack. They cost the player nothing (that path charged
     no inputs) and are retail outcomes of other players' items. --keep-bogus
     leaves them. An equipped one is never removed, only reported.

Hero's items in a non-live alt's saved version (`character_versions`) are
reported, never changed: the alt carries them back when it is played.

Read-only unless --apply. --apply writes every changed row in ONE transaction,
each guarded by the md5 of the inventory it planned against: if any row changed
since (the player was playing), nothing is written and it says so — run again.
Players should restart the game afterwards so the client reloads its backpack.

Runs ON the arena box (psql through the arena-db container by default):

    python3 repair_hero_items_940.py                 # plan, changes nothing
    python3 repair_hero_items_940.py --apply         # write it

Python 3.9, standard library only.
"""

import argparse
import copy
import csv
import io
import json
import os
import shlex
import subprocess
import sys
import uuid
from collections import Counter

HERE = os.path.dirname(os.path.abspath(__file__))

# blades_lib newblades_content::happy_hour_trophies
HEROS_KNIFE = "a9481642-c956-5ceb-acc8-ed4a750a77e3"
HEROS_CLAYMORE = "b3d0592d-7fd6-5f2f-9a80-7756e5d450de"
HEROS_BLADE = "81ad6e0a-19e6-5939-8f14-2e7068c45471"
HEROS_HELM = "8e5de5ea-6a95-5055-a849-56c885770ab8"
CHAMPIONS_BREASTPLATE = "18624068-5e2e-5ee1-b7cb-04bf4aac4827"
HERO_TEMPLATES = (HEROS_KNIFE, HEROS_CLAYMORE, HEROS_BLADE, HEROS_HELM, CHAMPIONS_BREASTPLATE)
ARCANE_TIER = 2
NAMES = {
    HEROS_KNIFE: "The Hero's Knife",
    HEROS_CLAYMORE: "The Hero's Claymore",
    HEROS_BLADE: "The Hero's Blade",
    HEROS_HELM: "The Hero's Helm",
    CHAMPIONS_BREASTPLATE: "Champion's Breastplate",
}
# craft.rs item_mod_crafting_type: enchant, temper
MOD_CRAFTING_TYPES = ("aaef180b-8ee7-474a-a7eb-0156aa5529ba", "06c8087b-ede4-4ce7-8103-6c2067d18498")


# ------------------------------------------------------------------ static data

def load_static(static_dir):
    def read(name):
        with open(os.path.join(static_dir, name)) as fh:
            return json.load(fh)

    content = read("newblades_content.json")
    bases = {}
    for entry in content.get("content", []):
        for c in entry.get("itemClones", []):
            bases[c["templateId"]] = c["baseTemplateId"]
    missing = [t for t in HERO_TEMPLATES if t not in bases]
    if missing:
        sys.exit("newblades_content.json in %s lacks %s: wrong --static dir?" % (static_dir, missing))
    durability = read("item_durability.json")
    max_dur = {}
    for t in HERO_TEMPLATES:
        ladder = durability.get(bases[t])
        if not ladder:
            sys.exit("item_durability.json has no ladder for %s (base of %s)" % (bases[t], NAMES[t]))
        max_dur[t] = {int(k): float(v) for k, v in ladder.items()}
    return {"max_durability": max_dur, "bogus": bogus_signatures(read("recipes.json"))}


def enchant_key(item):
    props = item.get("properties") or {}
    ench = props.get("ENCHANTING") or []
    return tuple(sorted(p.get("id", "") for p in ench))


def bogus_signatures(recipes):
    """(template, sorted enchant ids) of every captured enchant/temper job: what
    the plain-craft path minted for an enchant with no itemId."""
    out = {}
    for recipe_id, r in recipes.items():
        if r.get("craftingTypeId") not in MOD_CRAFTING_TYPES:
            continue
        for it in (r.get("results") or {}).get("items") or []:
            key = enchant_key(it)
            if key:
                out[(it["itemTemplateId"], key)] = recipe_id
    return out


def full_durability(static, template, temper):
    ladder = static["max_durability"][template]
    return ladder[min(max(int(temper or 0), 0), 10)]


# ------------------------------------------------------------------ planning

def new_instance(static, template, new_id):
    return {
        "id": new_id(),
        "itemTemplateId": template,
        "temperingLevel": 0,
        "durability": full_durability(static, template, 0),
        "properties": {"ENCHANTING": [], "GRADING": []},
        "arcaneTier": ARCANE_TIER,
    }


def equipped_entries(inv):
    eq = ((inv.get("loadout") or {}).get("equippedItems"))
    if isinstance(eq, dict):
        return list(eq.values())
    if isinstance(eq, list):
        return eq
    return []


def fix_instance(static, item, where, actions):
    """Arcane II and, when missing, full durability. Enchantments are kept."""
    t = item["itemTemplateId"]
    if item.get("arcaneTier") != ARCANE_TIER:
        actions.append("%s %s %s: arcaneTier %r -> %d" % (where, NAMES[t], item.get("id"),
                                                           item.get("arcaneTier"), ARCANE_TIER))
        item["arcaneTier"] = ARCANE_TIER
    dur = item.get("durability")
    if not isinstance(dur, (int, float)) or dur <= 0:
        full = full_durability(static, t, item.get("temperingLevel", 0))
        actions.append("%s %s %s: durability %r -> %s" % (where, NAMES[t], item.get("id"), dur, full))
        item["durability"] = full
    if "temperingLevel" not in item:
        item["temperingLevel"] = 0
    if not isinstance(item.get("properties"), dict):
        item["properties"] = {"ENCHANTING": [], "GRADING": []}


def held_heroes(inv, server_state):
    """Count of each Hero's template the row holds, anywhere live."""
    held = Counter()
    bp = inv.get("backpack") or {}
    for it in bp.get("items") or []:
        if it.get("itemTemplateId") in HERO_TEMPLATES:
            held[it["itemTemplateId"]] += 1
    for st in bp.get("stackableItems") or []:
        if st.get("itemTemplateId") in HERO_TEMPLATES:
            held[st["itemTemplateId"]] += int(st.get("count") or 0)
    for e in equipped_entries(inv):
        if e.get("itemTemplateId") in HERO_TEMPLATES:
            held[e["itemTemplateId"]] += 1
    for d in (server_state or {}).get("deferredGiftGear") or []:
        if d.get("itemTemplateId") in HERO_TEMPLATES:
            held[d["itemTemplateId"]] += int(d.get("quantity") or 0)
    return held


def plan_row(static, inv, owed, new_id, remove_bogus=True):
    """Repair one character's inventory (a deep copy). `owed` is a Counter of
    Hero's templates to re-mint on this row. Returns (new_inventory, actions)."""
    inv = copy.deepcopy(inv)
    actions = []
    bp = inv.setdefault("backpack", {})
    items = bp.setdefault("items", [])
    stacks = bp.get("stackableItems") or []

    # 1. stacks -> instances
    kept = []
    for st in stacks:
        t = st.get("itemTemplateId")
        if t in HERO_TEMPLATES:
            n = int(st.get("count") or 0)
            for _ in range(n):
                item = new_instance(static, t, new_id)
                items.append(item)
            actions.append("stack %s x%d -> %d Arcane II instance(s)" % (NAMES[t], n, n))
        else:
            kept.append(st)
    bp["stackableItems"] = kept

    # 2. instances
    for it in items:
        if it.get("itemTemplateId") in HERO_TEMPLATES:
            fix_instance(static, it, "backpack", actions)
    for e in equipped_entries(inv):
        if e.get("itemTemplateId") in HERO_TEMPLATES:
            fix_instance(static, e, "equipped", actions)

    # 3. re-mint what the gift paid and the account lost
    for t in HERO_TEMPLATES:
        for _ in range(owed.get(t, 0)):
            items.append(new_instance(static, t, new_id))
            actions.append("re-mint %s (paid by the prize, no longer held)" % NAMES[t])

    # 4. captured-job copies
    survivors = []
    for it in items:
        sig = (it.get("itemTemplateId"), enchant_key(it))
        recipe = static["bogus"].get(sig)
        if recipe and remove_bogus:
            actions.append("remove captured-job copy %s (template %s, recipe %s)" % (
                it.get("id"), it.get("itemTemplateId"), recipe))
            continue
        if recipe:
            actions.append("keep captured-job copy %s (template %s, recipe %s): --keep-bogus" % (
                it.get("id"), it.get("itemTemplateId"), recipe))
        survivors.append(it)
    bp["items"] = survivors
    for e in equipped_entries(inv):
        recipe = static["bogus"].get((e.get("itemTemplateId"), enchant_key(e)))
        if recipe:
            actions.append("EQUIPPED captured-job copy %s (template %s, recipe %s): left alone" % (
                e.get("id"), e.get("itemTemplateId"), recipe))

    if actions:
        inv["backpackVersion"] = int(inv.get("backpackVersion") or 0) + 1
    return inv, actions


def expected_from_gift(item_json):
    """Counter of Hero's templates a hero gift row's lines pay."""
    lines = json.loads(item_json) if isinstance(item_json, str) else item_json
    if isinstance(lines, dict):
        lines = [lines]
    out = Counter()
    for l in lines or []:
        t = l.get("itemTemplateId")
        if t in HERO_TEMPLATES:
            out[t] += int(l.get("quantity") or 1)
    return out


# ------------------------------------------------------------------ database

class Db:
    def __init__(self, cmd):
        self.cmd = shlex.split(cmd)

    def _run(self, script):
        out = subprocess.run(self.cmd + ["-X", "-q", "-v", "ON_ERROR_STOP=1"],
                             input=script, capture_output=True, text=True, timeout=120)
        if out.returncode != 0:
            sys.exit("psql failed (nothing applied): %s" % out.stderr.strip())
        return out.stdout

    def rows(self, sql):
        copy_sql = "COPY (%s) TO STDOUT WITH (FORMAT csv)" % sql.strip().rstrip(";")
        return list(csv.reader(io.StringIO(self._run(
            "SET statement_timeout = '60s';\n" + copy_sql + ";\n"))))

    def execute(self, script):
        return self._run(script)


def q(value):
    """SQL literal for a uuid/text value we produced or read back."""
    return "'" + str(value).replace("'", "''") + "'"


def dollar(text):
    tag = "j" + uuid.uuid4().hex[:12]
    assert ("$%s$" % tag) not in text
    return "$%s$%s$%s$" % (tag, text, tag)


def update_script(changes):
    """One transaction; every UPDATE guarded by the planned inventory's md5."""
    parts = ["BEGIN;", "SET LOCAL lock_timeout = '5s';", "SET LOCAL statement_timeout = '60s';",
             "DO $do$", "DECLARE n integer;", "BEGIN"]
    for c in changes:
        parts.append(
            "  UPDATE characters SET inventory = %s::jsonb WHERE id = %s AND md5(inventory::text) = %s;"
            % (dollar(json.dumps(c["inventory"], separators=(",", ":"))), q(c["id"]), q(c["md5"])))
        parts.append("  GET DIAGNOSTICS n = ROW_COUNT;")
        parts.append("  IF n <> 1 THEN RAISE EXCEPTION 'character %% changed since the plan; "
                     "nothing applied, run again', %s; END IF;" % q(c["id"]))
    parts += ["END", "$do$;", "COMMIT;"]
    return "\n".join(parts) + "\n"


PRIZES_SQL = """
SELECT p.event_id, p.user_id, p.place, p.hero_gift_id, g.character_id,
       COALESCE(g.granted_at::text, ''), g.item::text
  FROM arena_event_prizes p
  JOIN arena_fight_gifts g ON g.id = p.hero_gift_id
 WHERE p.hero_gift_id IS NOT NULL
 ORDER BY p.event_id, p.place, p.user_id
"""


def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    p.add_argument("--psql", default="docker exec -i arena-db psql -U blades -d blades")
    p.add_argument("--static", default=os.path.join(HERE, "..", "deploy", "static"),
                   help="dir with newblades_content.json, item_durability.json, recipes.json")
    p.add_argument("--user", action="append", default=[],
                   help="only this prize account (repeatable); default every winner")
    p.add_argument("--keep-bogus", action="store_true",
                   help="leave the captured-job copies the broken enchants minted")
    p.add_argument("--apply", action="store_true", help="write the repair (default: plan only)")
    args = p.parse_args(argv)

    static = load_static(args.static)
    db = Db(args.psql)
    prizes = db.rows(PRIZES_SQL)
    if args.user:
        prizes = [r for r in prizes if r[1] in args.user]
    if not prizes:
        print("no minted Hero's-items prizes%s" % (" for those users" if args.user else ""))
        return 0

    changes = []
    for user in sorted({r[1] for r in prizes}):
        mine = [r for r in prizes if r[1] == user]
        print("== account %s" % user)
        expected = Counter()
        prize_chars = []
        for event_id, _, place, gift_id, char_id, granted_at, item in mine:
            lines = expected_from_gift(item)
            state = "granted" if granted_at else "NOT YET CLAIMED (pays once the registry loads)"
            print("   %s place %s: gift %s on %s, %s: %s" % (
                event_id, place, gift_id, char_id, state,
                ", ".join("%s x%d" % (NAMES[t], n) for t, n in sorted(lines.items()))))
            if granted_at:
                expected += lines
                prize_chars.append(char_id)
        rows = db.rows("SELECT id, md5(inventory::text), inventory::text, "
                       "COALESCE(server_state::text, '{}') FROM characters WHERE user_id = %s "
                       "ORDER BY id" % q(user))
        if not rows:
            print("   no live character rows")
            continue
        held = Counter()
        for _, _, inv, state in rows:
            held += held_heroes(json.loads(inv), json.loads(state))
        owed = expected - held
        target = next((r[0] for r in rows if r[0] in prize_chars), rows[0][0])
        for cid, md5, inv_text, _ in rows:
            inv = json.loads(inv_text)
            new_inv, actions = plan_row(static, inv, owed if cid == target else Counter(),
                                        lambda: str(uuid.uuid4()), not args.keep_bogus)
            if actions:
                print("   character %s:" % cid)
                for a in actions:
                    print("     - %s" % a)
                changes.append({"id": cid, "md5": md5, "inventory": new_inv})
        versions = db.rows(
            "SELECT id, character_id, name FROM character_versions WHERE user_id = %s AND (%s)"
            % (q(user), " OR ".join("inventory::text LIKE %s" % q("%" + t + "%")
                                    for t in HERO_TEMPLATES)))
        for vid, vchar, vname in versions:
            print("   note: saved version %s (%s, %s) holds a Hero's item: not changed" % (
                vid, vname, vchar))

    if not changes:
        print("\nnothing to repair")
        return 0
    if not args.apply:
        print("\n%d character row(s) would change. Re-run with --apply to write." % len(changes))
        return 0
    db.execute(update_script(changes))
    print("\napplied: %d character row(s). Ask the players to restart the game." % len(changes))
    return 0


if __name__ == "__main__":
    sys.exit(main())
