DROP TABLE IF EXISTS arena_event_prizes;
DROP TABLE IF EXISTS arena_event_results;
DROP TABLE IF EXISTS arena_event_finals;
ALTER TABLE arena_fight_gifts DROP COLUMN IF EXISTS available_from;
ALTER TABLE arena_event_fights DROP COLUMN IF EXISTS source_alt_uuid;
ALTER TABLE arena_event_fights DROP COLUMN IF EXISTS character_name;
ALTER TABLE arena_event_fights DROP COLUMN IF EXISTS weapon_class;
ALTER TABLE arena_event_fights DROP COLUMN IF EXISTS won;
