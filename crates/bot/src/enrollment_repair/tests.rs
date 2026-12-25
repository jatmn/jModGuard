use super::*;
use std::collections::HashMap;
use tokio::time::Instant as TokioInstant;
struct Fixture {
    db: Db,
    tenant: crate::tenant::TenantRuntime,
    path: std::path::PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "jmodguard_repair_{:032x}.db",
            rand::random::<u128>()
        ));
        Self {
            db: Db::open(&path, 2).unwrap(),
            tenant: {
                let db = Db::open(&path, 2).unwrap();
                let cfg = crate::config::BotProcessConfig::default();
                crate::tenant::TenantRuntime::open(&db, &cfg.db, &cfg.guild_stores, &cfg.evidence)
                    .unwrap()
            },
            path,
        }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.path.display()));
        }
        crate::tenant::remove_sidecars(&self.path);
    }
}
struct Source {
    joins: HashMap<u64, i64>,
}
#[serenity::async_trait]
impl MembershipSource for Source {
    async fn guilds_after(&self, _: Option<u64>, _: u32) -> Result<Vec<u64>> {
        Ok(self.joins.keys().copied().collect())
    }
    async fn joined_at_ns(&self, guild: u64) -> Result<i64> {
        self.joins
            .get(&guild)
            .copied()
            .context("membership unavailable")
    }
}
fn config() -> EnrollmentConfig {
    EnrollmentConfig {
        batch_size: 2,
        request_timeout_secs: 1,
        ..EnrollmentConfig::default()
    }
}

#[tokio::test(start_paused = true)]
async fn rest_repair_cannot_resurrect_retired_membership_but_recovers_new_join() {
    let f = Fixture::new();
    db::retire_guild_enrollment(&f.db, 10, 100).await.unwrap();
    let mut repair = EnrollmentRepair::new(config(), TokioInstant::now().into_std()).unwrap();
    let mut source = Source {
        joins: HashMap::from([(10, 100)]),
    };
    assert_eq!(
        repair
            .step(&f.db, &f.tenant, &source)
            .await
            .unwrap()
            .unwrap()
            .refused,
        1
    );
    assert!(db::guild_enrollment(&f.db, 10).await.unwrap().is_none());
    source.joins.insert(10, 101);
    tokio::time::sleep_until(repair.next.into()).await;
    assert_eq!(
        repair
            .step(&f.db, &f.tenant, &source)
            .await
            .unwrap()
            .unwrap()
            .confirmed,
        1
    );
    assert_eq!(
        db::guild_enrollment(&f.db, 10)
            .await
            .unwrap()
            .unwrap()
            .joined_at_ns,
        101
    );
}

// Shared with the local HTTP regression in commands: inspect the production
// scheduler state and make its time deadline eligible without sleeping.
pub(crate) fn assert_auth_stopped_after_deadline(repair: &mut EnrollmentRepair) {
    assert!(
        repair.retry.is_stopped(),
        "401 must stop, not merely back off"
    );
    assert!(
        !repair
            .retry
            .due(Instant::now() + Duration::from_secs(24 * 3600))
    );
    repair.next = Instant::now() - Duration::from_secs(1);
}
