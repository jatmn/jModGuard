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
