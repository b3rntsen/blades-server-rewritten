-- Server-wide arena settings an admin flips on the website. One row per key.
--
-- `fairplay` (owner, 2026-12-19): ping fairplay. With it on, a human-vs-human
-- arena match holds the faster player's inputs by the round-trip difference
-- (capped, ARENA_FAIRPLAY_CAP_MS, default 150 ms) so both players get the same
-- reaction time wherever they live. No row = ON. Read once per match when the
-- matchmaker allocates it; a change applies from the next match.
--
-- Only the website writes it, through the token-gated dev route
-- `dev/v1/arena/fairplay`; `updated_by` is the admin's name as the website
-- knows it, for the record.
CREATE TABLE IF NOT EXISTS arena_server_settings (
    key        TEXT        PRIMARY KEY,
    enabled    BOOLEAN     NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_by TEXT
);
