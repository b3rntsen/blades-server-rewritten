-- Per-account weapon classes for the every-25th-fight arena weapon gift
-- (HauDrauf rule #660, tracker #828, 2026-12-11): "Wir brauchen die Auswahl auf
-- der Website, 3 Haken, die einzeln abgewählt werden können. Es muss möglich
-- sein, alle drei oder nur zwei zu wählen. Nicht jeder spielt nur mit einer
-- Klasse." Changed the same day: "bitte so ändern, dass auch nur ein Haken
-- anbleiben kann."
--
-- The gift's weapon type is drawn uniformly from the month's weapons of the
-- ticked classes (the game's Light / Versatile / Heavy). At least one stays
-- ticked; the CHECK refuses none.
--
-- Its own table, not a column on `arena_account_preferences`: a row there means
-- "has chosen about Guffaw" (#773), so writing one for this setting would answer
-- that question for the player.
--
-- No row = all three (the gift as before). Only the website writes it, through
-- the token-gated dev route.
CREATE TABLE IF NOT EXISTS arena_weapon_gift_classes (
    user_id    UUID        PRIMARY KEY,
    light      BOOLEAN     NOT NULL DEFAULT TRUE,
    versatile  BOOLEAN     NOT NULL DEFAULT TRUE,
    heavy      BOOLEAN     NOT NULL DEFAULT TRUE,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT arena_weapon_gift_classes_at_least_one
        CHECK (light::int + versatile::int + heavy::int >= 1)
);
