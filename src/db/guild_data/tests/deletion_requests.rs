use super::cases::data;
use super::tenant_logs::scope;
use super::*;

const SUBJECT: i64 = 4_242_424_242;
/// Contains the subject's digits but is a different account.
const LOOKALIKE: i64 = 142_424_242_420;
const OTHER: i64 = 777_000_111;
const MODERATOR: i64 = 555_000_222;
const NOW: i64 = 1_800_000_000_000;

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

async fn ready() -> (Fixture, GuildDataStore, GuildDataScope) {
    let f = Fixture::new();
    let (reg, store) = f.shared_store().await;
    let scope = scope(&f, &store, &reg, 10).await;
    (f, store, scope)
}

async fn confirmed(store: &GuildDataStore, scope: &GuildDataScope, subject: i64) -> CaseId {
    let id = CaseId::new();
    store
        .create_deletion_request(
            scope.clone(),
            DeletionOrigin::Guild,
            id.clone(),
            subject,
            MODERATOR,
            NOW,
        )
        .await
        .unwrap();
    for step in [
        DeletionStep::Verify(VerificationMethod::DiscordDm),
        DeletionStep::Confirm,
    ] {
        store
            .step_deletion_request(
                scope.clone(),
                DeletionOrigin::Guild,
                id.clone(),
                step,
                MODERATOR,
                NOW,
            )
            .await
            .unwrap();
    }
    id
}

fn text(author: i64, message: i64, body: &str) -> TextEvidence {
    TextEvidence {
        channel_id: 20,
        message_id: message,
        author_id: author,
        occurred_at_ms: 900,
        text: body.into(),
    }
}

async fn record(
    store: &GuildDataStore,
    scope: &GuildDataScope,
    entry: i64,
    data: CaseData,
) -> CaseId {
    let id = CaseId::new();
    store
        .record_case(
            scope.clone(),
            id.clone(),
            CaseData {
                source: CaseSource::DiscordAudit { entry_id: entry },
                // Bans would also retain a directory entry; that path is covered separately.
                action: CaseAction::Warning,
                ..data
            },
            CaseLimits::default(),
        )
        .await
        .unwrap();
    id
}

async fn note(
    store: &GuildDataStore,
    scope: &GuildDataScope,
    case: &CaseId,
    actor: i64,
    body: &str,
) -> CaseId {
    let id = CaseId::new();
    store
        .append_case_note(
            scope.clone(),
            case.clone(),
            id.clone(),
            Some(actor),
            body.into(),
            crate::tenant::history_limits(),
        )
        .await
        .unwrap();
    id
}

async fn history(
    store: &GuildDataStore,
    scope: &GuildDataScope,
    case: &CaseId,
) -> Vec<CaseHistoryData> {
    store
        .case_history_page(
            scope.clone(),
            case.clone(),
            0,
            10,
            crate::tenant::history_limits(),
        )
        .await
        .unwrap()
        .into_iter()
        .map(|(_, data)| data)
        .collect()
}

async fn snapshot(store: &GuildDataStore, scope: &GuildDataScope, message: i64, author: i64) {
    let now = now_ms();
    store
        .observe_snapshot(
            scope.clone(),
            SnapshotObservation {
                channel_id: 20,
                message_id: message,
                created_at_ms: now - 1_000,
                observed_at_ms: now - 500,
                edit_at_ms: None,
                coverage_epoch: 1,
                fields: SnapshotFields {
                    content: Some(format!("message {message}")),
                    author_id: Some(author),
                    author_name: Some("name".into()),
                    ..Default::default()
                },
            },
        )
        .await
        .unwrap();
}

fn count(store: &GuildDataStore, sql: &str) -> i64 {
    let sql = sql.to_owned();
    store
        .test_db()
        .with_conn_sync(move |conn| conn.query_row(&sql, (), |r| Ok(r.get::<i64>(0)?)))
        .unwrap()
}

fn seed_directory(store: &GuildDataStore, scope: &GuildDataScope) {
    let enrollment = scope.enrollment.id.clone();
    store
        .test_db()
        .with_conn_sync(move |conn| {
            conn.execute_batch_bounded(
                &format!(
                    "INSERT INTO guild_member_directory(guild_id,enrollment_id,user_id,username,search_text,observed_at_ms)
                       VALUES(10,'{enrollment}',{SUBJECT},'requester','requester',1),(10,'{enrollment}',{OTHER},'other','other',1);
                     INSERT INTO guild_member_stays(guild_id,enrollment_id,stay_id,user_id,joined_at_ms,provenance)
                       VALUES(10,'{enrollment}','s1',{SUBJECT},1,'observed'),(10,'{enrollment}','s2',{OTHER},1,'observed');
                     INSERT INTO guild_member_unresolved_audits(guild_id,enrollment_id,entry_id,user_id,action,occurred_at_ms,executor_id,reason)
                       VALUES(10,'{enrollment}',901,{SUBJECT},'ban',1,{MODERATOR},'about requester'),
                             (10,'{enrollment}',902,{OTHER},'ban',1,{SUBJECT},'requester banned other');"
                ),
                8 * 1024 * 1024,
            )
        })
        .unwrap();
}

#[tokio::test]
async fn requests_need_verification_before_confirmation_and_stay_with_their_origin() {
    let (_f, store, scope) = ready().await;
    let id = CaseId::new();
    let created = store
        .create_deletion_request(
            scope.clone(),
            DeletionOrigin::Guild,
            id.clone(),
            SUBJECT,
            MODERATOR,
            NOW,
        )
        .await
        .unwrap();
    assert_eq!(created.state, DeletionState::Verifying);
    assert_eq!(created.expires_at_ms, Some(NOW + UNCONFIRMED_RETENTION_MS));
    // Retrying the same record is idempotent; a second request for the account is refused.
    assert_eq!(
        store
            .create_deletion_request(
                scope.clone(),
                DeletionOrigin::Guild,
                id.clone(),
                SUBJECT,
                MODERATOR,
                NOW
            )
            .await
            .unwrap(),
        created
    );
    let duplicate = store
        .create_deletion_request(
            scope.clone(),
            DeletionOrigin::Guild,
            CaseId::new(),
            SUBJECT,
            MODERATOR,
            NOW,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(duplicate.downcast_ref::<DeletionError>(), Some(DeletionError::Duplicate(found)) if *found == id)
    );

    // An entered ID alone is never enough to start the erasure.
    let early = store
        .step_deletion_request(
            scope.clone(),
            DeletionOrigin::Guild,
            id.clone(),
            DeletionStep::Confirm,
            MODERATOR,
            NOW,
        )
        .await
        .unwrap_err();
    assert!(matches!(
        early.downcast_ref::<DeletionError>(),
        Some(DeletionError::State)
    ));
    assert!(
        store
            .queued_deletion_requests(scope.clone())
            .await
            .unwrap()
            .is_empty()
    );

    // The operator's workflow cannot see or change this server's request, and vice versa.
    assert!(
        store
            .deletion_request(scope.clone(), DeletionOrigin::Operator, id.clone(), NOW)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .deletion_requests(scope.clone(), DeletionOrigin::Operator, NOW)
            .await
            .unwrap()
            .is_empty()
    );
    let hidden = store
        .step_deletion_request(
            scope.clone(),
            DeletionOrigin::Operator,
            id.clone(),
            DeletionStep::Cancel,
            MODERATOR,
            NOW,
        )
        .await
        .unwrap_err();
    assert!(matches!(
        hidden.downcast_ref::<DeletionError>(),
        Some(DeletionError::NotFound)
    ));

    let verified = store
        .step_deletion_request(
            scope.clone(),
            DeletionOrigin::Guild,
            id.clone(),
            DeletionStep::Verify(VerificationMethod::SignedInTicket),
            MODERATOR,
            NOW + 1,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(verified.state, DeletionState::Verified);
    assert_eq!(
        verified.verification,
        Some(VerificationMethod::SignedInTicket)
    );
    let queued = store
        .step_deletion_request(
            scope.clone(),
            DeletionOrigin::Guild,
            id.clone(),
            DeletionStep::Confirm,
            MODERATOR,
            NOW + 2,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(queued.state, DeletionState::Queued);
    assert_eq!(queued.expires_at_ms, None);
    assert_eq!(
        store.queued_deletion_requests(scope.clone()).await.unwrap(),
        vec![(id.clone(), SUBJECT)]
    );
    // Confirmed work cannot be cancelled.
    assert!(
        store
            .step_deletion_request(
                scope.clone(),
                DeletionOrigin::Guild,
                id.clone(),
                DeletionStep::Cancel,
                MODERATOR,
                NOW
            )
            .await
            .is_err()
    );

    // An unconfirmed request expires with its Discord ID.
    let stale = CaseId::new();
    store
        .create_deletion_request(
            scope.clone(),
            DeletionOrigin::Guild,
            stale.clone(),
            OTHER,
            MODERATOR,
            NOW,
        )
        .await
        .unwrap();
    let later = NOW + UNCONFIRMED_RETENTION_MS;
    assert!(
        store
            .deletion_request(scope.clone(), DeletionOrigin::Guild, stale.clone(), later)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store
            .prune_deletion_requests(scope.clone(), later)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        count(
            &store,
            &format!("SELECT COUNT(*) FROM guild_deletion_requests WHERE subject_id={OTHER}")
        ),
        0
    );
}

#[tokio::test]
async fn erasure_redacts_cases_history_evidence_and_member_data_for_one_account() {
    let (_f, store, scope) = ready().await;
    // A case filed against the requester, with their excerpt, a reason and a note.
    let about = record(
        &store,
        &scope,
        1,
        CaseData {
            subject_id: SUBJECT,
            actor_id: Some(MODERATOR),
            reason: Some("spam from requester".into()),
            evidence: CaseEvidence::Text(vec![text(SUBJECT, 31, "buy now")]),
            ..data(1)
        },
    )
    .await;
    let about_note = note(&store, &scope, &about, MODERATOR, "they apologised").await;
    // Another member's case that the requester handled and is mentioned in.
    let mention = record(
        &store,
        &scope,
        2,
        CaseData {
            subject_id: OTHER,
            actor_id: Some(SUBJECT),
            reason: Some(format!("reported by <@{SUBJECT}>")),
            evidence: CaseEvidence::Text(vec![
                text(OTHER, 41, &format!("hey <@!{SUBJECT}> and {SUBJECT}")),
                text(SUBJECT, 42, "requester reply"),
            ]),
            ..data(2)
        },
    )
    .await;
    note(&store, &scope, &mention, SUBJECT, "requester wrote this").await;
    // An unrelated case whose IDs merely contain the same digits.
    let unrelated = record(
        &store,
        &scope,
        3,
        CaseData {
            subject_id: LOOKALIKE,
            actor_id: Some(MODERATOR),
            reason: Some(format!("lookalike {LOOKALIKE}")),
            evidence: CaseEvidence::Text(vec![text(LOOKALIKE, 51, "unrelated")]),
            ..data(3)
        },
    )
    .await;
    let unrelated_before = store
        .case(scope.clone(), unrelated.clone(), CaseLimits::default())
        .await
        .unwrap();
    // Private attachment evidence from the requester's message on the case about them.
    let attachment = CaseId::new();
    store
        .reserve_case_evidence(
            scope.clone(),
            about.clone(),
            attachment.clone(),
            EvidenceRequest {
                storage_id: CaseId::new(),
                bytes: 3,
                origin: EvidenceOrigin {
                    channel_id: 20,
                    message_id: 31,
                    attachment_id: 32,
                },
            },
            crate::tenant::evidence_limits(),
        )
        .await
        .unwrap();
    store
        .settle_evidence_capture(
            scope.clone(),
            about.clone(),
            attachment.clone(),
            EvidenceCapture::Stored {
                bytes: 3,
                sha256: "a".repeat(64),
            },
        )
        .await
        .unwrap();
    snapshot(&store, &scope, 61, SUBJECT).await;
    snapshot(&store, &scope, 62, OTHER).await;
    seed_directory(&store, &scope);

    let id = confirmed(&store, &scope, SUBJECT).await;
    let preview = store
        .deletion_preview(scope.clone(), SUBJECT)
        .await
        .unwrap();
    assert_eq!(
        preview,
        ErasurePreview {
            directory_entries: 1,
            message_snapshots: 1,
            cases_about: 1,
            cases_mentioning: 1,
            history_entries: 2,
            // Text excerpt and attachment on the case about them, their excerpt on the other.
            evidence_items: 3,
            audit_records: 2,
            moderation_in_progress: false,
        }
    );

    // Without a grant the case and its history remain immutable.
    let enrollment = scope.enrollment.id.clone();
    let blocked = store.test_db().with_conn_sync(move |conn| {
        conn.execute_batch_bounded(
            &format!("UPDATE guild_case_history SET payload='{{}}' WHERE guild_id=10 AND enrollment_id='{enrollment}'"),
            1024 * 1024,
        )
    });
    assert!(
        blocked
            .unwrap_err()
            .to_string()
            .contains("case history is immutable")
    );

    assert_eq!(
        store
            .begin_deletion_attempt(scope.clone(), id.clone(), NOW)
            .await
            .unwrap(),
        Some((SUBJECT, 1))
    );
    assert_eq!(
        store
            .erase_subject_snapshots(scope.clone(), id.clone(), SUBJECT, NOW)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        store
            .erase_subject_snapshots(scope.clone(), id.clone(), SUBJECT, NOW)
            .await
            .unwrap(),
        0
    );
    assert!(matches!(
        store
            .erase_subject_directory(scope.clone(), id.clone(), SUBJECT, NOW)
            .await
            .unwrap(),
        DirectoryErasure::Done(_)
    ));
    assert_eq!(
        store
            .redact_subject_cases(scope.clone(), id.clone(), SUBJECT, None, NOW)
            .await
            .unwrap(),
        None
    );
    // The attachment waits for its storage cleanup before the request may complete.
    assert_eq!(
        store
            .subject_erasure_remaining(scope.clone(), SUBJECT)
            .await
            .unwrap(),
        ErasureRemaining::Evidence
    );
    assert!(
        store
            .confirm_evidence_deleted(scope.clone(), about.clone(), attachment.clone())
            .await
            .unwrap()
    );
    assert_eq!(
        store
            .subject_erasure_remaining(scope.clone(), SUBJECT)
            .await
            .unwrap(),
        ErasureRemaining::None
    );

    let about_case = store
        .case(scope.clone(), about.clone(), CaseLimits::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(about_case.subject_id, 0);
    assert_eq!(about_case.actor_id, Some(MODERATOR));
    assert_eq!(about_case.reason, None);
    assert_eq!(about_case.evidence, CaseEvidence::Unavailable);
    assert!(
        about_case.redacted.subject && about_case.redacted.reason && about_case.redacted.evidence
    );
    assert_eq!(about_case.action, CaseAction::Warning);
    assert_eq!(about_case.outcome, CaseOutcome::Succeeded);
    let about_history = history(&store, &scope, &about).await;
    assert_eq!(about_history.len(), 1);
    assert_eq!(about_history[0].body, CaseHistoryBody::Removed {});
    assert_eq!(about_history[0].actor_id, Some(MODERATOR));
    let _ = about_note;

    let mention_case = store
        .case(scope.clone(), mention.clone(), CaseLimits::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(mention_case.subject_id, OTHER);
    assert_eq!(mention_case.actor_id, None);
    assert!(
        mention_case.redacted.actor
            && mention_case.redacted.mentions
            && mention_case.redacted.evidence
    );
    assert_eq!(
        mention_case.reason.as_deref(),
        Some("reported by [removed]")
    );
    assert_eq!(
        mention_case.evidence,
        CaseEvidence::Text(vec![text(OTHER, 41, "hey [removed] and [removed]")])
    );
    let mention_history = history(&store, &scope, &mention).await;
    assert_eq!(mention_history[0].actor_id, None);
    assert!(mention_history[0].actor_removed);
    assert_eq!(
        mention_history[0].body,
        CaseHistoryBody::Note {
            text: "requester wrote this".into()
        }
    );

    assert_eq!(
        store
            .case(scope.clone(), unrelated.clone(), CaseLimits::default())
            .await
            .unwrap(),
        unrelated_before
    );
    // Summaries of a redacted case still load in the case list.
    let summaries = store
        .case_summaries(
            scope.clone(),
            vec![about.clone(), mention.clone()],
            CaseLimits::default(),
        )
        .await
        .unwrap();
    assert!(summaries[about.as_str()].subject_redacted);
    assert!(summaries[mention.as_str()].actor_redacted);

    for (sql, expected) in [
        (
            format!("SELECT COUNT(*) FROM guild_message_snapshots WHERE author_id={SUBJECT}"),
            0,
        ),
        (
            format!("SELECT COUNT(*) FROM guild_message_snapshots WHERE author_id={OTHER}"),
            1,
        ),
        (
            format!("SELECT COUNT(*) FROM guild_member_directory WHERE user_id={SUBJECT}"),
            0,
        ),
        (
            format!("SELECT COUNT(*) FROM guild_member_directory WHERE user_id={OTHER}"),
            1,
        ),
        (
            format!("SELECT COUNT(*) FROM guild_member_stays WHERE user_id={SUBJECT}"),
            0,
        ),
        (
            format!("SELECT COUNT(*) FROM guild_member_stays WHERE user_id={OTHER}"),
            1,
        ),
        (
            format!("SELECT COUNT(*) FROM guild_member_case_index WHERE user_id={SUBJECT}"),
            0,
        ),
        (
            format!(
                "SELECT COUNT(*) FROM guild_member_unresolved_audits WHERE user_id={SUBJECT} OR executor_id={SUBJECT}"
            ),
            0,
        ),
        (
            format!(
                "SELECT COUNT(*) FROM guild_member_unresolved_audits WHERE user_id={OTHER} AND executor_id IS NULL AND reason='requester banned other'"
            ),
            1,
        ),
        ("SELECT COUNT(*) FROM guild_erasure_grants".to_owned(), 0),
        (
            format!(
                "SELECT COUNT(*) FROM guild_cases WHERE instr(payload,'{SUBJECT}')>0 AND case_id!='{}'",
                unrelated.as_str()
            ),
            0,
        ),
        (
            format!("SELECT COUNT(*) FROM guild_case_history WHERE instr(payload,'{SUBJECT}')>0"),
            0,
        ),
    ] {
        assert_eq!(count(&store, &sql), expected, "{sql}");
    }

    store
        .complete_deletion_request(scope.clone(), id.clone(), SUBJECT, NOW + 5)
        .await
        .unwrap();
    let done = store
        .deletion_request(scope.clone(), DeletionOrigin::Guild, id.clone(), NOW + 5)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.state, DeletionState::Complete);
    assert_eq!(done.subject_id, None);
    assert_eq!(done.expires_at_ms, Some(NOW + 5 + COMPLETED_RETENTION_MS));
    assert_eq!(
        done.result,
        ErasureCounts {
            directory_entries: 1,
            message_snapshots: 1,
            cases_redacted: 2,
            history_entries: 2,
            evidence_items: 3,
            audit_records: 2,
            ..ErasureCounts::default()
        }
    );
    // The completion record keeps no ID, name or excerpt.
    assert_eq!(
        count(
            &store,
            &format!(
                "SELECT COUNT(*) FROM guild_deletion_requests WHERE instr(result,'{SUBJECT}')>0 OR subject_id IS NOT NULL"
            )
        ),
        0
    );
}

#[tokio::test]
async fn interrupted_erasure_resumes_without_double_counting_or_early_completion() {
    let (_f, store, scope) = ready().await;
    let case = record(
        &store,
        &scope,
        1,
        CaseData {
            subject_id: SUBJECT,
            ..data(1)
        },
    )
    .await;
    snapshot(&store, &scope, 61, SUBJECT).await;
    seed_directory(&store, &scope);
    // A ban for the requester is still being recorded.
    let enrollment = scope.enrollment.id.clone();
    store
        .test_db()
        .with_conn_sync(move |conn| {
            conn.execute_batch_bounded(
                &format!("INSERT INTO guild_member_pending_bans VALUES(10,'{enrollment}',{SUBJECT},'op',1,1)"),
                1024 * 1024,
            )
        })
        .unwrap();
    let id = confirmed(&store, &scope, SUBJECT).await;
    assert!(
        store
            .deletion_preview(scope.clone(), SUBJECT)
            .await
            .unwrap()
            .moderation_in_progress
    );
    store
        .begin_deletion_attempt(scope.clone(), id.clone(), NOW)
        .await
        .unwrap();
    assert_eq!(
        store
            .erase_subject_snapshots(scope.clone(), id.clone(), SUBJECT, NOW)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        store
            .erase_subject_directory(scope.clone(), id.clone(), SUBJECT, NOW)
            .await
            .unwrap(),
        DirectoryErasure::ModerationInProgress
    );
    store
        .mark_deletion_attention(scope.clone(), id.clone(), "moderation_in_progress", NOW)
        .await
        .unwrap();
    let stopped = store
        .deletion_request(scope.clone(), DeletionOrigin::Guild, id.clone(), NOW)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stopped.state, DeletionState::Attention);
    assert_eq!(stopped.attention.as_deref(), Some("moderation_in_progress"));
    assert_eq!(
        stopped.subject_id,
        Some(SUBJECT),
        "unfinished work keeps what it needs to retry"
    );
    // A stopped request performs no further work and cannot be completed.
    assert!(
        store
            .redact_subject_cases(scope.clone(), id.clone(), SUBJECT, None, NOW)
            .await
            .is_err()
    );
    assert!(
        store
            .complete_deletion_request(scope.clone(), id.clone(), SUBJECT, NOW)
            .await
            .is_err()
    );
    assert_eq!(
        store
            .begin_deletion_attempt(scope.clone(), id.clone(), NOW)
            .await
            .unwrap(),
        None
    );

    let enrollment = scope.enrollment.id.clone();
    store
        .test_db()
        .with_conn_sync(move |conn| {
            conn.execute_batch_bounded(
                &format!(
                    "DELETE FROM guild_member_pending_bans WHERE enrollment_id='{enrollment}'"
                ),
                1024 * 1024,
            )
        })
        .unwrap();
    store
        .step_deletion_request(
            scope.clone(),
            DeletionOrigin::Guild,
            id.clone(),
            DeletionStep::Retry,
            MODERATOR,
            NOW,
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .begin_deletion_attempt(scope.clone(), id.clone(), NOW)
            .await
            .unwrap(),
        Some((SUBJECT, 1)),
        "a retry restarts the attempt count"
    );
    assert_eq!(
        store
            .erase_subject_snapshots(scope.clone(), id.clone(), SUBJECT, NOW)
            .await
            .unwrap(),
        0
    );
    assert!(matches!(
        store
            .erase_subject_directory(scope.clone(), id.clone(), SUBJECT, NOW)
            .await
            .unwrap(),
        DirectoryErasure::Done(_)
    ));
    assert_eq!(
        store
            .subject_erasure_remaining(scope.clone(), SUBJECT)
            .await
            .unwrap(),
        ErasureRemaining::Cases
    );
    store
        .redact_subject_cases(scope.clone(), id.clone(), SUBJECT, None, NOW)
        .await
        .unwrap();
    // Running the case step again changes nothing.
    store
        .redact_subject_cases(scope.clone(), id.clone(), SUBJECT, None, NOW)
        .await
        .unwrap();
    assert_eq!(
        store
            .subject_erasure_remaining(scope.clone(), SUBJECT)
            .await
            .unwrap(),
        ErasureRemaining::None
    );
    store
        .complete_deletion_request(scope.clone(), id.clone(), SUBJECT, NOW)
        .await
        .unwrap();
    let done = store
        .deletion_request(scope.clone(), DeletionOrigin::Guild, id.clone(), NOW)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.attempts, 1);
    assert_eq!(done.result.message_snapshots, 1);
    assert_eq!(done.result.cases_redacted, 1);
    assert_eq!(
        store
            .case(scope.clone(), case, CaseLimits::default())
            .await
            .unwrap()
            .unwrap()
            .subject_id,
        0
    );
}

#[test]
fn mention_redaction_preserves_surrounding_text_and_other_decimal_ids() {
    for subject in [1, 11, 42, 9007199254740993, i64::MAX] {
        let id = subject.to_string();
        let parts = [
            (id.clone(), "[removed]".to_owned()),
            (format!("<@{id}>"), "[removed]".into()),
            (format!("<@!{id}>"), "[removed]".into()),
            (format!("1{id}"), format!("1{id}")),
            (format!("<@{id}0>"), format!("<@{id}0>")),
            ("already [removed]".into(), "already [removed]".into()),
        ];
        for (a, ar) in &parts {
            for (b, br) in &parts {
                for separator in [" ", "é", "。", "."] {
                    let original = format!("{a}{separator}{b}");
                    let expected = format!("{ar}{separator}{br}");
                    assert_eq!(
                        redact_mentions(&original, subject),
                        (original != expected).then_some(expected.clone())
                    );
                    assert_eq!(redact_mentions(&expected, subject), None);
                }
            }
        }
    }
}

#[tokio::test]
async fn replaying_a_redacted_case_keeps_the_redaction() {
    let (_f, store, scope) = ready().await;
    let original = CaseData {
        subject_id: SUBJECT,
        action: CaseAction::Warning,
        source: CaseSource::DiscordAudit { entry_id: 7 },
        ..data(7)
    };
    let case = CaseId::new();
    store
        .record_case(
            scope.clone(),
            case.clone(),
            original.clone(),
            CaseLimits::default(),
        )
        .await
        .unwrap();
    let id = confirmed(&store, &scope, SUBJECT).await;
    store
        .begin_deletion_attempt(scope.clone(), id.clone(), NOW)
        .await
        .unwrap();
    store
        .redact_subject_cases(scope.clone(), id, SUBJECT, None, NOW)
        .await
        .unwrap();
    // A delayed retry of the original recording, under the same source.
    assert_eq!(
        store
            .record_case(
                scope.clone(),
                CaseId::new(),
                original,
                CaseLimits::default()
            )
            .await
            .unwrap(),
        RecordCase::Removed(case.clone())
    );
    assert_eq!(
        store
            .case(scope, case, CaseLimits::default())
            .await
            .unwrap()
            .unwrap()
            .subject_id,
        0
    );
}

#[tokio::test]
async fn an_unsettled_ban_about_the_account_waits_for_settlement() {
    let (_f, store, scope) = ready().await;
    record(
        &store,
        &scope,
        1,
        CaseData {
            subject_id: SUBJECT,
            outcome: CaseOutcome::Attempted,
            ..data(1)
        },
    )
    .await;
    let id = confirmed(&store, &scope, SUBJECT).await;
    assert!(
        store
            .deletion_preview(scope.clone(), SUBJECT)
            .await
            .unwrap()
            .moderation_in_progress
    );
    store
        .begin_deletion_attempt(scope.clone(), id.clone(), NOW)
        .await
        .unwrap();
    assert_eq!(
        store
            .erase_subject_directory(scope.clone(), id, SUBJECT, NOW)
            .await
            .unwrap(),
        DirectoryErasure::ModerationInProgress
    );
}

#[tokio::test]
async fn a_row_added_to_an_existing_request_keeps_its_start_time() {
    let (_f, store, scope) = ready().await;
    let started = NOW - 1_000;
    let row = store
        .create_deletion_request_at(
            scope.clone(),
            NewDeletionRequest {
                origin: DeletionOrigin::Operator,
                id: CaseId::new(),
                subject: SUBJECT,
                actor: MODERATOR,
                now_ms: NOW,
                recorded_at_ms: Some(started),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        row.created_at_ms, started,
        "the request's start, not this write"
    );
    assert_eq!(
        row.expires_at_ms,
        Some(started + UNCONFIRMED_RETENTION_MS),
        "the request expires as one"
    );
    for (recorded_at, closed) in [
        (NOW + 1, false),
        (0, false),
        (NOW - UNCONFIRMED_RETENTION_MS, true),
    ] {
        let error = store
            .create_deletion_request_at(
                scope.clone(),
                NewDeletionRequest {
                    origin: DeletionOrigin::Operator,
                    id: CaseId::new(),
                    subject: OTHER,
                    actor: MODERATOR,
                    now_ms: NOW,
                    recorded_at_ms: Some(recorded_at),
                },
            )
            .await
            .unwrap_err();
        let code = error.downcast_ref::<DeletionError>();
        assert!(
            if closed {
                matches!(code, Some(DeletionError::Conflict))
            } else {
                matches!(code, Some(DeletionError::Invalid))
            },
            "{recorded_at}: {error:#}"
        );
    }

    // A confirmed row has no expiry, so replaying its create long after the
    // unconfirmed window returns it instead of failing.
    for step in [
        DeletionStep::Verify(VerificationMethod::DiscordDm),
        DeletionStep::Confirm,
    ] {
        store
            .step_deletion_request(
                scope.clone(),
                DeletionOrigin::Operator,
                row.request_id.clone(),
                step,
                MODERATOR,
                NOW,
            )
            .await
            .unwrap();
    }
    let later = NOW + UNCONFIRMED_RETENTION_MS + 1;
    let replayed = store
        .create_deletion_request_at(
            scope.clone(),
            NewDeletionRequest {
                origin: DeletionOrigin::Operator,
                id: row.request_id.clone(),
                subject: SUBJECT,
                actor: MODERATOR,
                now_ms: later,
                recorded_at_ms: Some(started),
            },
        )
        .await
        .unwrap();
    assert_eq!(replayed.state, DeletionState::Queued);
    assert_eq!(replayed.request_id, row.request_id);
}

#[tokio::test]
async fn case_pages_partition_the_sorted_rows_after_redaction() {
    let (_f, store, scope) = ready().await;
    let limits = CaseLimits::default();
    let mut facts = Vec::new();
    for n in 1..=12 {
        let id = CaseId::try_from(format!("{n:032x}")).unwrap();
        let mut case = data(n);
        case.subject_id = [11, 22, i64::MAX][n as usize % 3];
        case.occurred_at_ms = 1000 + n % 2;
        store
            .record_case(scope.clone(), id.clone(), case.clone(), limits)
            .await
            .unwrap();
        if case.subject_id == 11 {
            case.subject_id = 0;
        }
        facts.push((id, case));
    }
    let request = confirmed(&store, &scope, 11).await;
    store
        .begin_deletion_attempt(scope.clone(), request.clone(), NOW)
        .await
        .unwrap();
    assert!(
        store
            .redact_subject_cases(scope.clone(), request, 11, None, NOW)
            .await
            .unwrap()
            .is_none()
    );
    for sort in [CaseSort::Date, CaseSort::Subject] {
        for subject_id in [None, Some(22), Some(i64::MAX), Some(99)] {
            let mut expected: Vec<_> = facts
                .iter()
                .filter(|(_, case)| subject_id.is_none_or(|id| id == case.subject_id))
                .collect();
            expected.sort_by_key(|(id, case)| {
                (
                    if sort == CaseSort::Subject {
                        case.subject_id
                    } else {
                        case.occurred_at_ms
                    },
                    id.as_str(),
                )
            });
            for descending in [false, true] {
                if descending {
                    expected.reverse();
                }
                for size in [1, 2, 3, 4, 5, 12] {
                    let mut cursor = None;
                    let mut actual = Vec::new();
                    loop {
                        let page = store
                            .list_cases(
                                scope.clone(),
                                CaseListQuery {
                                    filter: CaseFilter {
                                        subject_id,
                                        ..Default::default()
                                    },
                                    sort,
                                    descending,
                                    after: cursor,
                                    search: None,
                                    from_ms: None,
                                    until_ms: None,
                                    include_total: true,
                                },
                                size,
                                limits,
                            )
                            .await
                            .unwrap();
                        assert!(page.next.is_none() || page.entries.len() == size as usize);
                        assert_eq!(page.total, Some(expected.len() as i64));
                        actual.extend(page.entries.into_iter().map(|(id, _)| id));
                        assert_eq!(page.next.is_some(), actual.len() < expected.len());
                        if page.next.is_none() {
                            break;
                        }
                        cursor = page.next;
                    }
                    assert_eq!(
                        actual,
                        expected
                            .iter()
                            .map(|(id, _)| id.clone())
                            .collect::<Vec<_>>()
                    );
                }
            }
        }
    }
}
