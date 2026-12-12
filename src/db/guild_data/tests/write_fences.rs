use super::*;

async fn freeze(f: &Fixture, store: &GuildDataStore, guild: i64) {
    let destination = f
        .registration(StoreId::new(), StorePolicy::Dedicated { guild_id: guild })
        .await;
    let generation = "ab".repeat(16);
    let revision = "cd".repeat(16);
    store
        .publish_guild_write_fence(
            guild,
            2_000,
            &generation,
            destination.id().as_str(),
            &revision,
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn frozen_enrollment_allows_settings_reads_but_refuses_changes_and_nickname_retries() {
    let f = Fixture::new();
    let (_, store) = f.shared_store().await;
    let store = store.with_core_write_fence(f.catalog.clone());
    let db = &f.catalog;
    let scope = ConfigurationScope::Guild(enroll_guild(db, 10, 100).await.unwrap().unwrap());
    let before = patch_settings(
        db,
        10,
        Some(Some("before".into())),
        Some(Some("original".into())),
        None,
    )
    .await
    .unwrap();

    // The dispatch query deliberately hides fenced guilds. Compare every
    // persisted column as well, including the job identity and generation.
    let stored_job = || {
        db.with_conn(|conn| {
            conn.query_row(
                "SELECT * FROM nickname_reconcile WHERE guild_id=10",
                (),
                |row| {
                    (0..row.column_count())
                        .map(|i| Ok(row.get_value(i)?))
                        .collect::<Result<Vec<_>>>()
                },
            )
        })
    };
    let job = stored_job().await.unwrap();
    assert_eq!(
        pending_nickname_reconciles(db, i64::MAX, 10)
            .await
            .unwrap()
            .len(),
        1
    );
    freeze(&f, &store, 10).await;
    assert!(
        pending_nickname_reconciles(db, i64::MAX, 10)
            .await
            .unwrap()
            .is_empty()
    );

    // Keep an unfenced job visible so the final comparison also detects
    // changes to another guild's work or a dispatcher that hides all jobs.
    let neighbor = enroll_guild(db, 20, 100).await.unwrap().unwrap();
    request_nickname_reconcile(db, neighbor.guild_id)
        .await
        .unwrap();
    let pending = pending_nickname_reconciles(db, i64::MAX, 10).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].enrollment_id, neighbor.id);
    let version = get_primary_versions(db).await.unwrap().config_revision;
    let err = patch_settings(db, 10, Some(Some("blocked".into())), None, None)
        .await
        .unwrap_err();
    assert!(err.is::<GuildWriteFenced>(), "{err:#}");
    assert_eq!(stored_job().await.unwrap(), job);
    for (prefix, nickname, retry) in [
        (Some(Some("blocked".into())), None, false),
        (None, Some(Some("blocked".into())), false),
        (None, None, true),
    ] {
        let error = patch_enrolled_settings(db, scope.clone(), prefix, nickname, retry)
            .await
            .unwrap_err();
        assert!(error.is::<GuildWriteFenced>(), "{error:#}");
        assert_eq!(stored_job().await.unwrap(), job);
    }
    assert_eq!(
        patch_enrolled_settings(db, scope, None, None, false)
            .await
            .unwrap(),
        before
    );
    assert_eq!(
        get_primary_versions(db).await.unwrap().config_revision,
        version
    );
    assert_eq!(
        pending_nickname_reconciles(db, i64::MAX, 10).await.unwrap(),
        pending
    );
}

// The catalog owns enrollment and routing. The shared store owns a separate
// binding and membership which survive retirement until closed-scope erasure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Live,
    Closed,
    Erased,
    Frozen,
}

#[derive(Debug, Clone, Copy)]
enum Write {
    Bind,
    Record,
    Delete,
    Observe,
    Patch,
}

const WRITES: [Write; 5] = [
    Write::Bind,
    Write::Record,
    Write::Delete,
    Write::Observe,
    Write::Patch,
];

// Use the same case, source and member keys in both tenants and every incarnation.
fn case_id() -> CaseId {
    CaseId::try_from("ca".repeat(16)).unwrap()
}

struct Tenant {
    scope: GuildDataScope,
    phase: Phase,
    prefix: String,
    // None = never recorded, Some(false) = live, Some(true) = replay tombstone.
    deleted: Option<bool>,
    joined: Option<i64>,
}

impl Tenant {
    async fn enroll(f: &Fixture, store: &GuildDataStore, guild: i64, joined: i64) -> Self {
        let enrollment = enroll_guild(&f.catalog, guild, joined)
            .await
            .unwrap()
            .unwrap();
        let placement =
            admit_tenant_placement(&f.catalog, enrollment.clone(), store.expected.id().clone())
                .await
                .unwrap()
                .unwrap();
        store
            .bind_initial_placement(placement.clone())
            .await
            .unwrap();
        let scope = GuildDataScope::new(placement, enrollment).unwrap();
        store.bind_initial_membership(scope.clone()).await.unwrap();
        Self {
            scope,
            phase: Phase::Live,
            prefix: GuildSettings::default().prefix,
            deleted: None,
            joined: None,
        }
    }

    async fn advance(&mut self, f: &Fixture, store: &GuildDataStore) {
        let db = &f.catalog;
        let scope = self.scope.clone();
        let guild = scope.guild_id();
        let joined = scope.enrollment().joined_at_ns;
        match self.phase {
            Phase::Live => {
                let err = store.erase_closed_scope(scope.clone()).await.unwrap_err();
                assert!(matches!(
                    err.downcast_ref::<CaseError>(),
                    Some(CaseError::Active)
                ));
                retire_guild_enrollment(db, guild, joined).await.unwrap();
                assert!(
                    admit_tenant_placement(
                        db,
                        scope.enrollment().clone(),
                        store.expected.id().clone()
                    )
                    .await
                    .unwrap()
                    .is_none()
                );
                // A confirmed deletion must fail even before the local close.
                let err = store
                    .remove_case(scope.clone(), case_id())
                    .await
                    .unwrap_err();
                assert!(err.is::<EnrollmentChanged>(), "{err:#}");
                store.close_membership(scope).await.unwrap();
                self.phase = Phase::Closed;
            }
            Phase::Closed => {
                let count = store
                    .purge_closed_cases(scope.clone(), 1, CaseLimits::default())
                    .await
                    .unwrap();
                assert_eq!(count, usize::from(self.deleted.is_some()));
                assert!(store.erase_closed_scope(scope.clone()).await.unwrap());
                assert!(wipe_departed_directory_guild_data(db, guild).await.unwrap());
                assert!(
                    clear_erased_placement(db, guild, scope.placement())
                        .await
                        .unwrap()
                );
                finish_guild_erasure(
                    db,
                    &GuildErasureJob {
                        guild_id: guild,
                        enrollment: scope.enrollment().clone(),
                        placement: scope.placement().clone(),
                    },
                )
                .await
                .unwrap();
                self.phase = Phase::Erased;
                self.prefix = GuildSettings::default().prefix;
                self.deleted = None;
                self.joined = None;
            }
            Phase::Erased => {
                assert!(enroll_guild(db, guild, joined).await.unwrap().is_none());
                *self = Self::enroll(f, store, guild, joined + 1).await;
                assert_ne!(self.scope.placement(), scope.placement());
                assert_ne!(self.scope.enrollment().id, scope.enrollment().id);
                retire_guild_enrollment(db, guild, joined).await.unwrap();
                let err = clear_erased_placement(db, guild, scope.placement())
                    .await
                    .unwrap_err();
                assert!(err.is::<GuildWriteFenced>(), "{err:#}");
                let err = store.erase_closed_scope(scope.clone()).await.unwrap_err();
                assert!(matches!(
                    err.downcast_ref::<StoreCheckError>(),
                    Some(StoreCheckError::Placement)
                ));
                // Isolate each stale credential so one check cannot mask a missing one.
                let stale_id = GuildDataScope::new(
                    self.scope.placement().clone(),
                    GuildEnrollment {
                        id: scope.enrollment().id.clone(),
                        ..self.scope.enrollment().clone()
                    },
                )
                .unwrap();
                let stale_join = GuildDataScope::new(
                    self.scope.placement().clone(),
                    GuildEnrollment {
                        joined_at_ns: joined,
                        ..self.scope.enrollment().clone()
                    },
                )
                .unwrap();
                let stale_placement =
                    GuildDataScope::new(scope.placement().clone(), self.scope.enrollment().clone())
                        .unwrap();
                for op in WRITES {
                    self.refuse(db, store, &stale_id, op).await;
                    self.refuse(db, store, &stale_join, op).await;
                    // The core settings API takes an enrollment only.
                    if !matches!(op, Write::Patch) {
                        self.refuse(db, store, &stale_placement, op).await;
                    }
                }
            }
            Phase::Frozen => unreachable!("freeze is terminal"),
        }
    }

    async fn write(
        &mut self,
        db: &Db,
        store: &GuildDataStore,
        scope: GuildDataScope,
        op: Write,
    ) -> Result<()> {
        match op {
            Write::Bind => store.bind_initial_membership(scope).await?,
            Write::Record => {
                let facts = CaseData {
                    action: CaseAction::Kick,
                    reason: Some(format!("guild {}", scope.guild_id())),
                    ..cases::data(1)
                };
                let outcome = store
                    .record_case(scope, case_id(), facts, CaseLimits::default())
                    .await?;
                let expected = match self.deleted {
                    None => RecordCase::Created(case_id()),
                    Some(false) => RecordCase::Existing(case_id()),
                    Some(true) => RecordCase::Removed(case_id()),
                };
                assert_eq!(outcome, expected);
                self.deleted.get_or_insert(false);
            }
            Write::Delete => {
                let removed = store.remove_case(scope, case_id()).await?;
                assert_eq!(removed, self.deleted == Some(false));
                if removed {
                    self.deleted = Some(true);
                }
            }
            Write::Observe => {
                let joined = self.joined.unwrap_or(scope.guild_id() * 100) + 1;
                store
                    .observe_member(
                        scope,
                        member_directory::observed(77, Some(joined), joined + 1),
                    )
                    .await?;
                self.joined = Some(joined);
            }
            Write::Patch => {
                let prefix = if self.prefix == "!" {
                    format!("g{}", scope.guild_id())
                } else {
                    "!".into()
                };
                patch_enrolled_settings(
                    db,
                    ConfigurationScope::Guild(scope.enrollment().clone()),
                    Some(Some(prefix.clone())),
                    None,
                    false,
                )
                .await?;
                self.prefix = prefix;
            }
        }
        Ok(())
    }

    async fn refuse(&mut self, db: &Db, store: &GuildDataStore, scope: &GuildDataScope, op: Write) {
        let err = self.write(db, store, scope.clone(), op).await.unwrap_err();
        match (self.phase, op) {
            (Phase::Frozen, _) => assert!(err.is::<GuildWriteFenced>(), "{err:#}"),
            (_, Write::Patch) => assert!(err.is::<EnrollmentChanged>(), "{err:#}"),
            (_, Write::Delete)
                if scope.enrollment() != self.scope.enrollment() || self.phase != Phase::Live =>
            {
                assert!(err.is::<EnrollmentChanged>(), "{err:#}")
            }
            (Phase::Erased, _) => assert!(
                matches!(
                    err.downcast_ref::<StoreCheckError>(),
                    Some(StoreCheckError::Unbound)
                ),
                "{err:#}"
            ),
            _ if scope.placement() != self.scope.placement() => assert!(
                matches!(
                    err.downcast_ref::<StoreCheckError>(),
                    Some(StoreCheckError::Placement)
                ),
                "{err:#}"
            ),
            _ => assert!(
                matches!(
                    err.downcast_ref::<TenantDataError>(),
                    Some(TenantDataError::Membership)
                ),
                "{err:#}"
            ),
        }
    }

    async fn check(&self, db: &Db, store: &GuildDataStore) {
        let guild = self.scope.guild_id();
        let enrolled = matches!(self.phase, Phase::Live | Phase::Frozen);
        let bound = self.phase != Phase::Erased;
        assert_eq!(
            guild_enrollment(db, guild).await.unwrap().as_ref(),
            enrolled.then_some(self.scope.enrollment())
        );
        assert_eq!(
            guild_placement(db, guild).await.unwrap().as_ref(),
            bound.then_some(self.scope.placement())
        );
        assert_eq!(
            guild_erasure_queued(db, guild).await.unwrap(),
            self.phase == Phase::Closed
        );
        assert_eq!(
            guild_is_write_fenced(db, guild).await.unwrap(),
            self.phase == Phase::Frozen
        );
        assert_eq!(
            get_settings_primary(db, guild).await.unwrap().prefix,
            self.prefix
        );

        // Read physical rows independently of the access checks. A rejected write
        // must leave no residue, even when a closed scope cannot read its own rows.
        let enrollment_id = self.scope.enrollment().id.clone();
        let (binding, membership, cases, members) = store
            .test_db()
            .with_conn(move |conn| {
                let binding: Option<String> = conn
                    .query_row(
                        "SELECT revision FROM guild_bindings WHERE guild_id=?1",
                        params![guild],
                        |r| Ok(r.get(0)?),
                    )
                    .optional()?;
                let membership = conn
                    .query_row(
                        "SELECT enrollment_id,joined_at_ns,active
                     FROM guild_memberships WHERE guild_id=?1",
                        params![guild],
                        |r| Ok((r.get::<String>(0)?, r.get::<i64>(1)?, r.get::<bool>(2)?)),
                    )
                    .optional()?;
                let cases = conn.query_row(
                    "SELECT COUNT(*),
                            MAX(deleted) FILTER (WHERE enrollment_id=?2 AND case_id=?3),
                            MAX(json_extract(payload,'$.reason'))
                     FROM guild_cases WHERE guild_id=?1",
                    params![guild, enrollment_id.as_str(), case_id().as_str()],
                    |r| {
                        Ok((
                            r.get::<i64>(0)?,
                            r.get::<Option<bool>>(1)?,
                            r.get::<Option<String>>(2)?,
                        ))
                    },
                )?;
                let members = conn.query_row(
                    "SELECT COUNT(*),MAX(joined_at_ms) FILTER (
                         WHERE enrollment_id=?2 AND user_id=77 AND is_current=1)
                     FROM guild_member_directory WHERE guild_id=?1",
                    params![guild, enrollment_id.as_str()],
                    |r| Ok((r.get::<i64>(0)?, r.get::<Option<i64>>(1)?)),
                )?;
                Ok((binding, membership, cases, members))
            })
            .await
            .unwrap();
        assert_eq!(
            binding.as_deref(),
            bound.then_some(self.scope.placement().revision())
        );
        let enrollment = self.scope.enrollment();
        assert_eq!(
            membership,
            bound.then(|| (enrollment.id.clone(), enrollment.joined_at_ns, enrolled))
        );
        let reason = (self.deleted == Some(false)).then(|| format!("guild {guild}"));
        assert_eq!(
            cases,
            (i64::from(self.deleted.is_some()), self.deleted, reason)
        );
        assert_eq!(members, (i64::from(self.joined.is_some()), self.joined));
    }
}

async fn claim(
    f: &Fixture,
    reg: &StoreRegistration,
    clock: &Arc<crate::db_compat::ManualClock>,
    epoch: i64,
) -> GuildDataStore {
    // Independent pools keep the previous writer's captured generation intact.
    let core = Db::open(&f.catalog_path, 2).unwrap();
    core.runtime.install_manual_clock(Some(clock.clone()));
    let owner = format!("{epoch:032x}");
    assert!(
        claim_active_bot(
            &core,
            &owner,
            core.runtime.lease_time_ms(),
            Default::default()
        )
        .await
        .unwrap()
    );
    assert_eq!(core.leased_generation(), Some(epoch));
    GuildDataStore::open(f.options(), reg.clone())
        .unwrap()
        .with_core_write_fence(core)
}

async fn handover(
    f: &Fixture,
    store: &mut GuildDataStore,
    scope: &GuildDataScope,
    clock: &Arc<crate::db_compat::ManualClock>,
    epoch: i64,
) {
    clock.advance(Duration::from_millis(ACTIVE_BOT_LEASE_TTL_MS as u64 + 1));
    let next = claim(f, &store.expected, clock, epoch).await;
    // Current core owner, stale store epoch. The write must roll back at commit.
    let probe = |writer: GuildDataStore| async move {
        let err = writer
            .observe_member(
                scope.clone(),
                member_directory::observed(77, Some(99_000), 99_001),
            )
            .await
            .unwrap_err();
        assert!(lease_rejected(&err), "{err:#}");
    };
    probe(next.clone()).await;
    next.raise_writer_epoch(epoch).await.unwrap();
    probe(store.clone()).await;
    assert!(lease_rejected(
        &store.raise_writer_epoch(epoch - 1).await.unwrap_err()
    ));
    *store = next;
}

#[tokio::test]
async fn former_bot_cannot_commit_settings_after_a_successor_freezes_the_guild() {
    let f = Fixture::new();
    let (reg, _) = f.shared_store().await;
    let clock = crate::db_compat::ManualClock::with_epoch(Some(1_000_000));
    let former = claim(&f, &reg, &clock, 1).await;
    former.raise_writer_epoch(1).await.unwrap();
    let tenant = Tenant::enroll(&f, &former, 10, 100).await;
    let db = former.core.as_ref().unwrap();

    // This test writer skips the move fence entirely. Its first commit proves
    // the same pool could write while it held the active-bot lease.
    let mut settings = GuildSettings {
        prefix: "before".into(),
        ..Default::default()
    };
    upsert_settings(db, 10, &settings).await.unwrap();
    clock.advance(Duration::from_millis(ACTIVE_BOT_LEASE_TTL_MS as u64 + 1));
    let successor = claim(&f, &reg, &clock, 2).await;
    successor.raise_writer_epoch(2).await.unwrap();
    assert_eq!(
        guild_enrollment(db, 10).await.unwrap().as_ref(),
        Some(tenant.scope.enrollment())
    );
    let before = get_primary_versions(db).await.unwrap().config_revision;
    settings.prefix = "stale".into();
    let error = upsert_settings(db, 10, &settings).await.unwrap_err();
    assert!(lease_rejected(&error), "{error:#}");

    // A database trigger rejects the statement before the commit-time lease
    // check, including when the old pool subsequently regains the lease.
    freeze(&f, &successor, 10).await;
    let error = upsert_settings(db, 10, &settings).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("guild settings write fenced"),
        "{error:#}"
    );
    clock.advance(Duration::from_millis(ACTIVE_BOT_LEASE_TTL_MS as u64 + 1));
    assert!(
        claim_active_bot(
            db,
            &format!("{:032x}", 1),
            db.runtime.lease_time_ms(),
            Default::default()
        )
        .await
        .unwrap()
    );
    assert_eq!(db.leased_generation(), Some(3));
    let error = upsert_settings(db, 10, &settings).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("guild settings write fenced"),
        "{error:#}"
    );
    assert_eq!(
        get_settings_primary(&f.catalog, 10).await.unwrap().prefix,
        "before"
    );
    assert_eq!(
        get_primary_versions(&f.catalog)
            .await
            .unwrap()
            .config_revision,
        before
    );
}

#[tokio::test]
async fn randomized_shared_store_writes_match_tenant_lifecycle() {
    use rand::{RngExt, SeedableRng, rngs::StdRng};

    for seed in [0x5eed, 0xdecaf, 0xc0ffee] {
        let mut rng = StdRng::seed_from_u64(seed);
        let f = Fixture::new();
        let (reg, _) = f.shared_store().await;
        let clock = crate::db_compat::ManualClock::with_epoch(Some(1_000_000));
        let mut epoch = 1;
        let mut store = claim(&f, &reg, &clock, epoch).await;
        store.raise_writer_epoch(epoch).await.unwrap();
        let mut tenants = [
            Tenant::enroll(&f, &store, 10, 100).await,
            Tenant::enroll(&f, &store, 20, 100).await,
        ];
        for step in 0..96 {
            let tenant = &mut tenants[rng.random_range(0..2)];
            let scope = tenant.scope.clone();
            let choice = rng.random_range(0..10);
            let op = WRITES[rng.random_range(0..WRITES.len())];
            eprintln!(
                "seed={seed:#x} step={step} guild={} phase={:?} choice={choice} write={op:?}",
                scope.guild_id(),
                tenant.phase
            );
            match (tenant.phase, choice) {
                (_, 0) | (Phase::Closed | Phase::Erased, 1..=5) => tenant.advance(&f, &store).await,
                (Phase::Live, 1) => {
                    epoch += 1;
                    handover(&f, &mut store, &scope, &clock, epoch).await;
                }
                (Phase::Live, _) => tenant.write(&f.catalog, &store, scope, op).await.unwrap(),
                _ => tenant.refuse(&f.catalog, &store, &scope, op).await,
            }
            assert_eq!(epoch_generation(&store).await, epoch);
            for tenant in &tenants {
                tenant.check(&f.catalog, &store).await;
            }
        }

        // Finish with a persisted move fence and keep exercising the other guild.
        for tenant in &mut tenants {
            while tenant.phase != Phase::Live {
                tenant.advance(&f, &store).await;
            }
        }
        let [frozen, neighbor] = &mut tenants;
        freeze(&f, &store, frozen.scope.guild_id()).await;
        frozen.phase = Phase::Frozen;
        let scope = frozen.scope.clone();
        for op in WRITES {
            frozen.refuse(&f.catalog, &store, &scope, op).await;
            neighbor
                .write(&f.catalog, &store, neighbor.scope.clone(), op)
                .await
                .unwrap();
            frozen.check(&f.catalog, &store).await;
            neighbor.check(&f.catalog, &store).await;
        }
    }
}
