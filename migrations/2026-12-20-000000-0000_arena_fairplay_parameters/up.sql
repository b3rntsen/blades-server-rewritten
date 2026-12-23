-- Ping fairplay parameters (owner, 2026-12-20), adjustable by supporters on the
-- website. Stored as more rows of `arena_server_settings`, with the number in
-- the new `value` column (`enabled` is unused for them and kept true):
--   fairplay_cap_ms        the most one player's inputs are held (0-400)
--   fairplay_strength_pct  share of the RTT gap equalised (0-100)
--   fairplay_min_gap_ms    gaps below this hold nothing (0-200)
-- No row = the default (cap from ARENA_FAIRPLAY_CAP_MS or 150, 100 %, 0 ms).
ALTER TABLE arena_server_settings ADD COLUMN IF NOT EXISTS value INTEGER;
