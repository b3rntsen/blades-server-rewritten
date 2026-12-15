-- Per-account "AI opponent after a short wait" (tracker #783, approved by
-- HauDrauf on #827, 2026-12-11). Dagmar: "I'd rather just fight AI than wait
-- more than a minute." With it on, a player who is not matched with a real
-- player within ~15 seconds gets an AI opponent instead of waiting out the
-- humans-first hold. A human who is searching is still paired first.
--
-- Its own table, not a column on `arena_account_preferences`: a row there means
-- "has chosen about Guffaw" (#773), so writing one for this setting would answer
-- that question for the player.
--
-- No row = OFF (matchmaking exactly as before). Only the website writes it,
-- through the token-gated dev route.
CREATE TABLE IF NOT EXISTS arena_quick_ai_opponent (
    user_id    UUID        PRIMARY KEY,
    enabled    BOOLEAN     NOT NULL DEFAULT FALSE,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
