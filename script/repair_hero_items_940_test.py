#!/usr/bin/env python3
"""Checks of repair_hero_items_940.py.

    python3 script/repair_hero_items_940_test.py

The pure checks need nothing. The end-to-end check runs the script against a
throwaway Postgres database when REPAIR_TEST_PSQL is set to a psql command for
an EMPTY scratch database, e.g.

    createdb -h /tmp hero940_script
    REPAIR_TEST_PSQL="psql -h /tmp -d hero940_script" python3 script/repair_hero_items_940_test.py
"""

import io
import json
import os
import shlex
import subprocess
import sys
import unittest
from collections import Counter
from contextlib import redirect_stdout

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import repair_hero_items_940 as m  # noqa: E402

STATIC = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "deploy", "static")
IRON_HELMET = "167ce4ec-a043-48ae-bd9c-037ad90f15b4"
DRAGONBONE_DAGGER = "03b1e366-3d2a-48b8-99f2-f06be005e207"


def counter_ids():
    n = [0]

    def nxt():
        n[0] += 1
        return "00000000-0000-4000-8000-%012d" % n[0]
    return nxt


def captured(recipe_id):
    """The item recipes.json files under `recipe_id` (what the bug minted)."""
    with open(os.path.join(STATIC, "recipes.json")) as fh:
        it = dict(json.load(fh)[recipe_id]["results"]["items"][0])
    it["id"] = "11111111-1111-4111-8111-%s" % recipe_id[:12].replace("-", "0")
    return it


def dagmar_inventory():
    """Dagmar after #940: the three Hero's items as stacks (helm equipped by the
    client is not on the server), two captured-job copies, one real item."""
    return {
        "backpack": {
            "items": [
                captured("5d89180f-b4fc-4e57-b440-c9d018a4f55f"),  # Iron Helmet
                captured("441ac895-b30f-46c0-9346-bd77bd267f6d"),  # Dragonbone Dagger
                {"id": "22222222-2222-4222-8222-222222222222", "itemTemplateId": IRON_HELMET,
                 "temperingLevel": 0, "durability": 50.0,
                 "properties": {"ENCHANTING": [], "GRADING": []}},
            ],
            "stackableItems": [
                {"itemTemplateId": m.HEROS_HELM, "count": 1},
                {"itemTemplateId": m.CHAMPIONS_BREASTPLATE, "count": 1},
                {"itemTemplateId": m.HEROS_BLADE, "count": 1},
                {"itemTemplateId": "68d7941e-8c8d-47bf-9f66-becb058f1817", "count": 4},
            ],
        },
        "loadout": {"equippedItems": {}},
        "treasury": {"chests": []},
        "overflowTreasury": {"chests": []},
        "backpackVersion": 7,
        "treasuryVersion": 0,
    }


class Static(unittest.TestCase):
    def test_bogus_signatures_are_the_reported_items(self):
        s = m.load_static(STATIC)
        recipes = set(s["bogus"].values())
        self.assertIn("5d89180f-b4fc-4e57-b440-c9d018a4f55f", recipes)
        self.assertIn("441ac895-b30f-46c0-9346-bd77bd267f6d", recipes)
        self.assertTrue(any(t == IRON_HELMET for t, _ in s["bogus"]))
        self.assertTrue(any(t == DRAGONBONE_DAGGER for t, _ in s["bogus"]))

    def test_full_durability_is_the_bases(self):
        s = m.load_static(STATIC)
        self.assertEqual(m.full_durability(s, m.HEROS_HELM, 0), 325.0)  # Dragonplate Helmet
        self.assertEqual(m.full_durability(s, m.HEROS_KNIFE, 0), 162.5)  # Dragonbone Dagger
        self.assertEqual(m.full_durability(s, m.HEROS_HELM, 10), 675.0)
        self.assertEqual(m.full_durability(s, m.HEROS_HELM, 99), 675.0)


class Plan(unittest.TestCase):
    def setUp(self):
        self.s = m.load_static(STATIC)

    def test_stacks_become_arcane_two_instances_and_copies_go(self):
        new, actions = m.plan_row(self.s, dagmar_inventory(), Counter(), counter_ids())
        bp = new["backpack"]
        heroes = [i for i in bp["items"] if i["itemTemplateId"] in m.HERO_TEMPLATES]
        self.assertEqual(sorted(i["itemTemplateId"] for i in heroes),
                         sorted([m.HEROS_HELM, m.CHAMPIONS_BREASTPLATE, m.HEROS_BLADE]))
        for i in heroes:
            self.assertEqual(i["arcaneTier"], 2)
            self.assertEqual(i["temperingLevel"], 0)
            self.assertGreater(i["durability"], 0)
            self.assertEqual(i["properties"]["ENCHANTING"], [])
        # the two captured-job copies are gone, the plain Iron Helmet stays
        ids = {i["id"] for i in bp["items"]}
        self.assertIn("22222222-2222-4222-8222-222222222222", ids)
        self.assertEqual(sum(1 for i in bp["items"] if i["itemTemplateId"] == DRAGONBONE_DAGGER), 0)
        self.assertEqual(sum(1 for i in bp["items"] if i["itemTemplateId"] == IRON_HELMET), 1)
        # other stacks untouched, no Hero's stack left
        self.assertEqual(bp["stackableItems"],
                         [{"itemTemplateId": "68d7941e-8c8d-47bf-9f66-becb058f1817", "count": 4}])
        self.assertEqual(new["backpackVersion"], 8)
        self.assertEqual(sum(a.startswith("remove captured-job copy") for a in actions), 2)

    def test_keep_bogus_keeps_the_copies(self):
        new, _ = m.plan_row(self.s, dagmar_inventory(), Counter(), counter_ids(), remove_bogus=False)
        self.assertEqual(sum(1 for i in new["backpack"]["items"]
                             if i["itemTemplateId"] == DRAGONBONE_DAGGER), 1)

    def test_instances_keep_their_enchantments(self):
        inv = dagmar_inventory()
        inv["backpack"]["stackableItems"] = []
        ench = [{"id": "b4de8d1b-d8a1-4575-8517-c1e5800a7525", "tier": 10}]
        inv["backpack"]["items"] = [{"id": "33333333-3333-4333-8333-333333333333",
                                     "itemTemplateId": m.HEROS_HELM, "temperingLevel": 3,
                                     "durability": 0.0,
                                     "properties": {"ENCHANTING": ench, "GRADING": []}}]
        inv["loadout"]["equippedItems"] = {
            "slot": {"id": "44444444-4444-4444-8444-444444444444", "slot": "slot",
                     "itemTemplateId": m.HEROS_BLADE, "temperingLevel": 0, "durability": 162.5,
                     "properties": {"ENCHANTING": [], "GRADING": []}, "arcaneTier": 2}}
        new, actions = m.plan_row(self.s, inv, Counter(), counter_ids())
        helm = new["backpack"]["items"][0]
        self.assertEqual(helm["properties"]["ENCHANTING"], ench)
        self.assertEqual(helm["arcaneTier"], 2)
        self.assertEqual(helm["durability"], m.full_durability(self.s, m.HEROS_HELM, 3))
        # the equipped blade was already right: no action for it
        self.assertFalse(any("equipped" in a for a in actions))

    def test_a_correct_inventory_is_left_alone(self):
        inv = dagmar_inventory()
        inv["backpack"]["items"] = [m.new_instance(self.s, m.HEROS_HELM, counter_ids())]
        inv["backpack"]["stackableItems"] = []
        new, actions = m.plan_row(self.s, inv, Counter(), counter_ids())
        self.assertEqual(actions, [])
        self.assertEqual(new, inv)

    def test_owed_pieces_are_reminted(self):
        inv = dagmar_inventory()
        inv["backpack"]["stackableItems"] = []
        new, actions = m.plan_row(self.s, inv, Counter({m.HEROS_KNIFE: 1}), counter_ids())
        knives = [i for i in new["backpack"]["items"] if i["itemTemplateId"] == m.HEROS_KNIFE]
        self.assertEqual(len(knives), 1)
        self.assertEqual(knives[0]["arcaneTier"], 2)
        self.assertTrue(any(a.startswith("re-mint") for a in actions))

    def test_held_counts_every_live_place(self):
        inv = dagmar_inventory()
        inv["loadout"]["equippedItems"] = {"s": {"id": "x", "itemTemplateId": m.HEROS_KNIFE}}
        state = {"deferredGiftGear": [{"itemTemplateId": m.HEROS_CLAYMORE, "quantity": 1}]}
        held = m.held_heroes(inv, state)
        self.assertEqual(held, Counter({m.HEROS_HELM: 1, m.CHAMPIONS_BREASTPLATE: 1,
                                        m.HEROS_BLADE: 1, m.HEROS_KNIFE: 1, m.HEROS_CLAYMORE: 1}))

    def test_expected_from_gift_reads_the_rows_lines(self):
        lines = [{"itemTemplateId": m.HEROS_HELM, "quantity": 1, "arcaneTier": 2},
                 {"itemTemplateId": m.HEROS_BLADE, "quantity": 1, "arcaneTier": 2}]
        self.assertEqual(m.expected_from_gift(json.dumps(lines)),
                         Counter({m.HEROS_HELM: 1, m.HEROS_BLADE: 1}))

    def test_update_script_guards_every_row(self):
        sql = m.update_script([{"id": "c1", "md5": "abc", "inventory": {"a": "it's"}}])
        self.assertIn("md5(inventory::text) = 'abc'", sql)
        self.assertIn("RAISE EXCEPTION", sql)
        self.assertTrue(sql.startswith("BEGIN;"))
        self.assertIn("COMMIT;", sql)


SCHEMA = """
CREATE TABLE characters (id UUID PRIMARY KEY, user_id UUID NOT NULL, inventory JSONB NOT NULL,
                         server_state JSONB);
CREATE TABLE character_versions (id UUID PRIMARY KEY, character_id UUID NOT NULL,
                                 user_id UUID NOT NULL, name TEXT NOT NULL DEFAULT '',
                                 inventory JSONB NOT NULL);
CREATE TABLE arena_fight_gifts (id UUID PRIMARY KEY, user_id UUID NOT NULL, character_id UUID NOT NULL,
                                milestone BIGINT NOT NULL, item JSONB NOT NULL,
                                created_at BIGINT NOT NULL, granted_at BIGINT);
CREATE TABLE arena_event_prizes (event_id TEXT NOT NULL, user_id UUID NOT NULL, place SMALLINT NOT NULL,
                                 character_id UUID NOT NULL, hero_gift_id UUID,
                                 PRIMARY KEY (event_id, user_id));
"""

USER = "244672f5-0d51-5300-a5e8-8bd9d21bb875"
CHAR = "dc3e5165-45b1-487c-ab10-9228065d8efd"
GIFT = "55555555-5555-4555-8555-555555555555"


@unittest.skipUnless(os.environ.get("REPAIR_TEST_PSQL"), "REPAIR_TEST_PSQL unset")
class EndToEnd(unittest.TestCase):
    def psql(self, sql):
        out = subprocess.run(shlex.split(os.environ["REPAIR_TEST_PSQL"]) +
                             ["-X", "-q", "-At", "-v", "ON_ERROR_STOP=1"],
                             input=sql, capture_output=True, text=True, check=True)
        return out.stdout.strip()

    def run_script(self, *extra):
        buf = io.StringIO()
        with redirect_stdout(buf):
            rc = m.main(["--psql", os.environ["REPAIR_TEST_PSQL"], "--static", STATIC] + list(extra))
        return rc, buf.getvalue()

    def setUp(self):
        self.psql("DROP TABLE IF EXISTS characters, character_versions, arena_fight_gifts, "
                  "arena_event_prizes;" + SCHEMA)
        lines = [{"itemTemplateId": m.CHAMPIONS_BREASTPLATE, "quantity": 1, "arcaneTier": 2},
                 {"itemTemplateId": m.HEROS_HELM, "quantity": 1, "arcaneTier": 2},
                 {"itemTemplateId": m.HEROS_BLADE, "quantity": 1, "arcaneTier": 2}]
        self.psql(
            "INSERT INTO characters VALUES ('%s','%s',$j$%s$j$,'{}');" % (
                CHAR, USER, json.dumps(dagmar_inventory())) +
            "INSERT INTO arena_fight_gifts VALUES ('%s','%s','%s',-1,$j$%s$j$,1,2);" % (
                GIFT, USER, CHAR, json.dumps(lines)) +
            "INSERT INTO arena_event_prizes VALUES ('ffa-2026-12-26','%s',1,'%s','%s');" % (
                USER, CHAR, GIFT))

    def inventory(self):
        return json.loads(self.psql("SELECT inventory::text FROM characters WHERE id='%s'" % CHAR))

    def test_plan_changes_nothing_then_apply_repairs_once(self):
        before = self.inventory()
        rc, out = self.run_script()
        self.assertEqual(rc, 0)
        self.assertIn("would change", out)
        self.assertEqual(self.inventory(), before)

        rc, out = self.run_script("--apply")
        self.assertIn("applied: 1", out)
        after = self.inventory()
        heroes = [i for i in after["backpack"]["items"] if i["itemTemplateId"] in m.HERO_TEMPLATES]
        self.assertEqual(len(heroes), 3)
        self.assertTrue(all(i["arcaneTier"] == 2 for i in heroes))
        self.assertFalse(any(s["itemTemplateId"] in m.HERO_TEMPLATES
                             for s in after["backpack"]["stackableItems"]))

        # idempotent: a second run finds nothing to do
        rc, out = self.run_script("--apply")
        self.assertIn("nothing to repair", out)
        self.assertEqual(self.inventory(), after)

    def test_a_row_that_changed_since_the_plan_aborts_everything(self):
        changes = [{"id": CHAR, "md5": "0" * 32, "inventory": {"x": 1}}]
        db = m.Db(os.environ["REPAIR_TEST_PSQL"])
        before = self.inventory()
        with self.assertRaises(SystemExit):
            db.execute(m.update_script(changes))
        self.assertEqual(self.inventory(), before)


if __name__ == "__main__":
    unittest.main(verbosity=2)
