#!/usr/bin/env python3
"""Pure checks of regrant_ffa_weapons_938.py (no database):
python3 script/regrant_ffa_weapons_938_test.py"""

import json
import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import regrant_ffa_weapons_938 as m  # noqa: E402

EVENT = "free-for-all-2026-12-26"
ORD = 20261226
WUUTHRAD = "2a6a506c-9978-51c8-a91a-13c64a9eeea9"
HEAVY_ONLY = (False, False, True)
DAGGER, LONGSWORD, MACE, WAR_AXE = (m.NORDIC_STEEL[i][0] for i in (1, 5, 6, 7))


def gift(seq, template, classes=HEAVY_ONLY, chosen=True, granted=100, chosen_at=50,
         gid="0c6278cb-386c-4d28-a4b3-948d07ec5c9f", user=WUUTHRAD, alt="a0f160ad-9c69-42b7-8dc2-6d2381a406fa"):
    return {
        "id": gid, "user": user, "character": "11a16521-816c-4111-863f-ee8161d1a11f",
        "alt": alt, "seq": seq, "item": {"quantity": 1, "arcaneTier": 2, "itemTemplateId": template},
        "granted_at": granted, "classes": classes if chosen else m.ALL, "chosen": chosen,
        "chosen_at": chosen_at, "name": "Wuuthrad",
    }


class Picker(unittest.TestCase):
    def test_golden_vectors_shared_with_the_rust_test(self):
        # arena_event.rs the_regrant_script_mirrors_the_weapon_order
        for user, order, heavy, lv in [
            ("00000000-0000-0000-0000-000000000000", [4, 6, 2, 5, 7, 0, 3, 8, 1],
             [2, 0, 8], [4, 6, 5, 7, 3, 1]),
            (WUUTHRAD, [7, 1, 6, 3, 2, 0, 8, 5, 4], [2, 0, 8], [7, 1, 6, 3, 5, 4]),
        ]:
            self.assertEqual(m.weapon_order(user, EVENT), order)
            self.assertEqual(m.weapon_slots(user, EVENT, HEAVY_ONLY), heavy)
            self.assertEqual(m.weapon_slots(user, EVENT, (True, True, False)), lv)

    def test_the_walk_cycles_the_ticked_slots(self):
        slots = m.weapon_slots(WUUTHRAD, EVENT, HEAVY_ONLY)
        got = [m.weapon_slot_for(WUUTHRAD, EVENT, k, HEAVY_ONLY) for k in range(1, 7)]
        self.assertEqual(got, slots + slots)
        self.assertEqual(m.weapon_slots(WUUTHRAD, EVENT, (False, False, False)),
                         m.weapon_order(WUUTHRAD, EVENT), "none ticked reads as all three")

    def test_set_and_classes_match_the_server(self):
        self.assertEqual(len(m.NORDIC_STEEL), 9)
        self.assertEqual([m.SLOT_CLASSES[i] for i in (0, 2, 8)], [m.HEAVY] * 3)
        self.assertEqual([m.SLOT_CLASSES[i] for i in (1, 3, 4)], [m.LIGHT] * 3)
        self.assertEqual([m.SLOT_CLASSES[i] for i in (5, 6, 7)], [m.VERSATILE] * 3)


class Ids(unittest.TestCase):
    def test_discord_account_matches_the_website(self):
        # web/lib/arena-transfer.ts arenaUserId("710374811439988836"), from node.
        self.assertEqual(m.arena_user_id("710374811439988836"), WUUTHRAD)

    def test_milestones_stay_outside_weapon_and_prize_seqs(self):
        self.assertEqual(m.event_ordinal(EVENT), ORD)
        self.assertEqual(m.milestone(ORD, 201), -20261226000201)
        with self.assertRaises(SystemExit):
            m.event_ordinal("happy-hour-2026-11-28")

    def test_regrant_id_is_deterministic(self):
        a = m.regrant_gift_id("0c6278cb-386c-4d28-a4b3-948d07ec5c9f")
        self.assertEqual(a, m.regrant_gift_id("0C6278CB-386C-4D28-A4B3-948D07EC5C9F"))
        self.assertNotEqual(a, m.regrant_gift_id("ab4d9df0-9350-4b73-b957-a8f2f9e7d0eb"))

    def test_pg_bool(self):
        self.assertTrue(m.pg_bool("true") and m.pg_bool("t"))
        self.assertFalse(m.pg_bool("false") or m.pg_bool("f"))
        with self.assertRaises(ValueError):
            m.pg_bool("")


class Compute(unittest.TestCase):
    def test_wuuthrad_heavy_only_gets_one_heavy_per_wrong_weapon(self):
        gifts = [gift(1, WAR_AXE, gid="0c6278cb-386c-4d28-a4b3-948d07ec5c9f"),
                 gift(2, DAGGER, gid="ab4d9df0-9350-4b73-b957-a8f2f9e7d0eb"),
                 gift(3, MACE, gid="3a32b2a8-ea48-4eb8-a4c1-f6e052f4c506")]
        owed = m.compute(gifts, EVENT, ORD)
        self.assertEqual([o["gift"]["seq"] for o in owed], [1, 2, 3])
        self.assertEqual([m.NORDIC_STEEL[o["new_slot"]][1] for o in owed],
                         ["Divine Nordic Steel Greatsword", "Divine Nordic Steel Battleaxe",
                          "Divine Nordic Steel Warhammer"])
        for o in owed:
            self.assertEqual(o["item"]["arcaneTier"], 2)
            self.assertEqual(o["item"]["quantity"], 1)
            self.assertEqual(o["milestone"], m.milestone(ORD, 200 + o["gift"]["seq"]))
            self.assertEqual(o["note"], "")

    def test_only_claimed_wrong_class_weapons_are_owed(self):
        heavy = m.NORDIC_STEEL[0][0]
        gifts = [
            gift(1, heavy),                       # right class
            gift(2, DAGGER, granted=None),        # unclaimed: #889 fixes it
            gift(3, DAGGER, chosen=False),        # no choice = all three
            gift(1, LONGSWORD, classes=(True, True, False), user="00000000-0000-0000-0000-000000000000"),
        ]
        self.assertEqual(m.compute(gifts, EVENT, ORD), [])

    def test_a_choice_after_the_claim_is_flagged(self):
        owed = m.compute([gift(1, DAGGER, granted=100, chosen_at=200)], EVENT, ORD)
        self.assertEqual(owed[0]["note"], "chosen after claim")

    def test_self_check_catches_a_wrong_port(self):
        good = gift(1, m.NORDIC_STEEL[m.weapon_slot_for(WUUTHRAD, EVENT, 1, m.ALL)][0])
        self.assertEqual(m.self_check([good], EVENT), [])
        wrong = [s for s in range(9) if s not in {
            m.weapon_slot_for(WUUTHRAD, EVENT, 1, m.ALL),
            m.weapon_slot_for(WUUTHRAD, EVENT, 1, HEAVY_ONLY)}][0]
        self.assertEqual(len(m.self_check([gift(1, m.NORDIC_STEEL[wrong][0])], EVENT)), 1)


class Script(unittest.TestCase):
    def test_insert_is_one_idempotent_transaction(self):
        owed = m.compute([gift(1, WAR_AXE), gift(2, DAGGER, alt="")], EVENT, ORD)
        s = m.insert_script(owed, 1798400000)
        self.assertTrue(s.startswith("BEGIN;") and s.rstrip().endswith("COMMIT;"))
        self.assertEqual(s.count("ON CONFLICT DO NOTHING"), 2)
        self.assertIn("NULL, NULL)", s)  # granted_at, available_from
        self.assertIn(", NULL, -20261226000202,", s)  # no alt -> NULL source_alt_uuid
        self.assertIn("'a0f160ad-9c69-42b7-8dc2-6d2381a406fa'::uuid, -20261226000201,", s)
        item = json.dumps(owed[0]["item"], sort_keys=True)
        self.assertIn("'%s'::jsonb" % item, s)


if __name__ == "__main__":
    unittest.main()
