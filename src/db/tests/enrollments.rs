use super::*;

struct Fixture {
    db: Db,
    path: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let path = tmp_db_path("enrollment_observation");
        Self {
            db: Db::open(&path, 2).unwrap(),
            path,
        }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.path.display()));
        }
    }
}

#[tokio::test]
async fn reconnect_and_reopen_preserve_identity_but_rejoin_replaces_it() {
    let f = Fixture::new();
    let first = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    assert_eq!(
        enroll_guild(&f.db, 10, 100).await.unwrap(),
        Some(first.clone())
    );
    assert!(enroll_guild(&f.db, 10, 99).await.unwrap().is_none());
    let reopened = Db::open(&f.path, 2).unwrap();
    assert_eq!(
        guild_enrollment(&reopened, 10).await.unwrap(),
        Some(first.clone())
    );
    retire_guild_enrollment(&reopened, 10, 100).await.unwrap();
    assert!(guild_enrollment(&f.db, 10).await.unwrap().is_none());
    assert!(enroll_guild(&f.db, 10, 100).await.unwrap().is_none());
    let rejoined = enroll_guild(&f.db, 10, 101).await.unwrap().unwrap();
    assert_ne!(first.id, rejoined.id);
    retire_guild_enrollment(&f.db, 10, 100).await.unwrap();
    assert_eq!(
        guild_enrollment(&f.db, 10).await.unwrap(),
        Some(rejoined.clone())
    );
    let wire = serde_json::to_value(rejoined).unwrap();
    assert_eq!(wire["guild_id"], "10");
    assert_eq!(wire["joined_at_ns"], "101");
}

#[tokio::test]
async fn reordered_and_concurrent_membership_observations_do_not_resurrect_departures() {
    let f = Fixture::new();
    retire_guild_enrollment(&f.db, 10, 100).await.unwrap();
    assert!(enroll_guild(&f.db, 10, 100).await.unwrap().is_none());
    let (a, b) = tokio::join!(enroll_guild(&f.db, 10, 101), enroll_guild(&f.db, 10, 101));
    assert_eq!(a.unwrap(), b.unwrap());
    let (join, leave) = tokio::join!(
        enroll_guild(&f.db, 20, 100),
        retire_guild_enrollment(&f.db, 20, 100)
    );
    join.unwrap();
    leave.unwrap();
    assert!(guild_enrollment(&f.db, 20).await.unwrap().is_none());
    let (old, new) = tokio::join!(
        retire_guild_enrollment(&f.db, 10, 101),
        enroll_guild(&f.db, 10, 102)
    );
    old.unwrap();
    let newest = new.unwrap().unwrap();
    assert_eq!(guild_enrollment(&f.db, 10).await.unwrap(), Some(newest));
}
