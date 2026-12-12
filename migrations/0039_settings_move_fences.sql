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

-- Resolve whole rows just as GuildSettingsOverride does. A missing row, a
-- duplicate known field or one invalid value makes every field inherited.
CREATE VIEW fenced_inherited_settings AS
WITH fields(path) AS (VALUES ('$.prefix'), ('$.bot_name'), ('$.retention_days')),
scopes(guild_id) AS (
    SELECT guild_id FROM guild_write_fences
    UNION ALL SELECT 0 WHERE EXISTS (SELECT 1 FROM guild_write_fences)
),
raw AS (
    SELECT scopes.guild_id, CASE WHEN s.settings IS NULL THEN '{}'
                                 WHEN json_valid(s.settings) THEN s.settings ELSE 'null' END AS data
    FROM scopes LEFT JOIN guild_settings s USING (guild_id)
),
validated AS (
    SELECT guild_id, CASE WHEN json_type(data)<>'object'
       OR json_type(data, '$.prefix') NOT IN ('text','null')
       OR json_type(data, '$.bot_name') NOT IN ('text','null')
       OR json_type(data, '$.retention_days') NOT IN ('integer','null')
       OR json_extract(data, '$.retention_days') NOT BETWEEN 0 AND 4294967295
       OR EXISTS (SELECT 1 FROM json_each(data)
                  WHERE key IN ('prefix','bot_name','retention_days')
                  GROUP BY key HAVING count(*)>1)
       THEN NULL ELSE data END AS overrides
    FROM raw
)
SELECT path, g.overrides IS NULL AS invalid_global, json_extract(g.overrides, path) AS global_value,
       CASE WHEN path='$.bot_name' THEN ''
            WHEN json_valid(m.value) THEN json_extract(m.value, path) END AS terminal_value
FROM fields JOIN validated g ON g.guild_id=0
LEFT JOIN meta m ON m.key='settings_terminal_defaults'
WHERE EXISTS (
    SELECT 1 FROM validated f
    WHERE f.guild_id<>0 AND json_extract(f.overrides, path) IS NULL
);

-- Check the previous global row even for INSERT OR REPLACE and UPSERT.
CREATE TRIGGER global_settings_fenced_insert BEFORE INSERT ON guild_settings
WHEN NEW.guild_id=0 AND EXISTS (
    SELECT 1 FROM fenced_inherited_settings
    WHERE coalesce(global_value, terminal_value) IS NOT coalesce(json_extract(NEW.settings, path), terminal_value)
)
BEGIN SELECT RAISE(ABORT, 'guild settings write fenced'); END;

CREATE TRIGGER global_settings_fenced_update BEFORE UPDATE ON guild_settings
WHEN (OLD.guild_id=0 OR NEW.guild_id=0) AND EXISTS (
    SELECT 1 FROM fenced_inherited_settings
    WHERE OLD.guild_id<>NEW.guild_id
       OR coalesce(global_value, terminal_value) IS NOT coalesce(json_extract(NEW.settings, path), terminal_value)
)
BEGIN SELECT RAISE(ABORT, 'guild settings write fenced'); END;

CREATE TRIGGER global_settings_fenced_delete BEFORE DELETE ON guild_settings
WHEN OLD.guild_id=0 AND EXISTS (
    SELECT 1 FROM fenced_inherited_settings WHERE coalesce(global_value, terminal_value) IS NOT terminal_value
)
BEGIN SELECT RAISE(ABORT, 'guild settings write fenced'); END;

-- Even an invalid value in a masked field would make Rust ignore the
-- entire new global row. Check the stored candidate with the same decoder.
CREATE TRIGGER global_settings_valid_insert AFTER INSERT ON guild_settings
WHEN NEW.guild_id=0 AND EXISTS (SELECT 1 FROM fenced_inherited_settings WHERE invalid_global)
BEGIN SELECT RAISE(ABORT, 'guild settings write fenced'); END;

CREATE TRIGGER global_settings_valid_update AFTER UPDATE ON guild_settings
WHEN NEW.guild_id=0 AND EXISTS (SELECT 1 FROM fenced_inherited_settings WHERE invalid_global)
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
