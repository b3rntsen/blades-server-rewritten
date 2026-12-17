-- d224 (owner, 2026-12-16): the starter pack is paid once per CHARACTER — every
-- alt on its own — to every character born on this server (not a retail
-- import, not an AI copy), at any level and whenever it was made. Supersedes
-- d215's once-per-account ledger; see server/src/starter_pack.rs.
--
-- starter_pack_characters is the new ledger: one row per (account, alt key),
-- ever, where the alt key is COALESCE(characters.source_alt_uuid,
-- characters.id). `slot` numbers an account's paid characters 0, 1, 2, ...
-- and picks the pack's arena_fight_gifts milestones (slot s owns
-- -(3s+1)..-(3s+3)), so two alts of one account never collide on the gift
-- table's UNIQUE (user_id, milestone).
--
-- d215's `granted` rows are carried over as slot 0 — the milestones -1..-3
-- their gift rows already use — so a character paid under d215 is never paid
-- again. d215's `existing` rows are NOT carried over: they excluded every
-- account that had a character at deploy, which d224 reverses. Nothing is
-- minted here; each character is paid on its own next /announcements.
--
-- starter_pack_accounts and starter_pack_alt_seen are kept, unread, as d215's
-- record.
--
-- Idempotent: production's migrate one-shot may be re-run.

CREATE TABLE IF NOT EXISTS starter_pack_characters (
    user_id      UUID    NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    alt_key      UUID    NOT NULL,
    slot         INTEGER NOT NULL CHECK (slot >= 0),
    origin       TEXT    NOT NULL,
    character_id UUID    NOT NULL,
    alt_uuid     UUID,
    level        INTEGER NOT NULL,
    recorded_at  BIGINT  NOT NULL,
    PRIMARY KEY (user_id, alt_key),
    UNIQUE (user_id, slot)
);

INSERT INTO starter_pack_characters
    (user_id, alt_key, slot, origin, character_id, alt_uuid, level, recorded_at)
SELECT user_id, COALESCE(alt_uuid, character_id), 0, 'd215_' || COALESCE(path, 'granted'),
       character_id, alt_uuid, COALESCE(level, 0), recorded_at
  FROM starter_pack_accounts
 WHERE status = 'granted' AND character_id IS NOT NULL
ON CONFLICT DO NOTHING;
