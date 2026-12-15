-- Arwald's Saturday Free for All (tracker #731); see
-- server/src/arena/arena_event.rs and server/src/arena/arena_event_prizes.rs.
-- Idempotent, like the other arena migrations.

-- What the leaderboard and the default weapon of choice need per counted fight.
ALTER TABLE arena_event_fights ADD COLUMN IF NOT EXISTS won BOOLEAN;
ALTER TABLE arena_event_fights ADD COLUMN IF NOT EXISTS weapon_class SMALLINT;
ALTER TABLE arena_event_fights ADD COLUMN IF NOT EXISTS character_name TEXT;
ALTER TABLE arena_event_fights ADD COLUMN IF NOT EXISTS source_alt_uuid UUID;

-- A gift is not offered before this second (NULL: at once). The Free for All's
-- gifts wait for the end of the window, and its prize items for their day.
ALTER TABLE arena_fight_gifts ADD COLUMN IF NOT EXISTS available_from BIGINT;

-- One row per finalised event: written once, after the window closed.
CREATE TABLE IF NOT EXISTS arena_event_finals (
    event_id TEXT PRIMARY KEY,
    finalized_at BIGINT NOT NULL,
    -- The tracker ticket the results were posted in (by the web app).
    results_posted_at BIGINT,
    results_report_id BIGINT
);

-- The final leaderboard, in display order.
CREATE TABLE IF NOT EXISTS arena_event_results (
    event_id TEXT NOT NULL,
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    position INT NOT NULL,
    -- Prize place 1-3 (tied players share it), NULL without a prize.
    place SMALLINT,
    name TEXT NOT NULL,
    fights BIGINT NOT NULL,
    wins BIGINT NOT NULL,
    PRIMARY KEY (event_id, user_id)
);

-- The top three's prizes: the Sigils are minted at once; the Hero's items wait
-- for the weapon choice (or its deadline), their day, and the client pack
-- (HAPPY_HOUR_HERO_ITEMS_LIVE). Held here, never dropped.
CREATE TABLE IF NOT EXISTS arena_event_prizes (
    event_id TEXT NOT NULL,
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    place SMALLINT NOT NULL,
    -- Counted fights: the Champion's Breastplate needs 5 (Arwald, #731).
    fights BIGINT NOT NULL DEFAULT 0,
    character_id UUID NOT NULL,
    source_alt_uuid UUID,
    -- 'knife' | 'blade' | 'claymore'
    weapon_choice TEXT,
    chosen_at BIGINT,
    default_weapon TEXT NOT NULL,
    choice_deadline BIGINT NOT NULL,
    sigil_gift_id UUID,
    hero_gift_id UUID,
    hero_minted_at BIGINT,
    PRIMARY KEY (event_id, user_id)
);

CREATE INDEX IF NOT EXISTS arena_event_prizes_unminted
    ON arena_event_prizes (event_id) WHERE hero_gift_id IS NULL;
