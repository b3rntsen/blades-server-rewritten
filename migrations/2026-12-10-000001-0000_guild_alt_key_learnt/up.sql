-- Report #832: "(Deleted character)" in a guild's action log.
--
-- The guild board, the member-id registry and exchange requests know an alt by
-- (account, alt key). For a live row that has never had a label the key is the
-- bare character id (`COALESCE(source_alt_uuid, id)`). When that alt LEAVES the
-- row, `guild::park_alt_seat` re-files everything under its lasting key. But a
-- row can also learn its label while the same alt stays on it (an import or an
-- operator fix that stamps `source_alt_uuid` in place). Nothing re-filed the
-- entries then, so the board looked the old key up, found it was no longer the
-- played alt, and named the alt by a member id no guild lists. The game shows
-- such an id as "(Deleted character)". On production that was every entry
-- Swanne and Sheogorath had written before their rows were labelled (2026-12).
--
-- This trigger does the same re-filing as `park_alt_seat`, at the moment a row
-- goes from no label to a label. If the alt left the row in the same
-- transaction, `park_alt_seat` already moved its entries off the bare id, so
-- nothing is left under it and this does nothing.
--
-- Idempotent: the server also runs this file at startup
-- (guild::ensure_alt_key_learnt_trigger).
CREATE OR REPLACE FUNCTION guild_refile_learnt_alt_key() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
  UPDATE guild_messages SET alt_key = NEW.source_alt_uuid
   WHERE alt_account = NEW.user_id AND alt_key = NEW.id;
  UPDATE guild_messages SET target_alt_key = NEW.source_alt_uuid
   WHERE target_account = NEW.user_id AND target_alt_key = NEW.id;
  UPDATE alt_member_ids SET alt_key = NEW.source_alt_uuid
   WHERE user_id = NEW.user_id AND alt_key = NEW.id
     AND NOT EXISTS (SELECT 1 FROM alt_member_ids o
                      WHERE o.user_id = NEW.user_id AND o.alt_key = NEW.source_alt_uuid);
  UPDATE guild_exchanges SET requester_alt_key = NEW.source_alt_uuid
   WHERE requester_character_id = NEW.id AND requester_alt_key = NEW.id;
  RETURN NULL;
END
$$;

DROP TRIGGER IF EXISTS guild_refile_learnt_alt_key ON characters;
CREATE TRIGGER guild_refile_learnt_alt_key
  AFTER UPDATE OF source_alt_uuid ON characters
  FOR EACH ROW
  WHEN (OLD.source_alt_uuid IS NULL AND NEW.source_alt_uuid IS NOT NULL
        AND NEW.source_alt_uuid <> NEW.id)
  EXECUTE FUNCTION guild_refile_learnt_alt_key();
