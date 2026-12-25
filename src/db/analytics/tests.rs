use super::*;
use crate::db::{Db, GuildEnrollment, enroll_guild, retire_guild_enrollment};
use libsql::params::IntoParams;

const TEST_TODAY: NaiveDate = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();

struct Fixture {
    db: Db,
    path: std::path::PathBuf,
}

impl Fixture {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "jmodguard_analytics_{label}_{}_{}.db",
            std::process::id(),
            rand::random::<u128>()
        ));
        Self {
            db: Db::open(&path, 2).unwrap(),
            path,
        }
    }

    fn insert_raw(&self, sql: &str, params: impl IntoParams + Send + 'static) {
        self.db
            .with_conn_sync(move |conn| {
                let tx = conn.transaction_immediate()?;
                tx.execute_bounded(sql, params, 64 * 1024 * 1024)?;
                tx.commit()
            })
            .unwrap();
    }

    fn insert_warn(&self, guild_id: i64, day_offset: i64) {
        self.insert_raw(
            "INSERT INTO warns (guild_id, user_id, moderator_id, reason, created_at) \
             VALUES (?1, 7, 8, NULL, ?2)",
            crate::db::params![guild_id, rfc3339_day(day_offset)],
        );
    }

    fn insert_ban(&self, guild_id: i64, day_offset: i64) {
        self.insert_raw(
            "INSERT INTO bans (guild_id, user_id, moderator_id, reason, created_at, active) \
             VALUES (?1, 7, 8, NULL, ?2, 1)",
            crate::db::params![guild_id, rfc3339_day(day_offset)],
        );
    }

    fn insert_unattributed_ban(&self, guild_id: i64, user_id: i64, reason: &str) {
        self.insert_raw(
            "INSERT INTO bans (guild_id, user_id, moderator_id, reason, created_at, active) \
             VALUES (?1, ?2, NULL, ?3, ?4, 1)",
            crate::db::params![guild_id, user_id, reason, rfc3339_day(0)],
        );
    }

    fn insert_event(&self, guild_id: i64, event_type: &str, data: &str, day_offset: i64) {
        self.insert_raw(
            "INSERT INTO events (guild_id, event_type, user_id, actor_id, data, created_at) \
             VALUES (?1, ?2, 7, NULL, ?3, ?4)",
            crate::db::params![guild_id, event_type, data, rfc3339_day(day_offset)],
        );
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.path.display()));
        }
    }
}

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

fn test_day(day_offset: i64) -> NaiveDate {
    TEST_TODAY - chrono::Duration::days(day_offset)
}

fn rfc3339_day(day_offset: i64) -> String {
    format!("{}T12:00:00+00:00", test_day(day_offset))
}

async fn bump(db: &Db, enrollment: &GuildEnrollment, day_offset: i64, joins: i64, leaves: i64) {
    let at_ms = test_day(day_offset)
        .and_hms_opt(12, 0, 0)
        .unwrap()
        .and_utc()
        .timestamp_millis();
    bump_member_daily_on(db, enrollment.clone(), at_ms, joins, leaves, TEST_TODAY)
        .await
        .unwrap();
}

#[tokio::test]
async fn guild_series_buckets_counts_and_zero_fills_the_window() {
    let f = Fixture::new("series");
    let enrollment = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    f.insert_warn(10, 0);
    f.insert_warn(10, 0);
    f.insert_warn(10, 1);
    f.insert_ban(10, 1);
    f.insert_event(10, "automod", r#"{"action":"ban"}"#, 0);
    // Dry-run automod and non-punishing actions match the lifetime definition:
    // they are routine observations, not counted enforcement.
    f.insert_event(10, "automod", r#"{"action":"delete"}"#, 0);
    f.insert_event(10, "automod", r#"{"action":"warn","dry_run":1}"#, 0);
    f.insert_event(10, "mod_action", r#"{"action":"kick"}"#, 1);
    f.insert_event(10, "timeout_add", "{}", 2);
    // Not a counted bucket for the series.
    f.insert_event(10, "plan_executed", r#"{"moderation":true}"#, 0);
    bump(&f.db, &enrollment, 0, 3, 1).await;
    bump(&f.db, &enrollment, 0, 1, 0).await;
    bump(&f.db, &enrollment, 2, 2, 2).await;

    let analytics = enrolled_guild_analytics_on(&f.db, enrollment, 4, TEST_TODAY)
        .await
        .unwrap();
    assert_eq!(analytics.window_days, 4);
    assert_eq!(analytics.series.len(), 4);
    let today = &analytics.series[3];
    assert_eq!(today.warns, 2, "two warns today");
    assert_eq!(today.bans, 0);
    assert_eq!(
        today.automod, 1,
        "only recorded non-dry-run automod bans count"
    );
    assert_eq!(today.mod_actions, 0);
    assert_eq!(today.joins, 4, "3 + 1 accumulated on the same day");
    assert_eq!(today.leaves, 1);
    let yesterday = &analytics.series[2];
    assert_eq!(yesterday.warns, 1);
    assert_eq!(yesterday.bans, 1);
    assert_eq!(yesterday.mod_actions, 1);
    assert_eq!(yesterday.joins, 0, "unobserved days zero-fill");
    assert_eq!(yesterday.leaves, 0);
    let three_days_ago = &analytics.series[1];
    assert_eq!(three_days_ago.timeouts, 1);
    assert_eq!(three_days_ago.joins, 2);
    assert_eq!(three_days_ago.leaves, 2);
    assert_eq!(analytics.series[0].warns, 0);
    for point in &analytics.series {
        assert_eq!(point.day.len(), 10);
    }
}

fn insert_mod_action(f: &Fixture, actor: Option<i64>, data: &str, day_offset: i64) {
    f.insert_raw(
        "INSERT INTO events (guild_id, event_type, user_id, actor_id, data, created_at) \
         VALUES (10, 'mod_action', 7, ?1, ?2, ?3)",
        crate::db::params![actor, data, rfc3339_day(day_offset)],
    );
}

#[tokio::test]
async fn guild_summary_ranks_breakdowns_and_buckets_the_heat_map() {
    let f = Fixture::new("summary_panels");
    let enrollment = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    for _ in 0..3 {
        f.insert_event(10, "automod", r#"{"rule":"spam","action":"timeout"}"#, 0);
    }
    f.insert_event(10, "automod", r#"{"rule":"caps","action":"warn"}"#, 0);
    // Not counted enforcement: dry run, a non-punishing action and corrupt data.
    f.insert_event(
        10,
        "automod",
        r#"{"rule":"caps","action":"warn","dry_run":1}"#,
        0,
    );
    f.insert_event(10, "automod", r#"{"rule":"links","action":"delete"}"#, 0);
    f.insert_event(10, "automod", "not json", 0);
    f.insert_unattributed_ban(10, 21, "[automod:attachment_flood] same image");
    // Outside a 7-day window.
    f.insert_event(10, "automod", r#"{"rule":"old","action":"ban"}"#, 8);
    let big = 9_007_199_254_740_993_i64;
    insert_mod_action(&f, Some(big), r#"{"action":"ban"}"#, 0);
    insert_mod_action(&f, Some(big), r#"{"action":"ban"}"#, 0);
    insert_mod_action(&f, Some(8), r#"{"action":"warn"}"#, 0);
    insert_mod_action(&f, None, r#"{"action":"kick"}"#, 0);
    // Timeouts and warn rows are separate records of the same actions; the
    // heat map counts each enforcement action once.
    f.insert_event(10, "timeout_add", "{}", 0);
    f.insert_warn(10, 0);
    // These rows already exist when a request with yesterday's date reads.
    insert_mod_action(&f, Some(big), r#"{"action":"ban"}"#, -1);
    f.insert_event(10, "automod", r#"{"rule":"spam","action":"timeout"}"#, -1);
    f.insert_raw(
        "INSERT INTO bans (guild_id, user_id, moderator_id, reason, created_at, active) \
         VALUES (10, 22, NULL, '[automod:attachment_flood] same image', ?1, 1)",
        crate::db::params![rfc3339_day(-1)],
    );

    let summary = enrolled_guild_analytics_on(&f.db, enrollment, 7, TEST_TODAY)
        .await
        .unwrap();
    fn ranked(rows: &[RankedCount]) -> Vec<(&str, i64)> {
        rows.iter().map(|r| (r.key.as_str(), r.count)).collect()
    }
    assert_eq!(
        ranked(&summary.top_rules),
        vec![("spam", 3), ("attachment_flood", 1), ("caps", 1)]
    );
    assert_eq!(
        ranked(&summary.mod_action_kinds),
        vec![("ban", 2), ("kick", 1), ("warn", 1)]
    );
    assert_eq!(
        summary
            .moderators
            .iter()
            .map(|m| (m.moderator_id, m.count))
            .collect::<Vec<_>>(),
        vec![(big, 2), (8, 1)],
        "unattributed mod actions have no moderator row"
    );
    let json = serde_json::to_value(&summary).unwrap();
    assert_eq!(json["moderators"][0]["moderator_id"], "9007199254740993");
    // January 1, 2026 was a Thursday.
    assert_eq!(summary.heatmap, vec![[4, 12, 9]]);
}

#[tokio::test]
async fn analytics_reads_and_writes_refuse_retired_enrollments() {
    let f = Fixture::new("retired");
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
async fn platform_analytics_aggregates_guilds_and_counts_active_servers() {
    let f = Fixture::new("platform");
    let ten = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let twenty = enroll_guild(&f.db, 20, 100).await.unwrap().unwrap();
    enroll_guild(&f.db, 30, 100).await.unwrap().unwrap();
    retire_guild_enrollment(&f.db, 30, 100).await.unwrap();

    f.insert_warn(10, 0);
    f.insert_warn(20, 0);
    f.insert_warn(20, 0);
    f.insert_ban(20, 0);
    f.insert_event(10, "automod", r#"{"action":"ban"}"#, 0);
    f.insert_event(20, "mod_action", "{}", 0);
    bump(&f.db, &ten, 0, 5, 1).await;
    bump(&f.db, &twenty, 0, 2, 3).await;

    let platform = platform_analytics_on(&f.db, 7, TEST_TODAY).await.unwrap();
    assert_eq!(platform.window_days, 7);
    assert_eq!(platform.series.len(), 7);
    let today = &platform.series[6];
    assert_eq!(today.warns, 3, "guild aggregates sum across servers");
    assert_eq!(today.bans, 1);
    assert_eq!(today.automod, 1);
    assert_eq!(today.mod_actions, 1);
    assert_eq!(today.joins, 7);
    assert_eq!(today.leaves, 4);
    assert_eq!(platform.servers, 2, "retired enrollments are not servers");
    let guild_ids: Vec<String> = platform
        .guilds
        .iter()
        .map(|totals| totals.guild_id.to_string())
        .collect();
    assert_eq!(guild_ids, vec!["10".to_string(), "20".to_string()]);
    let guild_ten = &platform.guilds[0];
    assert_eq!(guild_ten.warns, 1);
    assert_eq!(guild_ten.automod, 1);
    assert_eq!(guild_ten.joins, 5);
    assert_eq!(guild_ten.leaves, 1);
    let guild_twenty = &platform.guilds[1];
    assert_eq!(guild_twenty.warns, 2);
    assert_eq!(guild_twenty.bans, 1);
    assert_eq!(guild_twenty.mod_actions, 1);
    assert_eq!(guild_twenty.joins, 2);
    assert_eq!(guild_twenty.leaves, 3);
}

#[tokio::test]
async fn departure_erasure_removes_member_counters_before_re_enrollment() {
    let f = Fixture::new("erasure");
    // Inline retirement: an unplaced guild settles directory data in the
    // retirement transaction.
    let first = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    let kept = enroll_guild(&f.db, 20, 100).await.unwrap().unwrap();
    bump(&f.db, &first, 0, 4, 2).await;
    bump(&f.db, &kept, 0, 1, 0).await;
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
    f.insert_raw(
        "INSERT INTO analytics_member_daily (guild_id, day, joins, leaves) VALUES (30, ?1, 3, 1)",
        crate::db::params!["2026-09-23"],
    );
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

#[tokio::test]
async fn spam_hits_include_dedicated_spam_bans_once() {
    let f = Fixture::new("spam");
    let enrollment = enroll_guild(&f.db, 10, 100).await.unwrap().unwrap();
    // Dedicated exact-image and repeated-text enforcement: ban mirror only.
    f.insert_unattributed_ban(10, 21, "[automod:attachment_flood] identical image");
    f.insert_unattributed_ban(10, 22, "[automod:repeat_text] repeated text");
    // Generic executor ban: its automod event is the spam record.
    f.insert_unattributed_ban(10, 23, "[automod:invite] posted a link");
    f.insert_event(10, "automod", r#"{"action":"ban"}"#, 0);
    // A moderator's ban is not automod enforcement, whatever its reason text.
    f.insert_raw(
        "INSERT INTO bans (guild_id, user_id, moderator_id, reason, created_at, active) \
         VALUES (10, 24, 8, '[automod:repeat_text] typed by a moderator', ?1, 1)",
        crate::db::params![rfc3339_day(0)],
    );
    f.insert_unattributed_ban(20, 25, "[automod:repeat_text] other server");

    let guild = enrolled_guild_analytics_on(&f.db, enrollment, 1, TEST_TODAY)
        .await
        .unwrap();
    assert_eq!(guild.series[0].bans, 4);
    assert_eq!(guild.series[0].automod, 3);

    let platform = platform_analytics_on(&f.db, 1, TEST_TODAY).await.unwrap();
    assert_eq!(platform.series[0].automod, 4);
    assert_eq!(platform.guilds[0].guild_id, 10);
    assert_eq!(platform.guilds[0].automod, 3);
    assert_eq!(platform.guilds[1].automod, 1);
}
