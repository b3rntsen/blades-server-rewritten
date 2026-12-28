#!/usr/bin/env python3
"""Tests for repair_hero_items_942.py (plan only, no database)."""
import copy
import json
import os
import unittest

import repair_hero_items_942 as r

HERE = os.path.dirname(os.path.abspath(__file__))
with open(os.path.join(HERE, "..", "deploy", "static", "enchanting.json")) as fh:
    ENCHANTING = json.load(fh)

HELM = "8e5de5ea-6a95-5055-a849-56c885770ab8"
BLADE = "81ad6e0a-19e6-5939-8f14-2e7068c45471"
FORTIFY = "b4de8d1b-d8a1-4575-8517-c1e5800a7525"


def item(template, enchants, arcane=2, iid="8cc380ea-5684-4e87-bec2-3157f3b40650"):
    it = {"id": iid, "itemTemplateId": template, "durability": 325.0, "temperingLevel": 0,
          "properties": {"GRADING": [], "ENCHANTING": [{"id": e, "tier": 10} for e in enchants]}}
    if arcane is not None:
        it["arcaneTier"] = arcane
    return it


def row(*items, equipped=None):
    inv = {"backpack": {"items": list(items), "stackableItems": {}},
           "loadout": {"equippedItems": equipped or {}}}
    return ("c", "Lil Dag", "md5", json.dumps(inv))


class Plan(unittest.TestCase):
    def test_a_helm_enchanted_before_arcane_gets_exactly_two_secondaries(self):
        changes, lines = r.plan([row(item(HELM, [FORTIFY]))], ENCHANTING)
        self.assertEqual(len(changes), 1)
        ench = changes[0]["inventory"]["backpack"]["items"][0]["properties"]["ENCHANTING"]
        self.assertEqual(len(ench), 3)
        self.assertEqual(ench[0]["id"], FORTIFY)
        self.assertEqual(len({e["id"] for e in ench}), 3)
        self.assertTrue(all(e["tier"] == 10 for e in ench))
        table = r.table_for(ENCHANTING, HELM)
        allowed = {p["id"] for p in table["properties"] if p["weight"] > 0}
        self.assertTrue({e["id"] for e in ench[1:]} <= allowed)

    def test_the_plan_is_deterministic(self):
        a, _ = r.plan([row(item(HELM, [FORTIFY]))], ENCHANTING)
        b, _ = r.plan([row(item(HELM, [FORTIFY]))], ENCHANTING)
        self.assertEqual(a, b)

    def test_complete_unenchanted_or_retail_items_are_left_alone(self):
        full = item(BLADE, ["63b6c73a-af1a-4f95-8ffe-9434b8e68d56",
                            "1674a05b-355a-4c01-9994-7a28e2654d4c",
                            "8f372d6d-2620-42ab-809b-edb4d5d1e528"])
        bare = item(BLADE, [], iid="6dee26d5-194b-4d93-b0a2-754b7ea29906")
        plain = item(HELM, [FORTIFY], arcane=None)
        retail = item("a7630f30-40c4-4485-afee-eeeb95fb397d", [FORTIFY])
        changes, lines = r.plan([row(full, bare, plain, retail)], ENCHANTING)
        self.assertEqual(changes, [])

    def test_an_equipped_helm_is_completed_too(self):
        eq = dict(item(HELM, [FORTIFY]), slot="s")
        changes, _ = r.plan([row(equipped={"s": copy.deepcopy(eq)})], ENCHANTING)
        got = changes[0]["inventory"]["loadout"]["equippedItems"]["s"]["properties"]["ENCHANTING"]
        self.assertEqual(len(got), 3)


if __name__ == "__main__":
    unittest.main()
