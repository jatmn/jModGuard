//! Regression: ban work must not leave a departed member marked as current.

use super::*;

#[tokio::test]
async fn ban_work_cannot_strand_an_ambiguous_departure_as_current() {
    for pending_ban in [false, true] {
        let (_f, store, scope) = initialized().await;
        // A second stay makes a tokenless remove ambiguous.
        store
            .observe_member(scope.clone(), observed(7, Some(1_000), 1_000))
            .await
            .unwrap();
        store
            .depart_member_checked(scope.clone(), 7, 2_000, Some(1_000))
            .await
            .unwrap();
        store
            .observe_member(scope.clone(), observed(7, Some(3_000), 3_000))
            .await
            .unwrap();
        let operation = "dddddddddddddddddddddddddddddddd".to_string();
        if pending_ban {
            store
                .begin_member_ban_attempt(scope.clone(), 7, operation.clone(), 3_100)
                .await
                .unwrap();
        } else {
            store
                .queue_member_target_check(
                    scope.clone(),
                    7,
                    MemberVerifyKind::Ban,
                    "ban_order_uncertain",
                    3_100,
                )
                .await
                .unwrap();
        }
        assert!(matches!(
            store
                .depart_member_checked(scope.clone(), 7, 4_000, None)
                .await
                .unwrap(),
            MemberDepartureDecision::NeedsVerification
        ));
        // Discord confirms there is no ban. That verification moves the row.
        if pending_ban {
            let candidate = store
                .next_member_pending_ban_verification(scope.clone(), 500_000)
                .await
                .unwrap()
                .unwrap();
            store
                .settle_member_pending_ban_verification(scope.clone(), candidate, false, 500_000)
                .await
                .unwrap();
        } else {
            let stale = store
                .next_member_target_check(scope.clone(), 5_000)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(stale.kind, MemberVerifyKind::Ban);
            assert!(
                store
                    .refresh_stale_member_target_check(scope.clone(), stale, 5_000)
                    .await
                    .unwrap()
            );
            let check = store
                .next_member_target_check(scope.clone(), 5_000)
                .await
                .unwrap()
                .unwrap();
            let absent = MemberVerification {
                user_id: 7,
                revision: check.revision,
                kind: MemberVerifyKind::Ban,
                present: false,
                member: None,
                ban: None,
            };
            store
                .settle_member_target_check(scope.clone(), check, absent, 5_000)
                .await
                .unwrap();
        }
        // The captured remove is superseded, but the member is still gone.
        let check = store
            .next_member_target_check(scope.clone(), 600_000)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(check.reason, "ambiguous_departure");
        let answer = member_verification(&check, None);
        assert!(
            store
                .settle_member_target_check(scope.clone(), check, answer, 600_000)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .get_member(scope.clone(), 7)
                .await
                .unwrap()
                .unwrap()
                .is_current
        );
        let check = store
            .next_member_target_check(scope.clone(), 600_001)
            .await
            .unwrap()
            .expect("the departed member needs another live check");
        assert_eq!(check.reason, "superseded_departure");
        assert_eq!(check.expected_stay_id, None);
        let answer = member_verification(&check, None);
        store
            .settle_member_target_check(scope.clone(), check, answer, 600_001)
            .await
            .unwrap();
        let row = store.get_member(scope.clone(), 7).await.unwrap().unwrap();
        assert!(!row.is_current);
        // The old remove time is not rebound after its check was superseded.
        assert_eq!(row.departed_at_ms, None);
        assert!(
            store
                .next_member_target_check(scope, 10_000_000)
                .await
                .unwrap()
                .is_none()
        );
    }
}
