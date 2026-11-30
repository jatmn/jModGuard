-- Guild schema 25. Per-user deletion requests for one membership, and the
-- transaction-scoped grants that let an erasure redact one person's data from
-- otherwise immutable case records.

CREATE TABLE guild_deletion_requests (
    guild_id INTEGER NOT NULL CHECK(guild_id > 0),
    enrollment_id TEXT NOT NULL
        CHECK(length(CAST(enrollment_id AS BLOB)) = 32 AND enrollment_id NOT GLOB '*[^0-9a-f]*'),
    request_id TEXT NOT NULL
        CHECK(length(CAST(request_id AS BLOB)) = 32 AND request_id NOT GLOB '*[^0-9a-f]*'),
    origin TEXT NOT NULL CHECK(origin IN ('guild', 'operator')),
    state TEXT NOT NULL CHECK(state IN ('verifying', 'verified', 'queued', 'attention', 'complete')),
    subject_id INTEGER CHECK(subject_id IS NULL OR (typeof(subject_id) = 'integer' AND subject_id > 0)),
    created_by INTEGER NOT NULL CHECK(created_by > 0),
    created_at_ms INTEGER NOT NULL CHECK(created_at_ms > 0),
    verified_by INTEGER CHECK(verified_by IS NULL OR verified_by > 0),
    verified_at_ms INTEGER,
    verification TEXT CHECK(verification IS NULL OR verification IN
        ('discord_dm', 'server_message', 'signed_in_ticket', 'other_channel')),
    confirmed_by INTEGER CHECK(confirmed_by IS NULL OR confirmed_by > 0),
    confirmed_at_ms INTEGER,
    attempts INTEGER NOT NULL DEFAULT 0 CHECK(attempts >= 0),
    attention TEXT CHECK(attention IS NULL OR length(CAST(attention AS BLOB)) <= 64),
    result TEXT NOT NULL DEFAULT '{}'
        CHECK(json_valid(result) AND length(CAST(result AS BLOB)) <= 4096),
    updated_at_ms INTEGER NOT NULL CHECK(updated_at_ms > 0),
    completed_at_ms INTEGER,
    expires_at_ms INTEGER,
    PRIMARY KEY(guild_id, enrollment_id, request_id),
    CHECK((state = 'complete') = (subject_id IS NULL)),
    CHECK((state = 'verifying') = (verified_by IS NULL)),
    CHECK(state NOT IN ('queued', 'attention', 'complete') OR confirmed_by IS NOT NULL),
    CHECK((state IN ('verifying', 'verified', 'complete')) = (expires_at_ms IS NOT NULL))
);

CREATE INDEX guild_deletion_requests_state
    ON guild_deletion_requests(guild_id, enrollment_id, state, request_id);

CREATE INDEX guild_deletion_requests_expiry
    ON guild_deletion_requests(expires_at_ms) WHERE expires_at_ms IS NOT NULL;

CREATE TRIGGER guild_deletion_request_insert BEFORE INSERT ON guild_deletion_requests
WHEN NEW.state != 'verifying' OR NOT EXISTS (
    SELECT 1 FROM guild_memberships
    WHERE guild_id = NEW.guild_id AND enrollment_id = NEW.enrollment_id AND active = 1
)
BEGIN SELECT RAISE(ABORT, 'deletion request scope is not active'); END;

CREATE TRIGGER guild_deletion_request_update BEFORE UPDATE ON guild_deletion_requests
WHEN NEW.guild_id != OLD.guild_id OR NEW.enrollment_id != OLD.enrollment_id
    OR NEW.request_id != OLD.request_id OR NEW.origin != OLD.origin
    OR NEW.created_by != OLD.created_by OR NEW.created_at_ms != OLD.created_at_ms
    OR OLD.state = 'complete'
    OR (NEW.subject_id IS NOT NULL AND NEW.subject_id IS NOT OLD.subject_id)
BEGIN SELECT RAISE(ABORT, 'deletion request identity is immutable'); END;

CREATE TABLE guild_erasure_grants (
    guild_id INTEGER NOT NULL,
    enrollment_id TEXT NOT NULL,
    grant_key TEXT NOT NULL CHECK(length(CAST(grant_key AS BLOB)) BETWEEN 1 AND 40),
    PRIMARY KEY(guild_id, enrollment_id, grant_key)
);

CREATE TRIGGER guild_erasure_grant_insert BEFORE INSERT ON guild_erasure_grants
WHEN NOT EXISTS (
    SELECT 1 FROM guild_memberships
    WHERE guild_id = NEW.guild_id AND enrollment_id = NEW.enrollment_id AND active = 1
)
BEGIN SELECT RAISE(ABORT, 'erasure grant scope is not active'); END;

-- A granted redaction keeps the case identity and its action, outcome, time
-- and source, and marks what it removed.
DROP TRIGGER guild_case_update;
CREATE TRIGGER guild_case_update BEFORE UPDATE ON guild_cases
WHEN NEW.guild_id!=OLD.guild_id OR NEW.enrollment_id!=OLD.enrollment_id OR NEW.case_id!=OLD.case_id OR NEW.source_key!=OLD.source_key
 OR OLD.deleted!=0
 OR NOT (
      (NEW.deleted=1 AND NEW.payload IS NULL)
      OR (
           NEW.deleted=0 AND OLD.payload IS NOT NULL AND NEW.payload IS NOT NULL
           AND json_valid(OLD.payload) AND json_valid(NEW.payload)
           AND json_extract(OLD.payload,'$.outcome')='attempted'
           AND json_extract(NEW.payload,'$.outcome') IN ('succeeded','failed','uncertain')
           AND json_set(OLD.payload,'$.outcome', json_extract(NEW.payload,'$.outcome')) = NEW.payload
      )
      OR (
           NEW.deleted=0 AND OLD.payload IS NOT NULL AND NEW.payload IS NOT NULL
           AND json_valid(OLD.payload) AND json_valid(NEW.payload)
           AND EXISTS(SELECT 1 FROM guild_erasure_grants g WHERE g.guild_id=OLD.guild_id
               AND g.enrollment_id=OLD.enrollment_id AND g.grant_key=OLD.case_id)
           AND json_type(NEW.payload,'$.redacted')='object'
           AND json_extract(NEW.payload,'$.action') IS json_extract(OLD.payload,'$.action')
           AND json_extract(NEW.payload,'$.outcome') IS json_extract(OLD.payload,'$.outcome')
           AND json_extract(NEW.payload,'$.occurred_at_ms') IS json_extract(OLD.payload,'$.occurred_at_ms')
           AND json_extract(NEW.payload,'$.source') IS json_extract(OLD.payload,'$.source')
      )
 )
BEGIN SELECT RAISE(ABORT,'case payload is immutable except removal'); END;

-- A redacted subject is no longer a directory member.
DROP TRIGGER guild_case_settle_retain;
CREATE TRIGGER guild_case_settle_retain AFTER UPDATE OF payload ON guild_cases
WHEN NEW.deleted=0 AND json_valid(NEW.payload) AND json_valid(OLD.payload)
 AND json_extract(OLD.payload,'$.outcome')='attempted'
 AND json_extract(NEW.payload,'$.outcome')='succeeded'
 AND json_extract(NEW.payload,'$.action')='ban'
 AND CAST(json_extract(NEW.payload,'$.subject_id') AS INTEGER)>0
BEGIN
 INSERT INTO guild_member_directory(guild_id,enrollment_id,user_id,ever_banned,observed_at_ms)
 VALUES(NEW.guild_id,NEW.enrollment_id,CAST(json_extract(NEW.payload,'$.subject_id') AS INTEGER),1,CAST(json_extract(NEW.payload,'$.occurred_at_ms') AS INTEGER))
 ON CONFLICT(guild_id,enrollment_id,user_id) DO UPDATE SET ever_banned=1,cleanup_after_ms=NULL,revision=revision+1;
END;

DROP TRIGGER guild_case_history_update;
CREATE TRIGGER guild_case_history_update BEFORE UPDATE ON guild_case_history
WHEN NEW.guild_id!=OLD.guild_id OR NEW.enrollment_id!=OLD.enrollment_id OR NEW.case_id!=OLD.case_id
 OR NEW.entry_id!=OLD.entry_id OR NEW.sequence!=OLD.sequence
 OR NOT EXISTS(SELECT 1 FROM guild_erasure_grants g WHERE g.guild_id=OLD.guild_id
     AND g.enrollment_id=OLD.enrollment_id AND g.grant_key=OLD.case_id)
BEGIN SELECT RAISE(ABORT,'case history is immutable'); END;

DROP TRIGGER guild_evidence_update;
CREATE TRIGGER guild_evidence_update BEFORE UPDATE ON guild_case_evidence
WHEN NEW.guild_id!=OLD.guild_id OR NEW.enrollment_id!=OLD.enrollment_id OR NEW.case_id!=OLD.case_id OR NEW.evidence_id!=OLD.evidence_id OR NEW.storage_id!=OLD.storage_id OR NEW.reserved_bytes!=OLD.reserved_bytes
    OR NOT (
        (OLD.state=0 AND NEW.state=1 AND OLD.cancelled=0 AND NEW.channel_id IS OLD.channel_id AND NEW.message_id IS OLD.message_id AND NEW.attachment_id IS OLD.attachment_id
            AND EXISTS(SELECT 1 FROM guild_cases c JOIN guild_memberships m USING(guild_id,enrollment_id) WHERE c.guild_id=OLD.guild_id AND c.enrollment_id=OLD.enrollment_id AND c.case_id=OLD.case_id AND c.deleted=0 AND m.active=1))
        OR (OLD.state=0 AND NEW.state=2)
        OR (OLD.state=2 AND NEW.state=3)
        OR (OLD.cancelled=0 AND NEW.cancelled=1 AND ((OLD.state=0 AND NEW.state=0) OR (OLD.state=1 AND NEW.state=2))
            AND (EXISTS(SELECT 1 FROM guild_cases c JOIN guild_memberships m USING(guild_id,enrollment_id) WHERE c.guild_id=OLD.guild_id AND c.enrollment_id=OLD.enrollment_id AND c.case_id=OLD.case_id AND (c.deleted=1 OR m.active=0))
                OR EXISTS(SELECT 1 FROM guild_erasure_grants g WHERE g.guild_id=OLD.guild_id AND g.enrollment_id=OLD.enrollment_id AND g.grant_key=OLD.case_id)))
    )
BEGIN SELECT RAISE(ABORT,'invalid evidence transition'); END;

DROP TRIGGER guild_member_unresolved_audit_update;
CREATE TRIGGER guild_member_unresolved_audit_update BEFORE UPDATE ON guild_member_unresolved_audits
WHEN NOT (
    NEW.guild_id=OLD.guild_id AND NEW.enrollment_id=OLD.enrollment_id AND NEW.entry_id=OLD.entry_id
    AND NEW.user_id=OLD.user_id AND NEW.action=OLD.action AND NEW.occurred_at_ms=OLD.occurred_at_ms
    AND NEW.reason IS OLD.reason AND OLD.executor_id IS NOT NULL AND NEW.executor_id IS NULL
    AND EXISTS(SELECT 1 FROM guild_erasure_grants g WHERE g.guild_id=OLD.guild_id
        AND g.enrollment_id=OLD.enrollment_id AND g.grant_key=('user:' || OLD.executor_id))
)
BEGIN SELECT RAISE(ABORT,'unresolved audit facts are immutable'); END;

DROP TRIGGER guild_member_unresolved_audit_delete;
CREATE TRIGGER guild_member_unresolved_audit_delete BEFORE DELETE ON guild_member_unresolved_audits
WHEN NOT EXISTS(SELECT 1 FROM guild_case_sources s WHERE s.guild_id=OLD.guild_id AND s.enrollment_id=OLD.enrollment_id AND s.source_key=('discord:' || OLD.entry_id))
 AND NOT EXISTS(SELECT 1 FROM guild_memberships m WHERE m.guild_id=OLD.guild_id AND m.enrollment_id=OLD.enrollment_id AND m.active=0)
 AND NOT EXISTS(SELECT 1 FROM guild_erasure_grants g WHERE g.guild_id=OLD.guild_id
     AND g.enrollment_id=OLD.enrollment_id AND g.grant_key=('user:' || OLD.user_id))
BEGIN SELECT RAISE(ABORT,'unresolved audit requires exact source or closed-scope erasure'); END;

DROP TRIGGER guild_membership_delete;
CREATE TRIGGER guild_membership_delete BEFORE DELETE ON guild_memberships
WHEN OLD.active=1
 OR EXISTS(SELECT 1 FROM guild_log_channels WHERE guild_id=OLD.guild_id)
 OR EXISTS(SELECT 1 FROM guild_cases WHERE guild_id=OLD.guild_id)
 OR EXISTS(SELECT 1 FROM guild_case_evidence WHERE guild_id=OLD.guild_id)
 OR EXISTS(SELECT 1 FROM guild_case_history WHERE guild_id=OLD.guild_id)
 OR EXISTS(SELECT 1 FROM guild_case_sources WHERE guild_id=OLD.guild_id)
 OR EXISTS(SELECT 1 FROM guild_bunny_evidence WHERE guild_id=OLD.guild_id)
 OR EXISTS(SELECT 1 FROM guild_tenant_settings WHERE guild_id=OLD.guild_id)
 OR EXISTS(SELECT 1 FROM guild_member_seed WHERE guild_id=OLD.guild_id)
 OR EXISTS(SELECT 1 FROM guild_member_sync WHERE guild_id=OLD.guild_id)
 OR EXISTS(SELECT 1 FROM guild_member_directory WHERE guild_id=OLD.guild_id)
 OR EXISTS(SELECT 1 FROM guild_member_stays WHERE guild_id=OLD.guild_id)
 OR EXISTS(SELECT 1 FROM guild_member_case_index WHERE guild_id=OLD.guild_id)
 OR EXISTS(SELECT 1 FROM guild_member_pending_bans WHERE guild_id=OLD.guild_id)
 OR EXISTS(SELECT 1 FROM guild_member_pending_rejoin_notes WHERE guild_id=OLD.guild_id)
 OR EXISTS(SELECT 1 FROM guild_member_state_observations WHERE guild_id=OLD.guild_id)
 OR EXISTS(SELECT 1 FROM guild_member_target_checks WHERE guild_id=OLD.guild_id)
 OR EXISTS(SELECT 1 FROM guild_member_audit_recovery WHERE guild_id=OLD.guild_id)
 OR EXISTS(SELECT 1 FROM guild_member_unresolved_audits WHERE guild_id=OLD.guild_id)
 OR EXISTS(SELECT 1 FROM guild_member_feature WHERE guild_id=OLD.guild_id)
 OR EXISTS(SELECT 1 FROM guild_server_names WHERE guild_id=OLD.guild_id)
 OR EXISTS(SELECT 1 FROM guild_deletion_requests WHERE guild_id=OLD.guild_id)
 OR EXISTS(SELECT 1 FROM guild_erasure_grants WHERE guild_id=OLD.guild_id)
BEGIN SELECT RAISE(ABORT,'guild membership still has live data'); END;
