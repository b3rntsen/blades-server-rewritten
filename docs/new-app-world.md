# The new-app world

Owner decision C (2026-12-25): *"people loading in in new app first time creates
a copy of the character at that time, then everything is a separate data world"*.
Players may sign in from the new app (client6) with the character they already
have. Nothing a new-app session does may change what the original client plays
with.

It is OFF until arena-server runs with `NEW_APP_WORLD=1`. With it off, no request
is ever placed in the new world and the second pool is never built. The migration
only adds a schema, functions and a nullable column, so it changes no row of the
real world.

## Design

**One schema per world, one code path.** Game state lives in Postgres tables that
the code names without a schema (`characters`, `quests`, `arena_match_results`, …).
The new world is a second schema, `newapp`. It holds a table of the same shape
for every per-player table in `public`. A connection with
`search_path = newapp, public` reads and writes those copies. A table both worlds
share exists only in `public`, so the same SQL resolves to it from either world.

- Migration `2026-12-25-000000-0000_new_app_world` adds these functions:
  - `newapp_shared_tables()` lists the tables that exist once for both worlds.
  - `newapp_ensure_schema()` mirrors every other `public` table into `newapp`.
    It runs at every start, so a table that a later migration adds is mirrored
    and doesn't fall through to the real one. It also adds new columns.
  - `newapp_copy_user(uuid)` copies one account on its first sign-in.
  - `newapp_wipe()` empties the new world.
- **A table nobody listed is separated, never shared.** Forgetting a table in the
  shared list can't leak new-app play into the real world.
- `DbPool` (`server/src/main.rs`) holds two bb8 pools. `get()` picks the pool by
  the current task's realm. A new-app request with no new-app pool **fails
  closed**: it never falls back to the real pool.
- The realm is task-scoped (`server/src/realm.rs`):
  - The request middleware wraps the handler in `realm::scope`.
  - Background work started from a handler keeps its realm through
    `realm::spawn` / `realm::spawn_local`.
  - Long-lived workers carry the realm on the work item. The matchmaker carries
    it on `TicketRequest`, and the economy writer on `MatchEconomyOutcome`.

**Which session is a new-app session.**
- client6 sends `X-Newblades-Client: client6/<build>` on every backend request
  (newblades-project PR #963).
  - Only a value starting with `client6` counts.
  - The retail client was never built with the header, so a Bethesda client
    can't land in the new world by accident.
  - Someone who sends it on purpose only moves themselves into the new world.
- Once a session has been seen with the marker, it stays a new-app session:
  - The mark is kept in `Session.new_app`, copied on token refresh, and persisted
    in `sessions.realm` so it survives a restart.
  - So a request without the header still stays in the new world. Examples are
    matchmaking from an older client6, or a browser WebSocket, which can't send
    headers.

- The world is decided at sign-in. A session minted by a marked request
  (`auth/bnet/login`, `auth/anon`, `link/force`, `refresh`) is a new-app session
  from its first moment: `session::persist_session` marks it and writes
  `sessions.realm` before the response goes out.
- A browser WebSocket cannot send headers, so `?nb_client=client6%2F<build>` on
  the URL counts as the marker too (client6's `ClientMarker.SocketUrl`).

**Copy on first sign-in.**
- The sign-in that mints the first new-app session of an account copies it
  (`newapp_copy_user`). If that copy fails, the session's next request runs the
  same idempotent copy before its handler and gets 503 if it fails again. It
  copies the following, as they are at that moment:
  - the account's `characters`,
  - every table that has a `user_id` column,
  - every table that has a `character_id` column, for that account's characters.
- Hand-made snapshot tables (`*backup*`, `*_bk<date>*`, `*_before_<date>*`:
  `newapp_is_snapshot()`) are mirrored but their rows are not copied. Production
  has ~150 of them next to ~70 live tables.
- An IDENTITY column of a mirrored table draws from the real table's sequence,
  like a serial column's copied default does, so ids stay unique across both
  worlds and a later copy can never collide with a row the new world made.
- The copy is idempotent (`newapp.world_copies`, plus an advisory lock), so two
  racing requests copy once.
- If the copy fails, the request gets 503. A handler never sees a half world.

**Arena.**
- Tickets of different worlds are never paired. `pair_humans` runs one round per
  world, and last call stays inside the lone ticket's world.
- A match reads loadouts from its tickets' world. Its results are written back to
  that world: trophies, rank, season and guild score, h2h, rewards.
- The leaderboard and the guild recompute are cached and debounced per world.
- AI opponents are copies drawn from the shared roster and are never written to.

**What the new world does not get.** Server-wide background jobs run in the
real world only. In the new world nothing runs them:
- the h2h reconcile (`ranking::spawn_h2h_reconcile_task`),
- Free-for-All finalisation and prizes (`arena_event_prizes::spawn_tick_task`),
- the guild trophy recompute at start-up,
- the supporter slow-sell queue worker (a slow-sell queued in the new world is
  never sold).
None of them writes new-app play into the real world; they only leave the new
world without that upkeep. Arena fairplay telemetry (`arena_fairplay_rounds`)
is written to the match's own world.

**One live session per account, across both worlds.** A sign-in makes its
session the account's only live one (`claim_account_for_this_device_keeping`).
So signing in to client6 signs the same account out of the retail app, and
the other way round; each app signs in again when it is next used.

## Owner points

1. **Turning it on.** Set `NEW_APP_WORLD=1` in `arena.env`. That file is the
   root-owned copy on the box. Then recreate arena-server.
   `docker-compose.arena.yml` now passes the variable through, with default `0`.
   The migration must be applied first; the container's migrate step does that.
   The whole go-live (backup, env, compose line, recreate, edge, content,
   verification) is one script in the capture repository:
   `scripts/newapp-golive.sh` (dethele-com/newblades-project,
   docs/newapp-golive.md).
1a. **Rolling back.** `NEW_APP_WORLD=closed`, then recreate. `0` is not a
   rollback once the app is handed out: with the world off, a client6 session
   is served from the real world and its play lands on real characters.
   `closed` answers every client6 request, and every session that was a new-app
   session, with 503. Retail is not affected. The new world's data is kept.
2. **What is shared.** These tables exist once for both worlds:
   - accounts and sign-in: `users`, `sessions`, `device_bindings`, `arena_credentials`
   - migration ledgers
   - the season calendar and admin configuration: `arena_seasons`, ranking
     config, server settings, announcements, `gift_overrides`, community events,
     free-for-all runs
   - the AI mimic roster
   - the test-character registry

   Gift overrides and announcements set for the real world therefore also apply
   in the new one. Everything else is separate.
3. **Guilds start empty.** A guild belongs to all its members, so guild tables
   are not copied. A copied character starts guildless in the new world.
4. **Foreign keys and triggers are not copied** to the `newapp` tables. Columns,
   defaults, NOT NULL, CHECKs and unique indexes are, so a unique character name
   stays unique inside the new world. The new world is a test copy; it is not
   held to the real world's referential checks.
5. **The copy is taken once.** Play in the original client after the first
   new-app sign-in is not carried over. To take a fresh copy for everyone, run
   `deploy/arena.sh newapp-wipe --yes`. It empties every `newapp` table and the
   copy ledger, then restarts arena-server, which caches the accounts it has
   copied. The real world is not touched.
6. **Matchmaking pools split.** New-app players only meet new-app players or AI.
   With few testers, expect mostly AI matches.
7. **Fail closed.** If `newapp_ensure_schema()` fails at start-up, the server
   logs it and runs without the new world. A client6 request then gets an error
   instead of being served from real data.
8. **Connection budget.** The new world's pool holds 4 connections, and the real
   one holds 10. Both count against `max_connections = 20`.

## Tests

- `realm::tests`: the flag (`0`/`1`/`closed`), the header and the socket query
  marker, task scoping, fail closed without a pool, and a session minted by a
  new-app request being new-app from the start.
- `tools/newapp_world_e2e.sh`: the whole path against a local arena-server and
  a disposable Postgres, in all three modes (web credential, client6 sign-in
  copies once, new-world write leaves the real world byte-identical, sticky
  session, second sign-in reuses the copy, no header is real, `closed` refuses
  only client6, `0` is all real).
- `realm::world_sql_tests`: the migration against a real Postgres. It checks the
  copy on first sign-in, that the realm's writes land in the copy, that the real
  tables keep the same digest, and that a wipe empties only `newapp`. It needs
  `TEST_DATABASE_URL` pointing at an **empty** database and skips otherwise.
- The matchmaker and engine tests check that worlds are never paired and that a
  match records into its own world.
