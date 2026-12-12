-- Writers already connected during the upgrade can outlive a lease handoff.
-- Enforce the move fence even for settings statements from those connections.
CREATE TRIGGER guild_settings_fenced_insert BEFORE INSERT ON guild_settings
WHEN EXISTS (SELECT 1 FROM guild_write_fences WHERE guild_id=NEW.guild_id)
BEGIN SELECT RAISE(ABORT, 'guild settings write fenced'); END;

CREATE TRIGGER guild_settings_fenced_update BEFORE UPDATE ON guild_settings
WHEN EXISTS (SELECT 1 FROM guild_write_fences WHERE guild_id IN (OLD.guild_id, NEW.guild_id))
BEGIN SELECT RAISE(ABORT, 'guild settings write fenced'); END;

CREATE TRIGGER guild_settings_fenced_delete BEFORE DELETE ON guild_settings
WHEN EXISTS (SELECT 1 FROM guild_write_fences WHERE guild_id=OLD.guild_id)
BEGIN SELECT RAISE(ABORT, 'guild settings write fenced'); END;

-- A global field is protected if at least one frozen guild inherits it.
-- Start from the fences: a guild with no settings row inherits every field.
CREATE VIEW fenced_inherited_settings AS
WITH fields(path) AS (VALUES ('$.prefix'), ('$.bot_name'), ('$.retention_days')),
frozen AS (
    SELECT CASE WHEN json_valid(s.settings) THEN s.settings ELSE '{}' END AS overrides
    FROM guild_write_fences f LEFT JOIN guild_settings s ON s.guild_id=f.guild_id
)
SELECT path, CASE WHEN json_valid(g.settings) THEN json_extract(g.settings, path) END AS global_value
FROM fields LEFT JOIN guild_settings g ON g.guild_id=0
WHERE EXISTS (
    SELECT 1 FROM frozen
    WHERE json_extract(overrides, path) IS NULL
       -- Invalid rows fall back to inheritance as a whole in Rust.
       OR json_type(overrides, '$.prefix') NOT IN ('text','null')
       OR json_type(overrides, '$.bot_name') NOT IN ('text','null')
       OR json_type(overrides, '$.retention_days') NOT IN ('integer','null')
       OR json_extract(overrides, '$.retention_days') NOT BETWEEN 0 AND 4294967295
);

-- Check the previous global row even for INSERT OR REPLACE and UPSERT.
CREATE TRIGGER global_settings_fenced_insert BEFORE INSERT ON guild_settings
WHEN NEW.guild_id=0 AND EXISTS (
    SELECT 1 FROM fenced_inherited_settings
    WHERE global_value IS NOT json_extract(NEW.settings, path)
)
BEGIN SELECT RAISE(ABORT, 'guild settings write fenced'); END;

CREATE TRIGGER global_settings_fenced_update BEFORE UPDATE ON guild_settings
WHEN (OLD.guild_id=0 OR NEW.guild_id=0) AND EXISTS (
    SELECT 1 FROM fenced_inherited_settings
    WHERE OLD.guild_id<>NEW.guild_id OR global_value IS NOT json_extract(NEW.settings, path)
)
BEGIN SELECT RAISE(ABORT, 'guild settings write fenced'); END;

CREATE TRIGGER global_settings_fenced_delete BEFORE DELETE ON guild_settings
WHEN OLD.guild_id=0 AND EXISTS (
    SELECT 1 FROM fenced_inherited_settings WHERE global_value IS NOT NULL
)
BEGIN SELECT RAISE(ABORT, 'guild settings write fenced'); END;

-- Explicit nickname retries enqueue a new job even without a settings change.
-- Allow a worker to settle an already dispatched job without replacing it.
CREATE TRIGGER nickname_enqueue_fenced BEFORE INSERT ON nickname_reconcile
WHEN EXISTS (SELECT 1 FROM guild_write_fences WHERE guild_id=NEW.guild_id)
BEGIN SELECT RAISE(ABORT, 'guild settings write fenced'); END;

CREATE TRIGGER nickname_replacement_fenced
BEFORE UPDATE OF guild_id, generation, job_id, enrollment_id, nickname ON nickname_reconcile
WHEN EXISTS (SELECT 1 FROM guild_write_fences WHERE guild_id IN (OLD.guild_id, NEW.guild_id))
BEGIN SELECT RAISE(ABORT, 'guild settings write fenced'); END;
