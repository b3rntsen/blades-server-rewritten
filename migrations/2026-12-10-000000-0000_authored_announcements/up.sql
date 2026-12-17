-- Announcements authored on the website (/admin/announcements).
--
-- Only the SCHEDULE lives here: which ids the feed lists, and when. The copy,
-- the artwork and the live text are served by the website itself under the
-- edge's `news/` namespace, so changing a title never needs this table.
--
-- The website replaces the whole set on every save (token-gated dev route), so
-- a row here is exactly an enabled announcement there. Times are BIGINT unix
-- seconds, this schema's convention.
CREATE TABLE IF NOT EXISTS authored_announcements (
    id           UUID    PRIMARY KEY,
    start_time   BIGINT  NOT NULL,
    end_time     BIGINT  NOT NULL,
    priority     INTEGER NOT NULL DEFAULT 0,
    published_at BIGINT  NOT NULL
);
