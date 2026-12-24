-- Player reports: retail's ReportCharacterBehaviorRequest,
-- `POST /users/{userId}/characters/{characterId}/report`, which client6 sends
-- from guild chat (parity map row S7). The path names the REPORTED player (the
-- message's author); the reporter is the session's user. Rows are only stored
-- here for a human to read; nothing is sent anywhere.
--
-- reporter_character_id is the reporter's character in the reported guild
-- (guild_members), NULL when it cannot be told: the request carries no
-- reporter character. message_text is the guild message as stored when the
-- report arrived, NULL when the message is unknown or not a text message.
CREATE TABLE IF NOT EXISTS character_reports (
    id                      BIGSERIAL   PRIMARY KEY,
    reporter_user_id        UUID        NOT NULL,
    reporter_character_id   UUID,
    reported_user_id        UUID        NOT NULL,
    reported_character_id   UUID        NOT NULL,
    report_type             TEXT        NOT NULL,
    guild_id                TEXT,
    message_id              TEXT,
    comment                 TEXT,
    message_text            TEXT,
    created_at              TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- The per-reporter rate limit counts the last hour of one reporter's rows.
CREATE INDEX IF NOT EXISTS character_reports_reporter_created
    ON character_reports (reporter_user_id, created_at);
