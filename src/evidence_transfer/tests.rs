use super::*;
use crate::db::guild_stores::*;
use crate::db::{Db, GuildEnrollment};
use crate::db_compat::Connection;
use std::io::Cursor;

struct Fixture {
    base: PathBuf,
    db: GuildDataStore,
    local: LocalEvidenceStore,
    scope: GuildDataScope,
    case: CaseId,
}
impl Fixture {
    async fn new() -> Self {
        let base =
            std::env::temp_dir().join(format!("jmodguard-transfer-{}", CaseId::new().as_str()));
        fs::DirBuilder::new().mode(0o700).create(&base).unwrap();
        let catalog = Db::open(&base.join("catalog.db"), 2).unwrap();
        let reg = register_store(&catalog, StoreId::new(), StorePolicy::Shared)
            .await
            .unwrap();
        let placement = assign_initial_placement(&catalog, 10, reg.id().clone())
            .await
            .unwrap();
        let db = GuildDataStore::initialize(
            GuildStoreOptions {
                read_only: false,
                path: base.join("guild.db"),
                url: String::new(),
                token: String::new(),
                pool_size: 2,
            },
            reg,
        )
        .unwrap();
        db.bind_initial_placement(placement.clone()).await.unwrap();
        let scope = GuildDataScope::new(
            placement,
            GuildEnrollment {
                guild_id: 10,
                id: CaseId::new().as_str().into(),
                joined_at_ns: 100,
            },
        )
        .unwrap();
        db.bind_initial_membership(scope.clone()).await.unwrap();
        let case = CaseId::new();
        db.record_case(
            scope.clone(),
            case.clone(),
            CaseData {
                redacted: Default::default(),
                ban_attempt_tag: None,
                source: CaseSource::DiscordAudit { entry_id: 1 },
                action: CaseAction::Ban,
                outcome: CaseOutcome::Uncertain,
                subject_id: 20,
                actor_id: None,
                occurred_at_ms: 100,
                reason: None,
                evidence: CaseEvidence::Unavailable,
            },
            CaseLimits::default(),
        )
        .await
        .unwrap();
        let local = LocalEvidenceStore::initialize(base.join("objects"), CaseId::new(), 2).unwrap();
        Self {
            base,
            db,
            local,
            scope,
            case,
        }
    }
    fn limits() -> EvidenceLimits {
        EvidenceLimits {
            max_items_per_case: 10,
            max_file_bytes: 100,
            max_case_bytes: 1000,
            max_page_size: 10,
        }
    }
    fn upload(&self, bytes: u64) -> EvidenceUpload {
        EvidenceUpload {
            target: EvidenceTarget {
                scope: self.scope.clone(),
                case_id: self.case.clone(),
                evidence_id: CaseId::new(),
            },
            request: EvidenceRequest {
                storage_id: self.local.storage_id.clone(),
                bytes,
                origin: EvidenceOrigin {
                    channel_id: 1,
                    message_id: 2,
                    attachment_id: 3,
                },
            },
            limits: Self::limits(),
        }
    }
    async fn job(&self, t: &EvidenceTarget) -> EvidenceJob {
        self.db
            .evidence_transfer_job(t.scope.clone(), t.case_id.clone(), t.evidence_id.clone())
            .await
            .unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

#[tokio::test]
async fn downloads_require_matching_length_receipt_and_journal_digest() {
    let f = Fixture::new().await;
    let upload = f.upload(3);
    let t = upload.target.clone();
    f.local
        .capture(f.db.clone(), upload, &b"abc"[..])
        .await
        .unwrap();
    let visible =
        f.db.available_case_evidence(t.scope, t.case_id, t.evidence_id)
            .await
            .unwrap()
            .unwrap();
    let [data, complete, _] = f.local.paths(&visible.job, false).unwrap();
    let read = || f.local.read_available(&visible.job, &visible.sha256);
    let lock = f.local.lock().unwrap();
    assert!(read().unwrap_err().to_string().contains("resource busy"));
    drop(lock);
    let other_hash = "0".repeat(64);
    assert!(
        f.local
            .read_available(&visible.job, &other_hash)
            .unwrap_err()
            .to_string()
            .contains("checksum mismatch")
    );
    for (bytes, problem) in [
        (b"abd".as_slice(), "checksum mismatch"),
        (b"ab".as_slice(), "shorter than reservation"),
        (b"abcde".as_slice(), "exceeds reservation"),
    ] {
        fs::write(&data, bytes).unwrap();
        assert!(read().unwrap_err().to_string().contains(problem));
    }
    fs::write(&data, b"abc").unwrap();
    fs::write(&complete, format!("3\n{other_hash}\n")).unwrap();
    assert!(
        read()
            .unwrap_err()
            .to_string()
            .contains("checksum mismatch")
    );
    fs::write(&complete, format!("4\n{}\n", visible.sha256)).unwrap();
    assert!(
        read()
            .unwrap_err()
            .to_string()
            .contains("invalid completion receipt")
    );
    let mut oversized_reservation = visible.job.clone();
    oversized_reservation.reserved_bytes = usize::MAX as u64;
    fs::write(
        &complete,
        format!(
            "{}\n{}\n",
            oversized_reservation.reserved_bytes, visible.sha256
        ),
    )
    .unwrap();
    let error = f
        .local
        .read_available(&oversized_reservation, &visible.sha256)
        .unwrap_err();
    assert!(error.is::<std::collections::TryReserveError>(), "{error:#}");

    fs::remove_file(complete).unwrap();
    assert!(read().unwrap_err().to_string().contains("not available"));
}

#[tokio::test]
async fn cleanup_failure_keeps_journal_pending_and_preserves_other_objects() {
    let f = Fixture::new().await;
    let one = f.upload(3);
    let a = one.target.clone();
    let two = f.upload(3);
    let b = two.target.clone();
    f.local
        .capture(f.db.clone(), one, Cursor::new(b"abc".to_vec()))
        .await
        .unwrap();
    f.local
        .capture(f.db.clone(), two, Cursor::new(b"xyz".to_vec()))
        .await
        .unwrap();
    let a_paths = f.local.paths(&f.job(&a).await, false).unwrap();
    let b_paths = f.local.paths(&f.job(&b).await, false).unwrap();
    // Wrong case identity never permits deleting a matching evidence ID.
    assert!(
        f.local
            .cleanup(
                f.db.clone(),
                EvidenceTarget {
                    case_id: CaseId::new(),
                    ..a.clone()
                }
            )
            .await
            .is_err()
    );
    f.db.remove_case(a.scope.clone(), a.case_id.clone())
        .await
        .unwrap();
    let hardlink = f.base.join("linked-data");
    fs::hard_link(&a_paths[0], &hardlink).unwrap();
    assert!(f.local.cleanup(f.db.clone(), a.clone()).await.is_err());
    assert_eq!(f.job(&a).await.state, EvidenceState::CleanupPending);
    fs::remove_file(hardlink).unwrap();
    let raw = Connection::open(f.base.join("guild.db")).unwrap();
    raw.execute_batch_bounded("CREATE TRIGGER fail_erase BEFORE UPDATE OF state ON guild_case_evidence WHEN NEW.state=3 BEGIN SELECT RAISE(ABORT,'injected deletion acknowledgment failure'); END", 64 * 1024 * 1024).unwrap();
    assert!(f.local.cleanup(f.db.clone(), a.clone()).await.is_err());
    assert!(a_paths.iter().all(|path| !path.exists()));
    assert_eq!(f.job(&a).await.state, EvidenceState::CleanupPending);
    raw.execute_batch_bounded("DROP TRIGGER fail_erase", 64 * 1024 * 1024)
        .unwrap();
    assert!(f.local.cleanup(f.db.clone(), a).await.unwrap());
    assert_eq!(fs::read(&b_paths[0]).unwrap(), b"xyz");
    assert!(b_paths[1].exists());
    f.local.cleanup(f.db.clone(), b).await.unwrap();
}
