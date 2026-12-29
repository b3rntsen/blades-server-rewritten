-- #949 revert: drop the version this migration added (only if it is still the newest).
DELETE FROM arena_ranking_config
WHERE note = '#949: cups_rule haudrauf_8000 from season 5'
  AND version = (SELECT max(version) FROM arena_ranking_config);
