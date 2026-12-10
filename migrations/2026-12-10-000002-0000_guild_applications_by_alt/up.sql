-- Report #832: a join request belongs to the ALT that sent it.
--
-- Owner decisions 2026-10-10 / 2026-11-23 / d125: alts are entirely separate
-- characters, and an alt that is not being played keeps its guild life (its
-- seat, its donation requests). Join requests were the exception: keyed by the
-- account alone, they were parked inside the version's `server_state` on every
-- switch and deleted from `guild_applications`. A request sent by an alt was
-- therefore visible to the guild's leaders only while that alt was being
-- played, and pressing Join again failed with "already applied". Wuuthrad's
-- alt Anevar applied to SØVNGÅRD on 2026-12-04 and the request has sat in a
-- version ever since.
--
-- Now a request stays in `guild_applications`, keyed by (account, alt), like a
-- guild seat. NULL alt_key = written before this change, read as the alt being
-- played (the backfill below labels every row whose account still exists).
--
-- Idempotent: the server also runs this file at startup
-- (guild::ensure_applications_by_alt), so a binary that lands first never
-- reads a missing column.
ALTER TABLE guild_applications ADD COLUMN IF NOT EXISTS alt_key UUID;

UPDATE guild_applications a
   SET alt_key = COALESCE(c.source_alt_uuid, c.id)
  FROM characters c
 WHERE c.user_id = a.user_id AND a.alt_key IS NULL;

-- One request per alt, and two alts of one account may each ask the same guild.
ALTER TABLE guild_applications DROP CONSTRAINT IF EXISTS guild_applications_pkey;
DROP INDEX IF EXISTS idx_guild_applications_user;
CREATE UNIQUE INDEX IF NOT EXISTS idx_guild_applications_user_alt
    ON guild_applications (user_id, alt_key);
