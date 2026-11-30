-- Per-account "hide Guffaw" preference (HauDrauf, tracker #678, 2026-11-30):
-- "if I don't want to see it, it doesn't reach me." With it on, the arena does
-- not relay another player's Guffaw emote to this account's client; everyone
-- else still sees it, and the emoter always sees their own.
--
-- Per ACCOUNT (all alts), unlike `arena_alt_preferences`: what a player is
-- willing to watch does not change with the alt they are playing.
--
-- No row = FALSE (Guffaw shown). Only the website writes it, through the
-- token-gated dev route.
CREATE TABLE IF NOT EXISTS arena_account_preferences (
    user_id     UUID        PRIMARY KEY,
    hide_guffaw BOOLEAN     NOT NULL DEFAULT FALSE,
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);
