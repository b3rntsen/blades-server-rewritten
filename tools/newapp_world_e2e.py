#!/usr/bin/env python3
"""Local end-to-end proof of the new-app world go-live path.

Drives a LOCAL arena-server and a disposable Postgres (tools/newapp_world_e2e.sh):
  real account + web credential -> client6 bnet/login copies once -> new-world write
  leaves the real world untouched -> second login reuses the copy -> no header = real
  -> one live session per (account, world): the retail and client6 sessions of one
  account stay valid side by side and both make calls at the same time, while a
  second sign-in in the SAME world still displaces the first (the control).
Phase "closed" (NEW_APP_WORLD=closed): client6 is refused, retail is served.
Phase "off" (NEW_APP_WORLD=0): a client6 login is real.
Never prints the password or tokens.
"""
import json, subprocess, sys, urllib.request, uuid, secrets
from concurrent.futures import ThreadPoolExecutor

import os

# Set by tools/newapp_world_e2e.sh.
BASE = os.environ["NB_E2E_BASE"] + "/blades.bgs.services"
TOKEN = os.environ["NB_E2E_IMPORT_TOKEN"]
PSQL = ["psql", os.environ["NB_E2E_DB_URL"], "-tAc"]
MARK = {"X-Newblades-Client": "client6/e2e"}
STATE = os.environ["NB_E2E_STATE"]
ok_all = True


def sql(q):
    return subprocess.run(PSQL + [q], capture_output=True, text=True, check=True).stdout.strip()


def call(method, path, body=None, headers=None, auth=None):
    h = {"Content-Type": "application/json"}
    h.update(headers or {})
    if auth:
        h["Authorization"] = "Session=" + auth
    data = None if body is None else json.dumps(body).encode()
    req = urllib.request.Request(BASE + path, data=data, method=method, headers=h)
    try:
        with urllib.request.urlopen(req, timeout=60) as r:
            return r.status, json.loads(r.read() or b"null")
    except urllib.error.HTTPError as e:
        return e.code, (e.read() or b"")[:300].decode(errors="replace")


def check(name, cond, detail=""):
    global ok_all
    ok_all &= bool(cond)
    print(("PASS " if cond else "FAIL ") + name + (f"  [{detail}]" if detail else ""))


def real_digest(uid):
    return sql(f"SELECT md5(string_agg(c::text, '|' ORDER BY c.id)) FROM public.characters c WHERE user_id = '{uid}'")


def login(user, pw, marked):
    return call("POST", "/api/authentication/v1/public/auth/bnet/login",
                {"username": user, "password": pw, "deviceId": None, "platform": "gp"},
                MARK if marked else None)


def phase_on():
    # 1. A real-world account, as the retail client makes it (no marker).
    st, r = call("POST", "/api/authentication/v1/public/auth/anon",
                 {"userId": None, "deviceId": "e2e-retail-" + uuid.uuid4().hex[:8], "platform": "gp"})
    check("retail anon login (real world)", st == 200, st)
    tok = r["session"]["token"]
    st, chars = call("GET", "/api/game/v1/public/characters", auth=tok)
    check("real character listed", st == 200 and chars.get("characters"), st)
    char_id = chars["characters"][0]["id"]
    uid = sql(f"SELECT user_id FROM public.characters WHERE id = '{char_id}'")
    # 2. The web sets a game login (dev route, as newblades-web does).
    user, pw = "e2e" + secrets.token_hex(3), "pw-" + secrets.token_hex(8)
    st, _ = call("POST", "/api/dev/v1/arena-credentials", {"userId": uid, "username": user, "password": pw},
                 {"X-Import-Token": TOKEN})
    check("web credential set via dev route", st == 200, st)
    before = real_digest(uid)
    copies0 = sql("SELECT count(*) FROM newapp.world_copies")
    # 3. client6 signs in with the web credential.
    st, r = login(user, pw, True)
    check("client6 bnet/login with web credential", st == 200, st)
    tok6 = r["session"]["token"]
    sid6 = tok6.split("|")[0] if "|" in tok6 else None
    check("account copied once at sign-in", sql(f"SELECT count(*) FROM newapp.world_copies WHERE user_id = '{uid}'") == "1")
    check("copied character exists in newapp", sql(f"SELECT count(*) FROM newapp.characters WHERE id = '{char_id}'") == "1")
    check("session persisted as new_app at sign-in (before any other request)",
          sql(f"SELECT count(*) FROM sessions WHERE user_id = '{uid}' AND realm = 'new_app'") == "1")
    # 4. A new-world write (town rename) through the client6 session.
    st, _ = call("POST", f"/api/game/v1/public/characters/{char_id}/towns/current/name", {"name": "Newapptown"}, MARK, tok6)
    check("new-world town rename", st == 200, st)
    check("rename landed in newapp", sql(f"SELECT town->>'name' FROM newapp.characters WHERE id = '{char_id}'") == "Newapptown",
          sql(f"SELECT town->>'name' FROM newapp.characters WHERE id = '{char_id}'"))
    check("real world unchanged (digest)", real_digest(uid) == before)
    # 4b. Sticky: the same session WITHOUT the header still reads the new world.
    st, c = call("GET", f"/api/game/v1/public/characters/{char_id}/towns/current", auth=tok6)
    town = json.dumps(c)
    check("client6 session without header stays in new world", st == 200 and "Newapptown" in town, st)
    # 5. Second client6 login reuses the copy.
    st, r = login(user, pw, True)
    check("second client6 login", st == 200, st)
    tok6b = r["session"]["token"]
    # Control for the per-world rule: inside ONE world the newest sign-in still wins.
    st, _ = call("GET", "/api/game/v1/public/characters", None, MARK, tok6)
    check("control: a second client6 sign-in displaces the first client6 session", 400 <= st < 500, st)
    check("no second copy", sql(f"SELECT count(*) FROM newapp.world_copies WHERE user_id = '{uid}'") == "1")
    st, c = call("GET", f"/api/game/v1/public/characters/{char_id}/towns/current", None, MARK, r["session"]["token"])
    check("second login sees new-world rename", st == 200 and "Newapptown" in json.dumps(c), st)
    # 6. No header = real world.
    st, r = login(user, pw, False)
    check("retail-style login (no header)", st == 200, st)
    tok_r = r["session"]["token"]
    # 6a. Owner 2026-12-26: both apps signed in AND active at the same time.
    st, _ = call("GET", "/api/game/v1/public/characters", None, MARK, tok6b)
    check("the retail sign-in leaves the client6 session live", st == 200, st)
    check("both sessions persisted, one per world",
          sql(f"SELECT string_agg(COALESCE(realm, 'real'), ',' ORDER BY COALESCE(realm, 'real')) FROM sessions "
              f"WHERE user_id = '{uid}' AND expires_at > now()") == "new_app,real",
          sql(f"SELECT string_agg(COALESCE(realm, 'real'), ',') FROM sessions WHERE user_id = '{uid}' AND expires_at > now()"))

    def town_of(tok, marked):
        st, c = call("GET", f"/api/game/v1/public/characters/{char_id}/towns/current", None, MARK if marked else None, tok)
        return st, json.dumps(c)

    jobs = [(tok6b, True)] * 12 + [(tok_r, False)] * 12
    with ThreadPoolExecutor(max_workers=8) as ex:
        results = list(ex.map(lambda a: (a[1],) + town_of(*a), jobs))
    six = [r for r in results if r[0]]
    ret = [r for r in results if not r[0]]
    check("24 interleaved calls from both sessions all answered 200",
          all(r[1] == 200 for r in results), [r[1] for r in results])
    check("every concurrent client6 call read the NEW world", all("Newapptown" in r[2] for r in six))
    check("every concurrent retail call read the REAL world", all("Newapptown" not in r[2] for r in ret))
    st, c = call("GET", f"/api/game/v1/public/characters/{char_id}/towns/current", auth=tok_r)
    check("no header reads the real world", st == 200 and "Newapptown" not in json.dumps(c), st)
    st, _ = call("POST", f"/api/game/v1/public/characters/{char_id}/towns/current/name", {"name": "Realtown"}, None, r["session"]["token"])
    check("real-world rename", st == 200, st)
    check("real rename landed in public", sql(f"SELECT town->>'name' FROM public.characters WHERE id = '{char_id}'") == "Realtown")
    check("new world kept its own name", sql(f"SELECT town->>'name' FROM newapp.characters WHERE id = '{char_id}'") == "Newapptown")
    # A fresh client6 sign-in: it displaces client6's older session, never retail's.
    st, r = login(user, pw, True)
    st2, _ = call("GET", "/api/game/v1/public/characters", None, MARK, r["session"]["token"])
    check("final client6 session is live", st == 200 and st2 == 200, f"{st} {st2}")
    st, _ = call("GET", "/api/game/v1/public/characters", auth=tok_r)
    check("the retail session survives the next client6 sign-in", st == 200, st)
    st, _ = call("GET", "/api/game/v1/public/characters", None, MARK, tok6b)
    check("control: the older client6 session did not", 400 <= st < 500, st)
    json.dump({"user": user, "pw": pw, "uid": uid, "char": char_id, "tok6": r["session"]["token"]}, open(STATE, "w"))


def phase_off():
    s = json.load(open(STATE))
    copies = sql("SELECT count(*) FROM newapp.world_copies")
    newname = sql(f"SELECT town->>'name' FROM newapp.characters WHERE id = '{s['char']}'")
    st, rr = login(s["user"], s["pw"], False)
    check("flag off: retail login works", st == 200, st)
    st, r = login(s["user"], s["pw"], True)
    check("flag off: client6 login works", st == 200, st)
    # With the world off both apps play the SAME real characters, so the
    # one-session rule spans both again (two live sessions = two writers).
    st, _ = call("GET", "/api/game/v1/public/characters", auth=rr["session"]["token"])
    check("flag off: a client6 sign-in displaces the retail session (one world, one session)", 400 <= st < 500, st)
    st, c = call("GET", f"/api/game/v1/public/characters/{s['char']}/towns/current", None, MARK, r["session"]["token"])
    check("flag off: client6 reads the REAL world", st == 200 and "Realtown" in json.dumps(c) and "Newapptown" not in json.dumps(c), st)
    st, _ = call("POST", f"/api/game/v1/public/characters/{s['char']}/towns/current/name", {"name": "Offtown"}, MARK, r["session"]["token"])
    check("flag off: write goes to public", st == 200 and sql(f"SELECT town->>'name' FROM public.characters WHERE id = '{s['char']}'") == "Offtown")
    check("flag off: new world untouched", sql(f"SELECT town->>'name' FROM newapp.characters WHERE id = '{s['char']}'") == newname
          and sql("SELECT count(*) FROM newapp.world_copies") == copies)
    check("flag off: session not marked", sql(f"SELECT count(*) FROM sessions WHERE user_id = '{s['uid']}' AND realm IS NULL") != "0")


def phase_closed():
    s = json.load(open(STATE))
    pub = sql(f"SELECT md5(town::text) FROM public.characters WHERE id = '{s['char']}'")
    # First, before any login evicts it: the new-app session from the flag-on run,
    # restored from sessions.realm after the restart, used WITHOUT the header.
    st, _ = call("GET", "/api/game/v1/public/characters", auth="00000000-0000-0000-0000-000000000000|x")
    check("closed: control, a dead token is rejected (4xx, not 503) on this route", 400 <= st < 500, st)
    st, _ = call("GET", "/api/game/v1/public/characters", auth=s["tok6"])
    check("closed: the earlier new-app session WITHOUT the header is refused", st == 503, st)
    st, _ = login(s["user"], s["pw"], True)
    check("closed: client6 login refused 503", st == 503, st)
    st, r = login(s["user"], s["pw"], False)
    check("closed: retail login still works", st == 200, st)
    st, _ = call("GET", "/api/game/v1/public/characters", None, MARK, r["session"]["token"])
    check("closed: a marked request on a retail session refused", st == 503, st)
    st, _ = call("GET", "/api/game/v1/public/characters", auth=r["session"]["token"])
    check("closed: retail request served", st == 200, st)
    check("closed: real character untouched", sql(f"SELECT md5(town::text) FROM public.characters WHERE id = '{s['char']}'") == pub)


{"on": phase_on, "off": phase_off, "closed": phase_closed}[sys.argv[1]]()
print("ALL PASS" if ok_all else "SOME FAILED")
sys.exit(0 if ok_all else 1)
