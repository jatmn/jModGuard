-- Main builds on schema 34 already have the enrollment tables and may
-- contain requests, denials, and rate windows that must be preserved.
-- A pending application shares its revision with the grant created on approval.
-- Until that approval, no row in server_admins confers enrollment access.
CREATE TABLE IF NOT EXISTS server_admin_requests (
    user_id INTEGER PRIMARY KEY CHECK (user_id > 0),
    request_id TEXT NOT NULL CHECK (length(request_id) = 32),
    origin_guild_id INTEGER NOT NULL CHECK (origin_guild_id > 0),
    denied INTEGER NOT NULL DEFAULT 0 CHECK (denied IN (0, 1))
);

-- A refused request remains visible to its requester after another eligible
-- administrator takes the guild's reservation.
CREATE TABLE IF NOT EXISTS server_enrollment_denials (
    user_id INTEGER NOT NULL CHECK (user_id > 0),
    guild_id INTEGER NOT NULL CHECK (guild_id > 0),
    request_id TEXT NOT NULL CHECK (length(request_id) = 32),
    PRIMARY KEY (user_id, guild_id)
);

-- Only the five most recent admissions can affect the next decision.
CREATE TABLE IF NOT EXISTS server_enrollment_rate_windows (
    user_id INTEGER PRIMARY KEY CHECK (user_id > 0),
    submission_times TEXT NOT NULL
        CHECK (json_type(submission_times)='array'
            AND json_array_length(submission_times) BETWEEN 1 AND 5)
);

CREATE TABLE system_log_destinations (
    guild_id INTEGER PRIMARY KEY CHECK (guild_id > 0),
    channel_id INTEGER NOT NULL CHECK (channel_id > 0),
    enrollment_id TEXT
);

-- Existing per-guild destinations are suggestions only. An explicit approval
-- from the system console is required to attach an active enrollment.
INSERT INTO system_log_destinations (guild_id, channel_id)
SELECT guild_id, channel_id FROM log_channels
WHERE event_type = 'system' AND guild_id > 0 AND channel_id > 0;

DELETE FROM log_channels WHERE event_type = 'system';

-- Legacy requests cannot apply to the platform setting. Close all active
-- receipts, including uncertain ones that otherwise occupy a guild queue slot.
UPDATE bot_actions
SET state = 'failed', outcome = 'system_log_requires_approval', finished_at = unixepoch()
WHERE resource = 'log:system' AND state IN ('pending','claimed','running','uncertain');
