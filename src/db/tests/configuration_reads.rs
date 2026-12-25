use super::*;

fn fixture() -> DbFixture {
    DbFixture::new("configuration_reads")
}

async fn reads(db: &Db, scope: ConfigurationScope) -> Vec<Result<()>> {
    vec![
        get_enrolled_rule(db, scope.clone(), "absent")
            .await
            .map(|_| ()),
        list_enrolled_commands(db, scope.clone()).await.map(|_| ()),
        get_enrolled_command(db, scope.clone(), "absent")
            .await
            .map(|_| ()),
        list_enrolled_templates(db, scope.clone()).await.map(|_| ()),
        get_enrolled_template(db, scope.clone(), "absent")
            .await
            .map(|_| ()),
        list_enrolled_badwords(db, scope.clone()).await.map(|_| ()),
        list_enrolled_log_channels(db, scope).await.map(|_| ()),
    ]
}

#[tokio::test]
async fn configuration_reads_reject_stale_and_forged_scopes_even_for_missing_rows() {
    let f = fixture();
    let scope = f.scope(10).await;
    let ConfigurationScope::Guild(original) = &scope else {
        unreachable!()
    };
    for changed in [
        GuildEnrollment {
            guild_id: 0,
            ..original.clone()
        },
        GuildEnrollment {
            guild_id: 20,
            ..original.clone()
        },
        GuildEnrollment {
            id: "forged".into(),
            ..original.clone()
        },
        GuildEnrollment {
            joined_at_ns: 101,
            ..original.clone()
        },
    ] {
        for result in reads(&f.db, ConfigurationScope::Guild(changed)).await {
            assert!(result.unwrap_err().is::<EnrollmentChanged>());
        }
    }
    for result in reads(&f.db, scope.clone()).await {
        result.unwrap();
    }
    retire_guild_enrollment(&f.db, 10, 100).await.unwrap();
    for result in reads(&f.db, scope.clone()).await {
        assert!(result.unwrap_err().is::<EnrollmentChanged>());
    }
    let current = ConfigurationScope::Guild(enroll_guild(&f.db, 10, 101).await.unwrap().unwrap());
    for result in reads(&f.db, scope).await {
        assert!(result.unwrap_err().is::<EnrollmentChanged>());
    }
    for result in reads(&f.db, current).await {
        result.unwrap();
    }
}
