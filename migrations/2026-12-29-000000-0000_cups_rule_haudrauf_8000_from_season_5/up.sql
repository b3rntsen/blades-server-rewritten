-- #949: HauDrauf's "8000 boundary" points rule (`haudrauf_8000`) from arena
-- season 5 (2027-01) on. Season 4 keeps `haudrauf_2500_v2`, so nothing already
-- played changes; the match path resolves the rule for the ACTIVE season
-- (ranking::load_for_match), so it takes effect when season 5 is started.
--
-- A new config VERSION, copied from the newest one, with the season-5 entry
-- appended to the schedule and the rule's table written out (the code's defaults,
-- so it is visible and tunable on the admin page). A revert is one more version
-- (or this migration's down). A database with no config row (fresh/dev) gets
-- nothing and keeps the defaults. Idempotent: skipped when the schedule already
-- has an entry for season 5 or later (appending would break its order).
INSERT INTO arena_ranking_config (id, version, config, updated_by, note)
SELECT gen_random_uuid(),
       c.version + 1,
       c.config
         || jsonb_build_object(
              'cups_rule_from_season',
              COALESCE(c.config -> 'cups_rule_from_season', '[]'::jsonb)
                || '[{"from_season": 5, "rule": "haudrauf_8000"}]'::jsonb)
         || jsonb_build_object(
              'boundary_rule',
              '{"boundary": 8000, "below_ai": {"win_2_0": 24, "win_2_1": 16, "loss_1_2": 10, "loss_0_2": 6}, "below_human": {"win_2_0": 32, "win_2_1": 26, "loss_1_2": 12, "loss_0_2": 8}, "daily_bonus": 15, "daily_bonus_fights": 3, "above_ai": {"win_2_0": 1, "win_2_1": 1, "loss_1_2": 0, "loss_0_2": 0}, "above_human": {"win_2_0": 20, "win_2_1": 15, "loss_1_2": -8, "loss_0_2": -12}}'::jsonb),
       'migration',
       '#949: cups_rule haudrauf_8000 from season 5'
FROM (SELECT version, config FROM arena_ranking_config ORDER BY version DESC LIMIT 1) c
WHERE NOT EXISTS (
    SELECT 1
    FROM jsonb_array_elements(COALESCE(c.config -> 'cups_rule_from_season', '[]'::jsonb)) e
    WHERE (e ->> 'from_season')::int >= 5
);
