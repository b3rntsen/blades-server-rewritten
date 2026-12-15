-- Not lossless: an account with requests from two alts keeps the oldest.
DROP INDEX IF EXISTS idx_guild_applications_user_alt;
DELETE FROM guild_applications a USING guild_applications b
 WHERE a.user_id = b.user_id AND (a.creation_time, a.guild_id) > (b.creation_time, b.guild_id);
CREATE UNIQUE INDEX IF NOT EXISTS idx_guild_applications_user ON guild_applications (user_id);
ALTER TABLE guild_applications ADD PRIMARY KEY (guild_id, user_id);
ALTER TABLE guild_applications DROP COLUMN IF EXISTS alt_key;
