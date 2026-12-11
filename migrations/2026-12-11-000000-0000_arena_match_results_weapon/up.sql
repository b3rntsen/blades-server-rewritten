-- #660 (HauDrauf rule, tracker #828): the every-25th-fight weapon gift draws its
-- type from the weapon CLASS (Light / Versatile / Heavy) the account fought with
-- most. Each fight now records the weapon template its side fought with.
--
-- NULL = recorded before this column, or the side had no resolved weapon (a bot,
-- the starter loadout). Such rows count for no class.
ALTER TABLE arena_match_results ADD COLUMN IF NOT EXISTS weapon_template_id UUID;
