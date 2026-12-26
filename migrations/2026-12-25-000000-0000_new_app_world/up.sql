-- The new-app world (owner decision C, 2026-12-25). Inert until arena-server
-- runs with NEW_APP_WORLD=1: nothing below changes a row of the real world.
--
-- A new-app (client6) session plays in schema `newapp`: a table of the same
-- shape for every per-player table in `public`. Its connections run with
-- `search_path = newapp, public`, so the server's unqualified SQL reads and
-- writes the copies; the tables both worlds share (accounts, sessions, the
-- season calendar, admin config — newapp_shared_tables()) exist only in
-- `public` and resolve there. See server/src/realm.rs and docs/new-app-world.md.
--
-- The tables themselves are created by newapp_ensure_schema(), which
-- arena-server calls at startup (as the runtime role, so it owns them) — so a
-- table a later migration adds to `public` is mirrored on the next start
-- instead of falling through to the real one.

CREATE SCHEMA IF NOT EXISTS newapp;
DO $$
BEGIN
  IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'arena_owner') THEN
    ALTER SCHEMA newapp OWNER TO arena_owner;
  END IF;
END
$$;

-- A new-app session is remembered across a restart (server/src/session.rs).
ALTER TABLE sessions ADD COLUMN IF NOT EXISTS realm TEXT;

-- Tables that exist ONCE, for both worlds. Everything else in `public` gets a
-- separate copy: a table nobody listed is separated, never shared, so a new
-- table cannot leak new-app play into the real world by being forgotten here.
CREATE OR REPLACE FUNCTION public.newapp_shared_tables() RETURNS text[]
LANGUAGE sql IMMUTABLE AS $$
  SELECT ARRAY[
    -- accounts and sign-in: the same login reaches both worlds
    'users', 'sessions', 'device_bindings', 'device_binding_moves', 'arena_credentials',
    -- migration ledgers
    'schema_migrations', '__diesel_schema_migrations',
    -- the server's own configuration and calendar, set by the owner/admins
    'arena_seasons', 'arena_ranking_config', 'arena_server_settings',
    'authored_announcements', 'gift_overrides', 'community_events', 'free_for_all_runs',
    -- the AI opponent roster (copies of real characters; never written by a fight)
    'arena_ai_mimics', 'arena_ai_mimic_control', 'arena_ai_copy_users',
    -- operator test-character registry
    'test_characters', 'test_character_audit'
  ]::text[]
$$;

-- Mirror every non-shared `public` table into `newapp`; add columns a later
-- migration gave the `public` table. Returns how many tables it created.
-- Idempotent; safe on every start.
CREATE OR REPLACE FUNCTION public.newapp_ensure_schema() RETURNS integer
LANGUAGE plpgsql AS $$
DECLARE
  t   text;
  col record;
  n   integer := 0;
BEGIN
  CREATE SCHEMA IF NOT EXISTS newapp;
  CREATE TABLE IF NOT EXISTS newapp.world_copies (
    user_id       UUID PRIMARY KEY,
    copied_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    rows_copied   BIGINT NOT NULL DEFAULT 0
  );
  FOR t IN
    SELECT c.relname FROM pg_class c JOIN pg_namespace ns ON ns.oid = c.relnamespace
    WHERE ns.nspname = 'public' AND c.relkind IN ('r', 'p')
      AND c.relname <> ALL (public.newapp_shared_tables())
    ORDER BY c.relname
  LOOP
    IF to_regclass(format('newapp.%I', t)) IS NULL THEN
      -- LIKE copies columns, defaults, NOT NULL, CHECKs and indexes (so a
      -- unique name stays unique inside the new world). Foreign keys and
      -- triggers are not copied: the new world is a test copy.
      EXECUTE format(
        'CREATE TABLE newapp.%I (LIKE public.%I INCLUDING DEFAULTS INCLUDING CONSTRAINTS '
        'INCLUDING INDEXES INCLUDING GENERATED INCLUDING IDENTITY)', t, t);
      n := n + 1;
    ELSE
      FOR col IN
        SELECT a.attname, format_type(a.atttypid, a.atttypmod) AS typ,
               pg_get_expr(d.adbin, d.adrelid) AS def
        FROM pg_attribute a
        LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
        WHERE a.attrelid = format('public.%I', t)::regclass
          AND a.attnum > 0 AND NOT a.attisdropped
          AND NOT EXISTS (
            SELECT 1 FROM pg_attribute b
            WHERE b.attrelid = format('newapp.%I', t)::regclass
              AND b.attname = a.attname AND NOT b.attisdropped)
        ORDER BY a.attnum
      LOOP
        EXECUTE format('ALTER TABLE newapp.%I ADD COLUMN %I %s', t, col.attname, col.typ)
             || COALESCE(' DEFAULT ' || col.def, '');
      END LOOP;
    END IF;
  END LOOP;
  RETURN n;
END
$$;

-- Copy one account's real data into the new world: the first new-app sign-in
-- (server/src/realm.rs ensure_world). Every new-world table that has a
-- `user_id` column gets the account's rows; one with a `character_id` column
-- gets its characters' rows; `characters` itself by owner. Guild tables are
-- NOT copied (a guild belongs to all its members; the copy starts guildless).
-- Returns true when it copied, false when this account was already copied.
CREATE OR REPLACE FUNCTION public.newapp_copy_user(uid uuid) RETURNS boolean
LANGUAGE plpgsql AS $$
DECLARE
  t      text;
  cols   text;
  filter text;
  n      bigint;
  total  bigint := 0;
BEGIN
  PERFORM pg_advisory_xact_lock(hashtext('newapp_copy_user'), hashtext(uid::text));
  IF EXISTS (SELECT 1 FROM newapp.world_copies WHERE user_id = uid) THEN
    RETURN false;
  END IF;
  FOR t IN
    SELECT c.relname FROM pg_class c JOIN pg_namespace ns ON ns.oid = c.relnamespace
    WHERE ns.nspname = 'newapp' AND c.relkind IN ('r', 'p')
      AND c.relname <> 'world_copies'
      AND c.relname NOT LIKE 'guild%'
      AND to_regclass(format('public.%I', c.relname)) IS NOT NULL
    ORDER BY c.relname
  LOOP
    SELECT string_agg(quote_ident(a.attname), ', ' ORDER BY a.attnum) INTO cols
    FROM pg_attribute a
    WHERE a.attrelid = format('newapp.%I', t)::regclass
      AND a.attnum > 0 AND NOT a.attisdropped AND a.attgenerated = ''
      AND EXISTS (
        SELECT 1 FROM pg_attribute b
        WHERE b.attrelid = format('public.%I', t)::regclass
          AND b.attname = a.attname AND NOT b.attisdropped);
    IF t = 'characters' THEN
      filter := 'user_id = $1';
    ELSIF EXISTS (SELECT 1 FROM pg_attribute a
                  WHERE a.attrelid = format('public.%I', t)::regclass
                    AND a.attname = 'user_id' AND NOT a.attisdropped) THEN
      filter := 'user_id = $1';
    ELSIF EXISTS (SELECT 1 FROM pg_attribute a
                  WHERE a.attrelid = format('public.%I', t)::regclass
                    AND a.attname = 'character_id' AND NOT a.attisdropped) THEN
      filter := 'character_id IN (SELECT id FROM public.characters WHERE user_id = $1)';
    ELSE
      CONTINUE;
    END IF;
    EXECUTE format(
      'INSERT INTO newapp.%I (%s) OVERRIDING SYSTEM VALUE SELECT %s FROM public.%I WHERE %s '
      'ON CONFLICT DO NOTHING', t, cols, cols, t, filter)
      USING uid;
    GET DIAGNOSTICS n = ROW_COUNT;
    total := total + n;
  END LOOP;
  INSERT INTO newapp.world_copies (user_id, rows_copied) VALUES (uid, total);
  RETURN true;
END
$$;

-- Empty the new world: every row of every `newapp` table, the copy ledger
-- included, so the next new-app sign-in copies afresh. Touches no `public`
-- table. Run by scripts/newapp-wipe.sh; restart arena-server afterwards (it
-- caches which accounts it has copied). Returns the number of tables emptied.
CREATE OR REPLACE FUNCTION public.newapp_wipe() RETURNS integer
LANGUAGE plpgsql AS $$
DECLARE
  t text;
  n integer := 0;
BEGIN
  FOR t IN
    SELECT c.relname FROM pg_class c JOIN pg_namespace ns ON ns.oid = c.relnamespace
    WHERE ns.nspname = 'newapp' AND c.relkind IN ('r', 'p')
    ORDER BY c.relname
  LOOP
    EXECUTE format('TRUNCATE TABLE newapp.%I', t);
    n := n + 1;
  END LOOP;
  RETURN n;
END
$$;
