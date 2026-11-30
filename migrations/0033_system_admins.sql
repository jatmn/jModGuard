CREATE TABLE system_admins (
    user_id INTEGER PRIMARY KEY CHECK (user_id > 0),
    grant_id TEXT NOT NULL CHECK (length(grant_id) = 32)
);
