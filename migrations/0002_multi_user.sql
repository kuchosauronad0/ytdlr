-- Multi-user support, authenticated against an OIDC provider (Kanidm).
--
-- Rows that predate this migration have user_id NULL, which means "unowned".
-- Unowned items are visible to admins only, so a single-user instance can be
-- upgraded without silently handing its history to the first person to log in.

CREATE TABLE IF NOT EXISTS users (
    id           TEXT PRIMARY KEY NOT NULL,
    -- The OIDC `sub` claim. Stable across username changes in the directory,
    -- so this and not the username is the identity we key on.
    subject      TEXT NOT NULL UNIQUE,
    username     TEXT NOT NULL,
    display_name TEXT,
    email        TEXT,
    -- Mirrors the admin group claim at last login; refreshed on every login
    -- so revoking the group in Kanidm takes effect on next sign-in.
    is_admin     INTEGER NOT NULL DEFAULT 0,
    created_at   TEXT NOT NULL,
    last_login   TEXT
);

CREATE INDEX IF NOT EXISTS idx_users_username ON users(username);

-- Server-side sessions. The cookie carries an opaque id; nothing about the
-- user's identity or privileges travels in the cookie itself.
CREATE TABLE IF NOT EXISTS sessions (
    id         TEXT PRIMARY KEY NOT NULL,
    user_id    TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    user_agent TEXT
);

CREATE INDEX IF NOT EXISTS idx_sessions_user    ON sessions(user_id);
CREATE INDEX IF NOT EXISTS idx_sessions_expires ON sessions(expires_at);

-- Per-user API tokens for scripts. Only the SHA-256 of the token is kept, so
-- a leaked database does not leak usable credentials.
CREATE TABLE IF NOT EXISTS api_tokens (
    id         TEXT PRIMARY KEY NOT NULL,
    user_id    TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name       TEXT NOT NULL,
    token_hash TEXT NOT NULL UNIQUE,
    -- First few characters, shown in the UI so a token can be told apart
    -- from the others without storing anything usable.
    hint       TEXT NOT NULL,
    created_at TEXT NOT NULL,
    last_used  TEXT
);

CREATE INDEX IF NOT EXISTS idx_api_tokens_user ON api_tokens(user_id);
CREATE INDEX IF NOT EXISTS idx_api_tokens_hash ON api_tokens(token_hash);

-- In-flight authorisation codes: the PKCE verifier and nonce have to survive
-- the round trip to the identity provider, and must not live in a cookie.
CREATE TABLE IF NOT EXISTS auth_flows (
    state         TEXT PRIMARY KEY NOT NULL,
    pkce_verifier TEXT NOT NULL,
    nonce         TEXT NOT NULL,
    created_at    TEXT NOT NULL
);

-- SQLite permits ADD COLUMN with a REFERENCES clause as long as the default
-- is NULL, which is exactly the "unowned" state described above.
ALTER TABLE downloads     ADD COLUMN user_id TEXT REFERENCES users(id) ON DELETE SET NULL;
ALTER TABLE subscriptions ADD COLUMN user_id TEXT REFERENCES users(id) ON DELETE SET NULL;

CREATE INDEX IF NOT EXISTS idx_downloads_user     ON downloads(user_id);
-- Deleting a file from the shared tree has to know whether anyone else still
-- references it, so this lookup needs to be cheap.
CREATE INDEX IF NOT EXISTS idx_downloads_filepath ON downloads(filepath);

-- A subscription URL was globally unique when there was one user. Now two
-- people may follow the same channel, so uniqueness becomes per user. SQLite
-- cannot drop a column constraint, so the table has to be rebuilt.
--
-- Dropping it is destructive in a way that is easy to miss: downloads has
-- `subscription_id ... ON DELETE SET NULL` and seen_items has
-- `ON DELETE CASCADE`, and DROP TABLE performs an implicit DELETE FROM that
-- fires both. That would unlink every download from its subscription and wipe
-- the entire seen-list, making every subscription re-download its back
-- catalogue. PRAGMA foreign_keys is a no-op inside the transaction a migration
-- runs in, so it cannot simply be switched off: copy the dependent rows out
-- and put them back afterwards.
CREATE TABLE _mig0002_downloads_subs AS
    SELECT id, subscription_id FROM downloads WHERE subscription_id IS NOT NULL;

CREATE TABLE _mig0002_seen AS
    SELECT subscription_id, video_id, seen_at FROM seen_items;

CREATE TABLE subscriptions_new (
    id            TEXT PRIMARY KEY NOT NULL,
    url           TEXT NOT NULL,
    name          TEXT NOT NULL,
    kind          TEXT NOT NULL DEFAULT 'video',
    quality       TEXT,
    audio_format  TEXT,
    enabled       INTEGER NOT NULL DEFAULT 1,
    interval_mins INTEGER NOT NULL DEFAULT 60,
    fetch_limit   INTEGER NOT NULL DEFAULT 10,
    backfill      INTEGER NOT NULL DEFAULT 0,
    folder        TEXT,
    last_polled   TEXT,
    last_error    TEXT,
    created_at    TEXT NOT NULL,
    user_id       TEXT REFERENCES users(id) ON DELETE SET NULL
);

INSERT INTO subscriptions_new
    (id, url, name, kind, quality, audio_format, enabled, interval_mins,
     fetch_limit, backfill, folder, last_polled, last_error, created_at, user_id)
SELECT id, url, name, kind, quality, audio_format, enabled, interval_mins,
       fetch_limit, backfill, folder, last_polled, last_error, created_at, user_id
FROM subscriptions;

DROP TABLE subscriptions;
ALTER TABLE subscriptions_new RENAME TO subscriptions;

-- Restore what the implicit delete cleared.
UPDATE downloads
   SET subscription_id = (
        SELECT b.subscription_id FROM _mig0002_downloads_subs b WHERE b.id = downloads.id
   )
 WHERE id IN (SELECT id FROM _mig0002_downloads_subs);

INSERT OR IGNORE INTO seen_items (subscription_id, video_id, seen_at)
SELECT subscription_id, video_id, seen_at FROM _mig0002_seen;

DROP TABLE _mig0002_downloads_subs;
DROP TABLE _mig0002_seen;

CREATE UNIQUE INDEX IF NOT EXISTS idx_subscriptions_user_url ON subscriptions(user_id, url);
CREATE INDEX IF NOT EXISTS idx_subscriptions_user ON subscriptions(user_id);
