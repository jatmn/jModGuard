-- Durable owner-visible audit trail for database backup and restore operations.
-- Never stores archive contents, passwords, credentials, or user/message payloads.
CREATE TABLE backup_audit_log (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    created_at INTEGER NOT NULL,
    actor_user_id INTEGER NOT NULL CHECK (actor_user_id >= 0),
    action TEXT NOT NULL CHECK (action IN (
        'export_created',
        'export_downloaded',
        'restore_previewed',
        'restore_started',
        'restore_succeeded',
        'restore_failed',
        'restore_cancelled'
    )),
    core_schema_version INTEGER,
    guild_schema_versions TEXT,
    archive_checksum TEXT,
    outcome TEXT NOT NULL CHECK (outcome IN ('success', 'failed', 'cancelled')),
    detail TEXT CHECK (detail IS NULL OR length(detail) <= 512)
);

CREATE INDEX idx_backup_audit_log_created ON backup_audit_log(created_at DESC, id DESC);
