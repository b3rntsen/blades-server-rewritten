-- December 2026 gift calendar (tracker #499): make-up doors.
--
-- WHY: the owner, 2026-12-26: "we should be generous — if people were in the
-- game on a day and did not trigger the gift, make sure they get it
-- retrospectively, on next check-in." Day 24 showed two ways to miss a door:
-- the holder was offered it and the client never claimed it (its own backpack
-- check refusing 12 armour pieces), or the player was in the game all day but
-- made no `/announcements` request that day, so no holder was ever bound.
--
-- One row per owed (account, day). `account_id` is the same account as
-- `december_2026_door_holders.account_id` (server/src/december.rs ACCOUNT_SQL).
-- Rows are written by `scripts/december_door_makeups.py --apply` after review,
-- never by the server; the server offers the oldest unpaid row of the account
-- to whichever character is live at its next check-in (one at a time) and its
-- claim sets `paid_at` (with the row locked, so two phones cannot both take
-- it). `reason`: 'unclaimed' (holder bound, door never claimed) or 'unbound'
-- (in the game that day, no holder row).
--
-- Not in `newapp_shared_tables()`: the new-app world gets its own (empty)
-- copy, so a new-app character never takes a real-world make-up.
--
-- Idempotent.
CREATE TABLE IF NOT EXISTS december_2026_door_makeups (
    account_id        UUID     NOT NULL,
    day               SMALLINT NOT NULL,
    reason            TEXT     NOT NULL,
    note              TEXT,
    owed_at           BIGINT   NOT NULL DEFAULT EXTRACT(EPOCH FROM now())::bigint,
    paid_at           BIGINT,
    paid_user_id      UUID,
    paid_alt_uuid     UUID,
    paid_character_id UUID,
    PRIMARY KEY (account_id, day)
);
