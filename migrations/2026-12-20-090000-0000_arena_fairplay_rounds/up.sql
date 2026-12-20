-- Ping fairplay telemetry (owner, 2026-12-20): one row per decided arena round,
-- written by the arena after the round ends (async; a failed write only logs).
-- EVERY round is recorded — fairplay on or off, human-vs-human or vs AI — so the
-- admin page (/admin/arena-fairplay) can compare on against off.
--
-- Slots are `a` (0) and `b` (1). `rtt_*_ms` is the smoothed RTT at round start,
-- NULL for a bot slot or while unknown. `delay_ms`: in `h2h` the hold on
-- `delayed_slot` (the faster human); in `ai` the AI's perception lag under
-- AI-follows-fairplay (`delayed_slot` = the bot). 0 = nothing held. `capped`:
-- the RTT gap (h2h) or the human's RTT (ai) exceeded `cap_ms` — recorded whether
-- or not fairplay was on. `hits_*`: direct hits (swing, spell, maneuver) the slot
-- landed unblocked; `blocks_*`: incoming direct hits the slot blocked.
-- `conceded`: the round was awarded by a concession/departure, not fought out.
--
-- Retention: no pruning yet (~a few hundred bytes a round).
CREATE TABLE IF NOT EXISTS arena_fairplay_rounds (
    id              BIGSERIAL   PRIMARY KEY,
    game_session_id TEXT        NOT NULL,
    round           SMALLINT    NOT NULL,
    ended_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    kind            TEXT        NOT NULL CHECK (kind IN ('h2h', 'ai')),
    fairplay_on     BOOLEAN     NOT NULL,
    ai_fairplay_on  BOOLEAN     NOT NULL,
    cap_ms          INTEGER     NOT NULL,
    rtt_a_ms        INTEGER,
    rtt_b_ms        INTEGER,
    human_a         BOOLEAN     NOT NULL,
    human_b         BOOLEAN     NOT NULL,
    delayed_slot    SMALLINT,
    delay_ms        INTEGER     NOT NULL DEFAULT 0,
    capped          BOOLEAN     NOT NULL DEFAULT false,
    winner_slot     SMALLINT,
    conceded        BOOLEAN     NOT NULL DEFAULT false,
    hits_a          INTEGER     NOT NULL DEFAULT 0,
    hits_b          INTEGER     NOT NULL DEFAULT 0,
    blocks_a        INTEGER     NOT NULL DEFAULT 0,
    blocks_b        INTEGER     NOT NULL DEFAULT 0,
    UNIQUE (game_session_id, round)
);

CREATE INDEX IF NOT EXISTS arena_fairplay_rounds_ended_at
    ON arena_fairplay_rounds (ended_at);
