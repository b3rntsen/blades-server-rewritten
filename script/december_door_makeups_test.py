#!/usr/bin/env python3
"""Pure checks of december_door_makeups.py (no database):
python3 script/december_door_makeups_test.py"""

import datetime as dt
import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import december_door_makeups as m  # noqa: E402


class Ids(unittest.TestCase):
    def test_ids_match_the_server(self):
        # blades_lib december_2026::door_gift_id / makeup_gift_id
        self.assertEqual(m.door_gift_id(24), "ad7e2026-1200-4d0c-9a00-000000000018")
        self.assertEqual(m.makeup_gift_id(24), "ad7e2026-1200-4d0c-9a01-000000000018")
        self.assertEqual(m.door_gift_id(31), "ad7e2026-1200-4d0c-9a00-00000000001f")

    def test_only_closed_door_days(self):
        self.assertEqual(m.closed_days(dt.date(2026, 12, 1)), [])
        self.assertEqual(m.closed_days(dt.date(2026, 12, 25)), list(range(1, 25)))
        self.assertEqual(m.closed_days(dt.date(2026, 12, 31)), list(range(1, 25)))
        self.assertEqual(m.closed_days(dt.date(2027, 1, 1)), list(range(1, 25)) + [31])


class Log(unittest.TestCase):
    def test_request_lines_give_character_and_utc_day(self):
        lines = [
            '2026-12-24T00:00:00+0000 h arena-server[1]: [..] arena-http remote=x status=200 '
            'duration_ms=1 request="POST /blades.bgs.services/api/game/v1/public/characters/'
            'BC83F213-3101-4ae3-8f65-1c603e351101/gameevents HTTP/1.1"',
            '2026-12-23T23:59:59+0000 h arena-server[1]: [..] request="GET /nb/api/game/v1/public/'
            'character/11a16521-0000-4000-8000-000000000000/x HTTP/1.1"',
            '2026-12-24T01:00:00+0000 h arena-server[1]: [..] request="GET /healthz HTTP/1.1"',
        ]
        with tempfile.NamedTemporaryFile("w", delete=False) as f:
            f.write("\n".join(lines) + "\n")
        try:
            got = m.parse_log(f.name)
        finally:
            os.unlink(f.name)
        self.assertEqual(
            got,
            {
                ("bc83f213-3101-4ae3-8f65-1c603e351101", "2026-12-24"),
                ("11a16521-0000-4000-8000-000000000000", "2026-12-23"),
            },
        )

    def test_insert_script_is_idempotent_and_quoted(self):
        s = m.insert_script(
            [("11111111-1111-5111-8111-111111111111", 24, "unbound", "x", "u", "it's")]
        )
        self.assertIn("ON CONFLICT (account_id, day) DO NOTHING", s)
        self.assertIn("'it''s'", s)
        self.assertTrue(s.startswith("BEGIN;") and s.rstrip().endswith("COMMIT;"))


if __name__ == "__main__":
    unittest.main()
