#!/usr/bin/env python3
"""Compute the December 2026 make-up doors owed, for review, and (only with
--apply) record them in `december_2026_door_makeups`.

The owner, 2026-12-26: "if people were in the game on a day and did not trigger
the gift, make sure they get it retrospectively ... on next check-in." The
server (server/src/december.rs, "Make-up doors") offers each owed row, oldest
first and one at a time, to whichever character of the account checks in next.
This script decides who is owed what.

An (account, day) is owed when the door of `day` has closed and NO character of
the account ever claimed it, and either

  (a) `unclaimed` — the account has a holder row for the day (it was offered the
      door) but no claim; or
  (b) `unbound`   — the account was in the game that day but never bound a
      holder (no `/announcements` request that day: the app was left open).

"Claimed" is checked on every character row AND every saved version of every
arena user of the account (alts swap `server_state`, so a non-live alt's claims
live in `character_versions`), for the door's gift id and the make-up's.

"In the game on day D" (UTC) is any of:
  * a `player_activity_days` row (every authenticated game request; from
    2026-12-10 on),
  * an arena match (`arena_match_results.recorded_at`),
  * a saved character version (`character_versions.saved_at`: alt switch,
    new alt, import),
  * a request line in an arena-server journal extract given with --log
    (`request="METHOD /…/character(s)/<character_id>/…"`).

The account is the same as the server's (december.rs ACCOUNT_SQL): a v5 arena
user is its own website account; a v4 device user counts as the single v5 user
that claimed its devices in `device_bindings`, else as itself.

Excluded: AI copies (`arena_ai_copy_users`, names ending "(AI)"), marked TEST
characters (`test_characters`; for (b) a user whose live alt is marked), and
anything already in `december_2026_door_makeups`. Rehearsal holder rows are
ignored.

Read-only unless --apply. --apply inserts with ON CONFLICT DO NOTHING in one
transaction, so a re-run never doubles a row and never touches a paid one.

Runs ON the arena box (psql through the arena-db container by default):

    sudo journalctl -t arena-server --utc -o short-iso --since 2026-12-01 \\
        | grep -F 'request="' > /tmp/arena-requests.log
    python3 december_door_makeups.py --log /tmp/arena-requests.log > owed.tsv
    # review owed.tsv, then:
    python3 december_door_makeups.py --log /tmp/arena-requests.log --apply

Python 3.9, standard library only.
"""

import argparse
import csv
import datetime as dt
import io
import re
import shlex
import subprocess
import sys
import uuid
from collections import defaultdict

DECEMBER_1 = dt.date(2026, 12, 1)
DOOR_DAYS = list(range(1, 25)) + [31]
REASONS = ("unclaimed", "unbound")


def door_gift_id(day):
    return str(uuid.UUID(int=0xAD7E2026_1200_4D0C_9A00_000000000000 + day))


def makeup_gift_id(day):
    return str(uuid.UUID(int=0xAD7E2026_1200_4D0C_9A01_000000000000 + day))


def door_date(day):
    return DECEMBER_1 + dt.timedelta(days=day - 1)


def closed_days(today):
    """Door days whose door has closed by `today` (UTC date)."""
    return [d for d in DOOR_DAYS if door_date(d) < today]


class Db:
    def __init__(self, cmd):
        self.cmd = shlex.split(cmd)

    def rows(self, sql):
        """Run one SELECT through psql; rows as lists of strings ('' = NULL)."""
        copy = "COPY (%s) TO STDOUT WITH (FORMAT csv)" % sql.strip().rstrip(";")
        out = subprocess.run(
            self.cmd + ["-X", "-q", "-v", "ON_ERROR_STOP=1"],
            input=copy + ";\n",
            capture_output=True,
            text=True,
            timeout=120,
        )
        if out.returncode != 0:
            sys.exit("psql failed: %s" % out.stderr.strip())
        return list(csv.reader(io.StringIO(out.stdout)))

    def execute(self, script):
        out = subprocess.run(
            self.cmd + ["-X", "-q", "-v", "ON_ERROR_STOP=1"],
            input=script,
            capture_output=True,
            text=True,
            timeout=120,
        )
        if out.returncode != 0:
            sys.exit("psql failed (nothing applied): %s" % out.stderr.strip())
        return out.stdout


# The server's ACCOUNT_SQL, for every user at once.
USER_ACCOUNT_SQL = """
SELECT u.id,
       COALESCE(
         (SELECT (array_agg(DISTINCT d.user_id))[1]
            FROM device_bindings d
           WHERE COALESCE(u.data->'gp_deviceids', '[]'::jsonb) ? d.device_id
             AND substr(u.id::text, 15, 1) <> '5'
             AND d.user_id IS NOT NULL
             AND d.user_id <> u.id
             AND substr(d.user_id::text, 15, 1) = '5'
          HAVING count(DISTINCT d.user_id) = 1),
         u.id)
  FROM users u
"""

# claim lookup: every row/version holding any door or make-up claim.
CLAIMS_SQL = """
SELECT user_id, k
  FROM (SELECT user_id, server_state FROM characters
        UNION ALL
        SELECT user_id, server_state FROM character_versions) s,
       LATERAL jsonb_object_keys(COALESCE(s.server_state->'giftClaims', '{}'::jsonb)) k
 WHERE k LIKE 'ad7e2026-1200-4d0c-9a0%'
   AND COALESCE((s.server_state->'giftClaims'->>k)::numeric, 0) > 0
"""

LIVE_SQL = """
SELECT c.id, c.user_id, COALESCE(c.source_alt_uuid::text, ''),
       COALESCE(c.character->>'name', ''),
       EXISTS (SELECT 1 FROM test_characters t
                WHERE t.user_id = c.user_id AND t.alt_uuid = c.source_alt_uuid)
  FROM characters c
"""

VERSIONS_SQL = """
SELECT DISTINCT ON (character_id, user_id, source_alt_uuid)
       character_id, user_id, COALESCE(source_alt_uuid::text, ''), name
  FROM character_versions
 ORDER BY character_id, user_id, source_alt_uuid, saved_at DESC
"""

HOLDERS_SQL = """
SELECT account_id, day, user_id, alt_uuid, character_id
  FROM december_2026_door_holders
 WHERE NOT rehearsal
"""

ACTIVITY_SQL = """
SELECT user_id::text, day::text, 'activity' FROM player_activity_days
 WHERE day >= DATE '2026-12-01' AND day < DATE '2027-01-01'
UNION
SELECT COALESCE(c.user_id, v.user_id)::text,
       (m.recorded_at AT TIME ZONE 'UTC')::date::text, 'arena'
  FROM arena_match_results m
  LEFT JOIN characters c ON c.id = m.character_id
  LEFT JOIN LATERAL (SELECT user_id FROM character_versions cv
                      WHERE cv.character_id = m.character_id LIMIT 1) v ON TRUE
 WHERE m.recorded_at >= TIMESTAMPTZ '2026-12-01 00:00:00+00'
   AND m.recorded_at <  TIMESTAMPTZ '2027-01-01 00:00:00+00'
   AND COALESCE(c.user_id, v.user_id) IS NOT NULL
UNION
SELECT user_id::text, (to_timestamp(saved_at) AT TIME ZONE 'UTC')::date::text,
       'version:' || reason
  FROM character_versions
 WHERE saved_at >= 1796083200 AND saved_at < 1798761600
"""

TEST_SQL = "SELECT user_id, alt_uuid FROM test_characters"
AI_SQL = "SELECT user_id FROM arena_ai_copy_users"
EXISTING_SQL = "SELECT account_id, day FROM december_2026_door_makeups"

LOG_RE = re.compile(
    r"^(?P<ts>\d{4}-\d{2}-\d{2})T\S*\s.*request=\"[A-Z]+ [^\"]*?/characters?/"
    r"(?P<cid>[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12})"
)


def parse_log(path):
    """(character_id, date) pairs of a `journalctl --utc -o short-iso` extract."""
    seen = set()
    with open(path, encoding="utf-8", errors="replace") as f:
        for line in f:
            m = LOG_RE.search(line)
            if m:
                seen.add((m.group("cid").lower(), m.group("ts")))
    return seen


def compute(db, log_path, today, only_days=None):
    days = [d for d in closed_days(today) if only_days is None or d in only_days]
    day_of_date = {door_date(d).isoformat(): d for d in days}

    account = {r[0]: r[1] for r in db.rows(USER_ACCOUNT_SQL)}

    def acct(user):
        return account.get(user, user)

    ai_users = {r[0] for r in db.rows(AI_SQL)}
    test_alts = {(r[0], r[1]) for r in db.rows(TEST_SQL)}

    # Character id -> user; user -> live (name, alt, is_test); (user, alt) -> name.
    char_user = {}
    live = {}
    alt_name = {}
    for cid, user, alt, name, is_test in db.rows(LIVE_SQL):
        char_user[cid] = user
        live[user] = (name, alt, is_test == "t")
        alt_name[(user, alt)] = name
    for cid, user, alt, name in db.rows(VERSIONS_SQL):
        char_user.setdefault(cid, user)
        alt_name.setdefault((user, alt), name)

    def is_ai(user):
        return user in ai_users or live.get(user, ("", "", False))[0].endswith("(AI)")

    claimed = defaultdict(set)  # day -> accounts
    by_gift = {}
    for d in days:
        by_gift[door_gift_id(d)] = d
        by_gift[makeup_gift_id(d)] = d
    for user, key in db.rows(CLAIMS_SQL):
        d = by_gift.get(key)
        if d is not None:
            claimed[d].add(acct(user))

    existing = {(r[0], int(r[1])) for r in db.rows(EXISTING_SQL)}

    holders = {}
    for account_id, day, user, alt, cid in db.rows(HOLDERS_SQL):
        d = int(day)
        if d in days:
            holders[(account_id, d)] = (user, alt, cid)

    evidence = defaultdict(set)  # (account, day) -> {source}
    who = {}  # (account, day) -> a user seen that day
    for user, date, source in db.rows(ACTIVITY_SQL):
        d = day_of_date.get(date)
        if d is not None:
            evidence[(acct(user), d)].add(source)
            who.setdefault((acct(user), d), user)
    unmapped = 0
    if log_path:
        for cid, date in parse_log(log_path):
            d = day_of_date.get(date)
            if d is None:
                continue
            user = char_user.get(cid)
            if user is None:
                unmapped += 1
                continue
            evidence[(acct(user), d)].add("requests")
            who.setdefault((acct(user), d), user)

    owed = []
    skipped = defaultdict(int)
    # (a) offered, never claimed.
    for (account_id, d), (user, alt, cid) in sorted(holders.items(), key=lambda kv: kv[0][1]):
        if account_id in claimed[d]:
            continue
        if (account_id, d) in existing:
            skipped["already owed"] += 1
            continue
        if is_ai(user):
            skipped["AI copy"] += 1
            continue
        if (user, alt) in test_alts:
            skipped["test character"] += 1
            continue
        name = alt_name.get((user, alt), "?")
        owed.append((account_id, d, "unclaimed", name, user, "holder bound, no claim"))
    # (b) in the game, never bound.
    for (account_id, d), sources in sorted(evidence.items(), key=lambda kv: kv[0][1]):
        if (account_id, d) in holders or account_id in claimed[d]:
            continue
        if (account_id, d) in existing:
            skipped["already owed"] += 1
            continue
        user = who[(account_id, d)]
        if is_ai(user):
            skipped["AI copy"] += 1
            continue
        if live.get(user, ("", "", False))[2]:
            skipped["test character"] += 1
            continue
        name = live.get(user, ("?", "", False))[0]
        owed.append((account_id, d, "unbound", name, user, ",".join(sorted(sources))))
    owed.sort(key=lambda r: (r[1], r[3], r[0]))
    return owed, skipped, unmapped, days


def sql_literal(text):
    return "'" + text.replace("'", "''") + "'"


def insert_script(owed):
    lines = ["BEGIN;"]
    for account_id, d, reason, _name, _user, note in owed:
        assert reason in REASONS
        uuid.UUID(account_id)
        lines.append(
            "INSERT INTO december_2026_door_makeups (account_id, day, reason, note) "
            "VALUES (%s::uuid, %d, %s, %s) ON CONFLICT (account_id, day) DO NOTHING;"
            % (sql_literal(account_id), d, sql_literal(reason), sql_literal(note))
        )
    lines.append("COMMIT;")
    return "\n".join(lines) + "\n"


def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    p.add_argument("--psql", default="docker exec -i arena-db psql -U blades -d blades",
                   help="psql command line (default: through the arena-db container)")
    p.add_argument("--log", help="arena-server journal extract (journalctl --utc -o short-iso)")
    p.add_argument("--today", help="UTC date to treat as today (YYYY-MM-DD); default now")
    p.add_argument("--days", help="only these door days, e.g. 24 or 6,24")
    p.add_argument("--apply", action="store_true",
                   help="insert the listed rows (ON CONFLICT DO NOTHING); default is read-only")
    args = p.parse_args(argv)

    today = (dt.date.fromisoformat(args.today) if args.today
             else dt.datetime.now(dt.timezone.utc).date())
    only = {int(x) for x in args.days.split(",")} if args.days else None
    db = Db(args.psql)
    owed, skipped, unmapped, days = compute(db, args.log, today, only)

    w = csv.writer(sys.stdout, delimiter="\t", lineterminator="\n")
    w.writerow(["account_id", "day", "reason", "character", "user_id", "evidence"])
    for row in owed:
        w.writerow(row)

    per_day = defaultdict(lambda: defaultdict(int))
    for _a, d, reason, *_ in owed:
        per_day[d][reason] += 1
    print("# closed door days considered: %s" % ",".join(map(str, days)), file=sys.stderr)
    for d in sorted(per_day):
        print("# day %2d: %s" % (d, dict(per_day[d])), file=sys.stderr)
    print("# total owed: %d (accounts: %d)" % (len(owed), len({r[0] for r in owed})),
          file=sys.stderr)
    if skipped:
        print("# skipped: %s" % dict(skipped), file=sys.stderr)
    if args.log:
        print("# log request lines whose character id is unknown: %d" % unmapped,
              file=sys.stderr)
    if not args.log:
        print("# NOTE: no --log given; days before 2026-12-10 have little activity data",
              file=sys.stderr)

    if args.apply:
        if not owed:
            print("# nothing to apply", file=sys.stderr)
            return 0
        db.execute(insert_script(owed))
        print("# applied: %d row(s) offered to insert (existing rows untouched)" % len(owed),
              file=sys.stderr)
    else:
        print("# read-only: re-run with --apply to record these", file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
