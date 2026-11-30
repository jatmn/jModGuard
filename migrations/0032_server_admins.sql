-- A grant is renewed with a new identity after revocation. Keep the guild
-- assignments as access fences even after the grant or membership ends.
CREATE TABLE server_admins (
    user_id INTEGER PRIMARY KEY CHECK (user_id > 0),
    grant_id TEXT NOT NULL CHECK (length(grant_id) = 32),
    server_limit INTEGER NOT NULL DEFAULT 1 CHECK (server_limit BETWEEN 0 AND 4294967295)
);

CREATE TABLE server_admin_guilds (
    guild_id INTEGER PRIMARY KEY CHECK (guild_id > 0),
    user_id INTEGER NOT NULL CHECK (user_id > 0),
    grant_id TEXT NOT NULL CHECK (length(grant_id) = 32),
    request_id TEXT NOT NULL CHECK (length(request_id) = 32),
    guild_name TEXT NOT NULL CHECK (length(guild_name) BETWEEN 1 AND 100),
    approved_at_ns INTEGER CHECK (approved_at_ns > 0),
    approved_enrollment_id TEXT CHECK (approved_enrollment_id IS NULL OR approved_at_ns IS NOT NULL),
    enrollment_id TEXT CHECK (enrollment_id IS NULL OR approved_at_ns IS NOT NULL),
    disabled INTEGER NOT NULL DEFAULT 0 CHECK (disabled IN (0, 1))
);
CREATE INDEX server_admin_guilds_grant
    ON server_admin_guilds(user_id, grant_id) WHERE disabled = 0;

-- Existing actions keep their original Discord/membership authorization.
ALTER TABLE bot_actions ADD COLUMN server_admin_request_id TEXT;

-- Preserve only the exact active memberships already known before this
-- migration. An ordinary Discord join never inserts an approval.
CREATE TABLE dashboard_discord_enrollments (
    guild_id INTEGER PRIMARY KEY CHECK (guild_id > 0),
    enrollment_id TEXT NOT NULL
);
INSERT INTO dashboard_discord_enrollments (guild_id, enrollment_id)
SELECT guild_id, id FROM guild_enrollments WHERE active=1;
