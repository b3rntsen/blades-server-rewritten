#!/usr/bin/env python3
"""Free for All weapons claimed in the wrong weapon class: list them and (only
with --apply) file one correct-class replacement gift for each (report #938,
owner decision td-938, option A).

Newblades promised that Free for All event weapons follow each player's
website weapon-class choice (Light / Versatile / Heavy, tracker #907). That was
not live for the 26 December 2026 Free for All: its weapons were minted in the
old shuffled order over all nine types. Fork PR #889 now re-resolves every
UNCLAIMED event weapon for the current choice
(server/src/arena/arena_fight_gift.rs `resolve_event_weapons`), so only weapons
CLAIMED before that are wrong. For each claimed weapon whose class the player
has unticked, this files ONE replacement: the same set (Divine Nordic Steel),
quantity and Arcane tier, of the type the #889 picker gives that weapon now.
Players keep the wrong weapons.

THE PICKER, mirrored from `ArenaEvent::weapon_for_classes` (arena_event.rs):
the account's shuffled order of the nine types (`weapon_order`, seeded by the
account and the event id), with the unticked classes' types left out, walked
in turn — weapon k is slots[(k - 1) % len(slots)]. With several classes ticked
the walk interleaves them in the shuffled order; with one class it cycles that
class's three types. A replacement for weapon k is exactly what #889 would pay
for weapon k had it still been unclaimed. The port is checked twice: by golden
vectors shared with a Rust test (arena_event.rs
`the_regrant_script_mirrors_the_weapon_order`), and at run time against every
stored weapon of the event (each must be the no-choice pick, as minted, or the
pick for the current choice, as #889 re-resolved it); a run with a disagreement
refuses --apply.

"The player's choice" is the account's CURRENT `arena_weapon_gift_classes` row
(no row = all three = never a mismatch). A choice stored after the weapon was
claimed is flagged in the `note` column (`chosen after claim`), not skipped.

DELIVERY. A new `arena_fight_gifts` row per replacement — the same claimable
gift channel the event weapons themselves use — for the same character and alt
that the wrong weapon's gift was filed to, claimable at once:

  * milestone = the event's milestone for seq 200 + k (`ArenaEvent::milestone`):
    inside the event's milestone space, so the gift carries the event's
    backpack rule, but outside its weapon seqs (1..99) and prize seqs
    (100, 101), so #889 never re-resolves it and the leaderboard never counts it;
  * id = a name-based uuid of the wrong gift's id, so a re-run inserts nothing
    (`ON CONFLICT DO NOTHING`, one transaction).

Runs ON the arena box (psql through the arena-db container by default):

    python3 script/regrant_ffa_weapons_938.py              # dry run, prints the list
    sudo python3 script/regrant_ffa_weapons_938.py \\
        --web-db /var/lib/newblades/db/blades.db           # + Discord ids/names
    python3 script/regrant_ffa_weapons_938.py --apply      # files the gifts

Python 3.9, standard library only.
"""

import argparse
import csv
import datetime as dt
import hashlib
import io
import json
import shlex
import sqlite3
import subprocess
import sys
import uuid

DEFAULT_EVENT = "free-for-all-2026-12-26"
MILESTONE_STRIDE = 1_000_000
PRIZE_SIGIL_SEQ = 100
REGRANT_SEQ_OFFSET = 200
REGRANT_NAMESPACE = uuid.uuid5(uuid.NAMESPACE_URL, "newblades:report-938:ffa-weapon-regrant")

LIGHT, VERSATILE, HEAVY = "Light", "Versatile", "Heavy"

# MONTHLY_WEAPON_SETS[NORDIC_STEEL_SET] (arena_fight_gift.rs), in set order.
NORDIC_STEEL = [
    ("02503c3a-52f4-4d1a-b05c-75a76272966b", "Divine Nordic Steel Battleaxe"),
    ("aa13c5c7-864d-4b77-9d1d-2909b7cd4d92", "Divine Nordic Steel Dagger"),
    ("ef2d3e37-5703-4091-ac44-f94367098bef", "Divine Nordic Steel Greatsword"),
    ("f644872a-3723-4fe5-b0a0-edfdefdba28c", "Divine Nordic Steel Hand Axe"),
    ("fa1a3a6e-6752-4157-b7a6-f8ec19c12e7e", "Divine Nordic Steel Light Hammer"),
    ("9f62e950-87ac-4b18-bfd1-8f958f0f3f70", "Divine Nordic Steel Longsword"),
    ("d21205fe-0009-4208-bffd-6c5ca42938ad", "Divine Nordic Steel Mace"),
    ("745244a6-0ac0-44e5-b728-5563df61e1e6", "Divine Nordic Steel War Axe"),
    ("99525bb7-84d4-4520-877d-2f21f6b059ec", "Divine Nordic Steel Warhammer"),
]
# SET_SLOT_CLASSES (arena_fight_gift.rs).
SLOT_CLASSES = [HEAVY, LIGHT, HEAVY, LIGHT, LIGHT, VERSATILE, VERSATILE, VERSATILE, HEAVY]
SLOT_OF = {t: i for i, (t, _) in enumerate(NORDIC_STEEL)}
ALL = (True, True, True)

M64 = (1 << 64) - 1


def seed(parts, nonce):
    """crate::jewelry_roll::seed: FNV-1a 64 over the parts, then nonce LE."""
    h = 0xCBF29CE484222325
    for part in parts:
        for b in part:
            h = ((h ^ b) * 0x100000001B3) & M64
    for b in nonce.to_bytes(8, "little"):
        h = ((h ^ b) * 0x100000001B3) & M64
    return h


def splitmix(state):
    """arena_event.rs splitmix: (new state, output)."""
    state = (state + 0x9E3779B97F4A7C15) & M64
    z = state
    z = ((z ^ (z >> 30)) * 0xBF58476D1CE4E5B9) & M64
    z = ((z ^ (z >> 27)) * 0x94D049BB133111EB) & M64
    return state, z ^ (z >> 31)


def weapon_order(user_id, event_id):
    """ArenaEvent::weapon_order."""
    order = list(range(9))
    state = seed([uuid.UUID(user_id).bytes, event_id.encode()], 0x0526)
    for i in range(8, 0, -1):
        state, r = splitmix(state)
        j = r % (i + 1)
        order[i], order[j] = order[j], order[i]
    return order


def allows(classes, cls):
    light, versatile, heavy = classes
    return {LIGHT: light, VERSATILE: versatile, HEAVY: heavy}[cls]


def or_all(classes):
    return classes if any(classes) else ALL


def weapon_slots(user_id, event_id, classes):
    """ArenaEvent::weapon_slots."""
    classes = or_all(classes)
    return [s for s in weapon_order(user_id, event_id) if allows(classes, SLOT_CLASSES[s])]


def weapon_slot_for(user_id, event_id, k, classes):
    """The set slot of ArenaEvent::weapon_for_classes(user, k, classes)."""
    slots = weapon_slots(user_id, event_id, classes)
    return slots[(max(k, 1) - 1) % len(slots)]


def event_ordinal(event_id):
    """free_for_all(): the ordinal is the opening date as YYYYMMDD."""
    prefix = "free-for-all-"
    if not event_id.startswith(prefix):
        sys.exit("only Free for All events are supported, got %r" % event_id)
    return int(dt.date.fromisoformat(event_id[len(prefix):]).strftime("%Y%m%d"))


def milestone(ordinal, seq):
    return -(ordinal * MILESTONE_STRIDE + seq)


def regrant_gift_id(wrong_gift_id):
    return str(uuid.uuid5(REGRANT_NAMESPACE, "report-938:" + str(uuid.UUID(wrong_gift_id))))


def classes_label(classes):
    names = [n for n, on in zip((LIGHT, VERSATILE, HEAVY), classes) if on]
    return "+".join(names) if names else "-"


# The website's arena account id of a Discord user (web/lib/arena-transfer.ts
# `arenaUserId`). Its namespace string has every non-hex character — the
# hyphens too — replaced by "0", leaving 38 hex digits, so Node hashes 19
# namespace bytes: not uuid.uuid5.
ARENA_USER_NS = bytes.fromhex("6e771c2a00e0b01ade0a4e000e0b0ade0a0e0a")


def arena_user_id(discord_id):
    b = bytearray(hashlib.sha1(ARENA_USER_NS + ("discord:%s" % discord_id).encode()).digest()[:16])
    b[6] = (b[6] & 0x0F) | 0x50
    b[8] = (b[8] & 0x3F) | 0x80
    return str(uuid.UUID(bytes=bytes(b)))


class Db:
    def __init__(self, cmd):
        self.cmd = shlex.split(cmd)

    def rows(self, sql):
        copy = "COPY (%s) TO STDOUT WITH (FORMAT csv)" % sql.strip().rstrip(";")
        out = subprocess.run(
            self.cmd + ["-X", "-q", "-v", "ON_ERROR_STOP=1"],
            input=copy + ";\n", capture_output=True, text=True, timeout=120,
        )
        if out.returncode != 0:
            sys.exit("psql failed: %s" % out.stderr.strip())
        return list(csv.reader(io.StringIO(out.stdout)))

    def execute(self, script):
        out = subprocess.run(
            self.cmd + ["-X", "-q", "-v", "ON_ERROR_STOP=1"],
            input=script, capture_output=True, text=True, timeout=120,
        )
        if out.returncode != 0:
            sys.exit("psql failed (nothing applied): %s" % out.stderr.strip())
        return out.stdout


def gifts_sql(ordinal):
    # Weapon seqs 1..99 of the event (PRIZE_SIGIL_SEQ and up are prizes).
    lo, hi = milestone(ordinal, PRIZE_SIGIL_SEQ - 1), milestone(ordinal, 1)
    return """
SELECT g.id, g.user_id, g.character_id, COALESCE(g.source_alt_uuid::text, ''),
       (-g.milestone) %% %d, g.item::text, COALESCE(g.granted_at::text, ''),
       COALESCE(c.light::text, ''), COALESCE(c.versatile::text, ''),
       COALESCE(c.heavy::text, ''),
       COALESCE(EXTRACT(EPOCH FROM c.updated_at)::bigint::text, ''),
       COALESCE((SELECT ch.character->>'name' FROM characters ch
                  WHERE ch.id = g.character_id
                    AND ch.source_alt_uuid IS NOT DISTINCT FROM g.source_alt_uuid),
                (SELECT v.name FROM character_versions v
                  WHERE v.character_id = g.character_id
                    AND v.source_alt_uuid IS NOT DISTINCT FROM g.source_alt_uuid
                  ORDER BY v.saved_at DESC LIMIT 1), '?')
  FROM arena_fight_gifts g
  LEFT JOIN arena_weapon_gift_classes c ON c.user_id = g.user_id
 WHERE g.milestone BETWEEN %d AND %d
 ORDER BY g.user_id, g.milestone
""" % (MILESTONE_STRIDE, lo, hi)


def existing_sql(ordinal):
    lo = milestone(ordinal, REGRANT_SEQ_OFFSET + PRIZE_SIGIL_SEQ - 1)
    hi = milestone(ordinal, REGRANT_SEQ_OFFSET + 1)
    return ("SELECT id, granted_at IS NOT NULL FROM arena_fight_gifts "
            "WHERE milestone BETWEEN %d AND %d" % (lo, hi))


def pg_bool(text):
    """A boolean as COPY prints it ('t') or as `::text` renders it ('true')."""
    if text not in ("t", "true", "f", "false"):
        raise ValueError("not a boolean: %r" % text)
    return text in ("t", "true")


def parse_gift(r):
    (gid, user, char, alt, seq, item, granted, light, versatile, heavy, chosen_at,
     name) = r
    chosen = light != ""
    return {
        "id": gid, "user": user, "character": char, "alt": alt, "seq": int(seq),
        "item": json.loads(item), "granted_at": int(granted) if granted else None,
        "classes": (pg_bool(light), pg_bool(versatile), pg_bool(heavy)) if chosen else ALL,
        "chosen": chosen, "chosen_at": int(chosen_at) if chosen_at else None,
        "name": name,
    }


def stored_template(item):
    return str(item.get("itemTemplateId", "")).lower() if isinstance(item, dict) else ""


def self_check(gifts, event_id):
    """Every stored weapon of the event must be the no-choice pick (as minted
    before #889) or the pick for the account's current choice (as #889
    re-resolves an unclaimed one). Returns the disagreeing gifts."""
    bad = []
    for g in gifts:
        slot = SLOT_OF.get(stored_template(g["item"]))
        if slot is None:
            bad.append((g, "not a Nordic Steel weapon"))
            continue
        ok = {weapon_slot_for(g["user"], event_id, g["seq"], ALL),
              weapon_slot_for(g["user"], event_id, g["seq"], g["classes"])}
        if slot not in ok:
            bad.append((g, "stored %s, picker gives %s" % (
                NORDIC_STEEL[slot][1], "/".join(NORDIC_STEEL[s][1] for s in sorted(ok)))))
    return bad


def compute(gifts, event_id, ordinal):
    """The replacements owed: one per claimed weapon of an unticked class."""
    owed = []
    for g in gifts:
        if g["granted_at"] is None:
            continue  # #889 re-resolves it before it is paid
        slot = SLOT_OF.get(stored_template(g["item"]))
        if slot is None or allows(or_all(g["classes"]), SLOT_CLASSES[slot]):
            continue
        new_slot = weapon_slot_for(g["user"], event_id, g["seq"], g["classes"])
        item = {
            "itemTemplateId": NORDIC_STEEL[new_slot][0],
            "quantity": int(g["item"].get("quantity", 1)),
        }
        if g["item"].get("arcaneTier") is not None:
            item["arcaneTier"] = int(g["item"]["arcaneTier"])
        note = []
        if g["chosen_at"] is not None and g["chosen_at"] > g["granted_at"]:
            note.append("chosen after claim")
        owed.append({
            "gift": g, "wrong_slot": slot, "new_slot": new_slot, "item": item,
            "new_id": regrant_gift_id(g["id"]),
            "milestone": milestone(ordinal, REGRANT_SEQ_OFFSET + g["seq"]),
            "note": ",".join(note),
        })
    owed.sort(key=lambda o: (o["gift"]["name"].lower(), o["gift"]["user"], o["gift"]["seq"]))
    return owed


def sql_literal(text):
    return "'" + text.replace("'", "''") + "'"


def insert_script(owed, now_secs):
    lines = ["BEGIN;"]
    for o in owed:
        g = o["gift"]
        for u in (o["new_id"], g["user"], g["character"]):
            uuid.UUID(u)
        alt = "NULL" if not g["alt"] else "%s::uuid" % sql_literal(str(uuid.UUID(g["alt"])))
        lines.append(
            "INSERT INTO arena_fight_gifts (id, user_id, character_id, source_alt_uuid, "
            "milestone, item, created_at, granted_at, available_from) VALUES "
            "(%s::uuid, %s::uuid, %s::uuid, %s, %d, %s::jsonb, %d, NULL, NULL) "
            "ON CONFLICT DO NOTHING;"
            % (sql_literal(o["new_id"]), sql_literal(g["user"]), sql_literal(g["character"]),
               alt, o["milestone"], sql_literal(json.dumps(o["item"], sort_keys=True)),
               now_secs)
        )
    lines.append("COMMIT;")
    return "\n".join(lines) + "\n"


def discord_of(web_db, users):
    """Arena user id -> (discord id, discord username) from the website's DB."""
    con = sqlite3.connect("file:%s?mode=ro" % web_db, uri=True)
    want = set(users)
    out = {}
    for did, name in con.execute("SELECT id, discord_username FROM users"):
        a = arena_user_id(did)
        if a in want:
            out[a] = (did, name)
    return out


def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    p.add_argument("--psql", default="docker exec -i arena-db psql -U blades -d blades",
                   help="psql command line (default: through the arena-db container)")
    p.add_argument("--event", default=DEFAULT_EVENT, help="Free for All event id")
    p.add_argument("--web-db", help="website SQLite DB, read-only, for Discord ids/names")
    p.add_argument("--apply", action="store_true",
                   help="file the listed gifts (ON CONFLICT DO NOTHING); default is read-only")
    args = p.parse_args(argv)

    ordinal = event_ordinal(args.event)
    db = Db(args.psql)
    gifts = [parse_gift(r) for r in db.rows(gifts_sql(ordinal))]
    bad = self_check(gifts, args.event)
    owed = compute(gifts, args.event, ordinal)
    existing = {r[0]: pg_bool(r[1]) for r in db.rows(existing_sql(ordinal))}
    discord = discord_of(args.web_db, {o["gift"]["user"] for o in owed}) if args.web_db else {}

    w = csv.writer(sys.stdout, delimiter="\t", lineterminator="\n")
    w.writerow(["character", "discord_id", "discord_name", "account", "character_id", "alt",
                "weapon", "claimed_template", "claimed_type", "claimed_class", "chosen",
                "replacement_template", "replacement_type", "replacement_class",
                "arcane", "wrong_gift_id", "new_gift_id", "state", "note"])
    for o in owed:
        g = o["gift"]
        did, dname = discord.get(g["user"], ("", ""))
        state = ("claimed" if existing[o["new_id"]] else "filed") if o["new_id"] in existing \
            else "new"
        w.writerow([g["name"], did, dname, g["user"], g["character"], g["alt"], g["seq"],
                    NORDIC_STEEL[o["wrong_slot"]][0], NORDIC_STEEL[o["wrong_slot"]][1],
                    SLOT_CLASSES[o["wrong_slot"]], classes_label(g["classes"]),
                    o["item"]["itemTemplateId"], NORDIC_STEEL[o["new_slot"]][1],
                    SLOT_CLASSES[o["new_slot"]], o["item"].get("arcaneTier", ""),
                    g["id"], o["new_id"], state, o["note"]])

    claimed = [g for g in gifts if g["granted_at"] is not None]
    err = sys.stderr
    print("# event %s (ordinal %d): %d weapon gifts, %d claimed, %d claimed by an account "
          "with a class choice" % (args.event, ordinal, len(gifts), len(claimed),
                                    sum(1 for g in claimed if g["chosen"])), file=err)
    print("# picker self-check: %d of %d stored weapons agree with the port"
          % (len(gifts) - len(bad), len(gifts)), file=err)
    for g, why in bad:
        print("#   DISAGREES: gift %s (user %s, weapon %d): %s"
              % (g["id"], g["user"], g["seq"], why), file=err)
    new = [o for o in owed if o["new_id"] not in existing]
    print("# replacements owed: %d (players: %d); already filed: %d; to file now: %d"
          % (len(owed), len({o["gift"]["user"] for o in owed}), len(owed) - len(new), len(new)),
          file=err)

    if args.apply:
        if bad:
            print("# REFUSED: the picker self-check disagrees; nothing applied", file=err)
            return 2
        if not new:
            print("# nothing to apply", file=err)
            return 0
        now = int(dt.datetime.now(dt.timezone.utc).timestamp())
        db.execute(insert_script(new, now))
        print("# applied: %d gift row(s) offered to insert (existing rows untouched)"
              % len(new), file=err)
    else:
        print("# read-only: re-run with --apply to file these", file=err)
    return 0


if __name__ == "__main__":
    sys.exit(main())
