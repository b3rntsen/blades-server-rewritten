-- The d215 starter pack (owner + HauDrauf approved, 2026-12-15); see
-- server/src/starter_pack.rs.
--
-- starter_pack_accounts is the ledger: one row per account, ever. `existing`
-- rows are written HERE, once, for every account that already has a character
-- (live or parked) when this migration runs — those accounts are never paid,
-- and nothing is backfilled. `granted` rows are written by the server when an
-- account qualifies; the primary key makes that once per account.
--
-- starter_pack_alt_seen records the level each alt had the first time the
-- server saw it, which is how a level-1 or level-48 START is told apart from a
-- retail import arriving at its own level.
--
-- Idempotent: production's migrate one-shot may be re-run.

CREATE TABLE IF NOT EXISTS starter_pack_accounts (
    user_id      UUID PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    status       TEXT NOT NULL CHECK (status IN ('existing', 'granted')),
    path         TEXT,
    character_id UUID,
    alt_uuid     UUID,
    level        INTEGER,
    recorded_at  BIGINT NOT NULL
);

CREATE TABLE IF NOT EXISTS starter_pack_alt_seen (
    user_id       UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    alt_key       UUID NOT NULL,
    first_level   INTEGER NOT NULL,
    first_seen_at BIGINT NOT NULL,
    PRIMARY KEY (user_id, alt_key)
);

INSERT INTO starter_pack_accounts (user_id, status, recorded_at)
SELECT u.id, 'existing', EXTRACT(EPOCH FROM now())::bigint
  FROM users u
 WHERE EXISTS (SELECT 1 FROM characters c WHERE c.user_id = u.id)
    OR EXISTS (SELECT 1 FROM character_versions v WHERE v.user_id = u.id)
ON CONFLICT (user_id) DO NOTHING;
