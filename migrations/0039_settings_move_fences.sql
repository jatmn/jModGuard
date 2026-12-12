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

-- Explicit nickname retries enqueue a new job even without a settings change.
-- Allow a worker to settle an already dispatched job without replacing it.
CREATE TRIGGER nickname_enqueue_fenced BEFORE INSERT ON nickname_reconcile
WHEN EXISTS (SELECT 1 FROM guild_write_fences WHERE guild_id=NEW.guild_id)
BEGIN SELECT RAISE(ABORT, 'guild settings write fenced'); END;

CREATE TRIGGER nickname_replacement_fenced
BEFORE UPDATE OF guild_id, generation, job_id, enrollment_id, nickname ON nickname_reconcile
WHEN EXISTS (SELECT 1 FROM guild_write_fences WHERE guild_id IN (OLD.guild_id, NEW.guild_id))
BEGIN SELECT RAISE(ABORT, 'guild settings write fenced'); END;
