#!/usr/bin/env python3
"""Checks of complete_hero_enchants_728.py.

    python3 script/complete_hero_enchants_728_test.py

The pure checks need nothing. The end-to-end check runs the script against a
throwaway Postgres database when REPAIR_TEST_PSQL is set to a psql command for
an EMPTY scratch database, e.g.

    createdb -h /tmp hero728_script
    REPAIR_TEST_PSQL="psql -h /tmp -d hero728_script" python3 script/complete_hero_enchants_728_test.py
"""

import copy
import io
import json
import os
import shlex
import subprocess
import sys
import unittest
from contextlib import redirect_stdout

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import complete_hero_enchants_728 as m  # noqa: E402
import repair_hero_items_940 as r  # noqa: E402

STATIC = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "deploy", "static")
FORTIFY_HEALTH = "b4de8d1b-d8a1-4575-8517-c1e5800a7525"
HELM_ID = "8cc380ea-5684-4e87-bec2-3157f3b40650"
CHAR = "dc3e5165-45b1-487c-ab10-9228065d8efd"
USER = "244672f5-0d51-5300-a5e8-8bd9d21bb875"


def item(iid, template, ench, arcane=2):
    it = {"id": iid, "itemTemplateId": template, "temperingLevel": 0, "durability": 325.0,
          "properties": {"GRADING": [], "ENCHANTING": [{"id": e, "tier": 10} for e in ench]}}
    if arcane is not None:
        it["arcaneTier"] = arcane
    return it


def dagmar_inventory():
    """Dagmar's three Hero's items as prod held them on 2026-12-27 22:30 UTC."""
    return {
        "backpack": {
            "items": [
                item("f1747285-2edf-48d8-9336-2cb0d4e1131a", r.HEROS_BLADE,
                     ["63b6c73a-af1a-4f95-8ffe-9434b8e68d56", "1674a05b-355a-4c01-9994-7a28e2654d4c",
                      "8f372d6d-2620-42ab-809b-edb4d5d1e528"]),
                item(HELM_ID, r.HEROS_HELM, [FORTIFY_HEALTH]),
                item("0b0423de-4e3e-456c-b7fb-b779b5f4ff81", r.CHAMPIONS_BREASTPLATE,
                     [FORTIFY_HEALTH, "334f4ed9-5402-4a5a-981c-44772c799b88",
                      "64a15ab5-f7be-42be-ad25-4a136a4ec62a"]),
                # an unenchanted Hero's item: its next enchant rolls two, leave it
                item("33333333-3333-4333-8333-333333333333", r.HEROS_KNIFE, []),
                # CONTROL: a retail Dragonplate Helmet with one enchant is not touched
                item("44444444-4444-4444-8444-444444444444",
                     "a7630f30-40c4-4485-afee-eeeb95fb397d", [FORTIFY_HEALTH], arcane=None),
            ],
            "stackableItems": [],
        },
        "loadout": {"equippedItems": {}},
        "treasury": {"chests": []},
        "overflowTreasury": {"chests": []},
        "backpackVersion": 9,
        "treasuryVersion": 0,
    }


def helm_table_ids(static):
    return {p["id"] for p in static["tables"][r.HEROS_HELM]["properties"] if p["weight"] > 0}


class Pure(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.static = m.load_static(STATIC)

    def test_only_the_helm_changes_and_gets_two_secondaries(self):
        inv = dagmar_inventory()
        new, actions = m.plan_row(self.static, inv)
        self.assertEqual(len(actions), 1, actions)
        self.assertIn(HELM_ID, actions[0])
        before = {i["id"]: i for i in inv["backpack"]["items"]}
        after = {i["id"]: i for i in new["backpack"]["items"]}
        for iid in before:
            if iid != HELM_ID:
                self.assertEqual(before[iid], after[iid], iid)
        helm = after[HELM_ID]
        ench = helm["properties"]["ENCHANTING"]
        self.assertEqual(len(ench), 3)
        self.assertEqual(ench[0], {"id": FORTIFY_HEALTH, "tier": 10}, "primary kept first")
        self.assertTrue(all(p["tier"] == 10 for p in ench))
        self.assertEqual(len({p["id"] for p in ench}), 3, "all different")
        self.assertTrue({ench[1]["id"], ench[2]["id"]} <= helm_table_ids(self.static) - {FORTIFY_HEALTH})
        self.assertEqual(helm["arcaneTier"], 2)
        self.assertEqual(helm["durability"], 325.0)
        self.assertEqual(inv["backpack"]["items"][1]["properties"]["ENCHANTING"],
                         [{"id": FORTIFY_HEALTH, "tier": 10}], "input not mutated")

    def test_the_plan_is_what_apply_writes(self):
        a, _ = m.plan_row(self.static, dagmar_inventory())
        b, _ = m.plan_row(self.static, dagmar_inventory())
        self.assertEqual(a, b)

    def test_a_second_run_changes_nothing(self):
        once, _ = m.plan_row(self.static, dagmar_inventory())
        twice, actions = m.plan_row(self.static, once)
        self.assertEqual(actions, [])
        self.assertEqual(twice, once)

    def test_one_missing_secondary_adds_one_and_keeps_the_other(self):
        inv = dagmar_inventory()
        keep = "c02cf339-2c63-4456-bdd1-f4ad1e25bf3f"
        inv["backpack"]["items"][1]["properties"]["ENCHANTING"].append({"id": keep, "tier": 10})
        new, _ = m.plan_row(self.static, inv)
        ench = new["backpack"]["items"][1]["properties"]["ENCHANTING"]
        self.assertEqual([p["id"] for p in ench[:2]], [FORTIFY_HEALTH, keep])
        self.assertEqual(len(ench), 3)
        self.assertNotIn(ench[2]["id"], (FORTIFY_HEALTH, keep))

    def test_equipped_and_tierless_items_are_completed(self):
        inv = dagmar_inventory()
        helm = inv["backpack"]["items"].pop(1)
        del helm["arcaneTier"]
        helm["slot"] = "x"
        inv["loadout"]["equippedItems"]["x"] = helm
        new, actions = m.plan_row(self.static, inv)
        out = new["loadout"]["equippedItems"]["x"]
        self.assertEqual(len(out["properties"]["ENCHANTING"]), 3)
        self.assertEqual(out["arcaneTier"], 2)
        self.assertEqual(len(actions), 2, actions)

    def test_draws_cover_the_table_like_the_server(self):
        # Armour is a uniformSecondaryPools table: over many item ids every
        # rollable secondary but the primary shows up, and nothing else does.
        seen = set()
        for n in range(400):
            inv = {"backpack": {"items": [item("i-%d" % n, r.HEROS_HELM, [FORTIFY_HEALTH])]}}
            new, _ = m.plan_row(self.static, inv)
            seen.update(p["id"] for p in new["backpack"]["items"][0]["properties"]["ENCHANTING"][1:])
        self.assertEqual(seen, helm_table_ids(self.static) - {FORTIFY_HEALTH})

    def test_rule_matching_is_the_servers(self):
        t = {"itemType": 3, "equipmentSlot": 1, "weaponType": 0}
        self.assertTrue(m.rule_matches({"itemType": 3}, t))
        self.assertTrue(m.rule_matches({"itemType": 3, "equipmentSlot": 1}, t))
        self.assertFalse(m.rule_matches({"itemType": 3, "equipmentSlot": 3}, t))
        self.assertFalse(m.rule_matches({"itemType": 2}, t))


SCHEMA = """
CREATE TABLE characters (id uuid PRIMARY KEY, user_id uuid NOT NULL, inventory jsonb NOT NULL,
                         server_state jsonb NOT NULL DEFAULT '{}');
CREATE TABLE character_versions (id uuid PRIMARY KEY, character_id uuid NOT NULL, user_id uuid,
                                 name text NOT NULL DEFAULT '', inventory jsonb NOT NULL);
"""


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

    def helm(self):
        return json.loads(self.psql(
            "SELECT e FROM characters, jsonb_array_elements(inventory->'backpack'->'items') e "
            "WHERE e->>'id' = '%s';" % HELM_ID))

    def setUp(self):
        self.psql("DROP TABLE IF EXISTS characters, character_versions;" + SCHEMA)
        self.psql("INSERT INTO characters VALUES ('%s','%s',$j$%s$j$,'{}');" % (
            CHAR, USER, json.dumps(dagmar_inventory())))
        alt = copy.deepcopy(dagmar_inventory())
        self.psql("INSERT INTO character_versions VALUES "
                  "('55555555-5555-4555-8555-555555555555','%s','%s','Alt',$j$%s$j$);" % (
                      CHAR, USER, json.dumps(alt)))

    def test_dry_run_writes_nothing_then_apply_writes_the_plan(self):
        rc, out = self.run_script()
        self.assertEqual(rc, 0)
        self.assertIn("would change", out)
        self.assertIn("saved version 55555555", out)
        self.assertEqual(len(self.helm()["properties"]["ENCHANTING"]), 1, "dry run wrote")
        planned, _ = m.plan_row(m.load_static(STATIC), dagmar_inventory())
        rc, out = self.run_script("--apply")
        self.assertEqual(rc, 0, out)
        self.assertIn("applied: 1", out)
        self.assertEqual(self.helm(), planned["backpack"]["items"][1])
        self.assertEqual(len(self.helm()["properties"]["ENCHANTING"]), 3)
        rc, out = self.run_script()
        self.assertIn("nothing to complete", out)

    def test_a_row_changed_since_the_plan_writes_nothing(self):
        static = m.load_static(STATIC)
        rows = m.Db(os.environ["REPAIR_TEST_PSQL"]).rows(
            "SELECT id, md5(inventory::text), inventory::text FROM characters")
        cid, md5, inv = rows[0]
        new, _ = m.plan_row(static, json.loads(inv))
        self.psql("UPDATE characters SET inventory = jsonb_set(inventory, '{backpackVersion}', '10');")
        with self.assertRaises(SystemExit):
            m.Db(os.environ["REPAIR_TEST_PSQL"]).execute(
                m.update_script([{"id": cid, "md5": md5, "inventory": new}]))
        self.assertEqual(len(self.helm()["properties"]["ENCHANTING"]), 1)


if __name__ == "__main__":
    unittest.main()
