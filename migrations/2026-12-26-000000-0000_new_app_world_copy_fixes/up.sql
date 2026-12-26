-- Two fixes to the new-app world's copy (2026-12-25-000000-0000_new_app_world).
--
-- 1. IDENTITY columns. The mirror was made `INCLUDING IDENTITY`, which gives each
--    `newapp` table its OWN sequence starting at 1. The copy inserts the real ids,
--    so the new world's next insert collided with a copied row (found by the
--    migration's own SQL test, which had never run with a database). The mirror
--    now draws such a column from the real table's sequence, like a serial
--    column's copied default already does. Production has no IDENTITY column
--    today (only serials), so this changes nothing there yet; it keeps a later
--    migration from bringing the bug back.
--
-- 2. The first-sign-in copy skips the hand-made snapshot tables.
--
-- Production's `public` holds ~150 one-off backup tables next to ~70 live ones
-- (`characters_backup_20261115_names`, `character_versions_bk20261116_vyr`,
-- `repair_503_backup`, ...). Many have a `user_id` or `character_id` column, so
-- `newapp_copy_user` copied every snapshot row of the account into the new world:
-- rows no code reads, scanned from tables with no index on those columns, on
-- every first sign-in. The tables are still MIRRORED (an unlisted table stays
-- separated, never shared); only their rows are no longer copied.

-- A snapshot table, by the names production's backups are made with. Matches no
-- live table on production (checked 2026-12-26 against all 221 tables).
CREATE OR REPLACE FUNCTION public.newapp_is_snapshot(t text) RETURNS boolean
LANGUAGE sql IMMUTABLE AS $$
  SELECT t ~ '(backup|_bk[0-9_]|_bk$|_before_[0-9]{8})'
$$;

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
      AND NOT public.newapp_is_snapshot(c.relname)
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
        'INCLUDING INDEXES INCLUDING GENERATED)', t, t);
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
    -- An IDENTITY column draws from the REAL table's sequence, as a serial
    -- column's copied default already does: ids stay unique across both worlds,
    -- so a later account's copied rows can never collide with (and be silently
    -- dropped by ON CONFLICT in favour of) a row the new world made. A table the
    -- old function made with its own identity is converted here.
    FOR col IN
      SELECT a.attname,
             pg_get_serial_sequence(format('public.%I', t), a.attname) AS seq,
             b.attidentity <> '' AS own_identity
      FROM pg_attribute a
      JOIN pg_attribute b
        ON b.attrelid = format('newapp.%I', t)::regclass
       AND b.attname = a.attname AND NOT b.attisdropped
      WHERE a.attrelid = format('public.%I', t)::regclass
        AND a.attnum > 0 AND NOT a.attisdropped AND a.attidentity <> ''
    LOOP
      IF col.own_identity THEN
        EXECUTE format('ALTER TABLE newapp.%I ALTER COLUMN %I DROP IDENTITY', t, col.attname);
      END IF;
      IF col.seq IS NOT NULL THEN
        EXECUTE format('ALTER TABLE newapp.%I ALTER COLUMN %I SET DEFAULT nextval(%L::regclass)',
                       t, col.attname, col.seq);
      END IF;
    END LOOP;
  END LOOP;
  RETURN n;
END
$$;
