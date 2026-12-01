-- A pending application shares its revision with the grant created on approval.
-- Until that approval, no row in server_admins confers enrollment access.
CREATE TABLE server_admin_requests (
    user_id INTEGER PRIMARY KEY CHECK (user_id > 0),
    request_id TEXT NOT NULL CHECK (length(request_id) = 32),
    origin_guild_id INTEGER NOT NULL CHECK (origin_guild_id > 0),
    denied INTEGER NOT NULL DEFAULT 0 CHECK (denied IN (0, 1))
);

-- A refused request remains visible to its requester after another eligible
-- administrator takes the guild's reservation.
CREATE TABLE server_enrollment_denials (
    user_id INTEGER NOT NULL CHECK (user_id > 0),
    guild_id INTEGER NOT NULL CHECK (guild_id > 0),
    request_id TEXT NOT NULL CHECK (length(request_id) = 32),
    PRIMARY KEY (user_id, guild_id)
);

-- Only the five most recent admissions can affect the next decision.
CREATE TABLE server_enrollment_rate_windows (
    user_id INTEGER PRIMARY KEY CHECK (user_id > 0),
    submission_times TEXT NOT NULL
        CHECK (json_type(submission_times)='array'
            AND json_array_length(submission_times) BETWEEN 1 AND 5)
);
