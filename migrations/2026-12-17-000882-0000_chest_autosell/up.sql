-- Per-account "Auto-sell gear from chests" (tracker #882, HauDrauf's rule of
-- 2026-12-17). With it on, the weapons, armour, shields and jewellery a chest
-- rolls are credited as their merchant sell price in gold instead of reaching
-- the inventory; everything else in the chest is delivered as usual, and items
-- the player already owns are never touched.
--
-- Its own table, not a column on `arena_account_preferences`: a row there means
-- "has chosen about Guffaw" (#773).
--
-- No row = OFF (chests exactly as before). Only the website writes it, through
-- the token-gated dev route.
CREATE TABLE IF NOT EXISTS chest_autosell (
    user_id    UUID        PRIMARY KEY,
    enabled    BOOLEAN     NOT NULL DEFAULT FALSE,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
