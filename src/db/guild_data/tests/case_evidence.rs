use super::cases::data;
use super::tenant_logs::scope;
use super::*;

fn limits() -> EvidenceLimits {
    EvidenceLimits {
        max_items_per_case: 3,
        max_file_bytes: 100,
        max_case_bytes: 200,
        max_page_size: 2,
    }
}
fn request() -> EvidenceRequest {
    EvidenceRequest {
        storage_id: CaseId::new(),
        bytes: 3,
        origin: EvidenceOrigin {
            channel_id: 11,
            message_id: 12,
            attachment_id: 13,
        },
    }
}
fn stored() -> EvidenceCapture {
    EvidenceCapture::Stored {
        bytes: 3,
        sha256: "a".repeat(64),
    }
}
async fn parent(store: &GuildDataStore, a: &GuildDataScope, n: i64) -> CaseId {
    let id = CaseId::new();
    store
        .record_case(a.clone(), id.clone(), data(n), CaseLimits::default())
        .await
        .unwrap();
    id
}

#[tokio::test]
async fn removed_inflight_upload_must_settle_before_delete_and_parent_purge() {
    let f = Fixture::new();
    let (reg, store) = f.shared_store().await;
    let a = scope(&f, &store, &reg, 10).await;
    let case = parent(&store, &a, 1).await;
    let id = CaseId::new();
    let req = request();
    store
        .reserve_case_evidence(a.clone(), case.clone(), id.clone(), req.clone(), limits())
        .await
        .unwrap();
    store.remove_case(a.clone(), case.clone()).await.unwrap();
    let job = store
        .evidence_jobs(a.clone(), EvidenceWork::Capture, None, 1, limits())
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(job.cancellation, EvidenceCancellation::Cancelled);
    assert!(
        store
            .evidence_jobs(a.clone(), EvidenceWork::Delete, None, 1, limits())
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .confirm_evidence_deleted(a.clone(), case.clone(), id.clone())
            .await
            .is_err()
    );
    assert!(
        store
            .reserve_case_evidence(a.clone(), case.clone(), id.clone(), req, limits())
            .await
            .is_err()
    );
    store.close_membership(a.clone()).await.unwrap();
    assert!(
        store
            .purge_closed_cases(a.clone(), 1, CaseLimits::default())
            .await
            .is_err()
    );
    // Simulate an upload that lands after SQL removal. This is a local ordering
    // regression, not a provider adapter or remote durability proof.
    let object = path("late_evidence_object");
    std::fs::write(&object, b"abc").unwrap();
    assert_eq!(
        store
            .settle_evidence_capture(a.clone(), case.clone(), id.clone(), stored())
            .await
            .unwrap(),
        EvidenceState::CleanupPending
    );
    assert!(
        store
            .purge_closed_cases(a.clone(), 1, CaseLimits::default())
            .await
            .is_err()
    );
    std::fs::remove_file(&object).unwrap();
    assert!(!object.exists());
    assert!(
        store
            .confirm_evidence_deleted(a.clone(), case.clone(), id.clone())
            .await
            .unwrap()
    );
    assert!(
        !store
            .confirm_evidence_deleted(a.clone(), case.clone(), id.clone())
            .await
            .unwrap()
    );
    assert_eq!(
        store
            .settle_evidence_capture(a.clone(), case.clone(), id, stored())
            .await
            .unwrap(),
        EvidenceState::Erased
    );
    assert_eq!(
        store
            .purge_closed_cases(a, 1, CaseLimits::default())
            .await
            .unwrap(),
        1
    );
    store
        .test_db()
        .with_conn(|c| {
            assert_eq!(
                c.query_row("SELECT COUNT(*) FROM guild_case_evidence", (), |r| Ok(
                    r.get::<i64>(0)?
                ))?,
                0
            );
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn closure_preparation_is_bounded_and_keeps_neighbor_evidence() {
    let f = Fixture::new();
    let (reg, store) = f.shared_store().await;
    let a = scope(&f, &store, &reg, 10).await;
    let b = scope(&f, &store, &reg, 20).await;
    let case = parent(&store, &a, 1).await;
    let other = parent(&store, &b, 1).await;
    let mut ids = Vec::new();
    for _ in 0..3 {
        let id = CaseId::new();
        store
            .reserve_case_evidence(a.clone(), case.clone(), id.clone(), request(), limits())
            .await
            .unwrap();
        store
            .settle_evidence_capture(a.clone(), case.clone(), id.clone(), stored())
            .await
            .unwrap();
        ids.push(id);
    }
    let neighbor = CaseId::new();
    store
        .reserve_case_evidence(
            b.clone(),
            other.clone(),
            neighbor.clone(),
            request(),
            limits(),
        )
        .await
        .unwrap();
    store
        .settle_evidence_capture(b.clone(), other.clone(), neighbor.clone(), stored())
        .await
        .unwrap();
    assert!(
        store
            .cancel_closed_evidence(a.clone(), 1, limits())
            .await
            .is_err()
    );
    store.close_membership(a.clone()).await.unwrap();
    assert!(
        store
            .available_case_evidence(a.clone(), case.clone(), ids[0].clone())
            .await
            .is_err()
    );
    assert_eq!(
        store
            .cancel_closed_evidence(a.clone(), 1, limits())
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        store
            .evidence_jobs(a.clone(), EvidenceWork::Delete, None, 2, limits())
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        store
            .cancel_closed_evidence(a.clone(), 2, limits())
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        store
            .cancel_closed_evidence(a.clone(), 2, limits())
            .await
            .unwrap(),
        0
    );
    let first = store
        .evidence_jobs(a.clone(), EvidenceWork::Delete, None, 2, limits())
        .await
        .unwrap();
    assert_eq!(first.len(), 2);
    let last = store
        .evidence_jobs(
            a.clone(),
            EvidenceWork::Delete,
            Some(first[1].id.clone()),
            2,
            limits(),
        )
        .await
        .unwrap();
    assert_eq!(last.len(), 1);
    assert!(first[1].id.as_str() < last[0].id.as_str());
    for id in ids {
        store
            .confirm_evidence_deleted(a.clone(), case.clone(), id)
            .await
            .unwrap();
    }
    assert_eq!(
        store
            .purge_closed_cases(a, 1, CaseLimits::default())
            .await
            .unwrap(),
        1
    );
    assert!(
        store
            .available_case_evidence(b, other, neighbor)
            .await
            .unwrap()
            .is_some()
    );
}
