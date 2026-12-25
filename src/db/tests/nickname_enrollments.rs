use super::*;

struct Fixture {
    db: Db,
    path: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let path = tmp_db_path("nickname_enrollment");
        Self {
            db: Db::open(&path, 2).unwrap(),
            path,
        }
    }
    async fn request(&self, guild: i64, nickname: &str) -> NicknameReconcileJob {
        patch_settings(&self.db, guild, None, Some(Some(nickname.into())), None)
            .await
            .unwrap();
        pending_nickname_reconciles(&self.db, i64::MAX, 100)
            .await
            .unwrap()
            .into_iter()
            .find(|j| j.guild_id == guild)
            .unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        cleanup_db(&self.path);
    }
}

#[tokio::test]
async fn new_join_never_adopts_old_work_and_late_receipts_cannot_touch_new_work() {
    for observed_departure in [false, true] {
        let f = Fixture::new();
        enroll_guild(&f.db, 10, 100).await.unwrap();
        let old = f.request(10, "old").await;
        if observed_departure {
            retire_guild_enrollment(&f.db, 10, 100).await.unwrap();
        }
        enroll_guild(&f.db, 10, 101).await.unwrap();
        assert!(
            pending_nickname_reconciles(&f.db, i64::MAX, 10)
                .await
                .unwrap()
                .is_empty()
        );
        let new = f.request(10, "new").await;
        assert_ne!(old.enrollment_id, new.enrollment_id);
        assert!(!nickname_reconcile_can_dispatch(&f.db, &old).await.unwrap());
        acknowledge_nickname_reconcile(&f.db, &old).await.unwrap();
        schedule_nickname_reconcile_retry(&f.db, &old, 1000, "late", "late")
            .await
            .unwrap();
        finish_nickname_reconcile(
            &f.db,
            &old,
            NicknameReconcileStop::Terminal,
            "late",
            "late",
            1000,
        )
        .await
        .unwrap();
        assert_eq!(
            pending_nickname_reconciles(&f.db, 0, 10).await.unwrap(),
            vec![new]
        );
    }
}
