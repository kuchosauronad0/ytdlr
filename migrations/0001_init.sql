-- Download jobs: one row per requested media item.
CREATE TABLE IF NOT EXISTS downloads (
    id              TEXT PRIMARY KEY NOT NULL,
    url             TEXT NOT NULL,
    kind            TEXT NOT NULL DEFAULT 'video',   -- 'video' | 'audio'
    status          TEXT NOT NULL DEFAULT 'queued',  -- queued|running|done|error|cancelled
    title           TEXT,
    uploader        TEXT,
    extractor       TEXT,
    thumbnail       TEXT,
    duration        INTEGER,
    filepath        TEXT,
    filesize        INTEGER,
    quality         TEXT,
    audio_format    TEXT,
    progress        REAL NOT NULL DEFAULT 0.0,
    speed           TEXT,
    eta             TEXT,
    error           TEXT,
    subscription_id TEXT REFERENCES subscriptions(id) ON DELETE SET NULL,
    video_id        TEXT,
    created_at      TEXT NOT NULL,
    started_at      TEXT,
    finished_at     TEXT
);

CREATE INDEX IF NOT EXISTS idx_downloads_status  ON downloads(status);
CREATE INDEX IF NOT EXISTS idx_downloads_created ON downloads(created_at DESC);
CREATE INDEX IF NOT EXISTS idx_downloads_sub     ON downloads(subscription_id);

-- Channels / playlists polled on a schedule.
CREATE TABLE IF NOT EXISTS subscriptions (
    id            TEXT PRIMARY KEY NOT NULL,
    url           TEXT NOT NULL UNIQUE,
    name          TEXT NOT NULL,
    kind          TEXT NOT NULL DEFAULT 'video',  -- download videos or audio only
    quality       TEXT,
    audio_format  TEXT,
    enabled       INTEGER NOT NULL DEFAULT 1,
    interval_mins INTEGER NOT NULL DEFAULT 60,
    -- 0 = unlimited; otherwise only grab N most recent items per poll
    fetch_limit   INTEGER NOT NULL DEFAULT 10,
    -- on first poll, skip the back catalogue instead of grabbing everything
    backfill      INTEGER NOT NULL DEFAULT 0,
    folder        TEXT,
    last_polled   TEXT,
    last_error    TEXT,
    created_at    TEXT NOT NULL
);

-- Per-subscription record of items already seen, so re-polls are cheap
-- and a deleted file does not get re-downloaded forever.
CREATE TABLE IF NOT EXISTS seen_items (
    subscription_id TEXT NOT NULL REFERENCES subscriptions(id) ON DELETE CASCADE,
    video_id        TEXT NOT NULL,
    seen_at         TEXT NOT NULL,
    PRIMARY KEY (subscription_id, video_id)
);
