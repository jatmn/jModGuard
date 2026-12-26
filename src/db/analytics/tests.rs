use super::*;
use crate::db::{Db, GuildEnrollment, TempDb, enroll_guild, retire_guild_enrollment};

const TEST_TODAY: NaiveDate = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();

fn member_daily_rows(db: &Db, guild_id: i64) -> i64 {
    db.with_conn_sync(move |conn| {
        conn.query_row(
            "SELECT COUNT(*) FROM analytics_member_daily WHERE guild_id=?1",
            crate::db::params![guild_id],
            |row| Ok(row.get(0)?),
        )
    })
    .unwrap()
}

async fn bump(db: &Db, enrollment: &GuildEnrollment, joins: i64, leaves: i64) {
    let at_ms = TEST_TODAY
        .and_hms_opt(12, 0, 0)
        .unwrap()
        .and_utc()
        .timestamp_millis();
    bump_member_daily_on(db, enrollment.clone(), at_ms, joins, leaves, TEST_TODAY)
        .await
        .unwrap();
}

#[tokio::test]
async fn analytics_reads_and_writes_refuse_retired_enrollments() {
    let f = TempDb::new();
    let enrollment = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    retire_guild_enrollment(&f.db, 10, 100).await.unwrap();
    assert!(
        enrolled_guild_analytics_on(&f.db, enrollment.clone(), 30, TEST_TODAY)
            .await
            .unwrap_err()
            .is::<crate::db::EnrollmentChanged>()
    );
    assert!(
        bump_member_daily(&f.db, enrollment, 1_790_121_600_000, 1, 0)
            .await
            .unwrap_err()
            .is::<crate::db::EnrollmentChanged>()
    );
}

#[tokio::test]
async fn departure_erasure_removes_member_counters_before_re_enrollment() {
    let f = TempDb::new();
    // Inline retirement: an unplaced guild settles directory data in the
    // retirement transaction.
    let first = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let kept = enroll_guild(&f.db, 20, 100).await.unwrap().unwrap();
    bump(&f.db, &first, 4, 2).await;
    bump(&f.db, &kept, 1, 0).await;
    retire_guild_enrollment(&f.db, 10, 100).await.unwrap();
    assert_eq!(member_daily_rows(&f.db, 10), 0);
    assert_eq!(
        member_daily_rows(&f.db, 20),
        1,
        "other guilds keep counters"
    );
    let rejoined = enroll_guild(&f.db, 10, 200).await.unwrap().unwrap();
    let series = enrolled_guild_analytics_on(&f.db, rejoined, 1, TEST_TODAY)
        .await
        .unwrap();
    assert_eq!(series.series[0].joins, 0, "a new installation starts empty");
    assert_eq!(series.series[0].leaves, 0);

    // Deferred erasure: the active-enrollment guard still refuses, and a
    // counter-only cleanup changes no configuration version.
    f.db.with_conn_sync(|conn| {
        let tx = conn.transaction_immediate()?;
        tx.execute_bounded(
            "INSERT INTO analytics_member_daily (guild_id, day, joins, leaves) VALUES (30, ?1, 3, 1)",
            crate::db::params!["2026-09-23"],
            64 * 1024 * 1024,
        )?;
        tx.commit()
    })
    .unwrap();
    assert!(
        !crate::db::wipe_departed_directory_guild_data(&f.db, 20)
            .await
            .unwrap()
    );
    assert_eq!(member_daily_rows(&f.db, 20), 1);
    let before = crate::db::get_primary_versions_sync(&f.db).unwrap();
    assert!(
        crate::db::wipe_departed_directory_guild_data(&f.db, 30)
            .await
            .unwrap()
    );
    assert_eq!(member_daily_rows(&f.db, 30), 0);
    let after = crate::db::get_primary_versions_sync(&f.db).unwrap();
    assert_eq!(before.config_revision, after.config_revision);
    assert_eq!(before.slash_revision, after.slash_revision);
}
